//! The method handlers (port of `rpc/methods/*.py`). Each takes the raw params, checks them
//! against the method's contract and returns the result object.
//!
//! Plugins, shell hooks and MCP servers are read through `clite-ext`, the same code the agent
//! loads them with.

use std::sync::Arc;

use base64::Engine;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use clite_agent::BusyMode;
use clite_agent::agent::Compression;
use clite_agent::settings::{set_config_value, set_config_values};
use clite_core::{Config, Paths};
use clite_state::{ListFilter, MemoryStore, MemoryTarget, SessionDb};

use crate::hub::{Hub, SessionSpec};
use crate::protocol::{NOT_CONFIGURED, PROTOCOL_VERSION, RpcError, invalid_params};
use crate::replay::EventLog;
use crate::secrets;
use crate::server::{Reply, RpcServer};
use crate::session::{RpcSession, Submitted};

type Outcome = Result<Value, RpcError>;

pub(crate) fn parse<T: DeserializeOwned>(method: &str, params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| invalid_params(method, &e))
}

fn ok() -> Outcome {
    Ok(json!({"ok": true}))
}

#[derive(Deserialize)]
struct SessionRef {
    session_id: String,
}

#[derive(Deserialize)]
struct StoredRef {
    stored_session_id: String,
}

pub(crate) async fn dispatch(
    server: &Arc<RpcServer>,
    method: &str,
    params: Value,
    reply: &mut Reply,
) -> Outcome {
    if !params.is_object() {
        return Err(RpcError::new(crate::protocol::INVALID_PARAMS, format!("invalid params for {method}"))
            .with_data(json!([{"field": "", "problem": "params must be an object"}])));
    }
    match method {
        "ping" => Ok(json!({"pong": true, "version": env!("CARGO_PKG_VERSION")})),
        "system.info" => system_info(server),
        "profiles.list" => profiles_list(server),
        "session.create" => session_create(server, params, reply).await,
        "session.info" => Ok(session(server, method, params)?.info()),
        "session.list" => session_list(server, params),
        "session.history" => Ok(session(server, method, params)?.history()),
        "session.close" => {
            let r: SessionRef = parse(method, params)?;
            server.get_session(&r.session_id)?;
            server.remove_session(&r.session_id);
            ok()
        }
        "session.attach" => session_attach(server, params, reply),
        "session.interrupt" => {
            session(server, method, params)?.interrupt();
            ok()
        }
        "session.steer" => {
            #[derive(Deserialize)]
            struct P {
                session_id: String,
                text: String,
            }
            let p: P = parse(method, params)?;
            server.get_session(&p.session_id)?.steer(&p.text);
            ok()
        }
        "session.title" => session_title(server, params),
        "session.delete" => session_delete(server, params).await,
        "session.rename" => session_rename(server, params),
        "session.search" => session_search(server, params),
        "session.pin" | "session.archive" => session_flag(server, method, params),
        "session.export" => session_export(server, params),
        "session.compress" => session_compress(server, params).await,
        "session.usage" => session_usage(server, params),
        "queue.list" => Ok(session(server, method, params)?.queue_snapshot()),
        "queue.remove" => {
            #[derive(Deserialize)]
            struct P {
                session_id: String,
                turn_id: String,
            }
            let p: P = parse(method, params)?;
            if !server.get_session(&p.session_id)?.queue_remove(&p.turn_id) {
                return Err(RpcError::failed(format!("no queued turn {:?}", p.turn_id)));
            }
            ok()
        }
        "queue.clear" => {
            session(server, method, params)?.queue_clear();
            ok()
        }
        "prompt.submit" => prompt_submit(server, params),
        "slash.exec" => {
            #[derive(Deserialize)]
            struct P {
                session_id: String,
                command: String,
            }
            let p: P = parse(method, params)?;
            let session = server.get_session(&p.session_id)?;
            let result = session.run_slash(&p.command).await?;
            session.emit_info();
            Ok(result)
        }
        "commands.catalog" => {
            #[derive(Deserialize, Default)]
            #[serde(default)]
            struct P {
                session_id: Option<String>,
            }
            let p: P = parse(method, params)?;
            if let Some(id) = p.session_id.filter(|s| !s.is_empty()) {
                server.get_session(&id)?;
            }
            Ok(json!({"commands": catalog()}))
        }
        "complete.slash" => {
            #[derive(Deserialize)]
            struct P {
                prefix: String,
            }
            let p: P = parse(method, params)?;
            let prefix = p.prefix.trim_start_matches('/').to_lowercase();
            let items: Vec<Value> = catalog()
                .into_iter()
                .filter(|e| {
                    e["name"].as_str().is_some_and(|n| n.starts_with(&prefix))
                        || e["aliases"].as_array().is_some_and(|a| {
                            a.iter().any(|x| x.as_str().is_some_and(|x| x.starts_with(&prefix)))
                        })
                })
                .take(50)
                .collect();
            Ok(json!({"items": items}))
        }
        "config.get" => config_get(server, params),
        "config.list" => Ok(config_list(&server.config())),
        "config.set" => config_set(server, params),
        "model.list" => model_list(server, params).await,
        "model.set" => model_set(server, params).await,
        "providers.list" => providers_list(server),
        "setup.apply" => setup_apply(server, params),
        "tools.list" => tools_list(server, params),
        "skills.list" => Ok(json!({"skills": skills(&server.hub().factory.paths())})),
        "skills.view" => skills_view(server, params),
        "plugins.list" => Ok(plugins_state(server)),
        "plugins.set_enabled" => plugins_set_enabled(server, params),
        "credentials.list" => Ok(credentials(server)),
        "credentials.set" => credentials_set(server, params),
        "credentials.delete" => {
            #[derive(Deserialize)]
            struct P {
                name: String,
            }
            let p: P = parse(method, params)?;
            let paths = server.hub().factory.paths();
            if !secrets::remove_secret(&paths, p.name.trim()).map_err(RpcError::from)? {
                return Err(RpcError::failed(format!("no stored credential named {:?}", p.name.trim())));
            }
            Ok(credentials(server))
        }
        "memory.get" => Ok(memory_state(server, None)),
        "memory.set" => memory_set(server, params),
        "hooks.status" => Ok(hooks_status(server)),
        "mcp.status" => Ok(mcp_status(server)),
        "attachment.save" => attachment_save(server, params),
        "cron.list" => crate::cron::list(server),
        "cron.history" => crate::cron::history(server, params),
        "cron.create" => crate::cron::create(server, params),
        "cron.action" => crate::cron::action(server, params),
        "cron.output" => crate::cron::output(server, params),
        "logs.tail" => logs_tail(server, params),
        other => Err(RpcError::new(crate::protocol::METHOD_NOT_FOUND, format!("unknown method: {other}"))),
    }
}

