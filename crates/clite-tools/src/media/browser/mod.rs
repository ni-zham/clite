//! `browser` (port of `tools/builtin/browser.py`): drive a real web page (open, read, click,
//! type) for work `web_fetch` cannot do.
//!
//! Python drove Chromium through Playwright; here the same browser is driven over the Chrome
//! DevTools Protocol ([`cdp`]). It starts on the first call (`browser.executable_path`, or a
//! Chrome/Chromium on PATH) or attaches to one already running (`browser.cdp_url`), and is
//! closed after `browser.idle_seconds` without a call. Each session gets its own browser
//! context.
//!
//! The rules, in the order they are applied, are Python's: http(s) only; never
//! `browser.blocked_domains`; only `browser.allowed_domains` when set; no address that is not
//! public unless `web.allow_private_urls`. Every request a page makes passes the same check
//! (CDP `Fetch` interception). Reading is always allowed; clicking, typing and key presses go
//! through the approval gate (plan refuses them; `browser.interactive_domains` approves them up
//! front). Typing into a password field is always refused.

pub mod cdp;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use clite_core::{Config, PermissionMode, Tool, ToolContext};
use reqwest::Url;
use serde_json::{Value, json};

use crate::gate::DangerMatch;
use crate::util::{arg_bool, arg_int, arg_str, error};
use cdp::CdpClient;

pub const NAME: &str = "browser";
/// The gate key of a click, typing or key press; a yes for the session covers all three.
pub const INTERACTIVE_KEY: &str = "browser_interactive";
const INTERACTIVE_ACTIONS: &[&str] = &["click", "type", "press"];
const EXECUTABLES: &[&str] =
    &["chromium", "chromium-browser", "google-chrome", "google-chrome-stable", "chrome"];
const MAX_ELEMENTS: usize = 60;

/// Tags every visible interactive element with `data-clite-ref` and returns the page in one go.
const SNAPSHOT_JS: &str = r#"(() => {
  const nodes = Array.from(document.querySelectorAll('a[href], button, input, textarea, select, [role=button], [onclick]'));
  const out = [];
  let ref = 0;
  for (const el of nodes) {
    const r = el.getBoundingClientRect();
    if (r.width === 0 && r.height === 0) continue;
    ref += 1;
    el.setAttribute('data-clite-ref', String(ref));
    const label = (el.innerText || el.value || el.getAttribute('aria-label') || el.getAttribute('placeholder')
      || el.getAttribute('name') || el.getAttribute('href') || '').trim().replace(/\s+/g, ' ').slice(0, 80);
    out.push({ref, tag: el.tagName.toLowerCase(), type: el.getAttribute('type') || '', label});
    if (out.length >= MAX) break;
  }
  const text = document.body ? document.body.innerText : '';
  return {url: location.href, title: document.title, text, elements: out};
})()"#;

fn host_of(url: &str) -> String {
    Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_lowercase)).unwrap_or_default()
}

fn matches(host: &str, domains: &[String]) -> bool {
    domains
        .iter()
        .map(|d| d.to_lowercase().trim_start_matches('.').to_string())
        .filter(|d| !d.is_empty())
        .any(|d| host == d || host.ends_with(&format!(".{d}")))
}

/// Why the browser must not load `url`, or `None`.
pub async fn url_refusal(url: &str, config: &Config) -> Option<String> {
    let parsed = Url::parse(url).ok();
    let scheme = parsed.as_ref().map(|u| u.scheme().to_string()).unwrap_or_default();
    if matches!(scheme.as_str(), "data" | "blob" | "about") {
        return None; // in-page content, not a network destination
    }
    if !matches!(scheme.as_str(), "http" | "https") {
        let shown = if scheme.is_empty() { "no scheme".to_string() } else { scheme };
        return Some(format!("only http and https pages can be opened (got {shown})"));
    }
    let parsed = parsed?;
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if host.is_empty() {
        return Some("the URL has no host".into());
    }
    if matches(&host, &config.get_list("browser.blocked_domains")) {
        return Some(format!("{host} is in browser.blocked_domains"));
    }
    let allowed = config.get_list("browser.allowed_domains");
    if !allowed.is_empty() && !matches(&host, &allowed) {
        return Some(format!("{host} is not in browser.allowed_domains"));
    }
    if !config.get_bool("web.allow_private_urls", false) {
        return crate::tools::web::private_address_reason(&parsed).await;
    }
    None
}

