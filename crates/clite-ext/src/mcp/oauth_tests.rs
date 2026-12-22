//! OAuth against a fake MCP server and a fake authorization server on 127.0.0.1. The
//! "browser" is a plain HTTP client that follows the authorization redirect to the loopback
//! listener. No real network, no real tokens.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use clite_core::{Config, Paths};
use serde_json::{Value, json};

use super::oauth::{self, LoginOptions};
use super::*;

const ACCESS_1: &str = "fake-access-one-not-real";
const ACCESS_2: &str = "fake-access-two-not-real";
const REFRESH_1: &str = "fake-refresh-one-not-real";
const REFRESH_2: &str = "fake-refresh-two-not-real";
const CLIENT_ID: &str = "fake-client-not-real";

#[derive(Default)]
struct Fake {
    base: String,
    /// The access token the MCP endpoint accepts now.
    valid: String,
    registrations: Vec<Value>,
    authorizations: Vec<HashMap<String, String>>,
    token_forms: Vec<HashMap<String, String>>,
    /// Bearer values the MCP endpoint saw.
    bearers: Vec<String>,
    /// How long the token endpoint takes, after it has used the refresh token up.
    slow: Duration,
    /// Leave `resource_metadata` out of the 401 (the client then tries the well-known URL).
    bare_challenge: bool,
}

type Shared = Arc<Mutex<Fake>>;

async fn start() -> (Shared, String) {
    let fake: Shared = Arc::default();
    let f = |fake: &Shared| fake.clone();
    let app = Router::new()
        .route(
            "/mcp",
            post({
                let fake = f(&fake);
                move |headers: HeaderMap, body: String| async move { mcp(&fake, headers, body) }
            }),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get({
                let fake = f(&fake);
                move || async move {
                    let base = fake.lock().unwrap().base.clone();
                    axum::Json(json!({
                        "resource": format!("{base}/mcp"),
                        "authorization_servers": [format!("{base}/as")],
                        "scopes_supported": ["notes:read"],
                    }))
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server/as",
            get({
                let fake = f(&fake);
                move || async move {
                    let base = fake.lock().unwrap().base.clone();
                    axum::Json(json!({
                        "issuer": format!("{base}/as"),
                        "authorization_endpoint": format!("{base}/as/authorize"),
                        "token_endpoint": format!("{base}/as/token"),
                        "registration_endpoint": format!("{base}/as/register"),
                        "code_challenge_methods_supported": ["S256"],
                    }))
                }
            }),
        )
        .route(
            "/as/register",
            post({
                let fake = f(&fake);
                move |axum::Json(body): axum::Json<Value>| async move {
                    fake.lock().unwrap().registrations.push(body.clone());
                    (
                        StatusCode::CREATED,
                        axum::Json(json!({"client_id": CLIENT_ID, "redirect_uris": body["redirect_uris"]})),
                    )
                }
            }),
        )
        .route(
            "/as/authorize",
            get({
                let fake = f(&fake);
                move |Query(q): Query<HashMap<String, String>>| async move {
                    fake.lock().unwrap().authorizations.push(q.clone());
                    let location = format!(
                        "{}?code=fake-code-not-real&state={}",
                        q["redirect_uri"],
                        urlencode(&q["state"])
                    );
                    (StatusCode::FOUND, [("location", location)]).into_response()
                }
            }),
        )
        .route(
            "/as/token",
            post({
                let fake = f(&fake);
                move |body: String| async move {
                    let url = reqwest::Url::parse(&format!("http://form.invalid/?{body}")).unwrap();
                    let answer = token(
                        &fake,
                        url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect(),
                    );
                    let slow = fake.lock().unwrap().slow;
                    tokio::time::sleep(slow).await;
                    answer
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    fake.lock().unwrap().base = base.clone();
    fake.lock().unwrap().valid = ACCESS_1.into();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("{base}/mcp"))
}

fn urlencode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn mcp(fake: &Shared, headers: HeaderMap, body: String) -> Response {
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string();
    let mut state = fake.lock().unwrap();
    state.bearers.push(bearer.clone());
    if bearer != state.valid {
        let challenge = if state.bare_challenge {
            "Bearer realm=\"fake\"".to_string()
        } else {
            format!(
                "Bearer realm=\"fake\", resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"notes:read notes:write\"",
                state.base
            )
        };
        return (StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)], "login required")
            .into_response();
    }
    drop(state);
    let message: Value = serde_json::from_str(&body).unwrap_or(json!({}));
    match super::tests::fake_answer(&message) {
        Some(answer) => ([("content-type", "application/json")], answer.to_string()).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

fn token(fake: &Shared, form: HashMap<String, String>) -> Response {
    let mut state = fake.lock().unwrap();
    state.token_forms.push(form.clone());
    let base = state.base.clone();
    if form.get("resource") != Some(&format!("{base}/mcp"))
        || form.get("client_id").map(String::as_str) != Some(CLIENT_ID)
    {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "invalid_target"}))).into_response();
    }
    match form.get("grant_type").map(String::as_str) {
        Some("authorization_code") => {
            let auth = state.authorizations.last().cloned().unwrap_or_default();
            let verifier = form.get("code_verifier").cloned().unwrap_or_default();
            let challenge = {
                use base64::Engine;
                use sha2::Digest;
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(sha2::Sha256::digest(verifier.as_bytes()))
            };
            if form.get("code").map(String::as_str) != Some("fake-code-not-real")
                || auth.get("code_challenge") != Some(&challenge)
                || form.get("redirect_uri") != auth.get("redirect_uri")
            {
                return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "invalid_grant"})))
                    .into_response();
            }
            axum::Json(json!({"access_token": ACCESS_1, "refresh_token": REFRESH_1, "expires_in": 3600, "token_type": "Bearer"}))
                .into_response()
        }
        Some("refresh_token") if form.get("refresh_token").map(String::as_str) == Some(REFRESH_1) => {
            state.valid = ACCESS_2.into();
            axum::Json(json!({"access_token": ACCESS_2, "refresh_token": REFRESH_2, "expires_in": 3600}))
                .into_response()
        }
        _ => (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "invalid_grant"}))).into_response(),
    }
}

