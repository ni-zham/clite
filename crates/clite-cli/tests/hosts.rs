//! `clite-rust hosts`: the inventory listing, and `check` against a fake `ssh` that records
//! its arguments (no real host is contacted).

use std::path::Path;
use std::process::{Command, Output};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_clite-rust"))
        .args(args)
        .env("CLITE_RUST_HOME", dir.join("home"))
        .env_remove("CLITE_HOME")
        .current_dir(dir)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn write_config(dir: &Path, yaml: &str) {
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("home").join("config.yaml"), yaml).unwrap();
}

#[test]
fn hosts_list_shows_the_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &["hosts"]);
    assert!(out.status.success());
    assert!(stdout(&out).starts_with("No hosts configured."), "{}", stdout(&out));

    write_config(
        dir.path(),
        "hosts:\n  vm-db: {address: vm-db, user: deploy, role: database, notes: no restarts at night}\n  \
         box: {address: 10.0.0.9}\n",
    );
    let out = run(dir.path(), &["hosts", "list"]);
    assert_eq!(stdout(&out), "- vm-db (deploy@vm-db): database; no restarts at night\n- box (10.0.0.9)\n");
}

// The fake ssh is a shell script.
#[cfg(unix)]
#[test]
fn hosts_check_connects_through_ssh() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("ssh.log");
    let fake = dir.path().join("fake-ssh");
    // `hostname && uptime` answers for vm-db; the host "down" refuses the connection.
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done >> '{}'\necho --- >> '{}'\n\
             case \"$*\" in *down*) echo 'ssh: connect to host down port 22: Connection refused' >&2; exit 255;; esac\n\
             case \"$*\" in *uptime*) echo 'vm-db'; echo ' 10:00:00 up 3 days';; esac\nexit 0\n",
            log.display(),
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_config(
        dir.path(),
        &format!(
            "terminal: {{ssh: {{binary: {}}}}}\nhosts:\n  vm-db: {{address: vm-db, user: deploy, port: 2222}}\n  \
             down: {{address: down}}\n",
            fake.display()
        ),
    );

    let out = run(dir.path(), &["hosts", "check", "vm-db", "nope"]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    let text = stdout(&out);
    assert!(text.contains(&format!("{:<20} ok   vm-db 10:00:00 up 3 days", "vm-db")), "{text}");
    assert!(text.contains(&format!("{:<20} unknown (not in hosts:)", "nope")), "{text}");

    let calls: Vec<Vec<String>> = std::fs::read_to_string(&log)
        .unwrap()
        .split("---\n")
        .filter(|c| !c.is_empty())
        .map(|c| c.lines().map(String::from).collect())
        .collect();
    assert_eq!(calls.len(), 3, "probe, command, close: {calls:?}");
    let control = calls[0][5].clone();
    assert!(control.starts_with(&format!("ControlPath={}", dir.path().join("home").join("ssh").display())));
    let base = [
        "-o",
        "BatchMode=yes",
        "-o",
        "ControlMaster=auto",
        "-o",
        &control,
        "-o",
        "ControlPersist=600",
        "-p",
        "2222",
    ];
    let expect =
        |tail: &[&str]| -> Vec<String> { base.iter().chain(tail.iter()).map(|s| s.to_string()).collect() };
    assert_eq!(calls[0], expect(&["--", "deploy@vm-db", "true"]));
    assert_eq!(calls[1], expect(&["--", "deploy@vm-db", "cd . 2>/dev/null; hostname && uptime"]));
    assert_eq!(calls[2], expect(&["-O", "exit", "--", "deploy@vm-db"]));

    let out = run(dir.path(), &["hosts", "check", "down"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stdout(&out).starts_with(&format!(
            "{:<20} FAIL could not connect to down: ssh: connect to host down port 22: Connection refused",
            "down"
        )),
        "{}",
        stdout(&out)
    );
}