fn session(server: &RpcServer, method: &str, params: Value) -> Result<Arc<RpcSession>, RpcError> {
    let r: SessionRef = parse(method, params)?;
    server.get_session(&r.session_id)
}

fn db(server: &RpcServer) -> Result<SessionDb, RpcError> {
    SessionDb::open(&server.hub().factory.paths().state_db()).map_err(|e| RpcError::failed(format!("{e:#}")))
}

fn profile_name(paths: &Paths) -> String {
    match paths.home.strip_prefix(Paths::default_root().join("profiles")) {
        Ok(rest) => rest.to_string_lossy().to_string(),
        Err(_) => "default".into(),
    }
}

fn display_home(paths: &Paths) -> String {
    let home = paths.home.display().to_string();
    match dirs_home() {
        Some(user) if home.starts_with(&user) => format!("~{}", &home[user.len()..]),
        _ => home,
    }
}

fn dirs_home() -> Option<String> {
    std::env::var("HOME").ok().filter(|h| !h.is_empty())
}

// ── extensions ───────────────────────────────────────────────────────────────────────────

fn work_dir() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// Every plugin, loaded the way the agent loads them, with its status.
fn plugins_state(server: &RpcServer) -> Value {
    let paths = server.hub().factory.paths();
    let plugins = clite_ext::plugins::load_all(&paths, &server.config(), &work_dir());
    json!({"plugins": plugins.iter().map(clite_ext::plugins::PluginInfo::summary).collect::<Vec<_>>()})
}

fn plugins_set_enabled(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        name: String,
        enabled: bool,
    }
    let p: P = parse("plugins.set_enabled", params)?;
    let paths = server.hub().factory.paths();
    if !clite_ext::plugins::discover(&paths, &work_dir()).contains_key(&p.name) {
        return Err(RpcError::failed(format!("no plugin named {:?}", p.name)));
    }
    clite_ext::plugins::set_plugin_enabled(&paths, &p.name, p.enabled).map_err(RpcError::from)?;
    Ok(plugins_state(server))
}

/// The shell hooks of `config.yaml` and whether each is approved on this machine. Approving
/// stays a local act (`hooks approve`): the dashboard only reports.
fn hooks_status(server: &RpcServer) -> Value {
    let paths = server.hub().factory.paths();
    let hooks: Vec<Value> = clite_ext::plugins::configured_hooks(&server.config())
        .iter()
        .map(|hook| {
            json!({
                "event": hook.event,
                "command": hook.command,
                "matcher": hook.matcher,
                "timeout": hook.timeout,
                "fail_closed": hook.fail_closed,
                "approved": clite_ext::plugins::is_approved(&paths, hook),
            })
        })
        .collect();
    let pending = hooks.iter().filter(|h| h["approved"] != json!(true)).count();
    json!({
        "hooks": hooks,
        "pending": pending,
        "allowlist_path": clite_ext::plugins::shell_hooks::allowlist_path(&paths).display().to_string(),
    })
}

/// The MCP servers this process has started, and how many the config names.
fn mcp_status(server: &RpcServer) -> Value {
    let paths = server.hub().factory.paths();
    let servers: Vec<Value> = clite_ext::mcp::mcp_servers_snapshot(&paths)
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "transport": s.transport,
                "alive": s.alive,
                "tools": s.tools,
                "resources": s.resources,
                "prompts": s.prompts,
                "tools_changed": s.tools_changed,
            })
        })
        .collect();
    json!({"servers": servers, "configured": clite_ext::mcp::configured_servers(&server.config()).len()})
}

// ── system ───────────────────────────────────────────────────────────────────────────────

fn system_info(server: &RpcServer) -> Outcome {
    Ok(status_of(server.hub()))
}

