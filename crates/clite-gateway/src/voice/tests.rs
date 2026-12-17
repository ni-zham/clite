//! Voice messages in and spoken answers out, against a fake speech API on loopback. Keys are
//! made up and the recordings are generated here, a few bytes each.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use clite_core::{Config, Paths};
use clite_rpc::hub::DefaultFactory;

use super::*;
use crate::event::{Attachment, ChatType, MessageEvent};
use crate::local::LocalAdapter;
use crate::runner::{Runner, RunnerOptions};

const WAIT: Duration = Duration::from_secs(15);
const FAKE_ENV: &str = "OPENAI_API_KEY=fake-test-token-not-real\n";

type Requests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

#[derive(Clone)]
struct Fake {
    seen: Requests,
    transcript: Arc<Mutex<(u16, String)>>,
}

async fn handle(State(fake): State<Fake>, uri: Uri, body: Bytes) -> Response {
    fake.seen.lock().unwrap().push((uri.path().to_string(), body.to_vec()));
    if uri.path().ends_with("/audio/speech") {
        return (StatusCode::OK, b"ID3fake-mp3-bytes".to_vec()).into_response();
    }
    let (status, text) = fake.transcript.lock().unwrap().clone();
    if status != 200 {
        return (
            StatusCode::from_u16(status).unwrap(),
            axum::Json(serde_json::json!({"error": {"message": text}})),
        )
            .into_response();
    }
    (StatusCode::OK, text).into_response()
}

async fn fake_speech_api(transcript: &str) -> (String, Fake) {
    let fake = Fake {
        seen: Arc::new(Mutex::new(Vec::new())),
        transcript: Arc::new(Mutex::new((200, transcript.to_string()))),
    };
    let app = Router::new().fallback(handle).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, fake)
}

fn speech_config(base: &str, extra: &str) -> String {
    format!(
        "speech:\n  transcription:\n    provider: openai-transcribe\n    base_url: {base}/v1/audio/transcriptions\n  \
         speech:\n    base_url: {base}/v1/audio/speech\n{extra}"
    )
}

fn ogg_page(granule: u64, sequence: u32, body: &[u8]) -> Vec<u8> {
    let mut page = b"OggS\0\0".to_vec();
    page.extend(granule.to_le_bytes());
    page.extend(9u32.to_le_bytes());
    page.extend(sequence.to_le_bytes());
    page.extend(0u32.to_le_bytes());
    page.push(1);
    page.push(body.len() as u8);
    page.extend(body);
    page
}

/// A tiny Ogg Opus stream that claims `seconds` of audio.
pub(crate) fn tiny_opus(seconds: f64) -> Vec<u8> {
    let mut out = ogg_page(0, 0, b"OpusHead\x01\x01\0\0\x80\xbb\0\0\0\0\0");
    out.extend(ogg_page(0, 1, b"OpusTags\0\0\0\0\0\0\0\0"));
    out.extend(ogg_page((seconds * 48_000.0) as u64, 2, &[0xf8, 0xff, 0xfe]));
    out
}

fn voice_attachment() -> Attachment {
    Attachment {
        kind: "voice".into(),
        file_id: "v1".into(),
        file_name: "voice.ogg".into(),
        ..Attachment::default()
    }
}

fn home_with(env: &str, config: &str) -> (tempfile::TempDir, Paths, Config) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), env).unwrap();
    std::fs::write(dir.path().join("config.yaml"), config).unwrap();
    let paths = Paths::at(dir.path());
    let config = Config::from_yaml(config).unwrap();
    (dir, paths, config)
}

fn no_real_keys() -> bool {
    ["OPENAI_API_KEY", "GROQ_API_KEY", "CUSTOM_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"]
        .iter()
        .all(|k| std::env::var(k).map(|v| v.trim().is_empty()).unwrap_or(true))
}

#[tokio::test]
async fn a_voice_message_that_cannot_be_heard_becomes_a_note() {
    let (dir, paths, config) = home_with("", "speech:\n  max_seconds: 2\n  max_bytes: 100000\n");
    let long = dir.path().join("long.ogg");
    std::fs::write(&long, tiny_opus(5.0)).unwrap();
    let (words, note) = transcribe(&config, &paths, &voice_attachment(), &long).await;
    assert!(words.is_empty());
    assert!(note.contains("voice message of 5 seconds, longer than the 2 second limit"), "{note}");

    let big = Config::from_yaml("speech:\n  max_bytes: 10\n").unwrap();
    let (_, note) = transcribe(&big, &paths, &voice_attachment(), &long).await;
    assert!(note.contains("larger than the 10 byte limit for transcription"), "{note}");

    if no_real_keys() {
        let short = dir.path().join("short.ogg");
        std::fs::write(&short, tiny_opus(1.0)).unwrap();
        let (words, note) = transcribe(&config, &paths, &voice_attachment(), &short).await;
        assert!(words.is_empty());
        assert!(note.contains("No speech-to-text provider is configured"), "{note}");
    }
    let (_, note) = transcribe(&config, &paths, &voice_attachment(), &dir.path().join("gone.ogg")).await;
    assert!(note.contains("could not be read back"), "{note}");
}

