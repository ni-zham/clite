//! The demonstration recorder on a real X server: real capture through `xcap`, the real
//! focused window, the real pointer. Not part of the normal test run (it needs a display, a
//! window manager and a few X tools); `scripts/uji-layar-x11.sh` starts a virtual one (Xvfb with
//! openbox) and runs it:
//!
//! ```sh
//! scripts/uji-layar-x11.sh
//! ```
//!
//! It drives the screen the way a user would (windows open, the background changes, the
//! pointer moves) with `xmessage`, `xsetroot` and `xdotool`, and checks which moments the
//! recorder keeps.

#![cfg(all(feature = "native", target_os = "linux"))]

use std::process::{Child, Command};
use std::time::{Duration, Instant};

use clite_computer::Size;
use clite_computer::demo::{Recorder, Sample, Why};

fn x(program: &str, args: &[&str]) -> Child {
    Command::new(program).args(args).spawn().unwrap_or_else(|e| panic!("{program}: {e}"))
}

fn run(program: &str, args: &[&str]) {
    let status = Command::new(program).args(args).status().unwrap_or_else(|e| panic!("{program}: {e}"));
    assert!(status.success(), "{program} {args:?} failed");
}

struct Windows(Vec<Child>);

/// Something done to the screen partway through.
type Step = Box<dyn FnMut(&mut Windows)>;

impl Drop for Windows {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
#[ignore = "needs an X server with a window manager: scripts/uji-layar-x11.sh"]
fn a_demonstration_on_a_real_x_screen() {
    let display = clite_computer::native().expect("a native display");
    let size = display.screen_size().unwrap();
    assert!(size.width > 0 && size.height > 0);
    run("xsetroot", &["-solid", "#2f4f4f"]);
    run("xdotool", &["mousemove", "20", "20"]);
    let mut windows = Windows(vec![x(
        "xmessage",
        &["-title", "Seller Centre", "-geometry", "420x160+80+80", "Daftar produk"],
    )]);
    std::thread::sleep(Duration::from_millis(1200));

    let mut recorder = Recorder::default();
    let mut kept = Vec::new();
    let mut pictures = 0;
    let start = Instant::now();
    let mut script: Vec<(f64, Step)> = vec![
        (
            1.5,
            Box::new(|w: &mut Windows| {
                w.0.push(x(
                    "xmessage",
                    &["-title", "Stok gudang", "-geometry", "420x160+560+380", "Jumlah: 12"],
                ))
            }),
        ),
        (3.5, Box::new(|_: &mut Windows| run("xsetroot", &["-solid", "#e8d8c8"]))),
        (5.5, Box::new(|_: &mut Windows| run("xdotool", &["mousemove", "900", "120"]))),
    ];
    while start.elapsed() < Duration::from_secs_f64(8.5) {
        let at = start.elapsed().as_secs_f64();
        for (when, action) in script.iter_mut() {
            if *when >= 0.0 && at >= *when {
                action(&mut windows);
                *when = -1.0;
            }
        }
        let (sample, frame) = Sample::take(display.as_ref(), at).expect("a look at the screen");
        if let Some(moment) = recorder.feed(&sample) {
            if moment.picture {
                let png = clite_computer::picture_of(frame.expect("a frame"), Size::new(640, 400)).unwrap();
                assert!(png.starts_with(b"\x89PNG"));
                pictures += 1;
            }
            kept.push(moment);
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let whys: Vec<Why> = kept.iter().map(|m| m.why).collect();
    let summary: Vec<String> = kept.iter().map(clite_computer::demo::moment_line).collect();
    eprintln!("{}", summary.join("\n"));
    assert_eq!(whys.first(), Some(&Why::Start), "{summary:#?}");
    assert!(
        kept.iter().any(|m| m.why == Why::Window && m.title == "Stok gudang"),
        "the new window is a moment: {summary:#?}"
    );
    assert!(whys.contains(&Why::Screen), "the background change is a moment: {summary:#?}");
    assert!(whys.contains(&Why::Pointer), "the pointer resting is a moment: {summary:#?}");
    assert_eq!(pictures, kept.len());
}

#[test]
#[ignore = "needs an X server with a window manager: scripts/uji-layar-x11.sh"]
fn a_password_prompt_on_a_real_x_screen_is_not_captured() {
    let display = clite_computer::native().expect("a native display");
    let _windows = Windows(vec![x(
        "xmessage",
        &["-title", "Authentication required", "-geometry", "420x160+200+200", "Kata sandi:"],
    )]);
    std::thread::sleep(Duration::from_millis(1200));
    let focus = display.focus().unwrap();
    assert_eq!(focus.title, "Authentication required", "the window manager focused it");
    let (sample, frame) = Sample::take(display.as_ref(), 0.0).unwrap();
    assert!(sample.signature.is_none() && frame.is_none(), "nothing of the screen was taken");
}
