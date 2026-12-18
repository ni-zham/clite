//! `clite-desktop`: a native window around the dashboard of a `clite-rust serve` it starts
//! itself (on a free loopback port, with a token made for this run). Closing the window stops
//! the server.
//!
//! Usage: `clite-desktop [--profile NAME] [--cwd DIR]`. `CLITE_DESKTOP_BACKEND` replaces the
//! `clite-rust` command (for development, e.g. `"cargo run -q -p clite-cli --"`).

// A release build on Windows is a window app: no console opens beside it.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Fullscreen, Icon, Window, WindowBuilder};
use wry::{NewWindowResponse, WebView, WebViewBuilder};

use clite_desktop::backend::{self, RunningBackend};
use clite_desktop::menu::{self, Action, Entry, Platform, Zoom};
use clite_desktop::policy::{Navigation, decide_navigation, decide_navigation_with, same_host_other_port};
use clite_desktop::{DISPLAY_NAME, icon};

/// The dashboard's own light background, so the window does not flash white or black first.
const BACKGROUND: (u8, u8, u8, u8) = (0xf5, 0xf2, 0xec, 0xff);

/// Where the window may go once the server is up: the dashboard, and the origin it serves
/// plugin pages from (they load in frames, which the webview checks like the window itself).
#[derive(Clone)]
struct Allowed {
    backend: String,
    token: String,
    pages: Option<String>,
}

impl Allowed {
    fn decide(&mut self, url: &str) -> Navigation {
        let decision = decide_navigation_with(url, &self.backend, self.pages.as_deref());
        if decision == Navigation::External && same_host_other_port(url, &self.backend) {
            // A plugin enabled since the start gets its page listener later: ask again.
            self.pages = backend::plugin_page_origin(&self.backend, &self.token);
            return decide_navigation_with(url, &self.backend, self.pages.as_deref());
        }
        decision
    }
}

enum UserEvent {
    Ready(String),
    Failed(String),
    /// Ctrl-C or SIGTERM: leave as if the window were closed.
    Quit,
    /// A menu entry the app carries out itself.
    Menu(Action),
}

/// The window icon, drawn at the size desktops mostly ask for.
fn window_icon() -> Option<Icon> {
    const SIZE: u32 = 256;
    Icon::from_rgba(icon::rgba(SIZE), SIZE, SIZE).ok()
}

/// The standard application menu, from the tested template in `menu.rs`.
fn build_menu() -> muda::Menu {
    use muda::{AboutMetadata, MenuItem, PredefinedMenuItem, Submenu};
    let platform = Platform::current();
    let bar = muda::Menu::new();
    for template in menu::menu_template(DISPLAY_NAME, platform, cfg!(debug_assertions)) {
        let submenu = Submenu::new(&template.label, true);
        for entry in template.entries {
            let action = match entry {
                Entry::Separator => {
                    let _ = submenu.append(&PredefinedMenuItem::separator());
                    continue;
                }
                Entry::Item(action) => action,
            };
            let label = action.label(DISPLAY_NAME, platform);
            let text = Some(label.as_str());
            let native = match action {
                Action::About => {
                    let about = AboutMetadata { name: Some(DISPLAY_NAME.into()), ..Default::default() };
                    Some(PredefinedMenuItem::about(text, Some(about)))
                }
                Action::Services => Some(PredefinedMenuItem::services(text)),
                Action::Hide => Some(PredefinedMenuItem::hide(text)),
                Action::HideOthers => Some(PredefinedMenuItem::hide_others(text)),
                Action::Unhide => Some(PredefinedMenuItem::show_all(text)),
                Action::Undo => Some(PredefinedMenuItem::undo(text)),
                Action::Redo => Some(PredefinedMenuItem::redo(text)),
                Action::Cut => Some(PredefinedMenuItem::cut(text)),
                Action::Copy => Some(PredefinedMenuItem::copy(text)),
                Action::Paste => Some(PredefinedMenuItem::paste(text)),
                Action::SelectAll => Some(PredefinedMenuItem::select_all(text)),
                Action::BringAllToFront => Some(PredefinedMenuItem::bring_all_to_front(text)),
                _ => None,
            };
            let _ = match native {
                Some(item) => submenu.append(&item),
                None => {
                    let accelerator = action.accelerator(platform).and_then(|a| a.parse().ok());
                    submenu.append(&MenuItem::with_id(action.id(), &label, true, accelerator))
                }
            };
        }
        let _ = bar.append(&submenu);
    }
    bar
}

