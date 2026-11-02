//! Fault injection at each rollback step of a persistent undo.
//!
//! Undo moves the branch through the concrete Git writer, so these tests
//! inject faults through a `git` wrapper on `PATH`: it fails a chosen
//! `read-tree` checkout or, after the forward checkout, holds the branch lock,
//! adds user dirt or corrupts the index.  Each test runs undo in a child process with the wrapper
//! installed and checks the error and the refs a caller sees afterwards.
#![cfg(unix)]
#![forbid(unsafe_code)]

use std::env;
use std::error::Error as StdError;
use std::fs;
use std::path::Path;
use std::process::Command;

use gitmonger_core::{ApplyOptions, PlanFormat, model};
use gitmonger_fixtures::{GitRepository, blob_fixture};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

const CHILD_ENV: &str = "GITMONGER_UNDO_FAULT_CHILD";
const DIR_ENV: &str = "GITMONGER_UNDO_FAULT_DIR";
const AFTER_ENV: &str = "GITMONGER_UNDO_FAULT_AFTER";
const FAIL_ENV: &str = "GITMONGER_UNDO_FAULT_FAIL";
const REAL_GIT_ENV: &str = "GITMONGER_UNDO_FAULT_REAL_GIT";

/// Counts `read-tree` calls once `$DIR/armed` exists, fails call number
/// `$FAIL`, and after a successful first call locks the branch (`lock`),
/// writes an untracked file (`dirty`) or corrupts the index until the next
/// Git call, which makes the in-process status read fail (`corrupt`). A
/// corrupt index fails that read for root too, unlike an unreadable directory.
const GIT_WRAPPER: &str = r#"#!/bin/sh
REAL="$GITMONGER_UNDO_FAULT_REAL_GIT"
DIR="$GITMONGER_UNDO_FAULT_DIR"
git_dir=""
work_tree=""
previous=""
for arg in "$@"; do
  case "$previous" in
    --git-dir) git_dir="$arg" ;;
    --work-tree) work_tree="$arg" ;;
  esac
  previous="$arg"
done
if [ -n "$git_dir" ] && [ -e "$DIR/index" ]; then
  mv "$DIR/index" "$git_dir/index"
fi
case " $* " in
  *" read-tree "*) ;;
  *) exec "$REAL" "$@" ;;
esac
if [ ! -e "$DIR/armed" ]; then
  exec "$REAL" "$@"
fi
count=$(cat "$DIR/count" 2>/dev/null || echo 0)
count=$((count + 1))
echo "$count" > "$DIR/count"
if [ "$count" -eq "$GITMONGER_UNDO_FAULT_FAIL" ]; then
  echo "injected read-tree failure" >&2
  exit 1
fi
"$REAL" "$@" || exit $?
if [ "$count" -eq 1 ]; then
  case "$GITMONGER_UNDO_FAULT_AFTER" in
    lock)
      branch=$("$REAL" --git-dir "$git_dir" symbolic-ref HEAD)
      : > "$git_dir/$branch.lock"
      ;;
    dirty)
      printf 'user dirt\n' > "$work_tree/user.txt"
      ;;
    corrupt)
      cp "$git_dir/index" "$DIR/index"
      printf 'not an index\n' > "$git_dir/index"
      ;;
  esac
fi
exit 0
"#;

/// Where the wrapper injects its fault.
#[derive(Clone, Copy)]
enum Fault {
    /// The forward checkout of the backup tree fails.
    Checkout,
    /// The branch update fails, then the working-tree restore fails.
    PublicationRestore,
    /// The post-publication state read fails; rollback succeeds.
    State,
    /// The post-publication state check sees dirt; rollback succeeds.
    Postcondition,
    /// The post-publication state check sees dirt, then the working-tree
    /// restore fails.
    PostconditionRestore,
}

impl Fault {
    /// Wrapper `(after, fail)` settings for this fault.
    fn settings(self) -> (&'static str, &'static str) {
        match self {
            Self::Checkout => ("none", "1"),
            Self::PublicationRestore => ("lock", "2"),
            Self::State => ("corrupt", "0"),
            Self::Postcondition => ("dirty", "0"),
            Self::PostconditionRestore => ("dirty", "2"),
        }
    }
}

#[test]
fn undo_checkout_failure_publishes_nothing() -> Result {
    fault_test("undo_checkout_failure_publishes_nothing", Fault::Checkout)
}

