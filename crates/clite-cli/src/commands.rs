//! The subcommands that need no agent: sessions, config, model, providers, doctor.

use std::io::Write;

use clite_agent::messages::{is_internal, user_visible_text};
use clite_agent::settings;
use clite_core::{Config, Paths, Role};
use clite_state::SessionDb;

use crate::cli::{ConfigCommand, ExportFormat, GlobalArgs, SessionsCommand};

fn when(ts: f64) -> String {
    if ts <= 0.0 {
        return "-".into();
    }
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".into())
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max.saturating_sub(1)).collect::<String>())
    }
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

// ── sessions ─────────────────────────────────────────────────────────────────────────────

fn find(db: &SessionDb, reference: &str) -> anyhow::Result<Option<String>> {
    match db.resolve_session(reference) {
        Ok(Some(id)) => Ok(Some(id)),
        Ok(None) => {
            println!("No session matches {reference:?}.");
            Ok(None)
        }
        Err(e) => {
            println!("{e}");
            Ok(None)
        }
    }
}

pub fn sessions(paths: &Paths, action: SessionsCommand) -> anyhow::Result<i32> {
    let db = SessionDb::open(&paths.state_db())?;
    match action {
        SessionsCommand::List { limit, all } => {
            let rows = db.list_sessions(limit, all)?;
            if rows.is_empty() {
                println!("No sessions yet.");
                return Ok(0);
            }
            for row in rows {
                let at = if row.updated_at > 0.0 { row.updated_at } else { row.created_at };
                let cost = db.session_cost(&row.id).ok().and_then(|(_, c)| c);
                println!(
                    "{}  {}  {:<8} {:>4} msgs  {:>10}  {:<24} {}{}",
                    row.id,
                    when(at),
                    row.source,
                    row.message_count,
                    clite_providers::format_cost(cost),
                    clip(&row.model, 24),
                    row.title,
                    if row.pinned { "  [pinned]" } else { "" }
                );
            }
            Ok(0)
        }
        SessionsCommand::Show { session, all } => {
            let Some(id) = find(&db, &session)? else { return Ok(1) };
            let info = db.get_session(&id)?.unwrap_or_default();
            println!(
                "# {}  ({}, {}, started {})\n",
                if info.title.is_empty() { &id } else { &info.title },
                info.source,
                info.model,
                when(info.created_at)
            );
            for message in db.load_messages(&id)? {
                if message.role == Role::System || (!all && is_internal(&message)) {
                    continue;
                }
                if message.role == Role::Tool {
                    println!(
                        "[tool {}] {}\n",
                        message.name.as_deref().unwrap_or(""),
                        clip(message.text(), 500)
                    );
                    continue;
                }
                let text = if all { message.text().to_string() } else { user_visible_text(&message) };
                let calls: Vec<&str> = message.tool_calls.iter().map(|c| c.name.as_str()).collect();
                let called = if calls.is_empty() {
                    String::new()
                } else {
                    format!("\n  (called: {})", calls.join(", "))
                };
                println!("{}: {text}{called}\n", message.role.as_str().to_uppercase());
            }
            Ok(0)
        }
        SessionsCommand::Rename { session, title } => {
            let Some(id) = find(&db, &session)? else { return Ok(1) };
            let stored = db.set_title_unique(&id, &title.join(" "))?;
            println!("Title: {stored}");
            Ok(0)
        }
        SessionsCommand::Delete { session } => {
            let Some(id) = find(&db, &session)? else { return Ok(1) };
            db.delete_session(&id)?;
            println!("Deleted {id}.");
            Ok(0)
        }
        SessionsCommand::Export { session, format, output } => {
            let Some(id) = find(&db, &session)? else { return Ok(1) };
            let body = match format {
                ExportFormat::Md => db.export_markdown(&id)?,
                ExportFormat::Json => db.export_json(&id)?,
            };
            match output {
                Some(path) => {
                    let body = if body.ends_with('\n') { body } else { format!("{body}\n") };
                    std::fs::write(&path, body)?;
                    let count = db.load_messages(&id)?.len();
                    println!("Exported {count} messages to {}", path.display());
                }
                None => {
                    let mut out = std::io::stdout();
                    out.write_all(body.as_bytes())?;
                    if !body.ends_with('\n') {
                        out.write_all(b"\n")?;
                    }
                }
            }
            Ok(0)
        }
        SessionsCommand::Search { query, limit } => {
            let hits = db.search(&query.join(" "), limit, None)?;
            if hits.is_empty() {
                println!("No matches.");
                return Ok(0);
            }
            for hit in hits {
                println!(
                    "{}  {}  {:<9} {}",
                    hit.session_id,
                    when(hit.timestamp),
                    hit.role,
                    hit.snippet.split_whitespace().collect::<Vec<_>>().join(" ")
                );
            }
            Ok(0)
        }
    }
}

