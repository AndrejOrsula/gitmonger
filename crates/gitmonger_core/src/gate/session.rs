//! Runs the check on each commit and restores the original checkout.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gitmonger_vcs::{BackendError, CheckoutState, Signature, VcsBackend};
use serde::Serialize;

use crate::{Finding, Severity};

use super::{CacheMode, GateOptions, GateStage, cache, languages, probe, process};

static TARGET_DIR_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A commit and its changed paths for one check.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GateCommit {
    /// Which commit this check runs on.
    pub stage: GateStage,
    /// Commit object id to check out.
    pub oid: String,
    /// Root tree object id used by the cache.
    pub tree: String,
    /// Paths added or changed by this unit, compared with the files the command used.
    pub paths: Vec<String>,
}

/// A fresh or saved command result.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct GateRun {
    /// Which commit this result describes.
    pub stage: GateStage,
    /// Commit object id that was checked out.
    pub oid: String,
    /// Root tree object id used by the cache.
    pub tree: String,
    /// Whether this result came from the repository cache.
    pub cached: bool,
    /// Command result. For source checks, see
    /// [`Self::probe_results`].
    pub result: Option<process::ProcessResult>,
    /// Raw results from language-specific source checks.
    pub probe_results: Vec<process::ProcessResult>,
    /// Source paths retained for this result.
    pub evidence: Vec<cache::SourceEvidence>,
}

/// Findings, command results and whether the original checkout was restored.
#[must_use]
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct GateReport {
    /// Problems from commands, source checks, caching or checkout restoration.
    pub findings: Vec<Finding>,
    /// Fresh and saved results in run order.
    pub runs: Vec<GateRun>,
    /// Untracked or ignored files left by the command or source checks.
    pub untracked: Vec<PathBuf>,
    /// Whether the original checkout was restored successfully.
    pub restored: bool,
    #[serde(skip)]
    resource_failure: bool,
}

impl GateReport {
    /// Return the public process exit classification for this report.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        if self.resource_failure {
            5
        } else {
            super::exit_code(&self.findings)
        }
    }
}

/// Run the command on the base, target and each unit commit in order.
///
/// The caller holds the session lock. After each run, it checks and tries to
/// restore the original checkout, even if the command or a source check fails.
/// It saves cache entries only after restoration succeeds. Cache use is disabled
/// with a `gate.cache_read` warning if host or build settings cannot be checked.
pub fn execute<B: VcsBackend>(
    backend: &mut B,
    commits: &[GateCommit],
    options: &GateOptions,
    cache_actor: Option<&Signature>,
) -> GateReport {
    // A first interrupt stops the current command; restoration still completes.
    let _section = crate::process::interrupt::Section::enter();
    let mut report = GateReport::default();
    if !reserve_report(&mut report, commits) {
        return report;
    }

    let argv_hash = match super::argv_hash(&options.argv) {
        Ok(hash) => hash,
        Err(error) => {
            push_backend_finding(&mut report, &error);
            return report;
        }
    };
    let work_dir = match backend.work_dir() {
        Ok(path) => path,
        Err(error) => {
            push_backend_finding(&mut report, &error);
            return report;
        }
    };
    let original = match backend.checkout_state() {
        Ok(state) => state,
        Err(error) => {
            push_backend_finding(&mut report, &error);
            return report;
        }
    };
    if let Err(error) = check_branch(backend, &original) {
        push_backend_finding(&mut report, &error);
        return report;
    }

    let host = session_cache_host(options, &work_dir, &mut report);

    let (target_dir, target_dir_error) = if super::rust::can_isolate_target_dir(&options.argv) {
        match IsolatedTargetDir::create() {
            Ok(target_dir) => (Some(target_dir), None),
            Err(error) => (
                None,
                Some(format!(
                    "could not create private Cargo target directory: {error}"
                )),
            ),
        }
    } else if super::rust::is_cargo_gate(&options.argv) {
        (
            None,
            Some(
                "Cargo target directory is selected by command-line target/config settings; attribution is incomplete"
                    .to_owned(),
            ),
        )
    } else {
        (None, None)
    };

    let mut coordinator = Coordinator {
        backend,
        report,
        options,
        argv_hash,
        host,
        work_dir,
        original: original.clone(),
        pending_cache: Vec::new(),
        target_dir,
        target_dir_error,
        expected_state: original.clone(),
        unsafe_restore: false,
    };
    let cache_enabled = coordinator.host.is_some() && cache_actor.is_some();
    if cache_enabled
        && coordinator
            .pending_cache
            .try_reserve_exact(commits.len())
            .is_err()
    {
        push_resource_finding(
            &mut coordinator.report,
            "could not reserve space for saved check results",
        );
        restore_original(
            coordinator.backend,
            &coordinator.original,
            &mut coordinator.report,
        );
        return coordinator.report;
    }
    coordinator.run(commits, cache_actor)
}

struct Coordinator<'a, B> {
    backend: &'a mut B,
    report: GateReport,
    options: &'a GateOptions,
    argv_hash: String,
    /// Host and build settings; `None` disables cache reads and writes.
    host: Option<cache::HostFingerprint>,
    work_dir: PathBuf,
    original: CheckoutState,
    pending_cache: Vec<(String, cache::CacheEntry)>,
    target_dir: Option<IsolatedTargetDir>,
    target_dir_error: Option<String>,
    expected_state: CheckoutState,
    unsafe_restore: bool,
}

