//! Review regressions for foreign verification and range message bounds.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use gitmonger_core::model::{self, Plan, Timestamps, Unit};
use gitmonger_core::{ApplyOptions, Hunk, VerifyOptions};
use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{
    BackendError, CommitRecord, CommitSpec, Published, RefEdit, RefValue, RepoState, Signature,
    Snapshot, Storage, TreeEntry, VcsBackend, Writer,
};

const MESSAGE_BUDGET: usize = 64 * 1024 * 1024;
const SUFFIX_RECORD_MESSAGE: usize = 13 * 1024 * 1024;

fn assert_failed_apply_cleanup(
    repository: &GitRepository,
    error: &gitmonger_core::ApplyError,
    original_head: &str,
    before_index: &str,
    before_status: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if repository.head_oid()? != original_head {
        return Err("branch moved after resource rejection".into());
    }
    if repository.git(&["write-tree"])? != before_index {
        return Err("index changed after resource rejection".into());
    }
    if repository.git(&["status", "--porcelain"])? != before_status {
        return Err("working tree changed after resource rejection".into());
    }
    let run_ref = error
        .run_ref
        .as_deref()
        .ok_or("resource rejection did not retain the run ref")?;
    for prefix in [
        "refs/gitmonger/backup/",
        "refs/gitmonger/plans/",
        "refs/gitmonger/reparents/",
    ] {
        if !repository
            .git(&["for-each-ref", "--format=%(refname)", prefix])?
            .trim()
            .is_empty()
        {
            return Err(format!("unexpected refs under {prefix}").into());
        }
    }
    let run_refs =
        repository.git(&["for-each-ref", "--format=%(refname)", "refs/gitmonger/run/"])?;
    if run_refs.trim() != run_ref {
        return Err("unexpected run refs after resource rejection".into());
    }
    Ok(())
}

fn raw_commit(
    repository: &GitRepository,
    tree: &str,
    parent: &str,
    header_value: &str,
    timestamp: i64,
) -> Result<String, Box<dyn std::error::Error>> {
    let identity = "Fixture Author <fixture@example.invalid>";
    let payload = format!(
        "tree {tree}\nparent {parent}\nauthor {identity} {timestamp} +0000\ncommitter {identity} {timestamp} +0000\nx-review {header_value}\n\nreview\n"
    );
    let path = repository.path().join("raw-commit");
    std::fs::write(&path, payload)?;
    let oid = repository.git(&["hash-object", "-t", "commit", "-w", "raw-commit"])?;
    std::fs::remove_file(path)?;
    let oid = oid.trim().to_owned();
    repository.git(&["update-ref", "HEAD", &oid])?;
    Ok(oid)
}

#[test]
fn reparent_with_large_headers_fits_foreign_verifier_budget() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("a.txt", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    let base = repository.commit_at("base", 1_700_000_000).expect("base");
    repository
        .write_file("a.txt", b"target\n")
        .expect("target file");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("target", 1_700_000_001)
        .expect("target");
    let target_tree = repository.tree_oid(&target).expect("target tree");
    let header_value = "x".repeat(14 * 1024 * 1024);
    let first = raw_commit(
        &repository,
        &target_tree,
        &target,
        &header_value,
        1_700_000_002,
    )
    .expect("first descendant");
    let original_head = raw_commit(
        &repository,
        &target_tree,
        &first,
        &header_value,
        1_700_000_003,
    )
    .expect("second descendant");

    let plan = Plan {
        meta: model::Meta {
            target: target.clone(),
            base: base.clone(),
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            ..model::Policy::default()
        },
        units: vec![Unit {
            message: "split target".to_owned(),
            body: None,
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }],
    };
    let applied = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect("reparent apply");
    assert_eq!(applied.original_head, original_head);
    let result = gitmonger_core::verify(
        repository.path(),
        &format!("{base}..{}", applied.head),
        &original_head,
        &VerifyOptions::default(),
    )
    .expect("foreign verification");
    assert!(
        result
            .findings
            .iter()
            .all(|finding| finding.code == "verify.signature")
    );
}

