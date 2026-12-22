//! OAuth flows against a fake authorization server on 127.0.0.1 (no browser, no network).

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use serde_json::{Value, json};

use super::*;
use crate::registry::Profile;

#[derive(Default)]
struct Fake {
    /// The code challenge the "browser" saw in the authorization URL.
    challenge: Mutex<String>,
    /// Every form or JSON body the token endpoint received.
    bodies: Mutex<Vec<Vec<(String, String)>>>,
    /// Scripted token-endpoint answers, first to last (the last one repeats).
    answers: Mutex<Vec<(u16, Value)>>,
    device_answer: Mutex<Value>,
    /// Each refresh token is good for one use: the number of the one that is valid now.
    rotating: Mutex<Option<u32>>,
    /// How long the token endpoint takes, after it has used the refresh token up.
    slow: Mutex<std::time::Duration>,
}

/// A login whose access token is about to expire.
fn expiring(refresh: &str) -> Map<String, Value> {
    let mut data = Map::new();
    data.insert("access_token".into(), json!("fake-access-0"));
    data.insert("refresh_token".into(), json!(refresh));
    data.insert("expires_at".into(), json!(now() + 30.0));
    data
}

fn form(body: &str) -> Vec<(String, String)> {
    if body.trim_start().starts_with('{') {
        let v: Value = serde_json::from_str(body).unwrap();
        return v
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
            .collect();
    }
    reqwest::Url::parse(&format!("http://x/?{body}"))
        .unwrap()
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn get<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

async fn token(State(fake): State<Arc<Fake>>, body: String) -> (StatusCode, axum::Json<Value>) {
    let pairs = form(&body);
    // A PKCE exchange must prove it holds the verifier behind the challenge.
    if let Some(verifier) = get(&pairs, "code_verifier") {
        let expected = fake.challenge.lock().unwrap().clone();
        if code_challenge(verifier) != expected {
            fake.bodies.lock().unwrap().push(pairs);
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "invalid_grant", "error_description": "verifier mismatch"})),
            );
        }
    }
    let refresh = get(&pairs, "refresh_token").map(str::to_string);
    fake.bodies.lock().unwrap().push(pairs);
    if let Some(valid) = fake.rotating.lock().unwrap().as_mut() {
        if refresh != Some(format!("fake-refresh-{valid}")) {
            return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "invalid_grant"})));
        }
        *valid += 1;
        *fake.answers.lock().unwrap() = vec![(
            200,
            json!({"access_token": format!("fake-access-{valid}"), "expires_in": 3600,
                   "refresh_token": format!("fake-refresh-{valid}")}),
        )];
    }
    let slow = *fake.slow.lock().unwrap();
    tokio::time::sleep(slow).await;
    let mut answers = fake.answers.lock().unwrap();
    let (status, body) = if answers.len() > 1 { answers.remove(0) } else { answers[0].clone() };
    (StatusCode::from_u16(status).unwrap(), axum::Json(body))
}

async fn device(State(fake): State<Arc<Fake>>, body: String) -> axum::Json<Value> {
    fake.bodies.lock().unwrap().push(form(&body));
    axum::Json(fake.device_answer.lock().unwrap().clone())
}

async fn fake_server(answers: Vec<(u16, Value)>) -> (String, Arc<Fake>) {
    let fake = Arc::new(Fake { answers: Mutex::new(answers), ..Fake::default() });
    let app =
        Router::new().route("/token", post(token)).route("/device", post(device)).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, fake)
}

fn profile(base: &str, style: OAuthStyle) -> Profile {
    let mut p = crate::registry::get_profile("custom", &clite_core::Config::default()).unwrap();
    p.name = "lab".into();
    p.oauth = Some(OAuthConfig {
        flow: "pkce".into(),
        client_id: "clite-test-client".into(),
        authorize_url: format!("{base}/authorize"),
        token_url: format!("{base}/token"),
        device_code_url: format!("{base}/device"),
        scopes: vec!["models".into(), "offline".into()],
        redirect_path: "/callback".into(),
        style,
        ..OAuthConfig::default()
    });
    p
}

