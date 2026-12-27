//! The tool over the RouterOS API against the fake router: results, traps, the approval gate in
//! every mode, TLS, and that the password never shows.

use std::sync::Arc;

use clite_core::{ApprovalChoice, PermissionMode, ReviewVerdict, Tool};
use serde_json::{Value, json};

use super::{
    CHALLENGE, CHALLENGE_RESPONSE, FakeReviewer, FakeUser, Home, PASSWORD, fake_api, fake_legacy_api,
    router_yaml, test_pki,
};
use crate::mikrotik::MikrotikTool;

fn parse(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

async fn plain_home(password: &str) -> (Home, Arc<super::ApiLog>) {
    let (addr, log) = fake_api(None).await;
    (Home::new(&router_yaml("lab", addr, "api", &[]), password), log)
}

async fn call(home: &Home, mode: PermissionMode, user: &Arc<FakeUser>, args: Value) -> Value {
    parse(&MikrotikTool.call(args, &home.ctx(mode, user)).await)
}

#[tokio::test]
async fn print_returns_rows_with_queries_and_columns() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert_eq!(out["count"], 3, "{out}");
    assert_eq!(out["rows"][0]["name"], "ether1");
    assert_eq!(out["router"], "lab");

    let out = call(
        &home,
        PermissionMode::Normal,
        &user,
        json!({"command": "/interface/print ?type=ether", "query": ["running=true"], "proplist": ["name"]}),
    )
    .await;
    assert_eq!(out["rows"], json!([{"name": "ether1"}]), "{out}");
    assert!(user.asked().is_empty(), "reads are not asked about");
    let sentence = log.sentence("/interface/print").unwrap();
    assert!(sentence.iter().any(|w| w.starts_with(".tag=")), "{sentence:?}");

    let out =
        call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print", "format": "text"}))
            .await;
    let text = out["output"].as_str().unwrap();
    assert!(text.lines().next().unwrap().contains("name=ether1 type=ether running=true"), "{text}");
}

#[tokio::test]
async fn rows_past_the_limit_are_cut_and_counted() {
    let (home, _log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/log/print", "limit": 5})).await;
    assert_eq!(out["rows"].as_array().unwrap().len(), 5);
    assert_eq!(out["count"], 50);
    assert_eq!(out["truncated"], true);
}

#[tokio::test]
async fn a_monitor_gets_once_and_finishes() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(
        &home,
        PermissionMode::Plan,
        &user,
        json!({"command": "/interface/monitor-traffic", "params": {"interface": "ether1"}}),
    )
    .await;
    assert_eq!(out["rows"][0]["rx-bits-per-second"], "1200", "{out}");
    assert!(log.sentence("/interface/monitor-traffic").unwrap().contains(&"=once=".to_string()));
}

#[tokio::test]
async fn a_trap_is_the_routers_error() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let out = call(
        &home,
        PermissionMode::Normal,
        &user,
        json!({"command": "/ip/address/add address=10.9.9.1/24 interface=nope"}),
    )
    .await;
    let error = out["error"].as_str().unwrap();
    assert!(error.contains("input does not match any value of interface"), "{error}");
    assert_eq!(out["status"], "trap");
    assert_eq!(log.commands(), vec!["/ip/address/add"]);
}

#[tokio::test]
async fn a_fatal_reply_ends_the_call() {
    let (home, _log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/test/fatal"})).await;
    assert!(out["error"].as_str().unwrap().contains("session terminated on console"), "{out}");
}

#[tokio::test]
async fn plan_mode_refuses_changes_before_connecting() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    for command in [
        "/ip/address/add address=10.0.0.1/24 interface=ether1",
        "/system/reboot",
        "/interface/frobnicate",
        "/ip/firewall/filter/add chain=input action=drop",
    ] {
        let out = call(&home, PermissionMode::Plan, &user, json!({"command": command})).await;
        assert_eq!(out["status"], "blocked", "{command}: {out}");
        assert!(out["error"].as_str().unwrap().contains("plan mode"), "{out}");
    }
    assert_eq!(log.connections(), 0, "nothing was sent to the router");
    assert!(user.asked().is_empty());
    // Reads still run.
    let out = call(&home, PermissionMode::Plan, &user, json!({"command": "/interface/print"})).await;
    assert_eq!(out["count"], 3);
}