#[test]
fn apply_rejects_output_metadata_over_verifier_budget_before_branch_move() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("base.txt", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    let base = repository.commit_at("base", 1_700_000_000).expect("base");
    for index in 0..5 {
        repository
            .write_file(format!("file-{index}.txt"), b"target\n")
            .expect("target file");
    }
    repository.add_all().expect("stage target");
    let target_tree = repository
        .git(&["write-tree"])
        .expect("target tree")
        .trim()
        .to_owned();
    let target = raw_commit(
        &repository,
        &target_tree,
        &base,
        &"x".repeat(14 * 1024 * 1024),
        1_700_000_001,
    )
    .expect("target commit");
    let before_index = repository.git(&["write-tree"]).expect("index");
    let before_status = repository.git(&["status", "--porcelain"]).expect("status");
    let plan = Plan {
        meta: model::Meta {
            target: target.clone(),
            base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            ..model::Policy::default()
        },
        units: (0..5)
            .map(|index| Unit {
                message: format!("split {index}"),
                body: None,
                paths: vec![format!("file-{index}.txt")],
                hunks: Vec::new(),
            })
            .collect(),
    };
    let error = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect_err("output metadata must be bounded");
    assert_eq!(error.code(), "repo.resources");
    assert!(error.to_string().contains("67108864 bytes"));
    assert_failed_apply_cleanup(&repository, &error, &target, &before_index, &before_status)
        .expect("resource rejection cleanup");
}

#[test]
fn apply_rejects_reparent_transient_metadata_before_branch_move() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("base.txt", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    let base = repository.commit_at("base", 1_700_000_000).expect("base");
    for index in 0..3 {
        repository
            .write_file(format!("file-{index}.txt"), b"target\n")
            .expect("target file");
    }
    repository.add_all().expect("stage target");
    let target_tree = repository
        .git(&["write-tree"])
        .expect("target tree")
        .trim()
        .to_owned();
    let header_value = "x".repeat(14 * 1024 * 1024);
    let target = raw_commit(
        &repository,
        &target_tree,
        &base,
        &header_value,
        1_700_000_001,
    )
    .expect("target commit");
    let original_head = raw_commit(
        &repository,
        &target_tree,
        &target,
        &header_value,
        1_700_000_002,
    )
    .expect("descendant commit");
    let before_index = repository.git(&["write-tree"]).expect("index");
    let before_status = repository.git(&["status", "--porcelain"]).expect("status");
    let plan = Plan {
        meta: model::Meta {
            target,
            base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            ..model::Policy::default()
        },
        units: (0..3)
            .map(|index| Unit {
                message: format!("split {index}"),
                body: None,
                paths: vec![format!("file-{index}.txt")],
                hunks: Vec::new(),
            })
            .collect(),
    };
    let error = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect_err("reparent transient metadata must be bounded");
    assert_eq!(error.code(), "repo.resources");
    assert!(error.to_string().contains("67108864 bytes"));
    assert_failed_apply_cleanup(
        &repository,
        &error,
        &original_head,
        &before_index,
        &before_status,
    )
    .expect("resource rejection cleanup");
}

#[test]
fn foreign_hunk_audit_uses_bounded_blob_reads() {
    use std::fmt::Write as _;

    let repository = GitRepository::new().expect("repository");
    let mut base_text = String::new();
    let mut target_text = String::new();
    for index in 0..100 {
        writeln!(&mut base_text, "line-{index}").expect("base text");
        match index {
            0 => target_text.push_str("changed-first\n"),
            99 => target_text.push_str("changed-last\n"),
            _ => writeln!(&mut target_text, "line-{index}").expect("target text"),
        }
    }
    repository
        .write_file("src/lib.rs", base_text.as_bytes())
        .expect("base file");
    repository.add_all().expect("stage base");
    let base = repository.commit_at("base", 1_700_000_000).expect("base");
    repository
        .write_file("src/lib.rs", target_text.as_bytes())
        .expect("target file");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("target", 1_700_000_001)
        .expect("target");
    let report = gitmonger_core::hunks(repository.path(), &target).expect("hunks");
    let path = report
        .paths
        .iter()
        .find(|path| path.path == "src/lib.rs")
        .expect("path hunk report");
    assert!(path.hunks.len() >= 2, "{:?}", path.hunks);
    let units = path
        .hunks
        .iter()
        .take(2)
        .map(|hunk| Unit {
            message: format!("split {}", hunk.index),
            body: None,
            paths: Vec::new(),
            hunks: vec![Hunk {
                path: "src/lib.rs".to_owned(),
                index: hunk.index,
                fingerprint: hunk.fingerprint.clone(),
                lines: None,
            }],
        })
        .collect();
    let plan = Plan {
        meta: model::Meta {
            target,
            base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            ..model::Policy::default()
        },
        units,
    };
    let applied = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect("hunk apply");
    let backend = OverrideBackend {
        inner: Writer::open(repository.path(), Storage::Memory).expect("verification backend"),
        records: BTreeMap::new(),
        reject_unbounded: true,
    };
    let result = gitmonger_core::verify::verify_with_backend(
        &backend,
        &format!("{}..{}", applied.base, applied.head),
        &applied.source,
        &VerifyOptions::default(),
    )
    .expect("bounded hunk audit");
    assert!(
        result
            .findings
            .iter()
            .all(|finding| finding.code == "verify.signature")
    );
}