impl<B: VcsBackend> Coordinator<'_, B> {
    fn run(mut self, commits: &[GateCommit], cache_actor: Option<&Signature>) -> GateReport {
        for commit in commits {
            if !self.run_commit(commit, cache_actor) {
                break;
            }
        }
        // An interrupt after the last check passed still keeps the caller from
        // publishing the series.
        record_pending_interrupt(&mut self.report, "interrupted after the checks ran");
        if self.unsafe_restore {
            self.report.restored = false;
        } else {
            restore_original(self.backend, &self.original, &mut self.report);
        }
        if !self.unsafe_restore
            && self.report.restored
            && let Some(actor) = cache_actor
        {
            write_pending_cache(self.backend, actor, self.pending_cache, &mut self.report);
        }
        // Restoration and cache publication must finish even after a signal.
        // Poll again after cleanup so a request arriving during restoration
        // cannot leave a successful report paired with an interrupted CLI exit.
        record_pending_interrupt(
            &mut self.report,
            "interrupted while restoring the original checkout",
        );
        self.report
    }

    fn run_commit(&mut self, commit: &GateCommit, cache_actor: Option<&Signature>) -> bool {
        let findings_start = self.report.findings.len();
        if crate::process::interrupt::requested().is_some() {
            push_interrupted_finding(
                &mut self.report,
                commit.stage.unit(),
                "interrupted before this check ran",
            );
            return false;
        }
        if let Err(error) = check_branch(self.backend, &self.original) {
            push_backend_finding(&mut self.report, &error);
            return false;
        }
        if let Err(error) = checkout_for_gate(self.backend, commit, &self.expected_state) {
            push_backend_finding(&mut self.report, &error);
            self.mark_unsafe_if_checkout_changed();
            return false;
        }

        let run = self.obtain_run(commit);
        if let Err(error) = check_gate_head(self.backend, &commit.oid) {
            push_backend_finding(&mut self.report, &error);
            self.unsafe_restore = true;
            push_run(&mut self.report, run);
            return false;
        }
        let raw_success = run
            .result
            .as_ref()
            .is_some_and(|result| result.status.success);
        let dirty_ok =
            inspect_and_restore_dirty(self.backend, &commit.oid, &commit.stage, &mut self.report);
        let mut stopped = !dirty_ok;
        if let Err(error) = check_gate_head(self.backend, &commit.oid) {
            push_backend_finding(&mut self.report, &error);
            self.unsafe_restore = true;
            stopped = true;
        }
        if dirty_ok
            && !stopped
            && let Err(error) = check_branch(self.backend, &self.original)
        {
            push_backend_finding(&mut self.report, &error);
            stopped = true;
        }

        let stage_findings = self.report.findings.get(findings_start..);
        let unit_failed =
            stage_findings.is_some_and(|findings| report_has_stage_error(findings, &commit.stage));
        // Reordering units cannot fix a check that ran out of time or was
        // interrupted, and an interrupt stops the series even with keep-going.
        let has_code = |code: &str| {
            stage_findings
                .is_some_and(|findings| findings.iter().any(|finding| finding.code == code))
        };
        let timed_out = has_code("gate.timeout");
        let interrupted = has_code("gate.interrupted");
        if self.report.resource_failure {
            stopped = true;
        }
        self.maybe_cache(
            commit,
            &run,
            raw_success,
            unit_failed,
            cache_actor,
            &mut stopped,
        );
        push_run(&mut self.report, run);
        if stopped || interrupted {
            return false;
        }
        if is_baseline(&commit.stage) {
            if unit_failed {
                return false;
            }
        } else if unit_failed {
            if !timed_out && !interrupted {
                push_finding(
                    &mut self.report,
                    Finding {
                        code: "gate.repair_hint".into(),
                        severity: Severity::Warn,
                        path: None,
                        unit: commit.stage.unit(),
                        message: repair_hint(&commit.stage).into(),
                    },
                );
            }
            if !self.options.keep_going {
                return false;
            }
        }
        self.expected_state = CheckoutState {
            head: commit.oid.clone(),
            branch: None,
        };
        !self.report.resource_failure
    }

    fn mark_unsafe_if_checkout_changed(&mut self) {
        match self.backend.checkout_state() {
            Ok(state) if state == self.expected_state => {}
            Ok(_) | Err(_) => self.unsafe_restore = true,
        }
    }

    fn obtain_run(&mut self, commit: &GateCommit) -> GateRun {
        if self.options.cache == CacheMode::Use
            && let Some(host) = self.host.as_ref()
            && let Some(entry) = read_cache(
                self.backend,
                commit,
                &self.argv_hash,
                host,
                &mut self.report,
            )
            .filter(|entry| cache_covers_paths(&entry.evidence, &commit.paths))
        {
            return cached_run(commit, entry, &mut self.report);
        }
        run_process(
            &self.work_dir,
            self.options,
            commit,
            self.target_dir.as_ref().map(|target| target.path.as_path()),
            self.target_dir_error.as_deref(),
            &mut self.report,
        )
    }

    fn maybe_cache(
        &mut self,
        commit: &GateCommit,
        run: &GateRun,
        raw_success: bool,
        unit_failed: bool,
        cache_actor: Option<&Signature>,
        stopped: &mut bool,
    ) {
        if *stopped
            || unit_failed
            || !raw_success
            || run.cached
            || self.options.cache != CacheMode::Use
            || cache_actor.is_none()
        {
            return;
        }
        let Some(host) = self.host.clone() else {
            return;
        };
        let Some(result) = run.result.clone() else {
            return;
        };
        let Some(date) = cache_date() else {
            push_cache_write_warning(&mut self.report, "cache clock is before the Unix epoch");
            return;
        };
        let entry = cache::new(
            self.argv_hash.clone(),
            host,
            date,
            result,
            run.evidence.clone(),
        );
        if self.pending_cache.try_reserve(1).is_err() {
            push_resource_finding(
                &mut self.report,
                "could not reserve space for a saved check result",
            );
            *stopped = true;
        } else {
            self.pending_cache.push((commit.tree.clone(), entry));
        }
    }
}

