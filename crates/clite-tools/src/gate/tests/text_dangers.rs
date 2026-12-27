//! What is dangerous in text handed on to another program ([`crate::gate::text_dangers`]):
//! the command patterns, C-lite's own settings and credentials, and the hard line.

use std::sync::Arc;

use clite_core::{ApprovalChoice, Approver};

use super::{Fake, World};
use crate::gate::self_access::SELF_ACCESS_KEY;
use crate::gate::{HARDLINE_KEY, text_dangers, text_dangers_in};

fn keys(world: &World, text: &str) -> Vec<String> {
    text_dangers_in(text, "/tmp", &world.scope()).into_iter().map(|m| m.key).collect()
}

#[test]
fn plain_text_is_not_dangerous() {
    let world = World::new();
    for text in ["hello there", "ls -la", "notes/today.md", "SELECT name FROM users", ""] {
        assert!(keys(&world, text).is_empty(), "{text:?}: {:?}", keys(&world, text));
    }
}

#[test]
fn the_command_patterns_count() {
    let world = World::new();
    assert!(keys(&world, "rm -rf /tmp/x").contains(&"rm_recursive_or_force".to_string()));
    assert!(keys(&world, "git push --force origin main").contains(&"git_force_push".to_string()));
}

#[test]
fn what_the_terminal_refuses_outright_is_a_hardline_match() {
    let world = World::new();
    let found = keys(&world, "rm -rf /");
    assert!(found.contains(&HARDLINE_KEY.to_string()), "{found:?}");
    // Each key once.
    let mut unique = found.clone();
    unique.dedup();
    assert_eq!(found.len(), unique.len());
}

#[test]
fn the_agents_settings_and_credentials_count_even_as_a_bare_path() {
    let world = World::new();
    for text in [
        format!("{}/.env", world.home.display()),
        format!("{}/config.yaml", world.home.display()),
        format!("cat {}/.env", world.home.display()),
        format!("{}/.env", world.legacy.display()),
    ] {
        assert!(keys(&world, &text).contains(&SELF_ACCESS_KEY.to_string()), "{text}");
    }
    // A file of the user's that only shares a name is not.
    let other = format!("{}/project/config.yaml", world.user_home.display());
    assert!(keys(&world, &other).is_empty(), "{other}");
}

#[test]
fn the_public_entry_point_reads_the_homes_of_the_context() {
    let world = World::new();
    let fake = Fake::answering(ApprovalChoice::Deny);
    let ctx = world.ctx("cli", "on", fake as Arc<dyn Approver>);
    let config = format!("{}/config.yaml", world.home.display());
    let found: Vec<String> = text_dangers(&config, &ctx).into_iter().map(|m| m.key).collect();
    assert_eq!(found, vec![SELF_ACCESS_KEY.to_string()]);
    // The default home under the user's own home counts wherever the active home is.
    let default = "~/.clite-rust/.env";
    let found: Vec<String> = text_dangers(default, &ctx).into_iter().map(|m| m.key).collect();
    assert!(found.contains(&SELF_ACCESS_KEY.to_string()), "{found:?}");
    assert!(text_dangers("just words", &ctx).is_empty());
}
