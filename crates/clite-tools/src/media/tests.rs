//! Media tests. Every HTTP call goes to an axum fake on loopback; keys are obviously fake.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use clite_core::{Config, Paths, Tool, ToolContext};
use serde_json::{Value, json};

use super::image::{ImageGenerateTool, image_provider, parse_images};
use super::speech::{self, TextToSpeechTool, Transcriber, audio_seconds_of, speaker, transcriber};
use super::{multipart, slug};

const FAKE_KEY: &str = "fake-test-token-not-real";

#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub method: String,
    pub path: String,
    pub query: String,
    pub auth: String,
    pub content_type: String,
    pub body: Vec<u8>,
}

type Reply = Arc<dyn Fn(&Seen) -> Response + Send + Sync>;

#[derive(Clone)]
struct Fake {
    seen: Arc<Mutex<Vec<Seen>>>,
    reply: Reply,
}

async fn handle(
    State(fake): State<Fake>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let seen = Seen {
        method: method.to_string(),
        path: uri.path().to_string(),
        query: uri.query().unwrap_or("").to_string(),
        auth: header("authorization"),
        content_type: header("content-type"),
        body: body.to_vec(),
    };
    fake.seen.lock().unwrap().push(seen.clone());
    (fake.reply)(&seen)
}

/// A fake API on loopback answering every request with `reply`; returns its base URL.
pub(crate) async fn fake_api(
    reply: impl Fn(&Seen) -> Response + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake { seen: seen.clone(), reply: Arc::new(reply) };
    let app = Router::new().fallback(handle).with_state(fake);
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), seen)
}

