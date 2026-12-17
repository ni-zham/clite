//! The TUI against the offline mock provider, in a scratch home: `cargo run -p clite-tui
//! --example mock_tui [home]`. Try `!sleep 5`, `!stream 300 6`, `!terminal {"command":"ls"}`.

use clite_agent::RuntimeOptions;
use clite_core::{Config, Paths};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let home = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("clite-tui-mock-{}", std::process::id())));
    let paths = Paths::at(&home);
    paths.ensure()?;
    let config = Config::load(&paths.config_file()).unwrap_or_default();
    let options = RuntimeOptions {
        paths,
        config,
        platform: "tui".into(),
        provider: Some("mock".into()),
        model: None,
        toolsets: None,
        cwd: None,
        yolo: false,
        mode: None,
        resume: None,
        max_turns: None,
    };
    let code = clite_tui::run(options).await?;
    std::process::exit(code);
}
