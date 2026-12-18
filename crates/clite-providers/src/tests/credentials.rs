use super::*;

#[tokio::test]
async fn an_oauth_login_is_the_credential_and_is_refreshed_before_use() {
    use axum::routing::post;
    // The token endpoint: answers every refresh with a new access token.
    let refreshes = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let log = refreshes.clone();
    let app = axum::Router::new().route(
        "/token",
        post(move |body: String| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(body);
                axum::Json(json!({"access_token": "fake-access-new", "expires_in": 3600}))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let auth_base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (base, seen) = serve(sse_script(
        &[json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]})],
        true,
    ))
    .await;
    let (_d, paths, config) = home(
        "",
        &format!(
            "providers:\n  lab:\n    base_url: {base}/v1\n    api_key_env: LAB_KEY_NOT_SET\n    models: [m-1]\n    oauth:\n      flow: device_code\n      client_id: clite-test\n      token_url: {auth_base}/token\n      device_code_url: {auth_base}/device\n      scopes: models offline\n"
        ),
    );
    let profile = get_profile("lab", &config).unwrap();
    assert!(profile.supports_oauth());
    assert_eq!(profile.oauth.as_ref().unwrap().scopes, vec!["models", "offline"]);
    // Not logged in: the error says how to log in.
    let err = resolve_route(&paths, &config, Some("lab"), None).unwrap_err().to_string();
    assert!(err.contains("clite-rust auth login lab"), "{err}");
    assert!(!profile.is_configured(&paths));

    let mut tokens = serde_json::Map::new();
    tokens.insert("access_token".into(), json!("fake-access-old"));
    tokens.insert("refresh_token".into(), json!("fake-refresh"));
    tokens.insert("expires_at".into(), json!(1.0)); // long expired, but refreshable
    oauth::save_provider_tokens(&paths.home, "lab", tokens).unwrap();
    assert!(profile.is_configured(&paths));
    let route = resolve_route(&paths, &config, Some("lab"), None).unwrap();
    let provider = build_provider(&paths, &config, &route).unwrap();
    let (r, _) = complete(provider.as_ref(), &chat_request(vec![Message::user("hi")])).await;
    assert_eq!(r.unwrap().content.as_deref(), Some("hi"));
    assert_eq!(seen.lock().unwrap()[0].header("authorization").as_deref(), Some("Bearer fake-access-new"));
    assert!(refreshes.lock().unwrap()[0].contains("grant_type=refresh_token"));
    assert_eq!(oauth::stored_token(&paths.home, "lab"), Some(("fake-access-new".into(), false)));
}

fn fake_aws() -> sigv4::AwsCredentials {
    sigv4::AwsCredentials {
        access_key: "FAKE-ACCESS-ID-NOT-REAL".into(),
        secret_key: "fake-test-secret-not-real".into(),
        region: "us-west-2".into(),
        session_token: Some("fake-session-token-not-real".into()),
    }
}

#[test]
fn bedrock_routes_need_its_endpoint_and_aws_credentials() {
    if ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"].iter().any(|k| std::env::var(k).is_ok()) {
        return; // this machine's own AWS credentials would win over the test's
    }
    let bedrock = "https://bedrock-runtime.us-west-2.amazonaws.com/openai/v1";
    let cfg =
        format!("model:\n  provider: bedrock\n  base_url: {bedrock}\n  default: openai.gpt-oss-120b-1:0\n");
    let (_d, paths, config) = home("", &cfg);
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY"), "{err}");
    assert!(!get_profile("bedrock", &config).unwrap().is_configured(&paths));

    let env = "AWS_ACCESS_KEY_ID=FAKE-ACCESS-ID-NOT-REAL\nAWS_SECRET_ACCESS_KEY=fake-test-secret-not-real\n";
    let (_d, paths, config) = home(env, &cfg);
    assert!(get_profile("bedrock", &config).unwrap().is_configured(&paths));
    let route = resolve_route(&paths, &config, None, None).unwrap();
    assert_eq!((route.provider.as_str(), route.api_mode.as_str()), ("bedrock", "chat_completions"));
    let provider = build_provider(&paths, &config, &route).unwrap();
    assert_eq!(provider.name(), "bedrock");

    // Any other endpoint needs the whole credential JSON, named by model.api_key_env.
    let cfg = "model:\n  provider: bedrock\n  base_url: https://proxy.example/openai/v1\n  default: m\n";
    let (_d, paths, config) = home(env, cfg);
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("bedrock-runtime.REGION.amazonaws.com"), "{err}");
    let env = format!("{env}LAB_AWS_JSON={}\n", fake_aws().to_json());
    let (_d, paths, config) = home(&env, &format!("{cfg}  api_key_env: LAB_AWS_JSON\n"));
    assert!(resolve_route(&paths, &config, None, None).is_ok());

    // Signing covers the Chat Completions endpoint only.
    let mut ep = Endpoint::new(get_profile("bedrock", &config).unwrap(), "m", bedrock, &fake_aws().to_json());
    ep.api_mode = API_MODE_RESPONSES.into();
    let Err(err) = HttpProvider::new(ep) else { panic!("responses accepted") };
    assert!(err.to_string().contains("chat_completions endpoint only"), "{err}");
}

