//! A small HTTP/1.1 client on one connection at a time (plain TCP or rustls).
//!
//! NTLM authenticates a connection, not a request: its NEGOTIATE and AUTHENTICATE must travel
//! on the same TCP connection, and a sealed session lives as long as that connection. A pooled
//! client may open a second connection between two requests, so WinRM keeps its own: every
//! request goes on [`Http::post`]'s one connection, and [`Http::generation`] tells the caller
//! when a new one was opened (and its NTLM handshake must be done again).

use std::sync::Arc;
use std::time::Duration;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use tokio_rustls::rustls::{DigitallySignedStruct, SignatureScheme};

/// Headers above this size, or a body above [`MAX_BODY`], end the connection.
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY: usize = 64 * 1024 * 1024;

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// A response: status, headers (lower-case names), body.
#[derive(Debug, Default)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    pub fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers.iter().filter(move |(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

/// How the server's certificate is trusted.
#[derive(Debug, Clone, Default)]
pub struct Trust {
    /// A PEM file of certificates to trust (else the system roots).
    pub ca_file: String,
    /// The SHA-256 of the one certificate to accept (hex, colons allowed), checked instead of a
    /// chain: the usual way to trust a host's self-signed certificate.
    pub sha256: String,
}

struct Connection {
    io: BufReader<Box<dyn Stream>>,
    peer_certificate: Option<Vec<u8>>,
}

/// One server, one connection.
pub struct Http {
    host: String,
    port: u16,
    tls: Option<(Arc<rustls::ClientConfig>, ServerName<'static>)>,
    connection: Option<Connection>,
    generation: u64,
}

impl Http {
    /// A client for `host:port`; `tls` makes it HTTPS.
    pub fn new(host: &str, port: u16, tls: Option<&Trust>) -> Result<Http, String> {
        let tls = match tls {
            None => None,
            Some(trust) => {
                let name = host.trim_start_matches('[').trim_end_matches(']').to_string();
                let server_name = ServerName::try_from(name.clone())
                    .map_err(|_| format!("{name:?} is not a valid TLS server name"))?;
                Some((client_config(trust)?, server_name))
            }
        };
        Ok(Http { host: host.to_string(), port, tls, connection: None, generation: 0 })
    }

    /// Counts the connections opened so far; changes when a new one replaces the old.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The DER of the server's certificate on the current connection (HTTPS).
    pub fn peer_certificate(&self) -> Option<&[u8]> {
        self.connection.as_ref().and_then(|c| c.peer_certificate.as_deref())
    }

    /// Drop the connection (after a request was abandoned half way).
    pub fn reset(&mut self) {
        self.connection = None;
    }

    async fn connect(&mut self) -> Result<(), String> {
        let address = format!("{}:{}", self.host.trim_start_matches('[').trim_end_matches(']'), self.port);
        let tcp = tokio::time::timeout(Duration::from_secs(20), TcpStream::connect(&address))
            .await
            .map_err(|_| "the connection timed out".to_string())?
            .map_err(|e| e.to_string())?;
        let _ = tcp.set_nodelay(true);
        let (stream, peer_certificate): (Box<dyn Stream>, _) = match &self.tls {
            None => (Box::new(tcp), None),
            Some((config, name)) => {
                let connector = tokio_rustls::TlsConnector::from(config.clone());
                let tls = tokio::time::timeout(Duration::from_secs(20), connector.connect(name.clone(), tcp))
                    .await
                    .map_err(|_| "the TLS handshake timed out".to_string())?
                    .map_err(|e| format!("TLS: {e}"))?;
                let certificate =
                    tls.get_ref().1.peer_certificates().and_then(|c| c.first()).map(|c| c.as_ref().to_vec());
                (Box::new(tls), certificate)
            }
        };
        self.connection = Some(Connection { io: BufReader::new(stream), peer_certificate });
        self.generation += 1;
        Ok(())
    }

    /// Open the connection if there is none (so its certificate is known before a request).
    pub async fn ensure_connected(&mut self) -> Result<(), String> {
        if self.connection.is_none() {
            self.connect().await?;
        }
        Ok(())
    }

