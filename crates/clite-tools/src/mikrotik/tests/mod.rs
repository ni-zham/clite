//! Tests of the `mikrotik` tool. Nothing here reaches a real router: a fake RouterOS API server
//! (the word codec over tokio TCP, optionally TLS) and a fake REST server (axum) answer on
//! loopback, and every password is an obvious fake.

mod api;
mod classify;
mod codec;
mod rest;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use clite_core::{
    ActionReviewer, ApprovalChoice, ApprovalRequest, Approver, Config, Paths, PermissionMode, ReviewRequest,
    ReviewVerdict, ToolContext, async_trait,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;

use super::codec as wire;

pub(crate) const USER: &str = "clite";
pub(crate) const PASSWORD: &str = "fake-test-password-not-real";
pub(crate) const PASSWORD_ENV: &str = "CLITE_TEST_MIKROTIK_FAKE_PASSWORD";

// ── the fake user and reviewer ───────────────────────────────────────────────────────────

pub(crate) struct FakeUser {
    answer: ApprovalChoice,
    pub requests: Mutex<Vec<ApprovalRequest>>,
}

impl FakeUser {
    pub fn answering(answer: ApprovalChoice) -> Arc<FakeUser> {
        Arc::new(FakeUser { answer, requests: Mutex::new(Vec::new()) })
    }
    pub fn asked(&self) -> Vec<ApprovalRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Approver for FakeUser {
    async fn approve(&self, request: ApprovalRequest) -> ApprovalChoice {
        self.requests.lock().unwrap().push(request);
        self.answer
    }
}

pub(crate) struct FakeReviewer {
    verdict: ReviewVerdict,
    pub seen: Mutex<Vec<ReviewRequest>>,
}

impl FakeReviewer {
    pub fn new(verdict: ReviewVerdict) -> Arc<FakeReviewer> {
        Arc::new(FakeReviewer { verdict, seen: Mutex::new(Vec::new()) })
    }
}

#[async_trait]
impl ActionReviewer for FakeReviewer {
    async fn review(&self, request: ReviewRequest) -> ReviewVerdict {
        self.seen.lock().unwrap().push(request);
        self.verdict.clone()
    }
}

// ── a home with a config and a .env ──────────────────────────────────────────────────────

pub(crate) struct Home {
    pub dir: tempfile::TempDir,
    pub paths: Paths,
    pub config: Config,
}

impl Home {
    /// A home whose config lists `routers` (YAML under `mikrotik.routers`) and whose `.env`
    /// holds `password`.
    pub fn new(routers_yaml: &str, password: &str) -> Home {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure().unwrap();
        std::fs::write(paths.env_file(), format!("{PASSWORD_ENV}={password}\n")).unwrap();
        let config = Config::from_yaml(&format!(
            "approvals:\n  ask: all\nmikrotik:\n  timeout: 5\n  routers:\n{routers_yaml}"
        ))
        .unwrap();
        Home { dir, paths, config }
    }

    pub fn ctx(&self, mode: PermissionMode, user: &Arc<FakeUser>) -> ToolContext {
        let mut ctx = ToolContext::for_test(self.dir.path().to_path_buf(), self.paths.clone());
        ctx.config = Arc::new(self.config.clone());
        ctx.approver = user.clone() as Arc<dyn Approver>;
        ctx.mode = mode;
        ctx
    }