/// What `system.info` answers, also served by the HTTP server's `/api/status`.
pub fn status_of(hub: &crate::hub::Hub) -> Value {
    let paths = hub.factory.paths();
    let config = hub.factory.config();
    let route = clite_providers::resolve_route(&paths, &config, None, None).ok();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        "home": display_home(&paths),
        "profile": profile_name(&paths),
        "configured": route.is_some(),
        "model": route.as_ref().map(|r| r.model.clone()).unwrap_or_default(),
        "provider": route.as_ref().map(|r| r.provider.clone()).unwrap_or_default(),
        "notifications": config.get_bool("dashboard.notifications", true),
    })
}

fn profiles_list(server: &RpcServer) -> Outcome {
    let current = profile_name(&server.hub().factory.paths());
    let root = Paths::default_root();
    let mut names = vec!["default".to_string()];
    if let Ok(entries) = std::fs::read_dir(root.join("profiles")) {
        let mut found: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        found.sort();
        names.extend(found);
    }
    let sticky = std::fs::read_to_string(root.join("active_profile"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let profiles: Vec<Value> = names.iter().map(|n| json!({"name": n, "active": *n == current})).collect();
    Ok(json!({"current": current, "sticky": sticky, "profiles": profiles}))
}

// ── sessions ─────────────────────────────────────────────────────────────────────────────

async fn session_create(server: &Arc<RpcServer>, params: Value, reply: &mut Reply) -> Outcome {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct P {
        cwd: Option<String>,
        model: Option<String>,
        provider: Option<String>,
        toolsets: Option<Vec<String>>,
        yolo: bool,
        resume: Option<String>,
        platform: Option<String>,
    }
    let p: P = parse("session.create", params)?;
    let spec = SessionSpec {
        cwd: p.cwd,
        model: p.model.filter(|m| !m.is_empty()),
        provider: p.provider.filter(|m| !m.is_empty()),
        toolsets: p.toolsets,
        yolo: p.yolo,
        resume: p.resume.filter(|m| !m.is_empty()),
        platform: p.platform.filter(|m| !m.is_empty()).unwrap_or_else(|| server.platform.clone()),
    };
    // Two agents on one conversation would write over each other, so one that is still open here
    // is not started again: its client did not come back to it but starts over (an app that was
    // restarted), or it is opened in another window.
    let as_it_is = spec.cwd.is_none()
        && spec.model.is_none()
        && spec.provider.is_none()
        && spec.toolsets.is_none()
        && !spec.yolo;
    let hub = server.hub().clone();
    let stored = spec.resume.as_deref().and_then(|needle| db(server).ok()?.resolve_session(needle).ok()?);
    if let Some(stored) = stored {
        if as_it_is {
            let mut log = hub.log.lock().unwrap();
            if let Some(open) = take_over(server, &stored, &mut log) {
                return Ok(reply.now(server, open.info()));
            }
        }
        give_way(&hub, &stored).await?;
    }
    let session = RpcSession::create(server, spec).await.map_err(|e| {
        let text = format!("{e:#}");
        // A missing key or model is a setup step for the client, not a failure.
        if text.contains(".env") || text.contains("model.default") || text.contains("No provider") {
            RpcError::new(NOT_CONFIGURED, text)
        } else {
            RpcError::failed(text)
        }
    })?;
    // Asked for twice at the same time, the first one made is the one.
    let mut log = hub.log.lock().unwrap();
    if let Some(open) = take_over(server, &session.runtime.session_id(), &mut log) {
        return Ok(reply.now(server, open.info()));
    }
    hub.register(&session);
    server.add_session(session.clone());
    Ok(reply.now(server, session.info()))
}

/// The session that is open for the conversation `stored`, served on this connection from now
/// on, with the turn that may run in it.
fn take_over(server: &Arc<RpcServer>, stored: &str, log: &mut EventLog) -> Option<Arc<RpcSession>> {
    let open = server.hub().serving(stored)?;
    open.move_to(server, log).then_some(open)
}

/// Make sure that nothing works on the conversation `stored`: a session that only waits for a
/// client that has left is closed, and one that was closed may end its turn first.
async fn give_way(hub: &Hub, stored: &str) -> Result<(), RpcError> {
    if let Some(open) = hub.serving(stored)
        && !hub.detached.close_idle(&open.id)
    {
        return Err(RpcError::failed("that session is open; close it or start a new one first"));
    }
    hub.ended(stored).await;
    Ok(())
}

fn session_list(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    #[serde(default)]
    struct P {
        limit: i64,
        source: Option<String>,
        include_archived: bool,
    }
    impl Default for P {
        fn default() -> Self {
            P { limit: 50, source: None, include_archived: false }
        }
    }
    let p: P = parse("session.list", params)?;
    let filter = ListFilter {
        limit: p.limit.clamp(1, 200) as usize,
        source: p.source.filter(|s| !s.is_empty()),
        include_archived: p.include_archived,
        roots_only: true,
        pinned_first: true,
        ..Default::default()
    };
    let rows = db(server)?.list_sessions_filtered(&filter).map_err(RpcError::from)?;
    let sessions: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "title": r.title,
                "source": r.source,
                "model": r.model,
                "message_count": r.message_count,
                "started_at": r.created_at,
                "last_activity_at": r.updated_at,
                "archived": r.archived,
                "pinned": r.pinned,
                "estimated_cost_usd": Value::Null,
            })
        })
        .collect();
    Ok(json!({"sessions": sessions}))
}