    /// POST `body` to `path` with `headers` on the connection (opened when there is none) and
    /// read the whole answer. A failure drops the connection.
    pub async fn post(
        &mut self,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<Response, String> {
        self.ensure_connected().await?;
        let host_header = if self.port == 80 || self.port == 443 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let mut head = format!(
            "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: clite-rust WinRM\r\n\
             Connection: Keep-Alive\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let connection = self.connection.as_mut().expect("connected");
        let exchange = async {
            let stream = connection.io.get_mut();
            stream.write_all(head.as_bytes()).await.map_err(|e| e.to_string())?;
            stream.write_all(body).await.map_err(|e| e.to_string())?;
            stream.flush().await.map_err(|e| e.to_string())?;
            read_response(&mut connection.io).await
        };
        let result = match tokio::time::timeout(timeout, exchange).await {
            Ok(result) => result,
            Err(_) => Err(format!("no answer within {}s", timeout.as_secs())),
        };
        match result {
            Ok((response, keep)) => {
                if !keep {
                    self.connection = None;
                }
                Ok(response)
            }
            Err(e) => {
                self.connection = None;
                Err(e)
            }
        }
    }
}

/// Read one response; `true` when the connection may carry another.
async fn read_response(io: &mut BufReader<Box<dyn Stream>>) -> Result<(Response, bool), String> {
    let mut line = String::new();
    let mut header_bytes = 0usize;
    read_line(io, &mut line, &mut header_bytes).await?;
    let mut parts = line.trim_end().splitn(3, ' ');
    let version = parts.next().unwrap_or_default().to_string();
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("not an HTTP answer: {:?}", line.trim_end()))?;
    let mut headers = Vec::new();
    loop {
        read_line(io, &mut line, &mut header_bytes).await?;
        let text = line.trim_end();
        if text.is_empty() {
            break;
        }
        if let Some((k, v)) = text.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let response = Response { status, headers, body: Vec::new() };
    let mut keep = version != "HTTP/1.0";
    if let Some(connection) = response.header("connection") {
        keep = !connection.eq_ignore_ascii_case("close");
    }
    let chunked =
        response.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let length = response.header("content-length").and_then(|v| v.parse::<usize>().ok());
    let mut body = Vec::new();
    if chunked {
        loop {
            read_line(io, &mut line, &mut header_bytes).await?;
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| "a malformed chunk".to_string())?;
            if size == 0 {
                // Trailers, up to the empty line.
                loop {
                    read_line(io, &mut line, &mut header_bytes).await?;
                    if line.trim_end().is_empty() {
                        break;
                    }
                }
                break;
            }
            if body.len() + size > MAX_BODY {
                return Err("the answer is too large".into());
            }
            let start = body.len();
            body.resize(start + size, 0);
            io.read_exact(&mut body[start..]).await.map_err(|e| e.to_string())?;
            read_line(io, &mut line, &mut header_bytes).await?;
        }
    } else if let Some(length) = length {
        if length > MAX_BODY {
            return Err("the answer is too large".into());
        }
        body.resize(length, 0);
        io.read_exact(&mut body).await.map_err(|e| e.to_string())?;
    } else if status != 204 && status != 304 && !(100..200).contains(&status) {
        // No length: the body runs to the end of the connection.
        io.take(MAX_BODY as u64).read_to_end(&mut body).await.map_err(|e| e.to_string())?;
        keep = false;
    }
    Ok((Response { body, ..response }, keep))
}

/// One line into `line`; `seen` counts the bytes of lines read so far, which are capped.
async fn read_line(
    io: &mut BufReader<Box<dyn Stream>>,
    line: &mut String,
    seen: &mut usize,
) -> Result<(), String> {
    line.clear();
    let n =
        (&mut *io).take((MAX_HEADER_BYTES + 2) as u64).read_line(line).await.map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("the connection was closed".into());
    }
    *seen += n;
    if *seen > MAX_HEADER_BYTES * 4 || !line.ends_with('\n') {
        return Err("the answer's headers are too large".into());
    }
    Ok(())
}

fn provider() -> Arc<CryptoProvider> {
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

/// The TLS configuration for `trust`.
fn client_config(trust: &Trust) -> Result<Arc<rustls::ClientConfig>, String> {
    let provider = provider();
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?;
    let pin = trust.sha256.replace([':', ' '], "").to_ascii_lowercase();
    if !pin.is_empty() {
        if pin.len() != 64 || !pin.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("cert_sha256 must be the 64 hex digits of a SHA-256".into());
        }
        let verifier = Pinned { sha256: pin, algorithms: provider.signature_verification_algorithms };
        return Ok(Arc::new(
            builder.dangerous().with_custom_certificate_verifier(Arc::new(verifier)).with_no_client_auth(),
        ));
    }
    let mut roots = rustls::RootCertStore::empty();
    if !trust.ca_file.trim().is_empty() {
        let path = super::super::client::expand_user(trust.ca_file.trim());
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&path)
            .map_err(|e| format!("could not read ca_cert {path}: {e}"))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("could not read ca_cert {path}: {e}"))?;
        if certs.is_empty() {
            return Err(format!("ca_cert {path} holds no certificate"));
        }
        for cert in certs {
            roots.add(cert).map_err(|e| format!("ca_cert {path} is not usable: {e}"))?;
        }
    } else {
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        if roots.is_empty() {
            return Err(
                "no system CA certificates were found; set ca_cert or cert_sha256 for this host".into()
            );
        }
    }
    Ok(Arc::new(builder.with_root_certificates(roots).with_no_client_auth()))
}

/// Accepts the one certificate whose SHA-256 is pinned, and still checks that the handshake is
/// signed by it.
#[derive(Debug)]
struct Pinned {
    sha256: String,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = Sha256::digest(end_entity.as_ref());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        if hex == self.sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "the host's certificate (SHA-256 {hex}) is not the pinned one"
            )))
        }
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
