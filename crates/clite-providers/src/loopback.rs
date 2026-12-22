//! The end of an OAuth login in a browser: a listener on 127.0.0.1 that takes one redirect.

use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// How long one connection may take to say what it wants.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEAD: usize = 16 * 1024;

/// What the redirect carried, in order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Redirect(Vec<(String, String)>);

impl Redirect {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
    }
}

/// The first request to `path` that carries a `code` or an `error`; `None` when none came within
/// `timeout`. The browser is shown `signed_in`, or that the sign-in failed. Connections are read
/// side by side: a browser opens some in advance and says nothing on them, and the redirect must
/// not wait behind those.
pub async fn redirect(
    listener: TcpListener,
    path: &str,
    signed_in: &str,
    timeout: Duration,
) -> Option<Redirect> {
    let wait = async {
        let mut open = FuturesUnordered::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((sock, _)) => open.push(tokio::time::timeout(READ_TIMEOUT, answer(sock, path, signed_in))),
                    // Out of file descriptors, say: worth another try, not a busy loop.
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                },
                Some(done) = open.next(), if !open.is_empty() => {
                    if let Ok(Some(redirect)) = done {
                        return redirect;
                    }
                }
            }
        }
    };
    tokio::time::timeout(timeout, wait).await.ok()
}

/// Answer one request; what it carried when it is the redirect.
async fn answer(mut sock: TcpStream, path: &str, signed_in: &str) -> Option<Redirect> {
    let url = read_target(&mut sock).await?;
    let carried = Redirect(url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect());
    let failed = carried.get("error").is_some();
    let ours = url.path() == path && (failed || carried.get("code").is_some());
    let (status, page) = match (ours, failed) {
        (false, _) => ("404 Not Found", String::new()),
        (true, true) => ("400 Bad Request", page("Not signed in", "The sign-in did not complete.")),
        (true, false) => ("200 OK", page("Signed in", signed_in)),
    };
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = sock.write_all(reply.as_bytes()).await;
    let _ = sock.shutdown().await;
    ours.then_some(carried)
}

/// The URL of the request on `sock`.
async fn read_target(sock: &mut TcpStream) -> Option<reqwest::Url> {
    let mut head = Vec::new();
    let mut part = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < MAX_HEAD {
        match sock.read(&mut part).await.ok()? {
            0 => break,
            n => head.extend_from_slice(&part[..n]),
        }
    }
    let head = String::from_utf8_lossy(&head);
    let target = head.lines().next()?.split(' ').nth(1)?;
    reqwest::Url::parse(&format!("http://127.0.0.1{target}")).ok()
}

fn page(heading: &str, text: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{heading}</title><style>\
         body{{font-family:system-ui,sans-serif;margin:4rem auto;max-width:32rem;padding:0 1rem;\
         background:#f4f1ea;color:#2b2a27}}h2{{font-weight:600}}</style></head><body>\
         <h2>{heading}</h2><p>{text}</p></body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn listener() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        (listener, base)
    }

    #[tokio::test]
    async fn a_silent_connection_does_not_hold_up_the_redirect() {
        let (listener, base) = listener().await;
        // A browser connects ahead of time and may never use the connection.
        let _silent = TcpStream::connect(base.trim_start_matches("http://")).await.unwrap();
        let browser = tokio::spawn(async move {
            let icon = reqwest::get(format!("{base}/favicon.ico")).await.unwrap().status();
            let page = reqwest::get(format!("{base}/callback?code=a%20b&state=s")).await.unwrap();
            (icon.as_u16(), page.status().as_u16(), page.text().await.unwrap())
        });
        let started = std::time::Instant::now();
        let got = redirect(listener, "/callback", "Close this tab.", Duration::from_secs(20)).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert_eq!((got.get("code"), got.get("state"), got.get("error")), (Some("a b"), Some("s"), None));
        let (icon, status, page) = browser.await.unwrap();
        assert_eq!((icon, status), (404, 200));
        assert!(page.contains("Close this tab."), "{page}");
    }

    #[tokio::test]
    async fn a_refusal_ends_the_wait_and_silence_times_out() {
        let (refusing, base) = listener().await;
        let browser =
            tokio::spawn(
                async move { reqwest::get(format!("{base}/cb?error=access_denied")).await.unwrap() },
            );
        let got = redirect(refusing, "/cb", "", Duration::from_secs(20)).await.unwrap();
        assert_eq!(got.get("error"), Some("access_denied"));
        assert_eq!(browser.await.unwrap().status().as_u16(), 400);
        let (silent, _) = listener().await;
        assert_eq!(redirect(silent, "/cb", "", Duration::from_millis(50)).await, None);
    }
}