/// Carries out a menu entry that is not the platform's own. Returns true to quit.
fn run_menu_action(action: Action, window: &Window, webview: &WebView, zoom: &mut Zoom) -> bool {
    match action {
        Action::Quit | Action::CloseWindow => return true,
        Action::Reload => {
            let _ = webview.reload();
        }
        // The webview has no cache-bypassing reload; a scripted one is the closest.
        Action::ForceReload => {
            let _ = webview.evaluate_script("location.reload()");
        }
        #[cfg(debug_assertions)]
        Action::ToggleDevTools => {
            if webview.is_devtools_open() {
                webview.close_devtools();
            } else {
                webview.open_devtools();
            }
        }
        Action::ResetZoom | Action::ZoomIn | Action::ZoomOut => {
            zoom.apply(action);
            let _ = webview.zoom(zoom.factor());
        }
        Action::ToggleFullscreen => {
            let next = if window.fullscreen().is_some() { None } else { Some(Fullscreen::Borderless(None)) };
            window.set_fullscreen(next);
        }
        Action::Minimize => window.set_minimized(true),
        Action::Maximize => window.set_maximized(!window.is_maximized()),
        Action::OpenDocs => open_external(menu::DOCS_URL),
        _ => {}
    }
    false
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
:root{{--bg:#f5f2ec;--text:#24211d;--muted:#675f54;--line:#dcd5c9;--accent:#0b6e69;--code:#eee9df}}
@media (prefers-color-scheme:dark){{:root{{--bg:#1a1917;--text:#ece7de;--muted:#a8a093;--line:#3a362f;--accent:#4fb8b1;--code:#2b2824}}}}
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
        .with_window_icon(window_icon())
        .build(&event_loop)
        .expect("could not open a window");

    // The menu goes in before the webview, so on Linux it sits above it in the window's box.
    let app_menu = build_menu();
    #[cfg(target_os = "macos")]
    app_menu.init_for_nsapp();
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        // SAFETY: the window outlives the menu: both live until the event loop ends.
        if let Err(e) = unsafe { app_menu.init_for_hwnd(window.hwnd()) } {
            eprintln!("clite-desktop: no menu ({e})");
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        use tao::platform::unix::WindowExtUnix;
        if let Err(e) = app_menu.init_for_gtk_window(window.gtk_window(), window.default_vbox()) {
            eprintln!("clite-desktop: no menu ({e})");
        }
    }
    {
        let proxy = Mutex::new(event_loop.create_proxy());
        muda::MenuEvent::set_event_handler(Some(Arc::new(move |event: muda::MenuEvent| {
            if let Some(action) = Action::from_id(&event.id().0) {
                let _ = proxy.lock().unwrap().send_event(UserEvent::Menu(action));
            }
        })));
    }
    let mut zoom = Zoom::default();

    // Unknown until the server is up; until then only the local loading page may show.
    let origin: Arc<Mutex<Option<Allowed>>> = Arc::new(Mutex::new(None));
    let nav_origin = origin.clone();
    let popup_origin = origin.clone();
    let builder = WebViewBuilder::new()
        .with_background_color(BACKGROUND)
        .with_html(page("Starting", "<p>Starting the local server…</p>"))
        .with_devtools(cfg!(debug_assertions))
        .with_navigation_handler(move |url| {
            let mut allowed = nav_origin.lock().unwrap();
            match allowed.as_mut() {
                None => !url.starts_with("http:") && !url.starts_with("https:"),
                Some(_) if url == "about:blank" => true,
                Some(allowed) => match allowed.decide(&url) {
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
            if let Some(allowed) = popup_origin.lock().unwrap().clone()
                && decide_navigation(&url, &allowed.backend) != Navigation::Deny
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
                    let pages = backend::plugin_page_origin(&server.origin, &server.token);
                    *origin.lock().unwrap() =
                        Some(Allowed { backend: server.origin.clone(), token: server.token.clone(), pages });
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
        // The menu lives as long as the loop.
        let _ = &app_menu;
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
            Event::UserEvent(UserEvent::Menu(action)) => {
                if run_menu_action(action, &window, &webview, &mut zoom) {
                    stop_and_exit(&running, control_flow);
                }
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. }
            | Event::UserEvent(UserEvent::Quit) => stop_and_exit(&running, control_flow),
            _ => {}
        }
    });
}

fn stop_and_exit(running: &Mutex<Option<RunningBackend>>, control_flow: &mut ControlFlow) {
    if let Some(mut server) = running.lock().unwrap().take() {
        server.stop();
    }
    *control_flow = ControlFlow::Exit;
}