fn query(url: &str) -> Vec<(String, String)> {
    reqwest::Url::parse(url).unwrap().query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

/// Run a PKCE login; `browser` turns the authorization URL into the callback the browser
/// would be sent to (None: the user never comes back).
async fn pkce(
    home: &Path,
    p: &Profile,
    fake: &Arc<Fake>,
    browser: impl Fn(&[(String, String)]) -> Option<String> + Send + 'static,
) -> Result<Map<String, Value>, AuthError> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let on_url = move |url: &str| {
        let _ = tx.send(url.to_string());
    };
    let fake2 = fake.clone();
    let style = p.oauth.as_ref().unwrap().style;
    tokio::spawn(async move {
        let Some(url) = rx.recv().await else { return };
        let q = query(&url);
        *fake2.challenge.lock().unwrap() = get(&q, "code_challenge").unwrap().to_string();
        let redirect = match style {
            OAuthStyle::OpenRouter => get(&q, "callback_url"),
            OAuthStyle::Standard => get(&q, "redirect_uri"),
        }
        .unwrap()
        .to_string();
        // A stray request first (a favicon), then the real redirect.
        let origin = redirect.trim_end_matches("/callback").to_string();
        let _ = reqwest::get(format!("{origin}/favicon.ico")).await;
        if let Some(params) = browser(&q) {
            let page = reqwest::get(format!("{redirect}?{params}")).await.unwrap();
            assert!(page.text().await.unwrap().contains("Signed in"));
        }
    });
    let options = LoginOptions {
        timeout: Some(Duration::from_secs(5)),
        callback_port: Some(0),
        on_auth_url: &on_url,
        ..LoginOptions::default()
    };
    login(home, p, None, &options).await
}

#[tokio::test]
async fn pkce_login_stores_tokens_owner_only() {
    let (base, fake) = fake_server(vec![(
        200,
        json!({"access_token": "fake-access-1", "refresh_token": "fake-refresh-1", "expires_in": 3600, "scope": "models", "token_type": "Bearer"}),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&base, OAuthStyle::Standard);
    let data = pkce(dir.path(), &p, &fake, |q| {
        assert_eq!(get(q, "response_type"), Some("code"));
        assert_eq!(get(q, "client_id"), Some("clite-test-client"));
        assert_eq!(get(q, "code_challenge_method"), Some("S256"));
        assert_eq!(get(q, "scope"), Some("models offline"));
        Some(format!("code=good-code&state={}", get(q, "state").unwrap()))
    })
    .await
    .unwrap();
    assert_eq!(data["access_token"], "fake-access-1");
    let sent = fake.bodies.lock().unwrap()[0].clone();
    assert_eq!(get(&sent, "grant_type"), Some("authorization_code"));
    assert_eq!(get(&sent, "code"), Some("good-code"));
    assert!(get(&sent, "redirect_uri").unwrap().starts_with("http://127.0.0.1:"));

    let stored = provider_tokens(dir.path(), "lab").unwrap();
    assert_eq!(stored["refresh_token"], "fake-refresh-1");
    assert_eq!(stored["flow"], "pkce");
    assert!(stored["expires_at"].as_f64().unwrap() > now() + 3000.0);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(auth_file(dir.path())).unwrap()).unwrap();
    assert_eq!(raw["version"], 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(auth_file(dir.path())).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let statuses = list_auth_statuses(dir.path());
    assert_eq!(statuses["lab"]["expired"], false);
    assert_eq!(statuses["lab"]["has_refresh_token"], true);
    assert_eq!(stored_token(dir.path(), "lab"), Some(("fake-access-1".into(), false)));
    assert!(delete_provider_tokens(dir.path(), "lab").unwrap());
    assert!(!delete_provider_tokens(dir.path(), "lab").unwrap());
    assert!(list_auth_statuses(dir.path()).is_empty());
}

#[tokio::test]
async fn pkce_refuses_a_wrong_state_an_error_and_silence() {
    let (base, fake) = fake_server(vec![(200, json!({"access_token": "fake-access-1"}))]).await;
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&base, OAuthStyle::Standard);
    let err = pkce(dir.path(), &p, &fake, |_| Some("code=good-code&state=forged".into())).await.unwrap_err();
    assert_eq!(err.code, "state_mismatch");
    let err = pkce(dir.path(), &p, &fake, |_| Some("error=access_denied".into())).await.unwrap_err();
    assert!(err.message.contains("access_denied"), "{err}");
    let mut short = p.clone();
    short.name = "slow".into();
    let (tx, _rx) = std::sync::mpsc::channel::<String>();
    let on_url = move |u: &str| {
        let _ = tx.send(u.to_string());
    };
    let options = LoginOptions {
        timeout: Some(Duration::from_millis(200)),
        callback_port: Some(0),
        on_auth_url: &on_url,
        ..LoginOptions::default()
    };
    assert_eq!(login_pkce(dir.path(), &short, &options).await.unwrap_err().code, "timeout");
    // A token endpoint that refuses the code.
    let (base, fake) =
        fake_server(vec![(400, json!({"error": "invalid_grant", "error_description": "code expired"}))])
            .await;
    let p = profile(&base, OAuthStyle::Standard);
    let err = pkce(dir.path(), &p, &fake, |q| Some(format!("code=old&state={}", get(q, "state").unwrap())))
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_grant");
    assert!(err.message.contains("code expired"));
    assert!(provider_tokens(dir.path(), "lab").is_none());
}

#[tokio::test]
async fn openrouter_style_trades_the_code_for_a_key() {
    let (base, fake) = fake_server(vec![(200, json!({"key": "fake-or-key-not-real"}))]).await;
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&base, OAuthStyle::OpenRouter);
    let data = pkce(dir.path(), &p, &fake, |q| {
        assert!(get(q, "callback_url").is_some());
        assert!(get(q, "state").is_none() && get(q, "client_id").is_none());
        Some("code=or-code".into())
    })
    .await
    .unwrap();
    assert_eq!(data["access_token"], "fake-or-key-not-real");
    let sent = fake.bodies.lock().unwrap()[0].clone();
    assert_eq!(get(&sent, "code"), Some("or-code"));
    assert_eq!(get(&sent, "code_challenge_method"), Some("S256"));
    assert!(provider_tokens(dir.path(), "lab").unwrap().get("expires_at").is_none());
    // OpenRouter's own profile is set up this way.
    let or = crate::registry::get_profile("openrouter", &clite_core::Config::default()).unwrap();
    assert!(or.supports_oauth());
    let url = authorize_url(or.oauth.as_ref().unwrap(), "http://127.0.0.1:5/callback", "abc", "s");
    assert_eq!(
        url,
        "https://openrouter.ai/auth?callback_url=http%3A%2F%2F127.0.0.1%3A5%2Fcallback&code_challenge=abc&code_challenge_method=S256"
    );
}

