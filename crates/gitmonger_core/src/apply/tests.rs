//! Apply transaction behavior tests.

use super::prepare::append_trailer;
use super::replay::apply_backend;
use super::{ApplyError, ApplyOptions, ApplyReport};
use crate::metadata::Timestamp;
use crate::model;
use gitmonger_fixtures::{BlobFixture, GitRepository, blob_fixture};
use gitmonger_vcs::RefValue;
use gitmonger_vcs::write::{CommitSpec, RefEdit, SignMode, Storage, VcsBackend, Writer};

#[test]
fn repeated_clock_reserves_distinct_slots_and_provenance_chains() {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
                    crate::backups(
                        repository.path(),
                        /* prune */ true,
                        0,
                        /* write */ true,
                    )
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
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
    plan.policy.sign = Some(false);
    let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
    let source = backend.read_commit("HEAD").expect("source");
    let concurrent = backend
        .commit(&CommitSpec {
            tree: source.tree,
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
        [] as [RefValue; 0]
    );
    assert_eq!(
        backend.refs("refs/gitmonger/backup/").expect("backups"),
        [] as [RefValue; 0]
    );
    assert!(error.run_ref.is_some());
}

#[test]
fn brief_signed_preview_stays_unsigned_with_explicit_signing_enabled() {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    repository
        .git(&["config", "user.name", "Configured Runner"])
        .expect("runner name");
    repository
        .git(&["config", "user.email", "runner@example.invalid"])
        .expect("runner email");
    let operator = "Configured Runner <runner@example.invalid>";
    let target = fixture.fixture().target_oid();
    let historical_committer = repository
        .git(&["show", "-s", "--format=%cn <%ce>", target])
        .expect("source committer");
    assert_ne!(operator, historical_committer.trim());
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
    plan.policy = model::Policy::brief_signed();
    let before = repository_state(repository);

    let report = super::replay::apply(repository.path(), &plan, &ApplyOptions::default())
        .expect("brief signed preview");

    assert!(report.unsigned_preview);
    assert!(!report.applied);
    assert!(
        report
            .commits
            .iter()
            .all(|commit| commit.signature.is_none())
    );
    for (commit, unit) in report.commits.iter().zip(&plan.units) {
        assert_eq!(
            commit.message,
            format!("{}\n\nSigned-off-by: {operator}\n", unit.message)
        );
    }

    let with_split_from = super::replay::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            trailer: Some(super::ApplyTrailer::SplitFrom),
            ..ApplyOptions::default()
        },
    )
    .expect("preview with Split-from trailer");
    for (commit, unit) in with_split_from.commits.iter().zip(&plan.units) {
        assert_eq!(
            commit.message,
            format!(
                "{}\n\nSigned-off-by: {operator}\nSplit-from: {target}\n",
                unit.message
            )
        );
    }
    assert_eq!(repository_state(repository), before);
}

fn trailer_plan(base: &str, head: &str) -> model::Plan {
    model::Plan {
        meta: model::Meta {
            target: format!("{base}..{head}"),
            base: base.to_owned(),
            timestamps: model::Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            signoff: true,
            ..model::Policy::default()
        },
        units: vec![
            model::Unit {
                message: "add net path".to_owned(),
                body: None,
                paths: vec!["net-added.txt".to_owned()],
                hunks: Vec::new(),
            },
            model::Unit {
                message: "update re-added path".to_owned(),
                body: None,
                paths: vec!["delete-readd.txt".to_owned()],
                hunks: Vec::new(),
            },
        ],
    }
}

#[test]
fn generated_signoff_finding_uses_one_based_nonfirst_unit() {
    let fixture = gitmonger_fixtures::ranges::range_fixture(false).expect("range fixture");
    let repository = &fixture.repository;
    repository
        .git(&["config", "user.name", "Configured Runner"])
        .expect("runner name");
    repository
        .git(&["config", "user.email", "runner@example.invalid"])
        .expect("runner email");
    let operator = "Configured Runner <runner@example.invalid>";
    let mut plan = trailer_plan(&fixture.base, &fixture.head);
    plan.units[1].body = Some(format!(
        "Signed-off-by: {operator}\nSigned-off-by: {operator}\n"
    ));

    let error = super::replay::apply(repository.path(), &plan, &ApplyOptions::default())
        .expect_err("duplicate operator signoff must be reported");

    let findings = error
        .findings
        .iter()
        .filter(|finding| finding.code == "policy.missing_trailer")
        .collect::<Vec<_>>();
    assert!(!findings.is_empty(), "expected signoff finding: {error:?}");
    assert!(
        findings.iter().all(|finding| finding.unit == Some(2)),
        "wrong one-based unit in findings: {findings:?}"
    );
}

