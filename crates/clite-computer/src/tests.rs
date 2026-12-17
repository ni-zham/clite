use super::*;

#[test]
fn fit_keeps_the_shape_and_never_enlarges() {
    let s = Scale::fit(Size::new(2560, 1440), Size::new(1280, 800));
    assert_eq!(s.image, Size::new(1280, 720));
    assert!(s.scaled());
    let s = Scale::fit(Size::new(1920, 1200), Size::new(1280, 800));
    assert_eq!(s.image, Size::new(1280, 800));
    let s = Scale::fit(Size::new(1024, 768), Size::new(1280, 800));
    assert_eq!(s.image, Size::new(1024, 768));
    assert!(!s.scaled());
    let s = Scale::fit(Size::new(3000, 2000), Size::new(0, 0));
    assert_eq!(s.image, Size::new(3000, 2000), "zero means no limit");
    let s = Scale::fit(Size::new(1000, 3000), Size::new(1280, 800));
    assert_eq!(s.image, Size::new(267, 800), "a tall screen is limited by its height");
}

#[test]
fn picture_coordinates_map_back_to_the_screen() {
    let s = Scale::fit(Size::new(2560, 1440), Size::new(1280, 800));
    assert_eq!(s.to_screen(Point::new(0, 0)).unwrap(), Point::new(1, 1));
    assert_eq!(s.to_screen(Point::new(640, 360)).unwrap(), Point::new(1281, 721));
    assert_eq!(s.to_screen(Point::new(1279, 719)).unwrap(), Point::new(2559, 1439));
    assert_eq!(s.to_image(Point::new(1281, 721)), Point::new(640, 360));
    assert_eq!(s.to_image(Point::new(9999, -5)), Point::new(1279, 0));
    for p in [Point::new(-1, 0), Point::new(0, -1), Point::new(1280, 0), Point::new(0, 720)] {
        let err = s.to_screen(p).unwrap_err();
        assert!(err.to_string().contains("outside the screen"), "{err}");
    }
    let same = Scale::fit(Size::new(800, 600), Size::new(1280, 800));
    assert_eq!(same.to_screen(Point::new(799, 599)).unwrap(), Point::new(799, 599));
}

#[test]
fn screenshots_are_png_at_the_picture_size() {
    let display = MockDisplay::new(1600, 1000);
    let shot = screenshot(&display, Size::new(800, 800)).unwrap();
    assert_eq!(shot.scale.image, Size::new(800, 500));
    assert_eq!(&shot.png[..8], b"\x89PNG\r\n\x1a\n");
    let decoded = image::load_from_memory(&shot.png).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (800, 500));

    // HiDPI: the frame has twice the pixels of the input space; the picture follows the input.
    let hidpi = MockDisplay::new(640, 400).with_frame(1280, 800);
    let shot = screenshot(&hidpi, Size::new(1280, 800)).unwrap();
    assert_eq!(shot.scale.image, Size::new(640, 400));
    let decoded = image::load_from_memory(&shot.png).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (640, 400));
}

#[test]
fn a_broken_frame_is_an_error_not_a_panic() {
    let err =
        picture::encode_png(Frame { width: 4, height: 4, rgba: vec![0; 10] }, Size::new(4, 4)).unwrap_err();
    assert!(matches!(err, ComputerError::Capture(_)), "{err}");
}

#[test]
fn the_mock_records_inputs_and_moves_its_pointer() {
    let display = MockDisplay::new(100, 100);
    for input in drag_inputs(Point::new(10, 10), Point::new(50, 30)) {
        display.input(&input).unwrap();
    }
    assert_eq!(display.cursor_position().unwrap(), Point::new(50, 30));
    let inputs = display.inputs();
    assert_eq!(inputs.first(), Some(&Input::MoveTo(Point::new(10, 10))));
    assert_eq!(inputs[1], Input::ButtonDown(Button::Left));
    assert_eq!(inputs.last(), Some(&Input::ButtonUp(Button::Left)));
    display.fail_inputs(Some("no seat"));
    assert!(display.input(&Input::Text("x".into())).is_err());
}