#[tokio::test]
async fn device_code_polls_through_pending_and_slow_down() {
    let (base, fake) = fake_server(vec![
        (400, json!({"error": "authorization_pending"})),
        (400, json!({"error": "slow_down"})),
        (400, json!({"error": "authorization_pending"})),
        (200, json!({"access_token": "fake-device-token", "expires_in": 600, "refresh_token": "fake-device-refresh"})),
    ])
    .await;
    *fake.device_answer.lock().unwrap() = json!({"device_code": "dev-123", "user_code": "WDJB-MJHT",
        "verification_uri": "https://example.invalid/device", "verification_uri_complete": "https://example.invalid/device?code=WDJB-MJHT",
        "interval": 0, "expires_in": 30});
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&base, OAuthStyle::Standard);
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let seen = prompts.clone();
    let on_prompt = move |uri: &str, code: &str, complete: &str| {
        seen.lock().unwrap().push((uri.to_string(), code.to_string(), complete.to_string()));
    };
    let options = LoginOptions {
        on_device_prompt: &on_prompt,
        min_poll_interval: Duration::from_millis(5),
        slow_down_step: Duration::from_millis(5),
        ..LoginOptions::default()
    };
    let data = login(dir.path(), &p, Some("device-code"), &options).await.unwrap();
    assert_eq!(data["access_token"], "fake-device-token");
    assert_eq!(data["flow"], "device_code");
    assert_eq!(prompts.lock().unwrap()[0].1, "WDJB-MJHT");
    let bodies = fake.bodies.lock().unwrap().clone();
    assert_eq!(get(&bodies[0], "scope"), Some("models offline"));
    assert_eq!(bodies.len(), 5); // the device request, then four polls
    assert_eq!(get(&bodies[1], "grant_type"), Some("urn:ietf:params:oauth:grant-type:device_code"));
    assert_eq!(get(&bodies[1], "device_code"), Some("dev-123"));

    // The user says no.
    let (base, fake) = fake_server(vec![(400, json!({"error": "access_denied"}))]).await;
    *fake.device_answer.lock().unwrap() = json!({"device_code": "d", "user_code": "u", "verification_uri": "https://example.invalid/d", "interval": 0});
    let p = profile(&base, OAuthStyle::Standard);
    let err = login(dir.path(), &p, Some("device_code"), &options).await.unwrap_err();
    assert_eq!(err.code, "access_denied");
    // An incomplete device answer.
    *fake.device_answer.lock().unwrap() = json!({"device_code": "d"});
    assert_eq!(login_device_code(dir.path(), &p, &options).await.unwrap_err().code, "invalid_response");
}

