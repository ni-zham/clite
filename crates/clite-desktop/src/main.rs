//! `clite-desktop`: a native window around the dashboard of a `clite-rust serve` it starts
//! itself (on a free loopback port, with a token made for this run). Closing the window stops
//! the server.
//!
//! Usage: `clite-desktop [--profile NAME] [--cwd DIR]`. `CLITE_DESKTOP_BACKEND` replaces the
//! `clite-rust` command (for development, e.g. `"cargo run -q -p clite-cli --"`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use wry::{NewWindowResponse, WebViewBuilder};

use clite_desktop::DISPLAY_NAME;
use clite_desktop::backend::{self, RunningBackend};
use clite_desktop::policy::{Navigation, decide_navigation};

/// The dashboard's own light background, so the window does not flash white or black first.
const BACKGROUND: (u8, u8, u8, u8) = (0xf7, 0xf7, 0xf5, 0xff);

enum UserEvent {
    Ready(String),
    Failed(String),
    /// Ctrl-C or SIGTERM: leave as if the window were closed.
    Quit,
}

struct Args {
    profile: Option<String>,
    cwd: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args { profile: None, cwd: None };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--profile" | "-p" => args.profile = Some(it.next().ok_or("--profile needs a name")?),
            "--cwd" => args.cwd = Some(PathBuf::from(it.next().ok_or("--cwd needs a directory")?)),
            "-h" | "--help" => {
                println!("Usage: clite-desktop [--profile NAME] [--cwd DIR]");
                println!("Starts `clite-rust serve` on a free local port and shows its dashboard.");
                println!("Set CLITE_DESKTOP_BACKEND to run another command instead of clite-rust.");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other:?} (try --help)")),
        }
    }
    Ok(args)
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A plain page in the dashboard's palette: warm neutrals, one teal accent, no decoration.
fn page(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><title>{DISPLAY_NAME}</title>
<style>
:root{{--bg:#f7f7f5;--text:#1d1c1a;--muted:#6d6a63;--line:#dedcd6;--accent:#0b6e69;--code:#f0eee9}}
@media (prefers-color-scheme:dark){{:root{{--bg:#171716;--text:#ebe9e4;--muted:#a09d95;--line:#353430;--accent:#4fb8b1;--code:#2a2926}}}}
body{{margin:0;background:var(--bg);color:var(--text);font:15px/1.5 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif}}
main{{max-width:40rem;margin:18vh auto 0;padding:0 1.5rem}}
h1{{font-size:1.05rem;font-weight:600;margin:0 0 .75rem;border-left:3px solid var(--accent);padding-left:.6rem}}
p{{color:var(--muted);margin:.4rem 0}}
pre{{background:var(--code);border:1px solid var(--line);border-radius:6px;padding:.75rem;white-space:pre-wrap;font-size:13px;color:var(--text)}}
</style></head><body><main><h1>{title}</h1>{body}</main></body></html>"#
    )
}

fn open_external(url: &str) {
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(url).spawn();
    #[cfg(windows)]
    let result = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(not(any(target_os = "macos", windows)))]
    let result = std::process::Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = result {
        eprintln!("clite-desktop: could not open {url}: {e}");
    }
}

fn main() -> wry::Result<()> {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("clite-desktop: {e}");
            std::process::exit(2);
        }
    };

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_title(DISPLAY_NAME)
        .with_inner_size(LogicalSize::new(1200.0, 800.0))
        .with_min_inner_size(LogicalSize::new(640.0, 420.0))
        .build(&event_loop)
        .expect("could not open a window");

    // Unknown until the server is up; until then only the local loading page may show.
    let origin: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let nav_origin = origin.clone();
    let popup_origin = origin.clone();
    let builder = WebViewBuilder::new()
        .with_background_color(BACKGROUND)
        .with_html(page("Starting", "<p>Starting the local server…</p>"))
        .with_devtools(cfg!(debug_assertions))
        .with_navigation_handler(move |url| {
            let origin = nav_origin.lock().unwrap().clone();
            match origin {
                None => !url.starts_with("http:") && !url.starts_with("https:"),
                Some(_) if url == "about:blank" => true,
                Some(origin) => match decide_navigation(&url, &origin) {
                    Navigation::Allow => true,
                    Navigation::External => {
                        open_external(&url);
                        false
                    }
                    Navigation::Deny => false,
                },
            }
        })
        .with_new_window_req_handler(move |url, _features| {
            // No second window ever: the web goes to the browser, the rest nowhere.
            if let Some(origin) = popup_origin.lock().unwrap().clone()
                && decide_navigation(&url, &origin) != Navigation::Deny
            {
                open_external(&url);
            }
            NewWindowResponse::Deny
        });

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let webview = builder.build(&window)?;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().expect("a GTK window has a box");
        builder.build_gtk(vbox)?
    };

    let running: Arc<Mutex<Option<RunningBackend>>> = Arc::new(Mutex::new(None));
    {
        let proxy = event_loop.create_proxy();
        if let Err(e) = ctrlc::set_handler(move || {
            let _ = proxy.send_event(UserEvent::Quit);
        }) {
            eprintln!("clite-desktop: no signal handler ({e}); closing the window still stops the server");
        }
    }
    {
        let proxy = event_loop.create_proxy();
        let running = running.clone();
        let origin = origin.clone();
        std::thread::spawn(move || {
            let command = backend::default_command(args.profile.as_deref());
            match backend::start_backend(&command, args.cwd.as_deref(), backend::DEFAULT_START_TIMEOUT) {
                Ok(server) => {
                    let url = server.url.clone();
                    *origin.lock().unwrap() = Some(server.origin.clone());
                    *running.lock().unwrap() = Some(server);
                    let _ = proxy.send_event(UserEvent::Ready(url));
                }
                Err(message) => {
                    let _ = proxy.send_event(UserEvent::Failed(message));
                }
            }
        });
    }

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::Ready(url)) => {
                if let Err(e) = webview.load_url(&url) {
                    eprintln!("clite-desktop: could not load the dashboard: {e}");
                }
            }
            Event::UserEvent(UserEvent::Failed(message)) => {
                eprintln!("clite-desktop: {message}");
                let body = format!(
                    "<p>The local server did not start. What it said:</p><pre>{}</pre>\
                     <p>Check that <code>clite-rust</code> is next to this app or on PATH, and that \
                     <code>clite-rust doctor</code> passes.</p>",
                    escape_html(&message)
                );
                let _ = webview.load_html(&page("Could not start", &body));
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. }
            | Event::UserEvent(UserEvent::Quit) => {
                if let Some(mut server) = running.lock().unwrap().take() {
                    server.stop();
                }
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}