fn session_attach(server: &Arc<RpcServer>, params: Value, reply: &mut Reply) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        session_id: String,
        #[serde(default)]
        last_seq: i64,
    }
    let p: P = parse("session.attach", params)?;
    // The same critical section `emit` uses: taking the session, reading what the client missed
    // and telling it happen together. Nothing is both delivered live and replayed, and nothing
    // new arrives before what was missed.
    let mut log = server.hub().log.lock().unwrap();
    let open = server.hub().sessions().into_iter().find(|s| s.id == p.session_id);
    let Some(session) = open.filter(|s| s.move_to(server, &mut log)) else {
        return Err(RpcError::new(
            crate::protocol::SESSION_NOT_FOUND,
            format!("session {:?} is no longer open; resume the stored session instead", p.session_id),
        ));
    };
    let (events, complete) = log.missed(&p.session_id, p.last_seq.max(0) as u64);
    let missed = json!({
        "session": session.info(),
        "events": events,
        "complete": complete,
        "last_seq": log.last_seq(),
    });
    Ok(reply.now(server, missed))
}

fn session_title(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        session_id: String,
        #[serde(default)]
        title: Option<String>,
    }
    let p: P = parse("session.title", params)?;
    let session = server.get_session(&p.session_id)?;
    match p.title {
        Some(title) => {
            let title = session.runtime.agent().set_title(&title);
            session.emit_info();
            Ok(json!({"title": title}))
        }
        None => Ok(json!({"title": session.runtime.title()})),
    }
}

fn require_stored(db: &SessionDb, id: &str) -> Result<clite_state::SessionInfo, RpcError> {
    db.get_session(id)
        .map_err(RpcError::from)?
        .ok_or_else(|| RpcError::failed(format!("no stored session {id:?}")))
}

async fn session_delete(server: &RpcServer, params: Value) -> Outcome {
    let p: StoredRef = parse("session.delete", params)?;
    give_way(server.hub(), &p.stored_session_id).await?;
    if !db(server)?.delete_session(&p.stored_session_id).map_err(RpcError::from)? {
        return Err(RpcError::failed(format!("no stored session {:?}", p.stored_session_id)));
    }
    ok()
}

fn session_rename(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        stored_session_id: String,
        title: String,
    }
    let p: P = parse("session.rename", params)?;
    let db = db(server)?;
    require_stored(&db, &p.stored_session_id)?;
    let mut title = db.set_title_unique(&p.stored_session_id, &p.title).map_err(RpcError::from)?;
    if let Some(open) = server.hub().serving(&p.stored_session_id) {
        title = open.runtime.agent().set_title(&title);
        open.emit_info();
    }
    Ok(json!({"title": title}))
}

fn session_search(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        query: String,
        #[serde(default = "twenty")]
        limit: i64,
    }
    fn twenty() -> i64 {
        20
    }
    let p: P = parse("session.search", params)?;
    let db = db(server)?;
    let hits = db.search(&p.query, p.limit.clamp(1, 200) as usize, None).map_err(RpcError::from)?;
    let hits: Vec<Value> = hits
        .iter()
        .map(|h| {
            let source = db.get_session(&h.session_id).ok().flatten().map(|s| s.source).unwrap_or_default();
            json!({
                "stored_session_id": h.session_id,
                "title": h.title,
                "source": source,
                "role": h.role,
                "snippet": h.snippet,
                "timestamp": h.timestamp,
            })
        })
        .collect();
    Ok(json!({"hits": hits}))
}

fn session_flag(server: &RpcServer, method: &str, params: Value) -> Outcome {
    let db = db(server)?;
    if method == "session.pin" {
        #[derive(Deserialize)]
        struct P {
            stored_session_id: String,
            pinned: bool,
        }
        let p: P = parse(method, params)?;
        require_stored(&db, &p.stored_session_id)?;
        db.set_pinned(&p.stored_session_id, p.pinned).map_err(RpcError::from)?;
    } else {
        #[derive(Deserialize)]
        struct P {
            stored_session_id: String,
            archived: bool,
        }
        let p: P = parse(method, params)?;
        require_stored(&db, &p.stored_session_id)?;
        db.set_archived(&p.stored_session_id, p.archived).map_err(RpcError::from)?;
    }
    ok()
}

fn session_export(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        stored_session_id: String,
        #[serde(default)]
        format: Option<String>,
    }
    let p: P = parse("session.export", params)?;
    let db = db(server)?;
    let row = require_stored(&db, &p.stored_session_id)?;
    let messages = db.load_messages(&row.id).map_err(RpcError::from)?;
    let format = p.format.unwrap_or_else(|| "json".into());
    let (document, count) = match format.as_str() {
        "json" => (
            json!({
                "session": {
                    "id": row.id, "source": row.source, "model": row.model,
                    "title": row.title, "started_at": row.created_at,
                },
                "messages": messages,
            }),
            messages.len(),
        ),
        "trajectory" => {
            let steps: Vec<Value> = messages
                .iter()
                .map(|m| json!({"role": m.role, "content": m.text(), "tool_calls": m.tool_calls, "name": m.name}))
                .collect();
            let count = steps.len();
            (json!({"session_id": row.id, "model": row.model, "steps": steps}), count)
        }
        other => {
            return Err(RpcError::failed(format!("unknown export format {other:?}; use json or trajectory")));
        }
    };
    Ok(json!({
        "filename": format!("{}.json", row.id),
        "content": serde_json::to_string_pretty(&document).unwrap_or_default(),
        "count": count,
    }))
}