#[tokio::test]
async fn bedrock_requests_carry_a_sigv4_signature_over_the_exact_body() {
    let (base, seen) = serve(sse_script(
        &[json!({"choices": [{"delta": {"content": "signed"}, "finish_reason": "stop"}]})],
        true,
    ))
    .await;
    let creds = fake_aws();
    let profile = get_profile("bedrock", &Config::default()).unwrap();
    let ep = Endpoint::new(profile, "m-1", &format!("{base}/openai/v1"), &creds.to_json());
    let provider = HttpProvider::new(ep).unwrap();
    let (r, _) = complete(&provider, &chat_request(vec![Message::user("hi")])).await;
    assert_eq!(r.unwrap().content.as_deref(), Some("signed"));

    let got = &seen.lock().unwrap()[0];
    let auth = got.header("authorization").unwrap();
    assert!(!auth.contains("not-real\""), "the credential JSON never becomes a header");
    assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=FAKE-ACCESS-ID-NOT-REAL/"), "{auth}");
    assert!(auth.contains("/us-west-2/bedrock/aws4_request"), "{auth}");
    assert_eq!(got.header("x-amz-security-token").as_deref(), Some("fake-session-token-not-real"));
    // Recompute the signature from what arrived: the signed headers' values and the body.
    let signed = auth.split("SignedHeaders=").nth(1).unwrap().split(',').next().unwrap();
    let headers: Vec<(String, String)> = signed
        .split(';')
        .filter(|h| !["host", "x-amz-date", "x-amz-security-token"].contains(h))
        .map(|h| (h.to_string(), got.header(h).unwrap()))
        .collect();
    let date = got.header("x-amz-date").unwrap();
    let now = chrono::NaiveDateTime::parse_from_str(&date, "%Y%m%dT%H%M%SZ").unwrap().and_utc();
    let body = serde_json::to_vec(&got.body).unwrap();
    let url = format!("{base}{}", got.path());
    let expected = sigv4::sign("POST", &url, &headers, &body, &creds, "bedrock", now).unwrap();
    assert_eq!(&expected.last().unwrap().1, &auth);
}

/// A throwaway RSA key made for this test run (never stored in the repository), as PKCS#8 PEM.
fn throwaway_rsa_key(dir: &std::path::Path) -> Option<String> {
    let path = dir.join("throwaway.pem");
    let ok = std::process::Command::new("openssl")
        .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"])
        .arg(&path)
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    ok.then(|| std::fs::read_to_string(&path).ok()).flatten()
}

