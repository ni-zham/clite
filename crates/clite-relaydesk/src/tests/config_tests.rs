//! The `relaydesk:` section.

use clite_core::Config;
use serde_json::json;

use crate::config::{RelayDeskConfig, Transport, is_private_host};

fn read(yaml: &str) -> Result<RelayDeskConfig, String> {
    RelayDeskConfig::from_config(&Config::from_yaml(yaml).unwrap())
}

#[test]
fn defaults() {
    let cfg = read("relaydesk:\n  gateway: http://10.20.0.10:8787/\n").unwrap();
    assert_eq!(cfg.gateway, "http://10.20.0.10:8787");
    assert_eq!(cfg.endpoint(), "http://10.20.0.10:8787/mcp");
    assert_eq!(cfg.transport, Transport::Http);
    assert_eq!(cfg.token_env, "RELAYDESK_AGENT_TOKEN");
    assert_eq!(cfg.timeout, 60);
    assert!(cfg.release_on_idle);
    assert!(!cfg.allow_remote);
    assert!(cfg.allows_device("anything"));
    let cfg = read("relaydesk:\n  gateway: https://desk.example.com/mcp\n  devices: [a]\n  timeout: 9999\n")
        .unwrap();
    assert_eq!(cfg.endpoint(), "https://desk.example.com/mcp");
    assert!(cfg.allows_device("a") && !cfg.allows_device("b"));
    assert_eq!(cfg.timeout, 300);
}

#[test]
fn plain_http_only_on_a_private_route() {
    for ok in [
        "http://10.20.0.10:8787",
        "http://192.168.1.5",
        "http://172.20.0.1",
        "http://100.101.102.103:8787",
        "http://127.0.0.1:8787",
        "http://localhost:8787",
        "http://[fd12::1]:8787",
        "https://desk.example.com",
    ] {
        assert!(read(&format!("relaydesk:\n  gateway: {ok}\n")).is_ok(), "{ok}");
    }
    for bad in ["http://203.0.113.9:8787", "http://desk.example.com", "ftp://10.0.0.1", "nonsense"] {
        assert!(read(&format!("relaydesk:\n  gateway: {bad}\n")).is_err(), "{bad}");
    }
    assert!(read("relaydesk:\n  gateway: http://user:pass@10.0.0.1\n").is_err());
    assert!(read("relaydesk:\n  gateway: \"\"\n").unwrap_err().contains("empty"));
    assert!(is_private_host("100.64.0.1") && !is_private_host("100.128.0.1"));
}

#[test]
fn the_token_is_never_in_the_config() {
    let err = read("relaydesk:\n  gateway: http://10.0.0.1\n  token: abc\n").unwrap_err();
    assert!(err.contains("token_env"), "{err}");
    let cfg = read("relaydesk:\n  gateway: http://10.0.0.1\n  token_env: MY_DESK\n").unwrap();
    let spec = cfg.server_spec();
    assert_eq!(spec["headers"]["Authorization"], json!("Bearer ${MY_DESK}"));
    assert_eq!(spec["url"], json!("http://10.0.0.1/mcp"));
    assert!(read("relaydesk:\n  gateway: http://10.0.0.1\n  token_env: \"a b\"\n").is_err());
}

#[test]
fn the_stdio_bridge() {
    assert!(
        read("relaydesk:\n  gateway: http://10.0.0.1\n  transport: stdio\n")
            .unwrap_err()
            .contains("bridge_command")
    );
    let cfg = read(
        "relaydesk:\n  gateway: http://10.0.0.1:8787\n  transport: stdio\n  bridge_command: /opt/relaydesk\n",
    )
    .unwrap();
    let spec = cfg.server_spec();
    assert_eq!(spec["command"], json!("/opt/relaydesk"));
    assert_eq!(spec["args"], json!(["mcp", "--gateway", "http://10.0.0.1:8787", "--wireguard-http"]));
    assert_eq!(spec["env"]["RELAYDESK_AGENT_TOKEN"], json!("${RELAYDESK_AGENT_TOKEN}"));
    assert!(read("relaydesk:\n  gateway: http://10.0.0.1\n  transport: ws\n").is_err());
}

#[test]
fn requests_outlive_the_longest_action() {
    let cfg = read("relaydesk:\n  gateway: http://10.0.0.1\n").unwrap();
    assert!(cfg.server_spec()["timeout"].as_u64().unwrap() > 300);
}
