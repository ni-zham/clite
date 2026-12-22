//! Starting the server: bind, announce readiness, serve (port of `server/run.py`).
//!
//! The contract with whoever spawned this process (the desktop app, a script, a test):
//!
//! - the session token comes from `CLITE_SESSION_TOKEN` when it is set, so the parent already
//!   knows it and it never appears on a command line; otherwise one is made and, for a person
//!   at a terminal, printed inside the dashboard URL;
//! - once the socket is bound, exactly one line `CLITE_BACKEND_READY port=<n>` goes to stdout.
//!   With port 0 this is how the parent learns the port;
//! - with `CLITE_SERVE_UNTIL_STDIN_CLOSES` beside the token the server stops when its standard
//!   input closes: the parent wants that, or it died.

use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls;
use tokio_rustls::server::TlsStream;

use clite_core::process::stop_requested;
use clite_rpc::Hub;
use tokio_util::sync::CancellationToken;

use crate::app::{AppOptions, Peer};
use crate::tokens::new_secret;

pub const BACKEND_READY_SENTINEL: &str = "CLITE_BACKEND_READY";
pub const SESSION_TOKEN_ENV: &str = "CLITE_SESSION_TOKEN";
pub const UNTIL_STDIN_ENV: &str = "CLITE_SERVE_UNTIL_STDIN_CLOSES";
const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub host: String,
    pub port: u16,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Bind beyond loopback without TLS anyway.
    pub insecure: bool,
    pub open_browser: bool,
    pub platform: String,
    pub dashboard_dir: Option<PathBuf>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        ServeOptions {
            host: "127.0.0.1".into(),
            port: 0,
            tls_cert: None,
            tls_key: None,
            insecure: false,
            open_browser: false,
            platform: "desktop".into(),
            dashboard_dir: None,
        }
    }
}

/// Why binding to `host` must not happen, or None when it may.
///
/// Anything but loopback is reachable by whoever shares the network, and the token would
/// travel in clear text. So a wider bind needs TLS, or the user saying out loud that they know.
pub fn bind_refusal(host: &str, tls: bool, insecure: bool) -> Option<String> {
    if LOOPBACK.contains(&host) || tls || insecure {
        return None;
    }
    Some(format!(
        "refusing to listen on {host} without TLS: the session token would cross the network in clear \
         text. Pass --tls-cert and --tls-key, or --insecure if you know what you are doing (a reverse \
         proxy that terminates TLS in front of a loopback bind is the usual answer)."
    ))
}

pub fn display_host(host: &str) -> &str {
    if host == "0.0.0.0" || host == "::" { "127.0.0.1" } else { host }
}

/// The dashboard URL. The token rides in the fragment: it is never sent to a server or logged.
pub fn dashboard_url(host: &str, port: u16, token: &str, scheme: &str) -> String {
    let host = display_host(host);
    let host = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
    format!("{scheme}://{host}:{port}/#token={token}")
}

impl Connected<IncomingStream<'_, TcpListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

impl Connected<IncomingStream<'_, TlsListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, TlsListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

/// A TCP listener whose connections are TLS. Handshakes run on their own tasks, so one slow
/// client cannot hold up everyone else's accept.
pub struct TlsListener {
    local: SocketAddr,
    ready: tokio::sync::mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
}

impl TlsListener {
    pub fn new(listener: TcpListener, acceptor: TlsAcceptor) -> std::io::Result<Self> {
        let local = listener.local_addr()?;
        let (tx, ready) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let (stream, peer) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(e) => {
                        tracing::warn!("accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                if tx.is_closed() {
                    break;
                }
                let (acceptor, tx) = (acceptor.clone(), tx.clone());
                tokio::spawn(async move {
                    match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
                        Ok(Ok(tls)) => {
                            let _ = tx.send((tls, peer)).await;
                        }
                        Ok(Err(e)) => tracing::debug!("TLS handshake with {peer} failed: {e}"),
                        Err(_) => tracing::debug!("TLS handshake with {peer} timed out"),
                    }
                });
            }
        });
        Ok(TlsListener { local, ready })
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(accepted) => accepted,
            // The accept loop never ends while this listener lives.
            None => std::future::pending().await,
        }
    }
    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local)
    }
}

/// A TLS acceptor from PEM files.
pub fn tls_acceptor(cert: &std::path::Path, key: &std::path::Path) -> anyhow::Result<TlsAcceptor> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|e| anyhow::anyhow!("could not read the certificate {}: {e}", cert.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| anyhow::anyhow!("could not read the certificate {}: {e}", cert.display()))?;
    if certs.is_empty() {
        anyhow::bail!("no certificate in {}", cert.display());
    }
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| anyhow::anyhow!("could not read the private key {}: {e}", key.display()))?;
    // ring, the provider the HTTP client already links; its key exchange lacks the
    // post-quantum hybrid, which only matters against a recording adversary.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Serve until the process is asked to stop. Returns the process exit code.
