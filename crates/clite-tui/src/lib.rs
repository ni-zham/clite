//! The terminal UI of C-lite (Rust): ratatui on crossterm, with the agent running in-process.
//!
//! - [`app`]: the UI as a pure state machine (inputs in, effects out);
//! - [`render`]: the screen as a pure function of that state;
//! - [`driver`]: the thin shell that owns the terminal, the input and the runtime's tasks.

pub mod app;
pub mod clipboard;
pub mod driver;
pub mod glyphs;
pub mod highlight;
pub mod input;
pub mod markdown;
pub mod render;
pub mod selection;
pub mod text;
pub mod theme;

use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use clite_agent::{Runtime, RuntimeOptions};

use app::composer::InputHistory;
use app::transcript::ToolProgress;
use app::{App, AppInput, BusyInputMode, UiConfig, default_catalog};
use driver::{Driver, TuiApprover, runtime_info};
use theme::{ColorEnv, Theme};

/// The display settings, from the runtime's config.
pub fn ui_config(rt: &Runtime) -> UiConfig {
    let config = rt.config();
    UiConfig {
        show_reasoning: config.get_bool("display.show_reasoning", false),
        tool_progress: ToolProgress::parse(&rt.tool_progress()),
        busy_input_mode: BusyInputMode::parse(&config.get_str("display.busy_input_mode")),
        mouse: config.get_bool("tui.mouse", true),
        busy_ack: clite_core::busy_ack::AckSettings::from_config(&config),
    }
}

/// Run the TUI until the user quits. Returns the process exit code.
pub async fn run(mut options: RuntimeOptions) -> anyhow::Result<i32> {
    if options.platform.is_empty() {
        options.platform = "tui".into();
    }
    let resuming = options.resume.is_some();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let approver = Arc::new(TuiApprover::new(tx.clone()));
    // Built before the screen changes, so a setup error prints like any other.
    let runtime = Runtime::new(options, approver.clone()).await?;
    let theme = Theme::from_env(&ColorEnv::from_process());
    let history = InputHistory::load(&runtime.paths().history_file());
    let now = Instant::now();
    let mut app = App::new(ui_config(&runtime), default_catalog(), history, now);
    app.handle(AppInput::Info(runtime_info(&runtime)), now);
    if resuming {
        app.handle(AppInput::History(runtime.history()), now);
    }
    let driver = Driver { runtime: runtime.clone(), approver, tx, rx, theme };
    let code = driver.run(app).await?;
    if !runtime.history().is_empty() {
        let id = runtime.session_id();
        let title = runtime.title();
        let named = if title.is_empty() { String::new() } else { format!(" ({title})") };
        // The terminal may be gone by now.
        let _ = writeln!(
            std::io::stdout(),
            "Session {id}{named} saved. Resume it with: clite-rust --resume {id}"
        );
    }
    Ok(code)
}