fn repair_hint(stage: &GateStage) -> &'static str {
    match stage {
        GateStage::Descendant { .. } => {
            "inspect the preserved descendant commit and rerun the gate"
        }
        GateStage::Base | GateStage::Target | GateStage::Unit { .. } => {
            "consider moving dependencies earlier or merging this unit with a later unit, then rerun the gate"
        }
    }
}

fn run_process(
    work_dir: &Path,
    options: &GateOptions,
    commit: &GateCommit,
    target_dir: Option<&Path>,
    target_dir_error: Option<&str>,
    report: &mut GateReport,
) -> GateRun {
    let before = probe::capture_before_with_target_dir(
        work_dir,
        &options.argv,
        target_dir,
        target_dir_error,
        options.timeout.unwrap_or(process::DEFAULT_PROBE_TIMEOUT),
    );
    match process::run_with_target_dir(work_dir, &options.argv, target_dir, options.timeout) {
        Ok(supervised) => {
            if supervised.orphaned {
                push_orphaned_output_warning(report, &commit.stage);
            }
            let result = supervised.result;
            // A command that exits just as its deadline is enforced still
            // ran past the limit; never let that race read as a pass.
            let success = result.status.success && !supervised.timed_out && !supervised.interrupted;
            let mut evidence = Vec::new();
            let mut probe_results = Vec::new();
            if success {
                let outcome = probe::finish_with_timeout(
                    before,
                    work_dir,
                    &options.argv,
                    &commit.paths,
                    options.timeout.unwrap_or(process::DEFAULT_PROBE_TIMEOUT),
                );
                evidence = outcome.evidence;
                probe_results = outcome.results;
                let mut findings = outcome.findings;
                attach_unit(&mut findings, commit.stage.unit());
                append_findings(report, findings);
            } else if supervised.interrupted {
                push_interrupted_finding(
                    report,
                    commit.stage.unit(),
                    "check interrupted, its process group was killed",
                );
            } else if supervised.timed_out {
                push_timeout_findings(report, &commit.stage, options.timeout);
            } else {
                push_failure_finding(report, &commit.stage, &result);
            }
            GateRun {
                stage: commit.stage.clone(),
                oid: commit.oid.clone(),
                tree: commit.tree.clone(),
                cached: false,
                result: Some(result),
                probe_results,
                evidence,
            }
        }
        Err(error) => {
            push_process_error(report, &commit.stage, &error);
            GateRun {
                stage: commit.stage.clone(),
                oid: commit.oid.clone(),
                tree: commit.tree.clone(),
                cached: false,
                result: None,
                probe_results: Vec::new(),
                evidence: Vec::new(),
            }
        }
    }
}

struct IsolatedTargetDir {
    path: PathBuf,
}

impl IsolatedTargetDir {
    fn create() -> io::Result<Self> {
        let parent = std::env::temp_dir();
        for _ in 0..64 {
            let sequence = TARGET_DIR_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(
                "gitmonger-cargo-target-{}-{sequence}",
                std::process::id()
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique target directory",
        ))
    }
}

impl Drop for IsolatedTargetDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), %error, "could not clean up private Cargo target directory");
        }
    }
}

fn reserve_report(report: &mut GateReport, commits: &[GateCommit]) -> bool {
    let mut finding_capacity = commits.len().saturating_mul(4);
    for commit in commits {
        finding_capacity = finding_capacity.saturating_add(commit.paths.len().saturating_mul(2));
    }
    if report.runs.try_reserve_exact(commits.len()).is_err()
        || report.findings.try_reserve(finding_capacity).is_err()
    {
        push_resource_finding(report, "not enough space for the check report");
        return false;
    }
    true
}

fn checkout_for_gate<B: VcsBackend>(
    backend: &mut B,
    commit: &GateCommit,
    expected: &CheckoutState,
) -> Result<(), BackendError> {
    let state = backend.checkout_state()?;
    if state != *expected {
        return Err(BackendError::new(
            "repo.head_changed",
            format!(
                "HEAD changed before `{}`: expected `{}` ({:?}), found `{}` ({:?})",
                commit.stage_name(),
                expected.head,
                expected.branch,
                state.head,
                state.branch
            ),
        ));
    }
    backend.checkout(&commit.oid)?;
    let state = backend.checkout_state()?;
    if state.head != commit.oid || state.branch.is_some() {
        return Err(BackendError::new(
            "repo.head_changed",
            format!(
                "checkout did not leave detached `{}` at `{}`",
                commit.stage_name(),
                commit.oid
            ),
        ));
    }
    Ok(())
}