    pub fn auto(&self, user: &Arc<FakeUser>, reviewer: &Arc<FakeReviewer>) -> ToolContext {
        let mut ctx = self.ctx(PermissionMode::Auto, user);
        ctx.reviewer = Some(reviewer.clone() as Arc<dyn ActionReviewer>);
        ctx
    }
}

/// YAML for one router entry.
pub(crate) fn router_yaml(name: &str, addr: SocketAddr, transport: &str, extra: &[(&str, &str)]) -> String {
    let mut out = format!(
        "    {name}:\n      host: {}\n      port: {}\n      transport: {transport}\n      user: {USER}\n      password_env: {PASSWORD_ENV}\n",
        addr.ip(),
        addr.port()
    );
    for (k, v) in extra {
        out.push_str(&format!("      {k}: {v}\n"));
    }
    out
}

// ── the fake RouterOS API server ─────────────────────────────────────────────────────────

/// What the fake router saw.
#[derive(Default)]
pub(crate) struct ApiLog {
    pub sentences: Mutex<Vec<Vec<String>>>,
    pub connections: AtomicUsize,
}

impl ApiLog {
    /// The command words seen, login excluded.
    pub fn commands(&self) -> Vec<String> {
        self.sentences
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| s.first().cloned())
            .filter(|c| c != "/login")
            .collect()
    }
    pub fn sentence(&self, command: &str) -> Option<Vec<String>> {
        self.sentences
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.first().map(String::as_str) == Some(command))
            .cloned()
    }
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

fn s(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

fn interfaces() -> Vec<Vec<(String, String)>> {
    let row = |id: &str, name: &str, kind: &str, running: &str| {
        vec![
            (".id".to_string(), id.to_string()),
            ("name".to_string(), name.to_string()),
            ("type".to_string(), kind.to_string()),
            ("running".to_string(), running.to_string()),
        ]
    };
    vec![
        row("*1", "ether1", "ether", "true"),
        row("*2", "ether2", "ether", "false"),
        row("*3", "bridge1", "bridge", "true"),
    ]
}

fn attr<'a>(words: &'a [String], name: &str) -> Option<&'a str> {
    let prefix = format!("={name}=");
    words.iter().find_map(|w| w.strip_prefix(&prefix))
}

/// The challenge a router before 6.43 hands out (fixed, so the expected response is known).
pub(crate) const CHALLENGE: &str = "ebddd18303a54111e2dea05a92ab46b4";
/// `00` + MD5(0x00, PASSWORD, CHALLENGE's bytes), computed independently.
pub(crate) const CHALLENGE_RESPONSE: &str = "004357a52607a4963266d61d06c2260201";

/// The login of a router before 6.43: a challenge for any `/login` without a response, then
/// the response checked.
fn legacy_login(words: &[String], logged_in: &mut bool) -> Vec<Vec<String>> {
    match attr(words, "response") {
        None => vec![vec!["!done".into(), format!("=ret={CHALLENGE}")]],
        Some(response) if attr(words, "name") == Some(USER) && response == CHALLENGE_RESPONSE => {
            *logged_in = true;
            vec![s(&["!done"])]
        }
        Some(_) => vec![s(&["!trap", "=message=cannot log in"]), s(&["!done"])],
    }
}