#[test]
fn requiring_good_signature_rejects_explicit_unsigned_persistent_apply() {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
    plan.policy = model::Policy::brief_signed();
    plan.policy.sign = Some(false);
    let before = repository_state(repository);

    let error = super::replay::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            require_good_signature: true,
            ..ApplyOptions::default()
        },
    )
    .expect_err("disabled signing cannot satisfy the signature requirement");

    assert_eq!(error.code(), "policy.contradiction");
    assert!(error.run_ref.is_none());
    assert_eq!(repository_state(repository), before);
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
fn appending_an_existing_signoff_preserves_other_authored_trailers() {
    let mut body = Some(
        concat!(
            "Co-Authored-By: Coauthor <coauthor@example.test>\n",
            "Signed-off-by: Runner <runner@example.test>\n",
            "Signed-off-by: Other <other@example.test>\n",
            "Signed-off-by: Runner <runner@example.test>"
        )
        .to_owned(),
    );
    let original = body.clone();
    append_trailer(&mut body, "Signed-off-by", "Runner <runner@example.test>");
    let body = body.expect("body");
    assert_eq!(Some(body), original);
}

fn brief_descendant_fixture(
    message: impl FnOnce(&str) -> String,
) -> (GitRepository, model::Plan, String, String) {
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
    let runner = Writer::open(repository.path(), Storage::Memory)
        .expect("backend")
        .runner()
        .expect("runner");
    repository
        .write_file("a.txt", b"descendant\n")
        .expect("descendant file");
    repository.add_all().expect("descendant index");
    let runner = format!("{} <{}>", runner.name, runner.email);
    let original = repository
        .commit_at(&message(&runner), 1_700_000_002)
        .expect("descendant commit");
    let plan = model::Plan {
        meta: model::Meta {
            target,
            base,
            timestamps: model::Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            signoff: true,
            subject_max: 50,
            subject_only: true,
            ..model::Policy::default()
        },
        units: vec![model::Unit {
            message: "add target".to_owned(),
            body: None,
            paths: vec!["a.txt".to_owned()],
            hunks: Vec::new(),
        }],
    };
    (repository, plan, original, runner)
}

#[test]
fn strict_brief_policy_replays_compliant_signed_descendant_suffix() {
    let (repository, plan, original, runner) = brief_descendant_fixture(|runner| {
        format!("fix: preserve suffix\n\nSigned-off-by: {runner}\n")
    });
    let report = super::replay::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect("compliant descendant replay");
    assert!(report.applied);
    assert_eq!(report.original_head, original);
    assert_eq!(report.descendants.len(), 1);
    assert_eq!(
        report.descendants[0].message,
        format!("fix: preserve suffix\n\nSigned-off-by: {runner}\n")
    );
    assert_eq!(repository.head_oid().expect("new head"), report.head);
}

#[test]
fn strict_brief_policy_refuses_noncompliant_descendants_before_any_output() {
    let cases = [
        (
            "old prose",
            "fix: preserve suffix\n\nThis historical explanation is prose.\n",
            "policy.subject_only",
        ),
        (
            "long subject",
            "fix: this historical subject is intentionally longer than fifty characters\n",
            "message.subject_too_long",
        ),
        (
            "missing signoff",
            "fix: preserve suffix\n",
            "policy.missing_trailer",
        ),
        (
            "duplicate signoff",
            "fix: preserve suffix\n\nSigned-off-by: Runner <runner@example.test>\nSigned-off-by: Runner <runner@example.test>\n",
            "policy.subject_only",
        ),
        (
            "foreign signoff",
            "fix: preserve suffix\n\nSigned-off-by: Former Author <former@example.test>\n",
            "policy.missing_trailer",
        ),
    ];
    for (label, message, finding_code) in cases {
        assert_brief_refusal(label, message, finding_code);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RepositoryState {
    head: String,
    index: Vec<u8>,
    status: String,
    refs: String,
    objects: String,
}

fn repository_state(repository: &GitRepository) -> RepositoryState {
    RepositoryState {
        head: repository.head_oid().expect("head"),
        index: std::fs::read(repository.path().join(".git/index")).expect("index"),
        status: repository.git(&["status", "--porcelain"]).expect("status"),
        refs: repository
            .git(&["for-each-ref", "--format=%(refname) %(objectname)"])
            .expect("refs"),
        objects: repository
            .git(&[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ])
            .expect("objects"),
    }
}

fn assert_brief_refusal(label: &str, message: &str, finding_code: &str) {
    let (repository, plan, original, _) = brief_descendant_fixture(|_| message.to_owned());
    let before = repository_state(&repository);
    let marker = repository.path().join("must-not-run-gate");
    let marker_arg = marker.to_str().expect("marker path");
    let error = super::replay::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            gate: Some(crate::GateOptions {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "touch \"$1\"".into(),
                    "gitmonger-test".into(),
                    marker_arg.into(),
                ],
                ..crate::GateOptions::default()
            }),
            ..ApplyOptions::default()
        },
    )
    .expect_err("noncompliant descendant must be refused");
    assert_eq!(error.code(), finding_code, "{label}: {error}");
    assert_eq!(error.exit_code(), 2, "{label}: {error}");
    assert!(error.to_string().contains(&original), "{label}: {error}");
    assert!(
        error
            .to_string()
            .contains("Include it in the split or change the policy."),
        "{label}: {error}"
    );
    assert!(error.run_ref.is_none(), "{label}");
    assert!(!marker.exists(), "gate ran for {label}");
    assert_eq!(repository_state(&repository), before, "{label}");
}