fn inspect_and_restore_dirty<B: VcsBackend>(
    backend: &mut B,
    commit: &str,
    stage: &GateStage,
    report: &mut GateReport,
) -> bool {
    let dirty = match backend.dirtied_against(commit) {
        Ok(dirty) => dirty,
        Err(error) => {
            push_backend_finding(report, &error);
            return false;
        }
    };
    append_untracked(report, &dirty.untracked, stage.unit());
    let mut clean = true;
    if !dirty.tracked.is_empty() {
        for path in &dirty.tracked {
            push_finding(
                report,
                Finding {
                    code: "gate.dirtied_working_copy".into(),
                    severity: Severity::Error,
                    path: Some(path.to_string_lossy().into_owned()),
                    unit: stage.unit(),
                    message: format!("check changed tracked path `{}`", path.to_string_lossy()),
                },
            );
        }
        if let Err(error) = backend.restore_tracked(commit, &dirty.tracked) {
            push_backend_finding(report, &error);
            clean = false;
        }
        match backend.dirtied_against(commit) {
            Ok(after) => {
                append_untracked(report, &after.untracked, stage.unit());
                if !after.tracked.is_empty() {
                    clean = false;
                    for path in after.tracked {
                        push_finding(
                            report,
                            Finding {
                                code: "gate.dirtied_working_copy".into(),
                                severity: Severity::Error,
                                path: Some(path.to_string_lossy().into_owned()),
                                unit: stage.unit(),
                                message: format!(
                                    "tracked path `{}` still had changes after cleanup",
                                    path.to_string_lossy()
                                ),
                            },
                        );
                    }
                }
            }
            Err(error) => {
                push_backend_finding(report, &error);
                clean = false;
            }
        }
    }
    clean
}

fn restore_original<B: VcsBackend>(
    backend: &mut B,
    original: &CheckoutState,
    report: &mut GateReport,
) {
    match backend.restore_checkout_checked(original) {
        Ok(()) => report.restored = true,
        Err(error) => {
            report.restored = false;
            push_backend_finding(report, &error);
        }
    }
}

fn record_pending_interrupt(report: &mut GateReport, message: &str) {
    if crate::process::interrupt::requested().is_some()
        && !report
            .findings
            .iter()
            .any(|finding| finding.code == "gate.interrupted")
    {
        push_interrupted_finding(report, None, message);
    }
}

fn check_gate_head<B: VcsBackend>(backend: &B, expected: &str) -> Result<(), BackendError> {
    let state = backend.checkout_state()?;
    if state.head != expected || state.branch.is_some() {
        return Err(BackendError::new(
            "repo.head_changed",
            format!(
                "check changed HEAD: expected detached `{expected}`, found `{}`",
                state.head
            ),
        ));
    }
    Ok(())
}

fn check_branch<B: VcsBackend>(backend: &B, original: &CheckoutState) -> Result<(), BackendError> {
    let Some(branch) = original.branch.as_deref() else {
        return Ok(());
    };
    let actual = backend.ref_value(branch)?;
    if actual.as_deref() != Some(original.head.as_str()) {
        return Err(BackendError::new(
            "repo.branch_moved",
            format!(
                "original branch `{branch}` moved from `{}` to `{}`",
                original.head,
                actual.as_deref().unwrap_or("missing")
            ),
        ));
    }
    Ok(())
}

/// Check whether host settings allow cache use. The command still runs if
/// these settings cannot be checked.
fn session_host(work_dir: &Path, report: &mut GateReport) -> Option<cache::HostFingerprint> {
    usable_host(cache::host_fingerprint(work_dir), report)
}

fn session_cache_host(
    options: &GateOptions,
    work_dir: &Path,
    report: &mut GateReport,
) -> Option<cache::HostFingerprint> {
    if options.cache != CacheMode::Use {
        return None;
    }
    if cache::has_cargo_config_override(&options.argv) {
        push_finding(
            report,
            Finding {
                code: "gate.cache_read".into(),
                severity: Severity::Warn,
                path: None,
                unit: None,
                message: "cache disabled for this run: cannot check Cargo command-line settings or working directory".into(),
            },
        );
        return None;
    }
    session_host(work_dir, report)
}

/// Return host settings for cache use, or explain why cache use is disabled.
fn usable_host(
    fingerprint: Result<cache::HostFingerprint, cache::FingerprintError>,
    report: &mut GateReport,
) -> Option<cache::HostFingerprint> {
    match fingerprint {
        Ok(host) => Some(host),
        Err(error) => {
            push_finding(
                report,
                Finding {
                    code: "gate.cache_read".into(),
                    severity: Severity::Warn,
                    path: None,
                    unit: None,
                    message: format!(
                        "cache disabled for this run: cannot check host and build settings: {error}"
                    ),
                },
            );
            None
        }
    }
}

fn read_cache<B: VcsBackend>(
    backend: &B,
    commit: &GateCommit,
    hash: &str,
    host: &cache::HostFingerprint,
    report: &mut GateReport,
) -> Option<cache::CacheEntry> {
    let note = match backend.gate_note(&commit.tree) {
        Ok(note) => note,
        Err(error) => {
            push_finding(
                report,
                Finding {
                    code: "gate.cache_read".into(),
                    severity: Severity::Warn,
                    path: None,
                    unit: commit.stage.unit(),
                    message: format!("could not read saved check result: {error}"),
                },
            );
            return None;
        }
    }?;
    cache::decode(&note, hash, host)
}

fn cached_run(commit: &GateCommit, entry: cache::CacheEntry, report: &mut GateReport) -> GateRun {
    if entry.result.status.success {
        let mut findings = probe::evaluate(&entry.evidence, &commit.paths);
        attach_unit(&mut findings, commit.stage.unit());
        append_findings(report, findings);
    } else {
        push_failure_finding(report, &commit.stage, &entry.result);
    }
    GateRun {
        stage: commit.stage.clone(),
        oid: commit.oid.clone(),
        tree: commit.tree.clone(),
        cached: true,
        result: Some(entry.result),
        probe_results: Vec::new(),
        evidence: entry.evidence,
    }
}