/// The browser to start: `browser.executable_path`, else the first Chrome/Chromium on `path`
/// (the process `PATH` when `None`). An error that names Chrome when there is none.
pub fn find_executable(config: &Config, path: Option<std::ffi::OsString>) -> Result<PathBuf, String> {
    let own = config.get_str("browser.executable_path");
    let own = own.trim();
    if !own.is_empty() {
        let own = PathBuf::from(own);
        if own.is_file() {
            return Ok(own);
        }
        return Err(format!(
            "browser.executable_path ({}) is not a file; point it at Chrome or Chromium, or set browser.cdp_url",
            own.display()
        ));
    }
    path.or_else(|| std::env::var_os("PATH"))
        .and_then(|path| {
            std::env::split_paths(&path).flat_map(|d| EXECUTABLES.iter().map(move |n| d.join(n))).find(|p| p.is_file())
        })
        .ok_or_else(|| {
            "no Chrome or Chromium was found on PATH; install one, or set browser.executable_path or browser.cdp_url"
                .to_string()
        })
}

fn seconds(config: &Config, key: &str, default: f64) -> f64 {
    config.get_f64(key).filter(|v| *v > 0.0).unwrap_or(default)
}

// ── the browser process and its pages ────────────────────────────────────────────────────

/// One session's browser context and page.
struct Page {
    context_id: String,
    session: String,
    guard: tokio::task::JoinHandle<()>,
}

struct Running {
    client: Arc<CdpClient>,
    child: Option<tokio::process::Child>,
    profile: Option<PathBuf>,
    pages: HashMap<String, Page>,
}

impl Running {
    async fn shutdown(mut self) {
        for (_, page) in self.pages.drain() {
            page.guard.abort();
            let _ = self
                .client
                .call(
                    None,
                    "Target.disposeBrowserContext",
                    json!({"browserContextId": page.context_id}),
                    Duration::from_secs(5),
                )
                .await;
        }
        if self.child.is_some() {
            let _ = self.client.call(None, "Browser.close", json!({}), Duration::from_secs(5)).await;
        }
        self.client.close();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
        }
        if let Some(profile) = self.profile.take() {
            let _ = std::fs::remove_dir_all(profile);
        }
    }
}

#[derive(Default)]
struct Manager {
    running: tokio::sync::Mutex<Option<Running>>,
    last_used: Mutex<Option<Instant>>,
    watchdog: Mutex<bool>,
}

fn manager() -> &'static Manager {
    static MANAGER: OnceLock<Manager> = OnceLock::new();
    MANAGER.get_or_init(Manager::default)
}

/// The DevTools WebSocket of `browser.cdp_url`: used as is when it is one, else read from the
/// HTTP endpoint's `/json/version`.
async fn devtools_endpoint(cdp_url: &str) -> Result<String, String> {
    let cdp_url = cdp_url.trim().trim_end_matches('/');
    if cdp_url.starts_with("ws://") || cdp_url.starts_with("wss://") {
        return Ok(cdp_url.to_string());
    }
    let version: Value = reqwest::Client::new()
        .get(format!("{cdp_url}/json/version"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("cannot reach {cdp_url}: {e}"))?
        .json()
        .await
        .map_err(|e| format!("{cdp_url} did not answer as a DevTools endpoint: {e}"))?;
    version
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("{cdp_url} named no webSocketDebuggerUrl"))
}

