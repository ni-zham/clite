//! The REST API of RouterOS v7 (HTTPS, basic auth).
//!
//! A command maps onto the REST verbs the way the RouterOS manual describes them:
//!
//! | command                         | request                                  |
//! |---------------------------------|------------------------------------------|
//! | `print` with nothing else       | `GET /rest/<menu>`                       |
//! | `print` with a query or columns | `POST /rest/<menu>/print` with `.query`  |
//! | `add`                           | `PUT /rest/<menu>`                       |
//! | `set .id=*1 ...`                | `PATCH /rest/<menu>/*1`                  |
//! | `remove .id=*1`                 | `DELETE /rest/<menu>/*1`                 |
//! | anything else                   | `POST /rest/<menu>/<verb>`               |

use std::time::Duration;

use reqwest::Method;
use serde_json::{Map, Value, json};

use super::command::RouterCommand;
use super::config::{RouterConfig, Transport};
use super::{Outcome, RouterError, tls};

/// The largest reply body read.
pub const MAX_BODY_BYTES: usize = 8 << 20;

#[derive(Debug, Clone, PartialEq)]
pub struct RestRequest {
    pub method: Method,
    /// The path after the host, starting with `/rest`.
    pub path: String,
    pub body: Option<Value>,
}

fn single_id(value: &str) -> Option<&str> {
    let ok = value.starts_with('*')
        && value.len() > 1
        && value[1..].chars().all(|c| c.is_ascii_hexdigit())
        && !value.contains(',');
    ok.then_some(value)
}

fn item_id(cmd: &RouterCommand) -> Option<&str> {
    cmd.attr(".id").or_else(|| cmd.attr("numbers")).and_then(single_id)
}

fn body(cmd: &RouterCommand, skip_id: bool) -> Value {
    let mut map = Map::new();
    for (k, v) in &cmd.attrs {
        if skip_id && (k == ".id" || k == "numbers") {
            continue;
        }
        map.insert(k.clone(), Value::String(v.clone()));
    }
    if !cmd.proplist.is_empty() {
        map.insert(".proplist".into(), json!(cmd.proplist));
    }
    if !cmd.queries.is_empty() {
        map.insert(".query".into(), json!(cmd.queries));
    }
    Value::Object(map)
}

/// The request for a command.
pub fn plan(cmd: &RouterCommand) -> RestRequest {
    let menu = format!("/rest{}", if cmd.menu.is_empty() { String::new() } else { cmd.menu_path() });
    match cmd.verb.as_str() {
        "print" if cmd.attrs.is_empty() && cmd.queries.is_empty() && cmd.proplist.is_empty() => {
            RestRequest { method: Method::GET, path: menu, body: None }
        }
        "add" => RestRequest { method: Method::PUT, path: menu, body: Some(body(cmd, false)) },
        "set" if item_id(cmd).is_some() => RestRequest {
            method: Method::PATCH,
            path: format!("{menu}/{}", item_id(cmd).unwrap()),
            body: Some(body(cmd, true)),
        },
        "remove" if item_id(cmd).is_some() && cmd.attrs.len() == 1 => RestRequest {
            method: Method::DELETE,
            path: format!("{menu}/{}", item_id(cmd).unwrap()),
            body: None,
        },
        _ => RestRequest {
            method: Method::POST,
            path: cmd.path().replacen('/', "/rest/", 1),
            body: Some(body(cmd, false)),
        },
    }
}

fn host_for_url(router: &RouterConfig) -> String {
    let host = match (&router.tls_server_name, router.transport) {
        (Some(name), Transport::Rest) => name.clone(),
        _ => router.host.trim_matches(['[', ']']).to_string(),
    };
    if host.contains(':') { format!("[{host}]") } else { host }
}

