//! What the target machine is, read before anything is planned: its OS and architecture,
//! whether it has a desktop session, how RelayDesk could be installed there, and whether it
//! already is (and paired).
//!
//! The probe changes nothing. Each script starts with a `# clite-relaydesk:<step>` line, which
//! names the step in logs and lets the tests' stand-in machine answer it.

/// The probe for a POSIX machine (`sh`).
pub const POSIX_PROBE: &str = r#"# clite-relaydesk:probe
echo "os=$(uname -s 2>/dev/null)"
echo "arch=$(uname -m 2>/dev/null)"
echo "home=$HOME"
echo "user=$(id -un 2>/dev/null)"
echo "hostname=$(hostname 2>/dev/null || uname -n 2>/dev/null)"
if [ -r /etc/os-release ]; then . /etc/os-release; echo "distro=${ID:-}"; echo "distro_like=${ID_LIKE:-}"; fi
command -v apt-get >/dev/null 2>&1 && echo "apt=yes"
command -v systemd-run >/dev/null 2>&1 && echo "systemd_run=yes"
if command -v sudo >/dev/null 2>&1 && sudo -n true >/dev/null 2>&1; then echo "sudo=yes"; fi
cfg="${XDG_CONFIG_HOME:-$HOME/.config}"
echo "config_dir=$cfg"
for b in /usr/bin/relaydesk "$HOME/.local/bin/relaydesk"; do
  if [ -x "$b" ]; then echo "binary=$b"; (sha256sum "$b" 2>/dev/null || shasum -a 256 "$b" 2>/dev/null) | sed -n 's/^\([0-9a-f]\{64\}\).*/binary_sha256=\1/p'; break; fi
done
c="$cfg/relaydesk/connector.json"
if [ -f "$c" ]; then echo "paired_id=$(sed -n 's/.*"id"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$c" | head -n 1)"; fi
a="$cfg/autostart/relaydesk.desktop"
if [ -f "$a" ]; then echo "autostart=yes"; fi
if command -v loginctl >/dev/null 2>&1; then
  me=$(id -un 2>/dev/null)
  for s in $(loginctl list-sessions --no-legend 2>/dev/null | awk -v u="$me" '$3==u {print $1}'); do
    echo "session=$(loginctl show-session "$s" -p Type --value 2>/dev/null),$(loginctl show-session "$s" -p Desktop --value 2>/dev/null),$(loginctl show-session "$s" -p Active --value 2>/dev/null)"
  done
fi
if [ "$(systemctl get-default 2>/dev/null)" = "graphical.target" ]; then echo "graphical_target=yes"; fi
for x in Xorg Xwayland gnome-shell plasmashell xfce4-session startplasma-x11 cinnamon-session mate-session; do
  if command -v "$x" >/dev/null 2>&1; then echo "desktop_program=$x"; fi
done
if [ -e /usr/lib/xorg/Xorg ]; then echo "desktop_program=Xorg"; fi
if pgrep -u "$(id -u)" -f 'relaydesk connector' >/dev/null 2>&1; then echo "running=yes"; fi
"#;

/// The probe for a Windows machine (PowerShell).
pub const WINDOWS_PROBE: &str = r#"# clite-relaydesk:probe
"os=windows"
$arch=$env:PROCESSOR_ARCHITEW6432; if(-not $arch){$arch=$env:PROCESSOR_ARCHITECTURE}; "arch=$arch"
"home=$env:USERPROFILE"
"local_app_data=$env:LOCALAPPDATA"
"app_data=$env:APPDATA"
"startup=$([Environment]::GetFolderPath('Startup'))"
"user=$([Security.Principal.WindowsIdentity]::GetCurrent().Name)"
"hostname=$env:COMPUTERNAME"
$cv=Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion' -ErrorAction SilentlyContinue
"installation=$($cv.InstallationType)"
"caption=$($cv.ProductName)"
try{"console_user=$((Get-CimInstance Win32_ComputerSystem -ErrorAction Stop).UserName)"}catch{}
$b=Join-Path $env:LOCALAPPDATA 'RelayDesk\relaydesk.exe'
if(Test-Path -LiteralPath $b){"binary=$b";"binary_sha256=$((Get-FileHash -Algorithm SHA256 -LiteralPath $b).Hash.ToLower())"}
$c=Join-Path $env:APPDATA 'relaydesk\connector.json'
if(Test-Path -LiteralPath $c){try{"paired_id=$((Get-Content -Raw -LiteralPath $c | ConvertFrom-Json).id)"}catch{"paired_id="}}
if(Test-Path -LiteralPath (Join-Path ([Environment]::GetFolderPath('Startup')) 'RelayDesk.lnk')){"autostart=yes"}
if(Get-Process -Name relaydesk -ErrorAction SilentlyContinue){"running=yes"}
"#;

