//! The verified replay entry point. Persistent writes are coordinated here.

mod prepare;
mod publish;
mod series;
mod slot;

use prepare::{Prepared, canonical_plan_text, finding, message};
#[cfg(test)]
use prepare::{append_trailer, prepare};
use publish::publish_series;
#[cfg(test)]
use publish::{Publication, ensure_plan_budget, publish};
pub(crate) use series::hunk_edits;
use series::{Series, build_series, ensure_verifier_budget, retained_output_bytes, run_gate};
use slot::{assert_current, cleanup_failed_run, reserve_slot};

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};

use gitmonger_vcs::write::{
    BackendError, CommitSpec, HunkEdit, RefEdit, SignMode, Signature, Storage, VcsBackend, Writer,
};
use serde::Serialize;

use crate::limits::{
    MAX_DESCENDANT_COMMITS, MAX_DESCENDANT_IDENTITY_BYTES, MAX_DESCENDANT_MESSAGE_BYTES,
    MAX_DESCENDANT_MESSAGE_TOTAL_BYTES, MAX_PROVENANCE_PLAN_BYTES, MAX_SCHEDULE_FILE_BYTES,
};
use crate::metadata::{CommitTimes, PreparedDates, Timestamp};
use crate::util::{is_signature_header, same_non_signature_headers};
use crate::{CheckReport, Finding, Plan, Severity, Summary, check_with_catalog, model};

/// Optional provenance trailer generated during replay.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ApplyTrailer {
    /// Record the resolved original target in a `Split-from` trailer.
    SplitFrom,
}

/// Options supplied by the caller, separate from the authored plan.
#[derive(Debug, Clone, Default)]
pub struct ApplyOptions {
    /// Explicit gate request. Preview validates argv but never executes it.
    pub gate: Option<crate::GateOptions>,
    /// Persist the verified series. The default is a memory-only preview.
    pub write: bool,
    /// Acknowledge the documented shared-publication warning.
    pub published: bool,
    /// Require Git to classify every requested signature as good.
    pub require_good_signature: bool,
    /// Append a `Split-from` trailer with the resolved target.
    pub trailer: Option<ApplyTrailer>,
    /// Directory containing the plan, for relative schedule paths.
    /// If absent, relative schedule paths resolve from the repository path.
    pub plan_directory: Option<PathBuf>,
}

/// A commit built during replay or hashed during a preview.
#[derive(Debug, Clone, Serialize)]
pub struct AppliedCommit {
    /// One-based unit position.
    pub unit: usize,
    /// Commit object identity; unsigned during preview.
    pub oid: String,
    /// Tree identity.
    pub tree: String,
    /// Complete resulting commit message.
    pub message: String,
    /// Git's signature status, when signing was requested and executed.
    pub signature: Option<char>,
}

/// One source descendant recreated as a continuation of the split prefix.
#[derive(Debug, Clone, Serialize)]
pub struct AppliedDescendant {
    /// Original source descendant object id.
    pub source_oid: String,
    /// Recreated descendant object id.
    pub oid: String,
    /// Exact source tree identity retained by the rewritten commit.
    pub tree: String,
    /// Exact source commit message.
    pub message: String,
    /// Git's signature status, when signing was requested and executed.
    pub signature: Option<char>,
}

/// A verified series and its publication result.
#[derive(Debug, Serialize)]
pub struct ApplyReport {
    /// Gate execution and restoration evidence, when requested while writing.
    pub gate: Option<crate::gate::session::GateReport>,
    /// Findings from checking, publication policy and signature verification.
    pub findings: Vec<Finding>,
    /// Plan coverage counts.
    pub summary: Summary,
    /// Whether the current branch was moved.
    pub applied: bool,
    /// Whether commit identities are unsigned preview identities.
    pub unsigned_preview: bool,
    /// Original target commit.
    pub source: String,
    /// Original branch head before replay.
    pub original_head: String,
    /// Original branch-head tree.
    pub original_tree: String,
    /// Resolved base commit.
    pub base: String,
    /// Last commit of the verified series.
    pub head: String,
    /// Verified final tree.
    pub tree: String,
    /// Last commit in the split prefix.
    pub split_head: String,
    /// Tree proven for the split prefix.
    pub split_tree: String,
    /// Ordered series.
    pub commits: Vec<AppliedCommit>,
    /// Recreated descendants, oldest first.
    pub descendants: Vec<AppliedDescendant>,
    /// Backup slot, when persistent replay succeeded.
    pub backup_ref: Option<String>,
    /// Run slot, when persistent replay succeeded.
    pub run_ref: Option<String>,
    /// Published provenance reference.
    pub plan_ref: Option<String>,
    /// Published reparent receipt reference, when descendants were rewritten.
    pub reparent_ref: Option<String>,
}