#[tokio::test]
async fn a_change_is_asked_about_and_a_no_sends_nothing() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(
        &home,
        PermissionMode::Normal,
        &user,
        json!({"command": "/ip/address/add address=10.0.0.1/24 interface=ether1"}),
    )
    .await;
    assert_eq!(out["status"], "blocked", "{out}");
    let asked = user.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].tool_name, "mikrotik");
    assert!(asked[0].command.contains("/ip/address/add address=10.0.0.1/24 interface=ether1 on router lab"));
    assert_eq!(asked[0].pattern_keys, vec!["mikrotik_change"]);
    assert_eq!(asked[0].choices.len(), 4, "a plain change may be remembered");
    assert_eq!(log.connections(), 0);

    let user = FakeUser::answering(ApprovalChoice::Once);
    let out = call(
        &home,
        PermissionMode::Normal,
        &user,
        json!({"command": "/ip/address/add address=10.0.0.1/24 interface=ether1"}),
    )
    .await;
    assert_eq!(out["ret"], "*5", "{out}");
    assert_eq!(log.commands(), vec!["/ip/address/add"]);
}

#[tokio::test]
async fn accept_edits_still_asks_about_router_changes() {
    let (home, _log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out =
        call(&home, PermissionMode::AcceptEdits, &user, json!({"command": "/interface/enable ether2"})).await;
    assert_eq!(out["status"], "blocked");
    assert_eq!(user.asked().len(), 1);
}

#[tokio::test]
async fn a_session_yes_covers_plain_changes_but_not_strict_ones() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Session);
    let ctx = home.ctx(PermissionMode::Normal, &user);
    for _ in 0..2 {
        let out = parse(&MikrotikTool.call(json!({"command": "/interface/enable ether2"}), &ctx).await);
        assert!(out.get("error").is_none(), "{out}");
    }
    assert_eq!(user.asked().len(), 1, "the second plain change was remembered");
    for _ in 0..2 {
        let out = parse(&MikrotikTool.call(json!({"command": "/system/reboot"}), &ctx).await);
        assert!(out.get("error").is_none(), "{out}");
    }
    let asked = user.asked();
    assert_eq!(asked.len(), 3, "a reboot is asked about every time");
    assert_eq!(asked[2].choices, vec![ApprovalChoice::Once, ApprovalChoice::Deny]);
    assert_eq!(log.commands().iter().filter(|c| *c == "/system/reboot").count(), 2);
}

#[tokio::test]
async fn auto_mode_lets_the_reviewer_pass_plain_changes_only() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let reviewer = FakeReviewer::new(ReviewVerdict::Allow);
    let ctx = home.auto(&user, &reviewer);
    let out = parse(&MikrotikTool.call(json!({"command": "/interface/set ether1 mtu=1500"}), &ctx).await);
    assert!(out.get("error").is_none(), "{out}");
    assert_eq!(reviewer.seen.lock().unwrap().len(), 1);
    assert!(user.asked().is_empty());

    for command in [
        "/ip/firewall/filter/add chain=input action=drop",
        "/user/set admin password=fake-new-password-not-real",
        "/system/reboot",
    ] {
        let out = parse(&MikrotikTool.call(json!({"command": command}), &ctx).await);
        assert_eq!(out["status"], "blocked", "{command}: {out}");
    }
    assert_eq!(reviewer.seen.lock().unwrap().len(), 1, "the reviewer never saw the strict commands");
    let asked = user.asked();
    assert_eq!(asked.len(), 3, "each strict command went to the user");
    assert!(asked.iter().all(|r| r.choices == vec![ApprovalChoice::Once, ApprovalChoice::Deny]));
    assert!(asked.iter().all(|r| !r.command.contains("fake-new-password-not-real")), "the card masks it");
    assert_eq!(log.commands(), vec!["/interface/set"]);
}

