//! Read-only verification of a split history produced by another tool.
//!
//! Verification works from the first-parent commit chain and from the net
//! base..against tree diff. It accepts dirty and detached repositories and
//! never writes Git state.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Range;
use std::path::Path;

use serde::Serialize;
use thiserror::Error;

use crate::check::{Finding, Severity, Summary};
#[cfg(test)]
use crate::limits::{MAX_COMMIT_OBJECT_BYTES, MAX_REPEATED_TEXT_PROOF_BYTES};
use crate::limits::{
    MAX_DESCENDANT_COMMITS, MAX_OUTPUT_COMMITS, MAX_PROVENANCE_PLAN_BYTES,
    MAX_REPEATED_TEXT_BLOB_BYTES, MAX_SPLIT_COMMITS, MAX_TREE_ENTRY_VISITS,
    MAX_TREE_EVIDENCE_BYTES, MAX_TREE_OBJECT_BYTES,
};
use crate::model::{Plan, PlanFormat};
use crate::signature::{SignatureDisposition, classify_verify_signature};
use crate::util::same_non_signature_headers;
use gitmonger_vcs::inspect::{RangeSyntax, range_syntax};
use gitmonger_vcs::{
    BackendError, ChangedEntry, HunkEdit, Storage, TextEdit, TreeEntry, VcsBackend, Writer,
};

mod ordinary;
mod repeated_text;
use ordinary::{
    AuditedRecords, ReparentReceipt, SourceSuffix, VerifyInputs, load_inputs,
    verify_ordinary_with_backend,
};
mod reparent;
use reparent::{discover_reparent_receipt, verify_reparent_with_backend};
mod gate;
use gate::run_gate;
mod tree;
use tree::{
    CommitPathChange, RetainedEvidenceBudget, append_unknown_output_findings, audit_coverage,
    commit_changes, read_entry_bytes,
};
mod repeated;
use repeated::{allocation_error, audit_repeated_text};
mod provenance;
use provenance::{
    append_plan_drift, append_signature_finding, audit_provenance, compare_plan, sort_findings,
};

#[cfg(test)]
use ordinary::{linear_range, parse_range, validate_commit_record};
#[cfg(test)]
use provenance::canonical_commit_message_matches;
#[cfg(test)]
use repeated::{PriorHunks, StableSpan, audit_stable_scripts, ensure_stable_span_budget};
#[cfg(test)]
use tree::{TreeTraversalBudget, flatten_tree, tree_changes};

const REPARENT_PREFIX: &str = "refs/gitmonger/reparents/";
const TREE_EVIDENCE_OVERHEAD: usize = 32;

/// Options controlling foreign-history verification.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VerifyOptions {
    /// Require every commit to have Git status G.
    pub require_good_signature: bool,
    /// Permit unsigned commits, reporting them as warnings.
    pub allow_unsigned: bool,
    /// Execute the authored gate in the repository work-tree after auditing.
    pub gate: Option<crate::GateOptions>,
}

/// One commit audited by verify.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedCommit {
    /// Resolved commit object id.
    pub oid: String,
    /// Git signature status.
    pub signature: char,
}

/// The complete read-only verification result.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct VerifyReport {
    /// Gate execution and restoration evidence, when requested and run.
    pub gate: Option<crate::gate::session::GateReport>,
    /// Coverage, tree, signature, and provenance findings.
    pub findings: Vec<Finding>,
    /// Counts for the audited commit series and net source paths.
    pub summary: Summary,
    /// Resolved range base object id.
    pub base: String,
    /// Resolved range head object id.
    pub head: String,
    /// Resolved object id named by against.
    pub against: String,
    /// The range head tree object id.
    pub tree: String,
    /// Audited commits in chronological order.
    pub commits: Vec<VerifiedCommit>,
    /// Whether verification has no error findings.
    pub matches: bool,
}

impl VerifyReport {
    /// Return the public verification exit code.
    ///
    /// Repository errors take precedence over tree or signature errors, which
    /// in turn take precedence over coverage errors. Warnings are successful.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        let gate_exit = self
            .gate
            .as_ref()
            .map(crate::gate::session::GateReport::exit_code);
        if gate_exit == Some(5)
            || has_error_code(&self.findings, "repo.")
            || has_error_code(&self.findings, "gate.base_failed")
            || has_error_code(&self.findings, "gate.target_failed")
        {
            5
        } else if has_error_code(&self.findings, "verify.") {
            4
        } else if gate_exit == Some(3) || has_error_code(&self.findings, "gate.") {
            3
        } else if self
            .findings
            .iter()
            .any(|finding| finding.severity == Severity::Error)
        {
            2
        } else {
            0
        }
    }
}