async fn session_compress(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        session_id: String,
        #[serde(default)]
        focus: Option<String>,
    }
    let p: P = parse("session.compress", params)?;
    let session = server.get_session(&p.session_id)?;
    if session.busy() {
        return Err(RpcError::busy("a turn is running"));
    }
    let compressed = match session.runtime.compress(p.focus.as_deref().filter(|f| !f.is_empty())).await {
        Compression::Changed { .. } => true,
        Compression::Nothing | Compression::Conflict => false,
        Compression::Busy => return Err(RpcError::busy("a turn is running")),
    };
    session.emit_info();
    Ok(json!({"compressed": compressed, "message_count": session.runtime.agent().message_count()}))
}

fn session_usage(server: &RpcServer, params: Value) -> Outcome {
    let session = session(server, "session.usage", params)?;
    let usage = session.runtime.usage();
    let info = session.info();
    let cost = session.runtime.cost_usd();
    let mut usage = crate::session::usage_totals(&usage);
    usage["estimated_cost_usd"] = json!(cost);
    Ok(json!({
        "usage": usage,
        "context": info["context"],
        "estimated_cost_usd": cost,
    }))
}

fn prompt_submit(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        session_id: String,
        text: String,
        #[serde(default)]
        busy_mode: Option<String>,
        #[serde(default)]
        attachments: Option<Vec<String>>,
    }
    let p: P = parse("prompt.submit", params)?;
    let attachments = p.attachments.unwrap_or_default();
    if p.text.trim().is_empty() && attachments.is_empty() {
        return Err(RpcError::failed("the prompt is empty"));
    }
    let mode = match p.busy_mode.as_deref() {
        None => None,
        Some(m) => Some(BusyMode::parse(m).ok_or_else(|| {
            RpcError::new(crate::protocol::INVALID_PARAMS, "invalid params for prompt.submit").with_data(
                json!([{"field": "busy_mode", "problem": "use interrupt, queue, steer or reject"}]),
            )
        })?),
    };
    let session = server.get_session(&p.session_id)?;
    // Check attachments now, so a missing file is a clean error and not a failed turn.
    for path in &attachments {
        let meta = std::fs::metadata(path).map_err(|e| RpcError::failed(format!("{path}: {e}")))?;
        if !meta.is_file() {
            return Err(RpcError::failed(format!("{path} is not a file")));
        }
    }
    let submitted = session.submit(&p.text, mode, attachments);
    if submitted == Submitted::Rejected {
        return Err(RpcError::busy("a turn is running; interrupt it or wait for turn.complete"));
    }
    let queued = matches!(submitted, Submitted::Queued(_));
    Ok(json!({"accepted": true, "turn_id": submitted.turn_id(), "queued": queued}))
}

/// Every slash command, in the shape of `CommandEntry`.
fn catalog() -> Vec<Value> {
    clite_agent::Runtime::slash_commands()
        .iter()
        .map(|c| {
            json!({
                "name": c.name,
                "description": c.help,
                "category": "session",
                "aliases": c.aliases,
                "args_hint": c.args_hint,
                "subcommands": [],
                "kind": "builtin",
            })
        })
        .collect()
}

// ── config ───────────────────────────────────────────────────────────────────────────────

/// Writing these changes what the agent may do without asking, so it needs `confirm`.
const SENSITIVE_KEYS: &[&str] = &[
    "approvals",
    "gateway.allow_all_users",
    "plugins.enabled",
    "hooks",
    "command_allowlist",
    "mcp_servers",
    "mcp_server",
    "autonomy",
    "embeddings",
    "browser",
    "evolve",
    "hosts",
    // Rust: who may reach this server and with which token.
    "server",
];

pub fn is_sensitive_key(key: &str) -> bool {
    SENSITIVE_KEYS.iter().any(|k| key == *k || key.starts_with(&format!("{k}.")))
}

fn yaml_to_json(value: &serde_yaml::Value) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn flatten(prefix: &str, value: &Value, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (k, v) in map {
                let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten(&key, v, out);
            }
        }
        other => out.push((prefix.to_string(), other.clone())),
    }
}

fn config_get(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct P {
        key: Option<String>,
    }
    let p: P = parse("config.get", params)?;
    let config = server.config();
    let value = match p.key.filter(|k| !k.is_empty()) {
        Some(key) => config.get_json(&key).unwrap_or(Value::Null),
        None => yaml_to_json(config.root()),
    };
    Ok(json!({"value": value}))
}

fn config_list(config: &Config) -> Value {
    let mut defaults = Vec::new();
    flatten("", &yaml_to_json(Config::default().root()), &mut defaults);
    let entries: Vec<Value> = defaults
        .into_iter()
        .map(|(key, default)| {
            json!({
                "value": config.get_json(&key).unwrap_or(Value::Null),
                "group": key.split('.').next().unwrap_or(""),
                "sensitive": is_sensitive_key(&key),
                "default": default,
                "key": key,
            })
        })
        .collect();
    json!({"entries": entries})
}

fn config_set(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        key: String,
        #[serde(default)]
        value: Value,
        #[serde(default)]
        confirm: bool,
    }
    let p: P = parse("config.set", params)?;
    let key = p.key.trim();
    if key.is_empty() || key.starts_with('_') || key.split('.').any(str::is_empty) {
        return Err(RpcError::failed("invalid config key"));
    }
    if is_sensitive_key(key) && !p.confirm {
        return Err(RpcError::failed(format!(
            "{key} changes what the agent may do without asking; send confirm=true to write it"
        )));
    }
    let value: serde_yaml::Value =
        serde_json::from_value(p.value).map_err(|e| RpcError::failed(e.to_string()))?;
    set_config_value(&server.hub().factory.paths().config_file(), key, value).map_err(RpcError::from)?;
    ok()
}