fn secrets(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + Send + Sync + use<> {
    let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k: &str| map.get(k).cloned()
}

fn config(yaml: &str) -> Config {
    Config::from_yaml(yaml).unwrap()
}

/// A tiny valid WAV: 16-bit mono at 8 kHz, `samples` samples of silence.
pub(crate) fn tiny_wav(samples: u32) -> Vec<u8> {
    let data_len = samples * 2;
    let mut out = Vec::new();
    out.extend(b"RIFF");
    out.extend((36 + data_len).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes()); // PCM
    out.extend(1u16.to_le_bytes()); // mono
    out.extend(8000u32.to_le_bytes());
    out.extend(16000u32.to_le_bytes()); // byte rate
    out.extend(2u16.to_le_bytes()); // block align
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(data_len.to_le_bytes());
    out.extend(vec![0u8; data_len as usize]);
    out
}

fn ogg_page(granule: u64, serial: u32, sequence: u32, body: &[u8]) -> Vec<u8> {
    let mut page = Vec::new();
    page.extend(b"OggS");
    page.push(0); // version
    page.push(0); // header type
    page.extend(granule.to_le_bytes());
    page.extend(serial.to_le_bytes());
    page.extend(sequence.to_le_bytes());
    page.extend(0u32.to_le_bytes()); // checksum (not checked)
    let mut lacing = Vec::new();
    let mut left = body.len();
    loop {
        let n = left.min(255);
        lacing.push(n as u8);
        left -= n;
        if n < 255 {
            break;
        }
    }
    page.push(lacing.len() as u8);
    page.extend(lacing);
    page.extend(body);
    page
}

/// A tiny Ogg Opus stream that claims `seconds` of audio in its last page.
pub(crate) fn tiny_opus(seconds: f64) -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend([1, 1, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
    let mut out = ogg_page(0, 7, 0, &head);
    out.extend(ogg_page(0, 7, 1, b"OpusTags\0\0\0\0\0\0\0\0"));
    out.extend(ogg_page((seconds * 48_000.0) as u64, 7, 2, &[0xf8, 0xff, 0xfe]));
    out
}

#[test]
fn durations_come_from_the_headers() {
    assert_eq!(audio_seconds_of(&tiny_wav(16_000)), Some(2.0));
    let opus = tiny_opus(3.5);
    assert_eq!(audio_seconds_of(&opus), Some(3.5));
    // A stream that ends on a page with no granule falls back to the page before it.
    let mut padded = opus.clone();
    padded.extend(ogg_page(u64::MAX, 7, 3, b"x"));
    assert_eq!(audio_seconds_of(&padded), Some(3.5));
    // Ogg that is not Opus, and other containers, are left unmeasured.
    let vorbis = ogg_page(48_000, 1, 0, b"\x01vorbis");
    assert_eq!(audio_seconds_of(&vorbis), None);
    assert_eq!(audio_seconds_of(b"ID3\x03\0\0\0"), None);
    // A stray "OggS" inside the last page's data is not taken for a page.
    let mut tricky = tiny_opus(1.0);
    tricky.truncate(tricky.len() - 3);
    tricky.extend(b"OggS");
    assert_eq!(audio_seconds_of(&tricky), None);
}

#[test]
fn limits_and_policy_follow_the_config() {
    let defaults = speech::speech_limits(&Config::default());
    assert_eq!((defaults.max_seconds, defaults.max_bytes, defaults.max_chars), (300.0, 10_000_000.0, 4000.0));
    let c = config("speech:\n  max_seconds: 0\n  max_chars: 10\n  reply_with_voice: [telegram]\n");
    let limits = speech::speech_limits(&c);
    assert_eq!((limits.max_seconds, limits.max_chars), (0.0, 10.0));
    assert!(speech::speaks_on(&c, "telegram"));
    assert!(!speech::speaks_on(&c, "discord"));
}

#[test]
fn providers_are_chosen_by_key_and_preference() {
    let none = secrets(&[]);
    assert!(transcriber(&Config::default(), &none).is_none());
    assert!(speaker(&Config::default(), &none).is_none());

    let openai = secrets(&[("OPENAI_API_KEY", FAKE_KEY)]);
    let t = transcriber(&Config::default(), &openai).unwrap();
    assert_eq!(
        t,
        Transcriber::OpenAi {
            url: speech::TRANSCRIPTIONS_URL.into(),
            key: FAKE_KEY.into(),
            default_model: "whisper-1".into()
        }
    );
    assert_eq!(speaker(&Config::default(), &openai).unwrap().url, speech::SPEECH_URL);

    let groq = secrets(&[("GROQ_API_KEY", FAKE_KEY)]);
    match transcriber(&Config::default(), &groq).unwrap() {
        Transcriber::OpenAi { url, default_model, .. } => {
            assert_eq!(url, speech::GROQ_TRANSCRIPTIONS_URL);
            assert_eq!(default_model, "whisper-large-v3");
        }
        other => panic!("{other:?}"),
    }

    let custom = secrets(&[("CUSTOM_API_KEY", FAKE_KEY), ("CUSTOM_BASE_URL", "http://127.0.0.1:9/v1/")]);
    match transcriber(&Config::default(), &custom).unwrap() {
        Transcriber::OpenAi { url, .. } => assert_eq!(url, "http://127.0.0.1:9/v1/audio/transcriptions"),
        other => panic!("{other:?}"),
    }
    assert_eq!(speaker(&Config::default(), &custom).unwrap().url, "http://127.0.0.1:9/v1/audio/speech");

    // Both keys: name order puts gemini first, unless the config prefers openai.
    let both = secrets(&[("OPENAI_API_KEY", FAKE_KEY), ("GEMINI_API_KEY", FAKE_KEY)]);
    assert_eq!(transcriber(&Config::default(), &both).unwrap().name(), "gemini-transcribe");
    let prefer = config("speech:\n  transcription:\n    provider: openai-transcribe\n");
    assert_eq!(transcriber(&prefer, &both).unwrap().name(), "openai-transcribe");
    // A preferred provider without its key falls through to one that has it.
    let gemini_only = secrets(&[("GOOGLE_API_KEY", FAKE_KEY)]);
    assert_eq!(transcriber(&prefer, &gemini_only).unwrap().name(), "gemini-transcribe");
}

#[tokio::test]
async fn openai_transcription_uploads_the_file_as_multipart() {
    let (base, seen) = fake_api(|_| (StatusCode::OK, "  hello from the fake  \n").into_response()).await;
    let c = config(&format!("speech:\n  transcription:\n    base_url: {base}/v1/audio/transcriptions\n"));
    let t = transcriber(&c, &secrets(&[("OPENAI_API_KEY", FAKE_KEY)])).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("voice.ogg");
    std::fs::write(&path, tiny_opus(1.0)).unwrap();
    let words = t.transcribe(&path, "", "id").await.unwrap();
    assert_eq!(words, "hello from the fake");
    let seen = seen.lock().unwrap();
    let request = &seen[0];
    assert_eq!((request.method.as_str(), request.path.as_str()), ("POST", "/v1/audio/transcriptions"));
    assert_eq!(request.auth, format!("Bearer {FAKE_KEY}"));
    assert!(request.content_type.starts_with("multipart/form-data; boundary="));
    let body = String::from_utf8_lossy(&request.body);
    assert!(body.contains("name=\"model\"\r\n\r\nwhisper-1\r\n"), "{body}");
    assert!(body.contains("name=\"response_format\"\r\n\r\ntext\r\n"));
    assert!(body.contains("name=\"language\"\r\n\r\nid\r\n"));
    assert!(body.contains("name=\"file\"; filename=\"voice.ogg\"\r\nContent-Type: audio/ogg"));
    assert!(request.body.windows(8).any(|w| w == b"OpusHead"));
}

#[tokio::test]
async fn transcription_reads_json_answers_and_reports_api_errors() {
    let (base, _) = fake_api(|seen| {
        if String::from_utf8_lossy(&seen.body).contains("bad-model") {
            (StatusCode::BAD_REQUEST, axum::Json(json!({"error": {"message": "model not found"}})))
                .into_response()
        } else {
            (StatusCode::OK, axum::Json(json!({"text": " json words "}))).into_response()
        }
    })
    .await;
    let t = Transcriber::OpenAi {
        url: format!("{base}/t"),
        key: FAKE_KEY.into(),
        default_model: "whisper-1".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.wav");
    std::fs::write(&path, tiny_wav(80)).unwrap();
    assert_eq!(t.transcribe(&path, "", "").await.unwrap(), "json words");
    let err = t.transcribe(&path, "bad-model", "").await.unwrap_err();
    assert_eq!(err, "OpenAI transcription failed: model not found");
}

#[tokio::test]
async fn gemini_transcription_sends_the_audio_inline() {
    let (base, seen) = fake_api(|_| {
        axum::Json(json!({"candidates": [{"content": {"parts": [{"text": "halo "}, {"text": "dunia"}]}}]}))
            .into_response()
    })
    .await;
    let c = config(&format!("speech:\n  transcription:\n    gemini_base_url: {base}\n"));
    let t = transcriber(&c, &secrets(&[("GEMINI_API_KEY", FAKE_KEY)])).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("voice.ogg");
    std::fs::write(&path, tiny_opus(1.0)).unwrap();
    assert_eq!(t.transcribe(&path, "", "Indonesian").await.unwrap(), "halo dunia");
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].path, "/v1beta/models/gemini-2.0-flash:generateContent");
    assert_eq!(seen[0].query, format!("key={FAKE_KEY}"));
    let body: Value = serde_json::from_slice(&seen[0].body).unwrap();
    let parts = &body["contents"][0]["parts"];
    assert_eq!(parts[0]["inlineData"]["mimeType"], "audio/ogg");
    let audio =
        base64::engine::general_purpose::STANDARD.decode(parts[0]["inlineData"]["data"].as_str().unwrap());
    assert_eq!(audio.unwrap(), tiny_opus(1.0));
    assert_eq!(parts[1]["text"], "Generate a transcript of the speech. The language is Indonesian.");
}

#[tokio::test]
async fn synthesis_posts_json_and_checks_speed() {
    let (base, seen) = fake_api(|_| (StatusCode::OK, b"ID3fake-mp3".to_vec()).into_response()).await;
    let c = config(&format!("speech:\n  speech:\n    base_url: {base}/v1/audio/speech\n"));
    let s = speaker(&c, &secrets(&[("OPENAI_API_KEY", FAKE_KEY)])).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("x.mp3");
    s.synthesize("Selamat pagi", &out, "", "", 1.5).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), b"ID3fake-mp3");
    let body: Value = serde_json::from_slice(&seen.lock().unwrap()[0].body).unwrap();
    assert_eq!(
        body,
        json!({"model": "gpt-4o-mini-tts", "input": "Selamat pagi", "voice": "alloy", "response_format": "mp3", "speed": 1.5})
    );
    let err = s.synthesize("x", &out, "", "", 9.0).await.unwrap_err();
    assert!(err.contains("between 0.25 and 4"), "{err}");
}

