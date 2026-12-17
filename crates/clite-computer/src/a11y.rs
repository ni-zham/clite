//! Whether the focused field is a password field, asked of the platform's accessibility
//! interface: AT-SPI on Linux, UI Automation on Windows, the AX API on macOS.
//!
//! The answer fills [`crate::Focus::secure`]. `None` means the platform could not tell (no
//! accessibility bus, no permission, nothing focused, too slow); the window-title check in
//! [`crate::Focus::password_reason`] still applies then.
//!
//! The AT-SPI search is written against [`AccessibleTree`], so it runs in the tests on a tree
//! in memory; only the bus calls are platform code.

/// How long the platform may take to answer before the probe gives up.
pub const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(400);

/// Nodes the search visits at most: a busy browser window has thousands.
pub const MAX_NODES: usize = 4000;

/// AT-SPI role of a password entry (`ATSPI_ROLE_PASSWORD_TEXT`).
pub const ROLE_PASSWORD_TEXT: u32 = 40;

/// AT-SPI state bits (`AtspiStateType`), as `GetState` returns them in its first word.
pub mod state {
    pub const ACTIVE: u64 = 1 << 1;
    pub const FOCUSED: u64 = 1 << 12;
    pub const SHOWING: u64 = 1 << 25;
    pub const MANAGES_DESCENDANTS: u64 = 1 << 31;
}

/// An accessibility tree as AT-SPI exposes it: a root, whose children are applications, whose
/// children are their windows.
pub trait AccessibleTree {
    type Node: Clone;
    fn root(&self) -> Self::Node;
    fn children(&self, node: &Self::Node) -> Vec<Self::Node>;
    /// The state bits of the node (bit n = `AtspiStateType` n).
    fn states(&self, node: &Self::Node) -> u64;
    fn role(&self, node: &Self::Node) -> u32;
}

/// The focused node inside the active windows, visiting at most `budget` nodes.
///
/// Only windows with the ACTIVE state are searched, and inside them only nodes that are
/// SHOWING; a node that manages its descendants (a long list or table) is not descended into,
/// as its children are made on demand and can be endless.
pub fn find_focused<T: AccessibleTree>(tree: &T, budget: usize) -> Option<T::Node> {
    let mut visited = 0usize;
    for app in tree.children(&tree.root()) {
        for window in tree.children(&app) {
            visited += 1;
            if visited > budget {
                return None;
            }
            if tree.states(&window) & state::ACTIVE == 0 {
                continue;
            }
            let mut stack = vec![window];
            while let Some(node) = stack.pop() {
                let states = tree.states(&node);
                if states & state::FOCUSED != 0 {
                    return Some(node);
                }
                if states & state::MANAGES_DESCENDANTS != 0 {
                    continue;
                }
                for child in tree.children(&node).into_iter().rev() {
                    visited += 1;
                    if visited > budget {
                        return None;
                    }
                    if tree.states(&child) & state::SHOWING != 0 {
                        stack.push(child);
                    }
                }
            }
        }
    }
    None
}

/// `Some(true)` when the focused node is a password entry, `Some(false)` when it is anything
/// else, `None` when nothing focused was found.
pub fn focused_is_password<T: AccessibleTree>(tree: &T, budget: usize) -> Option<bool> {
    find_focused(tree, budget).map(|node| tree.role(&node) == ROLE_PASSWORD_TEXT)
}

/// Run `probe` on a thread of its own and wait at most [`PROBE_TIMEOUT`]: a hung
/// accessibility service must not hold up the computer tool.
#[cfg(feature = "native")]
fn with_timeout(probe: impl FnOnce() -> Option<bool> + Send + 'static) -> Option<bool> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("clite-a11y-probe".into())
        .spawn(move || {
            let _ = tx.send(probe());
        })
        .ok()?;
    rx.recv_timeout(PROBE_TIMEOUT).ok().flatten()
}

/// Ask the platform whether the focused field is a password field.
#[cfg(feature = "native")]
pub(crate) fn focused_password_field() -> Option<bool> {
    #[cfg(target_os = "linux")]
    return with_timeout(atspi::probe);
    #[cfg(windows)]
    return with_timeout(uia::probe);
    #[cfg(target_os = "macos")]
    return with_timeout(ax::probe);
    #[allow(unreachable_code)]
    None
}

/// AT-SPI over D-Bus: the accessibility bus's address comes from the session bus, then the
/// registry's root lists the applications.
#[cfg(all(feature = "native", target_os = "linux"))]
pub(crate) mod atspi {
    use super::{AccessibleTree, MAX_NODES, focused_is_password};
    use zbus::OwnedObjectPath;

    const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";

    pub struct AtspiTree {
        bus: zbus::Connection,
    }

    /// A node: the bus name of its application and its object path.
    pub type Node = (String, OwnedObjectPath);