fn cache_covers_paths(evidence: &[cache::SourceEvidence], paths: &[String]) -> bool {
    paths.iter().all(|path| {
        let Some(language) = languages::language_of(path) else {
            return true;
        };
        let Some(entry) = evidence.iter().find(|entry| entry.language == language) else {
            return false;
        };
        match language {
            "python" => entry.sources.contains(path),
            "rust" => entry.sources.contains(path) || entry.negative_paths.contains(path),
            "typescript" => true,
            _ => false,
        }
    })
}

fn write_pending_cache<B: VcsBackend>(
    backend: &mut B,
    actor: &Signature,
    pending: Vec<(String, cache::CacheEntry)>,
    report: &mut GateReport,
) {
    for (tree, entry) in pending {
        let bytes = match cache::encode(&entry) {
            Ok(bytes) => bytes,
            Err(error) => {
                push_cache_write_warning(report, error);
                continue;
            }
        };
        if let Err(error) = backend.write_gate_note(&tree, &bytes, actor) {
            push_cache_write_warning(report, error.to_string());
        }
    }
}

fn push_orphaned_output_warning(report: &mut GateReport, stage: &GateStage) {
    push_finding(
        report,
        Finding {
            code: "gate.orphaned_output".into(),
            severity: Severity::Warn,
            path: None,
            unit: stage.unit(),
            message: "a child process kept output open after the command exited; \
                      Gitmonger killed its process group"
                .to_owned(),
        },
    );
}

fn push_cache_write_warning(report: &mut GateReport, message: impl Into<String>) {
    push_finding(
        report,
        Finding {
            code: "gate.cache_write".into(),
            severity: Severity::Warn,
            path: None,
            unit: None,
            message: format!("could not save check result: {}", message.into()),
        },
    );
}

fn append_untracked(report: &mut GateReport, paths: &[PathBuf], unit: Option<usize>) {
    for path in paths {
        let already_listed = report.untracked.iter().any(|existing| existing == path);
        let is_new = if already_listed {
            false
        } else {
            if report.untracked.try_reserve(1).is_err() {
                push_resource_finding(report, "not enough space to list untracked files");
                return;
            }
            report.untracked.push(path.clone());
            true
        };
        if is_new {
            push_finding(
                report,
                Finding {
                    code: "gate.untracked_output".into(),
                    severity: Severity::Warn,
                    path: Some(path.to_string_lossy().into_owned()),
                    unit,
                    message: format!("check left untracked output `{}`", path.to_string_lossy()),
                },
            );
        }
    }
}

fn push_failure_finding(
    report: &mut GateReport,
    stage: &GateStage,
    result: &process::ProcessResult,
) {
    let message = match stage {
        GateStage::Descendant { descendant } => format!(
            "check for descendant {descendant} exited with {}",
            display_status(&result.status)
        ),
        GateStage::Base | GateStage::Target | GateStage::Unit { .. } => {
            format!("check exited with {}", display_status(&result.status))
        }
    };
    push_finding(
        report,
        Finding {
            code: stage.failure_code().into(),
            severity: Severity::Error,
            path: None,
            unit: stage.unit(),
            message,
        },
    );
}

/// Report an interrupt during a command, before it starts, or after the last
/// command passes.
fn push_interrupted_finding(report: &mut GateReport, unit: Option<usize>, message: &str) {
    push_finding(
        report,
        Finding {
            code: "gate.interrupted".into(),
            severity: Severity::Error,
            path: None,
            unit,
            message: message.to_owned(),
        },
    );
}

/// Report a timed-out command with the stage failure code and a `gate.timeout`
/// warning. The warning explains that its process group was killed.
fn push_timeout_findings(report: &mut GateReport, stage: &GateStage, timeout: Option<Duration>) {
    let limit = timeout.map_or_else(|| "its timeout".to_owned(), display_duration);
    let message = match stage {
        GateStage::Descendant { descendant } => {
            format!("check for descendant {descendant} timed out after {limit}")
        }
        GateStage::Base | GateStage::Target | GateStage::Unit { .. } => {
            format!("check timed out after {limit}")
        }
    };
    push_finding(
        report,
        Finding {
            code: stage.failure_code().into(),
            severity: Severity::Error,
            path: None,
            unit: stage.unit(),
            message,
        },
    );
    push_finding(
        report,
        Finding {
            code: "gate.timeout".into(),
            severity: Severity::Warn,
            path: None,
            unit: stage.unit(),
            message: format!(
                "the command was still running after {limit}; its process group was killed"
            ),
        },
    );
}

fn display_duration(duration: Duration) -> String {
    if duration.subsec_nanos() == 0 {
        format!("{} s", duration.as_secs())
    } else {
        format!("{} ms", duration.as_millis())
    }
}

fn push_process_error(report: &mut GateReport, stage: &GateStage, error: &process::ProcessError) {
    let message = match stage {
        GateStage::Descendant { descendant } => format!("descendant {descendant}: {error}"),
        GateStage::Base | GateStage::Target | GateStage::Unit { .. } => error.to_string(),
    };
    push_finding(
        report,
        Finding {
            code: stage.failure_code().into(),
            severity: Severity::Error,
            path: None,
            unit: stage.unit(),
            message,
        },
    );
}

fn display_status(status: &process::ProcessStatus) -> String {
    match (status.code, status.signal) {
        (Some(code), _) => code.to_string(),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "unknown".to_owned(),
    }
}