#[tokio::test]
async fn the_provider_hears_it_or_says_why_not() {
    let (base, fake) = fake_speech_api("  turn on the lights \n").await;
    let (dir, paths, config) = home_with(FAKE_ENV, &speech_config(&base, ""));
    let clip = dir.path().join("clip.ogg");
    std::fs::write(&clip, tiny_opus(1.0)).unwrap();
    let (words, note) = transcribe(&config, &paths, &voice_attachment(), &clip).await;
    assert_eq!((words.as_str(), note.as_str()), ("turn on the lights", ""));
    let (path, body) = fake.seen.lock().unwrap()[0].clone();
    assert_eq!(path, "/v1/audio/transcriptions");
    assert!(String::from_utf8_lossy(&body).contains("filename=\"clip.ogg\""));

    *fake.transcript.lock().unwrap() = (200, "   ".into());
    let (_, note) = transcribe(&config, &paths, &voice_attachment(), &clip).await;
    assert!(note.contains("held no speech"), "{note}");

    *fake.transcript.lock().unwrap() = (500, "the model is asleep".into());
    let (_, note) = transcribe(&config, &paths, &voice_attachment(), &clip).await;
    assert!(
        note.contains("could not be transcribed (OpenAI transcription failed: the model is asleep)"),
        "{note}"
    );
    assert!(!note.contains("fake-test-token"));
}

#[tokio::test]
async fn a_spoken_reply_goes_as_voice_or_falls_back_to_a_file() {
    let (base, fake) = fake_speech_api("").await;
    let (_dir, paths, config) =
        home_with(FAKE_ENV, &speech_config(&base, "  reply_with_voice: [local]\n  max_chars: 50\n"));
    let local = LocalAdapter::new(&["alice"]);
    let adapter: Arc<dyn Platform> = local.clone();
    let source = LocalAdapter::source("alice", ChatType::Dm, None);

    // Not a voice turn, an empty answer or a too-long answer: nothing is spoken.
    assert!(speak_reply(&config, &paths, &adapter, &source, "k", "hello", false).await.is_none());
    assert!(speak_reply(&config, &paths, &adapter, &source, "k", "  ", true).await.is_none());
    assert!(speak_reply(&config, &paths, &adapter, &source, "k", &"x".repeat(51), true).await.is_none());
    let other = LocalAdapter::source("alice", ChatType::Dm, None);
    let off = Config::from_yaml(&speech_config(&base, "")).unwrap();
    assert!(speak_reply(&off, &paths, &adapter, &other, "k", "hello", true).await.is_none());
    assert!(fake.seen.lock().unwrap().is_empty());

    // The local adapter has no voice messages, so the clip lands as a file.
    let sent = speak_reply(&config, &paths, &adapter, &source, "k", "hello there", true).await.unwrap();
    assert!(sent.success);
    let files = local.files();
    assert_eq!(files.len(), 1);
    assert!(files[0].1.contains("/spoken/reply-") && files[0].1.ends_with(".mp3"), "{files:?}");
    let (path, body) = fake.seen.lock().unwrap()[0].clone();
    assert_eq!(path, "/v1/audio/speech");
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["input"], "hello there");
    assert_eq!(payload["response_format"], "mp3");
}

#[test]
fn durations_round_to_whole_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("a.ogg");
    std::fs::write(&clip, tiny_opus(2.6)).unwrap();
    assert_eq!(duration_seconds(&clip), Some(3));
    std::fs::write(&clip, tiny_opus(0.2)).unwrap();
    assert_eq!(duration_seconds(&clip), None);
    assert_eq!(extension_of(Path::new("/x/Voice.OGG")), "ogg");
    assert_eq!(thousands(10_000_000.0), "10,000,000");
    assert_eq!(thousands(999.0), "999");
}

/// A voice message through the whole gateway: transcribed, answered as the turn's text, and
/// the answer spoken back.
#[tokio::test]
async fn a_voice_message_becomes_the_turn_and_is_answered_in_voice() {
    let (base, _fake) = fake_speech_api("what time is it").await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let config = format!(
        "memory:\n  memory_enabled: false\n  user_profile_enabled: false\ntitle:\n  enabled: false\nterminal:\n  cwd: {}\n{}",
        work.display(),
        speech_config(&base, "  reply_with_voice: [local]\n")
    );
    std::fs::write(home.join("config.yaml"), config).unwrap();
    std::fs::write(home.join(".env"), FAKE_ENV).unwrap();
    let paths = Paths::at(&home);
    let mut factory = DefaultFactory::new(paths.clone());
    factory.provider = Some("mock".into());
    let runner = Runner::new(RunnerOptions { paths, factory: Arc::new(factory) });
    let local = LocalAdapter::new(&["alice"]);
    runner.add_platform(local.clone() as Arc<dyn Platform>).await.unwrap();
    runner.start();

    local.add_upload("v1", &tiny_opus(1.0));
    runner
        .dispatch(MessageEvent {
            source: LocalAdapter::source("alice", ChatType::Dm, None),
            message_id: "m1".into(),
            attachments: vec![voice_attachment()],
            ..MessageEvent::default()
        })
        .await;
    let texts = local.wait_for("You said: what time is it", WAIT).await.unwrap();
    assert!(!texts.iter().any(|t| t.contains("could not take")), "{texts:?}");
    let deadline = tokio::time::Instant::now() + WAIT;
    while local.files().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let files = local.files();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].1.ends_with(".mp3"));
    runner.stop().await;
}
