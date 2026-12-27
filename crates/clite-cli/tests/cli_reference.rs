//! Keeps the command documentation in step with the code.
//!
//! `docs/referensi/cli.md` is generated from the binary's own `--help`, walked command by
//! command; the test fails when the file no longer matches. To rewrite it after changing a
//! command, run `scripts/gen-cli-reference.sh` (or `UPDATE_CLI_REFERENCE=1 cargo test -p
//! clite-cli --test cli_reference`).
//!
//! The README must also name every runnable command with its synopsis, every slash command
//! (with its aliases) and every command the chat gateway puts in its menu.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Options every subcommand accepts (`GlobalArgs`, plus `--help`); listed once, at the top.
const GLOBAL: &[&str] = &[
    "--profile",
    "--provider",
    "--model",
    "--dangerously-skip-approvals",
    "--permission-mode",
    "--cwd",
    "--resume",
    "--continue",
    "--toolsets",
    "--max-turns",
    "--help",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

#[derive(Debug, Default)]
struct Help {
    about: String,
    usage: String,
    arguments: Vec<(String, String)>,
    options: Vec<(String, String)>,
    commands: Vec<(String, String)>,
    after: Vec<String>,
}

fn help_text(home: &Path, path: &[String]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_clite-rust"))
        .args(path)
        .arg("--help")
        .env("CLITE_RUST_HOME", home)
        .env_remove("CLITE_HOME")
        .env_remove("CLITE_RPC_PLATFORM")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "clite-rust {} --help failed", path.join(" "));
    String::from_utf8(out.stdout).unwrap()
}

/// `"  -p, --profile <NAME>   Use this..."` -> (`-p, --profile <NAME>`, `Use this...`).
fn entry(line: &str) -> (String, String) {
    let line = line.trim();
    match line.split_once("  ") {
        Some((name, rest)) => (name.trim().to_string(), rest.trim().to_string()),
        None => (line.to_string(), String::new()),
    }
}

fn parse(text: &str) -> Help {
    let mut help = Help::default();
    let mut section = "";
    for line in text.lines() {
        if let Some(usage) = line.strip_prefix("Usage: ") {
            help.usage = usage.trim().to_string();
            section = "usage";
            continue;
        }
        match line {
            "Arguments:" | "Options:" | "Commands:" => {
                section = line;
                continue;
            }
            "" => {
                if section == "Options:" {
                    section = "after";
                }
                continue;
            }
            _ => {}
        }
        match section {
            "" => {
                if !help.about.is_empty() {
                    help.about.push(' ');
                }
                help.about.push_str(line.trim());
            }
            "Arguments:" => help.arguments.push(entry(line)),
            "Options:" => help.options.push(entry(line)),
            "Commands:" => {
                let (name, about) = entry(line);
                if name != "help" {
                    help.commands.push((name, about));
                }
            }
            "after" => help.after.push(line.trim().to_string()),
            _ => {}
        }
    }
    help
}

fn is_global(option: &str) -> bool {
    option.split([' ', ',']).any(|word| GLOBAL.contains(&word))
}

/// Every command, depth first, with its parsed help.
fn walk(home: &Path) -> Vec<(Vec<String>, Help)> {
    fn go(home: &Path, path: Vec<String>, out: &mut Vec<(Vec<String>, Help)>) {
        let help = parse(&help_text(home, &path));
        let children: Vec<String> = help.commands.iter().map(|(name, _)| name.clone()).collect();
        out.push((path.clone(), help));
        for child in children {
            let mut next = path.clone();
            next.push(child);
            go(home, next, out);
        }
    }
    let mut out = Vec::new();
    go(home, Vec::new(), &mut out);
    out
}

