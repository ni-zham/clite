use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use tower::ServiceExt;

use clite_rpc::hub::DefaultFactory;
use clite_rpc::{Hub, HubOptions};

use crate::app::{AppOptions, AppState, Peer};
use crate::auth::{authority, host_allowed, origin_allowed};
use crate::limits::{TokenThrottle, too_large};
use crate::run::{bind_refusal, dashboard_url};
use crate::tokens::{TokenStore, token_digest};
use crate::webhooks::{signature, webhook_secret_name};

const TOKEN: &str = "test-session-token";
const QUIET: &str =
    "memory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\n";

struct Harness {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    state: Arc<AppState>,
}

fn harness_with(extra_config: &str, dashboard: Option<std::path::PathBuf>) -> Harness {
    harness_pinging(extra_config, dashboard, None)
}

fn harness_pinging(
    extra_config: &str,
    dashboard: Option<std::path::PathBuf>,
    ping_every: Option<Duration>,
) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.yaml"), format!("{QUIET}{extra_config}")).unwrap();
    let mut factory = DefaultFactory::new(clite_core::Paths::at(&home));
    factory.provider = Some("mock".into());
    let hub = Hub::new(Arc::new(factory), HubOptions::default());
    let state = crate::app::state(
        hub,
        AppOptions {
            token: TOKEN.into(),
            bind_host: "127.0.0.1".into(),
            platform: "test".into(),
            dashboard_dir: dashboard,
            throttle: Some(Arc::new(TokenThrottle::new(3, 60.0, 0.0))),
            plugin_origin: String::new(),
            ping_every,
        },
    )
    .unwrap();
    Harness { _dir: dir, home, state }
}

fn harness() -> Harness {
    harness_with("", None)
}

impl Harness {
    fn app(&self) -> axum::Router {
        crate::app::router(self.state.clone())
    }

    async fn call(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.app().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 10_000_000).await.unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, body)
    }

    async fn get(&self, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut request = Request::get(uri).header("host", "127.0.0.1:9");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        self.call(request.body(Body::empty()).unwrap()).await
    }

    async fn post(&self, uri: &str, headers: &[(&str, &str)], body: impl Into<Body>) -> (StatusCode, Value) {
        let mut request = Request::post(uri).header("host", "127.0.0.1:9");
        for (k, v) in headers {
            request = request.header(*k, *v);
        }
        self.call(request.body(body.into()).unwrap()).await
    }

    /// The app on a real loopback port, for the WebSocket tests.
    async fn listen(&self) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = self.app().into_make_service_with_connect_info::<Peer>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, service).await;
        });
        addr
    }
}

// ── tokens, limits, host and origin checks ───────────────────────────────────────────────

#[test]
fn named_tokens_are_stored_as_hashes_and_can_be_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let store = TokenStore::for_home(dir.path());
    let (record, secret) = store.create("laptop", None).unwrap();
    assert_eq!(record.name, "laptop");
    assert!(secret.len() >= 40);
    let file = std::fs::read_to_string(store.path()).unwrap();
    assert!(!file.contains(&secret), "the plaintext must never be written");
    assert!(file.contains(&token_digest(&secret)));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(store.verify(&secret).unwrap().name, "laptop");
    assert!(store.verify("wrong").is_none());
    assert!(store.verify("").is_none());
    assert!(store.create("laptop", None).is_err(), "names are unique");
    assert!(store.create("", None).is_err());
    assert!(store.create("bad/name", None).is_err());
    assert!(store.create(&"x".repeat(65), None).is_err());
    assert!(store.create("phone", Some(0.0)).is_err());
    assert!(store.create("phone", Some(f64::NAN)).is_err());
    assert!(store.revoke("laptop").unwrap());
    assert!(!store.revoke("laptop").unwrap());
    assert!(store.verify(&secret).is_none());
}

#[test]
fn expired_tokens_no_longer_verify() {
    let dir = tempfile::tempdir().unwrap();
    let store = TokenStore::for_home(dir.path());
    let (record, secret) = store.create_at("phone", Some(1.0), 1_000.0).unwrap();
    assert_eq!(record.expires_at, Some(1_000.0 + 86_400.0));
    assert!(store.verify_at(&secret, 2_000.0).is_some());
    assert!(store.verify_at(&secret, 1_000.0 + 86_400.0).is_none());
    store.touch("phone");
    assert!(store.get("phone").unwrap().last_used_at.is_some());
}

#[test]
fn a_broken_token_file_reads_as_empty() {
    let dir = tempfile::tempdir().unwrap();
    let store = TokenStore::for_home(dir.path());
    std::fs::write(store.path(), "{not json").unwrap();
    assert!(store.list().is_empty());
    std::fs::write(
        store.path(),
        r#"{"tokens": [{"name": "a"}, 5, {"name": "b", "digest": "d", "created_at": 1}]}"#,
    )
    .unwrap();
    assert_eq!(store.list().len(), 1);
}

#[test]
fn the_throttle_holds_off_a_guessing_address() {
    let throttle = TokenThrottle::new(3, 60.0, 5.0);
    assert_eq!(throttle.record_failure("a", 0.0), 0.0);
    assert_eq!(throttle.record_failure("a", 1.0), 0.0);
    assert_eq!(throttle.record_failure("a", 2.0), 5.0);
    assert_eq!(throttle.record_failure("a", 3.0), 10.0);
    assert!(throttle.blocked_for("a", 4.0) > 0.0);
    assert_eq!(throttle.blocked_for("b", 4.0), 0.0, "per address");
    for i in 0..20 {
        throttle.record_failure("a", 5.0 + i as f64);
    }
    assert_eq!(throttle.record_failure("a", 30.0), 60.0, "capped at a minute");
    throttle.record_success("a");
    assert_eq!(throttle.blocked_for("a", 31.0), 0.0);
    // A new window starts the count again.
    throttle.record_failure("c", 0.0);
    throttle.record_failure("c", 1.0);
    assert_eq!(throttle.record_failure("c", 100.0), 0.0);
}

#[test]
fn message_size_cap() {
    assert!(!too_large("abc", 3));
    assert!(too_large("abcd", 3));
    assert!(!too_large(&"x".repeat(10_000), 0), "zero means no cap");
}

