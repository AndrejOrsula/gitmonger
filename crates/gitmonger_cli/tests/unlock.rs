//! Operation-lock recovery through `gitmonger unlock` at the process boundary.
#![forbid(unsafe_code)]

use std::path::Path;
use std::process::{Command, Output};

use gitmonger_fixtures::GitRepository;
use serde_json::Value;

fn cli(repository: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_gitmonger"))
        .current_dir(repository)
        .args(args)
        .output()
}

fn json(output: &Output) -> serde_json::Result<Value> {
    serde_json::from_slice(&output.stdout)
}

fn proc_line(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

fn proc_link(path: &str) -> Option<String> {
    std::fs::read_link(path).ok()?.to_str().map(str::to_owned)
}

/// A lock payload naming this host and boot but a process that has exited.
fn stale_payload() -> std::io::Result<Option<String>> {
    let (Some(host), Some(boot_id), Some(pid_namespace)) = (
        proc_line("/proc/sys/kernel/hostname"),
        proc_line("/proc/sys/kernel/random/boot_id"),
        proc_link("/proc/self/ns/pid"),
    ) else {
        return Ok(None);
    };
    let mut child = Command::new("true").spawn()?;
    let pid = child.id();
    child.wait()?;
    Ok(Some(format!(
        "gitmonger operation lock v1\npid {pid}\nstart_ticks 1\nboot_id {boot_id}\nhost {host}\n\
         pid_namespace {pid_namespace}\n"
    )))
}

#[test]
fn unlock_previews_and_removes_only_a_provably_stale_lock() {
    let repository = GitRepository::new().expect("repository");
    let lock = repository.path().join(".git/gitmonger-gate.lock");

    let idle =
        cli(repository.path(), &["unlock", "--format", "json"]).expect("gitmonger subprocess");
    assert_eq!(idle.status.code(), Some(0), "{idle:?}");
    let idle = json(&idle).expect("JSON envelope");
    assert_eq!(idle["command"], "unlock");
    assert_eq!(idle["held"], false);
    assert_eq!(idle["applied"], false);

    // An empty lock file, as older releases wrote, cannot be proven stale.
    std::fs::write(&lock, b"").expect("legacy lock");
    let legacy =
        cli(repository.path(), &["unlock", "--format", "json"]).expect("gitmonger subprocess");
    assert_eq!(legacy.status.code(), Some(0), "{legacy:?}");
    let legacy = json(&legacy).expect("JSON envelope");
    assert_eq!(legacy["held"], true);
    assert_eq!(legacy["owner"], Value::Null);
    assert_eq!(legacy["owner_state"], "unknown");
    assert_eq!(legacy["removable"], false);
    let refused = cli(
        repository.path(),
        &["unlock", "--apply", "--format", "json"],
    )
    .expect("gitmonger subprocess");
    assert_eq!(refused.status.code(), Some(5), "{refused:?}");
    assert_eq!(
        json(&refused).expect("JSON envelope")["findings"][0]["code"],
        "repo.gate_lock"
    );
    assert!(lock.is_file(), "a refused unlock removed the lock");

    let Some(payload) = stale_payload().expect("stale payload") else {
        return;
    };
    std::fs::write(&lock, payload).expect("stale lock");
    let preview =
        cli(repository.path(), &["unlock", "--format", "json"]).expect("gitmonger subprocess");
    assert_eq!(preview.status.code(), Some(0), "{preview:?}");
    let preview = json(&preview).expect("JSON envelope");
    assert_eq!(preview["owner_state"], "exited");
    assert_eq!(preview["removable"], true);
    assert_eq!(preview["applied"], false);
    assert!(lock.is_file(), "the preview removed the lock");

    let blocked =
        cli(repository.path(), &["backups", "--prune", "--apply"]).expect("gitmonger subprocess");
    assert_eq!(blocked.status.code(), Some(5), "{blocked:?}");
    let blocked = String::from_utf8_lossy(&blocked.stdout).into_owned()
        + &String::from_utf8_lossy(&blocked.stderr);
    assert!(blocked.contains("gitmonger unlock"), "{blocked}");

    let applied = cli(
        repository.path(),
        &["unlock", "--apply", "--format", "json"],
    )
    .expect("gitmonger subprocess");
    assert_eq!(applied.status.code(), Some(0), "{applied:?}");
    assert_eq!(json(&applied).expect("JSON envelope")["applied"], true);
    assert!(!lock.exists(), "the stale lock is still present");
    let pruned =
        cli(repository.path(), &["backups", "--prune", "--apply"]).expect("gitmonger subprocess");
    assert_eq!(pruned.status.code(), Some(0), "{pruned:?}");
}
