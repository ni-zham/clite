//! The few Google Drive v3 calls a backup needs: find or make the backup folder, upload one
//! file into it, list what is there, download one.
//!
//! The login asks only for `drive.file`: clite-rust sees the files it made itself and nothing
//! else of the user's Drive. Folder and files carry an `appProperties` mark (`clite`), which
//! is how they are found again, whatever the user renames them to.

use std::time::Duration;

use serde_json::{Value, json};

pub const API_URL: &str = "https://www.googleapis.com/drive/v3";
pub const UPLOAD_URL: &str = "https://www.googleapis.com/upload/drive/v3";
pub const DEFAULT_FOLDER: &str = "C-lite backups";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const MARK: &str = "clite";
const FOLDER_MARK: &str = "backups";
const FILE_MARK: &str = "backup";
const TIMEOUT: Duration = Duration::from_secs(60);
const FILE_FIELDS: &str = "id,name,size,createdTime,appProperties";

/// One backup in Drive.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteBackup {
    pub id: String,
    pub name: String,
    /// RFC 3339, as Drive gives it.
    pub created: String,
    pub size: u64,
    /// The profile it was made from, as the upload marked it.
    pub profile: String,
}

impl RemoteBackup {
    fn from_json(file: &Value) -> Option<RemoteBackup> {
        let s = |k: &str| file.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let id = s("id");
        if id.is_empty() {
            return None;
        }
        Some(RemoteBackup {
            id,
            name: s("name"),
            created: s("createdTime"),
            size: file.get("size").and_then(|v| v.as_str()?.parse().ok()).unwrap_or(0),
            profile: file.pointer("/appProperties/profile").and_then(Value::as_str).unwrap_or("").to_string(),
        })
    }
}

pub struct Drive {
    client: reqwest::Client,
    api: String,
    upload: String,
    token: String,
}

/// Drive ids are letters, digits, `-` and `_`; anything else never goes into a query or a path.
fn checked_id(id: &str) -> anyhow::Result<&str> {
    anyhow::ensure!(
        !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "{id:?} is not a Drive file id"
    );
    Ok(id)
}