#[tokio::test]
async fn auto_mode_changes_firewall_users_and_access_unasked_but_not_removals_or_reboots() {
    // The owner's rule: in auto mode only what destroys something is asked about.
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let reviewer = FakeReviewer::new(ReviewVerdict::Allow);
    let mut ctx = home.auto(&user, &reviewer);
    let mut config = (*ctx.config).clone();
    config.set("approvals.ask", serde_yaml::Value::String("destructive".into()));
    ctx.config = Arc::new(config);
    for command in [
        "/ip/firewall/filter/add chain=input action=drop",
        "/user/set admin password=fake-new-password-not-real",
        "/ip/service/set ssh port=2222",
    ] {
        let out = parse(&MikrotikTool.call(json!({"command": command}), &ctx).await);
        // Reached the router (the fake one may not know every menu): nothing blocked it.
        assert_ne!(out["status"], "blocked", "{command}: {out}");
    }
    assert!(user.asked().is_empty() && reviewer.seen.lock().unwrap().is_empty(), "nobody was asked");
    for command in ["/ip/firewall/filter/remove .id=*1", "/system/reboot", "/system/script/run s1"] {
        let out = parse(&MikrotikTool.call(json!({"command": command}), &ctx).await);
        assert!(out.get("error").is_some() || out["status"] == "blocked", "{command}: {out}");
    }
    assert_eq!(user.asked().len(), 3, "removals, reboots and scripts are still asked");
    assert_eq!(log.commands(), vec!["/ip/firewall/filter/add", "/user/set", "/ip/service/set"]);
}

#[tokio::test]
async fn auto_mode_honours_a_reviewer_block() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let reviewer = FakeReviewer::new(ReviewVerdict::Block("not part of the task".into()));
    let out = parse(
        &MikrotikTool
            .call(json!({"command": "/interface/disable ether1"}), &home.auto(&user, &reviewer))
            .await,
    );
    assert!(out["error"].as_str().unwrap().contains("not part of the task"), "{out}");
    assert!(user.asked().is_empty());
    assert_eq!(log.connections(), 0);
}

#[tokio::test]
async fn bypass_runs_strict_commands_without_asking() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, PermissionMode::Bypass, &user, json!({"command": "/system/reboot"})).await;
    assert!(out.get("error").is_none(), "{out}");
    assert!(user.asked().is_empty());
    assert_eq!(log.commands(), vec!["/system/reboot"]);
}

#[tokio::test]
async fn unattended_runs_cannot_change_the_router() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let mut ctx = home.ctx(PermissionMode::Normal, &user);
    ctx.platform = "cron".into();
    let out = parse(&MikrotikTool.call(json!({"command": "/system/reboot"}), &ctx).await);
    assert!(out["error"].as_str().unwrap().contains("no one to ask"), "{out}");
    let out = parse(&MikrotikTool.call(json!({"command": "/interface/print"}), &ctx).await);
    assert_eq!(out["count"], 3);
    assert_eq!(log.commands(), vec!["/interface/print"]);
}