/// What kind of machine it is, for RelayDesk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Windows,
    MacOs,
    Other,
}

/// Whether the machine has a desktop a connector can run in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Desktop {
    /// A graphical session of this user is open now (`x11`, `wayland`, or `windows`).
    Open { kind: String, gnome: bool },
    /// A desktop is installed but this user has no session open: the connector starts at the
    /// next login.
    NotLoggedIn,
    /// No desktop at all (a server, a VM without a GUI, Windows Server Core).
    Headless,
}

/// The probe's findings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub os: Os,
    pub arch: String,
    pub home: String,
    pub user: String,
    pub hostname: String,
    pub distro: String,
    pub apt: bool,
    pub sudo_without_password: bool,
    pub systemd_run: bool,
    pub config_dir: String,
    /// Windows: `%LOCALAPPDATA%`, `%APPDATA%` and the Startup folder.
    pub local_app_data: String,
    pub app_data: String,
    pub startup: String,
    /// An installed `relaydesk`, and its SHA-256.
    pub binary: String,
    pub binary_sha256: String,
    /// The device id of an existing pairing (from the connector's config, never its token).
    pub paired_id: Option<String>,
    pub autostart: bool,
    pub running: bool,
    pub desktop: Desktop,
    /// Windows' product name or the Linux distro, for the report.
    pub caption: String,
}

impl Facts {
    /// x86-64, the only architecture RelayDesk ships for.
    pub fn is_amd64(&self) -> bool {
        matches!(self.arch.to_ascii_lowercase().as_str(), "x86_64" | "amd64" | "x64")
    }
}

