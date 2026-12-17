//! `clite-rust skills ...`: browse, install, update and curate skills (port of
//! `cli/subcommands/skills.py`). The work is in `clite_ext::skills`; this is the terminal side:
//! printing, and asking before anything a scan found is written.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use clap::Subcommand;
use clite_core::{Config, Paths};
use clite_ext::skills::hub::{InstallOptions, SkillHub};
use clite_ext::skills::scanner::ScanReport;
use clite_ext::skills::{bundled, curator};
use serde_json::Value;

use crate::cli::GlobalArgs;

#[derive(Debug, Clone, Subcommand)]
pub enum SkillsAction {
    /// List the skills, disabled ones included (the default).
    List,
    /// Search the skill index (the bundled index, `skills.hub.index` and every tap).
    Search {
        #[arg(default_value = "")]
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Rank the skills already installed instead of searching the index.
        #[arg(long)]
        installed: bool,
    },
    /// Show what the index knows about a skill.
    Info { name: String },
    /// Print a skill, or one of its files.
    View {
        name: String,
        /// A supporting file instead of SKILL.md, e.g. references/api.md.
        file: Option<String>,
    },
    /// Install a skill: a name from the index, a directory, owner/repo/path[@ref] on GitHub,
    /// or a git URL (`<url>[#<dir>]`).
    Install {
        source: String,
        #[arg(long, value_parser = ["local", "github", "git", "bundled"])]
        source_type: Option<String>,
        /// Install under <home>/skills/<category>/<name>.
        #[arg(long)]
        category: Option<String>,
        /// Branch or tag, for a git URL.
        #[arg(long = "ref", default_value = "")]
        git_ref: String,
        /// Replace an installed skill, or install one the scan flagged.
        #[arg(long)]
        force: bool,
        /// Do not ask after the scan.
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Update skills installed from a hub (all of them, or one).
    Update {
        name: Option<String>,
        /// Replace a skill you edited yourself, or one whose new version the scan flagged.
        #[arg(long)]
        force: bool,
    },
    /// Manage extra skill indexes.
    Tap {
        #[command(subcommand)]
        action: Option<TapAction>,
    },
    /// Delete a local skill.
    Remove { name: String },
    /// Archive agent-created skills that are no longer used (only reports without --apply).
    Curate {
        #[arg(long, default_value_t = curator::DEFAULT_STALE_DAYS)]
        days: i64,
        #[arg(long)]
        apply: bool,
    },
    /// Move a local skill into the archive.
    Archive { name: String },
    /// List the archived skills, or bring one back.
    Restore { name: Option<String> },
}

#[derive(Debug, Clone, Subcommand)]
pub enum TapAction {
    /// List the extra indexes (the default).
    List,
    /// Add an index: owner/repo on GitHub, a git URL, a path, or a URL.
    Add { spec: String },
    /// Remove an index by its name.
    Remove { name: String },
}

fn quoted(text: &str) -> String {
    format!("'{text}'")
}

fn print_report(report: &ScanReport) {
    let lines = report.lines();
    if lines.is_empty() {
        println!("Scan: nothing to report.");
        return;
    }
    println!("Scan:");
    for line in lines {
        println!("  {line}");
    }
}

/// Ask a yes/no question on the terminal; no terminal means no.
fn confirm(question: &str) -> bool {
    if !std::io::stdin().is_terminal() {
        println!("No answer available (not a terminal); re-run with --yes to go ahead.");
        return false;
    }
    print!("{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Write the embedded skills out when this binary's set is not there yet.
pub fn sync_bundled(paths: &Paths) {
    if let Err(e) = bundled::sync(paths) {
        tracing::warn!("could not write the bundled skills: {e}");
    }
}

fn text(entry: &serde_json::Map<String, Value>, key: &str) -> String {
    entry.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

pub async fn skills(
    paths: &Paths,
    config: &Config,
    global: &GlobalArgs,
    action: Option<SkillsAction>,
) -> i32 {
    use clite_tools::tools::skills::{discover_skills, linked_files, read_skill_file, search_skills};
    let cwd: PathBuf = global.cwd.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default();
    let hub = SkillHub::new(paths, config, &cwd);
    let all = || discover_skills(&cwd, paths, config, true, true);
    let line = |s: &clite_tools::tools::skills::Skill| {
        let category = if s.category.is_empty() { "general" } else { &s.category };
        let description: String = s.description.chars().take(70).collect();
        format!("{:<30} {:<9} {category:<22} {description}", s.name, s.tier)
    };
    match action.unwrap_or(SkillsAction::List) {
        SkillsAction::List => {
            let all = all();
            if all.is_empty() {
                println!("No skills installed.");
            }
            all.iter().for_each(|s| println!("{}", line(s)));
            0
        }
        SkillsAction::Search { query, limit, installed: true } => {
            let all = all();
            let found = search_skills(&all, &query, limit.clamp(1, 50));
            if found.is_empty() {
                println!("Nothing matches {}.", quoted(&query));
                return 1;
            }
            found.iter().for_each(|i| println!("{}", line(&all[*i])));
            0
        }
        SkillsAction::Search { query, limit, installed: false } => {
            let results = hub.search(&query, limit.clamp(1, 100)).await;
            for problem in &results.problems {
                eprintln!("warning: {problem}");
            }
            if results.entries.is_empty() {
                if results.problems.is_empty() {
                    println!("Nothing matches {}.", quoted(&query));
                }
                return 1;
            }
            let lock = hub.installed();
            for entry in &results.entries {
                let name = text(entry, "name");
                let mark = if lock.contains_key(&name) { "*" } else { " " };
                let category =
                    Some(text(entry, "category")).filter(|c| !c.is_empty()).unwrap_or("general".into());
                let description: String = text(entry, "description").chars().take(70).collect();
                println!("{mark} {name:<30} {category:<18} {description}");
            }
            println!(
                "\n{} result(s); * = installed. Install one with: clite-rust skills install <name>",
                results.entries.len()
            );
            0
        }
        SkillsAction::Info { name } => {
            let Some(entry) = hub.find_entry(&name).await else {
                println!("No skill named {} in the index.", quoted(&name));
                return 1;
            };
            for key in ["name", "description", "category", "version", "source", "identifier", "hash"] {
                let value = text(&entry, key);
                if !value.is_empty() {
                    println!("{key:<12} {value}");
                }
            }
            println!("{:<12} {}", "index", text(&entry, "index"));
            let state = match hub.installed().get(&text(&entry, "name")) {
                Some(record) if record.get("hash") == entry.get("hash") => "up to date",
                Some(_) => "installed (index has another hash)",
                None => "no",
            };
            println!("{:<12} {state}", "installed");
            0
        }
        SkillsAction::View { name, file } => {
            let all = all();
            let Some(skill) = all.iter().find(|s| s.name == name) else {
                println!("No skill named {}.", quoted(&name));
                return 1;
            };
            match read_skill_file(skill, file.as_deref()) {
                Ok(text) => {
                    println!("# {} ({}) — {}\n", skill.name, skill.tier, skill.directory.display());
                    println!("{text}");
                    if file.is_none() {
                        for (kind, files) in linked_files(skill) {
                            println!("\n{kind}: {}", files.join(", "));
                        }
                    }
                    0
                }
                Err(e) => {
                    println!("{e}");
                    1
                }
            }
        }
        SkillsAction::Install { source, source_type, category, git_ref, force, yes } => {
            let options = InstallOptions { source: source_type, category, force, git_ref };
            let mut ask = |report: &ScanReport| {
                print_report(report);
                force || yes || report.clean() || confirm(&format!("Install {source}?"))
            };
            match hub.install(&source, &options, &mut ask).await {
                Ok(installed) => {
                    println!("Installed {} into {}", installed.name, installed.path.display());
                    for (path, finding) in &installed.report.threats {
                        println!("  warning: {path}: {finding}");
                    }
                    0
                }
                Err(e) => {
                    println!("Not installed: {e}");
                    1
                }
            }
        }
        SkillsAction::Update { name, force } => {
            let names: Vec<String> = match name {
                Some(n) => vec![n],
                None => hub.installed().keys().cloned().collect(),
            };
            if names.is_empty() {
                println!("Nothing is installed from a hub.");
                return 0;
            }
            let mut failed = 0;
            for name in names {
                let plan = match hub.plan_update(&name).await {
                    Ok(p) => p,
                    Err(e) => {
                        println!("{name}: {e}");
                        failed += 1;
                        continue;
                    }
                };
                if plan.up_to_date() {
                    println!("{name}: up to date.");
                    continue;
                }
                println!("{}", plan.summary());
                for (path, status) in &plan.changed {
                    println!("  {status:<8} {path}");
                }
                if plan.report.blocked() && !force {
                    println!("  refused: the new version was flagged by the scan; not updated");
                    plan.report.lines().iter().for_each(|l| println!("  {l}"));
                    failed += 1;
                    continue;
                }
                let replace = force
                    || !plan.edited_locally
                    || confirm(&format!("{name} was edited since it was installed. Replace it?"));
                if !replace {
                    println!("  kept your version; run again with --force to replace it");
                    continue;
                }
                match hub.apply_update(&plan, true) {
                    Ok(_) => println!("  updated."),
                    Err(e) => {
                        println!("{name}: {e}");
                        failed += 1;
                    }
                }
            }
            i32::from(failed > 0)
        }
        SkillsAction::Tap { action } => match action.unwrap_or(TapAction::List) {
            TapAction::List => {
                let taps = hub.taps();
                if taps.is_empty() {
                    println!("No extra skill indexes. Add one with: clite-rust skills tap add owner/repo");
                }
                for (name, index) in taps {
                    println!("{name:<30} {index}");
                }
                0
            }
            TapAction::Add { spec } => match hub.add_tap(&spec) {
                Ok((name, index)) => {
                    println!("Added tap {name} -> {index}");
                    0
                }
                Err(e) => {
                    println!("Not added: {e}");
                    1
                }
            },
            TapAction::Remove { name } => match hub.remove_tap(&name) {
                Ok(true) => {
                    println!("Removed tap {name}.");
                    0
                }
                Ok(false) => {
                    println!("No tap named {}.", quoted(&name));
                    1
                }
                Err(e) => {
                    println!("{e}");
                    1
                }
            },
        },
        SkillsAction::Remove { name } => match hub.remove(&name) {
            Ok(_) => {
                clite_tools::tools::skill_usage::forget(paths, &name);
                println!("Removed {name}.");
                0
            }
            Err(e) => {
                println!("{e}");
                1
            }
        },
        SkillsAction::Curate { days, apply } => {
            let report = curator::run_curator(paths, config, &cwd, days, !apply, None);
            if report.stale.is_empty() && report.ineffective.is_empty() {
                println!("No agent-created skill has been unused for {days} days.");
                return 0;
            }
            let verb = if apply { "archived" } else { "stale   " };
            for c in &report.stale {
                println!("{verb} {}  (used {} times)", c.name, c.use_count);
            }
            let verb = if apply { "archived" } else { "failing " };
            for c in &report.ineffective {
                println!("{verb} {}  ({} of {} runs failed)", c.name, c.failures, c.successes + c.failures);
            }
            if !apply {
                println!("\nNothing was changed. Run with --apply to archive these (they can be restored).");
            }
            0
        }
        SkillsAction::Archive { name } => match curator::archive_skill(paths, config, &cwd, &name) {
            Ok(path) => {
                println!("Archived {name} to {}", path.display());
                0
            }
            Err(e) => {
                println!("{e}");
                1
            }
        },
        SkillsAction::Restore { name: None } => {
            let archived = curator::list_archived(paths);
            if archived.is_empty() {
                println!("No archived skills.");
            }
            archived.iter().for_each(|a| println!("{a}"));
            0
        }
        SkillsAction::Restore { name: Some(name) } => match curator::restore_skill(paths, &name) {
            Ok(path) => {
                println!("Restored {} to {}", curator::archived_skill_name(&name), path.display());
                0
            }
            Err(e) => {
                println!("{e}");
                1
            }
        },
    }
}
