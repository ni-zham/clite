//! A WinRM host for tests: plain HTTP on 127.0.0.1, NTLM per connection with every message
//! sealed (as a default Windows listener on 5985 is), and a "Windows" that understands only
//! the scripts [`crate::environments::windows`] sends: it runs a command by echoing it, and
//! keeps files in memory.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use once_cell::sync::Lazy;
use regex::Regex;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::ntlm;

pub const USER: &str = "TESTDOMAIN\\tester";
pub const PASSWORD: &str = "correct horse";
const SERVER_CHALLENGE: [u8; 8] = *b"\x01\x23\x45\x67\x89\xab\xcd\xef";

/// What the host saw and holds.
#[derive(Default)]
pub struct Host {
    /// Files by path, as the scripts name them.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Commands run (decoded from the command scripts).
    pub commands: Vec<String>,
    /// SOAP actions received, in order (the last path segment).
    pub actions: Vec<String>,
    /// Handshakes completed.
    pub logins: usize,
    /// Every request body as it crossed the wire.
    pub wire: Vec<Vec<u8>>,
    /// HTTPS: handshakes whose NTLM response was bound to this host's certificate.
    pub bound_logins: usize,
    /// The commands started: their stdin so far and whether they ran. Like a real host, they
    /// belong to the shell, not to the connection.
    commands_started: BTreeMap<String, (Vec<u8>, bool)>,
}

/// A running mock host: its port and its state.
pub struct Mock {
    pub port: u16,
    pub host: Arc<Mutex<Host>>,
}

/// Start the host on the WinRM test runtime (plain HTTP, sealed messages).
pub fn start() -> Mock {
    serve(None)
}

/// Start the host over HTTPS with a self-signed certificate for 127.0.0.1; returns the host
/// and the certificate's DER. Messages are plain SOAP inside TLS.
pub fn start_tls() -> (Mock, Vec<u8>) {
    let key = rcgen::KeyPair::generate().unwrap();
    let params = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    let cert = params.self_signed(&key).unwrap();
    let der = cert.der().to_vec();
    #[allow(deprecated)]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls_pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        )
        .unwrap();
    (serve(Some((Arc::new(config), der.clone()))), der)
}

fn serve(tls: Option<(Arc<tokio_rustls::rustls::ServerConfig>, Vec<u8>)>) -> Mock {
    let host = Arc::new(Mutex::new(Host::default()));
    let shared = host.clone();
    let port = super::block_on_runtime(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = shared.clone();
                match &tls {
                    None => {
                        tokio::spawn(connection(stream, shared, None));
                    }
                    Some((config, der)) => {
                        let acceptor = tokio_rustls::TlsAcceptor::from(config.clone());
                        let der = der.clone();
                        tokio::spawn(async move {
                            if let Ok(stream) = acceptor.accept(stream).await {
                                connection(stream, shared, Some(der)).await;
                            }
                        });
                    }
                }
            }
        });
        port
    })
    .unwrap();
    Mock { port, host }
}