fn append_findings(report: &mut GateReport, findings: Vec<Finding>) {
    if report.findings.try_reserve(findings.len()).is_err() {
        push_resource_finding(
            report,
            "not enough space to record check failures and warnings",
        );
        return;
    }
    report.findings.extend(findings);
}

fn attach_unit(findings: &mut [Finding], unit: Option<usize>) {
    if let Some(unit) = unit {
        for finding in findings {
            if finding.unit.is_none() {
                finding.unit = Some(unit);
            }
        }
    }
}

fn report_has_stage_error(findings: &[Finding], stage: &GateStage) -> bool {
    findings.iter().any(|finding| {
        finding.severity == Severity::Error
            && finding.unit == stage.unit()
            && (finding.code.starts_with("gate.") || finding.code.starts_with("repo."))
    })
}

fn is_baseline(stage: &GateStage) -> bool {
    matches!(stage, GateStage::Base | GateStage::Target)
}

fn push_backend_finding(report: &mut GateReport, error: &BackendError) {
    push_finding(
        report,
        Finding {
            code: error.code().to_owned(),
            severity: Severity::Error,
            path: None,
            unit: None,
            message: error.to_string(),
        },
    );
}

fn push_resource_finding(report: &mut GateReport, message: &str) {
    push_finding(
        report,
        Finding {
            code: "repo.resources".into(),
            severity: Severity::Error,
            path: None,
            unit: None,
            message: message.to_owned(),
        },
    );
}

fn push_finding(report: &mut GateReport, finding: Finding) {
    if report.findings.try_reserve(1).is_err() {
        report.resource_failure = true;
        return;
    }
    report.findings.push(finding);
}

fn cache_date() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
}

fn push_run(report: &mut GateReport, run: GateRun) {
    if report.runs.try_reserve(1).is_ok() {
        report.runs.push(run);
    } else {
        report.resource_failure = true;
        push_resource_finding(report, "not enough space to record the check");
    }
}

