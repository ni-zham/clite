//! Redaction (port of tests/core/test_redact.py and the redaction cases of
//! test_gate_bypass_review.py), plus a corpus of the Python `redact`'s own output.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};

use crate::gate::redact::{REDACTED, encoded_forms};
use crate::gate::{redact, register_credential_value, unregister_credential_value};

const SECRET: &str = "sk-test-0123456789abcdefghijKLMNOPQRSTUV";

#[test]
fn key_shapes_match_the_python_patterns_exactly() {
    let corpus: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("../testdata/redact_corpus.json")).expect("redact corpus");
    assert!(corpus.len() > 4000);
    let mut failures = Vec::new();
    for case in &corpus {
        let text = case["text"].as_str().unwrap();
        let expected = case["redacted"].as_str().unwrap();
        let got = redact(text);
        if got != expected {
            failures.push(format!("{text:?}: python {expected:?}, rust {got:?}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(20)].join("\n")
    );
}

#[test]
fn key_shapes_are_redacted_only_at_a_word_start() {
    let a20 = "a".repeat(20);
    let cases = [
        (format!("key=sk-{a20}"), format!("key={REDACTED}")),
        (format!("ask-{a20}"), format!("ask-{a20}")),
        (format!("Authorization: Bearer {}", "t".repeat(20)), format!("Authorization: Bearer {REDACTED}")),
        (format!("123456789:{}", "A".repeat(35)), REDACTED.to_string()),
        (format!("x123456789:{}", "A".repeat(35)), format!("x123456789:{}", "A".repeat(35))),
        (format!("AKIA{}", "Z".repeat(16)), REDACTED.to_string()),
        (format!("ghp_{}", "b".repeat(36)), REDACTED.to_string()),
        ("xoxb-1234567890-abc".to_string(), REDACTED.to_string()),
        (format!("AIza{}", "c".repeat(35)), REDACTED.to_string()),
        (
            "-----BEGIN RSA PRIVATE KEY-----\nMIIE\nabc\n-----END RSA PRIVATE KEY-----".to_string(),
            REDACTED.to_string(),
        ),
        ("sk-short".to_string(), "sk-short".to_string()),
        ("Bearer short".to_string(), "Bearer short".to_string()),
        (String::new(), String::new()),
    ];
    for (text, expected) in cases {
        assert_eq!(redact(&text), expected, "{text:?}");
    }
}

#[test]
fn a_registered_value_is_masked_wherever_it_appears() {
    let value = "zz-registered-value-4471";
    register_credential_value(value);
    assert_eq!(redact(&format!("a {value} b {value}")), format!("a {REDACTED} b {REDACTED}"));
    unregister_credential_value(value);
    assert_eq!(redact(&format!("a {value}")), format!("a {value}"));
    // Too short to be told from ordinary text: never registered.
    register_credential_value("short");
    assert_eq!(redact("short story"), "short story");
}

#[test]
fn an_encoded_secret_is_redacted_at_every_alignment() {
    register_credential_value(SECRET);
    for prefix in [&b""[..], b"x", b"xy"] {
        for engine in [&STANDARD, &URL_SAFE] {
            let mut data = prefix.to_vec();
            data.extend_from_slice(SECRET.as_bytes());
            let mut with_tail = data.clone();
            with_tail.extend_from_slice(b"tail");
            let encoded = engine.encode(&with_tail);
            let redacted = redact(&format!("out: {encoded} and {}", encoded.trim_end_matches('=')));
            assert!(redacted.contains(REDACTED), "{prefix:?} {redacted}");
            let own = engine.encode(&data);
            let start = if prefix.is_empty() { 0 } else { 4 };
            let end = 4 * ((prefix.len() + SECRET.len()) / 3);
            let run = &own[start..end];
            assert!(
                !redacted.contains(&run[..12]) && !redacted.contains(&run[run.len() - 12..]),
                "{redacted}"
            );
        }
    }
}

#[test]
fn a_reversed_a_hex_and_a_wrapped_encoding_are_redacted() {
    register_credential_value(SECRET);
    let reversed: String = SECRET.chars().rev().collect();
    assert!(!redact(&format!("rev: {reversed}")).contains(&reversed));
    let hex: String = SECRET.bytes().map(|b| format!("{b:02x}")).collect();
    assert!(!redact(&format!("xxd: {hex}")).contains(&hex));
    assert!(!redact(&format!("XXD: {}", hex.to_uppercase())).contains(&hex.to_uppercase()));
    // base64.encodebytes: 76-character lines.
    let encoded = STANDARD.encode(format!("{}{SECRET}", "A=".repeat(30)));
    let wrapped: String =
        encoded.as_bytes().chunks(76).map(|c| format!("{}\n", String::from_utf8_lossy(c))).collect();
    let redacted = redact(&wrapped);
    assert!(redacted.contains(REDACTED));
    assert!(!redacted.replace('\n', "").contains(&STANDARD.encode(SECRET)[8..30]));
}

#[test]
fn redaction_leaves_ordinary_output_alone() {
    register_credential_value(SECRET);
    for text in [
        format!("build ok\n{}\n", STANDARD.encode("hello world, nothing secret here")),
        "test result: ok. 12 passed; 0 failed\n".to_string(),
        "commit 0123456789abcdef0123456789abcdef01234567\n".to_string(),
        "a sk- prefix alone, and Bearer".to_string(),
    ] {
        assert_eq!(redact(&text), text);
    }
}

#[test]
fn encoded_forms_are_long_enough_to_mean_something() {
    let forms = encoded_forms(SECRET);
    assert!(!forms.is_empty());
    assert!(forms.iter().all(|f| f.chars().count() >= 12));
    assert!(forms.windows(2).all(|w| w[0].len() >= w[1].len()), "longest first");
    let hex: String = SECRET.bytes().map(|b| format!("{b:02x}")).collect();
    assert!(forms.contains(&hex));
}

#[test]
fn oauth_tokens_from_the_store_are_redacted_in_every_form() {
    let access = "fake-gate-oauth-access-not-real";
    let refresh = "fake-gate-oauth-refresh-not-real";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let store = serde_json::json!({"version": 1, "providers": {"lab": {
        "access_token": access, "refresh_token": refresh, "token_type": "Bearer"}}});
    std::fs::write(&path, store.to_string()).unwrap();
    clite_core::credentials::register_oauth_file(&path);
    let log = format!(
        "POST /token refresh_token={refresh}\nAuthorization: Bearer {access}\nb64 {}\n",
        STANDARD.encode(access)
    );
    let redacted = redact(&log);
    assert!(!redacted.contains(access) && !redacted.contains(refresh), "{redacted}");
    assert!(!redacted.contains(&STANDARD.encode(access)[..16]), "{redacted}");
    assert!(redacted.contains(&format!("refresh_token={REDACTED}")), "{redacted}");
    // A bearer header carrying a token nobody registered is caught by its shape.
    assert_eq!(
        redact("authorization: bearer fake-unknown-oauth-token-not-real"),
        format!("authorization: bearer {REDACTED}")
    );
    unregister_credential_value(access);
    unregister_credential_value(refresh);
}
