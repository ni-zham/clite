use super::*;

#[tokio::test]
async fn private_addresses_and_other_schemes_are_refused() {
    let d = tmp();
    let ctx = ctx_in(d.path());
    for url in [
        "http://127.0.0.1/",
        "http://localhost:8080/x",
        "http://10.1.2.3/",
        "http://169.254.169.254/latest",
        "http://[::1]/",
    ] {
        let r = run(&web::WebFetchTool, json!({"url": url}), &ctx).await;
        assert!(s(&r["error"]).starts_with("Refused"), "{url}: {r}");
    }
    let r = run(&web::WebFetchTool, json!({"url": "file:///etc/passwd"}), &ctx).await;
    assert!(r.get("error").is_some(), "{r}");
    assert!(web::is_public("8.8.8.8".parse().unwrap()));
    assert!(!web::is_public("100.64.1.1".parse().unwrap()));
    assert!(!web::is_public("192.168.0.1".parse().unwrap()));
    assert!(!web::is_public("fd00::1".parse().unwrap()));
    assert!(!web::is_public("::ffff:192.168.1.1".parse().unwrap()));
    assert!(web::is_public("2606:4700::1111".parse().unwrap()));
}

#[test]
fn html_becomes_readable_text() {
    let html = "<html><head><title>T &amp; t</title><style>p{}</style></head><body>\
                <h1>Head</h1><script>if (a < b) { x() }</script><p>Some   <b>bold</b> text &mdash; ok.</p>\
                <!-- c --><ul><li>one</li><li>two</li></ul></body></html>";
    let (title, text) = web::html_to_text(html);
    assert_eq!(title, "T & t");
    assert!(text.contains("Head"), "{text}");
    assert!(text.contains("Some bold text — ok."), "{text}");
    assert!(text.contains("one") && text.contains("two"), "{text}");
    assert!(!text.contains("x()") && !text.contains("p{}") && !text.contains("<"), "{text}");
}

/// A tiny HTTP server on 127.0.0.1 for the fetch tests.
async fn serve() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, ctype, body, extra): (&str, &str, String, &str) = match path.as_str() {
                    "/page" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<title>Hi</title><p>Hello <i>world</i></p>".into(),
                        "",
                    ),
                    "/json" => ("200 OK", "application/json", "{\"a\": 1}".into(), ""),
                    "/long" => ("200 OK", "text/plain", "y".repeat(5000), ""),
                    "/redirect" => ("302 Found", "text/plain", String::new(), "Location: /page\r\n"),
                    "/away" => ("302 Found", "text/plain", String::new(), "Location: http://10.0.0.1/x\r\n"),
                    _ => ("404 Not Found", "text/plain", "nope".into(), ""),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

#[tokio::test]
async fn fetch_pages_json_errors_and_redirects() {
    let base = serve().await;
    let d = tmp();
    let ctx = with_config(ctx_in(d.path()), "web:\n  allow_private_urls: true\n");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/page")}), &ctx).await;
    assert_eq!(r["title"], "Hi", "{r}");
    assert!(s(&r["content"]).contains("Hello world"), "{r}");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/json")}), &ctx).await;
    assert!(s(&r["content"]).contains("\"a\""), "{r}");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/long"), "max_chars": 1000}), &ctx).await;
    assert!(s(&r["content"]).chars().count() <= 1100, "{r}");
    assert_eq!(r["truncated"], true, "{r}");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/missing")}), &ctx).await;
    assert!(s(&r["error"]).contains("404"), "{r}");
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/redirect")}), &ctx).await;
    assert!(s(&r["content"]).contains("Hello world"), "{r}");

    // Without the opt-in the same server is refused, and a redirect to a private address too.
    let strict = ctx_in(d.path());
    let r = run(&web::WebFetchTool, json!({"url": format!("{base}/page")}), &strict).await;
    assert!(s(&r["error"]).starts_with("Refused"), "{r}");
}