/// Errors that prevent the verification audit from being run.
#[derive(Debug, Error)]
pub enum VerifyError {
    /// The repository backend could not read the requested object or state.
    #[error("{0}")]
    Backend(#[source] BackendError),
    /// The range is not an exact, non-empty base..head expression.
    #[error("invalid verification range {range}: {message}")]
    InvalidRange {
        /// Original range expression.
        range: String,
        /// Validation detail.
        message: String,
    },
    /// The head does not reach the requested base through a linear chain.
    #[error("verification range {range} is not linear: {message}")]
    NonLinearRange {
        /// Original range expression.
        range: String,
        /// Traversal detail.
        message: String,
    },
    /// A tree object returned structurally invalid entries.
    #[error("invalid repository tree {tree}: {message}")]
    InvalidTree {
        /// Tree object id.
        tree: String,
        /// Structural or allocation detail.
        message: String,
    },
    /// The read-only diff could not represent or allocate its state.
    #[error("verification resources unavailable: {message}")]
    Resources {
        /// Resource failure detail.
        message: String,
    },
    /// The explicit gate argv is not directly executable.
    #[error("invalid gate argv: {message}")]
    Usage {
        /// Validation detail.
        message: String,
    },
}

impl VerifyError {
    /// Stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Backend(error) => error.code(),
            Self::InvalidRange { .. } => "repo.invalid_range",
            Self::NonLinearRange { .. } => "repo.non_linear_range",
            Self::InvalidTree { .. } => "repo.tree",
            Self::Resources { .. } => "repo.resources",
            Self::Usage { .. } => "usage",
        }
    }

    /// Human-readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Backend(error) => error.message(),
            Self::InvalidRange { message, .. }
            | Self::NonLinearRange { message, .. }
            | Self::InvalidTree { message, .. }
            | Self::Resources { message }
            | Self::Usage { message } => message,
        }
    }

    /// Public exit code for an operation that could not produce a report.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage { .. } => 1,
            Self::Backend(error) if error.code().starts_with("repo.") => 5,
            Self::InvalidRange { .. }
            | Self::NonLinearRange { .. }
            | Self::InvalidTree { .. }
            | Self::Resources { .. } => 5,
            Self::Backend(_) => 4,
        }
    }
}

/// Verify range against the independent target commit against.
///
/// The backend uses an in-memory writer storage mode unless an explicit gate is
/// requested. Gated verification uses persistent storage only for temporary
/// checkout and restores the original working-copy state before returning.
///
/// # Errors
///
/// Returns [`VerifyError`] when the repository cannot be opened or the range
/// cannot be resolved as a linear first-parent history.
pub fn verify(
    path: &Path,
    range: &str,
    against: &str,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    if let Some(gate) = options.gate.as_ref() {
        crate::gate::process::validate_argv(&gate.argv).map_err(|error| VerifyError::Usage {
            message: error.to_string(),
        })?;
    }
    let storage = if options.gate.is_some() {
        Storage::Persistent
    } else {
        Storage::Memory
    };
    let mut backend = Writer::open(path, storage).map_err(VerifyError::Backend)?;
    let mut audit_options = options.clone();
    audit_options.gate = None;
    let mut report = verify_with_backend(&backend, range, against, &audit_options)?;
    if let Some(gate) = options.gate.as_ref()
        && report.exit_code() == 0
    {
        run_gate(&mut backend, &mut report, gate)?;
    }
    Ok(report)
}

/// Verify using an already opened read-only backend.
///
/// # Errors
///
/// Returns [`VerifyError`] when a requested object cannot be read or the range
/// is empty, non-ancestral, or contains a merge commit.
pub fn verify_with_backend<B: VcsBackend>(
    backend: &B,
    range: &str,
    against: &str,
    options: &VerifyOptions,
) -> Result<VerifyReport, VerifyError> {
    if options.allow_unsigned && options.require_good_signature {
        return Err(VerifyError::Usage {
            message: "--allow-unsigned conflicts with --require-good-signature".to_owned(),
        });
    }
    if options.gate.is_some() {
        return Err(VerifyError::Usage {
            message: "gated verification requires the repository-backed verify entry point"
                .to_owned(),
        });
    }
    let inputs = load_inputs(backend, range, against)?;
    let receipt = discover_reparent_receipt(
        backend,
        &inputs.against_oid,
        &inputs.head_oid,
        &inputs.base.oid,
        inputs.retained_commit_bytes,
    )?;
    let receipt_error = receipt.as_ref().and_then(|receipt| receipt.error.clone());
    let has_reparent_plan = receipt
        .as_ref()
        .is_some_and(|receipt| receipt.plan.is_some());
    if !has_reparent_plan && inputs.records.len() > MAX_SPLIT_COMMITS {
        return Err(VerifyError::Resources {
            message: format!(
                "verification output contains {} split units; limit is {MAX_SPLIT_COMMITS}",
                inputs.records.len()
            ),
        });
    }
    if let Some(receipt) = receipt
        && let Some(plan) = receipt.plan.clone()
    {
        return verify_reparent_with_backend(backend, inputs, receipt, &plan, options);
    }
    verify_ordinary_with_backend(backend, inputs, receipt_error, options)
}