/// Read the probe's `key=value` lines.
pub fn parse(output: &str) -> Facts {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for line in output.lines() {
        if let Some((k, v)) = line.trim().split_once('=') {
            pairs.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let one = |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_default();
    let all = |key: &str| -> Vec<String> {
        pairs.iter().filter(|(k, _)| k == key).map(|(_, v)| v.clone()).collect()
    };
    let yes = |key: &str| one(key) == "yes";
    let os = match one("os").to_ascii_lowercase().as_str() {
        "linux" => Os::Linux,
        "windows" => Os::Windows,
        "darwin" => Os::MacOs,
        _ => Os::Other,
    };
    let desktop = match os {
        Os::Windows => windows_desktop(&one("installation"), &one("console_user"), &one("user")),
        _ => posix_desktop(&all("session"), yes("graphical_target"), !all("desktop_program").is_empty()),
    };
    let paired = pairs.iter().find(|(k, _)| k == "paired_id").map(|(_, v)| v.clone());
    Facts {
        os,
        arch: one("arch"),
        home: one("home"),
        user: one("user"),
        hostname: one("hostname"),
        distro: one("distro"),
        apt: yes("apt"),
        sudo_without_password: yes("sudo"),
        systemd_run: yes("systemd_run"),
        config_dir: one("config_dir"),
        local_app_data: one("local_app_data"),
        app_data: one("app_data"),
        startup: one("startup"),
        binary: one("binary"),
        binary_sha256: one("binary_sha256").to_ascii_lowercase(),
        // An empty id is a pairing that cannot be read: treated as one, so it is not paired over.
        paired_id: paired.map(|id| if id.is_empty() { "?".into() } else { id }),
        autostart: yes("autostart"),
        running: yes("running"),
        desktop,
        caption: if os == Os::Windows { one("caption") } else { one("distro") },
    }
}

/// From `loginctl`: an active `x11`/`wayland` session is a desktop open now; a desktop that is
/// installed (a graphical boot target or a display server) without one waits for a login.
fn posix_desktop(sessions: &[String], graphical_target: bool, desktop_program: bool) -> Desktop {
    let mut open: Option<(String, bool)> = None;
    for session in sessions {
        let mut parts = session.split(',');
        let kind = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let desktop = parts.next().unwrap_or_default().to_ascii_lowercase();
        let active = parts.next().unwrap_or_default().trim() == "yes";
        if kind == "x11" || kind == "wayland" {
            let better = open.as_ref().is_none_or(|_| active);
            if better {
                open = Some((kind, desktop.contains("gnome")));
            }
        }
    }
    match open {
        Some((kind, gnome)) => Desktop::Open { kind, gnome },
        None if graphical_target || desktop_program => Desktop::NotLoggedIn,
        None => Desktop::Headless,
    }
}

/// Server Core and Nano have no desktop. Otherwise the console's user tells whether this user
/// is logged in at the screen.
fn windows_desktop(installation: &str, console_user: &str, user: &str) -> Desktop {
    let installation = installation.to_ascii_lowercase();
    if installation.contains("core") || installation.contains("nano") {
        return Desktop::Headless;
    }
    let short = |u: &str| u.rsplit('\\').next().unwrap_or(u).to_ascii_lowercase();
    if !console_user.trim().is_empty() && short(console_user) == short(user) {
        Desktop::Open { kind: "windows".into(), gnome: false }
    } else {
        Desktop::NotLoggedIn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ubuntu_desktop_with_gnome_on_wayland() {
        let facts = parse(
            "os=Linux\narch=x86_64\nhome=/home/bos\nuser=bos\ndistro=ubuntu\napt=yes\nconfig_dir=/home/bos/.config\n\
             session=tty,,no\nsession=wayland,ubuntu:GNOME,yes\ngraphical_target=yes\n",
        );
        assert_eq!(facts.os, Os::Linux);
        assert!(facts.is_amd64());
        assert!(facts.apt && !facts.sudo_without_password);
        assert_eq!(facts.desktop, Desktop::Open { kind: "wayland".into(), gnome: true });
        assert_eq!(facts.paired_id, None);
    }

    #[test]
    fn a_server_without_a_desktop_is_headless_and_one_with_a_desktop_waits_for_a_login() {
        assert_eq!(parse("os=Linux\narch=x86_64\nsession=tty,,yes\n").desktop, Desktop::Headless);
        assert_eq!(parse("os=Linux\narch=x86_64\ndesktop_program=Xorg\n").desktop, Desktop::NotLoggedIn);
    }

    #[test]
    fn windows_server_core_is_headless_and_the_console_user_decides_open() {
        let core = parse("os=windows\narch=AMD64\ninstallation=Server Core\nuser=WIN\\deploy\n");
        assert_eq!(core.desktop, Desktop::Headless);
        let open = parse("os=windows\narch=AMD64\ninstallation=Client\nuser=PC\\Bos\nconsole_user=PC\\bos\n");
        assert_eq!(open.desktop, Desktop::Open { kind: "windows".into(), gnome: false });
        let away = parse("os=windows\narch=AMD64\ninstallation=Client\nuser=PC\\Bos\nconsole_user=\n");
        assert_eq!(away.desktop, Desktop::NotLoggedIn);
    }

    #[test]
    fn arm_and_macos_are_recognised() {
        assert!(!parse("os=Linux\narch=aarch64\n").is_amd64());
        assert_eq!(parse("os=Darwin\narch=arm64\n").os, Os::MacOs);
        assert!(!parse("os=windows\narch=ARM64\n").is_amd64());
    }

    #[test]
    fn a_pairing_is_seen_by_its_id_and_an_unreadable_one_still_counts() {
        assert_eq!(parse("os=Linux\npaired_id=abc123\n").paired_id.as_deref(), Some("abc123"));
        assert_eq!(parse("os=Linux\npaired_id=\n").paired_id.as_deref(), Some("?"));
    }
}
