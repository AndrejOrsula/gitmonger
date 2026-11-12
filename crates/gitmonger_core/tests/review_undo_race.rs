//! Recovery regressions for an undo compare-and-swap race.
#![cfg(unix)]
#![forbid(unsafe_code)]

use std::env;
use std::error::Error as StdError;
use std::path::Path;
use std::process::Command;

use gitmonger_core::ApplyOptions;
use gitmonger_core::model::{Meta, Plan, Policy, Timestamps, Unit};
use gitmonger_fixtures::GitRepository;

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

const CHILD_ENV: &str = "GITMONGER_UNDO_RACE_CHILD";
const MARKER_ENV: &str = "GITMONGER_UNDO_RACE_MARKER";
const TARGET_ENV: &str = "GITMONGER_UNDO_RACE_TARGET";
const REAL_GIT_ENV: &str = "GITMONGER_UNDO_RACE_REAL_GIT";

const GIT_WRAPPER: &str = r#"#!/bin/sh
REAL="$GITMONGER_UNDO_RACE_REAL_GIT"
"$REAL" "$@"
status=$?
if [ "$status" -eq 0 ]; then
  case " $* " in
    *" read-tree "*)
      if [ ! -e "$GITMONGER_UNDO_RACE_MARKER" ]; then
        touch "$GITMONGER_UNDO_RACE_MARKER"
        git_dir=""
        previous=""
        for arg in "$@"; do
          if [ "$previous" = "--git-dir" ]; then
            git_dir="$arg"
          fi
          previous="$arg"
        done
        branch=$("$REAL" --git-dir "$git_dir" symbolic-ref HEAD)
        run=$("$REAL" --git-dir "$git_dir" rev-parse "$branch")
        target="$GITMONGER_UNDO_RACE_TARGET"
        if [ "$target" = "backup" ]; then
          target=$("$REAL" --git-dir "$git_dir" for-each-ref --sort=-refname --format='%(objectname)' refs/gitmonger/backup/ | head -n 1)
        elif [ "$target" = "other" ]; then
          target=$("$REAL" --git-dir "$git_dir" rev-parse "$run^")
        fi
        "$REAL" --git-dir "$git_dir" update-ref "$branch" "$target" "$run"
      fi
      ;;
  esac
fi
exit "$status"
"#;

#[test]
fn undo_preserves_external_backup_selection_after_prepare_race() -> Result {
    if env::var_os(CHILD_ENV).is_some() {
        return run_race_child("backup");
    }
    run_wrapped_child(
        "undo_preserves_external_backup_selection_after_prepare_race",
        "backup",
    )
}

#[test]
fn undo_preserves_external_other_selection_after_prepare_race() -> Result {
    if env::var_os(CHILD_ENV).is_some() {
        return run_race_child("other");
    }
    run_wrapped_child(
        "undo_preserves_external_other_selection_after_prepare_race",
        "other",
    )
}

#[test]
fn undo_without_external_move_restores_source() -> Result {
    let (repository, target, plan) = split_repository()?;
    let applied = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )?;
    let undone = gitmonger_core::undo(repository.path(), /* write */ true)?;
    if !undone.applied || undone.to != target || repository.head_oid()? != target {
        return Err("healthy undo did not restore the source head".into());
    }
    if !repository.git(&["status", "--porcelain"])?.is_empty() {
        return Err("healthy undo left the working copy dirty".into());
    }
    if applied.head == target {
        return Err("healthy undo fixture did not create a replay commit".into());
    }
    Ok(())
}

fn run_wrapped_child(test_name: &str, target: &str) -> Result {
    let wrapper_root = tempfile::tempdir()?;
    let wrapper = wrapper_root.path().join("git");
    let marker = wrapper_root.path().join("moved");
    gitmonger_fixtures::write_executable(&wrapper, GIT_WRAPPER.as_bytes())?;

    let real_git =
        env::split_paths(&env::var_os("PATH").ok_or("PATH is unavailable while locating Git")?)
            .map(|directory| directory.join("git"))
            .find(|candidate| candidate.is_file())
            .ok_or("could not locate Git before installing the wrapper")?;
    let mut path_entries = vec![wrapper_root.path().to_owned()];
    path_entries.extend(env::split_paths(
        &env::var_os("PATH").ok_or("PATH is unavailable while building the wrapper PATH")?,
    ));
    let path = env::join_paths(path_entries)?;

    let output = Command::new(env::current_exe()?)
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD_ENV, "1")
        .env(MARKER_ENV, &marker)
        .env(TARGET_ENV, target)
        .env(REAL_GIT_ENV, real_git)
        .env("PATH", path)
        .output()?;
    // A filter that matches nothing also exits 0, so require the line that
    // shows the named test ran.
    let ran = format!("test {test_name} ... ok");
    if output.status.success() && String::from_utf8_lossy(&output.stdout).contains(&ran) {
        return Ok(());
    }
    Err(format!(
        "wrapped undo child failed or did not run with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
    .into())
}

fn run_race_child(selection: &str) -> Result {
    let (repository, _target, plan) = split_repository()?;
    let applied = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )?;
    let backup_ref = applied.backup_ref.as_deref().ok_or("missing backup ref")?;
    let backup = repository
        .git(&["rev-parse", backup_ref])?
        .trim()
        .to_owned();
    let external = if selection == "backup" {
        backup
    } else {
        plan.meta.base
    };
    let Err(error) = gitmonger_core::undo(repository.path(), /* write */ true) else {
        return Err("raced undo unexpectedly succeeded".into());
    };
    if error.code() != "repo.ref_prepare" {
        return Err(format!("raced undo used code {}", error.code()).into());
    }
    if !error
        .message()
        .contains("ref left untouched; working tree not moved back from backup ")
    {
        return Err("raced undo lost its concurrent-state context".into());
    }
    if repository.head_oid()? != external {
        return Err(format!(
            "raced undo changed external branch selection to {}",
            repository.head_oid()?
        )
        .into());
    }
    if !Path::new(&env::var_os(MARKER_ENV).ok_or("race marker is unavailable")?).exists() {
        return Err("Git wrapper did not inject the external branch move".into());
    }
    if selection == "backup" && !repository.git(&["status", "--porcelain"])?.is_empty() {
        return Err("backup selection left the working copy dirty".into());
    }
    Ok(())
}

fn split_repository() -> Result<(GitRepository, String, Plan)> {
    let repository = GitRepository::new()?;
    repository.write_file("a.txt", b"base\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("a.txt", b"target\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    let plan = Plan {
        meta: Meta {
            target: target.clone(),
            base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: Policy {
            sign: Some(false),
            ..Policy::default()
        },
        units: vec![Unit {
            message: "split target".to_owned(),
            body: None,
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }],
    };
    Ok((repository, target, plan))
}