/// The most recent interactive session, for `--continue`.
pub fn latest_session(paths: &Paths) -> anyhow::Result<Option<String>> {
    let db = SessionDb::open(&paths.state_db())?;
    let mut best: Option<(f64, String)> = None;
    for source in ["tui", "cli"] {
        if let Some(id) = db.latest_session(Some(source))?
            && let Some(info) = db.get_session(&id)?
        {
            let at = info.updated_at.max(info.created_at);
            if best.as_ref().is_none_or(|(t, _)| at > *t) {
                best = Some((at, id));
            }
        }
    }
    if best.is_none() {
        return db.latest_session(None);
    }
    Ok(best.map(|(_, id)| id))
}

// ── config ───────────────────────────────────────────────────────────────────────────────

fn print_value(value: &serde_yaml::Value) {
    match value {
        serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_) => {
            print!("{}", serde_yaml::to_string(value).unwrap_or_default());
        }
        serde_yaml::Value::String(s) => println!("{s}"),
        serde_yaml::Value::Null => println!("null"),
        other => println!("{}", serde_yaml::to_string(other).unwrap_or_default().trim_end()),
    }
}

pub fn config(paths: &Paths, config: Option<&Config>, action: Option<ConfigCommand>) -> anyhow::Result<i32> {
    let path = paths.config_file();
    let need_config = || config.ok_or_else(|| anyhow::anyhow!("config.yaml could not be read"));
    match action.unwrap_or(ConfigCommand::Show { all: false }) {
        ConfigCommand::Path => println!("{}", path.display()),
        ConfigCommand::Show { all } => {
            let value = if all {
                need_config()?.root().clone()
            } else {
                clite_core::config::read_user_settings(&path)?
            };
            let empty = value.as_mapping().is_some_and(|m| m.is_empty());
            if empty {
                println!("# (empty: every setting is at its default)");
            } else {
                print!("{}", serde_yaml::to_string(&value)?);
            }
        }
        ConfigCommand::Get { key } => match need_config()?.get(&key) {
            Some(value) => print_value(value),
            None => {
                println!("{key} is not a known setting");
                return Ok(1);
            }
        },
        ConfigCommand::Set { key, value } => {
            let parsed = settings::parse_cli_value(&value);
            settings::set_config_value(&path, &key, parsed.clone())?;
            let shown = match &parsed {
                serde_yaml::Value::String(s) => format!("{s:?}"),
                other => serde_yaml::to_string(other).unwrap_or_default().trim_end().replace('\n', " "),
            };
            println!("{key} = {shown}");
        }
        ConfigCommand::Unset { key } => {
            let removed = settings::unset_config_value(&path, &key)?;
            println!(
                "{}",
                if removed { format!("{key} reset to its default") } else { format!("{key} was not set") }
            );
        }
    }
    Ok(0)
}

/// `clite-rust pentest [show | on | off | add <t> | remove <t> | owner … | authorization … |
/// expires <YYYY-MM-DD|none> | notes … | clear]`: the authorized testing scope, shared with
/// the `/pentest` session command.
pub fn pentest(paths: &Paths, args: Vec<String>) -> anyhow::Result<i32> {
    use clite_core::pentest;
    let path = paths.config_file();
    let action = args.first().map(|s| s.to_lowercase()).unwrap_or_default();
    let rest = args.iter().skip(1).cloned().collect::<Vec<_>>().join(" ");
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let changes = match pentest::validate(&action, &rest) {
        Ok(changes) => changes,
        Err(message) => {
            eprintln!("{message}");
            return Ok(2);
        }
    };
    let config = if changes {
        Config::update_file(&path, |config| pentest::apply(config, &action, &rest))?
    } else {
        Config::load(&path)?
    };
    println!("{}", clite_core::PentestScope::from_config(&config).summary(&today));
    Ok(0)
}

// ── model and providers ──────────────────────────────────────────────────────────────────

pub fn known_provider(config: &Config, name: &str) -> bool {
    clite_providers::get_profile(name, config).is_some()
}