#[tokio::test]
async fn tokens_are_refreshed_before_they_expire_and_dropped_when_revoked() {
    let (base, fake) = fake_server(vec![(
        200,
        json!({"access_token": "fake-access-2", "expires_in": 3600, "refresh_token": "fake-refresh-2"}),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&base, OAuthStyle::Standard);
    let mut data = Map::new();
    data.insert("access_token".into(), json!("fake-access-1"));
    data.insert("refresh_token".into(), json!("fake-refresh-1"));
    data.insert("expires_at".into(), json!(now() + 30.0)); // inside the refresh leeway
    data.insert("scope".into(), json!("models"));
    save_provider_tokens(dir.path(), "lab", data.clone()).unwrap();
    assert_eq!(stored_token(dir.path(), "lab"), Some(("fake-access-1".into(), true)));
    assert_eq!(valid_token(dir.path(), &p).await.as_deref(), Some("fake-access-2"));
    let sent = fake.bodies.lock().unwrap()[0].clone();
    assert_eq!(get(&sent, "grant_type"), Some("refresh_token"));
    assert_eq!(get(&sent, "refresh_token"), Some("fake-refresh-1"));
    let stored = provider_tokens(dir.path(), "lab").unwrap();
    assert_eq!(
        (stored["refresh_token"].as_str(), stored["scope"].as_str()),
        (Some("fake-refresh-2"), Some("models"))
    );
    // Fresh now: no second refresh.
    assert_eq!(valid_token(dir.path(), &p).await.as_deref(), Some("fake-access-2"));
    assert_eq!(fake.bodies.lock().unwrap().len(), 1);

    // Expired without a refresh token: unusable.
    let mut stale = data.clone();
    stale.remove("refresh_token");
    stale.insert("expires_at".into(), json!(now() - 10.0));
    save_provider_tokens(dir.path(), "lab", stale).unwrap();
    assert!(stored_token(dir.path(), "lab").is_none());
    assert!(list_auth_statuses(dir.path())["lab"]["expired"].as_bool().unwrap());

    // A refused refresh forgets the login.
    let (base, _fake) = fake_server(vec![(400, json!({"error": "invalid_grant"}))]).await;
    let p = profile(&base, OAuthStyle::Standard);
    save_provider_tokens(dir.path(), "lab", data).unwrap();
    let err = refresh_token(dir.path(), &p).await.unwrap_err();
    assert_eq!(err.code, "token_revoked");
    assert!(provider_tokens(dir.path(), "lab").is_none());
    assert!(valid_token(dir.path(), &p).await.is_none());
}

/// A turn, its subagents and another process all notice at once that the token expires.
#[tokio::test]
async fn a_rotating_refresh_token_is_used_once_however_many_ask() {
    let (base, fake) = fake_server(vec![]).await;
    *fake.rotating.lock().unwrap() = Some(0);
    *fake.slow.lock().unwrap() = Duration::from_millis(100);
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&base, OAuthStyle::Standard);
    save_provider_tokens(dir.path(), "lab", expiring("fake-refresh-0")).unwrap();
    let asked = futures::future::join_all((0..5).map(|_| valid_token(dir.path(), &p))).await;
    assert_eq!(asked, vec![Some("fake-access-1".to_string()); 5]);
    assert_eq!(fake.bodies.lock().unwrap().len(), 1);
    assert_eq!(provider_tokens(dir.path(), "lab").unwrap()["refresh_token"], "fake-refresh-1");
}

#[tokio::test]
async fn a_refresh_that_nobody_waits_for_any_more_is_still_stored() {
    let (base, fake) = fake_server(vec![]).await;
    *fake.rotating.lock().unwrap() = Some(0);
    *fake.slow.lock().unwrap() = Duration::from_millis(200);
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&base, OAuthStyle::Standard);
    save_provider_tokens(dir.path(), "lab", expiring("fake-refresh-0")).unwrap();
    // The user stops the turn while the request is on its way.
    let given_up = tokio::time::timeout(Duration::from_millis(100), valid_token(dir.path(), &p)).await;
    assert!(given_up.is_err());
    assert_eq!(valid_token(dir.path(), &p).await.as_deref(), Some("fake-access-1"));
    assert_eq!(fake.bodies.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_server_that_is_down_does_not_end_the_login() {
    let (base, _fake) = fake_server(vec![(503, json!({"error": "temporarily_unavailable"}))]).await;
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&base, OAuthStyle::Standard);
    save_provider_tokens(dir.path(), "lab", expiring("fake-refresh-0")).unwrap();
    assert_eq!(refresh_token(dir.path(), &p).await.unwrap_err().code, "refresh_failed");
    assert!(stored_token(dir.path(), "lab").is_some());
}

#[tokio::test]
async fn a_logout_or_a_new_login_during_a_refresh_wins() {
    let (base, fake) = fake_server(vec![]).await;
    *fake.slow.lock().unwrap() = Duration::from_millis(150);
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&base, OAuthStyle::Standard);
    let refresh = async |meanwhile: &dyn Fn()| {
        *fake.rotating.lock().unwrap() = Some(0);
        save_provider_tokens(dir.path(), "lab", expiring("fake-refresh-0")).unwrap();
        let running = tokio::spawn({
            let (home, p) = (dir.path().to_path_buf(), p.clone());
            async move { refresh_token(&home, &p).await }
        });
        tokio::time::sleep(Duration::from_millis(75)).await;
        meanwhile();
        running.await.unwrap()
    };
    let refused = refresh(&|| assert!(delete_provider_tokens(dir.path(), "lab").unwrap())).await;
    assert_eq!(refused.unwrap_err().code, "logged_out");
    assert!(provider_tokens(dir.path(), "lab").is_none());

    let mut other = expiring("fake-refresh-other");
    other.insert("access_token".into(), json!("fake-access-other"));
    let kept = refresh(&|| save_provider_tokens(dir.path(), "lab", other.clone()).unwrap()).await;
    assert_eq!(kept.unwrap(), "fake-access-other");
    assert_eq!(provider_tokens(dir.path(), "lab").unwrap()["refresh_token"], "fake-refresh-other");
}