#[test]
fn key_combos() {
    let combo = parse_combo("ctrl+shift+t").unwrap();
    assert_eq!(combo.0, vec![Key::Named(NamedKey::Control), Key::Named(NamedKey::Shift), Key::Char('t')]);
    assert!(combo.is_shortcut());
    assert_eq!(combo.to_string(), "ctrl+shift+t");
    assert_eq!(parse_combo("Return").unwrap().0, vec![Key::Named(NamedKey::Enter)]);
    assert_eq!(parse_combo("BackSpace").unwrap().0, vec![Key::Named(NamedKey::Backspace)]);
    assert_eq!(parse_combo("Page_Down").unwrap().0, vec![Key::Named(NamedKey::PageDown)]);
    assert_eq!(parse_combo("alt+F4").unwrap().0, vec![Key::Named(NamedKey::Alt), Key::Named(NamedKey::F(4))]);
    assert_eq!(
        parse_combo("cmd+space").unwrap().0,
        vec![Key::Named(NamedKey::Meta), Key::Named(NamedKey::Space)]
    );
    assert_eq!(parse_combo("ctrl++").unwrap().0, vec![Key::Named(NamedKey::Control), Key::Char('+')]);
    assert_eq!(parse_combo("ctrl+plus").unwrap().0, vec![Key::Named(NamedKey::Control), Key::Char('+')]);
    assert_eq!(parse_combo("+").unwrap().0, vec![Key::Char('+')]);
    assert!(!parse_combo("shift+a").unwrap().is_shortcut());
    for bad in ["", "ctrl+banana", "F13", "a+b", "ctrl+alt+shift+super+meta+x", "ctrl+ +x"] {
        assert!(parse_combo(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn password_prompts_are_recognised() {
    let focus =
        |app: &str, title: &str, secure: Option<bool>| Focus { app: app.into(), title: title.into(), secure };
    assert!(focus("", "", Some(true)).password_reason().is_some());
    assert!(focus("pinentry-gnome3", "", None).password_reason().is_some());
    assert!(focus("gcr-prompter", "Unlock Keyring", None).password_reason().is_some());
    assert!(
        focus("polkit-gnome-authentication-agent-1", "Authentication Required", None)
            .password_reason()
            .is_some()
    );
    assert!(focus("firefox", "Enter your Password - Mozilla Firefox", None).password_reason().is_some());
    assert!(focus("gedit", "notes.txt", None).password_reason().is_none());
    assert!(focus("", "", None).password_reason().is_none());
    assert!(focus("", "", Some(false)).password_reason().is_none());
}

#[test]
fn input_descriptions_never_repeat_typed_text() {
    let text = Input::Text("fake-secret-not-real".into()).describe();
    assert!(!text.contains("fake-secret"), "{text}");
    assert_eq!(Input::Click { button: Button::Left, count: 2 }.describe(), "left click x2");
}

#[test]
fn without_the_feature_there_is_no_native_backend() {
    if !native_compiled() {
        let err = native().err().expect("no backend in a default build");
        assert!(err.to_string().contains("computer"), "{err}");
    }
}

/// The native backend against a real X server. Ignored and only built with a backend feature:
/// run it under a virtual display, never on a desktop in use:
/// `xvfb-run -s "-screen 0 1280x800x24" cargo test -p clite-computer --features x11 -- --ignored`
#[cfg(feature = "native")]
#[test]
#[ignore = "needs a (virtual) display; moves its pointer"]
fn native_backend_on_a_virtual_display() {
    let display = native().expect("a display");
    let size = display.screen_size().unwrap();
    assert!(size.width > 0 && size.height > 0);
    let shot = screenshot(display.as_ref(), Size::new(640, 640)).unwrap();
    assert_eq!(&shot.png[..4], b"\x89PNG");
    assert!(shot.scale.image.width <= 640 && shot.scale.image.height <= 640);
    let target = Point::new(size.width as i32 / 3, size.height as i32 / 4);
    display.input(&Input::MoveTo(target)).unwrap();
    // Not compared with `target`: some virtual servers keep their pointer still under XTest.
    let _ = display.cursor_position().unwrap();
    for _ in 0..10 {
        let _ = screenshot(display.as_ref(), Size::new(320, 320)).unwrap();
    }
    display.input(&Input::Click { button: Button::Left, count: 2 }).unwrap();
    display.input(&Input::Keys(parse_combo("shift+a").unwrap())).unwrap();
    display.input(&Input::Text("ok".into())).unwrap();
    display.input(&Input::Scroll { direction: ScrollDirection::Down, amount: 2 }).unwrap();
    let _ = display.focus().unwrap();
}

// ── the focused field, through the accessibility tree ────────────────────────────────────

mod a11y_tree {
    use crate::a11y::{
        AccessibleTree, MAX_NODES, ROLE_PASSWORD_TEXT, find_focused, focused_is_password, state,
    };
    use crate::{Display, Focus, MockDisplay};

    /// A tree in memory: node 0 is the root; each node has children, states and a role.
    #[derive(Default)]
    struct Tree {
        nodes: Vec<(Vec<usize>, u64, u32)>,
    }

    const ENTRY: u32 = 61; // ATSPI_ROLE_TEXT
    const SHOWN: u64 = state::SHOWING;

    impl Tree {
        fn add(&mut self, parent: Option<usize>, states: u64, role: u32) -> usize {
            self.nodes.push((Vec::new(), states, role));
            let id = self.nodes.len() - 1;
            if let Some(p) = parent {
                self.nodes[p].0.push(id);
            }
            id
        }
    }

    impl AccessibleTree for Tree {
        type Node = usize;
        fn root(&self) -> usize {
            0
        }
        fn children(&self, node: &usize) -> Vec<usize> {
            self.nodes[*node].0.clone()
        }
        fn states(&self, node: &usize) -> u64 {
            self.nodes[*node].1
        }
        fn role(&self, node: &usize) -> u32 {
            self.nodes[*node].2
        }
    }

    /// A desktop with a background app (its own focused entry, in an inactive window) and a
    /// browser whose active window holds a form.
    fn desktop(field_role: u32) -> (Tree, usize) {
        let mut t = Tree::default();
        let root = t.add(None, 0, 0);
        let editor = t.add(Some(root), 0, 0);
        let editor_window = t.add(Some(editor), SHOWN, 23);
        t.add(Some(editor_window), SHOWN | state::FOCUSED, ENTRY);
        let browser = t.add(Some(root), 0, 0);
        let window = t.add(Some(browser), SHOWN | state::ACTIVE, 23);
        let page = t.add(Some(window), SHOWN, 39);
        // A long list that makes its children on demand: never walked.
        let list = t.add(Some(page), SHOWN | state::MANAGES_DESCENDANTS, 31);
        t.add(Some(list), SHOWN | state::FOCUSED, ENTRY);
        // A hidden panel is skipped too.
        let hidden = t.add(Some(page), 0, 39);
        t.add(Some(hidden), state::FOCUSED, ENTRY);
        let form = t.add(Some(page), SHOWN, 39);
        t.add(Some(form), SHOWN, ENTRY);
        let field = t.add(Some(form), SHOWN | state::FOCUSED, field_role);
        (t, field)
    }

    #[test]
    fn the_focused_field_of_the_active_window_is_found() {
        let (tree, field) = desktop(ROLE_PASSWORD_TEXT);
        assert_eq!(find_focused(&tree, MAX_NODES), Some(field));
        assert_eq!(focused_is_password(&tree, MAX_NODES), Some(true));
        let (tree, _) = desktop(ENTRY);
        assert_eq!(focused_is_password(&tree, MAX_NODES), Some(false));
    }

    #[test]
    fn nothing_focused_or_too_big_a_tree_means_unknown() {
        let mut empty = Tree::default();
        let root = empty.add(None, 0, 0);
        let app = empty.add(Some(root), 0, 0);
        empty.add(Some(app), SHOWN | state::ACTIVE, 23);
        assert_eq!(focused_is_password(&empty, MAX_NODES), None);
        let (tree, _) = desktop(ROLE_PASSWORD_TEXT);
        assert_eq!(focused_is_password(&tree, 4), None, "the budget ran out before the field");
    }

    #[test]
    fn the_platform_answer_outranks_an_innocent_title() {
        // What the native backend reports when AT-SPI finds a password entry in a window whose
        // title says nothing; the computer tool refuses to type there (see clite-tools).
        let display = MockDisplay::new(100, 100);
        display.set_focus(Focus { app: "firefox".into(), title: "Sign in".into(), secure: Some(true) });
        let reason = display.focus().unwrap().password_reason().unwrap();
        assert!(reason.contains("password field"), "{reason}");
        // Unknown falls back to the title check, which still catches a prompt by its name.
        display.set_focus(Focus { app: "".into(), title: "Enter passphrase".into(), secure: None });
        assert!(display.focus().unwrap().password_reason().is_some());
        // A plain field the platform vouched for, in a plain window, is fine.
        display.set_focus(Focus { app: "gedit".into(), title: "notes.txt".into(), secure: Some(false) });
        assert!(display.focus().unwrap().password_reason().is_none());
    }

    /// Needs a session with the accessibility bus running (GNOME, KDE, or `at-spi-bus-launcher`
    /// under Xvfb). Focus a password field, then:
    /// `cargo test -p clite-computer --features x11 -- --ignored real_atspi`.
    #[cfg(all(feature = "native", target_os = "linux"))]
    #[test]
    #[ignore = "needs a desktop session with AT-SPI"]
    fn real_atspi_answers_within_the_timeout() {
        let started = std::time::Instant::now();
        let answer = crate::a11y::atspi::probe();
        eprintln!("AT-SPI says the focused field is a password field: {answer:?}");
        assert!(answer.is_some(), "no answer from AT-SPI: is the accessibility bus running?");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
