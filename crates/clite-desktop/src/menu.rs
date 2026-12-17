//! The application menu (port of `apps/desktop/src/menu.ts`).
//!
//! Plain data, with no window or menu library in it, so the shape can be tested; `main.rs`
//! turns it into a real menu. The Electron app had File, Edit, View, Window and Help (and the
//! app menu first on macOS), and no tray icon, so neither has this one.

/// What a menu entry does. The clipboard and undo entries are the platform's own; the rest are
/// carried out by the app, so quitting always stops the server first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    About,
    Services,
    Hide,
    HideOthers,
    Unhide,
    Quit,
    CloseWindow,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    Reload,
    ForceReload,
    ToggleDevTools,
    ResetZoom,
    ZoomIn,
    ZoomOut,
    ToggleFullscreen,
    Minimize,
    /// macOS "Zoom": maximise or restore the window.
    Maximize,
    BringAllToFront,
    OpenDocs,
}

/// One line of a submenu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    Item(Action),
    Separator,
}

/// A top-level menu and its entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submenu {
    pub label: String,
    pub entries: Vec<Entry>,
}

/// The platforms whose menus differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") { Platform::MacOs } else { Platform::Other }
    }
}

/// Where Help points: the project's README.
pub const DOCS_URL: &str = "https://github.com/ni-zham/clite#readme";

const ALL: [Action; 24] = [
    Action::About,
    Action::Services,
    Action::Hide,
    Action::HideOthers,
    Action::Unhide,
    Action::Quit,
    Action::CloseWindow,
    Action::Undo,
    Action::Redo,
    Action::Cut,
    Action::Copy,
    Action::Paste,
    Action::SelectAll,
    Action::Reload,
    Action::ForceReload,
    Action::ToggleDevTools,
    Action::ResetZoom,
    Action::ZoomIn,
    Action::ZoomOut,
    Action::ToggleFullscreen,
    Action::Minimize,
    Action::Maximize,
    Action::BringAllToFront,
    Action::OpenDocs,
];

impl Action {
    /// A stable id for the menu library's events.
    pub fn id(self) -> &'static str {
        match self {
            Action::About => "about",
            Action::Services => "services",
            Action::Hide => "hide",
            Action::HideOthers => "hide-others",
            Action::Unhide => "unhide",
            Action::Quit => "quit",
            Action::CloseWindow => "close-window",
            Action::Undo => "undo",
            Action::Redo => "redo",
            Action::Cut => "cut",
            Action::Copy => "copy",
            Action::Paste => "paste",
            Action::SelectAll => "select-all",
            Action::Reload => "reload",
            Action::ForceReload => "force-reload",
            Action::ToggleDevTools => "toggle-devtools",
            Action::ResetZoom => "reset-zoom",
            Action::ZoomIn => "zoom-in",
            Action::ZoomOut => "zoom-out",
            Action::ToggleFullscreen => "toggle-fullscreen",
            Action::Minimize => "minimize",
            Action::Maximize => "maximize",
            Action::BringAllToFront => "front",
            Action::OpenDocs => "open-docs",
        }
    }

    pub fn from_id(id: &str) -> Option<Action> {
        ALL.into_iter().find(|a| a.id() == id)
    }

    /// Whether the platform's own menu item does it (clipboard, undo, the macOS app menu);
    /// otherwise the app handles the event itself.
    pub fn is_native(self) -> bool {
        matches!(
            self,
            Action::About
                | Action::Services
                | Action::Hide
                | Action::HideOthers
                | Action::Unhide
                | Action::Undo
                | Action::Redo
                | Action::Cut
                | Action::Copy
                | Action::Paste
                | Action::SelectAll
                | Action::BringAllToFront
        )
    }

    /// The label, as Electron's roles spell them.
    pub fn label(self, display_name: &str, platform: Platform) -> String {
        let fixed = match self {
            Action::About => return format!("About {display_name}"),
            Action::Hide => return format!("Hide {display_name}"),
            Action::Quit if platform == Platform::MacOs => return format!("Quit {display_name}"),
            Action::OpenDocs => return format!("{display_name} documentation"),
            Action::Quit => "Quit",
            Action::Services => "Services",
            Action::HideOthers => "Hide Others",
            Action::Unhide => "Show All",
            Action::CloseWindow => "Close Window",
            Action::Undo => "Undo",
            Action::Redo => "Redo",
            Action::Cut => "Cut",
            Action::Copy => "Copy",
            Action::Paste => "Paste",
            Action::SelectAll => "Select All",
            Action::Reload => "Reload",
            Action::ForceReload => "Force Reload",
            Action::ToggleDevTools => "Toggle Developer Tools",
            Action::ResetZoom => "Actual Size",
            Action::ZoomIn => "Zoom In",
            Action::ZoomOut => "Zoom Out",
            Action::ToggleFullscreen => "Toggle Full Screen",
            Action::Minimize => "Minimize",
            Action::Maximize => "Zoom",
            Action::BringAllToFront => "Bring All to Front",
        };
        fixed.to_string()
    }

    /// The keyboard shortcut for the entries the app handles, in the menu library's syntax
    /// (`CmdOrCtrl` is Command on macOS and Control elsewhere). Native entries bring their own.
    pub fn accelerator(self, platform: Platform) -> Option<&'static str> {
        let mac = platform == Platform::MacOs;
        Some(match self {
            Action::Quit if mac => "Cmd+Q",
            Action::Quit => "Ctrl+Q",
            Action::CloseWindow => "CmdOrCtrl+W",
            Action::Reload => "CmdOrCtrl+R",
            Action::ForceReload => "CmdOrCtrl+Shift+R",
            Action::ToggleDevTools if mac => "Alt+Cmd+I",
            Action::ToggleDevTools => "Ctrl+Shift+I",
            Action::ResetZoom => "CmdOrCtrl+Digit0",
            Action::ZoomIn => "CmdOrCtrl+Equal",
            Action::ZoomOut => "CmdOrCtrl+Minus",
            Action::ToggleFullscreen if mac => "Ctrl+Cmd+F",
            Action::ToggleFullscreen => "F11",
            Action::Minimize => "CmdOrCtrl+M",
            _ => return None,
        })
    }
}

