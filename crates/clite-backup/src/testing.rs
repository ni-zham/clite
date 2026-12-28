//! A fake Google Drive for tests, here and in the crates that use this one (feature
//! `testing`). It knows the calls [`crate::drive`] makes, and nothing more.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};

/// The access token the fake accepts.
pub const TOKEN: &str = "ya29.test-drive-token";

/// Store a Drive login with [`TOKEN`] in `home`.
pub fn sign_in(home: &Path) {
    let mut tokens = serde_json::Map::new();
    tokens.insert("access_token".into(), json!(TOKEN));
    tokens.insert("token_type".into(), json!("Bearer"));
    tokens.insert("expires_at".into(), json!(4_102_444_800.0));
    clite_providers::oauth::save_provider_tokens(home, crate::TOKEN_NAME, tokens).unwrap();
}

/// The config.yaml lines that point backups at the fake at `base`.
pub fn config_yaml(base: &str) -> String {
    format!("backup:\n  gdrive:\n    api_url: {base}/drive/v3\n    upload_url: {base}/upload/drive/v3\n")
}

#[derive(Default)]
pub struct FakeDrive {
    pub files: Vec<Value>,
    pub contents: HashMap<String, Vec<u8>>,
    pub folders_made: usize,
    pub queries: Vec<String>,
}

pub type Shared = Arc<Mutex<FakeDrive>>;

fn authorized(headers: &HeaderMap) -> bool {
    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

fn refused() -> Response {
    (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": {"code": 401, "message": "Invalid Credentials"}})))
        .into_response()
}

async fn list_files(
    State(drive): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&headers) {
        return refused();
    }
    let mut drive = drive.lock().unwrap();
    let query = q.get("q").cloned().unwrap_or_default();
    drive.queries.push(query.clone());
    let mut found: Vec<Value> = if query.contains("value='backups'") {
        drive
            .files
            .iter()
            .filter(|f| f["mimeType"] == "application/vnd.google-apps.folder")
            .cloned()
            .collect()
    } else {
        let parent = query.split('\'').nth(1).unwrap_or("").to_string();
        drive
            .files
            .iter()
            .filter(|f| f["parents"].as_array().is_some_and(|p| p.iter().any(|x| x == parent.as_str())))
            .cloned()
            .collect()
    };
    if q.get("orderBy").is_some_and(|o| o.ends_with("desc")) {
        found.reverse();
    }
    axum::Json(json!({ "files": found })).into_response()
}

async fn make_folder(State(drive): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    if !authorized(&headers) {
        return refused();
    }
    let mut drive = drive.lock().unwrap();
    let mut meta: Value = serde_json::from_slice(&body).unwrap();
    drive.folders_made += 1;
    let id = format!("folder{}", drive.folders_made);
    meta["id"] = json!(id);
    drive.files.push(meta);
    axum::Json(json!({ "id": id })).into_response()
}

async fn upload(
    State(drive): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if !authorized(&headers) {
        return refused();
    }
    assert_eq!(q.get("uploadType").map(String::as_str), Some("multipart"));
    let kind = headers.get("content-type").unwrap().to_str().unwrap().to_string();
    let boundary = kind.split("boundary=").nth(1).unwrap().to_string();
    let text = String::from_utf8(body.to_vec()).unwrap();
    let parts: Vec<&str> = text.split(&format!("--{boundary}")).collect();
    let body_of = |part: &str| part.split_once("\r\n\r\n").unwrap().1.trim_end_matches("\r\n").to_string();
    let mut meta: Value = serde_json::from_str(&body_of(parts[1])).unwrap();
    let content = body_of(parts[2]);
    let mut drive = drive.lock().unwrap();
    let id = format!("file{}", drive.files.len() + 1);
    meta["id"] = json!(id);
    meta["size"] = json!(content.len().to_string());
    meta["createdTime"] = json!(format!("2026-12-28T02:0{}:00.000Z", drive.files.len()));
    drive.contents.insert(id.clone(), content.into_bytes());
    drive.files.push(meta.clone());
    axum::Json(meta).into_response()
}

async fn download(State(drive): State<Shared>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    if !authorized(&headers) {
        return refused();
    }
    match drive.lock().unwrap().contents.get(&id) {
        Some(bytes) => bytes.clone().into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Start a fake Drive on 127.0.0.1: its base URL and what it holds.
pub async fn fake_drive() -> (String, Shared) {
    let shared: Shared = Arc::default();
    let app = Router::new()
        .route("/drive/v3/files", get(list_files).post(make_folder))
        .route("/drive/v3/files/{id}", get(download))
        .route("/upload/drive/v3/files", axum::routing::post(upload))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, shared)
}