#[tokio::test]
async fn vertex_trades_a_signed_service_account_jwt_for_a_cached_token() {
    use axum::routing::post;
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    let dir = tempfile::tempdir().unwrap();
    let Some(pem) = throwaway_rsa_key(dir.path()) else {
        eprintln!("skipped: openssl is not available to make a throwaway key");
        return;
    };
    let der: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let pair = ring::signature::RsaKeyPair::from_pkcs8(&STANDARD.decode(der).unwrap()).unwrap();
    let public = pair.public().as_ref().to_vec();

    let exchanges = std::sync::Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = exchanges.clone();
    let app = axum::Router::new().route(
        "/token",
        post(move |body: String| {
            let log = log.clone();
            let public = public.clone();
            async move {
                let form: std::collections::HashMap<String, String> =
                    reqwest::Url::parse(&format!("http://form/?{body}"))
                        .unwrap()
                        .query_pairs()
                        .into_owned()
                        .collect();
                assert_eq!(form["grant_type"], "urn:ietf:params:oauth:grant-type:jwt-bearer");
                let parts: Vec<&str> = form["assertion"].split('.').collect();
                let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
                let input = format!("{}.{}", parts[0], parts[1]);
                ring::signature::UnparsedPublicKey::new(
                    &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                    &public,
                )
                .verify(input.as_bytes(), &signature)
                .expect("the assertion is signed with the service account's key");
                let header: Value =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
                let claims: Value =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
                log.lock().unwrap().push(json!({"header": header, "claims": claims}));
                axum::Json(
                    json!({"access_token": "fake-vertex-token", "expires_in": 3600, "token_type": "Bearer"}),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_url = format!("http://127.0.0.1:{}/token", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (base, seen) = serve(sse_script(
        &[json!({"choices": [{"delta": {"content": "from vertex"}, "finish_reason": "stop"}]})],
        true,
    ))
    .await;
    let account = json!({
        "type": "service_account",
        "client_email": "bot@fake-project.iam.gserviceaccount.com",
        "private_key_id": "fake-key-id",
        "private_key": pem,
        "token_uri": vertex::TOKEN_URL,
    })
    .to_string();
    let profile = get_profile("vertex", &Config::default()).unwrap();
    let mut ep = Endpoint::new(profile, "google/gemini-3-flash", &base, &account);
    ep.token_url = Some(token_url);
    let provider = HttpProvider::new(ep).unwrap();
    for _ in 0..2 {
        let (r, _) = complete(&provider, &chat_request(vec![Message::user("hi")])).await;
        assert_eq!(r.unwrap().content.as_deref(), Some("from vertex"));
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for got in seen.iter() {
        assert_eq!(got.header("authorization").as_deref(), Some("Bearer fake-vertex-token"));
    }
    let exchanges = exchanges.lock().unwrap();
    assert_eq!(exchanges.len(), 1, "the token is reused until it nears expiry");
    let (header, claims) = (&exchanges[0]["header"], &exchanges[0]["claims"]);
    assert_eq!(header, &json!({"alg": "RS256", "typ": "JWT", "kid": "fake-key-id"}));
    assert_eq!(claims["iss"], "bot@fake-project.iam.gserviceaccount.com");
    assert_eq!(claims["aud"], vertex::TOKEN_URL);
    assert_eq!(claims["scope"], vertex::SCOPE);
    assert_eq!(claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(), 3600);
}

#[tokio::test]
async fn a_refused_vertex_exchange_says_one_thing_and_leaks_nothing() {
    use axum::routing::post;
    let app = axum::Router::new().route(
        "/token",
        post(|| async {
            (axum::http::StatusCode::BAD_REQUEST, "invalid_grant: echoing fake-test-key-not-real")
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_url = format!("http://127.0.0.1:{}/token", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let dir = tempfile::tempdir().unwrap();
    let Some(pem) = throwaway_rsa_key(dir.path()) else { return };
    let account = json!({
        "type": "service_account",
        "client_email": "bot@fake-project.iam.gserviceaccount.com",
        "private_key": pem,
        "token_uri": vertex::TOKEN_URL,
    })
    .to_string();
    let mut ep = Endpoint::new(
        get_profile("vertex", &Config::default()).unwrap(),
        "m",
        "http://127.0.0.1:9",
        &account,
    );
    ep.token_url = Some(token_url);
    let provider = HttpProvider::new(ep).unwrap();
    let (r, _) = complete(&provider, &chat_request(vec![Message::user("hi")])).await;
    let err = r.unwrap_err().to_string();
    assert!(err.contains(vertex::EXCHANGE_FAILED), "{err}");
    assert!(!err.contains("fake-test-key") && !err.contains("PRIVATE KEY"), "{err}");
}

#[test]
fn vertex_routes_check_the_endpoint_and_the_account() {
    if std::env::var("GOOGLE_SERVICE_ACCOUNT_JSON").is_ok() {
        return;
    }
    let account = json!({
        "type": "service_account",
        "client_email": "bot@fake-project.iam.gserviceaccount.com",
        "private_key": "fake-test-key-not-real",
        "token_uri": vertex::TOKEN_URL,
    });
    let env = format!("GOOGLE_SERVICE_ACCOUNT_JSON='{account}'\n");
    let good =
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/endpoints/openapi";
    let (_d, paths, config) = home(
        &env,
        &format!("model:\n  provider: vertex\n  base_url: {good}\n  default: google/gemini-3-flash\n"),
    );
    let route = resolve_route(&paths, &config, None, None).unwrap();
    assert_eq!(route.provider, "vertex");
    assert!(get_profile("vertex", &config).unwrap().is_configured(&paths));
    let (_d, paths, config) =
        home(&env, "model:\n  provider: vertex\n  base_url: https://proxy.example/v1\n  default: m\n");
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("Vertex regional"), "{err}");
    let (_d, paths, config) =
        home("", &format!("model:\n  provider: vertex\n  base_url: {good}\n  default: m\n"));
    let err = resolve_route(&paths, &config, None, None).unwrap_err().to_string();
    assert!(err.contains("GOOGLE_SERVICE_ACCOUNT_JSON"), "{err}");
}