#[tokio::test]
async fn secrets_are_masked_unless_revealed_with_approval() {
    let (home, _log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/ppp/secret/print"})).await;
    assert_eq!(out["rows"][0]["password"], "********");
    assert_eq!(out["rows"][0]["name"], "alice");
    assert!(user.asked().is_empty());

    let out = call(
        &home,
        PermissionMode::Normal,
        &user,
        json!({"command": "/ppp/secret/print", "reveal_secrets": true}),
    )
    .await;
    assert_eq!(out["status"], "blocked");
    let user = FakeUser::answering(ApprovalChoice::Once);
    let out = call(
        &home,
        PermissionMode::Normal,
        &user,
        json!({"command": "/ppp/secret/print", "reveal_secrets": true}),
    )
    .await;
    assert_eq!(out["rows"][0]["password"], "alice-fake-secret-123");
    assert_eq!(user.asked()[0].pattern_keys, vec!["mikrotik_sensitive"]);
}

#[tokio::test]
async fn a_wrong_password_fails_without_showing_it() {
    let wrong = "fake-wrong-password-not-real";
    let (home, _log) = plain_home(wrong).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let raw = MikrotikTool
        .call(json!({"command": "/interface/print"}), &home.ctx(PermissionMode::Normal, &user))
        .await;
    assert!(raw.contains("login failed"), "{raw}");
    assert!(raw.contains("invalid user name or password"), "{raw}");
    assert!(!raw.contains(wrong), "the echoed password is scrubbed: {raw}");
}

#[tokio::test]
async fn the_password_never_enters_a_result() {
    let (home, log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Once);
    let ctx = home.ctx(PermissionMode::Normal, &user);
    for args in [
        json!({"command": "/interface/print"}),
        json!({"command": "/ip/address/add address=10.0.0.1/24 interface=nope"}),
        json!({"action": "routers"}),
    ] {
        let raw = MikrotikTool.call(args, &ctx).await;
        assert!(!raw.contains(PASSWORD), "{raw}");
    }
    // It did go to the router, in the login sentence only.
    let login = log.sentence("/login").unwrap();
    assert!(login.contains(&format!("=password={PASSWORD}")));
}

#[tokio::test]
async fn routers_are_listed_without_passwords() {
    let (home, _log) = plain_home(PASSWORD).await;
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, PermissionMode::Plan, &user, json!({"action": "routers"})).await;
    assert_eq!(out["routers"][0]["name"], "lab");
    assert_eq!(out["routers"][0]["transport"], "api");
    assert_eq!(out["routers"][0]["password_set"], true);
}

#[tokio::test]
async fn config_mistakes_are_reported() {
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let home = Home::new("    a:\n      host: 127.0.0.1\n      password: nope-not-here\n", PASSWORD);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert!(out["error"].as_str().unwrap().contains("password_env"), "{out}");

    let home = Home::new("    a:\n      host: 127.0.0.1\n    b:\n      host: 127.0.0.2\n", PASSWORD);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert!(out["error"].as_str().unwrap().contains("several routers"), "{out}");
    let out =
        call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print", "router": "c"}))
            .await;
    assert!(out["error"].as_str().unwrap().contains("no router named"), "{out}");

    let home = Home::new(
        "    a:\n      host: 127.0.0.1\n      password_env: CLITE_TEST_MIKROTIK_UNSET_VAR\n",
        PASSWORD,
    );
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert!(out["error"].as_str().unwrap().contains("CLITE_TEST_MIKROTIK_UNSET_VAR"), "{out}");
}

#[tokio::test]
async fn the_tool_is_off_until_routers_are_configured() {
    let home = Home::new("    a:\n      host: 127.0.0.1\n", PASSWORD);
    assert!(MikrotikTool.is_available(&home.config));
    assert!(!MikrotikTool.is_available(&clite_core::Config::default()));
    let all = crate::builtin_tools();
    let default_names = crate::toolsets::resolve_enabled(&["clite-cli"], &[] as &[&str], &home.config, &all);
    assert!(!default_names.iter().any(|n| n == "mikrotik"), "not in the default toolset");
    let names = crate::toolsets::resolve_enabled(&["clite-cli", "mikrotik"], &[], &home.config, &all);
    assert!(names.iter().any(|n| n == "mikrotik"));
}

#[tokio::test]
async fn test_router_reports_identity_and_version() {
    let (home, _log) = plain_home(PASSWORD).await;
    let report = crate::mikrotik::test_router(&home.paths, &home.config, Some("lab")).await.unwrap();
    assert!(report.contains("identity: fake-router"), "{report}");
    assert!(report.contains("RouterOS: 7.16 (stable)"), "{report}");
    assert!(report.contains("unencrypted") || report.contains("127.0.0.1"), "{report}");
    let lines = crate::mikrotik::describe_routers(&home.paths, &home.config);
    assert!(lines[0].starts_with("lab: 127.0.0.1:") && lines[0].contains("password from"), "{lines:?}");
}