/// Text for a Markdown table cell: `<`, `>` and `|` escaped outside code spans, `|` inside.
fn cell(text: &str) -> String {
    let mut out = String::new();
    let mut in_code = false;
    for c in text.chars() {
        match c {
            '`' => {
                in_code = !in_code;
                out.push(c);
            }
            '|' => out.push_str("\\|"),
            '<' if !in_code => out.push_str("&lt;"),
            '>' if !in_code => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

fn code(text: &str) -> String {
    format!("`{}`", text.replace('|', "\\|"))
}

fn anchor(path: &[String]) -> String {
    let mut words = vec!["clite-rust".to_string()];
    words.extend(path.iter().cloned());
    words.join("-")
}

fn title(path: &[String]) -> String {
    let mut words = vec!["clite-rust".to_string()];
    words.extend(path.iter().cloned());
    words.join(" ")
}

/// The usage line without `Usage:` and `[OPTIONS]`: what the README shows.
fn synopsis(usage: &str) -> String {
    usage.replace(" [OPTIONS]", "").trim().to_string()
}

fn render(tree: &[(Vec<String>, Help)]) -> String {
    let mut md = String::new();
    md.push_str("# Referensi CLI\n\n");
    md.push_str(
        "<!-- Dibuat otomatis dari `clite-rust --help` oleh crates/clite-cli/tests/cli_reference.rs.\n     \
         Jangan diedit manual: jalankan scripts/gen-cli-reference.sh. -->\n\n",
    );
    md.push_str(
        "Setiap perintah `clite-rust`, dengan argumen dan opsinya, persis seperti yang didaftarkan di\n\
         kode (`crates/clite-cli/src/cli.rs` dan modul subperintahnya). Teks keterangannya diambil apa\n\
         adanya dari `--help`. Ringkasan berbahasa Indonesia ada di [README](../../README.md#referensi-perintah).\n\n",
    );
    let (_, root) = &tree[0];
    md.push_str("## Opsi global\n\n");
    md.push_str(&format!("{}\n\n", cell(&root.about)));
    md.push_str(&format!("```text\n{}\n```\n\n", root.usage));
    md.push_str(
        "Opsi bertanda (global) berlaku juga untuk setiap subperintah; di bagian subperintah di bawah\n\
         opsi itu tidak diulang.\n\n",
    );
    md.push_str("| Opsi | Keterangan |\n| --- | --- |\n");
    for (name, about) in &root.options {
        let mark = if is_global(name) && !name.contains("--help") { " (global)" } else { "" };
        md.push_str(&format!("| {} | {}{} |\n", code(name), cell(about), mark));
    }
    md.push('\n');
    for line in &root.after {
        md.push_str(&format!("{}\n", cell(line)));
    }
    md.push_str("\n## Daftar isi\n\n");
    for (path, _) in &tree[1..] {
        let indent = "  ".repeat(path.len() - 1);
        md.push_str(&format!("{indent}- [`{}`](#{})\n", title(path), anchor(path)));
    }
    for (path, help) in &tree[1..] {
        md.push_str(&format!("\n## `{}`\n\n", title(path)));
        md.push_str(&format!("{}\n\n", cell(&help.about)));
        md.push_str(&format!("```text\n{}\n```\n", help.usage));
        if !help.commands.is_empty() {
            md.push_str("\n| Subperintah | Keterangan |\n| --- | --- |\n");
            for (name, about) in &help.commands {
                let mut child = path.clone();
                child.push(name.clone());
                md.push_str(&format!("| [`{name}`](#{}) | {} |\n", anchor(&child), cell(about)));
            }
        }
        if !help.arguments.is_empty() {
            md.push_str("\n| Argumen | Keterangan |\n| --- | --- |\n");
            for (name, about) in &help.arguments {
                md.push_str(&format!("| {} | {} |\n", code(name), cell(about)));
            }
        }
        let options: Vec<_> = help.options.iter().filter(|(name, _)| !is_global(name)).collect();
        if !options.is_empty() {
            md.push_str("\n| Opsi | Keterangan |\n| --- | --- |\n");
            for (name, about) in options {
                md.push_str(&format!("| {} | {} |\n", code(name), cell(about)));
            }
        }
    }
    md
}

#[test]
fn cli_reference_matches_the_binary() {
    let home = tempfile::tempdir().unwrap();
    let tree = walk(home.path());
    assert!(tree.len() > 100, "only {} commands found", tree.len());
    let generated = render(&tree);
    let file = repo_root().join("docs/referensi/cli.md");
    if std::env::var_os("UPDATE_CLI_REFERENCE").is_some() {
        std::fs::write(&file, &generated).unwrap();
        return;
    }
    let current = std::fs::read_to_string(&file).unwrap_or_default();
    assert!(
        current == generated,
        "docs/referensi/cli.md is out of date with `clite-rust --help`; run scripts/gen-cli-reference.sh"
    );
}

#[test]
fn readme_names_every_command() {
    let readme = std::fs::read_to_string(repo_root().join("README.md")).unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut missing = Vec::new();

    // Every runnable leaf command, by its synopsis: `clite-rust sessions rename <SESSION> <TITLE>...`.
    for (_, help) in walk(home.path()).iter().skip(1) {
        if help.commands.is_empty() {
            let line = synopsis(&help.usage);
            if !readme.contains(&format!("`{line}`")) {
                missing.push(line);
            }
        }
    }

    // Every slash command and alias, in the TUI, REPL and gateway.
    for command in clite_agent::slash::COMMANDS {
        for name in std::iter::once(&command.name).chain(command.aliases) {
            let shown = format!("`/{name}");
            if !readme.contains(&shown) {
                missing.push(format!("/{name}"));
            }
        }
    }

    // The gateway's own commands (Telegram's command menu holds them all).
    for item in clite_gateway::telegram::command_menu() {
        let name = item["command"].as_str().unwrap();
        if !readme.contains(&format!("`/{name}")) {
            missing.push(format!("/{name} (gateway)"));
        }
    }

    missing.sort();
    missing.dedup();
    assert!(missing.is_empty(), "README.md does not document: {missing:#?}");
}