/// The menu every desktop app is expected to have, as the Electron app built it. `devtools`
/// says whether this build can open the web inspector; without it the entry is left out.
pub fn menu_template(display_name: &str, platform: Platform, devtools: bool) -> Vec<Submenu> {
    use Action::*;
    use Entry::{Item, Separator};
    let mac = platform == Platform::MacOs;
    let mut menus = Vec::new();
    let submenu = |label: &str, entries: Vec<Entry>| Submenu { label: label.to_string(), entries };

    if mac {
        menus.push(submenu(
            display_name,
            vec![
                Item(About),
                Separator,
                Item(Services),
                Separator,
                Item(Hide),
                Item(HideOthers),
                Item(Unhide),
                Separator,
                Item(Quit),
            ],
        ));
    }
    menus.push(submenu("File", vec![Item(if mac { CloseWindow } else { Quit })]));
    menus.push(submenu(
        "Edit",
        vec![Item(Undo), Item(Redo), Separator, Item(Cut), Item(Copy), Item(Paste), Item(SelectAll)],
    ));
    let mut view = vec![Item(Reload), Item(ForceReload)];
    if devtools {
        view.push(Item(ToggleDevTools));
    }
    view.extend([Separator, Item(ResetZoom), Item(ZoomIn), Item(ZoomOut), Separator, Item(ToggleFullscreen)]);
    menus.push(submenu("View", view));
    menus.push(submenu(
        "Window",
        if mac {
            vec![Item(Minimize), Item(Maximize), Item(BringAllToFront)]
        } else {
            vec![Item(Minimize), Item(CloseWindow)]
        },
    ));
    menus.push(submenu("Help", vec![Item(OpenDocs)]));
    menus
}

/// Page zoom in Chromium's steps (what Electron's zoom roles use): each step is 20 % bigger or
/// smaller, from -8 to +9 steps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Zoom {
    level: i32,
}

impl Zoom {
    const MIN: i32 = -8;
    const MAX: i32 = 9;