fn tool_ctx(home: &std::path::Path, cwd: &std::path::Path, yaml: &str) -> ToolContext {
    std::fs::write(home.join(".env"), format!("OPENAI_API_KEY={FAKE_KEY}\n")).unwrap();
    let mut ctx = ToolContext::for_test(cwd.to_path_buf(), Paths::at(home));
    ctx.config = Arc::new(config(yaml));
    ctx
}

#[tokio::test]
async fn text_to_speech_writes_under_spoken() {
    let (base, _) = fake_api(|_| (StatusCode::OK, b"ID3audio".to_vec()).into_response()).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ctx = tool_ctx(
        home.path(),
        cwd.path(),
        &format!("speech:\n  max_chars: 50\n  speech:\n    base_url: {base}/speech\n    voice: nova\n"),
    );
    let out: Value =
        serde_json::from_str(&TextToSpeechTool.call(json!({"text": "Hello, World!"}), &ctx).await).unwrap();
    let path = cwd.path().join("spoken/hello-world.mp3");
    assert_eq!(out["path"], path.display().to_string());
    assert_eq!(out["bytes"], 8);
    assert_eq!(out["provider"], "openai-speech");
    assert_eq!(std::fs::read(&path).unwrap(), b"ID3audio");

    let named: Value = serde_json::from_str(
        &TextToSpeechTool.call(json!({"text": "x", "output_name": "Morning Brief"}), &ctx).await,
    )
    .unwrap();
    assert!(named["path"].as_str().unwrap().ends_with("spoken/morning-brief.mp3"));

    let long = TextToSpeechTool.call(json!({"text": "a".repeat(51)}), &ctx).await;
    assert!(long.contains("keep it under 50"), "{long}");
    let empty = TextToSpeechTool.call(json!({"text": "  "}), &ctx).await;
    assert!(empty.contains("text is required"));
}