/// Failure of validation, replay, verification or publication.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ApplyError {
    /// Partial gate evidence, including output and restoration on failure.
    pub gate: Option<Box<crate::gate::session::GateReport>>,
    code: String,
    status: u8,
    message: String,
    #[source]
    source: Option<Box<BackendError>>,
    /// Detailed findings, including invalid-plan path and unit information.
    pub findings: Vec<Finding>,
    /// A retained run reference, when a failed build produced commits.
    pub run_ref: Option<String>,
}

impl ApplyError {
    /// Stable finding code for the primary failure.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Process exit classification.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.status
    }

    fn new(code: &str, status: u8, message: impl Into<String>) -> Self {
        Self {
            gate: None,
            code: code.into(),
            status,
            message: message.into(),
            source: None,
            findings: Vec::new(),
            run_ref: None,
        }
    }

    fn backend(error: BackendError) -> Self {
        let status = if error.code() == "replay.path_conflict" {
            2
        } else {
            5
        };
        Self {
            gate: None,
            code: error.code().into(),
            status,
            message: error.to_string(),
            source: Some(Box::new(error)),
            findings: Vec::new(),
            run_ref: None,
        }
    }

    fn invalid(report: CheckReport) -> Self {
        let code = report
            .findings
            .iter()
            .find(|finding| {
                matches!(
                    finding.code.as_str(),
                    "repo.range_multi_author"
                        | "plan.author"
                        | "repo.target_not_head"
                        | "repo.descendants"
                )
            })
            .map_or("plan.invalid", |finding| finding.code.as_str());
        Self {
            gate: None,
            code: code.into(),
            status: report.exit_code(),
            message: "plan failed validation".into(),
            source: None,
            findings: report.findings,
            run_ref: None,
        }
    }
}

/// Replay a plan and verify its final tree before publishing any branch change.
///
/// The default hashes an unsigned series in memory. Persistent replay is
/// explicitly requested through [`ApplyOptions::write`].
///
/// # Errors
///
/// Returns findings for invalid plans and repository state, timestamp failures,
/// signing errors, tree mismatch, or failed reference publication/cleanup.
pub fn apply(
    repository: &Path,
    plan: &Plan,
    options: &ApplyOptions,
) -> Result<ApplyReport, ApplyError> {
    // Each phase opens an `info` span inside this one for the binary's stderr
    // log: `prepare`, `build`, `gate`, `publish` and, after a failed
    // persistent run, `cleanup`.
    let _apply = tracing::info_span!("apply", write = options.write).entered();
    let storage = if options.write {
        Storage::Persistent
    } else {
        Storage::Memory
    };
    let mut backend = Writer::open(repository, storage).map_err(ApplyError::backend)?;
    apply_backend(
        &mut backend,
        repository,
        plan,
        options,
        &mut clock,
        |_, _| {},
    )
}

fn clock() -> Result<Timestamp, String> {
    gitmonger_vcs::date::now()
        .map(|(seconds, offset)| Timestamp { seconds, offset })
        .map_err(|error| error.to_string())
}

