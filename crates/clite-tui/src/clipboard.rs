//! Copy to the clipboard: OSC 52 (works over SSH and in most terminals), and the desktop's
//! own tool when there is one (`wl-copy`, `xclip`, `xsel`, `pbcopy`), since some terminals
//! ignore OSC 52.

use std::io::Write;
use std::process::{Command, Stdio};

use base64::Engine;

/// The OSC 52 sequence that puts `text` on the clipboard. Terminals cap its size; very long
/// texts are left to the desktop tool.
pub fn osc52(text: &str) -> Option<String> {
    const MAX: usize = 100_000;
    if text.len() > MAX {
        return None;
    }
    let data = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    Some(format!("\x1b]52;c;{data}\x07"))
}

/// The desktop clipboard commands to try, best first, for this environment.
pub fn desktop_commands(
    wayland: bool,
    x11: bool,
    macos: bool,
) -> Vec<(&'static str, &'static [&'static str])> {
    let mut out: Vec<(&'static str, &'static [&'static str])> = Vec::new();
    if macos {
        out.push(("pbcopy", &[]));
    }
    if wayland {
        out.push(("wl-copy", &[]));
    }
    if x11 {
        out.push(("xclip", &["-selection", "clipboard"]));
        out.push(("xsel", &["--clipboard", "--input"]));
    }
    out
}

fn on_path(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&path).any(|dir| dir.join(program).is_file())
}

/// Hand `text` to the first desktop clipboard tool found. Returns its name. The tool runs in
/// the background (wl-copy and xclip keep running to serve the selection).
pub fn copy_desktop(text: &str) -> Option<&'static str> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let x11 = std::env::var_os("DISPLAY").is_some();
    let macos = cfg!(target_os = "macos");
    for (program, args) in desktop_commands(wayland, x11, macos) {
        if !on_path(program) {
            continue;
        }
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else { continue };
        if let Some(mut stdin) = child.stdin.take()
            && stdin.write_all(text.as_bytes()).is_err()
        {
            let _ = child.kill();
            continue;
        }
        // Reap it whenever it exits, without waiting here.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Some(program);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_encodes() {
        assert_eq!(osc52("hi").unwrap(), "\x1b]52;c;aGk=\x07");
        assert!(osc52(&"x".repeat(200_000)).is_none());
    }

    #[test]
    fn commands_follow_the_environment() {
        assert!(desktop_commands(false, false, false).is_empty());
        assert_eq!(desktop_commands(true, true, false)[0].0, "wl-copy");
        assert_eq!(desktop_commands(false, true, false)[0].0, "xclip");
    }
}