#[test]
fn legacy_message_policy_still_replays_preserved_descendant_text() {
    let message = "old subject may exceed the brief limit and retain body prose\n\nHistorical prose stays intact.\n";
    let (repository, mut plan, _, _) = brief_descendant_fixture(|_| message.to_owned());
    plan.policy.subject_only = false;
    plan.policy.signoff = false;
    plan.policy.subject_max = 0;
    let report = super::replay::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect("explicit legacy policy replay");
    assert_eq!(report.descendants.len(), 1);
    assert_eq!(report.descendants[0].message, message);
}

#[test]
fn prose_override_allows_descendant_body_with_operator_signoff() {
    let message =
        "fix: preserve prose\n\nHistorical explanation remains.\n\nSigned-off-by: {runner}\n";
    let (repository, mut plan, _, runner) =
        brief_descendant_fixture(|runner| message.replace("{runner}", runner));
    plan.policy.subject_only = false;
    let report = super::replay::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect("prose descendant with operator signoff");
    assert_eq!(report.descendants.len(), 1);
    assert_eq!(
        report.descendants[0].message,
        message.replace("{runner}", &runner)
    );
}

#[test]
fn prose_override_still_enforces_enabled_subject_limit_and_signoff() {
    let cases = [
        (
            "missing signoff",
            "fix: preserve suffix\n\nHistorical explanation remains.\n",
            "policy.missing_trailer",
            "{runner}",
        ),
        (
            "long subject",
            "fix: this historical subject is intentionally longer than fifty characters\n\nHistorical prose.\n\nSigned-off-by: {runner}\n",
            "message.subject_too_long",
            "74 Unicode scalar values; maximum is 50",
        ),
    ];
    for (label, message, finding_code, expected_detail) in cases {
        let (repository, mut plan, original, runner) =
            brief_descendant_fixture(|runner| message.replace("{runner}", runner));
        plan.policy.subject_only = false;
        let error = super::replay::apply(
            repository.path(),
            &plan,
            &ApplyOptions {
                write: true,
                ..ApplyOptions::default()
            },
        )
        .expect_err("enabled metadata policy still applies to descendants");
        assert_eq!(error.code(), finding_code, "{label}: {error}");
        assert!(error.to_string().contains(finding_code), "{label}: {error}");
        assert!(error.to_string().contains(&original), "{label}: {error}");
        assert!(
            error
                .to_string()
                .contains(&expected_detail.replace("{runner}", &runner)),
            "{label}: {error}"
        );
        assert_eq!(repository.head_oid().expect("head"), original, "{label}");
        assert!(error.run_ref.is_none(), "{label}");
        assert_eq!(
            repository
                .git(&["for-each-ref", "--format=%(refname)", "refs/gitmonger/"])
                .expect("Gitmonger refs"),
            "",
            "{label}"
        );
    }
}

#[test]
fn corrupt_final_tree_leaves_only_run_ref_and_never_moves_branch() {
    let fixture = blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
        [] as [RefValue; 0]
    );
    assert_eq!(
        backend.refs("refs/gitmonger/plans/").expect("plans"),
        [] as [RefValue; 0]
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
    let mut plan =
        model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("reference plan");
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
        [] as [RefValue; 0]
    );
    assert_eq!(
        backend.refs("refs/gitmonger/plans/").expect("plans"),
        [] as [RefValue; 0]
    );
    assert_eq!(
        backend
            .refs("refs/gitmonger/reparents/")
            .expect("reparent receipts"),
        [] as [RefValue; 0]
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
) -> (BlobFixture, String, Result<ApplyReport, ApplyError>) {
    let fixture = blob_fixture().expect("fixture");
    let mut plan = model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("plan");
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
    let result = super::replay::apply(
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
    crate::admin::backups(
        repository.path(),
        /* prune */ false,
        0,
        /* write */ false,
    )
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
    let (fixture, source, result) = apply_with_run_refs("refs/gitmonger/run/main/", limit + 1, &[]);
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