#[test]
fn undo_publication_failure_reports_unrestored_working_tree() -> Result {
    fault_test(
        "undo_publication_failure_reports_unrestored_working_tree",
        Fault::PublicationRestore,
    )
}

#[test]
fn undo_state_failure_restores_branch() -> Result {
    fault_test("undo_state_failure_restores_branch", Fault::State)
}

#[test]
fn undo_postcondition_failure_restores_branch_and_keeps_dirt() -> Result {
    fault_test(
        "undo_postcondition_failure_restores_branch_and_keeps_dirt",
        Fault::Postcondition,
    )
}

#[test]
fn undo_postcondition_failure_reports_unrestored_working_tree() -> Result {
    fault_test(
        "undo_postcondition_failure_reports_unrestored_working_tree",
        Fault::PostconditionRestore,
    )
}

fn fault_test(test_name: &str, fault: Fault) -> Result {
    if env::var_os(CHILD_ENV).is_some() {
        return run_fault_child(fault);
    }
    run_wrapped_child(test_name, fault)
}

fn run_wrapped_child(test_name: &str, fault: Fault) -> Result {
    let wrapper_root = tempfile::tempdir()?;
    let wrapper = wrapper_root.path().join("git");
    gitmonger_fixtures::write_executable(&wrapper, GIT_WRAPPER.as_bytes())?;
    let state = tempfile::tempdir()?;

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

    let (after, fail) = fault.settings();
    let output = Command::new(env::current_exe()?)
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD_ENV, "1")
        .env(DIR_ENV, state.path())
        .env(AFTER_ENV, after)
        .env(FAIL_ENV, fail)
        .env(REAL_GIT_ENV, real_git)
        .env("PATH", path)
        .output()?;
    // A filter that matches no test also exits successfully.
    let ran = format!("test {test_name} ... ok");
    if output.status.success() && String::from_utf8_lossy(&output.stdout).contains(&ran) {
        return Ok(());
    }
    Err(format!(
        "wrapped undo child failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
    .into())
}

fn run_fault_child(fault: Fault) -> Result {
    let fixture = blob_fixture()?;
    let repository = fixture.fixture().repository();
    let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
    plan.policy.sign = Some(false);
    let applied = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )?;
    if repository.head_oid()? != applied.head {
        return Err("apply did not leave the branch at the run head".into());
    }
    let refs_before = refs(repository)?;

    let state = env::var_os(DIR_ENV).ok_or("fault state directory is unavailable")?;
    let armed = Path::new(&state).join("armed");
    fs::write(&armed, b"")?;
    let outcome = gitmonger_core::undo(repository.path(), /* write */ true);
    fs::remove_file(&armed)?;
    let Err(error) = outcome else {
        return Err("undo unexpectedly succeeded under an injected fault".into());
    };

    let (code, restore_failed, dirt) = match fault {
        Fault::Checkout => ("repo.checkout", false, false),
        Fault::State => ("repo.status", false, false),
        Fault::PublicationRestore => ("repo.ref_prepare", true, false),
        Fault::Postcondition => ("repo.undo_postcondition", false, true),
        Fault::PostconditionRestore => ("repo.undo_postcondition", true, true),
    };
    if error.code() != code {
        return Err(format!("undo returned {}: {}", error.code(), error.message()).into());
    }
    if refs(repository)? != refs_before {
        return Err(format!(
            "undo left refs changed after {code}: {}\nbefore:\n{refs_before}",
            error.message()
        )
        .into());
    }
    let reports_restore = error.message().contains("cannot restore working tree");
    if reports_restore != restore_failed {
        return Err(format!("restore outcome misreported: {}", error.message()).into());
    }
    if matches!(fault, Fault::Checkout) && !error.message().contains("injected read-tree failure") {
        return Err(format!("checkout failure detail was lost: {}", error.message()).into());
    }
    if error.message().contains("cannot restore branch") {
        return Err(format!("branch rollback failed: {}", error.message()).into());
    }
    let status = repository.git(&["status", "--porcelain"])?;
    let expected_status = if dirt { "?? user.txt\n" } else { "" };
    if status != expected_status {
        return Err(format!("unexpected working copy after rollback: {status:?}").into());
    }
    if dirt && fs::read(repository.path().join("user.txt"))? != b"user dirt\n" {
        return Err("rollback changed the user's untracked file".into());
    }
    Ok(())
}

/// Every ref with its object, one per line.
fn refs(repository: &GitRepository) -> Result<String> {
    Ok(repository.git(&["for-each-ref", "--format=%(objectname) %(refname)"])?)
}