fn is_tree_mode(mode: u32) -> bool {
    mode & 0o170_000 == 0o040_000
}

fn is_regular_mode(mode: u32) -> bool {
    mode & 0o170_000 == 0o100_000
}

fn finding(
    code: &str,
    severity: Severity,
    path: Option<String>,
    unit: Option<usize>,
    message: String,
) -> Finding {
    Finding {
        code: code.to_owned(),
        severity,
        path,
        unit,
        message,
    }
}

fn has_error_code(findings: &[Finding], prefix: &str) -> bool {
    findings
        .iter()
        .any(|finding| finding.severity == Severity::Error && finding.code.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use super::{
        MAX_COMMIT_OBJECT_BYTES, MAX_OUTPUT_COMMITS, MAX_REPEATED_TEXT_PROOF_BYTES,
        MAX_TREE_ENTRY_VISITS, MAX_TREE_EVIDENCE_BYTES, RetainedEvidenceBudget,
        TreeTraversalBudget, VerifyOptions, VerifyReport, audit_stable_scripts,
        canonical_commit_message_matches, flatten_tree, linear_range, parse_range, tree_changes,
        validate_commit_record,
    };
    use crate::check::{Finding, Severity, Summary};
    use gitmonger_fixtures::GitRepository;
    use gitmonger_vcs::{
        BackendError, CommitRecord, CommitSpec, RefEdit, RefValue, RepoState, Signature, Storage,
        TextEdit, TreeEntry, VcsBackend, Writer,
    };

    const BASE_TIME: i64 = 1_700_000_000;

    fn split_history(overlapping: bool) -> (GitRepository, String, String, String) {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("src/data.txt", b"a\nb\nc\nd\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");

        repository
            .write_file(
                "src/data.txt",
                if overlapping {
                    b"Z\nb\nc\nD\n"
                } else {
                    b"A\nb\nc\nD\n"
                },
            )
            .expect("against file");
        repository.add_all().expect("stage against");
        let against = repository
            .commit_at("fixture: against", BASE_TIME + 1)
            .expect("against commit");

        repository
            .git(&["checkout", "--quiet", "-b", "split", &base])
            .expect("split branch");
        repository
            .write_file("src/data.txt", b"A\nb\nc\nd\n")
            .expect("first split file");
        repository.add_all().expect("stage first split");
        repository
            .commit_at("fixture: first", BASE_TIME + 2)
            .expect("first split commit");
        if overlapping {
            repository
                .write_file("src/data.txt", b"Z\nb\nc\nd\n")
                .expect("overlapping split file");
            repository.add_all().expect("stage overlap");
            repository
                .commit_at("fixture: overlap", BASE_TIME + 3)
                .expect("overlap commit");
        }
        repository
            .write_file(
                "src/data.txt",
                if overlapping {
                    b"Z\nb\nc\nD\n"
                } else {
                    b"A\nb\nc\nD\n"
                },
            )
            .expect("last split file");
        repository.add_all().expect("stage last split");
        let head = repository
            .commit_at("fixture: last", BASE_TIME + 4)
            .expect("last split commit");
        (repository, base, head, against)
    }

    fn install_plan_ref(
        repository: &GitRepository,
        target: &str,
        text: &str,
        expected: Option<&str>,
    ) -> String {
        let mut writer = Writer::open(repository.path(), Storage::Persistent).expect("writer");
        let committer = writer.runner().expect("fixture committer");
        let plan_oid = writer
            .store_plan(target, text, &committer)
            .expect("plan commit");
        writer
            .edit_refs(
                &[RefEdit {
                    name: format!("refs/gitmonger/plans/{target}"),
                    expected: expected.map(str::to_owned),
                    new: Some(plan_oid.clone()),
                }],
                &committer,
            )
            .expect("plan ref");
        plan_oid
    }

    fn test_commit(oid: &str, parent: Option<&str>) -> CommitRecord {
        CommitRecord {
            oid: oid.to_owned(),
            tree: "tree".to_owned(),
            parents: parent.into_iter().map(str::to_owned).collect(),
            author: Signature {
                name: "author".to_owned(),
                email: "author@example.invalid".to_owned(),
                seconds: 0,
                offset: 0,
            },
            committer: Signature {
                name: "committer".to_owned(),
                email: "committer@example.invalid".to_owned(),
                seconds: 0,
                offset: 0,
            },
            message: "message".to_owned(),
            extra_headers: Vec::new(),
        }
    }

    struct ChainBackend {
        commits: HashMap<String, CommitRecord>,
    }

    impl ChainBackend {
        fn unsupported<T>() -> Result<T, BackendError> {
            Err(BackendError::new(
                "repo.unsupported",
                "bounded linear-range test backend does not write repository state",
            ))
        }
    }

    impl VcsBackend for ChainBackend {
        fn inspect(
            &self,
            _target: &str,
            _base: &str,
        ) -> Result<gitmonger_vcs::Snapshot, BackendError> {
            Self::unsupported()
        }

        fn state(&self) -> Result<RepoState, BackendError> {
            Self::unsupported()
        }

        fn read_commit(&self, revision: &str) -> Result<CommitRecord, BackendError> {
            self.commits.get(revision).cloned().ok_or_else(|| {
                BackendError::unknown_object(revision, "test commit is not in the chain")
            })
        }

        fn tree_of(&self, _revision: &str) -> Result<String, BackendError> {
            Self::unsupported()
        }

        fn build_tree(
            &mut self,
            _base_tree: &str,
            _target_tree: &str,
            _paths: &[String],
        ) -> Result<String, BackendError> {
            Self::unsupported()
        }

        fn commit(&mut self, _spec: &CommitSpec) -> Result<String, BackendError> {
            Self::unsupported()
        }

        fn store_plan(
            &mut self,
            _parent: &str,
            _text: &str,
            _committer: &Signature,
        ) -> Result<String, BackendError> {
            Self::unsupported()
        }

        fn runner(&self) -> Result<Signature, BackendError> {
            Self::unsupported()
        }

        fn signing_default(&self) -> Result<bool, BackendError> {
            Self::unsupported()
        }

        fn signature_state(&self, _oid: &str) -> Result<char, BackendError> {
            Self::unsupported()
        }

        fn ref_value(&self, _name: &str) -> Result<Option<String>, BackendError> {
            Self::unsupported()
        }

        fn refs(&self, _prefix: &str) -> Result<Vec<RefValue>, BackendError> {
            Self::unsupported()
        }

        fn edit_refs(
            &mut self,
            _edits: &[RefEdit],
            _committer: &Signature,
        ) -> Result<(), BackendError> {
            Self::unsupported()
        }

        fn published(
            &self,
            _target: &str,
            _branch: &str,
        ) -> Result<gitmonger_vcs::Published, BackendError> {
            Self::unsupported()
        }

        fn read_blob(&self, _oid: &str) -> Result<Vec<u8>, BackendError> {
            Self::unsupported()
        }

        fn read_tree(&self, _tree: &str) -> Result<Vec<(String, TreeEntry)>, BackendError> {
            Self::unsupported()
        }
    }

    fn linear_chain(count: usize) -> (ChainBackend, CommitRecord) {
        let base = test_commit("base", None);
        let base_oid = base.oid.clone();
        let mut commits = HashMap::with_capacity(count.saturating_add(1));
        commits.insert(base_oid.clone(), base);
        let mut parent = base_oid;
        let mut head = None;
        for index in 0..count {
            let oid = format!("commit-{index}");
            let record = test_commit(&oid, Some(&parent));
            parent = oid;
            head = Some(record.clone());
            commits.insert(record.oid.clone(), record);
        }
        (
            ChainBackend { commits },
            head.expect("linear chain has a head"),
        )
    }

    #[test]
    fn linear_range_enforces_the_combined_output_commit_limit() {
        let (backend, head) = linear_chain(MAX_OUTPUT_COMMITS);
        let bounded = linear_range(&backend, "base..head", "base", head, 0)
            .expect("104,096 output commits are within the bound");
        assert_eq!(bounded.records.len(), MAX_OUTPUT_COMMITS);

        let (backend, head) = linear_chain(MAX_OUTPUT_COMMITS + 1);
        let error = linear_range(&backend, "base..head", "base", head, 0)
            .err()
            .expect("104,097 output commits must exceed the bound");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains("104096"));
    }

    #[test]
    fn commit_record_bounds_include_identity_and_headers() {
        let mut identity = test_commit("identity", Some("base"));
        identity.author.name = "x".repeat(MAX_COMMIT_OBJECT_BYTES);
        let error =
            validate_commit_record(&identity).expect_err("oversized identity must be rejected");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains("identities"));

        let mut headers = test_commit("headers", Some("base"));
        headers.extra_headers = vec![("x-header".to_owned(), vec![b'x'; MAX_COMMIT_OBJECT_BYTES])];
        let error =
            validate_commit_record(&headers).expect_err("oversized header must be rejected");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains("headers"));
    }

    #[test]
    fn tree_evidence_budget_rejects_exhaustion_without_large_materialization() {
        let mut visits = TreeTraversalBudget {
            entry_visits: MAX_TREE_ENTRY_VISITS,
            bytes: 0,
        };
        assert_eq!(
            visits.visit(0).expect_err("entry budget").code(),
            "repo.resources"
        );

        let mut bytes = RetainedEvidenceBudget {
            bytes: MAX_TREE_EVIDENCE_BYTES,
        };
        assert_eq!(
            bytes
                .retain(1, "tree evidence")
                .expect_err("evidence budget")
                .code(),
            "repo.resources"
        );
    }

    #[test]
    fn tree_change_evidence_rejects_exhaustion_without_large_materialization() {
        let entry = TreeEntry {
            oid: "blob".to_owned(),
            mode: 0o100_644,
        };
        let before = BTreeMap::from([("a.txt".to_owned(), entry.clone())]);
        let after = BTreeMap::from([(
            "a.txt".to_owned(),
            TreeEntry {
                oid: "other".to_owned(),
                ..entry
            },
        )]);
        let mut budget = TreeTraversalBudget {
            entry_visits: 0,
            bytes: MAX_TREE_EVIDENCE_BYTES,
        };
        let error = tree_changes(&before, &after, &mut budget, 0)
            .expect_err("tree change evidence must be bounded");
        assert_eq!(error.code(), "repo.resources");
    }

    #[test]
    fn flatten_tree_rejects_exhausted_budget_before_backend_read() {
        let (backend, _) = linear_chain(1);
        let mut budget = TreeTraversalBudget {
            entry_visits: MAX_TREE_ENTRY_VISITS,
            bytes: 0,
        };
        let error = flatten_tree(&backend, "tree", &mut budget, 0)
            .expect_err("exhausted traversal must reject before tree read");
        assert_eq!(error.code(), "repo.resources");
    }

    #[test]
    fn flatten_tree_accepts_repeated_subtree_oids_at_distinct_paths() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("left/data.txt", b"same\n")
            .expect("left file");
        repository
            .write_file("right/data.txt", b"same\n")
            .expect("right file");
        repository.add_all().expect("stage files");
        let head = repository
            .commit_at("repeated subtree", BASE_TIME)
            .expect("commit");
        let left_tree = repository
            .git(&["rev-parse", &format!("{head}:left")])
            .expect("left tree")
            .trim()
            .to_owned();
        let right_tree = repository
            .git(&["rev-parse", &format!("{head}:right")])
            .expect("right tree")
            .trim()
            .to_owned();
        assert_eq!(left_tree, right_tree);

        let backend = Writer::open(repository.path(), Storage::Memory).expect("writer");
        let record = backend.read_commit(&head).expect("head record");
        let mut budget = TreeTraversalBudget::default();
        let entries = flatten_tree(&backend, &record.tree, &mut budget, 0).expect("flatten tree");
        assert!(entries.contains_key("left/data.txt"));
        assert!(entries.contains_key("right/data.txt"));
    }

    #[test]
    fn range_parser_requires_one_nonempty_separator() {
        assert!(matches!(parse_range("base..head"), Ok(("base", "head"))));
        for range in ["", "base", "..head", "base..", "base...head", "a..b..c"] {
            assert!(parse_range(range).is_err(), "{range}");
        }
        let message = |range| match parse_range(range) {
            Err(super::VerifyError::InvalidRange { message, .. }) => message,
            other => panic!("{range}: {other:?}"),
        };
        assert_eq!(message("base"), "expected exactly one separator");
        assert_eq!(
            message("a..b..c"),
            "expected non-empty base and head with exactly one separator"
        );
    }

    #[test]
    fn commit_message_match_preserves_canonical_trailing_newline() {
        let unit = crate::model::Unit {
            message: "subject".to_owned(),
            body: Some("body\n".to_owned()),
            paths: Vec::new(),
            hunks: Vec::new(),
        };
        assert!(canonical_commit_message_matches(&unit, "subject\n\nbody\n"));
        assert!(!canonical_commit_message_matches(&unit, "subject\n\nbody"));
        let malformed_subject = crate::model::Unit {
            message: "subject\n".to_owned(),
            body: None,
            paths: Vec::new(),
            hunks: Vec::new(),
        };
        assert!(canonical_commit_message_matches(
            &malformed_subject,
            "subject\n"
        ));
        assert!(!canonical_commit_message_matches(
            &malformed_subject,
            "subject\n\n"
        ));
    }

    #[test]
    fn report_exit_precedence_is_repo_then_verify_then_coverage() {
        let make = |code: &str| Finding {
            code: code.to_owned(),
            severity: Severity::Error,
            path: None,
            unit: None,
            message: String::new(),
        };
        let base = VerifyReport {
            gate: None,
            findings: vec![make("coverage.duplicate")],
            summary: Summary {
                units: 1,
                paths: 1,
                assigned: 1,
            },
            base: "b".to_owned(),
            head: "h".to_owned(),
            against: "a".to_owned(),
            tree: "t".to_owned(),
            commits: Vec::new(),
            matches: false,
        };
        assert_eq!(base.exit_code(), 2);
        let mut verify = base.clone();
        verify.findings.push(make("verify.tree_mismatch"));
        assert_eq!(verify.exit_code(), 4);
        let mut repo = verify;
        repo.findings.push(make("repo.invalid_revision"));
        assert_eq!(repo.exit_code(), 5);
    }

    #[test]
    fn options_default_to_non_strict_signatures() {
        assert!(!VerifyOptions::default().require_good_signature);
        assert!(!VerifyOptions::default().allow_unsigned);
    }

    #[test]
    fn repeated_disjoint_text_hunks_use_stable_base_positions() {
        let scripts = vec![
            vec![TextEdit {
                before_start: 0,
                before_end: 1,
                after_start: 0,
                after_end: 1,
            }],
            vec![TextEdit {
                before_start: 3,
                before_end: 4,
                after_start: 3,
                after_end: 4,
            }],
        ];
        let audit = audit_stable_scripts(4, &scripts).expect("bounded audit");
        assert!(!audit.overlap);
    }

    #[test]
    fn repeated_text_span_storage_stays_within_the_proof_budget() {
        let span = size_of::<super::StableSpan>();
        let index_bytes =
            |lines: usize| super::PriorHunks::slots(lines).expect("small index") * size_of::<u32>();
        // An empty base still pays for the index's sentinel slots.
        let budget_spans = (MAX_REPEATED_TEXT_PROOF_BYTES - index_bytes(0)) / span;
        assert_eq!(
            budget_spans * span + index_bytes(0),
            MAX_REPEATED_TEXT_PROOF_BYTES
        );
        let over_budget = |error: super::VerifyError| {
            assert_eq!(error.code(), "repo.resources");
            assert!(
                error.message().contains("repeated-text proof budget"),
                "{}",
                error.message()
            );
        };
        assert!(super::ensure_stable_span_budget(0, budget_spans, 0, 0).is_ok());
        assert!(super::ensure_stable_span_budget(0, budget_spans - 4, 2, 2).is_ok());
        over_budget(
            super::ensure_stable_span_budget(0, budget_spans - 4, 2, 3).expect_err("one over"),
        );
        over_budget(super::ensure_stable_span_budget(usize::MAX, 1, 0, 0).expect_err("overflow"));
        // A base line costs one label and three index slots.
        let base_lines =
            (MAX_REPEATED_TEXT_PROOF_BYTES - index_bytes(0)) / (span + 3 * size_of::<u32>());
        assert!(super::ensure_stable_span_budget(base_lines, base_lines, 0, 0).is_ok());
        over_budget(
            super::ensure_stable_span_budget(base_lines + 1, base_lines + 1, 0, 0)
                .expect_err("one base line over"),
        );

        // Labels alone over the budget fail before any label is allocated.
        over_budget(audit_stable_scripts(budget_spans + 1, &[]).expect_err("labels"));
        // One base line rewritten as a budget's worth of lines fails before
        // the replacement is reserved, however small the base is.
        let script = vec![vec![TextEdit {
            before_start: 0,
            before_end: 1,
            after_start: 0,
            after_end: budget_spans,
        }]];
        over_budget(audit_stable_scripts(4, &script).expect_err("replacement"));
    }

    #[test]
    fn repeated_overlapping_text_hunks_are_duplicate_coverage() {
        let scripts = vec![
            vec![TextEdit {
                before_start: 0,
                before_end: 1,
                after_start: 0,
                after_end: 1,
            }],
            vec![TextEdit {
                before_start: 0,
                before_end: 1,
                after_start: 0,
                after_end: 1,
            }],
        ];
        let audit = audit_stable_scripts(2, &scripts).expect("bounded audit");
        assert!(audit.overlap);
        assert_eq!(audit.commit, Some(2));
    }

    #[test]
    fn foreign_verify_reports_disjoint_coverage_and_unsigned_status() {
        let (repository, base, head, against) = split_history(false);
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(
            report
                .findings
                .iter()
                .all(|finding| finding.code != "coverage.duplicate")
        );
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "verify.signature")
        );
        assert_eq!(report.exit_code(), 4);
    }

    #[test]
    fn foreign_verify_allows_unsigned_history_with_warning() {
        let (repository, base, head, against) = split_history(false);
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions {
                allow_unsigned: true,
                ..VerifyOptions::default()
            },
        )
        .expect("foreign verify");
        assert!(report.matches);
        assert_eq!(report.exit_code(), 0);
        assert!(report.findings.iter().any(|finding| {
            finding.code == "verify.signature"
                && finding.severity == Severity::Warn
                && finding.message.contains("accepted by --allow-unsigned")
        }));
    }

    #[test]
    fn verify_rejects_conflicting_signature_policies() {
        let (repository, base, head, against) = split_history(false);
        let error = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions {
                require_good_signature: true,
                allow_unsigned: true,
                ..VerifyOptions::default()
            },
        )
        .expect_err("conflicting signature policies");
        assert_eq!(error.code(), "usage");
    }

    #[test]
    fn foreign_verify_reports_overlapping_repeated_path() {
        let (repository, base, head, against) = split_history(true);
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(report.findings.iter().any(|finding| {
            finding.code == "coverage.duplicate" && finding.path.as_deref() == Some("src/data.txt")
        }));
        assert_eq!(report.exit_code(), 4);
    }

    #[test]
    fn foreign_verify_reports_tree_mismatch_without_requiring_clean_head() {
        let (repository, base, head, _against) = split_history(false);
        repository
            .write_file("src/data.txt", b"working copy is dirty\n")
            .expect("dirty tracked file");
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &base,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "verify.tree_mismatch")
        );
        assert_eq!(report.exit_code(), 4);
    }

    #[test]
    fn foreign_verify_rejects_repeated_mode_transition() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("src/data.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");

        repository
            .set_executable("src/data.txt")
            .expect("target mode");
        repository
            .write_file("src/data.txt", b"target\n")
            .expect("target file");
        repository.add_all().expect("stage target");
        let against = repository
            .commit_at("fixture: against", BASE_TIME + 1)
            .expect("target commit");

        repository
            .git(&["checkout", "--quiet", "-b", "split", &base])
            .expect("split branch");
        repository
            .set_executable("src/data.txt")
            .expect("split mode");
        repository.add_all().expect("stage mode");
        repository
            .commit_at("fixture: mode", BASE_TIME + 2)
            .expect("mode commit");
        repository
            .write_file("src/data.txt", b"target\n")
            .expect("split content");
        repository.add_all().expect("stage content");
        let head = repository
            .commit_at("fixture: content", BASE_TIME + 3)
            .expect("content commit");

        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(report.findings.iter().any(|finding| {
            finding.code == "coverage.duplicate" && finding.path.as_deref() == Some("src/data.txt")
        }));
    }

    #[cfg(unix)]
    #[test]
    fn foreign_verify_rejects_repeated_symlink_transition() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("src/data.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");

        repository
            .remove_file("src/data.txt")
            .expect("remove target file");
        repository
            .symlink(std::path::Path::new("target-a"), "src/data.txt")
            .expect("target link");
        repository.add_all().expect("stage target link");
        let against = repository
            .commit_at("fixture: against", BASE_TIME + 1)
            .expect("target commit");

        repository
            .git(&["checkout", "--quiet", "-b", "split", &base])
            .expect("split branch");
        repository
            .remove_file("src/data.txt")
            .expect("remove split file");
        repository
            .symlink(std::path::Path::new("target-a"), "src/data.txt")
            .expect("first split link");
        repository.add_all().expect("stage first link");
        repository
            .commit_at("fixture: link one", BASE_TIME + 2)
            .expect("first link commit");
        repository
            .remove_file("src/data.txt")
            .expect("remove first link");
        repository
            .symlink(std::path::Path::new("target-b"), "src/data.txt")
            .expect("second split link");
        repository.add_all().expect("stage second link");
        let head = repository
            .commit_at("fixture: link two", BASE_TIME + 3)
            .expect("second link commit");

        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("foreign verify");
        assert!(report.findings.iter().any(|finding| {
            finding.code == "coverage.duplicate" && finding.path.as_deref() == Some("src/data.txt")
        }));
    }

    #[test]
    fn foreign_verify_rejects_merge_range_as_repository_error() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("base.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");
        repository
            .write_file("main.txt", b"main\n")
            .expect("main file");
        repository.add_all().expect("stage main");
        repository
            .commit_at("fixture: main", BASE_TIME + 1)
            .expect("main commit");
        repository
            .git(&["checkout", "--quiet", "-b", "side", &base])
            .expect("side branch");
        repository
            .write_file("side.txt", b"side\n")
            .expect("side file");
        repository.add_all().expect("stage side");
        repository
            .commit_at("fixture: side", BASE_TIME + 2)
            .expect("side commit");
        repository
            .git(&["checkout", "--quiet", "main"])
            .expect("main branch");
        repository
            .git(&["merge", "--quiet", "--no-ff", "--no-edit", "side"])
            .expect("merge commit");
        let head = repository.head_oid().expect("merge head");

        let error = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &head,
            &VerifyOptions::default(),
        )
        .expect_err("merge range must fail");
        assert_eq!(error.code(), "repo.non_linear_range");
        assert_eq!(error.exit_code(), 5);
    }

    #[test]
    fn foreign_verify_rejects_non_ancestor_range_as_repository_error() {
        let repository = GitRepository::new().expect("temporary repository");
        repository
            .write_file("base.txt", b"base\n")
            .expect("base file");
        repository.add_all().expect("stage base");
        let _base = repository
            .commit_at("fixture: base", BASE_TIME)
            .expect("base commit");
        repository
            .write_file("head.txt", b"head\n")
            .expect("head file");
        repository.add_all().expect("stage head");
        let head = repository
            .commit_at("fixture: head", BASE_TIME + 1)
            .expect("head commit");
        repository
            .git(&["checkout", "--quiet", "--orphan", "unrelated"])
            .expect("orphan branch");
        repository
            .git(&["rm", "--quiet", "-r", "--cached", "."])
            .expect("clear orphan index");
        repository
            .remove_file("base.txt")
            .expect("remove base file");
        repository
            .remove_file("head.txt")
            .expect("remove head file");
        repository
            .write_file("other.txt", b"other\n")
            .expect("other file");
        repository.add_all().expect("stage other");
        let unrelated = repository
            .commit_at("fixture: unrelated", BASE_TIME + 2)
            .expect("unrelated commit");
        repository
            .git(&["checkout", "--quiet", "main"])
            .expect("restore main");

        let error = super::verify(
            repository.path(),
            &format!("{unrelated}..{head}"),
            &head,
            &VerifyOptions::default(),
        )
        .expect_err("non-ancestor range must fail");
        assert_eq!(error.code(), "repo.non_linear_range");
        assert_eq!(error.exit_code(), 5);
    }

    #[test]
    fn foreign_verify_checks_matching_and_drifting_plan_provenance() {
        let (repository, base, head, against) = split_history(false);
        let plan = format!(
            "[meta]\ntarget = \"{against}\"\nbase = \"{base}\"\n\n[[unit]]\nmessage = \"fixture: first\"\npaths = [\"src/data.txt\"]\n\n[[unit]]\nmessage = \"fixture: last\"\npaths = [\"src/data.txt\"]\n"
        );
        let plan_oid = install_plan_ref(&repository, &against, &plan, None);
        let matching = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("matching provenance");
        assert!(
            !matching
                .findings
                .iter()
                .any(|finding| finding.code == "verify.plan_drift")
        );

        let drifted_plan = plan.replace("fixture: last", "fixture: changed");
        install_plan_ref(&repository, &against, &drifted_plan, Some(&plan_oid));
        let drifted = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("drifted provenance");
        assert!(
            drifted
                .findings
                .iter()
                .any(|finding| finding.code == "verify.plan_drift")
        );
    }

    #[test]
    fn foreign_verify_accepts_dirty_detached_readonly_state() {
        let (repository, base, head, against) = split_history(false);
        repository
            .write_file("untracked.txt", b"dirty\n")
            .expect("untracked file");
        repository
            .git(&["checkout", "--quiet", "--detach", &head])
            .expect("detach head");
        let report = super::verify(
            repository.path(),
            &format!("{base}..{head}"),
            &against,
            &VerifyOptions::default(),
        )
        .expect("dirty detached verify");
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| finding.code.starts_with("repo."))
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| finding.code == "verify.tree_mismatch")
        );
    }
}