impl Drive {
    /// A client for the API at `api` and `upload` (Google's own, or a test server).
    pub fn new(api: &str, upload: &str, token: String) -> anyhow::Result<Drive> {
        let client = clite_providers::http::build_client(api).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Drive {
            client,
            api: api.trim_end_matches('/').to_string(),
            upload: upload.trim_end_matches('/').to_string(),
            token,
        })
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> anyhow::Result<reqwest::Response> {
        let response =
            request.bearer_auth(&self.token).timeout(TIMEOUT).send().await.map_err(|e| {
                anyhow::anyhow!(clite_core::credentials::scrub(&format!("Google Drive: {e}")))
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await.unwrap_or_default();
        Err(drive_error(status.as_u16(), &body))
    }

    async fn json(&self, request: reqwest::RequestBuilder) -> anyhow::Result<Value> {
        let response = self.send(request).await?;
        response.json().await.map_err(|e| anyhow::anyhow!("Google Drive answered with no JSON: {e}"))
    }

    /// The backup folder's id; made (named `name`) when there is none and `create`.
    pub async fn folder(&self, name: &str, create: bool) -> anyhow::Result<Option<String>> {
        let query = format!(
            "mimeType = '{FOLDER_MIME}' and appProperties has {{ key='{MARK}' and value='{FOLDER_MARK}' }} \
             and trashed = false"
        );
        let found = self
            .json(self.client.get(format!("{}/files", self.api)).query(&[
                ("q", query.as_str()),
                ("fields", "files(id,name,createdTime)"),
                ("orderBy", "createdTime"),
                ("pageSize", "10"),
                ("spaces", "drive"),
            ]))
            .await?;
        if let Some(id) = found.pointer("/files/0/id").and_then(Value::as_str) {
            return Ok(Some(checked_id(id)?.to_string()));
        }
        if !create {
            return Ok(None);
        }
        let made = self
            .json(self.client.post(format!("{}/files", self.api)).query(&[("fields", "id")]).json(&json!({
                "name": name,
                "mimeType": FOLDER_MIME,
                "appProperties": { MARK: FOLDER_MARK },
            })))
            .await?;
        let id = made.get("id").and_then(Value::as_str).unwrap_or("");
        Ok(Some(checked_id(id)?.to_string()))
    }

    /// Upload `content` as `name` into the folder `folder`.
    pub async fn upload(
        &self,
        folder: &str,
        name: &str,
        profile: &str,
        content: &[u8],
    ) -> anyhow::Result<RemoteBackup> {
        let metadata = json!({
            "name": name,
            "parents": [checked_id(folder)?],
            "mimeType": "application/json",
            "appProperties": { MARK: FILE_MARK, "profile": profile },
        });
        let boundary = format!("clite-{}", uuid::Uuid::new_v4().simple());
        let mut body = Vec::with_capacity(content.len() + 512);
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(format!("--{boundary}\r\nContent-Type: application/json\r\n\r\n").as_bytes());
        body.extend_from_slice(content);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let made = self
            .json(
                self.client
                    .post(format!("{}/files", self.upload))
                    .query(&[("uploadType", "multipart"), ("fields", FILE_FIELDS)])
                    .header("Content-Type", format!("multipart/related; boundary={boundary}"))
                    .body(body),
            )
            .await?;
        RemoteBackup::from_json(&made)
            .ok_or_else(|| anyhow::anyhow!("Google Drive did not say what it stored"))
    }

    /// The backups in `folder`, newest first (at most 100).
    pub async fn list(&self, folder: &str) -> anyhow::Result<Vec<RemoteBackup>> {
        let query = format!(
            "'{}' in parents and appProperties has {{ key='{MARK}' and value='{FILE_MARK}' }} and trashed = false",
            checked_id(folder)?
        );
        let found = self
            .json(self.client.get(format!("{}/files", self.api)).query(&[
                ("q", query.as_str()),
                ("fields", &format!("files({FILE_FIELDS})")),
                ("orderBy", "createdTime desc"),
                ("pageSize", "100"),
                ("spaces", "drive"),
            ]))
            .await?;
        let files = found.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(files.iter().filter_map(RemoteBackup::from_json).collect())
    }

    /// The content of the file `id`.
    pub async fn download(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        let url = format!("{}/files/{}", self.api, checked_id(id)?);
        let response = self.send(self.client.get(url).query(&[("alt", "media")])).await?;
        if let Some(length) = response.content_length() {
            anyhow::ensure!(
                length as usize <= crate::archive::MAX_BYTES,
                "the file is {length} bytes, too large for a clite-rust backup"
            );
        }
        let bytes = response.bytes().await.map_err(|e| anyhow::anyhow!("Google Drive: {e}"))?;
        Ok(bytes.to_vec())
    }
}

/// A plain sentence for a refusal of the Drive API.
fn drive_error(status: u16, body: &str) -> anyhow::Error {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let message = parsed.pointer("/error/message").and_then(Value::as_str).unwrap_or("").to_string();
    let reason = parsed.pointer("/error/errors/0/reason").and_then(Value::as_str).unwrap_or("").to_string();
    let detail =
        if message.is_empty() { format!("HTTP {status}") } else { format!("HTTP {status}: {message}") };
    let detail = clite_core::credentials::scrub(&detail);
    let hint = match (status, reason.as_str()) {
        (401, _) => " Sign in again with `clite-rust backup login`.",
        (403, "accessNotConfigured" | "SERVICE_DISABLED") => {
            " Turn on the Google Drive API in the Google Cloud project of your OAuth client."
        }
        (403, "storageQuotaExceeded") => " Your Google Drive is full.",
        (404, _) => " The file is gone, or was not made by clite-rust.",
        _ => "",
    };
    anyhow::anyhow!("Google Drive refused the request ({detail}).{hint}")
}