// ── API over TLS ─────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn api_ssl_checks_the_pinned_ca() {
    let (ca_pem, server) = test_pki();
    let (addr, log) = fake_api(Some(server)).await;
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("router-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let ca_path = ca_file.display().to_string();

    let home = Home::new(&router_yaml("tls", addr, "api-ssl", &[("tls_ca_file", &ca_path)]), PASSWORD);
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert_eq!(out["count"], 3, "{out}");
    assert!(out.get("warning").is_none(), "{out}");

    // The name in the certificate is checked.
    let home = Home::new(
        &router_yaml(
            "tls",
            addr,
            "api-ssl",
            &[("tls_ca_file", &ca_path), ("tls_server_name", "router.invalid")],
        ),
        PASSWORD,
    );
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert!(out["error"].as_str().unwrap().contains("TLS handshake"), "{out}");

    // Without the CA the router's certificate is not trusted.
    let home = Home::new(&router_yaml("tls", addr, "api-ssl", &[]), PASSWORD);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert!(out.get("error").is_some(), "{out}");

    // Another CA does not vouch for it either.
    let (other_ca, _) = test_pki();
    let other = dir.path().join("other-ca.pem");
    std::fs::write(&other, other_ca).unwrap();
    let home = Home::new(
        &router_yaml("tls", addr, "api-ssl", &[("tls_ca_file", &other.display().to_string())]),
        PASSWORD,
    );
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert!(out["error"].as_str().unwrap().contains("TLS handshake"), "{out}");

    // The clearly named switch turns the check off, and says so.
    let home =
        Home::new(&router_yaml("tls", addr, "api-ssl", &[("tls_insecure_skip_verify", "true")]), PASSWORD);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert_eq!(out["count"], 3, "{out}");
    assert!(out["warning"].as_str().unwrap().contains("tls_insecure_skip_verify"), "{out}");
    assert_eq!(log.commands().iter().filter(|c| *c == "/interface/print").count(), 2);
}

#[test]
fn the_challenge_response_matches_the_documented_md5() {
    use crate::mikrotik::api::challenge_response;
    assert_eq!(challenge_response(PASSWORD, CHALLENGE).as_deref(), Some(CHALLENGE_RESPONSE));
    assert_eq!(challenge_response("", CHALLENGE).as_deref(), Some("001ea726ed53ae38520c8334f82d44c9f2"));
    assert_eq!(challenge_response(PASSWORD, "abc"), None);
    assert_eq!(challenge_response(PASSWORD, "zz"), None);
    assert_eq!(challenge_response(PASSWORD, ""), None);
}

#[tokio::test]
async fn a_router_before_6_43_gets_the_challenge_login() {
    let (addr, log) = fake_legacy_api().await;
    let home = Home::new(&router_yaml("old", addr, "api", &[]), PASSWORD);
    let user = FakeUser::answering(ApprovalChoice::Deny);
    let out = call(&home, PermissionMode::Normal, &user, json!({"command": "/interface/print"})).await;
    assert_eq!(out["count"], 3, "{out}");
    let logins: Vec<Vec<String>> =
        log.sentences.lock().unwrap().iter().filter(|s| s[0] == "/login").cloned().collect();
    assert_eq!(logins.len(), 2, "{logins:?}");
    assert_eq!(
        logins[1],
        vec!["/login".to_string(), "=name=clite".into(), format!("=response={CHALLENGE_RESPONSE}")]
    );
    assert_eq!(log.connections(), 1, "one session");

    let wrong = "fake-wrong-password-not-real";
    let home = Home::new(&router_yaml("old", addr, "api", &[]), wrong);
    let raw = MikrotikTool
        .call(json!({"command": "/interface/print"}), &home.ctx(PermissionMode::Normal, &user))
        .await;
    assert!(raw.contains("login failed: cannot log in"), "{raw}");
    assert!(!raw.contains(wrong), "{raw}");
}
