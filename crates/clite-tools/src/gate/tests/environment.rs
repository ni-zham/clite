//! The environment a command runs in: credentials stay out of it.

use std::collections::HashSet;

use clite_core::approval::DenyAll;

use super::World;
use crate::gate::env::{KNOWN_SECRET_NAMES, numbered_names, scrub};
use crate::gate::redact::secret_names;
use crate::gate::scrubbed_env;

fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn scrub_drops_secret_names_and_secret_values() {
    let names: HashSet<String> = ["OPENAI_API_KEY".to_string()].into();
    let values: HashSet<String> = ["hunter2-long-secret".to_string()].into();
    let kept = scrub(
        vars(&[
            ("PATH", "/usr/bin"),
            ("OPENAI_API_KEY", "x"),
            ("COPY_OF_IT", "hunter2-long-secret"),
            ("HOME", "/home/tester"),
        ]),
        &names,
        &values,
    );
    assert_eq!(kept, vars(&[("PATH", "/usr/bin"), ("HOME", "/home/tester")]));
}

#[test]
fn every_provider_key_is_a_secret_name() {
    let names = secret_names();
    for name in KNOWN_SECRET_NAMES {
        assert!(names.contains(*name), "{name}");
    }
    for name in ["ANTHROPIC_API_KEY", "GITHUB_TOKEN", "AWS_SECRET_ACCESS_KEY", "TELEGRAM_BOT_TOKEN"] {
        assert!(names.contains(name));
    }
    assert!(!names.contains("PATH"));
}

#[test]
fn numbered_variants_cover_two_to_nine() {
    let names: HashSet<String> = ["GROQ_API_KEY".to_string()].into();
    let mut numbered = numbered_names(&names);
    numbered.sort();
    assert_eq!(numbered.len(), 8);
    assert_eq!(numbered.first().unwrap(), "GROQ_API_KEY_2");
    assert_eq!(numbered.last().unwrap(), "GROQ_API_KEY_9");
}

#[test]
fn a_child_gets_no_credential_unless_it_is_passed_through() {
    let world = World::new();
    std::fs::write(
        world.home.join(".env"),
        "GATE_TEST_ENV_TOKEN=gate-test-env-value-1\nGATE_TEST_PASSED=gate-test-passed-value\n",
    )
    .unwrap();
    world.write_config("terminal:\n  env_passthrough:\n    - GATE_TEST_PASSED\n    - DEEPSEEK_API_KEY\n");
    // Names unique to this test, so that no other test reads them while they change.
    // SAFETY: no other test reads or writes these names.
    unsafe {
        std::env::set_var("GATE_TEST_ENV_TOKEN", "gate-test-env-value-1");
        std::env::set_var("GATE_TEST_ENV_TOKEN_3", "numbered-variant-value");
        std::env::set_var("GATE_TEST_COPY", "gate-test-env-value-1");
        std::env::set_var("GATE_TEST_PASSED", "gate-test-passed-value");
        std::env::set_var("GATE_TEST_PLAIN", "plain");
    }
    let ctx = world.ctx("cli", "on", std::sync::Arc::new(DenyAll));
    let env: std::collections::HashMap<String, String> = scrubbed_env(&ctx).into_iter().collect();
    assert!(!env.contains_key("GATE_TEST_ENV_TOKEN"), "a name the .env defines");
    assert!(!env.contains_key("GATE_TEST_ENV_TOKEN_3"), "its numbered variant");
    assert!(!env.contains_key("GATE_TEST_COPY"), "its value under another name");
    assert_eq!(env.get("GATE_TEST_PASSED").map(String::as_str), Some("gate-test-passed-value"));
    assert_eq!(env.get("GATE_TEST_PLAIN").map(String::as_str), Some("plain"));
    for name in KNOWN_SECRET_NAMES {
        if *name != "DEEPSEEK_API_KEY" {
            assert!(!env.contains_key(*name), "{name}");
        }
    }
    unsafe {
        for name in [
            "GATE_TEST_ENV_TOKEN",
            "GATE_TEST_ENV_TOKEN_3",
            "GATE_TEST_COPY",
            "GATE_TEST_PASSED",
            "GATE_TEST_PLAIN",
        ] {
            std::env::remove_var(name);
        }
    }
}