fn headers(pairs: &[(&str, &str)]) -> axum::http::HeaderMap {
    let mut map = axum::http::HeaderMap::new();
    for (k, v) in pairs {
        map.append(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
    }
    map
}

#[test]
fn authorities_parse_like_urls() {
    assert_eq!(authority("localhost:8080"), ("localhost".into(), Some(8080)));
    assert_eq!(authority("http://127.0.0.1:5/x"), ("127.0.0.1".into(), Some(5)));
    assert_eq!(authority("[::1]:7"), ("::1".into(), Some(7)));
    assert_eq!(authority("Example.COM"), ("example.com".into(), None));
    assert_eq!(authority("null"), ("null".into(), None));
    assert_eq!(authority("host:notaport"), ("".into(), None));
    assert_eq!(authority(""), ("".into(), None));
}

#[test]
fn a_loopback_server_answers_loopback_names_only() {
    let none: Vec<String> = vec![];
    assert!(host_allowed(&headers(&[("host", "127.0.0.1:9")]), "127.0.0.1", &none));
    assert!(host_allowed(&headers(&[("host", "localhost:9")]), "127.0.0.1", &none));
    assert!(host_allowed(&headers(&[("host", "[::1]:9")]), "::1", &none));
    assert!(!host_allowed(&headers(&[("host", "evil.example:9")]), "127.0.0.1", &none));
    assert!(!host_allowed(&headers(&[]), "127.0.0.1", &none));
    assert!(
        !host_allowed(&headers(&[("host", "localhost"), ("host", "evil.example")]), "127.0.0.1", &none),
        "a smuggled second Host is refused"
    );
    let allowed = vec!["agent.lan".to_string()];
    assert!(host_allowed(&headers(&[("host", "agent.lan:9")]), "0.0.0.0", &allowed));
    assert!(host_allowed(&headers(&[("host", "0.0.0.0:9")]), "0.0.0.0", &allowed));
    assert!(host_allowed(&headers(&[("host", "localhost")]), "0.0.0.0", &allowed));
    assert!(!host_allowed(&headers(&[("host", "other.lan")]), "0.0.0.0", &allowed));
}

#[test]
fn browser_sockets_must_come_from_the_dashboard_origin() {
    assert!(origin_allowed(&headers(&[("host", "127.0.0.1:9")])), "no Origin: not a browser");
    assert!(origin_allowed(&headers(&[("host", "127.0.0.1:9"), ("origin", "http://127.0.0.1:9")])));
    assert!(origin_allowed(&headers(&[("host", "127.0.0.1:9"), ("origin", "http://localhost:9")])));
    assert!(!origin_allowed(&headers(&[("host", "127.0.0.1:9"), ("origin", "http://127.0.0.1:10")])));
    assert!(!origin_allowed(&headers(&[("host", "127.0.0.1:9"), ("origin", "https://evil.example")])));
    assert!(!origin_allowed(&headers(&[("host", "127.0.0.1:9"), ("origin", "null")])));
}

#[test]
fn binding_beyond_loopback_needs_tls_or_insecure() {
    assert!(bind_refusal("127.0.0.1", false, false).is_none());
    assert!(bind_refusal("::1", false, false).is_none());
    assert!(bind_refusal("0.0.0.0", false, false).is_some());
    assert!(bind_refusal("0.0.0.0", true, false).is_none());
    assert!(bind_refusal("0.0.0.0", false, true).is_none());
    assert_eq!(dashboard_url("0.0.0.0", 5, "t", "http"), "http://127.0.0.1:5/#token=t");
    assert_eq!(dashboard_url("::1", 5, "t", "https"), "https://[::1]:5/#token=t");
}

// ── REST ─────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn health_is_open_and_everything_else_needs_the_token() {
    let h = harness();
    let (status, body) = h.get("/api/health", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], json!(true));

    assert_eq!(h.get("/api/status", None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(h.get("/api/status", Some("nope")).await.0, StatusCode::UNAUTHORIZED);
    let (status, body) = h.get("/api/status", Some(TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["protocol_version"], json!(1));

    let header = Request::get("/api/status").header("host", "localhost").header("x-clite-token", TOKEN);
    assert_eq!(h.call(header.body(Body::empty()).unwrap()).await.0, StatusCode::OK);
    let query = Request::get(format!("/api/status?token={TOKEN}")).header("host", "localhost");
    assert_eq!(h.call(query.body(Body::empty()).unwrap()).await.0, StatusCode::OK);

    // DNS rebinding: the right token on a foreign name still gets nothing.
    let rebound = Request::get("/api/status").header("host", "evil.example").header("x-clite-token", TOKEN);
    assert_eq!(h.call(rebound.body(Body::empty()).unwrap()).await.0, StatusCode::UNAUTHORIZED);

    let audit = std::fs::read_to_string(h.home.join("logs/audit.log")).unwrap();
    assert!(audit.contains("token_rejected"));
    assert!(audit.contains("host_rejected"));
    assert!(!audit.contains(TOKEN), "the audit log never holds a token");
}

#[tokio::test]
async fn named_tokens_open_the_api_until_revoked() {
    let h = harness();
    let (_, secret) = h.state.tokens.create("phone", None).unwrap();
    assert_eq!(h.get("/api/status", Some(&secret)).await.0, StatusCode::OK);
    assert!(h.state.tokens.get("phone").unwrap().last_used_at.is_some());
    h.state.tokens.revoke("phone").unwrap();
    assert_eq!(h.get("/api/status", Some(&secret)).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn stored_sessions_and_transcripts() {
    let h = harness();
    let db = clite_state::SessionDb::open(&h.state.paths.state_db()).unwrap();
    db.create_session("s1", "cli", "mock-1", None).unwrap();
    db.set_title("s1", "Router setup").unwrap();
    db.append_messages(
        "s1",
        &[clite_core::Message::user("hello"), clite_core::Message::assistant("hi there")],
    )
    .unwrap();

    let (status, body) = h.get("/api/sessions?limit=5", Some(TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["sessions"][0]["id"], json!("s1"));
    assert_eq!(body["sessions"][0]["title"], json!("Router setup"));
    assert_eq!(h.get("/api/sessions?limit=x", Some(TOKEN)).await.0, StatusCode::BAD_REQUEST);

    let (status, body) = h.get("/api/sessions/s1/messages", Some(TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["title"], json!("Router setup"));
    assert_eq!(body["messages"][0]["role"], json!("user"));
    assert_eq!(body["messages"][1]["text"], json!("hi there"));
    assert_eq!(h.get("/api/sessions/nope/messages", Some(TOKEN)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(h.get("/api/plugin-pages", Some(TOKEN)).await.1, json!({"plugins": []}));
}

#[tokio::test]
async fn the_dashboard_is_served_and_its_assets_stay_inside_their_folder() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("assets")).unwrap();
    std::fs::write(dir.path().join("index.html"), "<p>dash</p>").unwrap();
    std::fs::write(dir.path().join("assets/app.js"), "console.log(1)").unwrap();
    std::fs::write(dir.path().join("secret.txt"), "no").unwrap();
    let h = harness_with("", Some(dir.path().to_path_buf()));

    let response = h.app().oneshot(Request::get("/").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let (status, body) = h.get("/", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!("<p>dash</p>"));
    let response =
        h.app().oneshot(Request::get("/assets/app.js").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()["content-type"].to_str().unwrap().starts_with("text/javascript"));
    for bad in ["/assets/../secret.txt", "/assets/..%2fsecret.txt", "/assets/missing.js"] {
        assert_eq!(h.get(bad, None).await.0, StatusCode::NOT_FOUND, "{bad}");
    }

    // A build in <home>/dashboard is picked up without being named.
    let in_home = harness();
    std::fs::create_dir_all(in_home.home.join("dashboard")).unwrap();
    std::fs::write(in_home.home.join("dashboard/index.html"), "<p>home build</p>").unwrap();
    let in_home = harness_with_home(in_home);
    assert_eq!(in_home.get("/", None).await.1, json!("<p>home build</p>"));
}

/// A new app over the same home, so the dashboard is looked up again.
fn harness_with_home(old: Harness) -> Harness {
    let mut factory = DefaultFactory::new(clite_core::Paths::at(&old.home));
    factory.provider = Some("mock".into());
    let hub = Hub::new(Arc::new(factory), HubOptions::default());
    let options = AppOptions {
        token: TOKEN.into(),
        bind_host: "127.0.0.1".into(),
        platform: "test".into(),
        dashboard_dir: None,
        throttle: None,
        plugin_origin: String::new(),
        ping_every: None,
    };
    let state = crate::app::state(hub, options).unwrap();
    Harness { state, ..old }
}

#[tokio::test]
async fn the_built_in_dashboard_is_served_when_no_folder_has_one() {
    let h = harness();
    assert_eq!(h.state.dashboard, crate::app::Dashboard::Embedded);
    let response = h.app().oneshot(Request::get("/").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(response.headers()["cache-control"], "no-store");
    let page = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let page = String::from_utf8(page.to_vec()).unwrap();
    assert!(page.contains("<div id=\"root\">"), "{page}");

    // Every file the page loads is there, with the type a browser needs to run it.
    for (path, kind) in [("/assets/app.js", "text/javascript"), ("/assets/app.css", "text/css")] {
        assert!(page.contains(path), "index.html does not load {path}");
        let response = h.app().oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(response.headers()["content-type"].to_str().unwrap().starts_with(kind), "{path}");
        let bytes = axum::body::to_bytes(response.into_body(), 10_000_000).await.unwrap();
        assert!(bytes.len() > 1000, "{path} is empty");
    }
    for bad in ["/assets/../index.html", "/assets/..%2fbuild-info.json", "/assets/missing.js", "/assets/"] {
        assert_eq!(h.get(bad, None).await.0, StatusCode::NOT_FOUND, "{bad}");
    }
}

#[test]
fn the_built_in_dashboard_keeps_to_this_server() {
    // No address outside the page's own origin is loaded, and nothing reports usage anywhere.
    let static_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
    let script = std::fs::read_to_string(static_dir.join("assets/app.js")).unwrap();
    let style = std::fs::read_to_string(static_dir.join("assets/app.css")).unwrap();
    for word in ["sendBeacon", "analytics", "gtag(", "sentry", "posthog", "mixpanel"] {
        assert!(!script.to_lowercase().contains(&word.to_lowercase()), "app.js mentions {word}");
    }
    assert!(!script.contains("fetch(\"http"), "app.js fetches another origin");
    assert!(!style.contains("gradient("), "the dashboard's style has a gradient");
    assert!(!style.contains("@import") && !style.contains("url(http"), "the style loads from elsewhere");
}

#[test]
fn the_built_in_dashboard_matches_its_sources() {
    // apps/web/build.mjs records a hash of the sources it bundled; a source change without a
    // rebuild (in apps/: npm ci && npm run build) fails here instead of shipping stale.
    use sha2::{Digest, Sha256};
    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(&path, out);
            } else if [".ts", ".tsx", ".css"].iter().any(|ext| path.to_string_lossy().ends_with(ext)) {
                out.push(path);
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if !root.join("apps/web/src").is_dir() {
        return; // built outside the repository: there are no sources to compare
    }
    let mut files = Vec::new();
    for dir in ["apps/shared/src", "apps/web/src"] {
        collect(&root.join(dir), &mut files);
    }
    files.push(root.join("apps/web/index.html"));
    let mut named: Vec<(String, std::path::PathBuf)> = files
        .into_iter()
        .map(|path| {
            let name = path.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            (name, path)
        })
        .collect();
    named.sort();
    let mut hash = Sha256::new();
    for (name, path) in &named {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(std::fs::read_to_string(path).unwrap().replace("\r\n", "\n").as_bytes());
        hash.update([0]);
    }
    let actual: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let info = std::fs::read_to_string(root.join("crates/clite-server/static/build-info.json")).unwrap();
    let info: Value = serde_json::from_str(&info).unwrap();
    assert_eq!(info["source_hash"], json!(actual), "the dashboard bundle is stale: rebuild apps/web");
}

// ── the OpenAI-compatible API and webhooks ───────────────────────────────────────────────

#[tokio::test]
async fn the_openai_api_is_off_unless_turned_on() {
    let h = harness();
    assert_eq!(h.get("/v1/models", Some(TOKEN)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(h.post("/api/webhooks/x", &[], "{}").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn chat_completions_run_a_turn() {
    let h = harness_with("server:\n  openai_api_enabled: true\nmodel:\n  default: mock-1\n", None);
    let auth = format!("Bearer {TOKEN}");
    let (status, body) = h.get("/v1/models", Some(TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"][0]["id"], json!("mock-1"));

    let request = json!({"messages": [{"role": "system", "content": "be brief"}, {"role": "user", "content": "ping from api"}], "user": "alice"});
    let (status, body) = h
        .post(
            "/v1/chat/completions",
            &[("authorization", &auth), ("content-type", "application/json")],
            request.to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["object"], json!("chat.completion"));
    let text = body["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(text.contains("ping from api"), "{text}");
    assert!(text.contains("[Client-supplied context]"), "system text is fenced, not obeyed: {text}");

    // The same user continues the same session.
    let again = json!({"messages": [{"role": "user", "content": "second"}], "user": "alice"});
    h.post("/v1/chat/completions", &[("authorization", &auth)], again.to_string()).await;
    let db = clite_state::SessionDb::open(&h.state.paths.state_db()).unwrap();
    let id = db.get_meta("api_session:api-alice").unwrap().unwrap();
    assert_eq!(db.list_sessions(50, true).unwrap().len(), 1);
    assert!(db.load_messages(&id).unwrap().iter().filter(|m| m.role == clite_core::Role::User).count() >= 2);

    for (bad, why) in [
        (json!({"messages": []}), "empty"),
        (json!({"messages": [{"role": "tool", "content": "x"}]}), "bad role"),
        (json!([1]), "not an object"),
    ] {
        let (status, body) =
            h.post("/v1/chat/completions", &[("authorization", &auth)], bad.to_string()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {body}");
        assert_eq!(body["error"]["type"], json!("invalid_request_error"));
    }
    assert_eq!(
        h.post(
            "/v1/chat/completions",
            &[],
            json!({"messages": [{"role": "user", "content": "x"}]}).to_string()
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn chat_completions_stream_as_server_sent_events() {
    let h = harness_with("server:\n  openai_api_enabled: true\n", None);
    let request = Request::post("/v1/chat/completions")
        .header("host", "127.0.0.1")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::from(
            json!({"messages": [{"role": "user", "content": "stream me"}], "stream": true}).to_string(),
        ))
        .unwrap();
    let response = h.app().oneshot(request).await.unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let bytes = axum::body::to_bytes(response.into_body(), 10_000_000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.starts_with("data: "), "{text}");
    assert!(text.contains(r#""role":"assistant""#));
    assert!(text.contains(r#""finish_reason":"stop""#));
    assert!(text.trim_end().ends_with("data: [DONE]"));
    let streamed: String = text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v["choices"][0]["delta"]["content"].as_str().map(str::to_string))
        .collect();
    assert!(streamed.contains("stream me"), "{streamed}");
}

fn completion(prompt: &str, user: &str) -> String {
    json!({"messages": [{"role": "user", "content": prompt}], "user": user}).to_string()
}

/// The messages of the only session there is.
fn stored(h: &Harness) -> Vec<clite_core::Message> {
    let db = clite_state::SessionDb::open(&h.state.paths.state_db()).unwrap();
    let sessions = db.list_sessions(50, true).unwrap();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    db.load_messages(&sessions[0].id).unwrap()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_of_one_conversation_follow_each_other() {
    let h = harness_with("server:\n  openai_api_enabled: true\n", None);
    let auth = format!("Bearer {TOKEN}");
    let headers = [("authorization", auth.as_str())];
    let calls = (0..6)
        .map(|n| h.post("/v1/chat/completions", &headers, completion(&format!("question {n}"), "alice")));
    for (n, (status, body)) in futures::future::join_all(calls).await.into_iter().enumerate() {
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = body["choices"][0]["message"]["content"].as_str().unwrap();
        assert!(text.contains(&format!("question {n}")), "each gets the answer to its own: {text}");
    }
    let roles: Vec<_> =
        stored(&h).iter().map(|m| m.role).filter(|r| *r != clite_core::Role::System).collect();
    assert_eq!(roles.len(), 12);
    let pairs: Vec<_> = roles.chunks(2).map(|pair| (pair[0], pair[1])).collect();
    assert!(pairs.iter().all(|p| *p == (clite_core::Role::User, clite_core::Role::Assistant)), "{roles:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_hangs_up_stops_its_turn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for stream in [false, true] {
        let h = harness_with("server:\n  openai_api_enabled: true\n", None);
        let addr = h.listen().await;
        let mut body: Value = serde_json::from_str(&completion("!sleep 30", "bob")).unwrap();
        body["stream"] = json!(stream);
        let body = body.to_string();
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {TOKEN}\r\n\
             content-length: {}\r\n\r\n{body}",
            body.len()
        );
        client.write_all(request.as_bytes()).await.unwrap();
        if stream {
            let mut some = [0; 200];
            client.read_exact(&mut some).await.unwrap();
        }
        until("the turn began", || {
            h.state.paths.state_db().exists()
                && clite_state::SessionDb::open(&h.state.paths.state_db())
                    .and_then(|db| db.list_sessions(5, true))
                    .is_ok_and(|s| s.iter().any(|s| s.message_count > 0))
        })
        .await;
        drop(client);
        let auth = format!("Bearer {TOKEN}");
        let headers = [("authorization", auth.as_str())];
        let next = h.post("/v1/chat/completions", &headers, completion("still there?", "bob"));
        // The conversation is free again long before the thirty seconds are over.
        let (status, body) = tokio::time::timeout(Duration::from_secs(10), next).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(stored(&h).iter().any(|m| m.text().contains("!sleep 30")), "what was asked is kept");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_stops_ends_the_turns_of_requests() {
    let h = harness_with("server:\n  openai_api_enabled: true\n", None);
    let auth = format!("Bearer {TOKEN}");
    let headers = [("authorization", auth.as_str())];
    let asked = h.post("/v1/chat/completions", &headers, completion("!sleep 30", "carol"));
    let stop = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let began = std::time::Instant::now();
        h.state.calls.shut_down().await;
        began.elapsed()
    };
    let ((status, _), took) = tokio::join!(asked, stop);
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(took < Duration::from_secs(8), "{took:?}");
}

#[tokio::test]
async fn request_bodies_over_the_cap_are_refused() {
    let h = harness_with("server:\n  openai_api_enabled: true\n  max_message_bytes: 100\n", None);
    let big = json!({"messages": [{"role": "user", "content": "x".repeat(500)}]}).to_string();
    let (status, _) =
        h.post("/v1/chat/completions", &[("authorization", &format!("Bearer {TOKEN}"))], big).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn webhooks_need_their_signature() {
    let h = harness_with(
        "server:\n  webhooks_enabled: true\nwebhooks:\n  deploy:\n    prompt: Summarise the deploy.\n  off:\n    enabled: false\n",
        None,
    );
    std::fs::write(
        h.home.join(".env"),
        format!("{}=s3cret\n{}=x\n", webhook_secret_name("deploy"), webhook_secret_name("off")),
    )
    .unwrap();
    assert_eq!(webhook_secret_name("my-hook"), "CLITE_WEBHOOK_MY_HOOK_SECRET");
    let auth = format!("Bearer {TOKEN}");
    let body = r#"{"status":"ok"}"#;
    let good = signature("s3cret", body.as_bytes());
    let (status, _) =
        h.post("/api/webhooks/deploy", &[("authorization", &auth), ("x-clite-signature", &good)], body).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _) = h
        .post("/api/webhooks/deploy", &[("authorization", &auth), ("x-clite-signature", "sha256=00")], body)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = h.post("/api/webhooks/deploy", &[("x-clite-signature", &good)], body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the token gate comes first");
    assert_eq!(
        h.post("/api/webhooks/unknown", &[("authorization", &auth)], body).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(h.post("/api/webhooks/off", &[("authorization", &auth)], body).await.0, StatusCode::NOT_FOUND);
}

/// The process-wide gateway is set by the tests below one at a time, so no other test sees it.
static ACTIVE_GATEWAY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn telegram_updates_reach_the_gateway_running_here() {
    let _one_at_a_time = ACTIVE_GATEWAY.lock().await;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        seen: Mutex<Vec<(String, String, Option<String>)>>,
    }
    #[async_trait::async_trait]
    impl clite_core::messaging::MessageGateway for Fake {
        async fn send_to(&self, _: &str, _: &str, _: Option<&Value>) -> Result<String, String> {
            Err("not here".into())
        }
        async fn send_file_to(&self, _: &str, _: &str, _: &str, _: Option<&Value>) -> Result<String, String> {
            Err("not here".into())
        }
        async fn webhook(&self, platform: &str, body: &[u8], secret: Option<&str>) -> (u16, bool) {
            self.seen.lock().unwrap().push((
                platform.into(),
                String::from_utf8_lossy(body).into(),
                secret.map(str::to_string),
            ));
            if secret == Some("right") { (200, true) } else { (403, false) }
        }
    }

    let h = harness_with(QUIET, None);
    let update = r#"{"update_id": 7}"#;
    clite_core::messaging::set_active(None);
    assert_eq!(h.post("/api/webhooks/telegram", &[], update).await.0, StatusCode::NOT_FOUND);

    let fake = Arc::new(Fake::default());
    clite_core::messaging::set_active(Some(fake.clone()));
    let (status, body) =
        h.post("/api/webhooks/telegram", &[("x-telegram-bot-api-secret-token", "right")], update).await;
    let (wrong, _) =
        h.post("/api/webhooks/telegram", &[("x-telegram-bot-api-secret-token", "wrong")], update).await;
    let (missing, _) = h.post("/api/webhooks/telegram", &[], update).await;
    clite_core::messaging::set_active(None);

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], json!(true));
    assert_eq!(wrong, StatusCode::FORBIDDEN);
    assert_eq!(missing, StatusCode::FORBIDDEN);
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0], ("telegram".into(), update.into(), Some("right".into())));
    assert_eq!(seen[2].2, None, "no header reaches the adapter as no secret");
}

#[tokio::test]
async fn a_webhooks_answer_is_sent_on_in_order() {
    let _one_at_a_time = ACTIVE_GATEWAY.lock().await;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Chat(Mutex<Vec<(String, String, String)>>);
    #[async_trait::async_trait]
    impl clite_core::messaging::MessageGateway for Chat {
        async fn send_to(&self, _: &str, _: &str, _: Option<&Value>) -> Result<String, String> {
            Err("the operator chose the chat, not the agent".into())
        }
        async fn send_file_to(&self, _: &str, _: &str, _: &str, _: Option<&Value>) -> Result<String, String> {
            Err("not here".into())
        }
        async fn deliver_job(
            &self,
            target: &str,
            _: Option<&Value>,
            label: &str,
            text: &str,
        ) -> Result<(), String> {
            self.0.lock().unwrap().push((target.into(), label.into(), text.into()));
            Ok(())
        }
    }

    let h = harness_with(
        "server:\n  webhooks_enabled: true\nwebhooks:\n  deploy:\n    prompt: Summarise.\n    deliver: telegram:42\n",
        None,
    );
    std::fs::write(h.home.join(".env"), format!("{}=s3cret\n", webhook_secret_name("deploy"))).unwrap();
    let chat = Arc::new(Chat::default());
    clite_core::messaging::set_active(Some(chat.clone()));
    let auth = format!("Bearer {TOKEN}");
    for n in 0..5 {
        let body = format!(r#"{{"build":{n}}}"#);
        let signed = signature("s3cret", body.as_bytes());
        let headers = [("authorization", auth.as_str()), ("x-clite-signature", signed.as_str())];
        assert_eq!(h.post("/api/webhooks/deploy", &headers, body).await.0, StatusCode::ACCEPTED);
    }
    until("all answers came", || chat.0.lock().unwrap().len() == 5).await;
    clite_core::messaging::set_active(None);
    for (n, (target, label, text)) in chat.0.lock().unwrap().iter().enumerate() {
        assert_eq!((target.as_str(), label.as_str()), ("telegram:42", "deploy"));
        assert!(text.contains(&format!(r#"{{"build":{n}}}"#)), "{n}: {text}");
    }
}

#[tokio::test]
async fn a_socket_whose_client_is_gone_is_given_up() {
    let h = harness_pinging("", None, Some(Duration::from_millis(100)));
    let addr = h.listen().await;
    let connect = || async {
        let mut request = format!("ws://{addr}/api/ws").into_client_request().unwrap();
        request.headers_mut().insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
        tokio_tungstenite::connect_async(request).await.unwrap().0
    };
    // This one only answers the pings, as any client does while it is idle.
    let mut idle = connect().await;
    let idle = tokio::spawn(async move {
        let listen = async { while let Some(Ok(_)) = idle.next().await {} };
        tokio::time::timeout(Duration::from_millis(1200), listen).await.is_err()
    });
    // This one's network went away: it neither answers nor closes.
    let gone = connect().await;
    let audit = h.state.audit.path().unwrap().clone();
    let ended = || std::fs::read_to_string(&audit).unwrap_or_default().matches("disconnected").count();
    until("the dead one is dropped", || ended() == 1).await;
    assert!(idle.await.unwrap(), "the idle one stays connected");
    drop(gone);
}

/// WhatsApp end to end: the server's route, a real gateway runner with the WhatsApp adapter,
/// and a fake Graph API on a loopback port. Every token and secret here is made up.
#[tokio::test]
async fn whatsapp_deliveries_reach_the_gateway_running_here() {
    use std::sync::Mutex;

    use axum::routing::post;
    use clite_gateway::whatsapp::{
        ACCESS_TOKEN_ENV, APP_SECRET_ENV, VERIFY_TOKEN_ENV, WhatsAppAdapter, signature as meta_signature,
    };

    const ACCESS: &str = "fake-whatsapp-token-not-real";
    const APP_SECRET: &str = "fake-whatsapp-app-secret-not-real";
    const VERIFY: &str = "fake-whatsapp-verify-not-real";
    const PHONE: &str = "1098765";
    const USER: &str = "15550001111";

    let _one_at_a_time = ACTIVE_GATEWAY.lock().await;
    let sent: Arc<Mutex<Vec<Value>>> = Arc::default();
    let graph = axum::Router::new()
        .route(
            "/v21.0/{phone}/messages",
            post(
                |axum::extract::State(sent): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
                 headers: axum::http::HeaderMap,
                 axum::Json(body): axum::Json<Value>| async move {
                    let authorized = headers.get("authorization").and_then(|v| v.to_str().ok())
                        == Some(&format!("Bearer {ACCESS}"));
                    if !authorized {
                        return (
                            StatusCode::UNAUTHORIZED,
                            axum::Json(json!({"error": {"message": "bad token"}})),
                        );
                    }
                    let mut sent = sent.lock().unwrap();
                    sent.push(body);
                    (
                        StatusCode::OK,
                        axum::Json(json!({"messages": [{"id": format!("wamid.OUT{}", sent.len())}]})),
                    )
                },
            ),
        )
        .with_state(sent.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, graph).await.unwrap() });

    let gateway_home = tempfile::tempdir().unwrap();
    std::fs::write(gateway_home.path().join("config.yaml"), QUIET).unwrap();
    std::fs::write(
        gateway_home.path().join(".env"),
        format!("{ACCESS_TOKEN_ENV}={ACCESS}\n{APP_SECRET_ENV}={APP_SECRET}\n{VERIFY_TOKEN_ENV}={VERIFY}\n"),
    )
    .unwrap();
    let paths = clite_core::Paths::at(gateway_home.path());
    let mut factory = DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner = clite_gateway::Runner::new(clite_gateway::RunnerOptions {
        paths: paths.clone(),
        factory: Arc::new(factory),
    });
    let section = json!({"base_url": base_url, "phone_number_id": PHONE, "allowed_users": [USER]});
    let adapter = WhatsAppAdapter::new(&section, &clite_core::Config::default(), &paths).unwrap();
    runner.add_platform(adapter).await.unwrap();
    runner.start();

    let h = harness_with("server:\n  webhooks_enabled: true\n", None);
    let off = harness_with("", None);
    let verify = format!(
        "/api/webhooks/whatsapp?hub.mode=subscribe&hub.verify_token={VERIFY}&hub.challenge=challenge-1158"
    );
    let body = serde_json::to_vec(&json!({
        "object": "whatsapp_business_account",
        "entry": [{"id": "WABA", "changes": [{"field": "messages", "value": {
            "messaging_product": "whatsapp",
            "metadata": {"display_phone_number": "15550009999", "phone_number_id": PHONE},
            "contacts": [{"profile": {"name": "Ana"}, "wa_id": USER}],
            "messages": [{"from": USER, "id": "wamid.IN1", "type": "text", "text": {"body": "hello over the server"}}],
        }}]}],
    }))
    .unwrap();
    let good = meta_signature(APP_SECRET, &body);
    let forged = meta_signature("another-secret", &body);

    clite_core::messaging::set_active(None);
    assert_eq!(h.get(&verify, None).await.0, StatusCode::NOT_FOUND, "no gateway here, no route");
    assert_eq!(
        h.post("/api/webhooks/whatsapp", &[("x-hub-signature-256", &good)], body.clone()).await.0,
        StatusCode::NOT_FOUND
    );

    clite_core::messaging::set_active(Some(runner.clone()));
    let (status, challenge) = h.get(&verify, None).await;
    let (wrong, _) =
        h.get("/api/webhooks/whatsapp?hub.mode=subscribe&hub.verify_token=guess&hub.challenge=x", None).await;
    let (disabled, _) = off.get(&verify, None).await;
    let (unsigned, _) = h.post("/api/webhooks/whatsapp", &[], body.clone()).await;
    let (bad, bad_body) =
        h.post("/api/webhooks/whatsapp", &[("x-hub-signature-256", &forged)], body.clone()).await;
    let (accepted, accepted_body) =
        h.post("/api/webhooks/whatsapp", &[("x-hub-signature-256", &good)], body.clone()).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let answer = loop {
        let found = sent.lock().unwrap().iter().find(|m| m["to"] == USER).cloned();
        if let Some(found) = found {
            break found;
        }
        assert!(tokio::time::Instant::now() < deadline, "no answer reached the Graph API");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    clite_core::messaging::set_active(None);
    runner.stop().await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(challenge, json!("challenge-1158"), "the challenge comes back as plain text");
    assert_eq!(wrong, StatusCode::FORBIDDEN);
    assert_eq!(disabled, StatusCode::NOT_FOUND, "off unless server.webhooks_enabled");
    assert_eq!(unsigned, StatusCode::UNAUTHORIZED);
    assert_eq!(bad, StatusCode::UNAUTHORIZED);
    assert_eq!(bad_body["ok"], json!(false));
    assert_eq!(accepted, StatusCode::OK);
    assert_eq!(accepted_body["ok"], json!(true));
    assert!(answer["text"]["body"].as_str().unwrap().contains("You said: hello over the server"), "{answer}");
    assert_eq!(answer["context"]["message_id"], "wamid.IN1");
    assert_eq!(sent.lock().unwrap().len(), 1, "the forged and unsigned deliveries were never answered");
}

// ── the WebSocket ────────────────────────────────────────────────────────────────────────

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(
    addr: SocketAddr,
    token: Option<&str>,
    origin: Option<&str>,
) -> Result<Socket, tungstenite::Error> {
    let url = match token {
        Some(t) => format!("ws://127.0.0.1:{}/api/ws?token={t}", addr.port()),
        None => format!("ws://127.0.0.1:{}/api/ws", addr.port()),
    };
    let mut request = url.into_client_request().unwrap();
    if let Some(origin) = origin {
        request.headers_mut().insert("origin", origin.parse().unwrap());
    }
    tokio_tungstenite::connect_async(request).await.map(|(socket, _)| socket)
}

async fn next_json(socket: &mut Socket) -> Value {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("timed out")
            .expect("closed")
            .unwrap();
        if let tungstenite::Message::Text(text) = message {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

async fn close_code(socket: &mut Socket) -> u16 {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), socket.next()).await.expect("timed out") {
            Some(Ok(tungstenite::Message::Close(Some(frame)))) => return frame.code.into(),
            Some(Ok(tungstenite::Message::Close(None))) | None => return 1005,
            Some(Ok(_)) => continue,
            Some(Err(_)) => return 1006,
        }
    }
}

async fn send(socket: &mut Socket, message: Value) {
    socket.send(tungstenite::Message::Text(message.to_string().into())).await.unwrap();
}

async fn request(socket: &mut Socket, id: u64, method: &str, params: Value) -> Value {
    send(socket, json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await;
    loop {
        let message = next_json(socket).await;
        if message["id"] == json!(id) {
            return message;
        }
    }
}

#[tokio::test]
async fn a_websocket_client_speaks_json_rpc() {
    let h = harness();
    let addr = h.listen().await;
    let mut socket =
        connect(addr, Some(TOKEN), Some(&format!("http://localhost:{}", addr.port()))).await.unwrap();
    let ready = next_json(&mut socket).await;
    assert_eq!(ready["params"]["type"], json!("gateway.ready"));
    assert_eq!(request(&mut socket, 1, "ping", json!({})).await["result"]["pong"], json!(true));

    let created = request(&mut socket, 2, "session.create", json!({})).await;
    let sid = created["result"]["session_id"].as_str().unwrap().to_string();
    let reply =
        request(&mut socket, 3, "prompt.submit", json!({"session_id": sid, "text": "hi over ws"})).await;
    assert!(reply.get("error").is_none(), "{reply}");
    let final_text = loop {
        let event = next_json(&mut socket).await;
        if event["params"]["type"] == json!("turn.complete") {
            break event["params"]["payload"]["final_response"].as_str().unwrap_or("").to_string();
        }
    };
    assert!(final_text.contains("hi over ws"), "{final_text}");
    socket.close(None).await.unwrap();

    let audit = std::fs::read_to_string(h.home.join("logs/audit.log")).unwrap();
    assert!(audit.contains("connected token=session"));
}

#[tokio::test]
async fn a_websocket_without_the_token_is_closed_as_unauthorized() {
    let h = harness();
    let addr = h.listen().await;
    let mut socket = connect(addr, None, None).await.unwrap();
    assert_eq!(close_code(&mut socket).await, crate::app::WS_UNAUTHORIZED);
    let mut socket = connect(addr, Some("wrong"), None).await.unwrap();
    assert_eq!(close_code(&mut socket).await, crate::app::WS_UNAUTHORIZED);
}

#[tokio::test]
async fn a_websocket_from_another_origin_never_opens() {
    let h = harness();
    let addr = h.listen().await;
    for origin in ["https://evil.example", "null", "http://localhost:1"] {
        match connect(addr, Some(TOKEN), Some(origin)).await {
            Err(tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin}")
            }
            other => panic!("{origin}: expected a refused handshake, got {:?}", other.map(|_| ())),
        }
    }
}

#[tokio::test]
async fn an_oversized_message_closes_the_socket() {
    let h = harness_with("server:\n  max_message_bytes: 200\n", None);
    let addr = h.listen().await;
    let mut socket = connect(addr, Some(TOKEN), None).await.unwrap();
    next_json(&mut socket).await;
    let big = json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {"pad": "x".repeat(1000)}});
    let _ = socket.send(tungstenite::Message::Text(big.to_string().into())).await;
    let code = close_code(&mut socket).await;
    assert!(code == crate::app::WS_MESSAGE_TOO_BIG || code == 1006, "closed with {code}");
}

#[tokio::test]
async fn a_revoked_token_is_cut_off_on_its_next_message() {
    let h = harness();
    let addr = h.listen().await;
    let (_, secret) = h.state.tokens.create("tablet", None).unwrap();
    let mut socket = connect(addr, Some(&secret), None).await.unwrap();
    next_json(&mut socket).await;
    assert_eq!(request(&mut socket, 1, "ping", json!({})).await["result"]["pong"], json!(true));
    h.state.tokens.revoke("tablet").unwrap();
    send(&mut socket, json!({"jsonrpc": "2.0", "id": 2, "method": "ping", "params": {}})).await;
    assert_eq!(close_code(&mut socket).await, crate::app::WS_TOKEN_REVOKED);
    let audit = std::fs::read_to_string(h.home.join("logs/audit.log")).unwrap();
    assert!(audit.contains("token_revoked token=tablet"));
}

// ── plugin pages ─────────────────────────────────────────────────────────────────────────

fn board_plugin(home: &std::path::Path) {
    let dir = home.join("plugins/board");
    std::fs::create_dir_all(dir.join("dashboard")).unwrap();
    std::fs::write(
        dir.join("plugin.yaml"),
        "name: board\ndashboard:\n  title: Deploy board\n  page: dashboard/index.html\n",
    )
    .unwrap();
    std::fs::write(dir.join("dashboard/index.html"), "<h1>board</h1>").unwrap();
    std::fs::write(dir.join("dashboard/app.js"), "console.log('board');").unwrap();
    std::fs::write(dir.join("secrets.env"), "TOKEN=fake-token-not-real").unwrap();
}

fn pages_app(h: &Harness) -> axum::Router {
    crate::plugin_pages::router(Arc::new(crate::plugin_pages::PagesState {
        paths: h.state.paths.clone(),
        cwd: h.home.clone(),
        bind_host: "127.0.0.1".into(),
        allowed_hosts: Vec::new(),
    }))
}

async fn page_get(app: axum::Router, uri: &str, host: &str) -> (StatusCode, String, String) {
    let request = Request::get(uri).header("host", host).body(Body::empty()).unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let kind =
        response.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.unwrap();
    (status, kind, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn loaded_plugins_list_their_pages_with_the_page_origin() {
    let h = harness_with("plugins:\n  enabled: [board]\n", None);
    board_plugin(&h.home);
    clite_ext::plugins::load_all(&h.state.paths, &h.state.config, &h.home);
    // No listener ran when the app was built (the plugin came later): asking starts one.
    let (_, body) = h.get("/api/plugin-pages", Some(TOKEN)).await;
    assert_eq!(
        (&body["plugins"][0]["name"], &body["plugins"][0]["title"]),
        (&json!("board"), &json!("Deploy board"))
    );
    let url = body["plugins"][0]["url"].as_str().unwrap().to_string();
    assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/board/dashboard/index.html"), "{url}");
    assert_eq!(
        h.get("/api/plugin-pages", Some(TOKEN)).await.1["plugins"][0]["url"],
        json!(url),
        "only one listener"
    );
    assert_eq!(h.get("/api/plugin-pages", None).await.0, StatusCode::UNAUTHORIZED);

    let mut factory = DefaultFactory::new(clite_core::Paths::at(&h.home));
    factory.provider = Some("mock".into());
    let hub = Hub::new(Arc::new(factory), HubOptions::default());
    let options = AppOptions {
        token: TOKEN.into(),
        bind_host: "127.0.0.1".into(),
        platform: "test".into(),
        dashboard_dir: None,
        throttle: None,
        plugin_origin: "http://127.0.0.1:9999".into(),
        ping_every: None,
    };
    let with_origin = Harness { state: crate::app::state(hub, options).unwrap(), ..h };
    let (_, body) = with_origin.get("/api/plugin-pages", Some(TOKEN)).await;
    assert_eq!(body["plugins"][0]["url"], json!("http://127.0.0.1:9999/board/dashboard/index.html"));
    clite_ext::plugins::manager::reset(&with_origin.state.paths);
}

#[tokio::test]
async fn the_page_listener_serves_web_assets_of_loaded_plugins_only() {
    let h = harness_with("plugins:\n  enabled: [board]\n", None);
    board_plugin(&h.home);
    clite_ext::plugins::load_all(&h.state.paths, &h.state.config, &h.home);
    let host = "127.0.0.1:7";
    let (status, kind, body) = page_get(pages_app(&h), "/board", host).await;
    assert_eq!(
        (status, kind.as_str(), body.as_str()),
        (StatusCode::OK, "text/html; charset=utf-8", "<h1>board</h1>")
    );
    let (status, kind, _) = page_get(pages_app(&h), "/board/dashboard/app.js", host).await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "text/javascript; charset=utf-8"));
    let missing = page_get(pages_app(&h), "/nowhere/index.html", host).await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    // Every refusal looks the same, so the listener tells nothing about what exists.
    for uri in [
        "/board/secrets.env",
        "/board/plugin.yaml",
        "/board/../secrets.env",
        "/board/dashboard/missing.js",
        "/",
    ] {
        let (status, _, body) = page_get(pages_app(&h), uri, host).await;
        assert_eq!((status, body.as_str()), (missing.0, missing.2.as_str()), "{uri}");
    }
    // A name re-pointed at loopback (DNS rebinding) gets nothing either.
    assert_eq!(page_get(pages_app(&h), "/board", "evil.example:7").await.0, StatusCode::NOT_FOUND);
    // A page's own origin is not the dashboard's, so its socket is refused.
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("host", "127.0.0.1:9".parse().unwrap());
    headers.insert("origin", "http://127.0.0.1:7".parse().unwrap());
    assert!(!origin_allowed(&headers));

    // Disabled plugins have no page.
    std::fs::write(h.home.join("config.yaml"), QUIET).unwrap();
    clite_ext::plugins::load_all(&h.state.paths, &clite_core::Config::from_yaml(QUIET).unwrap(), &h.home);
    assert_eq!(page_get(pages_app(&h), "/board", host).await.0, StatusCode::NOT_FOUND);
    clite_ext::plugins::manager::reset(&h.state.paths);
}

#[tokio::test]
async fn the_page_listener_starts_only_when_a_plugin_has_a_page() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = harness_with("plugins:\n  enabled: [board]\n", None);
    assert_eq!(crate::plugin_pages::start("127.0.0.1", &h.state.paths, &h.state.config).await.unwrap(), None);
    clite_ext::plugins::manager::reset(&h.state.paths);

    board_plugin(&h.home);
    let origin =
        crate::plugin_pages::start("127.0.0.1", &h.state.paths, &h.state.config).await.unwrap().unwrap();
    let address = origin.strip_prefix("http://").unwrap().to_string();
    assert!(address.starts_with("127.0.0.1:"));
    let mut stream = tokio::net::TcpStream::connect(&address).await.unwrap();
    let request =
        format!("GET /board/dashboard/index.html HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.contains("cache-control: no-store") && answer.ends_with("<h1>board</h1>"), "{answer}");
    assert_eq!(crate::plugin_pages::origin("::1", 5), "http://[::1]:5");
    assert_eq!(crate::plugin_pages::origin("0.0.0.0", 5), "http://127.0.0.1:5");
    clite_ext::plugins::manager::reset(&h.state.paths);
}