pub fn model(
    paths: &Paths,
    config: &Config,
    global: &GlobalArgs,
    name: Option<String>,
) -> anyhow::Result<i32> {
    let Some(name) = name.filter(|n| !n.trim().is_empty()) else {
        let (provider, model) = global.provider_and_model(|p| known_provider(config, p));
        let route = match clite_providers::resolve_route(paths, config, provider.as_deref(), model.as_deref())
        {
            Ok(r) => r,
            Err(e) => {
                println!("No model configured: {e}");
                return Ok(1);
            }
        };
        println!("Model:    {}", route.model);
        println!("Provider: {} ({})", route.provider, route.api_mode);
        println!("Endpoint: {}", if route.base_url.is_empty() { "(local)" } else { &route.base_url });
        println!("Context:  {} tokens", thousands(clite_providers::context_length(config, &route)));
        return Ok(0);
    };
    let mut args = global.clone();
    args.model = Some(name.trim().to_string());
    let (provider, model) = args.provider_and_model(|p| known_provider(config, p));
    let route = match clite_providers::resolve_route(paths, config, provider.as_deref(), model.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            println!("Could not switch to {name}: {e}");
            return Ok(1);
        }
    };
    settings::set_config_values(
        &paths.config_file(),
        [
            ("model.default", serde_yaml::Value::String(route.model.clone())),
            ("model.provider", serde_yaml::Value::String(route.provider.clone())),
        ],
    )?;
    println!("Default model: {} via {}", route.model, route.provider);
    Ok(0)
}

pub fn providers(paths: &Paths, config: &Config) -> i32 {
    let profiles = clite_providers::list_profiles(config);
    for info in clite_providers::list_providers(paths, config) {
        let profile = profiles.iter().find(|p| p.name == info.name);
        let state = if info.configured {
            "ready".to_string()
        } else {
            match profile.map(|p| p.env_vars.join(" or ")).filter(|v| !v.is_empty()) {
                Some(vars) => format!("needs {vars}"),
                None => "needs setup".to_string(),
            }
        };
        let description =
            profile.map(|p| p.description.clone()).filter(|d| !d.is_empty()).unwrap_or(info.display_name);
        println!("{:<12} {:<34} {description}", info.name, state);
    }
    0
}

// ── doctor ───────────────────────────────────────────────────────────────────────────────

struct Checks {
    problems: usize,
}

impl Checks {
    fn check(&mut self, label: &str, ok: bool, detail: &str, required: bool) {
        let mark = if ok {
            "ok  "
        } else if required {
            "FAIL"
        } else {
            "warn"
        };
        if detail.is_empty() {
            println!("[{mark}] {label}");
        } else {
            println!("[{mark}] {label}: {detail}");
        }
        if !ok && required {
            self.problems += 1;
        }
    }
}

