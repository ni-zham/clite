//! The RelayDesk tools C-lite knows, and what the approval gate makes of each.
//!
//! The names and argument shapes follow the gateway's `tools/list` (RelayDesk `v0.1.0-preview.3`).
//! They are written here, not read from the gateway, because the connection is opened only when
//! the first `relaydesk_*` tool is called, after the session's tools were built. A tool the
//! gateway offers that is not in this table is reached through `relaydesk_call` and is always
//! asked about (fail closed), until it is added here.

use serde_json::{Map, Value, json};

/// How the gate treats one RelayDesk tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Lists the PCs; no lease, nothing asked.
    List,
    /// Reads from a PC under a held lease; nothing asked, allowed in plan mode.
    Read,
    /// Takes over a PC: asked once per takeover (a "session" answer covers later ones).
    Acquire,
    /// Gives a PC back; never asked.
    Release,
    /// A click, a keystroke, typed text, a scroll or a move: runs once the takeover was approved.
    Input,
    /// Opens a URL in the PC's browser: runs once the takeover was approved.
    Browser,
    /// A shell command as the connector's user: read like a terminal command.
    Exec,
    /// A shell command as root: asked every time, auto mode too, never remembered.
    Root,
    /// Writes a file: a new file runs; overwriting, or C-lite's own settings, is asked every time.
    FileWrite,
}

impl Class {
    /// Whether it changes nothing on the PC (the gate's read-only tools).
    pub fn reads(self) -> bool {
        matches!(self, Class::List | Class::Read | Class::Release)
    }

    /// Whether it works on one PC and needs this session's lease on it.
    pub fn needs_lease(self) -> bool {
        !matches!(self, Class::List | Class::Acquire | Class::Release)
    }
}

/// One tool of the gateway, as the model sees it.
#[derive(Debug, Clone)]
pub struct Known {
    /// The gateway's own name (`desktop_click`).
    pub remote: &'static str,
    pub class: Class,
    pub description: &'static str,
    /// Extra arguments besides `device_id` (and `frame_id` for input).
    pub props: &'static [(&'static str, &'static str)],
    pub required: &'static [&'static str],
}

impl Known {
    /// The name the model calls it by: `relaydesk_<remote>`.
    pub fn name(&self) -> String {
        format!("relaydesk_{}", self.remote)
    }

    /// The JSON schema of its arguments, as the gateway checks them (no unknown keys).
    pub fn schema(&self) -> Value {
        let mut props = Map::new();
        if self.class != Class::List {
            props.insert(
                "device_id".into(),
                json!({"type": "string", "description": "The PC's id, from relaydesk_devices_list"}),
            );
        }
        for (key, kind) in self.props {
            props.insert((*key).into(), json!({"type": kind}));
        }
        if self.class == Class::Input {
            props.insert(
                "frame_id".into(),
                json!({"type": "string", "description": "The frame_id of the screenshot this input is based on; left out, the last screenshot's is used"}),
            );
        }
        let mut required: Vec<&str> = Vec::new();
        if self.class != Class::List {
            required.push("device_id");
        }
        required.extend(self.required.iter().copied());
        json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
    }
}

const COMMAND: &[(&str, &str)] = &[("command", "string"), ("cwd", "string"), ("timeout_seconds", "integer")];

/// Every RelayDesk tool C-lite knows.
pub const KNOWN: &[Known] = &[
    Known {
        remote: "devices_list",
        class: Class::List,
        description: "List the PCs this agent may reach through RelayDesk (another machine, not this one: \
                      for this machine's own screen use the computer tool). A PC last seen more than 10 \
                      seconds ago is offline.",
        props: &[],
        required: &[],
    },
    Known {
        remote: "session_acquire",
        class: Class::Acquire,
        description: "Take over a PC before anything else on it. The user is asked once per takeover. The \
                      lease lasts five minutes and each action renews it; release it when the task is done.",
        props: &[],
        required: &[],
    },
    Known {
        remote: "session_release",
        class: Class::Release,
        description: "Give a PC back and cancel what is still pending on it.",
        props: &[],
        required: &[],
    },
    Known {
        remote: "system_info",
        class: Class::Read,
        description: "The PC's OS, user, desktop session and what its backend can do.",
        props: &[],
        required: &[],
    },
    Known {
        remote: "desktop_screenshot",
        class: Class::Read,
        description: "A picture of the PC's screen (you see it), with its frame_id and origin. Take one before \
                      each input and another after it: never assume a click worked.",
        props: &[],
        required: &[],
    },
    Known {
        remote: "desktop_click",
        class: Class::Input,
        description: "Click at absolute desktop coordinates. button: left, right or middle; count: 1 or 2.",
        props: &[("x", "integer"), ("y", "integer"), ("button", "string"), ("count", "integer")],
        required: &["x", "y"],
    },
    Known {
        remote: "desktop_move",
        class: Class::Input,
        description: "Move the mouse to absolute desktop coordinates.",
        props: &[("x", "integer"), ("y", "integer")],
        required: &["x", "y"],
    },
    Known {
        remote: "desktop_scroll",
        class: Class::Input,
        description: "Scroll by signed wheel steps; positive is up.",
        props: &[("steps", "integer")],
        required: &["steps"],
    },
    Known {
        remote: "desktop_type",
        class: Class::Input,
        description: "Type literal text where the focus is.",
        props: &[("text", "string")],
        required: &["text"],
    },
    Known {
        remote: "desktop_key",
        class: Class::Input,
        description: "Press a key or chord, e.g. enter, ctrl+l, ctrl+shift+p, alt+tab, win+r.",
        props: &[("key", "string")],
        required: &["key"],
    },
    Known {
        remote: "browser_open",
        class: Class::Browser,
        description: "Open an http or https URL in the PC's default browser.",
        props: &[("url", "string")],
        required: &["url"],
    },
    Known {
        remote: "system_exec",
        class: Class::Exec,
        description: "Run a shell command on the PC as the connector's user (no terminal, output capped). \
                      timeout_seconds: 1 to 300. Commands that destroy data or touch C-lite's own settings \
                      are asked about every time.",
        props: COMMAND,
        required: &["command"],
    },
    Known {
        remote: "system_exec_root",
        class: Class::Root,
        description: "Run a shell command on the PC as root (passwordless sudo, only when the person at the PC \
                      enabled it). Asked about every time.",
        props: COMMAND,
        required: &["command"],
    },
    Known {
        remote: "files_read",
        class: Class::Read,
        description: "Read a file on the PC (at most 4 MiB), as base64.",
        props: &[("path", "string")],
        required: &["path"],
    },
    Known {
        remote: "files_write",
        class: Class::FileWrite,
        description: "Write a file on the PC from base64 (at most 4 MiB). overwrite: true replaces an existing \
                      file, and is asked about every time.",
        props: &[("path", "string"), ("base64", "string"), ("overwrite", "boolean")],
        required: &["path", "base64"],
    },
    Known {
        remote: "files_list",
        class: Class::Read,
        description: "List a folder on the PC (at most 2000 entries).",
        props: &[("path", "string")],
        required: &["path"],
    },
];

/// The known tool with the gateway name `remote`.
pub fn known(remote: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|k| k.remote == remote)
}