/// Start a headless browser and read its DevTools address from stderr.
async fn launch(config: &Config, home: &std::path::Path) -> Result<Running, String> {
    let executable = find_executable(config, None)?;
    let profile = home.join("browser").join(format!("profile-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&profile).map_err(|e| format!("cannot create {}: {e}", profile.display()))?;
    let mut child = tokio::process::Command::new(&executable)
        .args(["--headless=new", "--remote-debugging-port=0", "--disable-dev-shm-usage", "--no-first-run"])
        .args(["--no-default-browser-check", "--disable-extensions"])
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("about:blank")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start Chrome ({}): {e}", executable.display()))?;
    let stderr = child.stderr.take().ok_or("the browser has no stderr")?;
    let endpoint = async {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(at) = line.find("ws://") {
                return Some(line[at..].trim().to_string());
            }
        }
        None
    };
    let endpoint = match tokio::time::timeout(Duration::from_secs(20), endpoint).await {
        Ok(Some(endpoint)) => endpoint,
        _ => {
            let _ = child.kill().await;
            let _ = std::fs::remove_dir_all(&profile);
            return Err(format!("Chrome ({}) did not open its DevTools port", executable.display()));
        }
    };
    let client = CdpClient::connect(&endpoint).await?;
    Ok(Running { client, child: Some(child), profile: Some(profile), pages: HashMap::new() })
}

async fn connect(config: &Config, home: &std::path::Path) -> Result<Running, String> {
    let cdp_url = config.get_str("browser.cdp_url");
    if cdp_url.trim().is_empty() {
        return launch(config, home).await;
    }
    let client = CdpClient::connect(&devtools_endpoint(&cdp_url).await?).await?;
    Ok(Running { client, child: None, profile: None, pages: HashMap::new() })
}

/// Close the browser once it has sat unused for `browser.idle_seconds`.
fn watch_idle(idle: Duration) {
    let manager = manager();
    {
        let mut started = manager.watchdog.lock().unwrap();
        if *started {
            return;
        }
        *started = true;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(idle.min(Duration::from_secs(5))).await;
            let last = *manager.last_used.lock().unwrap();
            if last.is_some_and(|t| t.elapsed() < idle) {
                continue;
            }
            if let Ok(mut running) = manager.running.try_lock() {
                if let Some(browser) = running.take() {
                    browser.shutdown().await;
                }
                *manager.watchdog.lock().unwrap() = false;
                return;
            }
        }
    });
}

/// Every request of a page goes through `url_refusal` before it leaves.
fn spawn_guard(client: Arc<CdpClient>, session: String, config: Arc<Config>) -> tokio::task::JoinHandle<()> {
    let mut events = client.subscribe();
    tokio::spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return,
            };
            if event.method != "Fetch.requestPaused" || event.session_id.as_deref() != Some(session.as_str())
            {
                continue;
            }
            let request_id = event.params.get("requestId").cloned().unwrap_or(Value::Null);
            let url = event.params.pointer("/request/url").and_then(Value::as_str).unwrap_or("").to_string();
            match url_refusal(&url, &config).await {
                Some(reason) => {
                    tracing::info!("browser blocked {url}: {reason}");
                    client.send(
                        Some(&session),
                        "Fetch.failRequest",
                        json!({"requestId": request_id, "errorReason": "BlockedByClient"}),
                    );
                }
                None => {
                    client.send(Some(&session), "Fetch.continueRequest", json!({"requestId": request_id}))
                }
            }
        }
    })
}

