//! Reading commands and classifying them for the approval gate.

use serde_json::json;

use crate::mikrotik::command::{
    KEY_ACCESS, KEY_CHANGE, KEY_CREDENTIALS, KEY_FIREWALL, KEY_SCRIPTS, KEY_SENSITIVE, KEY_SYSTEM, classify,
    parse,
};
use crate::mikrotik::rest::plan;

fn cmd(text: &str) -> crate::mikrotik::RouterCommand {
    parse(text, None, None, None).unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn keys(text: &str) -> (bool, bool, Vec<String>) {
    let c = classify(&cmd(text), false);
    (c.read_only, c.strict, c.matches.into_iter().map(|m| m.key).collect())
}

#[test]
fn commands_are_read_in_every_spelling() {
    for text in ["/ip/address/print", "/ip address print", "ip/address/print", "/ip/address print"] {
        let c = cmd(text);
        assert_eq!(c.menu, vec!["ip", "address"], "{text}");
        assert_eq!(c.verb, "print", "{text}");
    }
    let c = cmd(r#"/ip/address/add address=10.0.0.1/24 interface=ether1 comment="uplink port""#);
    assert_eq!(c.path(), "/ip/address/add");
    assert_eq!(c.attr("address"), Some("10.0.0.1/24"));
    assert_eq!(c.attr("comment"), Some("uplink port"));
    assert_eq!(c.api_words()[0], "/ip/address/add");
    assert!(c.api_words().contains(&"=comment=uplink port".to_string()));

    let c = cmd("/interface/print ?type=ether ?running=true .proplist=name,type detail");
    assert_eq!(c.queries, vec!["type=ether", "running=true"]);
    assert_eq!(c.proplist, vec!["name", "type"]);
    assert_eq!(c.attr("detail"), Some(""));
    assert_eq!(
        c.api_words(),
        vec!["/interface/print", "=detail=", "=.proplist=name,type", "?type=ether", "?running=true"]
    );

    let params = json!({"disabled": true, "mtu": 1500, "once": null});
    let c = parse("/interface/set", params.as_object(), Some(&json!(["name=ether1"])), Some(&json!("name")))
        .unwrap();
    assert_eq!(c.attr("disabled"), Some("yes"));
    assert_eq!(c.attr("mtu"), Some("1500"));
    assert_eq!(c.attr("once"), Some(""));
    assert_eq!(c.queries, vec!["name=ether1"]);
    assert_eq!(c.proplist, vec!["name"]);
}

#[test]
fn malformed_commands_are_refused() {
    for text in
        ["", "?type=ether", "/ip/addr;ess/print", "/interface/print .tag=9", "/ip/route/print where x=1"]
    {
        assert!(parse(text, None, None, None).is_err(), "{text}");
    }
    assert!(parse("/interface/print", None, Some(&json!(5)), None).is_err());
}

#[test]
fn monitors_and_pings_are_bounded() {
    let mut c = cmd("/interface/monitor-traffic interface=ether1");
    c.bound();
    assert_eq!(c.attr("once"), Some(""));
    let mut c = cmd("/ping address=10.0.0.1");
    c.bound();
    assert_eq!(c.attr("count"), Some("4"));
    let mut c = cmd("/ping address=10.0.0.1 count=2");
    c.bound();
    assert_eq!(c.attr("count"), Some("2"));
}

#[test]
fn reads_need_no_approval() {
    for text in [
        "/interface/print",
        "/ip/firewall/filter/print",
        "/user/print",
        "/system/resource/print",
        "/interface/ethernet/get number=ether1 value-name=mtu",
        "/interface/monitor-traffic interface=ether1 once",
        "/export",
        "/ip/firewall/export",
        "/ping address=192.0.2.1 count=1",
    ] {
        assert_eq!(keys(text), (true, false, vec![]), "{text}");
    }
}

#[test]
fn changes_are_classified() {
    let plain = [
        "/ip/address/add address=10.0.0.1/24 interface=ether1",
        "/interface/set .id=*1 mtu=1500",
        "/interface/enable ether2",
        "/ip/dns/set servers=1.1.1.1",
        "/interface/move 1 destination=0",
        "/ip/dhcp-server/lease/make-static .id=*2",
        "/interface/reset-counters ether1",
    ];
    for text in plain {
        assert_eq!(keys(text), (false, false, vec![KEY_CHANGE.to_string()]), "{text}");
    }
    // Taking something away is a change that is asked about even when only destructive ones are.
    for text in ["/ip/route/remove .id=*4", "/interface/disable ether2", "/ip/dns/unset servers"] {
        assert_eq!(
            keys(text),
            (false, false, vec![KEY_CHANGE.to_string(), crate::mikrotik::command::KEY_REMOVE.to_string()]),
            "{text}"
        );
    }
    let strict = [
        ("/user/add name=bob group=full", KEY_CREDENTIALS),
        ("/user/set admin password=whatever", KEY_CREDENTIALS),
        ("/password old-password=a new-password=b", KEY_CREDENTIALS),
        ("/ppp/secret/add name=x", KEY_CREDENTIALS),
        ("/interface/wifi/security/set sec1 passphrase=x", KEY_CREDENTIALS),
        ("/ip/firewall/filter/add chain=input action=drop", KEY_FIREWALL),
        ("/ip/firewall/nat/remove .id=*1", KEY_FIREWALL),
        ("/ipv6/firewall/filter/disable .id=*2", KEY_FIREWALL),
        ("/system/reboot", KEY_SYSTEM),
        ("/system/shutdown", KEY_SYSTEM),
        ("/system/reset-configuration no-defaults=yes", KEY_SYSTEM),
        ("/system/package/update/install", KEY_SYSTEM),
        ("/system/routerboard/upgrade", KEY_SYSTEM),
        ("/system/script/run myscript", KEY_SCRIPTS),
        ("/system/scheduler/add name=x on-event=y", KEY_SCRIPTS),
        ("/import file-name=evil.rsc", KEY_SCRIPTS),
        ("/tool/fetch url=http://example.invalid/x", KEY_SCRIPTS),
        ("/file/remove flash/x", KEY_SCRIPTS),
        ("/ip/service/disable api", KEY_ACCESS),
    ];
    for (text, key) in strict {
        let (read_only, is_strict, found) = keys(text);
        assert!(!read_only && is_strict, "{text}");
        assert_eq!(found[0], KEY_CHANGE, "{text}");
        assert!(found.contains(&key.to_string()), "{text}: {found:?}");
    }
}

#[test]
fn unknown_verbs_and_files_count_as_changes() {
    assert_eq!(keys("/interface/frobnicate ether1"), (false, false, vec![KEY_CHANGE.to_string()]));
    assert_eq!(keys("/ip/address/print file=addresses"), (false, false, vec![KEY_CHANGE.to_string()]));
    assert_eq!(keys("/export file=backup"), (false, false, vec![KEY_CHANGE.to_string()]));
    let c = classify(&cmd("/interface/frobnicate"), false);
    assert!(c.matches[0].description.contains("not a known read-only command"));
}

#[test]
fn secrets_are_always_asked_about() {
    assert_eq!(keys("/export show-sensitive"), (false, true, vec![KEY_SENSITIVE.to_string()]));
    let c = classify(&cmd("/ppp/secret/print"), true);
    assert!(!c.read_only && c.strict);
    assert_eq!(c.matches[0].key, KEY_SENSITIVE);
}

#[test]
fn the_approval_card_masks_secret_values() {
    let shown = cmd("/user/set admin password=fake-new-password-not-real comment=\"two words\"").display();
    assert!(!shown.contains("fake-new-password-not-real"), "{shown}");
    assert!(shown.contains("password=********") && shown.contains(r#"comment="two words""#), "{shown}");
}

#[test]
fn commands_map_onto_rest_verbs() {
    let req = plan(&cmd("/interface/print"));
    assert_eq!((req.method.as_str(), req.path.as_str(), req.body), ("GET", "/rest/interface", None));
    let req = plan(&cmd("/interface/print ?type=ether .proplist=name"));
    assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/rest/interface/print"));
    assert_eq!(req.body.unwrap(), json!({".proplist": ["name"], ".query": ["type=ether"]}));
    let req = plan(&cmd("/ip/address/add address=10.0.0.1/24 interface=ether1"));
    assert_eq!((req.method.as_str(), req.path.as_str()), ("PUT", "/rest/ip/address"));
    assert_eq!(req.body.unwrap(), json!({"address": "10.0.0.1/24", "interface": "ether1"}));
    let req = plan(&cmd("/ip/address/set .id=*9 comment=x"));
    assert_eq!((req.method.as_str(), req.path.as_str()), ("PATCH", "/rest/ip/address/*9"));
    assert_eq!(req.body.unwrap(), json!({"comment": "x"}));
    let req = plan(&cmd("/ip/address/remove .id=*9"));
    assert_eq!((req.method.as_str(), req.path.as_str(), req.body), ("DELETE", "/rest/ip/address/*9", None));
    let req = plan(&cmd("/ip/address/remove numbers=*1,*2"));
    assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/rest/ip/address/remove"));
    let req = plan(&cmd("/system/reboot"));
    assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/rest/system/reboot"));
}
