//! `clite-rust agents doctor`: what would stop the connector from working, checked one by one,
//! with what to do about each.

use std::net::{IpAddr, SocketAddr};

use clite_core::Paths;

use crate::client::Client;
use crate::config::{AgentsConfig, Network};
use crate::net::{self, Cidr};
use crate::store::TokenStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub what: String,
}

impl Check {
    fn ok(what: impl Into<String>) -> Check {
        Check { level: Level::Ok, what: what.into() }
    }
    fn warn(what: impl Into<String>) -> Check {
        Check { level: Level::Warn, what: what.into() }
    }
    fn fail(what: impl Into<String>) -> Check {
        Check { level: Level::Fail, what: what.into() }
    }
}

fn overlaps(a: &Cidr, b: &Cidr) -> bool {
    a.contains(&b.network) || b.contains(&a.network)
}

fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.trim_matches(['[', ']']).to_string()))
}

/// Every check, in order: settings, listeners, peers. `reach` also fetches each peer's card.
pub async fn run(config: &AgentsConfig, paths: &Paths, reach: bool) -> Vec<Check> {
    let mut out = Vec::new();
    if config.enabled {
        out.push(Check::ok("agents.enabled is true"));
    } else {
        out.push(Check::warn("agents.enabled is false: the tools and the listener stay off"));
    }

    let tailscale_ranges: Vec<Cidr> =
        crate::config::TAILSCALE_SOURCES.iter().filter_map(|s| Cidr::parse(s).ok()).collect();
    let needs_tailscale = config.listen.iter().any(|l| l.network == Network::Tailscale)
        || config.peers.values().any(|p| p.tailscale_node.is_some());
    if needs_tailscale {
        match net::tailscale_ip(&config.tailscale.command).await {
            Ok(ip) => out.push(Check::ok(format!("tailscale is up on this host ({ip})"))),
            Err(e) => out.push(Check::fail(format!("tailscale: {e}"))),
        }
    }

    if config.listen.is_empty() {
        out.push(Check::warn(
            "agents.listen is empty: other agents cannot send C-lite work (sending still works)",
        ));
    }
    for listen in &config.listen {
        let label = format!("listen {} {}:{}", listen.network.as_str(), listen.address, listen.port);
        if listen.network == Network::WireGuard
            && listen.allow_sources.iter().any(|c| tailscale_ranges.iter().any(|t| overlaps(c, t)))
        {
            out.push(Check::warn(format!(
                "{label}: allow_sources overlaps Tailscale's 100.64.0.0/10; give WireGuard a subnet outside it"
            )));
        }
        let ip: Result<IpAddr, String> = if listen.address == "auto" {
            net::tailscale_ip(&config.tailscale.command).await
        } else {
            listen.address.parse::<IpAddr>().map_err(|e| e.to_string())
        };
        match ip {
            Err(e) => out.push(Check::fail(format!("{label}: {e}"))),
            Ok(ip) => match std::net::TcpListener::bind(SocketAddr::new(ip, listen.port)) {
                Ok(_) => {
                    out.push(Check::ok(format!("{label}: the address is on this host and the port is free")))
                }
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => out.push(Check::warn(format!(
                    "{label}: the port is in use (C-lite may already be listening there)"
                ))),
                Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => out.push(Check::fail(format!(
                    "{label}: {ip} is not an address of this host (is the tunnel up?)"
                ))),
                Err(e) => out.push(Check::fail(format!("{label}: {e}"))),
            },
        }
    }

    let tokens: Vec<String> = TokenStore::for_home(paths).list().into_iter().map(|r| r.peer).collect();
    if config.peers.is_empty() {
        out.push(Check::warn("agents.peers is empty: there is nobody to talk to"));
    }
    for peer in config.peers.values() {
        let name = &peer.name;
        let contact = peer.via.as_deref().and_then(|v| config.peers.get(v)).unwrap_or(peer);
        if paths.secret(&contact.token_env).is_none() {
            out.push(Check::fail(format!(
                "{name}: no token to send with: put the one {} gave you in .env as {}",
                contact.name, contact.token_env
            )));
        }
        if !config.listen.is_empty() && !tokens.contains(name) {
            out.push(Check::warn(format!(
                "{name}: it has no token to reach C-lite: clite-rust agents token create {name}"
            )));
        }
        for address in &peer.addresses {
            if let Some(host) = host_of(address)
                && let Ok(ip) = host.parse::<IpAddr>()
                && net::is_public(&ip)
                && address.starts_with("http://")
            {
                out.push(Check::warn(format!(
                    "{name}: {address} is a public address over plain HTTP; use its tunnel address"
                )));
            }
        }
        if reach && peer.via.is_none() {
            match Client::for_peer(config, paths, name) {
                Ok(client) => match client.fetch_card().await {
                    Ok((_, from)) => out.push(Check::ok(format!("{name}: answers at {from}"))),
                    Err(e) => out.push(Check::fail(format!("{name}: {e}"))),
                },
                Err(e) => out.push(Check::fail(format!("{name}: {e}"))),
            }
        }
    }
    out
}