fn apply_backend<B: VcsBackend>(
    backend: &mut B,
    repository: &Path,
    plan: &Plan,
    options: &ApplyOptions,
    clock: &mut impl FnMut() -> Result<Timestamp, String>,
    mut before_commit: impl FnMut(usize, &mut CommitSpec),
) -> Result<ApplyReport, ApplyError> {
    // Persistent replay owns the repository operation lock for the complete
    // transaction, including inspection and slot reservation.  Previews are
    // memory-only and deliberately remain unlocked.
    let _operation_lock = if options.write {
        Some(
            backend
                .acquire_operation_lock()
                .map_err(ApplyError::backend)?,
        )
    } else {
        None
    };
    let mut prepared = prepare::prepare(backend, repository, plan, options)?;
    let branch = prepared
        .snapshot
        .branch
        .as_deref()
        .ok_or_else(|| ApplyError::new("repo.detached", 5, "HEAD is detached"))?
        .to_owned();
    let slots = if options.write {
        let now = clock().map_err(|error| ApplyError::new("plan.timestamp", 2, error))?;
        Some(reserve_slot(
            backend,
            &branch,
            &prepared.original.oid,
            &prepared.runner,
            now.seconds,
        )?)
    } else {
        None
    };
    let result = (|| {
        let series = build_series(
            backend,
            &mut prepared,
            options,
            slots.as_ref().map(|pair| pair.1.as_str()),
            clock,
            &mut before_commit,
        )?;
        ensure_verifier_budget(&prepared, &series)?;
        let gate = run_gate(backend, &mut prepared, &series, options)?;
        let allowed_untracked = gate
            .as_ref()
            .map_or(&[][..], |report| report.untracked.as_slice());
        let plan_ref = if options.write {
            match publish_series(
                backend,
                &prepared,
                &series,
                &branch,
                slots.as_ref().map(|pair| pair.0.as_str()),
                slots.as_ref().map(|pair| pair.1.as_str()),
                allowed_untracked,
            ) {
                Ok(publication) => Some(publication),
                Err(mut error) => {
                    error.gate = gate.map(Box::new);
                    return Err(error);
                }
            }
        } else {
            None
        };
        Ok((series, plan_ref, gate))
    })();
    match result {
        Ok((series, publication, gate)) => Ok(ApplyReport {
            gate,
            findings: prepared.checked.findings,
            summary: prepared.checked.summary,
            applied: options.write,
            unsigned_preview: !options.write,
            source: prepared.snapshot.target,
            original_head: prepared.original.oid,
            original_tree: prepared.original.tree,
            base: prepared.snapshot.base,
            head: series.head,
            tree: series.tree,
            split_head: series.split_head,
            split_tree: series.split_tree,
            commits: series.commits,
            descendants: series.descendants,
            backup_ref: slots.as_ref().map(|pair| pair.0.clone()),
            run_ref: slots.as_ref().map(|pair| pair.1.clone()),
            plan_ref: publication.as_ref().map(|value| value.plan_ref.clone()),
            reparent_ref: publication.and_then(|value| value.reparent_ref),
        }),
        Err(mut error) => {
            if let Some((backup, run)) = slots {
                cleanup_failed_run(
                    backend,
                    &branch,
                    &prepared.original.oid,
                    &prepared.runner,
                    backup,
                    run,
                    &mut error,
                );
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod publication_tests;

#[cfg(test)]
mod review_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use gitmonger_fixtures::{GitRepository, blob_fixture};

    #[test]
    fn repeated_clock_reserves_distinct_slots_and_provenance_chains() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let source = repository.head_oid().expect("head");
        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let options = ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        };
        let mut fixed = || {
            Ok(Timestamp {
                seconds: 1_800_000_000,
                offset: 0,
            })
        };
        let first = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &options,
            &mut fixed,
            |_, _| {},
        )
        .expect("first replay");
        let plan_ref = first.plan_ref.as_deref().expect("plan ref");
        let first_provenance = backend
            .ref_value(plan_ref)
            .expect("plan ref value")
            .expect("plan oid");
        let branch = backend.state().expect("state").branch.expect("branch");
        let runner = backend.runner().expect("runner");
        backend
            .edit_refs(
                &[RefEdit {
                    name: branch,
                    expected: Some(first.head.clone()),
                    new: Some(source),
                }],
                &runner,
            )
            .expect("restore original fixture head");
        let second = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &options,
            &mut fixed,
            |_, _| {},
        )
        .expect("second replay");
        assert_eq!(
            first.head, second.head,
            "unsigned preserve is deterministic"
        );
        assert_ne!(first.backup_ref, second.backup_ref);
        assert_ne!(first.run_ref, second.run_ref);
        let second_provenance = backend.read_commit(plan_ref).expect("second provenance");
        assert_eq!(second_provenance.parents, vec![first_provenance]);
        assert_eq!(
            backend
                .refs("refs/gitmonger/backup/")
                .expect("backups")
                .len(),
            2
        );
    }

    #[test]
    fn active_apply_slot_cannot_be_pruned() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let mut prune_error = None;
        let report = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
            &mut || {
                Ok(Timestamp {
                    seconds: 1_800_000_000,
                    offset: 0,
                })
            },
            |_, _| {
                if prune_error.is_none() {
                    prune_error = Some(
                        crate::backups(repository.path(), true, 0, true)
                            .expect_err("pruning must be blocked by the active apply lock")
                            .code()
                            .to_owned(),
                    );
                }
            },
        )
        .expect("apply");
        assert!(report.applied);
        assert_eq!(prune_error.as_deref(), Some("repo.gate_lock"));
    }

    #[test]
    fn changed_backup_ref_prevents_publication() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let original = repository.head_oid().expect("original head");
        let final_unit = plan.units.len();
        let error = apply_backend(
            &mut Writer::open(repository.path(), Storage::Persistent).expect("backend"),
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
            &mut || {
                Ok(Timestamp {
                    seconds: 1_800_000_000,
                    offset: 0,
                })
            },
            |unit, _| {
                if unit == final_unit {
                    let backup = repository
                        .git(&[
                            "for-each-ref",
                            "--format=%(refname)",
                            "refs/gitmonger/backup/",
                        ])
                        .expect("backup ref");
                    let backup = backup.lines().next().expect("reserved backup ref");
                    repository
                        .git(&["update-ref", "-d", backup])
                        .expect("delete backup ref");
                }
            },
        )
        .expect_err("publication must require its own backup ref");
        assert_eq!(error.code(), "repo.ref_prepare");
        assert_eq!(repository.head_oid().expect("head"), original);
        assert_eq!(
            repository
                .git(&[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/gitmonger/plans/"
                ])
                .expect("plan refs"),
            ""
        );
    }

    #[test]
    fn concurrent_branch_change_prevents_publication_without_overwriting_it() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let source = backend.read_commit("HEAD").expect("source");
        let concurrent = backend
            .commit(&CommitSpec {
                tree: source.tree.clone(),
                parents: vec![source.oid.clone()],
                author: source.author,
                committer: source.committer,
                message: "Concurrent fixture commit\n".into(),
                extra_headers: Vec::new(),
                sign: SignMode::Off,
            })
            .expect("concurrent object");
        let branch = backend.state().expect("state").branch.expect("branch");
        let index = std::fs::read(repository.path().join(".git/index")).expect("index");
        let count = plan.units.len();
        let error = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
            &mut || {
                Ok(Timestamp {
                    seconds: 1_800_000_000,
                    offset: 0,
                })
            },
            |number, _| {
                if number == count {
                    repository
                        .git(&["update-ref", &branch, &concurrent, &source.oid])
                        .expect("concurrent fixture move");
                }
            },
        )
        .expect_err("concurrent movement refused");
        assert_eq!(error.code(), "repo.branch_moved");
        assert_eq!(repository.head_oid().expect("head"), concurrent);
        assert_eq!(
            std::fs::read(repository.path().join(".git/index")).expect("index"),
            index
        );
        assert_eq!(
            backend.refs("refs/gitmonger/plans/").expect("plans"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(
            backend.refs("refs/gitmonger/backup/").expect("backups"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert!(error.run_ref.is_some());
    }

    #[test]
    fn generated_trailers_form_one_block_and_are_idempotent() {
        let mut body = Some("Reason.\n\nReviewed-by: Reviewer\n\n".to_owned());
        append_trailer(&mut body, "Signed-off-by", "Runner <runner@example.test>");
        append_trailer(&mut body, "Split-from", "target");
        let once = body.clone();
        append_trailer(&mut body, "Signed-off-by", "Runner <runner@example.test>");
        assert_eq!(body, once);
        assert_eq!(
            crate::check::final_trailer_block(body.as_deref().expect("body")).len(),
            3
        );
    }

    #[test]
    fn corrupt_final_tree_leaves_only_run_ref_and_never_moves_branch() {
        let fixture = blob_fixture().expect("fixture");
        let repository = fixture.fixture().repository();
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let original = repository.head_oid().expect("head");
        let index = std::fs::read(repository.path().join(".git/index")).expect("index");
        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let base_tree = backend.tree_of(&plan.meta.base).expect("base tree");
        let count = plan.units.len();
        let options = ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        };
        let error = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &options,
            &mut || {
                Ok(Timestamp {
                    seconds: 1_800_000_000,
                    offset: 0,
                })
            },
            |unit, spec| {
                if unit == count {
                    spec.tree.clone_from(&base_tree);
                }
            },
        )
        .expect_err("mandatory comparison rejects corruption");
        assert_eq!(error.exit_code(), 4);
        assert_eq!(repository.head_oid().expect("head after failure"), original);
        assert_eq!(
            std::fs::read(repository.path().join(".git/index")).expect("index after failure"),
            index
        );
        assert_eq!(
            backend.refs("refs/gitmonger/backup/").expect("backups"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(
            backend.refs("refs/gitmonger/plans/").expect("plans"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(backend.refs("refs/gitmonger/run/").expect("runs").len(), 1);
        assert!(error.run_ref.is_some());
        assert_eq!(
            repository.git(&["status", "--porcelain"]).expect("status"),
            ""
        );
    }

    #[test]
    fn corrupt_rewritten_final_descendant_leaves_only_run_ref_and_never_moves_branch() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("a.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("base index");
        let base = repository
            .commit_at("base", 1_700_000_000)
            .expect("base commit");
        repository
            .write_file("a.txt", b"target\n")
            .expect("target file");
        repository.add_all().expect("target index");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("target commit");
        repository
            .write_file("a.txt", b"descendant\n")
            .expect("descendant file");
        repository.add_all().expect("descendant index");
        let original = repository
            .commit_at("descendant", 1_700_000_002)
            .expect("descendant commit");
        let original_file = std::fs::read(repository.path().join("a.txt")).expect("file");
        let index = std::fs::read(repository.path().join(".git/index")).expect("index");

        let fixture = blob_fixture().expect("fixture");
        let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml)
            .expect("reference plan");
        plan.meta.base = base;
        plan.meta.target = target;
        plan.units = vec![model::Unit {
            message: "split target".to_owned(),
            body: None,
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }];
        plan.policy.sign = Some(false);

        let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
        let base_tree = backend.tree_of(&plan.meta.base).expect("base tree");
        let split_count = plan.units.len();
        let error = apply_backend(
            &mut backend,
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
            &mut || {
                Ok(Timestamp {
                    seconds: 1_800_000_000,
                    offset: 0,
                })
            },
            |number, spec| {
                if number == split_count + 1 {
                    spec.tree.clone_from(&base_tree);
                }
            },
        )
        .expect_err("rewritten descendant corruption must fail verification");

        assert_eq!(error.exit_code(), 4);
        assert_eq!(repository.head_oid().expect("head after failure"), original);
        assert_eq!(
            std::fs::read(repository.path().join("a.txt")).expect("file after failure"),
            original_file
        );
        assert_eq!(
            std::fs::read(repository.path().join(".git/index")).expect("index after failure"),
            index
        );
        assert_eq!(
            backend.refs("refs/gitmonger/backup/").expect("backups"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(
            backend.refs("refs/gitmonger/plans/").expect("plans"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(
            backend
                .refs("refs/gitmonger/reparents/")
                .expect("reparent receipts"),
            [] as [gitmonger_vcs::RefValue; 0]
        );
        assert_eq!(backend.refs("refs/gitmonger/run/").expect("runs").len(), 1);
        assert!(error.run_ref.is_some());
        assert_eq!(
            repository.git(&["status", "--porcelain"]).expect("status"),
            ""
        );
    }

    /// Apply the reference plan after creating `count` stale run refs under
    /// `prefix` and one symbolic ref to `refs/heads/main` per `symbolic` name.
    fn apply_with_run_refs(
        prefix: &str,
        count: usize,
        symbolic: &[&str],
    ) -> (
        gitmonger_fixtures::BlobFixture,
        String,
        Result<ApplyReport, ApplyError>,
    ) {
        let fixture = blob_fixture().expect("fixture");
        let mut plan =
            model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
        plan.policy.sign = Some(false);
        let repository = fixture.fixture().repository();
        let source = repository.head_oid().expect("head");
        crate::resource::create_numbered_refs(repository, prefix, count, &source)
            .expect("stale run refs");
        for name in symbolic {
            let status = repository
                .command()
                .args(["symbolic-ref", name, "refs/heads/main"])
                .status()
                .expect("git symbolic-ref");
            assert!(status.success(), "symbolic ref {name}");
        }
        let result = apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        );
        (fixture, source, result)
    }

    #[test]
    fn slot_reservation_fills_a_prefix_up_to_the_ref_limit() {
        let limit = crate::limits::MAX_PROVENANCE_COMMITS;
        let (fixture, _, result) = apply_with_run_refs("refs/gitmonger/run/main/", limit - 1, &[]);
        let repository = fixture.fixture().repository();
        let report = result.expect("apply below the ref limit");
        assert!(report.applied);
        let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
        assert_eq!(
            backend.refs("refs/gitmonger/run/").expect("runs").len(),
            limit
        );
        crate::admin::backups(repository.path(), false, 0, false)
            .expect("the inventory stays readable at the limit");
    }

    #[test]
    fn slot_reservation_refuses_a_full_prefix_across_branches() {
        let limit = crate::limits::MAX_PROVENANCE_COMMITS;
        for (count, symbolic) in [
            (limit, &[][..]),
            (limit - 1, &["refs/gitmonger/run/other/link"][..]),
        ] {
            let (fixture, source, result) =
                apply_with_run_refs("refs/gitmonger/run/other/", count, symbolic);
            let repository = fixture.fixture().repository();
            let error = result.expect_err("apply must not push the run inventory past its limit");
            assert_eq!(error.code(), "repo.resources");
            assert_eq!(error.exit_code(), 5);
            assert!(
                error.to_string().contains(&format!(
                    "`refs/gitmonger/run/` already holds {limit} or more references"
                )),
                "{error}"
            );
            assert_eq!(repository.head_oid().expect("head after refusal"), source);
            let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
            assert_eq!(
                backend
                    .refs("refs/gitmonger/backup/")
                    .expect("backups")
                    .len(),
                0
            );
        }
    }

    #[test]
    fn slot_reservation_refuses_more_branch_refs_than_the_limit() {
        let limit = crate::limits::MAX_PROVENANCE_COMMITS;
        let (fixture, source, result) =
            apply_with_run_refs("refs/gitmonger/run/main/", limit + 1, &[]);
        let repository = fixture.fixture().repository();
        let error = result.expect_err("apply must refuse an oversized slot inventory");
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(error.exit_code(), 5);
        assert!(
            error.to_string().contains(&format!(
                "`refs/gitmonger/run/` already holds {limit} or more references"
            )),
            "{error}"
        );
        assert_eq!(repository.head_oid().expect("head after refusal"), source);
        let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
        assert_eq!(
            backend
                .refs("refs/gitmonger/backup/")
                .expect("backups")
                .len(),
            0
        );
    }
}