/// A browser that follows the authorization redirect, optionally changing what it carries.
fn browser(rewrite: fn(String) -> String) -> impl Fn(&str) + Send + Sync {
    move |url: &str| {
        let url = url.to_string();
        tokio::spawn(async move {
            let client =
                reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
            let answer = client.get(&url).send().await.unwrap();
            let location = answer.headers()["location"].to_str().unwrap().to_string();
            let _ = client.get(rewrite(location)).send().await;
        });
    }
}

fn home() -> (tempfile::TempDir, Paths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    paths.ensure().unwrap();
    (dir, paths)
}

#[tokio::test]
async fn login_discovers_registers_and_the_token_is_used_and_refreshed() {
    let (_dir, paths) = home();
    let (fake, url) = start().await;
    let spec = json!({"url": url, "timeout": 10});

    // Before a login the server says why it refuses.
    let server = McpServer::new("notes", spec.clone(), &paths, &Config::default());
    let err = server.start().await.unwrap_err().0;
    assert!(err.contains("clite-rust mcp login notes"), "{err}");
    server.stop();

    let open = browser(|location| location);
    let options = LoginOptions { on_auth_url: &open, timeout: Duration::from_secs(10) };
    oauth::login(&paths, "notes", &spec, &options).await.unwrap();
    {
        let state = fake.lock().unwrap();
        let registration = &state.registrations[0];
        assert_eq!(registration["token_endpoint_auth_method"], "none");
        let redirect = registration["redirect_uris"][0].as_str().unwrap();
        assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"), "{redirect}");
        let auth = &state.authorizations[0];
        assert_eq!(auth["code_challenge_method"], "S256");
        assert_eq!(auth["resource"], url);
        assert_eq!(auth["scope"], "notes:read notes:write", "the scope of the 401 challenge");
        assert_eq!(auth["client_id"], CLIENT_ID);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = paths.home.join(oauth::MCP_AUTH_FILE);
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    // The tokens are masked wherever the redactor runs.
    let masked = clite_tools::gate::redact(&format!("{ACCESS_1} {REFRESH_1}"));
    assert!(!masked.contains(ACCESS_1) && !masked.contains(REFRESH_1), "{masked}");
    assert_eq!(oauth::login_status(&paths.home, "notes", &url).unwrap()["logged_in"], true);

    // Connected with the token.
    let server = McpServer::new("notes", spec.clone(), &paths, &Config::default());
    server.start().await.unwrap();
    assert!(!server.tools().is_empty());
    assert!(fake.lock().unwrap().bearers.contains(&ACCESS_1.to_string()));

    // The server stops taking the token: one 401, one refresh (which makes ACCESS_2 the valid
    // one), one retry.
    fake.lock().unwrap().valid = "fake-revoked-not-real".into();
    let out = server.call_tool("echo", json!({"text": "after refresh"})).await;
    assert!(out.contains("after refresh"), "{out}");
    let record = oauth::server_record(&paths.home, "notes").unwrap();
    assert_eq!(record["access_token"], ACCESS_2);
    assert_eq!(record["refresh_token"], REFRESH_2);
    assert_eq!(fake.lock().unwrap().token_forms.last().unwrap()["grant_type"], "refresh_token");
    server.stop();

    // A token goes only to the URL it was issued for.
    let moved_url = format!("{url}/elsewhere");
    let moved = json!({"url": moved_url, "timeout": 5});
    assert!(oauth::bearer(&paths, &moved, "notes", &moved_url).await.is_none());
    assert!(oauth::bearer(&paths, &spec, "notes", &url).await.is_some());
    let off = json!({"url": url, "oauth": false});
    let server = McpServer::new("notes", off, &paths, &Config::default());
    let err = server.start().await.unwrap_err().0;
    assert!(err.contains("rejected the request (401)"), "{err}");
    assert_eq!(fake.lock().unwrap().bearers.last().unwrap(), "", "oauth: false sends no token");
    // Nor when the config sets its own header, or switches OAuth off.
    assert!(!oauth::has_own_authorization(&spec));
    assert!(oauth::has_own_authorization(&json!({"headers": {"authorization": "x"}})));

    assert!(oauth::delete_server_tokens(&paths.home, "notes").unwrap());
    assert!(oauth::server_record(&paths.home, "notes").is_none());
    assert!(!oauth::delete_server_tokens(&paths.home, "notes").unwrap());
}

/// Several calls at once find the token refused, here and in another process.
#[tokio::test]
async fn one_refresh_serves_everybody_and_survives_an_interrupted_call() {
    let (_dir, paths) = home();
    let (fake, url) = start().await;
    let spec = json!({"url": url, "timeout": 10});
    let open = browser(|location| location);
    let options = LoginOptions { on_auth_url: &open, timeout: Duration::from_secs(10) };
    oauth::login(&paths, "notes", &spec, &options).await.unwrap();
    fake.lock().unwrap().slow = Duration::from_millis(200);
    let refresh = || oauth::refresh(&paths, &spec, "notes", &url, Some(ACCESS_1));
    // The user stops the turn while the first request is on its way.
    assert!(tokio::time::timeout(Duration::from_millis(100), refresh()).await.is_err());
    let all = futures::future::join_all((0..4).map(|_| refresh())).await;
    assert!(all.iter().all(|token| token.as_ref().unwrap() == ACCESS_2), "{all:?}");
    let refreshes = |form: &&HashMap<String, String>| form["grant_type"] == "refresh_token";
    assert_eq!(fake.lock().unwrap().token_forms.iter().filter(refreshes).count(), 1);
}

#[tokio::test]
async fn a_redirect_with_the_wrong_state_is_refused_and_well_known_discovery_works() {
    let (_dir, paths) = home();
    let (fake, url) = start().await;
    fake.lock().unwrap().bare_challenge = true;
    let spec = json!({"url": url, "oauth": {"scope": "notes:read"}});
    let open = browser(|location| location.replace("state=", "state=forged"));
    let options = LoginOptions { on_auth_url: &open, timeout: Duration::from_secs(10) };
    let err = oauth::login(&paths, "notes", &spec, &options).await.unwrap_err().0;
    assert!(err.contains("wrong state"), "{err}");
    assert!(oauth::server_record(&paths.home, "notes").is_none());
    let state = fake.lock().unwrap();
    assert_eq!(state.authorizations[0]["scope"], "notes:read", "the configured scope wins");
    assert!(state.token_forms.is_empty(), "the code was never exchanged");
}

#[tokio::test]
async fn login_refuses_servers_without_oauth_and_plain_http_endpoints() {
    let (_dir, paths) = home();
    let err =
        oauth::login(&paths, "local", &json!({"command": "x"}), &LoginOptions::default()).await.unwrap_err();
    assert!(err.0.contains("not an HTTP server"));
    let err = oauth::login(
        &paths,
        "r",
        &json!({"url": "http://127.0.0.1:9/mcp", "oauth": false}),
        &LoginOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(err.0.contains("switched off"));
    assert!(oauth::secure_endpoint("https://auth.example.com/token"));
    assert!(oauth::secure_endpoint("http://127.0.0.1:8080/token"));
    assert!(!oauth::secure_endpoint("http://auth.example.com/token"));
    assert!(!oauth::secure_endpoint("ftp://auth.example.com/token"));
    let challenge = oauth::parse_challenge(
        r#"Bearer error="invalid_token", resource_metadata="https://m.example.com/.well-known/oauth-protected-resource", scope="a b""#,
    );
    assert_eq!(
        challenge.resource_metadata.as_deref(),
        Some("https://m.example.com/.well-known/oauth-protected-resource")
    );
    assert_eq!(challenge.scope.as_deref(), Some("a b"));
    assert_eq!(oauth::parse_challenge("Basic realm=\"x\""), oauth::Challenge::default());
    assert_eq!(oauth::canonical_resource("HTTPS://MCP.Example.com/mcp/#x"), "https://mcp.example.com/mcp");
}