#[test]
fn images_parse_and_slugs_match_python() {
    let data = base64::engine::general_purpose::STANDARD.encode(b"\x89PNGfake");
    let images = parse_images(&json!({"data": [
        {"b64_json": data, "revised_prompt": " a cat "},
        {"url": "https://example.invalid/x.png"},
        {"b64_json": data, "output_format": "webp"},
    ]}));
    assert_eq!(images.len(), 2);
    assert_eq!(images[0].media_type, "image/png");
    assert_eq!(images[0].revised_prompt.as_deref(), Some("a cat"));
    assert_eq!(images[1].media_type, "image/webp");
    assert_eq!(slug("A Red Fox, at Dawn!", "image"), "a-red-fox-at-dawn");
    assert_eq!(slug("!!!", "image"), "image");
    assert_eq!(slug(&"ab ".repeat(40), "image").len(), 59);
    assert!(image_provider(&Config::default(), &secrets(&[])).is_none());
}

#[tokio::test]
async fn image_generate_saves_files_in_the_working_directory() {
    let png = b"\x89PNG\r\n\x1a\nfake".to_vec();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    let (base, seen) = fake_api(move |seen| {
        let body: Value = serde_json::from_slice(&seen.body).unwrap_or(Value::Null);
        let n = body["n"].as_u64().unwrap_or(1);
        let items: Vec<Value> =
            (0..n).map(|_| json!({"b64_json": encoded, "revised_prompt": "a fox"})).collect();
        axum::Json(json!({"data": items})).into_response()
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let ctx =
        tool_ctx(home.path(), cwd.path(), &format!("image:\n  base_url: {base}/v1/images/generations\n"));
    assert!(ImageGenerateTool.is_available(&{
        let mut c = (*ctx.config).clone();
        c.path = Some(home.path().join("config.yaml"));
        c
    }));

    let out: Value = serde_json::from_str(
        &ImageGenerateTool.call(json!({"prompt": "A fox", "size": "1024x1024", "count": "2"}), &ctx).await,
    )
    .unwrap();
    let images = out["images"].as_array().unwrap();
    assert_eq!(images.len(), 2);
    assert!(images[0]["path"].as_str().unwrap().ends_with("generated-images/a-fox-1.png"));
    assert_eq!(images[1]["revised_prompt"], "a fox");
    assert_eq!(std::fs::read(cwd.path().join("generated-images/a-fox-2.png")).unwrap(), png);
    let sent: Value = serde_json::from_slice(&seen.lock().unwrap()[0].body).unwrap();
    assert_eq!(sent, json!({"model": "gpt-image-1", "prompt": "A fox", "n": 2, "size": "1024x1024"}));
    assert_eq!(seen.lock().unwrap()[0].auth, format!("Bearer {FAKE_KEY}"));

    let bad = ImageGenerateTool.call(json!({"prompt": "x", "size": "10x10"}), &ctx).await;
    assert!(bad.contains("not supported by openai-images"), "{bad}");
    let denied = ImageGenerateTool
        .call(json!({"prompt": "x", "output_name": "secret"}), &{
            let mut c = ctx.clone();
            c.cwd = cwd.path().join("x.denied");
            c
        })
        .await;
    assert!(denied.contains("Refused to write"), "{denied}");
}

#[test]
fn multipart_shape() {
    let (boundary, body) = multipart(&[("a", "1".into())], "file", "n\"ame.wav", "audio/wav", b"DATA");
    let text = String::from_utf8(body).unwrap();
    assert!(text.starts_with(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"a\"")));
    assert!(text.contains("filename=\"n_ame.wav\"\r\nContent-Type: audio/wav\r\n\r\nDATA\r\n"));
    assert!(text.ends_with(&format!("--{boundary}--\r\n")));
}
