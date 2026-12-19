//! The network side, kept small on purpose: WireGuard and Tailscale both only make an IP
//! address reachable, so the connector needs address ranges, a "is this public" check, and,
//! for Tailscale, three read-only questions to the `tailscale` CLI (its own address, who is
//! behind an incoming address, which agent nodes exist).

use std::net::IpAddr;
use std::time::Duration;

use serde_json::Value;

/// An address range (`10.66.0.0/24`, `fd7a:115c:a1e0::/48`, or one address).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    pub network: IpAddr,
    pub prefix: u8,
}

impl Cidr {
    pub fn parse(raw: &str) -> Result<Cidr, String> {
        let raw = raw.trim();
        let (addr, prefix) = match raw.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (raw, None),
        };
        let network: IpAddr = addr.parse().map_err(|_| format!("'{raw}' is not an address range"))?;
        let max = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(p) => p
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= max)
                .ok_or_else(|| format!("'{raw}': bad prefix length"))?,
        };
        Ok(Cidr { network, prefix })
    }

    pub fn contains(&self, ip: &IpAddr) -> bool {
        match (self.network, canonical(*ip)) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = if self.prefix == 0 { 0 } else { u32::MAX << (32 - self.prefix) };
                (u32::from(net) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = if self.prefix == 0 { 0 } else { u128::MAX << (128 - self.prefix) };
                (u128::from(net) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

/// An IPv4 address that arrived as IPv4-mapped IPv6 (`::ffff:10.0.0.1`) as plain IPv4.
pub fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// Whether any range in `allowed` holds `ip`.
pub fn allowed(allowed: &[Cidr], ip: &IpAddr) -> bool {
    allowed.iter().any(|c| c.contains(ip))
}

/// Reachable from the open internet: not loopback, private, link-local, CGNAT (Tailscale) or
/// a unique-local IPv6 address.
pub fn is_public(ip: &IpAddr) -> bool {
    match canonical(*ip) {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let cgnat = a == 100 && (64..128).contains(&b);
            !(v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified() || cgnat)
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            let unique_local = (first & 0xfe00) == 0xfc00;
            let link_local = (first & 0xffc0) == 0xfe80;
            !(v6.is_loopback() || v6.is_unspecified() || unique_local || link_local)
        }
    }
}

// ── tailscale ────────────────────────────────────────────────────────────────────────────

const CLI_TIMEOUT: Duration = Duration::from_secs(5);

async fn run_tailscale(command: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args).kill_on_drop(true).stdin(std::process::Stdio::null());
    let output = tokio::time::timeout(CLI_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("{command} {} took too long", args.join(" ")))?
        .map_err(|e| format!("cannot run {command}: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{command} {} failed: {}", args.join(" "), err.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// This host's Tailscale IPv4 address (`tailscale ip -4`).
pub async fn tailscale_ip(command: &str) -> Result<IpAddr, String> {
    let out = run_tailscale(command, &["ip", "-4"]).await?;
    out.lines()
        .find_map(|l| l.trim().parse::<IpAddr>().ok())
        .ok_or_else(|| "tailscale ip gave no IPv4 address (is tailscaled up?)".into())
}

/// Who is behind an address on the tailnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhoIs {
    /// The machine's short name (the first label of its MagicDNS name).
    pub node: String,
    pub tags: Vec<String>,
}

/// Read `tailscale whois --json <ip>`.
pub fn parse_whois(json: &str) -> Result<WhoIs, String> {
    let value: Value = serde_json::from_str(json).map_err(|e| format!("whois output is not JSON: {e}"))?;
    let node = value.get("Node").ok_or("whois output has no Node")?;
    let name = node
        .get("ComputedName")
        .or_else(|| node.get("Name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end_matches('.');
    let short = name.split('.').next().unwrap_or("").to_string();
    let tags = node
        .get("Tags")
        .and_then(Value::as_array)
        .map(|t| t.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if short.is_empty() {
        return Err("whois output names no machine".into());
    }
    Ok(WhoIs { node: short, tags })
}

pub async fn whois(command: &str, ip: &IpAddr) -> Result<WhoIs, String> {
    let ip = canonical(*ip).to_string();
    parse_whois(&run_tailscale(command, &["whois", "--json", &ip]).await?)
}

/// A tailnet node that could be an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub node: String,
    pub dns_name: String,
    pub addresses: Vec<String>,
    pub tags: Vec<String>,
    pub online: bool,
}

/// The peers of `tailscale status --json` that carry `tag`.
pub fn parse_status(json: &str, tag: &str) -> Result<Vec<Candidate>, String> {
    let value: Value = serde_json::from_str(json).map_err(|e| format!("status output is not JSON: {e}"))?;
    let mut out = Vec::new();
    let Some(peers) = value.get("Peer").and_then(Value::as_object) else { return Ok(out) };
    for peer in peers.values() {
        let tags: Vec<String> = peer
            .get("Tags")
            .and_then(Value::as_array)
            .map(|t| t.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if !tags.iter().any(|t| t == tag) {
            continue;
        }
        let dns_name =
            peer.get("DNSName").and_then(Value::as_str).unwrap_or("").trim_end_matches('.').to_string();
        let node = dns_name
            .split('.')
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| peer.get("HostName").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        let addresses = peer
            .get("TailscaleIPs")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        out.push(Candidate {
            node,
            dns_name,
            addresses,
            tags,
            online: peer.get("Online").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    out.sort_by(|a, b| a.node.cmp(&b.node));
    Ok(out)
}

pub async fn discover(command: &str, tag: &str) -> Result<Vec<Candidate>, String> {
    parse_status(&run_tailscale(command, &["status", "--json"]).await?, tag)
}