#[test]
fn saving_a_login_keeps_a_damaged_store_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(auth_file(dir.path()), r#"{"version": 1, "providers": {"x": {"acc"#).unwrap();
    save_provider_tokens(dir.path(), "lab", expiring("fake-refresh-0")).unwrap();
    assert!(provider_tokens(dir.path(), "lab").is_some());
    let kept = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("auth.json.corrupt-"))
        .count();
    assert_eq!(kept, 1);
}

#[test]
fn pkce_pairs_and_a_broken_store() {
    // S256: base64url(sha256(verifier)) without padding; the expected value was computed
    // separately with Python's hashlib.
    assert_eq!(
        code_challenge("dBjftJeZ4CVP-mJ92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "ngF5GsXcbwljx6u133FFr3Xht9xooA_DuaX_3QwODtc"
    );
    let (v1, c1) = pkce_pair();
    let (v2, _) = pkce_pair();
    assert_ne!(v1, v2);
    assert_eq!(v1.len(), 43);
    assert_eq!(code_challenge(&v1), c1);
    // A broken store is an empty one, never an error.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(auth_file(dir.path()), "{not json").unwrap();
    assert!(list_auth_statuses(dir.path()).is_empty());
    std::fs::write(auth_file(dir.path()), r#"{"version": 99, "providers": {"x": {"access_token": "t"}}}"#)
        .unwrap();
    assert!(provider_tokens(dir.path(), "x").is_none());
}

#[tokio::test]
async fn stored_tokens_are_registered_for_redaction_and_kept_out_of_errors() {
    use clite_core::credentials;
    let access = "fake-redact-access-not-real";
    let refresh = "fake-redact-refresh-not-real";
    let dir = tempfile::tempdir().unwrap();
    let mut data = Map::new();
    data.insert("access_token".into(), json!(access));
    data.insert("refresh_token".into(), json!(refresh));
    save_provider_tokens(dir.path(), "lab", data.clone()).unwrap();
    assert!(credentials::values().contains(access) && credentials::values().contains(refresh));

    // A token found in a store written by another process is registered when read.
    credentials::unregister(access);
    credentials::unregister(refresh);
    assert!(provider_tokens(dir.path(), "lab").is_some());
    assert!(credentials::values().contains(access) && credentials::values().contains(refresh));

    // A server that echoes the refresh token in its refusal: the error does not repeat it.
    let (base, _fake) = fake_server(vec![(
        400,
        json!({"error": "invalid_grant", "error_description": format!("refresh token {refresh} was revoked; Bearer {access}")}),
    )])
    .await;
    let p = profile(&base, OAuthStyle::Standard);
    let err = refresh_token(dir.path(), &p).await.unwrap_err();
    assert_eq!(err.code, "token_revoked");
    assert!(!err.message.contains(refresh) && !err.message.contains(access), "{}", err.message);
    assert!(err.message.contains("refresh token [REDACTED] was revoked"), "{}", err.message);

    // Logging out (the refused refresh dropped the login) forgets the values.
    assert!(provider_tokens(dir.path(), "lab").is_none());
    assert!(!credentials::values().contains(access) && !credentials::values().contains(refresh));
}