// ── models and providers ─────────────────────────────────────────────────────────────────

async fn model_list(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct P {
        provider: Option<String>,
        refresh: bool,
    }
    let p: P = parse("model.list", params)?;
    let paths = server.hub().factory.paths();
    let config = server.config();
    let current = clite_providers::resolve_route(&paths, &config, None, None).ok();
    let provider = p
        .provider
        .filter(|s| !s.is_empty())
        .or_else(|| current.as_ref().map(|r| r.provider.clone()))
        .unwrap_or_default();
    if provider.is_empty() {
        return Err(RpcError::new(NOT_CONFIGURED, "no provider is set up; run setup first"));
    }
    let models = if p.refresh {
        clite_providers::refresh_models(&paths, &config, &provider).await.map_err(RpcError::from)?
    } else {
        clite_providers::list_models(&paths, &config, &provider)
    };
    let profile = clite_providers::registry::get_profile(&provider, &config);
    let entries: Vec<Value> = models
        .iter()
        .map(|m| json!({"id": m, "context_length": profile.as_ref().and_then(|p| p.context_length(m))}))
        .collect();
    let current_model = current.filter(|r| r.provider == provider).map(|r| r.model).unwrap_or_default();
    Ok(json!({"provider": provider, "models": entries, "current": current_model}))
}

async fn model_set(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        session_id: String,
        model: String,
        #[serde(default)]
        persist: bool,
    }
    let p: P = parse("model.set", params)?;
    let session = server.get_session(&p.session_id)?;
    if session.busy() {
        return Err(RpcError::busy("a turn is running; switch the model after it"));
    }
    let model = p.model.trim();
    if model.is_empty() || model.split_whitespace().count() != 1 {
        return Err(RpcError::failed("give one model id, or provider:model"));
    }
    let line = if p.persist { format!("/model {model} --global") } else { format!("/model {model}") };
    let result = session.runtime.slash(&line).await;
    let route = session.runtime.agent().route();
    session.emit_info();
    Ok(json!({
        "success": !result.is_error,
        "message": result.text,
        "model": route.model,
        "provider": route.provider,
    }))
}

fn providers_list(server: &RpcServer) -> Outcome {
    let paths = server.hub().factory.paths();
    let config = server.config();
    let current =
        clite_providers::resolve_route(&paths, &config, None, None).map(|r| r.provider).unwrap_or_default();
    let providers: Vec<Value> = clite_providers::registry::list_profiles(&config)
        .iter()
        .filter(|p| p.name != "mock")
        .map(|p| {
            json!({
                "name": p.name,
                "display_name": p.display_name,
                "description": p.description,
                "configured": p.is_configured(&paths),
                "env_vars": p.env_vars,
                "needs_base_url": p.base_url.is_empty(),
                "signup_url": p.signup_url,
            })
        })
        .collect();
    Ok(json!({"providers": providers, "current": current}))
}

fn setup_apply(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        provider: String,
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        base_url: Option<String>,
    }
    let p: P = parse("setup.apply", params)?;
    let paths = server.hub().factory.paths();
    let config = server.config();
    let profile = clite_providers::registry::get_profile(&p.provider, &config)
        .ok_or_else(|| RpcError::failed(format!("unknown provider {:?}", p.provider)))?;
    if let Some(key) = p.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
        let var = profile
            .env_vars
            .first()
            .ok_or_else(|| RpcError::failed(format!("{} takes no API key", profile.display_name)))?;
        secrets::save_secret(&paths, var, key).map_err(RpcError::from)?;
    }
    let model = p.model.filter(|m| !m.trim().is_empty()).unwrap_or_else(|| profile.default_model.clone());
    let mut values = vec![("model.provider", profile.name.as_str())];
    if !model.is_empty() {
        values.push(("model.default", &model));
    }
    if let Some(url) = p.base_url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        values.push(("model.base_url", url));
    }
    let values = values.into_iter().map(|(k, v)| (k, serde_yaml::Value::String(v.to_string())));
    set_config_values(&paths.config_file(), values).map_err(RpcError::from)?;
    Ok(json!({"provider": profile.name, "model": model}))
}

fn tools_list(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct P {
        session_id: Option<String>,
    }
    let p: P = parse("tools.list", params)?;
    let mut all = clite_tools::builtin_tools();
    all.extend(clite_ext::skills::manage::tools());
    let enabled: Vec<String> = match p.session_id.filter(|s| !s.is_empty()) {
        Some(id) => server.get_session(&id)?.runtime.agent().tool_names().iter().cloned().collect(),
        None => {
            clite_tools::enabled_tools(&server.config(), &all).iter().map(|t| t.name().to_string()).collect()
        }
    };
    let toolsets: Vec<Value> = clite_tools::toolsets::all_toolsets(&all)
        .into_iter()
        .map(|(name, description)| {
            let mut tools = clite_tools::toolsets::resolve_toolset(&name, &all);
            tools.sort();
            let on: Vec<&String> = tools.iter().filter(|t| enabled.contains(t)).collect();
            json!({"name": name, "description": description, "tools": tools, "enabled_tools": on})
        })
        .collect();
    Ok(json!({"toolsets": toolsets}))
}