/// The scripted answer to one sentence: the reply sentences, and whether to hang up after.
fn script(words: &[String], logged_in: &mut bool, legacy: bool) -> (Vec<Vec<String>>, bool) {
    let command = words.first().map(String::as_str).unwrap_or("");
    if command == "/login" && legacy {
        return (legacy_login(words, logged_in), false);
    }
    if command == "/login" {
        if attr(words, "name") == Some(USER) && attr(words, "password") == Some(PASSWORD) {
            *logged_in = true;
            return (vec![s(&["!done"])], false);
        }
        // A careless router that echoes what it got: the tool must still keep it out of view.
        let echoed =
            format!("=message=invalid user name or password ({})", attr(words, "password").unwrap_or(""));
        return (vec![vec!["!trap".into(), echoed], s(&["!done"])], false);
    }
    if !*logged_in {
        return (vec![s(&["!fatal", "not logged in"])], true);
    }
    match command {
        "/interface/print" => {
            let queries: Vec<(String, String)> = words
                .iter()
                .filter_map(|w| w.strip_prefix('?'))
                .filter_map(|q| q.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let proplist: Option<Vec<String>> =
                attr(words, ".proplist").map(|p| p.split(',').map(String::from).collect());
            let mut out = Vec::new();
            for row in interfaces() {
                if !queries.iter().all(|(k, v)| row.iter().any(|(rk, rv)| rk == k && rv == v)) {
                    continue;
                }
                let mut sentence = vec!["!re".to_string()];
                for (k, v) in row {
                    if proplist.as_ref().is_none_or(|p| p.contains(&k)) {
                        sentence.push(format!("={k}={v}"));
                    }
                }
                out.push(sentence);
            }
            out.push(s(&["!done"]));
            (out, false)
        }
        "/ip/address/add" => {
            if attr(words, "interface") == Some("nope") {
                return (
                    vec![
                        s(&["!trap", "=category=1", "=message=input does not match any value of interface"]),
                        s(&["!done"]),
                    ],
                    false,
                );
            }
            (vec![s(&["!done", "=ret=*5"])], false)
        }
        "/system/identity/print" => (vec![s(&["!re", "=name=fake-router"]), s(&["!done"])], false),
        "/system/resource/print" => (
            vec![
                s(&["!re", "=version=7.16 (stable)", "=board-name=FAKE-1", "=uptime=1d2h", "=cpu-load=3"]),
                s(&["!done"]),
            ],
            false,
        ),
        "/ppp/secret/print" => (
            vec![
                s(&["!re", "=name=alice", "=password=alice-fake-secret-123", "=service=any"]),
                s(&["!done"]),
            ],
            false,
        ),
        "/log/print" => {
            let mut out: Vec<Vec<String>> =
                (0..50).map(|i| vec!["!re".to_string(), format!("=message=line {i}")]).collect();
            out.push(s(&["!done"]));
            (out, false)
        }
        "/interface/monitor-traffic" if words.iter().any(|w| w == "=once=") => {
            (vec![s(&["!re", "=name=ether1", "=rx-bits-per-second=1200"]), s(&["!done"])], false)
        }
        // Without once it streams forever: no reply at all here.
        "/interface/monitor-traffic" => (Vec::new(), false),
        "/system/reboot"
        | "/ip/firewall/filter/add"
        | "/user/set"
        | "/interface/set"
        | "/interface/enable" => (vec![s(&["!done"])], false),
        "/test/fatal" => (vec![s(&["!fatal", "session terminated on console"])], true),
        _ => (vec![s(&["!trap", "=message=no such command prefix"]), s(&["!done"])], false),
    }
}

async fn serve_api<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, log: Arc<ApiLog>, legacy: bool) {
    let mut logged_in = false;
    loop {
        let Ok(words) = wire::read_sentence(&mut stream).await else { return };
        let words: Vec<String> = words.iter().map(|w| String::from_utf8_lossy(w).into_owned()).collect();
        log.sentences.lock().unwrap().push(words.clone());
        let tag = words.iter().find_map(|w| w.strip_prefix(".tag=")).map(String::from);
        let (replies, hang_up) = script(&words, &mut logged_in, legacy);
        for mut reply in replies {
            if let Some(tag) = &tag
                && reply.first().map(String::as_str) != Some("!fatal")
            {
                reply.push(format!(".tag={tag}"));
            }
            if wire::write_sentence(&mut stream, &reply).await.is_err() {
                return;
            }
        }
        if hang_up {
            return;
        }
    }
}

/// Start a fake API router on loopback. With `tls`, it speaks TLS with that server config.
pub(crate) async fn fake_api(
    tls: Option<Arc<tokio_rustls::rustls::ServerConfig>>,
) -> (SocketAddr, Arc<ApiLog>) {
    start_api(tls, false).await
}

/// Start a fake API router before 6.43 on loopback (the MD5 challenge login).
pub(crate) async fn fake_legacy_api() -> (SocketAddr, Arc<ApiLog>) {
    start_api(None, true).await
}

async fn start_api(
    tls: Option<Arc<tokio_rustls::rustls::ServerConfig>>,
    legacy: bool,
) -> (SocketAddr, Arc<ApiLog>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log = Arc::new(ApiLog::default());
    let shared = log.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else { return };
            shared.connections.fetch_add(1, Ordering::SeqCst);
            let log = shared.clone();
            let tls = tls.clone();
            tokio::spawn(async move {
                match tls {
                    Some(config) => {
                        if let Ok(stream) = tokio_rustls::TlsAcceptor::from(config).accept(tcp).await {
                            serve_api(stream, log, legacy).await;
                        }
                    }
                    None => serve_api(tcp, log, legacy).await,
                }
            });
        }
    });
    (addr, log)
}

/// A CA and a certificate for 127.0.0.1 and localhost signed by it: `(ca_pem, server config)`.
pub(crate) fn test_pki() -> (String, Arc<tokio_rustls::rustls::ServerConfig>) {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name.push(DnType::CommonName, "fake router test CA");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf_params =
        CertificateParams::new(vec!["127.0.0.1".to_string(), "localhost".to_string()]).unwrap();
    leaf_params.distinguished_name.push(DnType::CommonName, "fake router");
    let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
    let key = rustls_pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into());
    #[allow(deprecated)]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der().clone()], key)
        .unwrap();
    (ca.pem(), Arc::new(config))
}