#[test]
fn range_without_inherited_trailers_still_enforces_message_budget() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("a.txt", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    let base = repository.commit_at("base", 1_700_000_000).expect("base");
    repository
        .write_file("a.txt", b"target\n")
        .expect("target file");
    repository.add_all().expect("stage target");
    let head = repository
        .commit_at("target", 1_700_000_001)
        .expect("target");

    let plan = Plan {
        meta: model::Meta {
            target: format!("{base}..{head}"),
            base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            body_wrap: 0,
            sign: Some(false),
            ..model::Policy::default()
        },
        units: vec![Unit {
            message: "split target".to_owned(),
            body: Some("x".repeat(MESSAGE_BUDGET + 1)),
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }],
    };

    let report = gitmonger_core::check_repository(repository.path(), &plan).expect("check");
    let resource = report
        .findings
        .iter()
        .find(|finding| finding.code == "repo.resources")
        .expect("message budget finding");
    assert!(resource.message.contains("64 MiB"));
}

#[test]
fn denied_inherited_trailers_still_enforce_message_budget() {
    let fixture = gitmonger_fixtures::ranges::range_fixture(/* multiple_authors: */ false)
        .expect("range fixture");
    let plan = Plan {
        meta: model::Meta {
            target: format!("{}..{}", fixture.base, fixture.head),
            base: fixture.base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            body_wrap: 0,
            deny_trailers: vec!["co-authored-by".to_owned()],
            sign: Some(false),
            ..model::Policy::default()
        },
        units: vec![Unit {
            message: "split target".to_owned(),
            body: Some("x".repeat(MESSAGE_BUDGET + 1)),
            paths: vec!["net-added.txt".to_owned()],
            hunks: Vec::new(),
        }],
    };

    let report = gitmonger_core::check_repository(fixture.repository.path(), &plan).expect("check");
    let resource = report
        .findings
        .iter()
        .find(|finding| finding.code == "repo.resources")
        .expect("message budget finding");
    assert!(resource.message.contains("64 MiB"));
}

#[test]
fn reparent_suffix_counts_against_output_retained_text_budget() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("a.txt", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    let base = repository.commit_at("base", 1_700_000_000).expect("base");
    repository
        .write_file("a.txt", b"target\n")
        .expect("target file");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("target", 1_700_000_001)
        .expect("target");

    for index in 0..5 {
        repository
            .write_file("a.txt", format!("descendant-{index}\n").as_bytes())
            .expect("descendant file");
        repository.add_all().expect("stage descendant");
        repository
            .commit_at(&format!("descendant {index}"), 1_700_000_002 + index)
            .expect("descendant");
    }
    let original_head = repository.head_oid().expect("original head");

    let source_backend = Writer::open(repository.path(), Storage::Memory).expect("source backend");
    let mut source_records = Vec::new();
    let mut current = source_backend
        .read_commit(&original_head)
        .expect("source head");
    while current.oid != target {
        let parent = current.parents.first().expect("source parent").clone();
        source_records.push(current);
        current = source_backend.read_commit(&parent).expect("source parent");
    }

    let plan = Plan {
        meta: model::Meta {
            target: target.clone(),
            base: base.clone(),
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            ..model::Policy::default()
        },
        units: vec![Unit {
            message: "split target".to_owned(),
            body: None,
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }],
    };
    let applied = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect("reparent apply");

    let mut overrides = BTreeMap::new();
    for record in source_records {
        let mut replacement = record.clone();
        replacement.message = "x".repeat(SUFFIX_RECORD_MESSAGE);
        overrides.insert(record.oid, replacement);
    }
    let backend = OverrideBackend {
        inner: Writer::open(repository.path(), Storage::Memory).expect("verification backend"),
        records: overrides,
        reject_unbounded: false,
    };
    let error = gitmonger_core::verify::verify_with_backend(
        &backend,
        &format!("{base}..{}", applied.head),
        &original_head,
        &VerifyOptions::default(),
    )
    .expect_err("suffix aggregate must be bounded");
    assert_eq!(error.code(), "repo.resources");
    assert!(error.message().contains("67108864 bytes"));
}

