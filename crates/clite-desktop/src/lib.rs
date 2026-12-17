//! The desktop app's logic, kept apart from the window so it can be tested without a webview
//! (port of `apps/desktop/src/backend-process.ts` and `window-policy.ts`; Electron itself is
//! not ported).
//!
//! The app is a thin shell: it starts `clite-rust serve` on a free loopback port with a fresh
//! token and shows that server's dashboard. There is no second UI here, so whatever the
//! dashboard gains, the app gains.

pub mod backend;
pub mod icon;
pub mod menu;
pub mod policy;

/// The product name, spelled once for the app (window title, error page).
pub const DISPLAY_NAME: &str = "C-lite";