async fn client(router: &RouterConfig, timeout: Duration) -> Result<reqwest::Client, RouterError> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .connect_timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("clite-rust/", env!("CARGO_PKG_VERSION")));
    if router.transport == Transport::Rest {
        if router.tls_insecure_skip_verify {
            builder = builder.danger_accept_invalid_certs(true);
        } else if let Some(path) = &router.tls_ca_file {
            tls::read_ca_file(path).map_err(RouterError::new)?;
            let pem = std::fs::read(path).map_err(|e| {
                RouterError::new(format!("could not read the CA file {}: {e}", path.display()))
            })?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
                RouterError::new(format!("the CA file {} is not usable: {e}", path.display()))
            })?;
            builder = builder.tls_built_in_root_certs(false);
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        if let Some(name) = &router.tls_server_name {
            let address = router.address();
            let addr = tokio::net::lookup_host(&address)
                .await
                .ok()
                .and_then(|mut a| a.next())
                .ok_or_else(|| RouterError::new(format!("could not resolve {address}")))?;
            builder = builder.resolve(name, addr);
        }
    }
    builder.build().map_err(|e| RouterError::new(format!("could not set up the HTTP client: {e}")))
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn row(map: &Map<String, Value>) -> Vec<(String, String)> {
    map.iter().map(|(k, v)| (k.clone(), text(v))).collect()
}

fn error_message(status: reqwest::StatusCode, body: &[u8]) -> String {
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) {
        let message = map.get("message").map(text).unwrap_or_default();
        let detail = map.get("detail").map(text).unwrap_or_default();
        let joined = match (message.is_empty(), detail.is_empty()) {
            (false, false) => format!("{detail} ({message})"),
            (true, false) => detail,
            (false, true) => message,
            (true, true) => String::new(),
        };
        if !joined.is_empty() {
            return joined;
        }
    }
    format!("HTTP {status}")
}

/// Send one command and read the reply.
pub async fn run(
    router: &RouterConfig,
    password: &str,
    cmd: &RouterCommand,
    max_rows: usize,
    timeout: Duration,
) -> Result<Outcome, RouterError> {
    let request = plan(cmd);
    send(router, password, &request, max_rows, timeout).await
}

pub async fn send(
    router: &RouterConfig,
    password: &str,
    request: &RestRequest,
    max_rows: usize,
    timeout: Duration,
) -> Result<Outcome, RouterError> {
    let scheme = if router.transport == Transport::Rest { "https" } else { "http" };
    let url = format!("{scheme}://{}:{}{}", host_for_url(router), router.port, request.path);
    let client = client(router, timeout).await?;
    let mut builder = client
        .request(request.method.clone(), &url)
        .basic_auth(&router.user, Some(password))
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(body) = &request.body {
        builder = builder.json(body);
    }
    let mut response = builder.send().await.map_err(|e| {
        let e = e.without_url();
        RouterError::new(format!("the request to {} failed: {e}", router.address()))
    })?;
    let status = response.status();
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| RouterError::new(format!("could not read the router's reply: {}", e.without_url())))?
    {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_BODY_BYTES {
            return Err(RouterError::new(format!(
                "the router's reply is larger than {MAX_BODY_BYTES} bytes"
            )));
        }
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(RouterError::new(format!("login failed: {}", error_message(status, &bytes))));
    }
    let mut outcome = Outcome::default();
    if !status.is_success() {
        outcome.trap = Some(error_message(status, &bytes));
        return Ok(outcome);
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(outcome);
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|e| RouterError::new(format!("the router's reply is not JSON: {e}")))?;
    let rows: Vec<&Map<String, Value>> = match &value {
        Value::Array(items) => items.iter().filter_map(Value::as_object).collect(),
        Value::Object(map) if map.len() == 1 && map.contains_key("ret") => {
            outcome.ret = map.get("ret").map(text);
            Vec::new()
        }
        Value::Object(map) => vec![map],
        _ => Vec::new(),
    };
    for map in rows {
        outcome.total += 1;
        if outcome.rows.len() < max_rows {
            outcome.rows.push(row(map));
        } else {
            outcome.truncated = true;
        }
    }
    Ok(outcome)
}