// ── skills ───────────────────────────────────────────────────────────────────────────────

fn frontmatter(text: &str) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(rest) = text.strip_prefix("---") else { return out };
    let Some(end) = rest.find("\n---") else { return out };
    if let Ok(serde_yaml::Value::Mapping(map)) = serde_yaml::from_str::<serde_yaml::Value>(&rest[..end]) {
        for (k, v) in map {
            if let Some(k) = k.as_str() {
                out.insert(k.to_string(), yaml_to_json(&v));
            }
        }
    }
    out
}

fn skill_files(paths: &Paths) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![paths.skills_dir()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "SKILL.md") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

fn skills(paths: &Paths) -> Vec<Value> {
    skill_files(paths)
        .iter()
        .filter_map(|file| {
            let text = std::fs::read_to_string(file).ok()?;
            let meta = frontmatter(&text);
            let dir = file.parent()?;
            let name = meta.get("name").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| {
                dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
            });
            let category = dir
                .parent()
                .filter(|p| *p != paths.skills_dir())
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let s = |k: &str| meta.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let tags: Vec<Value> = meta.get("tags").and_then(Value::as_array).cloned().unwrap_or_default();
            Some(json!({
                "name": name,
                "description": s("description"),
                "category": category,
                "tier": "user",
                "version": s("version"),
                "tags": tags,
            }))
        })
        .collect()
}

fn skills_view(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        name: String,
        #[serde(default)]
        file_path: Option<String>,
    }
    let p: P = parse("skills.view", params)?;
    let paths = server.hub().factory.paths();
    let file = skill_files(&paths)
        .into_iter()
        .find(|f| {
            let meta = std::fs::read_to_string(f).map(|t| frontmatter(&t)).unwrap_or_default();
            meta.get("name").and_then(Value::as_str) == Some(p.name.as_str())
                || f.parent().and_then(|d| d.file_name()).is_some_and(|n| n.to_string_lossy() == p.name)
        })
        .ok_or_else(|| RpcError::failed(format!("no skill named {:?}", p.name)))?;
    let dir = file.parent().unwrap_or(&file).to_path_buf();
    let target = match p.file_path.filter(|f| !f.is_empty()) {
        Some(rel) => {
            let joined = dir.join(&rel);
            let real = joined.canonicalize().map_err(|e| RpcError::failed(format!("{rel}: {e}")))?;
            let base = dir.canonicalize().unwrap_or(dir.clone());
            if !real.starts_with(&base) {
                return Err(RpcError::failed("that file is outside the skill"));
            }
            real
        }
        None => file.clone(),
    };
    let content = std::fs::read_to_string(&target).map_err(|e| RpcError::failed(e.to_string()))?;
    let mut linked: Map<String, Value> = Map::new();
    for sub in ["references", "templates", "scripts", "assets"] {
        let Ok(entries) = std::fs::read_dir(dir.join(sub)) else { continue };
        let mut names: Vec<String> =
            entries.flatten().map(|e| format!("{sub}/{}", e.file_name().to_string_lossy())).collect();
        names.sort();
        linked.insert(sub.to_string(), json!(names));
    }
    Ok(json!({"name": p.name, "content": content, "linked_files": linked}))
}

// ── credentials and memory ───────────────────────────────────────────────────────────────

fn credential_names(config: &Config) -> Vec<String> {
    let mut names: Vec<String> = clite_providers::registry::list_profiles(config)
        .iter()
        .flat_map(|p| p.env_vars.iter().cloned().chain(Some(p.base_url_env.clone())))
        .filter(|n| !n.is_empty())
        .collect();
    names.extend(
        ["TELEGRAM_BOT_TOKEN", "DISCORD_BOT_TOKEN", "SLACK_BOT_TOKEN", "SLACK_APP_TOKEN"].map(String::from),
    );
    names.sort();
    names.dedup();
    names
}

fn credentials(server: &RpcServer) -> Value {
    let paths = server.hub().factory.paths();
    let stored: Vec<String> =
        paths.load_secrets().into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, _)| k).collect();
    let entries: Vec<Value> = credential_names(&server.config())
        .into_iter()
        .map(|name| {
            let source = if std::env::var(&name).is_ok_and(|v| !v.trim().is_empty()) {
                "environment"
            } else if stored.contains(&name) {
                ".env"
            } else {
                ""
            };
            json!({"name": name, "filled": !source.is_empty(), "source": source})
        })
        .collect();
    json!({"credentials": entries})
}

fn credentials_set(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        name: String,
        value: String,
    }
    let p: P = parse("credentials.set", params)?;
    let name = p.name.trim().to_uppercase();
    if name.is_empty() {
        return Err(RpcError::failed("a credential needs a name"));
    }
    if !credential_names(&server.config()).contains(&name) {
        return Err(RpcError::failed(format!("unknown credential {:?}", p.name)));
    }
    if p.value.is_empty() {
        return Err(RpcError::failed("an empty value would store nothing; delete it instead"));
    }
    secrets::save_secret(&server.hub().factory.paths(), &name, &p.value).map_err(RpcError::from)?;
    Ok(credentials(server))
}

fn memory_store(server: &RpcServer) -> MemoryStore {
    let config = server.config();
    MemoryStore::new(
        &server.hub().factory.paths().memories_dir(),
        config.get_u64("memory.memory_char_limit").unwrap_or(2200) as usize,
        config.get_u64("memory.user_char_limit").unwrap_or(1375) as usize,
    )
}