/// Check the installation. Exit code 1 when something that blocks normal use is wrong.
pub fn doctor(paths: &Paths, config: Result<&Config, &anyhow::Error>, global: &GlobalArgs) -> i32 {
    let mut c = Checks { problems: 0 };
    println!("{} {}", clite_core::DISPLAY_NAME, clite_core::VERSION);
    println!("Home:    {}", paths.home.display());
    println!("Config:  {}", paths.config_file().display());
    println!("State:   {}", paths.state_db().display());
    println!("Logs:    {}\n", paths.log_file().display());

    let writable = paths.ensure().and_then(|_| {
        let probe = paths.home.join(".doctor-probe");
        std::fs::write(&probe, "ok")?;
        std::fs::remove_file(&probe)
    });
    match writable {
        Ok(()) => c.check("Home directory is writable", true, "", true),
        Err(e) => c.check("Home directory is writable", false, &e.to_string(), true),
    }
    let fallback = Config::default();
    let config = match config {
        Ok(cfg) => {
            c.check("config.yaml is valid", true, "", true);
            cfg
        }
        Err(e) => {
            c.check("config.yaml is valid", false, &e.to_string(), true);
            &fallback
        }
    };
    match SessionDb::open(&paths.state_db()) {
        Ok(db) => {
            let count = db.list_sessions(100_000, true).map(|s| s.len()).unwrap_or(0);
            c.check("Session database opens", true, &format!("{count} sessions"), true);
        }
        Err(e) => c.check("Session database opens", false, &e.to_string(), true),
    }

    let (provider, model) = global.provider_and_model(|p| known_provider(config, p));
    match clite_providers::resolve_route(paths, config, provider.as_deref(), model.as_deref()) {
        Ok(route) => {
            c.check(
                "Model provider is configured",
                true,
                &format!("{} via {}", route.model, route.provider),
                true,
            );
            let profile = clite_providers::get_profile(&route.provider, config);
            let key_detail = match &profile {
                Some(p) if p.auth_none => "no key needed".to_string(),
                Some(p) => match p.find_key(paths, &p.env_vars) {
                    Some((var, _)) => format!("{var} is set"),
                    None => format!("none of {} is set", p.env_vars.join(", ")),
                },
                None => "custom endpoint".to_string(),
            };
            let has_key =
                profile.as_ref().is_none_or(|p| p.auth_none || p.find_key(paths, &p.env_vars).is_some());
            c.check("API key present", has_key, &key_detail, false);
            let window = clite_providers::context_length(config, &route);
            c.check("Context window known", window > 0, &format!("{} tokens", thousands(window)), false);
        }
        Err(e) => c.check("Model provider is configured", false, &e.to_string(), true),
    }

    let mut all = clite_tools::builtin_tools();
    all.extend(clite_ext::skills::manage::tools());
    let enabled = clite_tools::enabled_tools(config, &all);
    let enabled_names: Vec<&str> = enabled.iter().map(|t| t.name()).collect();
    let unavailable: Vec<String> =
        all.iter().filter(|t| !t.is_available(config)).map(|t| t.name().to_string()).collect();
    c.check(
        "Tools",
        !enabled.is_empty(),
        &format!("{} enabled ({})", enabled.len(), enabled_names.join(", ")),
        true,
    );
    if !unavailable.is_empty() {
        c.check("Tools that cannot run here", false, &unavailable.join(", "), false);
    }
    if clite_tools::tools::computer::enabled(config) {
        match clite_tools::tools::computer::backend_status() {
            Ok(detail) => c.check("Computer tool can see the screen", true, &detail, false),
            Err(e) => c.check("Computer tool can see the screen", false, &e, false),
        }
    }
    let (ocr_ok, ocr_detail) = clite_agent::ocr::doctor_report(config);
    c.check("Attachments are read before the model (OCR)", ocr_ok, &ocr_detail, false);
    let backend = clite_tools::environments::backend(config);
    c.check(
        "Terminal backend exists",
        clite_tools::environments::BACKENDS.contains(&backend.as_str()),
        &backend,
        false,
    );
    // Windows has no $SHELL: report what the terminal tool runs (Git Bash or cmd.exe).
    let shell = if cfg!(windows) {
        clite_tools::env::find_shell().display().to_string()
    } else {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
    };
    c.check("Shell for the terminal tool", std::path::Path::new(&shell).exists(), &shell, false);
    let problems = clite_cron::integrity::Integrity::for_home(paths).check();
    let tampered = clite_cron::integrity::tampered(&problems);
    let detail: Vec<&str> = problems.iter().take(3).map(String::as_str).collect();
    c.check("Crucial code intact (clite-rust integrity)", !tampered, &detail.join("; "), tampered);
    if config.get_bool("evolve.code_enabled", false) {
        let cwd = std::env::current_dir().unwrap_or_default();
        match clite_memory::evolve_code::repo_root(config, &cwd) {
            Ok(root) => {
                c.check("Code-level evolve: a clite-rust checkout", true, &root.display().to_string(), true)
            }
            Err(e) => c.check("Code-level evolve: a clite-rust checkout", false, &e.0, true),
        }
    }
    let soul = paths.soul_file();
    c.check(
        "Persona (SOUL.md)",
        true,
        &if soul.is_file() { soul.display().to_string() } else { "default identity".to_string() },
        false,
    );

    if c.problems == 0 {
        println!("\nEverything needed is in place.");
        0
    } else {
        println!("\n{} problem(s) need attention.", c.problems);
        1
    }
}

/// Who is sealing: the operating-system user, for the seal and the audit log.
pub fn sealed_by(how: &str) -> String {
    let user =
        std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "unknown".into());
    format!("{user} ({how})")
}

/// `clite-rust integrity [status|seal]`.
pub fn integrity(paths: &Paths, config: &Config, action: Option<crate::cli::IntegrityAction>) -> i32 {
    match action.unwrap_or(crate::cli::IntegrityAction::Status) {
        crate::cli::IntegrityAction::Status => {
            let (lines, code) =
                clite_cron::integrity::status_report(&clite_cron::integrity::Integrity::for_home(paths));
            for line in lines {
                println!("{line}");
            }
            code
        }
        crate::cli::IntegrityAction::Seal => {
            let by = sealed_by("clite-rust integrity seal");
            match clite_cron::integrity::seal_home(paths, config, &by, clite_cron::now()) {
                Ok(lines) => {
                    for line in lines {
                        println!("{line}");
                    }
                    0
                }
                Err(e) => {
                    println!("Not sealed: {e}");
                    1
                }
            }
        }
    }
}