struct Request {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

async fn read_request<S: AsyncRead + AsyncWrite + Unpin>(reader: &mut BufReader<S>) -> Option<Request> {
    let mut line = String::new();
    if reader.read_line(&mut line).await.ok()? == 0 {
        return None;
    }
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.ok()?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (k, v) = line.split_once(':')?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let length: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await.ok()?;
    Some(Request { headers, body })
}

async fn respond<S: AsyncRead + AsyncWrite + Unpin>(
    writer: &mut BufReader<S>,
    status: &str,
    headers: &[(&str, String)],
    body: &[u8],
) {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let stream = writer.get_mut();
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

async fn connection<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    host: Arc<Mutex<Host>>,
    certificate: Option<Vec<u8>>,
) {
    let mut io = BufReader::new(stream);
    let mut session: Option<ntlm::NtlmSession> = None;
    while let Some(request) = read_request(&mut io).await {
        host.lock().unwrap().wire.push(request.body.clone());
        if let Some(token) = request.header("authorization").and_then(|v| v.strip_prefix("Negotiate ")) {
            let message = BASE64.decode(token).unwrap_or_default();
            if message.get(8) == Some(&1) {
                let challenge = ntlm::server::challenge(SERVER_CHALLENGE, Some(133_000_000_000_000_000));
                let header = ("WWW-Authenticate", format!("Negotiate {}", BASE64.encode(challenge)));
                respond(&mut io, "401 Unauthorized", &[header], b"").await;
                continue;
            }
            match ntlm::server::accept(&message, SERVER_CHALLENGE, PASSWORD) {
                Ok((_, accepted)) => {
                    session = Some(accepted);
                    {
                        let mut host = host.lock().unwrap();
                        host.logins += 1;
                        if let Some(der) = &certificate {
                            let expected =
                                ntlm::channel_bindings_hash(Some(&ntlm::tls_server_end_point(der)));
                            if message.windows(16).any(|w| w == expected) {
                                host.bound_logins += 1;
                            }
                        }
                    }
                    respond(&mut io, "200 OK", &[], b"").await;
                }
                Err(_) => respond(&mut io, "401 Unauthorized", &[], b"").await,
            }
            continue;
        }
        let Some(server) = session.as_mut() else {
            respond(&mut io, "401 Unauthorized", &[("WWW-Authenticate", "Negotiate".into())], b"").await;
            continue;
        };
        let sealed = request.header("content-type").is_some_and(|v| v.starts_with("multipart/encrypted"));
        if certificate.is_some() {
            // HTTPS: TLS carries the messages as they are.
            let answer = handle(&String::from_utf8_lossy(&request.body), &host);
            let content_type = ("Content-Type", "application/soap+xml;charset=UTF-8".to_string());
            respond(&mut io, "200 OK", &[content_type], answer.as_bytes()).await;
            continue;
        }
        if !sealed {
            respond(&mut io, "400 Bad Request", &[], b"unsealed message").await;
            continue;
        }
        let Ok(xml) = server_unseal(server, &request.body) else {
            respond(&mut io, "401 Unauthorized", &[], b"").await;
            continue;
        };
        let answer = handle(&String::from_utf8_lossy(&xml), &host);
        let body = server_seal(server, answer.as_bytes());
        let content_type = (
            "Content-Type",
            "multipart/encrypted;protocol=\"application/HTTP-SPNEGO-session-encrypted\";boundary=\"Encrypted Boundary\""
                .to_string(),
        );
        respond(&mut io, "200 OK", &[content_type], &body).await;
    }
}

/// The client's sealing and unsealing work for the server too: only the keys differ.
fn server_unseal(session: &mut ntlm::NtlmSession, body: &[u8]) -> Result<Vec<u8>, String> {
    super::unseal(session, body)
}

fn server_seal(session: &mut ntlm::NtlmSession, xml: &[u8]) -> Vec<u8> {
    super::seal(session, xml)
}

fn envelope(body: &str) -> String {
    format!(
        "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
         xmlns:rsp=\"http://schemas.microsoft.com/wbem/wsman/1/windows/shell\"><s:Header/><s:Body>{body}</s:Body></s:Envelope>"
    )
}

static COMMAND_ID: Lazy<Regex> = Lazy::new(|| Regex::new(r#"CommandId="([^"]+)""#).unwrap());
static STDIN: Lazy<Regex> = Lazy::new(|| Regex::new(r#"Name="stdin"[^>]*>([^<]*)<"#).unwrap());

fn handle(xml: &str, host: &Arc<Mutex<Host>>) -> String {
    let action = ["Create", "Command", "Send", "Receive", "Signal", "Delete"]
        .into_iter()
        .find(|a| xml.contains(&format!("/{a}</")))
        .unwrap_or("?");
    host.lock().unwrap().actions.push(action.to_string());
    let mut commands = std::mem::take(&mut host.lock().unwrap().commands_started);
    let answer = answer(action, xml, host, &mut commands);
    host.lock().unwrap().commands_started = commands;
    answer
}

fn answer(
    action: &str,
    xml: &str,
    host: &Arc<Mutex<Host>>,
    commands: &mut BTreeMap<String, (Vec<u8>, bool)>,
) -> String {
    match action {
        "Create" => envelope("<rsp:Shell><rsp:ShellId>SHELL-1</rsp:ShellId></rsp:Shell>"),
        "Command" => {
            let id = format!("CMD-{}", commands.len() + 1);
            commands.insert(id.clone(), (Vec::new(), false));
            envelope(&format!(
                "<rsp:CommandResponse><rsp:CommandId>{id}</rsp:CommandId></rsp:CommandResponse>"
            ))
        }
        "Send" => {
            let id = COMMAND_ID.captures(xml).map(|c| c[1].to_string()).unwrap_or_default();
            let data =
                STDIN.captures(xml).map(|c| BASE64.decode(&c[1]).unwrap_or_default()).unwrap_or_default();
            if let Some((stdin, _)) = commands.get_mut(&id) {
                stdin.extend_from_slice(&data);
            }
            envelope("<rsp:SendResponse/>")
        }
        "Receive" => {
            let id = COMMAND_ID.captures(xml).map(|c| c[1].to_string()).unwrap_or_default();
            let Some((stdin, ran)) = commands.get_mut(&id) else {
                return envelope("<s:Fault><s:Code><s:Value>s:Sender</s:Value></s:Code></s:Fault>");
            };
            if *ran {
                return envelope("<s:Fault><s:Code><s:Value>s:Sender</s:Value></s:Code></s:Fault>");
            }
            *ran = true;
            let (stdout, stderr, code) = run(&String::from_utf8_lossy(stdin), host);
            envelope(&format!(
                "<rsp:ReceiveResponse><rsp:Stream Name=\"stdout\" CommandId=\"{id}\">{}</rsp:Stream>\
                 <rsp:Stream Name=\"stderr\" CommandId=\"{id}\">{}</rsp:Stream>\
                 <rsp:CommandState CommandId=\"{id}\" State=\"http://schemas.microsoft.com/wbem/wsman/1/windows/shell/CommandState/Done\">\
                 <rsp:ExitCode>{code}</rsp:ExitCode></rsp:CommandState></rsp:ReceiveResponse>",
                BASE64.encode(stdout),
                BASE64.encode(stderr)
            ))
        }
        _ => envelope(""),
    }
}

static PATH: Lazy<Regex> = Lazy::new(|| Regex::new(r"\$(?:p|root)=P '((?:[^']|'')*)'").unwrap());
static COMMAND: Lazy<Regex> = Lazy::new(|| Regex::new(r"FromBase64String\('([A-Za-z0-9+/=]*)'\)").unwrap());

/// "Run" a script: `(stdout, stderr, exit code)`.
fn run(stdin: &str, host: &Arc<Mutex<Host>>) -> (Vec<u8>, Vec<u8>, i32) {
    let mut lines = stdin.lines();
    let script = String::from_utf8(BASE64.decode(lines.next().unwrap_or_default()).unwrap_or_default())
        .unwrap_or_default();
    let data = BASE64.decode(lines.collect::<String>()).unwrap_or_default();
    let mut host = host.lock().unwrap();
    if !script.contains("'clite-answer'") {
        let command = COMMAND
            .captures(&script)
            .map(|c| String::from_utf8(BASE64.decode(&c[1]).unwrap_or_default()).unwrap_or_default())
            .unwrap_or_default();
        host.commands.push(command.clone());
        if command == "fail" {
            let clixml = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">\
                          <S S=\"Error\">it failed_x000D__x000A_</S></Objs>";
            return (b"partial\r\n".to_vec(), clixml.as_bytes().to_vec(), 3);
        }
        return (format!("ran: {command}\r\n").into_bytes(), Vec::new(), 0);
    }
    let path = PATH.captures(&script).map(|c| c[1].replace("''", "'")).unwrap_or_default();
    let ok = |answer: String| (format!("clite-answer\r\n{answer}").into_bytes(), Vec::new(), 0);
    let fail =
        |message: &str| (b"clite-answer\r\n".to_vec(), format!("clite-error: {message}\r\n").into_bytes(), 1);
    let is_dir = |files: &BTreeMap<String, Vec<u8>>, p: &str| {
        let prefix = format!("{}\\", p.trim_end_matches('\\'));
        files.keys().any(|k| k.starts_with(&prefix))
    };
    if script.contains("Collections.Stack") {
        let prefix = format!("{}\\", path.trim_end_matches('\\'));
        let found: Vec<String> = host.files.keys().filter(|k| k.starts_with(&prefix)).cloned().collect();
        return ok(found.iter().map(|f| format!("{f}\r\n")).collect());
    }
    if script.contains("FromBase64String($global:CliteData)") {
        if is_dir(&host.files, &path) {
            return fail("it is a directory");
        }
        host.files.insert(path, data);
        return ok("ok\r\n".into());
    }
    if script.contains("[IO.File]::Delete($p)}") && !script.contains("CliteData") {
        host.files.remove(&path);
        return ok("ok\r\n".into());
    }
    if script.contains("GetFileSystemInfos()){") {
        let prefix = format!("{}\\", path.trim_end_matches('\\'));
        let mut out = String::new();
        let mut dirs = std::collections::BTreeSet::new();
        for (k, v) in &host.files {
            if let Some(rest) = k.strip_prefix(&prefix) {
                match rest.split_once('\\') {
                    Some((dir, _)) => {
                        dirs.insert(dir.to_string());
                    }
                    None => out.push_str(&format!("f\t{}\t{rest}\r\n", v.len())),
                }
            }
        }
        for d in dirs {
            out.push_str(&format!("d\t0\t{d}\r\n"));
        }
        return ok(out);
    }
    if script.contains("\"file $($f.Length)\"") {
        return match host.files.get(&path) {
            None if is_dir(&host.files, &path) => fail("it is a directory"),
            None => ok("missing\r\n".into()),
            Some(bytes) => ok(format!("file {}\r\n{}\r\n", bytes.len(), BASE64.encode(bytes))),
        };
    }
    if script.contains("'missing'}") {
        return match host.files.get(&path) {
            Some(bytes) => ok(format!("file {}\r\n", bytes.len())),
            None if is_dir(&host.files, &path) => ok("dir\r\n".into()),
            None => ok("missing\r\n".into()),
        };
    }
    if script.contains("\"$n\";") {
        return match host.files.get(&path) {
            Some(bytes) => ok(format!("{}\r\n{}\r\n", bytes.len(), BASE64.encode(bytes))),
            None => fail("Could not find file"),
        };
    }
    fail("the mock does not know this script")
}
