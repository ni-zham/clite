use super::*;

use std::sync::Mutex;

use tokio::net::TcpListener;

#[test]
fn stems_match_the_python_reference() {
    for (word, root) in [
        ("dikonfigurasikan", "konfigurasi"),
        ("konfigurasi", "konfiguras"),
        ("running", "runn"),
        ("memperbaiki", "baik"),
        ("cats", "cats"),
        ("été", "été"),
    ] {
        assert_eq!(stem(word), root, "{word}");
    }
    assert_eq!(crc32(b"w:running"), 3_565_921_046);
    assert_eq!(crc32("c:<ét".as_bytes()), 3_582_632_437);
}

#[test]
fn hashing_vectors_match_the_python_reference() {
    // Computed with the Python implementation (HashingEmbedder(32)).
    let expected = [
        0.075909092438,
        -0.216883121251,
        0.151818184876,
        -0.151818184876,
        0.173506497001,
        0.0,
        0.0,
        0.0,
        0.325324681876,
        -0.216883121251,
        0.0,
        0.0,
        0.097597404563,
        0.151818184876,
        0.0,
        0.0,
        0.0,
        -0.535702096612,
        -0.065064936375,
        0.151818184876,
        0.151818184876,
        0.0,
        0.302150108882,
        -0.151818184876,
        -0.151818184876,
        0.368701306127,
        0.0,
        -0.151818184876,
        0.227727277314,
        0.0,
        0.0,
        0.0,
    ];
    let e = HashingEmbedder::new(8);
    assert_eq!((e.dimensions, e.space.as_str()), (32, "hash-v1:32"));
    let v = e.embed("Dikonfigurasikan ulang: konfigurasi server_01 Running running ÉTÉ");
    for (got, want) in v.iter().zip(expected) {
        assert!((got - want).abs() < 1e-9, "{got} vs {want}");
    }
    let q: Vec<i8> = quantize(&v).into_iter().map(|b| b as i8).collect();
    assert_eq!(
        q,
        [
            10, -28, 19, -19, 22, 0, 0, 0, 41, -28, 0, 0, 12, 19, 0, 0, 0, -68, -8, 19, 19, 0, 38, -19, -19,
            47, 0, -19, 29, 0, 0, 0
        ]
    );
    assert!((cosine_quantized(&quantize(&v), &quantize(&v)) - 1.0).abs() < 0.01);
    assert!((cosine(&dequantize(&quantize(&v)), &v) - 1.0).abs() < 0.001);
    // Word forms land near each other; unrelated text does not.
    let e = HashingEmbedder::new(256);
    let near = cosine(&e.embed("dikonfigurasikan"), &e.embed("konfigurasi"));
    let far = cosine(&e.embed("dikonfigurasikan"), &e.embed("pisang goreng"));
    assert!(near > 0.3 && near > far + 0.2, "{near} {far}");
    assert_eq!(e.embed(""), vec![0.0; 256]);
}

#[test]
fn rank_fusion_rewards_agreement() {
    let merged = reciprocal_rank_fusion(&[vec!["a", "b", "c"], vec!["c", "a"]], 60);
    let keys: Vec<&str> = merged.iter().map(|(k, _)| *k).collect();
    assert_eq!(keys, ["a", "c", "b"]);
    assert!((merged[0].1 - (1.0 / 61.0 + 1.0 / 62.0)).abs() < 1e-12);
}

fn home(env: &str, config: &str) -> (tempfile::TempDir, Paths, Config) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), env).unwrap();
    std::fs::write(dir.path().join("config.yaml"), config).unwrap();
    let paths = Paths::at(dir.path());
    let config = Config::load(&paths.config_file()).unwrap();
    (dir, paths, config)
}