async fn open_page(
    running: &mut Running,
    key: &str,
    config: &Arc<Config>,
    timeout: Duration,
) -> Result<String, String> {
    if let Some(page) = running.pages.get(key) {
        return Ok(page.session.clone());
    }
    let client = running.client.clone();
    let context =
        client.call(None, "Target.createBrowserContext", json!({"disposeOnDetach": true}), timeout).await?;
    let context_id = context.get("browserContextId").and_then(Value::as_str).unwrap_or("").to_string();
    let target = client
        .call(
            None,
            "Target.createTarget",
            json!({"url": "about:blank", "browserContextId": context_id}),
            timeout,
        )
        .await?;
    let target_id = target.get("targetId").and_then(Value::as_str).unwrap_or("").to_string();
    let attached = client
        .call(None, "Target.attachToTarget", json!({"targetId": target_id, "flatten": true}), timeout)
        .await?;
    let session = attached.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();
    if session.is_empty() {
        return Err("the browser did not attach to the new page".into());
    }
    // The guard listens before interception starts, so no request slips past it.
    let guard = spawn_guard(client.clone(), session.clone(), config.clone());
    let setup = async {
        client.call(Some(&session), "Page.enable", json!({}), timeout).await?;
        client.call(Some(&session), "Fetch.enable", json!({"patterns": [{"urlPattern": "*"}]}), timeout).await
    };
    if let Err(e) = setup.await {
        guard.abort();
        return Err(e);
    }
    running.pages.insert(key.to_string(), Page { context_id, session: session.clone(), guard });
    Ok(session)
}

// ── what one action does on the page ─────────────────────────────────────────────────────

async fn evaluate(
    client: &CdpClient,
    session: &str,
    expression: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let reply = client
        .call(
            Some(session),
            "Runtime.evaluate",
            json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
            timeout,
        )
        .await?;
    evaluation_value(&reply)
}