impl GateCommit {
    fn stage_name(&self) -> &'static str {
        match self.stage {
            GateStage::Base => "base",
            GateStage::Target => "target",
            GateStage::Unit { .. } => "unit",
            GateStage::Descendant { .. } => "descendant",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::IsolatedTargetDir;
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::{Arc, Barrier};

    use super::{
        GateCommit, GateReport, cache_covers_paths, execute, inspect_and_restore_dirty,
        restore_original, session_cache_host, usable_host,
    };
    use crate::Severity;
    use crate::gate::cache::{self, SourceEvidence};
    use crate::gate::{CacheMode, GateOptions, GateStage};
    use crate::limits::MAX_BUILD_ENV_BYTES;
    use gitmonger_fixtures::GitRepository;
    use gitmonger_vcs::{
        BackendError, CheckoutState, CommitRecord, CommitSpec, Dirty, Published, RefEdit, RefValue,
        RepoState, Signature, Snapshot, Storage, TreeEntry, VcsBackend, Writer,
    };

    const RESTORE_INTERRUPT_CHILD: &str = "GITMONGER_CORE_RESTORE_INTERRUPT_CHILD";

    struct ClearInterruptOnDrop;

    impl Drop for ClearInterruptOnDrop {
        fn drop(&mut self) {
            crate::process::interrupt::clear();
        }
    }

    struct InterruptDuringRestore {
        work_dir: PathBuf,
        state: RefCell<CheckoutState>,
        dirty_scans: RefCell<Vec<Dirty>>,
    }

    impl InterruptDuringRestore {
        fn unsupported<T>(operation: &str) -> Result<T, BackendError> {
            Err(BackendError::new(
                "test.unsupported",
                format!("unexpected backend call: {operation}"),
            ))
        }
    }

    impl VcsBackend for InterruptDuringRestore {
        fn inspect(&self, _: &str, _: &str) -> Result<Snapshot, BackendError> {
            Self::unsupported("inspect")
        }
        fn state(&self) -> Result<RepoState, BackendError> {
            Self::unsupported("state")
        }
        fn read_commit(&self, _: &str) -> Result<CommitRecord, BackendError> {
            Self::unsupported("read_commit")
        }
        fn tree_of(&self, _: &str) -> Result<String, BackendError> {
            Self::unsupported("tree_of")
        }
        fn build_tree(&mut self, _: &str, _: &str, _: &[String]) -> Result<String, BackendError> {
            Self::unsupported("build_tree")
        }
        fn commit(&mut self, _: &CommitSpec) -> Result<String, BackendError> {
            Self::unsupported("commit")
        }
        fn store_plan(&mut self, _: &str, _: &str, _: &Signature) -> Result<String, BackendError> {
            Self::unsupported("store_plan")
        }
        fn runner(&self) -> Result<Signature, BackendError> {
            Self::unsupported("runner")
        }
        fn signing_default(&self) -> Result<bool, BackendError> {
            Self::unsupported("signing_default")
        }
        fn signature_state(&self, _: &str) -> Result<char, BackendError> {
            Self::unsupported("signature_state")
        }
        fn ref_value(&self, _: &str) -> Result<Option<String>, BackendError> {
            Ok(None)
        }
        fn refs(&self, _: &str) -> Result<Vec<RefValue>, BackendError> {
            Self::unsupported("refs")
        }
        fn edit_refs(&mut self, _: &[RefEdit], _: &Signature) -> Result<(), BackendError> {
            Self::unsupported("edit_refs")
        }
        fn published(&self, _: &str, _: &str) -> Result<Published, BackendError> {
            Self::unsupported("published")
        }
        fn read_blob(&self, _: &str) -> Result<Vec<u8>, BackendError> {
            Self::unsupported("read_blob")
        }
        fn read_tree(&self, _: &str) -> Result<Vec<(String, TreeEntry)>, BackendError> {
            Self::unsupported("read_tree")
        }
        fn work_dir(&self) -> Result<PathBuf, BackendError> {
            Ok(self.work_dir.clone())
        }
        fn checkout_state(&self) -> Result<CheckoutState, BackendError> {
            Ok(self.state.borrow().clone())
        }
        fn checkout(&mut self, commit: &str) -> Result<(), BackendError> {
            *self.state.get_mut() = CheckoutState {
                head: commit.to_owned(),
                branch: None,
            };
            Ok(())
        }
        fn dirtied_against(&self, _: &str) -> Result<Dirty, BackendError> {
            Ok(self.dirty_scans.borrow_mut().pop().unwrap_or_default())
        }
        fn restore_tracked(&mut self, _: &str, _: &[PathBuf]) -> Result<(), BackendError> {
            Ok(())
        }
        fn restore_checkout(&mut self, state: &CheckoutState) -> Result<(), BackendError> {
            *self.state.get_mut() = state.clone();
            crate::process::interrupt::request().store(2, std::sync::atomic::Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn interrupt_arriving_during_restore_marks_the_completed_report() {
        if env::var_os(RESTORE_INTERRUPT_CHILD).is_none() {
            let directory = tempfile::tempdir().expect("child marker directory");
            let marker = directory.path().join("restore-interrupt-child-ran");
            let output = Command::new(env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "gate::session::tests::interrupt_arriving_during_restore_marks_the_completed_report",
                    "--nocapture",
                ])
                .env(RESTORE_INTERRUPT_CHILD, &marker)
                .output()
                .expect("restore interrupt child process");
            assert!(
                output.status.success(),
                "restore interrupt child failed with {}\nstdout:\n{}\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert!(
                marker.is_file(),
                "restore interrupt child exited successfully without running the test body\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        let child_marker = PathBuf::from(
            env::var_os(RESTORE_INTERRUPT_CHILD).expect("child marker environment variable"),
        );

        crate::process::interrupt::clear();
        let _clear_interrupt = ClearInterruptOnDrop;
        let directory = tempfile::tempdir().expect("temporary working directory");
        fs::write(directory.path().join("fixture"), b"worktree").expect("fixture file");
        let original = CheckoutState {
            head: "original-head".into(),
            branch: None,
        };
        let mut backend = InterruptDuringRestore {
            work_dir: directory.path().to_path_buf(),
            state: RefCell::new(original.clone()),
            dirty_scans: RefCell::new(Vec::new()),
        };
        let commits = [GateCommit {
            stage: GateStage::Base,
            oid: "gate-head".into(),
            tree: "gate-tree".into(),
            paths: Vec::new(),
        }];
        let options = GateOptions {
            argv: vec!["true".into()],
            cache: CacheMode::Bypass,
            ..GateOptions::default()
        };

        let report = execute(&mut backend, &commits, &options, None);

        assert_eq!(*backend.state.borrow(), original);
        assert!(report.restored, "{report:?}");
        assert_eq!(report.runs.len(), 1);
        assert!(
            report.runs[0]
                .result
                .as_ref()
                .is_some_and(|result| result.status.success)
        );
        assert_eq!(
            report
                .findings
                .iter()
                .filter(|finding| finding.code == "gate.interrupted")
                .count(),
            1
        );
        assert_eq!(report.exit_code(), 3);
        fs::write(child_marker, b"restore interrupt test body completed")
            .expect("write child test completion marker");
    }

    #[test]
    fn remaining_tracked_path_after_cleanup_is_reported() {
        let directory = tempfile::tempdir().expect("temporary working directory");
        let mut backend = InterruptDuringRestore {
            work_dir: directory.path().to_path_buf(),
            state: RefCell::new(CheckoutState {
                head: "gate-head".into(),
                branch: None,
            }),
            dirty_scans: RefCell::new(vec![
                Dirty {
                    tracked: vec!["remaining.txt".into()],
                    ..Dirty::default()
                },
                Dirty {
                    tracked: vec!["gate-edit.txt".into()],
                    ..Dirty::default()
                },
            ]),
        };
        let stage = GateStage::Unit { unit: 3 };
        let mut report = GateReport::default();

        assert!(!inspect_and_restore_dirty(
            &mut backend,
            "gate-head",
            &stage,
            &mut report
        ));

        let finding = report
            .findings
            .iter()
            .find(|finding| finding.path.as_deref() == Some("remaining.txt"))
            .expect("remaining tracked path finding");
        assert_eq!(finding.code, "gate.dirtied_working_copy");
        assert_eq!(finding.severity, Severity::Error);
        assert_eq!(finding.unit, Some(3));
        assert!(finding.message.contains("still had changes after cleanup"));
    }

    #[test]
    fn late_tracked_edit_after_gate_cleanup_is_preserved_and_reported() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("tracked.txt", b"base\n")
            .expect("write base");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("base", 1_700_000_000)
            .expect("base commit");
        repository
            .write_file("tracked.txt", b"target\n")
            .expect("write target");
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("target commit");

        let mut backend =
            Writer::open(repository.path(), Storage::Persistent).expect("persistent backend");
        let original = backend.checkout_state().expect("original checkout");
        backend.checkout(&base).expect("checkout gate commit");
        repository
            .write_file("tracked.txt", b"gate edit\n")
            .expect("write gate edit");
        repository.add_all().expect("stage gate edit");
        let stage = GateStage::Base;
        let mut report = GateReport::default();
        assert!(inspect_and_restore_dirty(
            &mut backend,
            &base,
            &stage,
            &mut report
        ));
        assert_eq!(
            fs::read(repository.path().join("tracked.txt")).expect("restored gate edit"),
            b"base\n"
        );

        repository
            .write_file("tracked.txt", b"late concurrent edit\n")
            .expect("write late edit");
        repository.add_all().expect("stage late edit");
        restore_original(&mut backend, &original, &mut report);

        assert!(!report.restored, "late tracked edit must block restoration");
        assert!(report.findings.iter().any(|finding| {
            finding.code == "gate.dirtied_working_copy"
                && finding.path.as_deref() == Some("tracked.txt")
        }));
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "repo.dirty")
        );
        assert_eq!(repository.head_oid().expect("current HEAD"), base);
        assert!(
            repository
                .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
                .is_err()
        );
        assert_eq!(
            repository.rev_parse("refs/heads/main").expect("main ref"),
            target
        );
        assert_eq!(
            fs::read(repository.path().join("tracked.txt")).expect("late worktree content"),
            b"late concurrent edit\n"
        );
        assert_eq!(
            repository
                .git(&["show", ":tracked.txt"])
                .expect("late index content")
                .trim(),
            "late concurrent edit"
        );
    }

    #[test]
    fn rust_cache_coverage_is_specific_to_requested_paths() {
        let evidence = [SourceEvidence {
            language: "rust".into(),
            sources: BTreeSet::from(["crates/a/src/lib.rs".into()]),
            negative_paths: BTreeSet::from(["crates/a/src/orphan.rs".into()]),
            complete: true,
            reason: None,
        }];

        assert!(cache_covers_paths(
            &evidence,
            &["crates/a/src/lib.rs".into()]
        ));
        assert!(cache_covers_paths(
            &evidence,
            &["crates/a/src/orphan.rs".into()]
        ));
        assert!(!cache_covers_paths(
            &evidence,
            &["crates/b/src/orphan.rs".into()]
        ));
    }

    #[test]
    fn an_over_bound_build_environment_disables_the_session_cache() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let environment = [
            ("RUSTFLAGS", "x".repeat(MAX_BUILD_ENV_BYTES)),
            ("CARGO_PROFILE_DEV_OPT_LEVEL", "3".to_owned()),
        ]
        .map(|(name, value)| (name.into(), value.into()));
        let mut report = GateReport::default();
        let host = usable_host(
            cache::fingerprint_host(directory.path(), environment, None),
            &mut report,
        );
        assert_eq!(host, None);
        let [finding] = report.findings.as_slice() else {
            panic!("one finding expected: {:?}", report.findings);
        };
        assert_eq!(finding.code, "gate.cache_read");
        assert_eq!(finding.severity, Severity::Warn);
        assert!(
            finding.message.contains("cache disabled for this run")
                && finding.message.contains(&MAX_BUILD_ENV_BYTES.to_string()),
            "{}",
            finding.message
        );
    }

