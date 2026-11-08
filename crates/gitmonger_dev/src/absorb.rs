//! Disposable git-absorb and gitmonger interoperability smoke test.
//!
//! The smoke test owns its repository through `GitRepository`. It never opens
//! or rewrites the caller's repository; the absorb executable is only invoked
//! after the caller explicitly supplies `ABSORB_ENV`.

use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use gitmonger::{ApplyOptions, ApplyReport, GitBackend, Plan, Snapshot, VerifyOptions};
use gitmonger_fixtures::{GIT_LIMITS, GitRepository, Limits};
use serde::Serialize;
use thiserror::Error as ThisError;

/// Environment variable naming the git-absorb executable for the smoke test.
pub const ABSORB_ENV: &str = "GITMONGER_ABSORB_BIN";

const TRUE_EDITOR: &str = "/usr/bin/true";

/// Errors returned by the absorb interoperability smoke test.
#[derive(Debug, ThisError)]
pub enum Error {
    /// The caller did not opt into the external-tool smoke test.
    #[error("set {ABSORB_ENV} to the git-absorb executable")]
    MissingExecutable,
    /// The configured path is not a regular file.
    #[error("{ABSORB_ENV} does not name a regular file: {0}")]
    InvalidExecutable(PathBuf),
    /// The disposable fixture repository could not be created or inspected.
    #[error("fixture operation failed: {0}")]
    Fixture(#[from] gitmonger_fixtures::Error),
    /// The gitmonger read-only backend could not inspect the fixture.
    #[error("repository inspection failed: {0}")]
    Repository(String),
    /// An external command could not be run to completion within its
    /// deadline and output cap, or could not be started.
    #[error("cannot run {command}: {source}")]
    Spawn {
        /// Rendered command name and arguments.
        command: String,
        /// Operating-system failure.
        #[source]
        source: io::Error,
    },
    /// An external command returned a failure status.
    #[error("{command} failed with status {status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}")]
    External {
        /// Rendered command name and arguments.
        command: String,
        /// Process exit code, if the process returned normally.
        status: Option<i32>,
        /// Captured standard output.
        stdout: String,
        /// Captured standard error.
        stderr: String,
    },
    /// The smoke test observed an unexpected interoperability result.
    #[error("P8.3 smoke expectation failed: {0}")]
    Expectation(String),
    /// The gitmonger replay could not be applied.
    #[error("gitmonger apply failed: {0}")]
    Apply(#[from] gitmonger::ApplyError),
    /// The gitmonger verification audit could not be produced.
    #[error("gitmonger verify failed: {0}")]
    Verify(#[from] gitmonger::VerifyError),
}

/// Machine-readable evidence emitted by a successful smoke test.
#[derive(Debug, Serialize)]
pub struct Report {
    /// Configured absorb executable path.
    pub absorb_binary: String,
    /// Absorb executable version output.
    pub absorb_version: String,
    /// Fixture base commit object id.
    pub base: String,
    /// Target commit before absorb rewrites it.
    pub target_before_absorb: String,
    /// Target commit after absorb and autosquash.
    pub absorbed_target: String,
    /// Tree expected from the staged review change.
    pub expected_tree: String,
    /// Head commit produced by gitmonger split.
    pub split_head: String,
    /// Tree observed at the split head.
    pub tree: String,
    /// Subject of the fixup commit emitted by git-absorb.
    pub fixup_subject: String,
    /// Number of generated split units.
    pub split_units: usize,
    /// Number of paths covered by the split plan.
    pub split_paths: usize,
    /// Number of commits audited by verify.
    pub verified_commits: usize,
    /// Number of unsigned signature findings in the isolated fixture.
    pub unsigned_signature_findings: usize,
    /// Whether verify reported a completely clean result.
    pub verification_matches: bool,
    /// Reference names present before persistent split publication.
    pub refs_before: Vec<String>,
    /// Reference names present after persistent split publication.
    pub refs_after: Vec<String>,
    /// Whether every pre-publication reference name remained present.
    pub refs_preserved: bool,
}

/// Run the smoke test using `ABSORB_ENV`.
///
/// # Errors
///
/// Returns `MissingExecutable` when the explicit opt-in variable is absent, or
/// a typed command, fixture, replay, or verification error.
pub fn run_from_env() -> Result<Report, Error> {
    let executable = env::var_os(ABSORB_ENV).ok_or(Error::MissingExecutable)?;
    run(PathBuf::from(executable))
}

/// Run the absorb roundtrip in a newly-created disposable repository.
///
/// All subprocesses receive direct argument vectors. The fixture is removed
/// when this function returns.
///
/// # Errors
///
/// Returns a typed error when the executable is unavailable, a subprocess
/// fails, or any smoke-test invariant is violated.
pub fn run(executable: impl AsRef<Path>) -> Result<Report, Error> {
    let executable = validate_executable(executable.as_ref())?;
    ensure_editor()?;
    let repository = GitRepository::new()?;
    let isolated_global = empty_global_config(&repository)?;
    let absorb_version = run_version(&repository, &executable, &isolated_global)?;
    let seed = seed_repository(&repository)?;
    let absorbed = absorb_roundtrip(&repository, &executable, &isolated_global, &seed.base)?;
    let split = split_roundtrip(&repository, &seed.base, &absorbed)?;

    Ok(Report {
        absorb_binary: executable.display().to_string(),
        absorb_version,
        base: seed.base,
        target_before_absorb: seed.target_before_absorb,
        absorbed_target: absorbed.absorbed_target,
        expected_tree: absorbed.expected_tree,
        split_head: split.split_head,
        tree: split.tree,
        fixup_subject: absorbed.fixup_subject,
        split_units: split.split_units,
        split_paths: split.split_paths,
        verified_commits: split.verified_commits,
        unsigned_signature_findings: split.unsigned_signature_findings,
        verification_matches: split.verification_matches,
        refs_before: split.refs_before,
        refs_after: split.refs_after,
        refs_preserved: split.refs_preserved,
    })
}

struct Seed {
    base: String,
    target_before_absorb: String,
}

struct Absorption {
    absorbed_target: String,
    expected_tree: String,
    fixup_subject: String,
}

struct Replay {
    split_head: String,
    tree: String,
    split_units: usize,
    split_paths: usize,
    verified_commits: usize,
    unsigned_signature_findings: usize,
    verification_matches: bool,
    refs_before: Vec<String>,
    refs_after: Vec<String>,
    refs_preserved: bool,
}

fn validate_executable(path: &Path) -> Result<PathBuf, Error> {
    let metadata =
        std::fs::metadata(path).map_err(|_| Error::InvalidExecutable(path.to_owned()))?;
    ensure(
        metadata.is_file(),
        format!(
            "configured absorb path is not a regular file: {}",
            path.display()
        ),
    )?;
    std::fs::canonicalize(path).map_err(|_| Error::InvalidExecutable(path.to_owned()))
}

fn ensure_editor() -> Result<(), Error> {
    ensure(
        Path::new(TRUE_EDITOR).is_file(),
        format!("{TRUE_EDITOR} is required for non-interactive autosquash"),
    )
}

fn empty_global_config(repository: &GitRepository) -> Result<PathBuf, Error> {
    repository.write_file(".git/gitmonger-empty-global-config", b"")?;
    Ok(repository.path().join(".git/gitmonger-empty-global-config"))
}

fn seed_repository(repository: &GitRepository) -> Result<Seed, Error> {
    repository.write_file("src/a.txt", b"base-a\n")?;
    repository.write_file("docs/b.txt", b"base-b\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;

    repository.write_file("src/a.txt", b"target-a\n")?;
    repository.write_file("docs/b.txt", b"target-b\n")?;
    repository.add_all()?;
    let target_before_absorb = repository.commit_at("target", 1_700_000_001)?;
    Ok(Seed {
        base,
        target_before_absorb,
    })
}

fn absorb_roundtrip(
    repository: &GitRepository,
    executable: &Path,
    isolated_global: &Path,
    base: &str,
) -> Result<Absorption, Error> {
    repository.write_file("src/a.txt", b"review-a\n")?;
    repository.git(&["add", "--", "src/a.txt"])?;
    let expected_tree = repository.git(&["write-tree"])?;
    let expected_tree = expected_tree.trim().to_owned();
    ensure(
        !expected_tree.is_empty(),
        "git write-tree returned an empty tree object id",
    )?;
    let refs_before = refs(repository)?;
    let head_before_dry_run = repository.head_oid()?;
    let status_before_dry_run = repository.git(&["status", "--porcelain"])?;

    let dry_run = run_absorb(
        repository,
        executable,
        isolated_global,
        &["--dry-run", "--base", base],
    )?;
    check_dry_run(
        repository,
        &dry_run,
        &expected_tree,
        &refs_before,
        &head_before_dry_run,
        &status_before_dry_run,
    )?;

    let _actual_absorb = run_absorb(repository, executable, isolated_global, &["--base", base])?;
    let fixup_subject = repository.git(&["log", "-1", "--format=%s"])?;
    let fixup_subject = fixup_subject.trim().to_owned();
    ensure(
        fixup_subject == "fixup! target",
        format!("git-absorb emitted unexpected subject {fixup_subject:?}"),
    )?;

    let rebase_args = ["rebase", "--interactive", "--autosquash", base];
    let mut rebase = isolated_git_command(repository, isolated_global);
    rebase.args(rebase_args);
    let rebase_rendered = format!("git {}", rebase_args.join(" "));
    let _rebase = checked_output(rebase, &rebase_rendered)?;
    let absorbed_target = repository.head_oid()?;
    ensure(
        repository.git(&["log", "-1", "--format=%s"])?.trim() == "target",
        "autosquash did not restore the target subject",
    )?;
    ensure(
        repository.tree_oid("HEAD")? == expected_tree,
        "absorb and autosquash did not restore the staged target tree",
    )?;
    Ok(Absorption {
        absorbed_target,
        expected_tree,
        fixup_subject,
    })
}

fn check_dry_run(
    repository: &GitRepository,
    dry_run: &Output,
    expected_tree: &str,
    refs_before: &[String],
    head_before: &str,
    status_before: &str,
) -> Result<(), Error> {
    ensure(
        combined_output(dry_run).contains("would have committed"),
        "git-absorb --dry-run did not report its proposed fixup",
    )?;
    ensure(
        repository.head_oid()? == head_before,
        "git-absorb --dry-run moved HEAD",
    )?;
    ensure(
        refs(repository)? == refs_before,
        "git-absorb --dry-run changed references",
    )?;
    ensure(
        repository.git(&["write-tree"])?.trim() == expected_tree,
        "git-absorb --dry-run changed the index",
    )?;
    ensure(
        repository.git(&["status", "--porcelain"])? == status_before,
        "git-absorb --dry-run changed worktree status",
    )
}

fn split_roundtrip(
    repository: &GitRepository,
    base: &str,
    absorbed: &Absorption,
) -> Result<Replay, Error> {
    let backend = GitBackend::open(repository.path())
        .map_err(|error| Error::Repository(error.to_string()))?;
    let snapshot = backend
        .inspect("HEAD", "auto")
        .map_err(|error| Error::Repository(error.to_string()))?;
    let (mut plan, split_units, split_paths) = directory_plan(&snapshot)?;
    plan.policy.sign = Some(false);

    let refs_before = refs(repository)?;
    let applied = gitmonger::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )?;
    let split_head = check_apply(
        repository,
        &applied,
        split_units,
        split_paths,
        &absorbed.expected_tree,
    )?;
    let (verified_commits, unsigned_signature_findings, verification_matches) = check_verification(
        repository,
        base,
        &split_head,
        &absorbed.absorbed_target,
        &absorbed.expected_tree,
        split_units,
        split_paths,
    )?;
    let (refs_after, refs_preserved) =
        check_final(repository, &absorbed.expected_tree, &refs_before)?;
    Ok(Replay {
        split_head,
        tree: absorbed.expected_tree.clone(),
        split_units,
        split_paths,
        verified_commits,
        unsigned_signature_findings,
        verification_matches,
        refs_before,
        refs_after,
        refs_preserved,
    })
}

fn directory_plan(snapshot: &Snapshot) -> Result<(Plan, usize, usize), Error> {
    let plan =
        gitmonger::directory(snapshot).map_err(|error| Error::Repository(error.to_string()))?;
    let split_units = plan.units.len();
    let split_paths = plan
        .units
        .iter()
        .map(|unit| unit.paths.len())
        .sum::<usize>();
    ensure(
        split_units == 2,
        format!("expected 2 split units, got {split_units}"),
    )?;
    ensure(
        split_paths == 2,
        format!("expected 2 split paths, got {split_paths}"),
    )?;
    Ok((plan, split_units, split_paths))
}

fn check_apply(
    repository: &GitRepository,
    applied: &ApplyReport,
    split_units: usize,
    split_paths: usize,
    expected_tree: &str,
) -> Result<String, Error> {
    ensure(
        applied.summary.units == split_units,
        format!(
            "apply reported {} units for a {split_units}-unit plan",
            applied.summary.units
        ),
    )?;
    ensure(
        applied.summary.paths == split_paths,
        format!(
            "apply reported {} paths for a {split_paths}-path plan",
            applied.summary.paths
        ),
    )?;
    ensure(
        applied.commits.len() == split_units,
        format!(
            "apply emitted {} commits for a {split_units}-unit plan",
            applied.commits.len()
        ),
    )?;
    ensure(
        applied.tree == expected_tree,
        format!(
            "gitmonger tree {} differs from expected staged tree {expected_tree}",
            applied.tree
        ),
    )?;
    let split_head = applied.head.clone();
    ensure(
        repository.head_oid()? == split_head,
        "persistent apply did not leave HEAD at its reported split head",
    )?;
    ensure(
        repository.tree_oid("HEAD")? == expected_tree,
        "persistent apply left a different HEAD tree",
    )?;
    ensure(
        repository.git(&["write-tree"])?.trim() == expected_tree,
        "persistent apply left a different index tree",
    )?;
    Ok(split_head)
}

fn check_verification(
    repository: &GitRepository,
    base: &str,
    split_head: &str,
    absorbed_target: &str,
    expected_tree: &str,
    split_units: usize,
    split_paths: usize,
) -> Result<(usize, usize, bool), Error> {
    let range = format!("{base}..{split_head}");
    let verification = gitmonger::verify(
        repository.path(),
        &range,
        absorbed_target,
        &VerifyOptions::default(),
    )?;
    let unsigned_signature_findings = verification
        .findings
        .iter()
        .filter(|finding| finding.code == "verify.signature")
        .count();
    let unexpected_verify_findings = verification
        .findings
        .iter()
        .filter(|finding| finding.code != "verify.signature")
        .map(|finding| finding.code.as_str())
        .collect::<Vec<_>>();
    ensure(
        unexpected_verify_findings.is_empty(),
        format!("unexpected verify findings: {unexpected_verify_findings:?}"),
    )?;
    ensure(
        verification.summary.units == split_units,
        format!(
            "verify audited {} commits instead of {split_units}",
            verification.summary.units
        ),
    )?;
    ensure(
        verification.summary.paths == split_paths,
        format!(
            "verify reported {} paths instead of {split_paths}",
            verification.summary.paths
        ),
    )?;
    ensure(
        verification.commits.len() == split_units,
        format!(
            "verify returned {} commits instead of {split_units}",
            verification.commits.len()
        ),
    )?;
    ensure(
        verification.tree == expected_tree,
        format!(
            "verify tree {} differs from expected staged tree {expected_tree}",
            verification.tree
        ),
    )?;
    ensure(
        unsigned_signature_findings == split_units,
        format!(
            "expected {split_units} isolated unsigned signature findings, got {unsigned_signature_findings}"
        ),
    )?;
    ensure(
        verification
            .commits
            .iter()
            .all(|commit| commit.signature == 'N'),
        "isolated unsigned split returned a different signature status",
    )?;
    ensure(
        !verification.matches,
        "unsigned isolated fixture unexpectedly passed signature verification",
    )?;
    Ok((
        verification.commits.len(),
        unsigned_signature_findings,
        verification.matches,
    ))
}

fn check_final(
    repository: &GitRepository,
    expected_tree: &str,
    refs_before: &[String],
) -> Result<(Vec<String>, bool), Error> {
    ensure(
        repository
            .git(&["status", "--porcelain"])?
            .trim()
            .is_empty(),
        "final fixture worktree is dirty",
    )?;
    ensure(
        repository.git(&["symbolic-ref", "--short", "HEAD"])?.trim() == "main",
        "persistent apply left the fixture detached or on another branch",
    )?;
    ensure(
        repository.tree_oid("HEAD")? == expected_tree,
        "final fixture tree differs from expected staged tree",
    )?;

    let refs_after = refs(repository)?;
    let refs_preserved = refs_before
        .iter()
        .all(|reference| refs_after.contains(reference));
    ensure(
        refs_preserved,
        "persistent apply removed a pre-existing fixture reference",
    )?;
    ensure(
        refs_after.iter().all(|reference| {
            reference == "refs/heads/main" || reference.starts_with("refs/gitmonger/")
        }),
        format!("persistent apply created an unexpected reference: {refs_after:?}"),
    )?;
    Ok((refs_after, refs_preserved))
}

fn run_version(
    repository: &GitRepository,
    executable: &Path,
    isolated_global: &Path,
) -> Result<String, Error> {
    let mut command = isolated_tool_command(repository, executable, isolated_global);
    command.arg("--version");
    let rendered = format!("{} --version", executable.display());
    let output = checked_output(command, &rendered)?;
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    ensure(
        !version.is_empty(),
        format!("{rendered} returned no version on stdout"),
    )?;
    Ok(version)
}

fn run_absorb(
    repository: &GitRepository,
    executable: &Path,
    isolated_global: &Path,
    args: &[&str],
) -> Result<Output, Error> {
    let mut command = isolated_tool_command(repository, executable, isolated_global);
    command.args(args);
    let rendered = format!("{} {}", executable.display(), args.join(" "));
    checked_output(command, &rendered)
}

fn isolated_tool_command(
    repository: &GitRepository,
    executable: &Path,
    isolated_global: &Path,
) -> Command {
    let mut command = Command::new(executable);
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(repository.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", isolated_global)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", TRUE_EDITOR)
        .env("GIT_SEQUENCE_EDITOR", TRUE_EDITOR)
        .env("LC_ALL", "C")
        .env("TZ", "UTC");
    command
}

fn isolated_git_command(repository: &GitRepository, isolated_global: &Path) -> Command {
    isolated_tool_command(repository, Path::new("git"), isolated_global)
}

fn checked_output(command: Command, rendered: &str) -> Result<Output, Error> {
    checked_output_within(command, rendered, GIT_LIMITS)
}

/// Run `command` under `limits`, which kill it at the deadline or output cap.
fn checked_output_within(
    mut command: Command,
    rendered: &str,
    limits: Limits,
) -> Result<Output, Error> {
    let output =
        gitmonger_fixtures::capture(&mut command, limits, b"").map_err(|source| Error::Spawn {
            command: rendered.to_owned(),
            source,
        })?;
    if output.status.success() {
        return Ok(output);
    }
    Err(Error::External {
        command: rendered.to_owned(),
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn refs(repository: &GitRepository) -> Result<Vec<String>, Error> {
    let output = repository.git(&["for-each-ref", "--format=%(refname)"])?;
    let mut references = output
        .lines()
        .map(str::trim)
        .filter(|reference| !reference.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    references.sort_unstable();
    Ok(references)
}

fn combined_output(output: &Output) -> String {
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    combined
}

fn ensure(condition: bool, message: impl Into<String>) -> Result<(), Error> {
    if condition {
        Ok(())
    } else {
        Err(Error::Expectation(message.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Snapshot of a commit that adds `paths` on top of a seed commit.
    fn snapshot_adding(
        paths: &[&str],
    ) -> Result<(GitRepository, Snapshot), Box<dyn std::error::Error>> {
        let repository = GitRepository::new()?;
        repository.write_file("seed.txt", b"seed\n")?;
        repository.add_all()?;
        repository.commit_at("seed", 1_700_000_000)?;
        for path in paths {
            repository.write_file(path, b"content\n")?;
        }
        repository.add_all()?;
        repository.commit_at("change", 1_700_000_001)?;
        let snapshot = GitBackend::open(repository.path())?.inspect("HEAD", "auto")?;
        Ok((repository, snapshot))
    }

    fn refusal(paths: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
        let (_repository, snapshot) = snapshot_adding(paths)?;
        match directory_plan(&snapshot) {
            Err(Error::Expectation(message)) => Ok(message),
            other => Err(format!("unexpected result: {other:?}").into()),
        }
    }

    #[test]
    fn directory_plan_counts_two_units_of_one_path() -> TestResult {
        let (_repository, snapshot) = snapshot_adding(&["alpha/a.txt", "beta/b.txt"])?;
        let (plan, units, paths) = directory_plan(&snapshot)?;
        if (plan.units.len(), units, paths) != (2, 2, 2) {
            return Err(format!("got {} units, {units}, {paths}", plan.units.len()).into());
        }
        Ok(())
    }

    #[test]
    fn directory_plan_refuses_a_single_unit() -> TestResult {
        let message = refusal(&["alpha/a.txt"])?;
        if message != "expected 2 split units, got 1" {
            return Err(message.into());
        }
        Ok(())
    }

    #[test]
    fn checked_output_kills_a_command_at_its_deadline() -> TestResult {
        let limits = Limits {
            timeout: std::time::Duration::from_millis(200),
            max_output_bytes: 1024,
        };
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let started = std::time::Instant::now();
        match checked_output_within(command, "sleep 30", limits) {
            Err(Error::Spawn { source, .. }) if source.kind() == io::ErrorKind::TimedOut => {}
            other => return Err(format!("unexpected result: {other:?}").into()),
        }
        if started.elapsed() >= std::time::Duration::from_secs(10) {
            return Err(format!("killed after {:?}", started.elapsed()).into());
        }
        Ok(())
    }

    #[test]
    fn checked_output_refuses_output_over_its_cap() -> TestResult {
        let limits = Limits {
            timeout: std::time::Duration::from_secs(30),
            max_output_bytes: 1024,
        };
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 65536 /dev/zero"]);
        match checked_output_within(command, "flood", limits) {
            Err(Error::Spawn { command, .. }) if command == "flood" => Ok(()),
            other => Err(format!("unexpected result: {other:?}").into()),
        }
    }

    #[test]
    fn directory_plan_refuses_extra_paths() -> TestResult {
        let message = refusal(&["alpha/a.txt", "alpha/c.txt", "beta/b.txt"])?;
        if message != "expected 2 split paths, got 3" {
            return Err(message.into());
        }
        Ok(())
    }
}