/// The value of a `Runtime.evaluate` reply, or the script's exception.
pub fn evaluation_value(reply: &Value) -> Result<Value, String> {
    if let Some(details) = reply.get("exceptionDetails") {
        let text = details
            .pointer("/exception/description")
            .or_else(|| details.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("script error");
        return Err(text.to_string());
    }
    Ok(reply.pointer("/result/value").cloned().unwrap_or(Value::Null))
}

async fn wait_loaded(client: &CdpClient, session: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Value::String(state)) = evaluate(client, session, "document.readyState", timeout).await
            && state != "loading"
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The page as the model sees it: its text, and the numbered interactive elements.
pub fn format_snapshot(raw: &Value, max_chars: usize) -> Value {
    let text: Vec<&str> = raw
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let text = text.join("\n");
    let length = text.chars().count();
    let mut shown: String = text.chars().take(max_chars).collect();
    if length > max_chars {
        shown.push_str("\n[... truncated]");
    }
    let elements: Vec<String> = raw
        .get("elements")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|e| {
                    let kind = e.get("type").and_then(Value::as_str).unwrap_or("");
                    format!(
                        "[{}] {}{}: {}",
                        e.get("ref").and_then(Value::as_i64).unwrap_or(0),
                        e.get("tag").and_then(Value::as_str).unwrap_or(""),
                        if kind.is_empty() { String::new() } else { format!("/{kind}") },
                        e.get("label").and_then(Value::as_str).unwrap_or("")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "url": raw.get("url").and_then(Value::as_str).unwrap_or(""),
        "title": raw.get("title").and_then(Value::as_str).unwrap_or(""),
        "text": shown,
        "elements": elements,
    })
}

async fn snapshot(
    client: &CdpClient,
    session: &str,
    max_chars: usize,
    timeout: Duration,
) -> Result<Value, String> {
    let script = SNAPSHOT_JS.replace("MAX", &MAX_ELEMENTS.to_string());
    let raw = evaluate(client, session, &script, timeout).await.unwrap_or(Value::Null);
    Ok(format_snapshot(&raw, max_chars))
}

/// Find the target (by ref or by visible text); click it, or focus and clear it for typing.
/// Returns its `type` attribute; a password field is never focused.
fn target_script(args: &Value, action: &str) -> String {
    let finder = match args.get("ref").and_then(Value::as_i64) {
        Some(r) => format!("document.querySelector('[data-clite-ref=\"{r}\"]')"),
        None => {
            let text = serde_json::to_string(&arg_str(args, "text").unwrap_or_default()).unwrap_or_default();
            format!(
                "Array.from(document.querySelectorAll('a, button, input, textarea, select, label, [role=button], [onclick], span, div, p, li'))\
                 .find(e => (e.innerText || e.value || '').includes({text}))"
            )
        }
    };
    let action = serde_json::to_string(action).unwrap_or_default();
    format!(
        "(() => {{ const el = {finder}; if (!el) return {{found: false}}; \
         const type = (el.getAttribute('type') || '').toLowerCase(); \
         if ({action} === 'click') {{ el.scrollIntoView({{block: 'center'}}); el.click(); }} \
         else if (type !== 'password') {{ el.focus(); if ('value' in el) el.value = ''; }} \
         return {{found: true, type}}; }})()"
    )
}

/// The CDP key event fields for a key name such as Enter or Tab.
pub fn key_event(key: &str) -> Value {
    let (code, key_code, text) = match key {
        "Enter" => ("Enter", 13, "\r"),
        "Tab" => ("Tab", 9, ""),
        "Escape" | "Esc" => ("Escape", 27, ""),
        "Backspace" => ("Backspace", 8, ""),
        "Delete" => ("Delete", 46, ""),
        "ArrowUp" => ("ArrowUp", 38, ""),
        "ArrowDown" => ("ArrowDown", 40, ""),
        "ArrowLeft" => ("ArrowLeft", 37, ""),
        "ArrowRight" => ("ArrowRight", 39, ""),
        "Space" | " " => ("Space", 32, " "),
        "PageDown" => ("PageDown", 34, ""),
        "PageUp" => ("PageUp", 33, ""),
        "Home" => ("Home", 36, ""),
        "End" => ("End", 35, ""),
        other => {
            let upper = other.to_uppercase();
            let key_code = upper.chars().next().map(|c| c as i64).unwrap_or(0);
            return json!({"key": other, "code": "", "windowsVirtualKeyCode": key_code, "text": other});
        }
    };
    let key = if code == "Space" { " " } else { key };
    json!({"key": key, "code": code, "windowsVirtualKeyCode": key_code, "text": text})
}

async fn press(client: &CdpClient, session: &str, key: &str, timeout: Duration) -> Result<(), String> {
    let mut down = key_event(key);
    down["type"] =
        json!(if down["text"].as_str().is_some_and(|t| !t.is_empty()) { "keyDown" } else { "rawKeyDown" });
    client.call(Some(session), "Input.dispatchKeyEvent", down, timeout).await?;
    let mut up = key_event(key);
    up["type"] = json!("keyUp");
    if let Some(o) = up.as_object_mut() {
        o.remove("text");
    }
    client.call(Some(session), "Input.dispatchKeyEvent", up, timeout).await?;
    Ok(())
}

/// Click, type or press; `Some(refusal)` when typing would hit a password field.
async fn act(
    client: &CdpClient,
    session: &str,
    action: &str,
    args: &Value,
    timeout: Duration,
) -> Result<Option<String>, String> {
    if action == "press" {
        let key = arg_str(args, "key").filter(|k| !k.is_empty()).unwrap_or_else(|| "Enter".into());
        press(client, session, &key, timeout).await?;
        return Ok(None);
    }
    let found = evaluate(client, session, &target_script(args, action), timeout).await?;
    if found.get("found").and_then(Value::as_bool) != Some(true) {
        let what = match args.get("ref").and_then(Value::as_i64) {
            Some(r) => format!("element [{r}]"),
            None => format!("an element with the text {:?}", arg_str(args, "text").unwrap_or_default()),
        };
        return Err(format!("{what} is not on the page; read it again for the current list"));
    }
    if action == "click" {
        return Ok(None);
    }
    if found.get("type").and_then(Value::as_str) == Some("password") {
        return Ok(Some("Refused: the agent never types into password fields.".into()));
    }
    client
        .call(
            Some(session),
            "Input.insertText",
            json!({"text": arg_str(args, "text").unwrap_or_default()}),
            timeout,
        )
        .await?;
    if arg_bool(args, "submit") {
        press(client, session, "Enter", timeout).await?;
    }
    Ok(None)
}

async fn go_back(client: &CdpClient, session: &str, timeout: Duration) -> Result<(), String> {
    let history = client.call(Some(session), "Page.getNavigationHistory", json!({}), timeout).await?;
    let index = history.get("currentIndex").and_then(Value::as_i64).unwrap_or(0);
    if index <= 0 {
        return Ok(());
    }
    let Some(entry) =
        history.get("entries").and_then(Value::as_array).and_then(|e| e.get(index as usize - 1))
    else {
        return Ok(());
    };
    client
        .call(
            Some(session),
            "Page.navigateToHistoryEntry",
            json!({"entryId": entry.get("id").cloned().unwrap_or(Value::Null)}),
            timeout,
        )
        .await?;
    Ok(())
}

/// What the approval card shows for a click, typing or a key press.
fn interactive_action_text(action: &str, args: &Value, host: &str) -> String {
    let shown = if host.is_empty() { "this page" } else { host };
    let short = |t: String| {
        let t = crate::guard::redact(&t);
        if t.chars().count() > 80 { format!("{}...", t.chars().take(80).collect::<String>()) } else { t }
    };
    let target = match args.get("ref").and_then(Value::as_i64) {
        Some(r) => format!("[{r}]"),
        None => format!("{:?}", short(arg_str(args, "text").unwrap_or_default())),
    };
    match action {
        "click" => format!("browser click {target} on {shown}"),
        "type" => {
            let into = match args.get("ref").and_then(Value::as_i64) {
                Some(r) => format!(" into [{r}]"),
                None => String::new(),
            };
            let submit = if arg_bool(args, "submit") { " and submit" } else { "" };
            format!(
                "browser type {:?}{into}{submit} on {shown}",
                short(arg_str(args, "text").unwrap_or_default())
            )
        }
        _ => format!(
            "browser press {} on {shown}",
            arg_str(args, "key").filter(|k| !k.is_empty()).unwrap_or_else(|| "Enter".into())
        ),
    }
}

/// Why a click, typing or key press may not happen on `host` now, or `None`.
///
/// They go through the approval gate as a classified action (`browser_interactive`): plan
/// refuses, bypass allows, a yes remembered for the session allows, auto asks the reviewer,
/// otherwise the user is asked (and, unattended, with no one to answer, it is refused). Hosts on
/// `browser.interactive_domains` are approved up front, in every mode but plan.
async fn interactive_refusal(host: &str, action: &str, args: &Value, ctx: &ToolContext) -> Option<String> {
    let listed = !host.is_empty() && matches(host, &ctx.config.get_list("browser.interactive_domains"));
    if listed && ctx.mode != PermissionMode::Plan {
        return None;
    }
    let description = match action {
        "click" => "click on a web page",
        "type" if arg_bool(args, "submit") => "type into a web page and submit it",
        "type" => "type into a web page",
        _ => "press a key on a web page",
    };
    let matches = vec![DangerMatch { key: INTERACTIVE_KEY.into(), description: description.into() }];
    let decision =
        crate::guard::check_action(&interactive_action_text(action, args, host), NAME, matches, false, ctx)
            .await;
    if decision.approved { None } else { Some(decision.reason) }
}

fn session_key(ctx: &ToolContext) -> String {
    [&ctx.session_id, &ctx.task_id]
        .into_iter()
        .find(|k| !k.is_empty())
        .cloned()
        .unwrap_or_else(|| "default".into())
}

/// The host of this session's page, without starting a browser: empty when none is open.
async fn current_host(key: &str, timeout: Duration) -> String {
    let running = manager().running.lock().await;
    let Some(browser) = running.as_ref().filter(|r| !r.client.is_closed()) else {
        return String::new();
    };
    let Some(page) = browser.pages.get(key) else {
        return String::new();
    };
    match evaluate(&browser.client, &page.session, "location.href", timeout).await {
        Ok(Value::String(url)) => host_of(&url),
        _ => String::new(),
    }
}

async fn run(action: &str, args: &Value, ctx: &ToolContext) -> Result<String, String> {
    let config = ctx.config.clone();
    let timeout = Duration::from_secs_f64(seconds(&config, "browser.timeout_seconds", 30.0));
    let max_chars = config.get_u64("browser.max_chars").filter(|m| *m > 0).unwrap_or(8000) as usize;
    let key = session_key(ctx);
    let manager = manager();
    *manager.last_used.lock().unwrap() = Some(Instant::now());

    if action == "close" {
        let mut running = manager.running.lock().await;
        let closed = match running.as_mut().and_then(|r| r.pages.remove(&key).map(|p| (r.client.clone(), p)))
        {
            Some((client, page)) => {
                page.guard.abort();
                let _ = client
                    .call(
                        None,
                        "Target.disposeBrowserContext",
                        json!({"browserContextId": page.context_id}),
                        timeout,
                    )
                    .await;
                true
            }
            None => false,
        };
        return Ok(json!({"closed": closed}).to_string());
    }
    if action == "open" {
        let url = arg_str(args, "url").unwrap_or_default().trim().to_string();
        if let Some(reason) = url_refusal(&url, &config).await {
            return Err(format!("Refused: {reason}."));
        }
    }

    let mut running = manager.running.lock().await;
    let (client, session) = page_for(&mut running, &key, ctx, timeout).await?;
    let result = match action {
        "open" => {
            let url = arg_str(args, "url").unwrap_or_default().trim().to_string();
            let reply = client.call(Some(&session), "Page.navigate", json!({"url": url}), timeout).await?;
            if let Some(failure) = reply.get("errorText").and_then(Value::as_str).filter(|e| !e.is_empty()) {
                return Err(format!("could not open {url}: {failure}"));
            }
            wait_loaded(&client, &session, timeout).await;
            snapshot(&client, &session, max_chars, timeout).await?
        }
        "read" => snapshot(&client, &session, max_chars, timeout).await?,
        "back" => {
            go_back(&client, &session, timeout).await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
            wait_loaded(&client, &session, timeout).await;
            snapshot(&client, &session, max_chars, timeout).await?
        }
        "click" | "type" | "press" => {
            if let Some(refusal) = act(&client, &session, action, args, timeout).await? {
                return Err(refusal);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            wait_loaded(&client, &session, timeout).await;
            snapshot(&client, &session, max_chars, timeout).await?
        }
        "screenshot" => {
            let shot = client
                .call(Some(&session), "Page.captureScreenshot", json!({"format": "png"}), timeout)
                .await?;
            let data = base64::engine::general_purpose::STANDARD
                .decode(shot.get("data").and_then(Value::as_str).unwrap_or(""))
                .map_err(|e| format!("the screenshot could not be decoded: {e}"))?;
            // Never inside the user's project.
            let folder = ctx.paths.home.join("browser").join("screenshots");
            std::fs::create_dir_all(&folder)
                .map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
            let path = folder.join(format!("shot-{}.png", chrono::Utc::now().timestamp_millis()));
            std::fs::write(&path, data).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            json!({"path": path.display().to_string(), "note": "Pass this path to vision_analyze to look at it."})
        }
        other => return Err(format!("Unknown action {other:?}.")),
    };
    *manager.last_used.lock().unwrap() = Some(Instant::now());
    Ok(result.to_string())
}

/// This session's page, starting or reconnecting the browser when needed.
async fn page_for(
    running: &mut Option<Running>,
    key: &str,
    ctx: &ToolContext,
    timeout: Duration,
) -> Result<(Arc<CdpClient>, String), String> {
    if running.as_ref().is_some_and(|r| r.client.is_closed())
        && let Some(gone) = running.take()
    {
        gone.shutdown().await;
    }
    if running.is_none() {
        *running = Some(connect(&ctx.config, &ctx.paths.home).await?);
        watch_idle(Duration::from_secs_f64(seconds(&ctx.config, "browser.idle_seconds", 300.0)));
    }
    let browser = running.as_mut().expect("just started");
    let session = open_page(browser, key, &ctx.config, timeout).await?;
    Ok((browser.client.clone(), session))
}

/// Close a session's browser context (when its agent closes).
pub async fn close_browser_session(session_id: &str) {
    let mut running = manager().running.lock().await;
    if let Some(browser) = running.as_mut()
        && let Some(page) = browser.pages.remove(session_id)
    {
        page.guard.abort();
        let _ = browser
            .client
            .call(
                None,
                "Target.disposeBrowserContext",
                json!({"browserContextId": page.context_id}),
                Duration::from_secs(10),
            )
            .await;
    }
}

/// Stop the browser now (tests, shutdown).
pub async fn shutdown_browser() {
    if let Some(browser) = manager().running.lock().await.take() {
        browser.shutdown().await;
    }
}

pub struct BrowserTool;

#[async_trait]
impl Tool for BrowserTool {
    fn name(&self) -> &str {
        NAME
    }
    fn toolset(&self) -> &str {
        "browser"
    }
    fn description(&self) -> &str {
        "Use a real web browser for pages that need JavaScript, clicking or typing. Actions: \
         'open' (url), 'read' (current page again), 'click' (ref from the last page listing, or text), \
         'type' (ref, text, submit), 'press' (key, e.g. Enter), 'back', 'screenshot' (saves a PNG you can \
         pass to vision_analyze), 'close'. Every page comes back as its text plus numbered interactive \
         elements [ref]. Prefer web_fetch for plain reading: it is cheaper. Never type passwords."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["open", "read", "click", "type", "press", "back", "screenshot", "close"],
                },
                "url": {"type": "string"},
                "ref": {"type": "integer", "description": "An element number from the last page listing."},
                "text": {
                    "type": "string",
                    "description": "For click: visible text to click. For type: what to type.",
                },
                "submit": {"type": "boolean", "description": "For type: press Enter afterwards."},
                "key": {"type": "string", "description": "For press: a key such as Enter, Tab, Escape."},
            },
            "required": ["action"],
        })
    }
    fn is_available(&self, config: &Config) -> bool {
        !config.get_str("browser.cdp_url").trim().is_empty() || find_executable(config, None).is_ok()
    }
    async fn call(&self, args: Value, ctx: &ToolContext) -> String {
        let action = arg_str(&args, "action").unwrap_or_default();
        if let Err(()) = arg_int(&args, "ref") {
            return error("ref must be an element number");
        }
        let step = Duration::from_secs_f64(seconds(&ctx.config, "browser.timeout_seconds", 30.0));
        // Decided before the browser is held: asking someone can take minutes, and other
        // sessions' pages must not stall behind it.
        if INTERACTIVE_ACTIONS.contains(&action.as_str()) {
            let host = current_host(&session_key(ctx), step).await;
            if let Some(refusal) = interactive_refusal(&host, &action, &args, ctx).await {
                return error(refusal);
            }
        }
        let timeout = step * 3;
        let work = run(&action, &args, ctx);
        let outcome = tokio::select! {
            outcome = tokio::time::timeout(timeout, work) => outcome,
            _ = ctx.cancel.cancelled() => return error("interrupted"),
        };
        match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(e)) if e.starts_with("Refused:") || e.starts_with("Unknown action") => error(e),
            Ok(Err(e)) => {
                error(format!("browser {action} failed: {}", e.chars().take(300).collect::<String>()))
            }
            Err(_) => error(format!("browser {action} failed: timed out")),
        }
    }
}

#[cfg(test)]
mod tests;