#[test]
fn settings_and_setup_follow_config() {
    let (_d, paths, config) = home("", "embeddings:\n  provider: ollama\n  hash_dimensions: 64\n");
    assert_eq!(hashing_embedder(&config).dimensions, 64);
    let e = provider_embedder(&paths, &config).unwrap();
    assert_eq!(e.space, "ollama:qwen3-embedding:0.6b:native");
    assert_eq!(e.base_url, "http://localhost:11434/v1");
    assert!(e.profile.embedding_query_prefix("Qwen3-Embedding:4b").starts_with("Instruct:"));
    // No embedder configured, or one that cannot be set up: the built-in space alone.
    let (_d, paths, config) = home("", "model:\n  provider: mock\n");
    assert!(provider_embedder(&paths, &config).is_none());
    let (_d, paths, config) = home("", "embeddings:\n  provider: groq\n");
    let err = ProviderEmbedder::new(&paths, &config, EmbeddingSettings::from_config(&config)).unwrap_err();
    assert!(err.0.contains("set embeddings.model"), "{err}");
    let (_d, paths, config) = home("", "embeddings:\n  provider: bedrock\n  model: m\n");
    assert!(provider_embedder(&paths, &config).is_none());
    let (_d, paths, config) = home(
        "",
        "embeddings:\n  provider: custom\n  model: m\n  base_url: http://127.0.0.1:9/v1\n  api_key_env: EMB_KEY_NOT_SET\n",
    );
    let err = ProviderEmbedder::new(&paths, &config, EmbeddingSettings::from_config(&config)).unwrap_err();
    assert!(err.0.contains("EMB_KEY_NOT_SET"), "{err}");
}

#[tokio::test]
async fn provider_vectors_are_batched_ordered_redacted_and_checked() {
    use axum::routing::post;
    let seen = Arc::new(Mutex::new(Vec::<(Option<String>, Value)>::new()));
    let log = seen.clone();
    let app = axum::Router::new().route(
        "/v1/embeddings",
        post(move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
            let log = log.clone();
            async move {
                let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(str::to_string);
                log.lock().unwrap().push((auth, body.clone()));
                let inputs = body["input"].as_array().unwrap().clone();
                // Rows come back in reverse; `index` says where each belongs.
                let rows: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .rev()
                    .map(|(i, text)| {
                        let n = text.as_str().unwrap().len() as f64;
                        json!({"index": i, "embedding": [n, 0.0, 0.0, 0.0]})
                    })
                    .collect();
                axum::Json(json!({"data": rows}))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}/v1", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (_d, paths, config) = home(
        "EMB_KEY=fake-test-key-not-real\n",
        &format!(
            "embeddings:\n  provider: dashscope\n  base_url: {base}\n  api_key_env: EMB_KEY\n  dimensions: 4\n"
        ),
    );
    let mut e = provider_embedder(&paths, &config)
        .unwrap()
        .with_redactor(Arc::new(|t: &str| t.replace("sk-secret", "[REDACTED]")));
    assert_eq!(e.space, "dashscope:text-embedding-v4:4");
    let texts: Vec<String> = (0..12).map(|i| format!("{} sk-secret", "x".repeat(i))).collect();
    let vectors = e.embed_documents(&texts, &CancellationToken::new()).await.unwrap();
    assert_eq!(vectors.len(), 12);
    assert!(vectors.iter().all(|v| v == &vec![1.0, 0.0, 0.0, 0.0]));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "DashScope takes 10 inputs per request");
        assert_eq!(seen[0].0.as_deref(), Some("Bearer fake-test-key-not-real"));
        assert_eq!(seen[0].1["dimensions"], 4);
        assert_eq!(seen[0].1["model"], "text-embedding-v4");
        assert_eq!(seen[1].1["input"][0], "xxxxxxxxxx [REDACTED]");
        assert!(!seen.iter().any(|(_, b)| b.to_string().contains("sk-secret")));
    }

    // A server that ignores the requested size is refused.
    let (_d, paths, config) = home(
        "EMB_KEY=fake-test-key-not-real\n",
        &format!(
            "embeddings:\n  provider: custom\n  model: m\n  base_url: {base}\n  api_key_env: EMB_KEY\n  dimensions: 8\n"
        ),
    );
    let mut e = provider_embedder(&paths, &config).unwrap();
    let err = e.embed_query("hello", &CancellationToken::new()).await.unwrap_err();
    assert!(err.0.contains("asked for 8 dimensions, got 4"), "{err}");
}