struct OverrideBackend {
    inner: Writer,
    records: BTreeMap<String, CommitRecord>,
    reject_unbounded: bool,
}

impl VcsBackend for OverrideBackend {
    fn inspect(&self, target: &str, base: &str) -> Result<Snapshot, BackendError> {
        self.inner.inspect(target, base)
    }

    fn state(&self) -> Result<RepoState, BackendError> {
        self.inner.state()
    }

    fn read_commit(&self, revision: &str) -> Result<CommitRecord, BackendError> {
        if let Some(record) = self.records.get(revision) {
            return Ok(record.clone());
        }
        self.inner.read_commit(revision)
    }

    fn tree_of(&self, revision: &str) -> Result<String, BackendError> {
        self.inner.tree_of(revision)
    }

    fn build_tree(
        &mut self,
        base_tree: &str,
        target_tree: &str,
        paths: &[String],
    ) -> Result<String, BackendError> {
        self.inner.build_tree(base_tree, target_tree, paths)
    }

    fn commit(&mut self, spec: &CommitSpec) -> Result<String, BackendError> {
        self.inner.commit(spec)
    }

    fn store_plan(
        &mut self,
        parent: &str,
        text: &str,
        committer: &Signature,
    ) -> Result<String, BackendError> {
        self.inner.store_plan(parent, text, committer)
    }

    fn runner(&self) -> Result<Signature, BackendError> {
        self.inner.runner()
    }

    fn signing_default(&self) -> Result<bool, BackendError> {
        self.inner.signing_default()
    }

    fn signature_state(&self, oid: &str) -> Result<char, BackendError> {
        self.inner.signature_state(oid)
    }

    fn ref_value(&self, name: &str) -> Result<Option<String>, BackendError> {
        self.inner.ref_value(name)
    }

    fn refs(&self, prefix: &str) -> Result<Vec<RefValue>, BackendError> {
        self.inner.refs(prefix)
    }

    fn edit_refs(&mut self, edits: &[RefEdit], committer: &Signature) -> Result<(), BackendError> {
        self.inner.edit_refs(edits, committer)
    }

    fn published(&self, target: &str, branch: &str) -> Result<Published, BackendError> {
        self.inner.published(target, branch)
    }

    fn read_blob(&self, oid: &str) -> Result<Vec<u8>, BackendError> {
        if self.reject_unbounded {
            return Err(BackendError::new(
                "repo.resources",
                "unbounded blob read reached review backend",
            ));
        }
        self.inner.read_blob(oid)
    }

    fn read_blob_bounded(&self, oid: &str, limit: usize) -> Result<Vec<u8>, BackendError> {
        self.inner.read_blob_bounded(oid, limit)
    }

    fn read_tree(&self, tree: &str) -> Result<Vec<(String, TreeEntry)>, BackendError> {
        if self.reject_unbounded {
            return Err(BackendError::new(
                "repo.resources",
                "unbounded tree read reached review backend",
            ));
        }
        self.inner.read_tree(tree)
    }

    fn read_tree_bounded(
        &self,
        tree: &str,
        limit: usize,
    ) -> Result<Vec<(String, TreeEntry)>, BackendError> {
        self.inner.read_tree_bounded(tree, limit)
    }
}