fn memory_state(server: &RpcServer, outcome: Option<(bool, String)>) -> Value {
    let store = memory_store(server);
    let mut out = json!({
        "memory": store.entries(MemoryTarget::Memory),
        "user": store.entries(MemoryTarget::User),
        "memory_limit": store.limit(MemoryTarget::Memory),
        "user_limit": store.limit(MemoryTarget::User),
        "provider": "builtin",
    });
    if let Some((success, message)) = outcome {
        out["success"] = json!(success);
        out["message"] = json!(message);
    }
    out
}

fn memory_set(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        action: String,
        target: String,
        #[serde(default)]
        content: String,
        #[serde(default)]
        old_text: String,
    }
    let p: P = parse("memory.set", params)?;
    let target =
        MemoryTarget::parse(&p.target).ok_or_else(|| RpcError::failed("target must be memory or user"))?;
    let store = memory_store(server);
    let outcome = match p.action.as_str() {
        "add" => store.add(target, &p.content),
        "replace" => store.replace(target, &p.old_text, &p.content),
        "remove" => store.remove(target, &p.old_text),
        other => {
            return Err(RpcError::failed(format!("unknown action {other:?}; use add, replace or remove")));
        }
    };
    let result = match outcome {
        Ok(message) => (true, message),
        Err(message) => (false, message),
    };
    Ok(memory_state(server, Some(result)))
}

// ── attachments and logs ─────────────────────────────────────────────────────────────────

const ATTACHMENT_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

fn safe_attachment_name(name: &str) -> String {
    let base =
        std::path::Path::new(name).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let cleaned: String =
        base.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == '_').to_string();
    let cleaned = if cleaned.is_empty() { "attachment".to_string() } else { cleaned };
    cleaned.chars().take(120).collect()
}

fn attachment_save(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    struct P {
        name: String,
        data: String,
    }
    let p: P = parse("attachment.save", params)?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(p.data.trim())
        .map_err(|_| RpcError::failed("the attachment's bytes are not valid base64"))?;
    let limits = server.config().attachment_limits();
    let limit = if raw.starts_with(b"%PDF-") { limits.pdf_bytes } else { limits.bytes };
    if raw.len() as u64 > limit {
        return Err(RpcError::failed(format!("the attachment is {} bytes; the limit is {limit}", raw.len())));
    }
    let name = safe_attachment_name(&p.name);
    let dir = server.hub().factory.paths().home.join("cache").join("attachments");
    let failed = |e: std::io::Error| RpcError::failed(format!("could not store the attachment: {e}"));
    clite_core::io::private_dir(&dir).map_err(failed)?;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let old = entry.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok());
            if old.is_some_and(|age| age > ATTACHMENT_MAX_AGE) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let prefix = uuid::Uuid::new_v4().simple().to_string();
    let target = dir.join(format!("{}-{name}", &prefix[..8]));
    clite_core::io::atomic_write_private(&target, &raw).map_err(failed)?;
    let image = raw.starts_with(b"\x89PNG")
        || raw.starts_with(b"\xff\xd8\xff")
        || raw.starts_with(b"GIF8")
        || (raw.len() > 12 && &raw[..4] == b"RIFF" && &raw[8..12] == b"WEBP");
    Ok(json!({"path": target.display().to_string(), "name": name, "bytes": raw.len(), "image": image}))
}

/// The level of a line of the log; `None` for one that goes on with the entry before it.
fn log_level(line: &str) -> Option<&str> {
    let level = line.split_whitespace().nth(1)?;
    ["TRACE", "DEBUG", "INFO", "WARN", "ERROR"].contains(&level).then_some(level)
}

fn logs_tail(server: &RpcServer, params: Value) -> Outcome {
    #[derive(Deserialize)]
    #[serde(default)]
    struct P {
        source: String,
        level: String,
        lines: i64,
    }
    impl Default for P {
        fn default() -> Self {
            P { source: "agent".into(), level: "all".into(), lines: 200 }
        }
    }
    let p: P = parse("logs.tail", params)?;
    let path = server.hub().factory.paths().log_file();
    let shows = |level: &str| match p.level.to_lowercase().as_str() {
        "all" => p.source != "errors" || matches!(level, "WARN" | "ERROR"),
        "warning" => level == "WARN",
        one => level.eq_ignore_ascii_case(one),
    };
    let want = p.lines.clamp(1, 2000) as usize;
    // Of one level the entries can be far apart.
    let everything = p.source != "errors" && p.level == "all";
    let window = (want as u64 * 400).max(if everything { 64_000 } else { 2_000_000 });
    let Ok((bytes, whole)) = clite_core::io::read_tail(&path, window) else {
        return Ok(json!({"path": path.display().to_string(), "lines": [], "truncated": false}));
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut shown = everything;
    let mut all: Vec<&str> = Vec::new();
    // The first line of a part of the file is a part of a line.
    for line in text.lines().skip(usize::from(!whole)) {
        shown = log_level(line).map_or(shown, shows);
        if shown {
            all.push(line);
        }
    }
    let tail = &all[all.len().saturating_sub(want)..];
    let lines: Vec<String> = tail.iter().map(|l| clite_tools::gate::redact(l)).collect();
    Ok(json!({
        "path": path.display().to_string(),
        "lines": lines,
        "truncated": !whole || all.len() > want,
    }))
}