    pub fn apply(&mut self, action: Action) {
        match action {
            Action::ZoomIn => self.level = (self.level + 1).min(Self::MAX),
            Action::ZoomOut => self.level = (self.level - 1).max(Self::MIN),
            Action::ResetZoom => self.level = 0,
            _ => {}
        }
    }

    /// The factor for the webview, 1.0 at the start.
    pub fn factor(self) -> f64 {
        1.2f64.powi(self.level)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(menus: &[Submenu]) -> Vec<&str> {
        menus.iter().map(|m| m.label.as_str()).collect()
    }

    fn actions(menu: &Submenu) -> Vec<Action> {
        menu.entries
            .iter()
            .filter_map(|e| match e {
                Entry::Item(a) => Some(*a),
                Entry::Separator => None,
            })
            .collect()
    }

    #[test]
    fn other_platforms_get_file_edit_view_window_help() {
        let menus = menu_template("C-lite", Platform::Other, true);
        assert_eq!(labels(&menus), ["File", "Edit", "View", "Window", "Help"]);
        assert_eq!(actions(&menus[0]), [Action::Quit]);
        assert_eq!(
            actions(&menus[1]),
            [Action::Undo, Action::Redo, Action::Cut, Action::Copy, Action::Paste, Action::SelectAll]
        );
        assert_eq!(
            actions(&menus[2]),
            [
                Action::Reload,
                Action::ForceReload,
                Action::ToggleDevTools,
                Action::ResetZoom,
                Action::ZoomIn,
                Action::ZoomOut,
                Action::ToggleFullscreen
            ]
        );
        assert_eq!(actions(&menus[3]), [Action::Minimize, Action::CloseWindow]);
        assert_eq!(actions(&menus[4]), [Action::OpenDocs]);
        assert_eq!(menus[4].entries.len(), 1);
    }

    #[test]
    fn macos_puts_the_app_menu_first() {
        let menus = menu_template("C-lite", Platform::MacOs, true);
        assert_eq!(labels(&menus), ["C-lite", "File", "Edit", "View", "Window", "Help"]);
        assert_eq!(
            actions(&menus[0]),
            [Action::About, Action::Services, Action::Hide, Action::HideOthers, Action::Unhide, Action::Quit]
        );
        assert_eq!(actions(&menus[1]), [Action::CloseWindow]);
        assert_eq!(actions(&menus[4]), [Action::Minimize, Action::Maximize, Action::BringAllToFront]);
        assert_eq!(Action::Quit.label("C-lite", Platform::MacOs), "Quit C-lite");
    }

    #[test]
    fn devtools_entry_only_when_the_build_has_them() {
        let menus = menu_template("C-lite", Platform::Other, false);
        assert!(!actions(&menus[2]).contains(&Action::ToggleDevTools));
    }

    #[test]
    fn ids_round_trip_and_help_names_the_app() {
        for action in ALL {
            assert_eq!(Action::from_id(action.id()), Some(action));
        }
        assert_eq!(Action::from_id("nope"), None);
        assert_eq!(Action::OpenDocs.label("C-lite", Platform::Other), "C-lite documentation");
        assert!(DOCS_URL.starts_with("https://"));
    }

    #[test]
    fn quit_is_handled_by_the_app_so_the_server_stops() {
        assert!(!Action::Quit.is_native());
        assert!(!Action::CloseWindow.is_native());
        assert!(Action::Copy.is_native());
        // Every entry the app handles itself has a shortcut except Help.
        for action in
            ALL.into_iter().filter(|a| !a.is_native() && *a != Action::OpenDocs && *a != Action::Maximize)
        {
            assert!(action.accelerator(Platform::Other).is_some(), "{action:?}");
        }
    }

    #[test]
    fn zoom_steps_like_chromium_and_stops_at_the_ends() {
        let mut zoom = Zoom::default();
        assert_eq!(zoom.factor(), 1.0);
        zoom.apply(Action::ZoomIn);
        assert!((zoom.factor() - 1.2).abs() < 1e-9);
        for _ in 0..30 {
            zoom.apply(Action::ZoomOut);
        }
        assert!((zoom.factor() - 1.2f64.powi(-8)).abs() < 1e-9);
        zoom.apply(Action::ResetZoom);
        assert_eq!(zoom.factor(), 1.0);
    }
}