    impl AtspiTree {
        pub fn connect() -> zbus::Result<Self> {
            zbus::block_on(async {
                let session = zbus::Connection::session().await?;
                let reply = session
                    .call_method(
                        Some("org.a11y.Bus"),
                        "/org/a11y/bus",
                        Some("org.a11y.Bus"),
                        "GetAddress",
                        &(),
                    )
                    .await?;
                let address: String = reply.body().deserialize()?;
                let bus = zbus::connection::Builder::address(address.as_str()).build().await?;
                Ok(AtspiTree { bus })
            })
        }

        /// Call a method of the node's Accessible interface and read its reply with `read`.
        fn call<R>(
            &self,
            node: &Node,
            method: &str,
            read: impl FnOnce(&zbus::message::Body) -> Option<R>,
        ) -> Option<R> {
            zbus::block_on(async {
                let reply = self
                    .bus
                    .call_method(Some(node.0.as_str()), node.1.as_str(), Some(ACCESSIBLE), method, &())
                    .await
                    .ok()?;
                read(&reply.body())
            })
        }
    }

    impl AccessibleTree for AtspiTree {
        type Node = Node;

        fn root(&self) -> Node {
            let path = OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root").expect("a valid path");
            ("org.a11y.atspi.Registry".to_string(), path)
        }

        fn children(&self, node: &Node) -> Vec<Node> {
            self.call(node, "GetChildren", |b| b.deserialize::<Vec<(String, OwnedObjectPath)>>().ok())
                .unwrap_or_default()
        }

        fn states(&self, node: &Node) -> u64 {
            let words = self.call(node, "GetState", |b| b.deserialize::<Vec<u32>>().ok()).unwrap_or_default();
            let low = u64::from(words.first().copied().unwrap_or(0));
            let high = u64::from(words.get(1).copied().unwrap_or(0));
            low | (high << 32)
        }

        fn role(&self, node: &Node) -> u32 {
            self.call(node, "GetRole", |b| b.deserialize::<u32>().ok()).unwrap_or(0)
        }
    }

    pub fn probe() -> Option<bool> {
        let tree = AtspiTree::connect().ok()?;
        focused_is_password(&tree, MAX_NODES)
    }
}

/// UI Automation: the focused element says itself whether it is a password field.
#[cfg(all(feature = "native", windows))]
pub(crate) mod uia {
    use win_a11y::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use win_a11y::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

    pub fn probe() -> Option<bool> {
        // SAFETY: COM is set up and torn down on this thread, which owns every pointer used.
        unsafe {
            let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let answer = (|| {
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
                let element = automation.GetFocusedElement().ok()?;
                Some(element.CurrentIsPassword().ok()?.as_bool())
            })();
            if initialized {
                CoUninitialize();
            }
            answer
        }
    }
}

/// The AX API: the focused element of the system, and its subrole `AXSecureTextField`.
/// Needs the Accessibility permission; without it the answer is `None`.
#[cfg(all(feature = "native", target_os = "macos"))]
pub(crate) mod ax {
    use std::ffi::{c_char, c_void};

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    const UTF8: u32 = 0x0800_0100;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateSystemWide() -> CFTypeRef;
        fn AXUIElementCopyAttributeValue(
            element: CFTypeRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(alloc: *const c_void, text: *const c_char, encoding: u32)
        -> CFStringRef;
        fn CFEqual(a: CFTypeRef, b: CFTypeRef) -> u8;
        fn CFRelease(cf: CFTypeRef);
    }

    /// A Core Foundation object released when dropped.
    struct Owned(CFTypeRef);

    impl Drop for Owned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: created or copied by a Create/Copy call, so this side owns one reference.
                unsafe { CFRelease(self.0) }
            }
        }
    }

    fn string(text: &std::ffi::CStr) -> Owned {
        // SAFETY: a valid NUL-terminated string; the result is owned.
        Owned(unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8) })
    }

    fn attribute(element: &Owned, name: &std::ffi::CStr) -> Option<Owned> {
        let name = string(name);
        let mut value: CFTypeRef = std::ptr::null();
        // SAFETY: element and name are live objects; on success value is owned by the caller.
        let status = unsafe { AXUIElementCopyAttributeValue(element.0, name.0, &mut value) };
        (status == 0 && !value.is_null()).then_some(Owned(value))
    }

    pub fn probe() -> Option<bool> {
        // SAFETY: plain C calls without arguments.
        if unsafe { AXIsProcessTrusted() } == 0 {
            return None;
        }
        let system = Owned(unsafe { AXUIElementCreateSystemWide() });
        let focused = attribute(&system, c"AXFocusedUIElement")?;
        let Some(subrole) = attribute(&focused, c"AXSubrole") else { return Some(false) };
        let secure = string(c"AXSecureTextField");
        // SAFETY: both are live CF objects.
        Some(unsafe { CFEqual(subrole.0, secure.0) } != 0)
    }
}