    #[test]
    fn cargo_working_directory_overrides_bypass_cache_admission() {
        let directory = tempfile::tempdir().expect("temporary working directory");
        for argv in [
            vec![
                "cargo".into(),
                "+nightly".into(),
                "--quiet".into(),
                "-C".into(),
                "nested".into(),
                "check".into(),
            ],
            vec![
                "cargo".into(),
                "+nightly".into(),
                "--locked".into(),
                "-Cnested".into(),
                "check".into(),
            ],
        ] {
            let options = GateOptions {
                argv,
                cache: CacheMode::Use,
                ..GateOptions::default()
            };
            let mut report = GateReport::default();
            assert_eq!(
                session_cache_host(&options, directory.path(), &mut report),
                None
            );
            let [finding] = report.findings.as_slice() else {
                panic!("one cache bypass warning expected: {:?}", report.findings);
            };
            assert_eq!(finding.code, "gate.cache_read");
            assert_eq!(finding.severity, Severity::Warn);
            assert!(
                finding
                    .message
                    .contains("cannot check Cargo command-line settings or working directory"),
                "{}",
                finding.message
            );
        }
    }

    #[test]
    fn concurrent_gate_sessions_do_not_share_foreign_dep_info() {
        const SESSIONS: usize = 4;
        let barrier = Arc::new(Barrier::new(SESSIONS));
        let sessions = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..SESSIONS)
                .map(|session| {
                    let barrier = Arc::clone(&barrier);
                    scope.spawn(move || {
                        let target = IsolatedTargetDir::create().expect("private target dir");
                        let artifact = target.path.join("debug/deps/fixture.d");
                        fs::create_dir_all(artifact.parent().expect("artifact parent"))
                            .expect("artifact directory");
                        fs::write(&artifact, session.to_string()).expect("session dep-info");
                        barrier.wait();
                        let contents = fs::read_to_string(artifact).expect("own dep-info");
                        (target, contents)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("session thread"))
                .collect::<Vec<_>>()
        });

        let paths: BTreeSet<_> = sessions
            .iter()
            .map(|(target, _)| target.path.clone())
            .collect();
        assert_eq!(paths.len(), SESSIONS);
        for (session, (_, contents)) in sessions.iter().enumerate() {
            assert_eq!(contents, &session.to_string());
        }
        drop(sessions);
        assert!(paths.iter().all(|path| !path.exists()));
    }
}