pub async fn serve(hub: Arc<Hub>, options: ServeOptions) -> anyhow::Result<i32> {
    let tls = match (&options.tls_cert, &options.tls_key) {
        (Some(cert), Some(key)) => Some(tls_acceptor(cert, key)?),
        (None, None) => None,
        _ => {
            eprintln!("--tls-cert and --tls-key go together.");
            return Ok(2);
        }
    };
    if let Some(refusal) = bind_refusal(&options.host, tls.is_some(), options.insecure) {
        eprintln!("{refusal}");
        return Ok(2);
    }
    let inherited = std::env::var(SESSION_TOKEN_ENV).map(|t| t.trim().to_string()).unwrap_or_default();
    let token = if inherited.is_empty() { new_secret() } else { inherited.clone() };
    // Whoever has it runs the agent: the agent's own commands and answers must not show it.
    clite_core::credentials::register(&token);
    let owned = !inherited.is_empty() && std::env::var_os(UNTIL_STDIN_ENV).is_some();
    let bind_host = options.host.trim_start_matches('[').trim_end_matches(']').to_string();
    let listener = TcpListener::bind((bind_host.as_str(), options.port)).await?;
    let port = listener.local_addr()?.port();
    // Before the ready line: a client that reacts to it may ask for the pages right away.
    let plugin_origin =
        crate::plugin_pages::start(&bind_host, &hub.factory.paths(), &hub.factory.config()).await?;
    let state = crate::app::state(
        hub.clone(),
        AppOptions {
            token: token.clone(),
            bind_host: bind_host.clone(),
            platform: options.platform.clone(),
            dashboard_dir: options.dashboard_dir.clone(),
            throttle: None,
            plugin_origin: plugin_origin.unwrap_or_default(),
            ping_every: None,
        },
    )?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{BACKEND_READY_SENTINEL} port={port}")?;
        out.flush()?;
    }
    let url = dashboard_url(&bind_host, port, &token, scheme);
    if inherited.is_empty() {
        if std::io::stderr().is_terminal() {
            // Nobody handed us a token and a person is watching: show them how to get in.
            eprintln!("Dashboard: {url}");
        } else {
            // A service: stderr goes to a log others may read, and this token runs the agent.
            eprintln!(
                "Dashboard: {scheme}://{}:{port}/ (session token not shown outside a terminal; create one \
                 with: clite-rust serve token create <name>)",
                display_host(&bind_host)
            );
        }
    }
    if !LOOPBACK.contains(&bind_host.as_str()) {
        eprintln!(
            "WARNING: listening on {bind_host}. Anyone who can reach this port and has the token controls the agent."
        );
    }
    if options.open_browser {
        open_browser(&url);
    }
    let stopping = CancellationToken::new();
    let service = crate::app::router(state.clone()).into_make_service_with_connect_info::<Peer>();
    let served = async {
        let stopping = stopping.clone().cancelled_owned();
        match tls {
            Some(acceptor) => {
                axum::serve(TlsListener::new(listener, acceptor)?, service)
                    .with_graceful_shutdown(stopping)
                    .await
            }
            None => axum::serve(listener, service).with_graceful_shutdown(stopping).await,
        }
    };
    tokio::pin!(served);
    let stop = async {
        tokio::select! {
            _ = stop_requested() => {}
            _ = stdin_closed(), if owned => {}
        }
    };
    tokio::select! {
        result = &mut served => result?,
        _ = stop => {
            stopping.cancel();
            // The turns that run are stopped and stored, while their clients can still hear of
            // it. Open sockets may hold a graceful stop forever, so they get a moment only.
            let end = async {
                tokio::join!(
                    hub.shut_down(),
                    state.calls.shut_down(),
                    tokio::time::timeout(Duration::from_secs(3), &mut served)
                )
            };
            tokio::select! {
                _ = end => {}
                _ = stop_requested() => {} // asked twice: now
            }
        }
    }
    Ok(0)
}

/// Wait until nobody holds the other end of our standard input any more.
async fn stdin_closed() {
    let (closed, wait) = tokio::sync::oneshot::channel();
    // A thread of its own: the runtime would wait for the read when it ends.
    let reader = std::thread::Builder::new().name("stdin".into()).spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = closed.send(());
    });
    if reader.is_err() || wait.await.is_err() {
        std::future::pending::<()>().await
    }
}

fn open_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}
