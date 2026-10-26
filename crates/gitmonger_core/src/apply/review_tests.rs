//! Regressions for writer/verifier agreement and provenance publication.

use super::prepare::{self, Prepared};
use super::publish;
use super::replay;
use super::series::{self, Series};
use super::{ApplyError, ApplyOptions};
use crate::metadata::Timestamp;
use crate::{Plan, model};
use gitmonger_fixtures::{BlobFixture, GitRepository};
use gitmonger_vcs::write::{CommitSpec, RefEdit, SignMode, Signature, Storage, VcsBackend, Writer};
use std::collections::BTreeMap;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

const COMMIT_LIMIT: usize = crate::limits::MAX_COMMIT_OBJECT_BYTES;

fn fixture_plan(fixture: &BlobFixture) -> Plan {
    let mut plan =
        model::parse(fixture.reference_plan(), model::PlanFormat::Toml).expect("fixture plan");
    plan.policy.sign = Some(false);
    plan
}

fn prepared_series() -> (BlobFixture, Writer, Prepared, Series) {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let plan = fixture_plan(&fixture);
    let mut backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
    let options = ApplyOptions::default();
    let mut prepared =
        prepare::prepare(&backend, repository.path(), &plan, &options).expect("prepare");
    let series = series::build_series(
        &mut backend,
        &mut prepared,
        &options,
        None,
        &mut || {
            Ok(Timestamp {
                seconds: 1_800_000_000,
                offset: 0,
            })
        },
        &mut |_, _| {},
    )
    .expect("memory series");
    (fixture, backend, prepared, series)
}

#[test]
fn unit_count_limit_precedes_repository_inspection_and_replay() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut plan = fixture_plan(&fixture);
    let unit = plan.units.first().expect("fixture unit").clone();
    plan.units = vec![unit; crate::limits::MAX_SPLIT_COMMITS + 1];
    plan.meta.target = "missing-target".to_owned();
    let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
    let Err(error) = prepare::prepare(&backend, repository.path(), &plan, &ApplyOptions::default())
    else {
        panic!("oversized plan accepted");
    };
    assert_eq!(error.code(), "plan.resources");
    assert_eq!(error.exit_code(), 2);
}

#[test]
fn unsigned_preview_does_not_require_an_actual_good_signature() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let plan = fixture_plan(&fixture);
    let head = repository.head_oid().expect("head");
    let report = replay::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            require_good_signature: true,
            ..ApplyOptions::default()
        },
    )
    .expect("unsigned preview");
    assert!(report.unsigned_preview);
    assert!(!report.applied);
    assert_eq!(repository.head_oid().expect("unchanged head"), head);
}

#[test]
fn provenance_budget_requires_single_parent_ancestry_to_the_source() {
    let (_fixture, mut backend, prepared, series) = prepared_series();
    let valid = backend
        .store_plan(&prepared.snapshot.target, "plan", &prepared.runner)
        .expect("valid plan record");
    let template = backend.read_commit(&valid).expect("plan record");
    for parents in [
        Vec::new(),
        vec![
            prepared.snapshot.target.clone(),
            prepared.snapshot.base.clone(),
        ],
        vec![prepared.snapshot.base.clone()],
    ] {
        let malformed = backend
            .commit(&CommitSpec {
                tree: template.tree.clone(),
                parents,
                author: template.author.clone(),
                committer: template.committer.clone(),
                message: template.message.clone(),
                extra_headers: Vec::new(),
                sign: SignMode::Off,
            })
            .expect("malformed provenance record");
        let error = publish::ensure_plan_budget(
            &backend,
            &prepared,
            &series,
            &malformed,
            &prepared.snapshot.target,
        )
        .expect_err("malformed ancestry must fail");
        assert_eq!(error.code(), "repo.provenance");
    }
}

#[test]
fn provenance_depth_accepts_the_boundary_and_rejects_exhaustion() {
    let (_fixture, mut backend, prepared, series) = prepared_series();
    let mut current = prepared.snapshot.target.clone();
    for _ in 0..crate::limits::MAX_PROVENANCE_COMMITS {
        current = backend
            .store_plan(&current, "plan", &prepared.runner)
            .expect("bounded provenance chain");
    }
    publish::ensure_plan_budget(
        &backend,
        &prepared,
        &series,
        &current,
        &prepared.snapshot.target,
    )
    .expect("exact provenance bound");
    current = backend
        .store_plan(&current, "plan", &prepared.runner)
        .expect("extra node");
    let error = publish::ensure_plan_budget(
        &backend,
        &prepared,
        &series,
        &current,
        &prepared.snapshot.target,
    )
    .expect_err("exhausted ancestry must fail");
    assert_eq!(error.code(), "repo.resources");
}

#[test]
fn malformed_existing_provenance_prevents_branch_publication() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let plan = fixture_plan(&fixture);
    let mut backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
    let runner = backend.runner().expect("runner");
    let source = backend.read_commit(&plan.meta.target).expect("source");
    let stored = backend
        .store_plan(&source.oid, "plan", &runner)
        .expect("plan record");
    let tree = backend.tree_of(&stored).expect("plan tree");
    let malformed = backend
        .commit(&CommitSpec {
            tree,
            parents: vec![
                source.oid.clone(),
                source.parents.first().expect("source parent").clone(),
            ],
            author: runner.clone(),
            committer: runner.clone(),
            message: "malformed provenance\n".to_owned(),
            extra_headers: Vec::new(),
            sign: SignMode::Off,
        })
        .expect("malformed prior provenance");
    let plan_ref = format!("refs/gitmonger/plans/{}", source.oid);
    backend
        .edit_refs(
            &[RefEdit {
                name: plan_ref.clone(),
                expected: None,
                new: Some(malformed.clone()),
            }],
            &runner,
        )
        .expect("install malformed fixture ref");
    drop(backend);
    let error = replay::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect_err("publication must reject malformed ancestry");
    assert_eq!(error.code(), "repo.provenance");
    assert_eq!(repository.head_oid().expect("unchanged branch"), source.oid);
    let backend = Writer::open(repository.path(), Storage::Persistent).expect("backend");
    assert_eq!(
        backend.ref_value(&plan_ref).expect("prior provenance"),
        Some(malformed)
    );
    assert_eq!(
        backend.refs("refs/gitmonger/backup/").expect("backups"),
        [] as [gitmonger_vcs::RefValue; 0]
    );
    assert_eq!(
        repository
            .git(&["status", "--porcelain"])
            .expect("clean status"),
        ""
    );
}

/// A two-unit split of `a.txt` and `b.txt` above an unrelated base file.
fn two_unit_split() -> TestResult<(GitRepository, Plan)> {
    let repository = GitRepository::new()?;
    repository.write_file("base.txt", b"base\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("a.txt", b"a\n")?;
    repository.write_file("b.txt", b"b\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    let unit = |path: &str| model::Unit {
        message: format!("add {path}"),
        body: None,
        paths: vec![path.to_owned()],
        hunks: Vec::new(),
    };
    let plan = Plan {
        meta: model::Meta {
            target,
            base,
            timestamps: model::Timestamps::Preserve,
            schedule: None,
        },
        policy: model::Policy {
            sign: Some(false),
            ..model::Policy::default()
        },
        units: vec![unit("a.txt"), unit("b.txt")],
    };
    Ok((repository, plan))
}

fn configure_ssh_signer(repository: &GitRepository) -> TestResult<tempfile::TempDir> {
    let keys = tempfile::tempdir()?;
    let key = keys.path().join("signing-key");
    let key_text = key.to_str().ok_or("signing-key path is not UTF-8")?;
    let status = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "gitmonger", "-f"])
        .arg(&key)
        .status()?;
    if !status.success() {
        return Err("ssh-keygen failed".into());
    }
    let public = std::fs::read_to_string(key.with_extension("pub"))?;
    let allowed = keys.path().join("allowed-signers");
    std::fs::write(
        &allowed,
        format!("fixture@gitmonger.invalid namespaces=\"git\" {public}"),
    )?;
    let allowed_text = allowed
        .to_str()
        .ok_or("allowed-signers path is not UTF-8")?;
    repository.git(&["config", "gpg.format", "ssh"])?;
    repository.git(&["config", "user.signingKey", key_text])?;
    repository.git(&["config", "gpg.ssh.allowedSignersFile", allowed_text])?;
    Ok(keys)
}

/// Every commit object in the repository's object database, with its size.
fn commit_sizes(repository: &GitRepository) -> TestResult<BTreeMap<String, usize>> {
    let listing = repository.git(&[
        "cat-file",
        "--batch-all-objects",
        "--batch-check=%(objecttype) %(objectname) %(objectsize)",
    ])?;
    let mut commits = BTreeMap::new();
    for line in listing.lines() {
        if let Some(commit) = line.strip_prefix("commit ") {
            let (oid, size) = commit.split_once(' ').ok_or("malformed object listing")?;
            commits.insert(oid.to_owned(), size.parse()?);
        }
    }
    Ok(commits)
}

/// Serialized size of the unsigned commit for a spec without extra headers.
fn unsigned_commit_bytes(spec: &CommitSpec) -> usize {
    let identity = |field: &str, who: &Signature| {
        let minutes = who.offset.unsigned_abs() / 60;
        let sign = if who.offset < 0 { '-' } else { '+' };
        format!(
            "{field} {} <{}> {} {sign}{:02}{:02}\n",
            who.name,
            who.email,
            who.seconds,
            minutes / 60,
            minutes % 60
        )
        .len()
    };
    let parents = spec
        .parents
        .iter()
        .map(|parent| format!("parent {parent}\n").len())
        .sum::<usize>();
    format!("tree {}\n", spec.tree).len()
        + parents
        + identity("author", &spec.author)
        + identity("committer", &spec.committer)
        + 1
        + spec.message.len()
}

#[test]
fn library_plan_message_over_commit_limit_writes_no_commit_or_run_ref() {
    let (repository, mut plan) = two_unit_split().expect("fixture");
    // The CLI's plan-file cap excludes this message; a library plan does not.
    plan.policy.body_wrap = 0;
    plan.units[0].body = Some("x".repeat(20 * 1024 * 1024));
    let head = repository.head_oid().expect("head");
    let commits = commit_sizes(&repository).expect("commits");
    let error = replay::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect_err("oversized commit text must be rejected");
    assert_eq!(error.code(), "repo.resources");
    assert_eq!(error.exit_code(), 5);
    assert!(
        error
            .to_string()
            .starts_with("commit message, identities and headers have "),
        "{error}"
    );
    assert!(error.run_ref.is_none());
    assert_eq!(repository.head_oid().expect("unchanged branch"), head);
    assert_eq!(commit_sizes(&repository).expect("commits"), commits);
    assert_eq!(
        repository
            .git(&["for-each-ref", "refs/gitmonger/"])
            .expect("refs"),
        ""
    );
    assert_eq!(
        repository.git(&["status", "--porcelain"]).expect("status"),
        ""
    );
}

/// Apply `plan` with its second split commit resized to `unsigned_bytes`
/// before signing, and return the expected failure.
fn apply_with_second_commit_resized(
    repository: &GitRepository,
    plan: &Plan,
    unsigned_bytes: usize,
) -> TestResult<ApplyError> {
    let mut backend = Writer::open(repository.path(), Storage::Persistent)?;
    let result = replay::apply_backend(
        &mut backend,
        repository.path(),
        plan,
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
        |unit, spec| {
            // `unsigned_commit_bytes` does not model extra headers.
            if unit == 2 && spec.extra_headers.is_empty() {
                let headers = unsigned_commit_bytes(spec).saturating_sub(spec.message.len());
                let length = unsigned_bytes.saturating_sub(headers).saturating_sub(1);
                spec.message = format!("{}\n", "x".repeat(length));
            }
        },
    );
    match result {
        Ok(_) => Err("apply accepted an oversized commit".into()),
        Err(error) => Ok(error),
    }
}

/// Commits created since `before`, split into bounded and oversized ones.
fn new_commits(
    repository: &GitRepository,
    before: &BTreeMap<String, usize>,
) -> TestResult<(Vec<String>, Vec<String>)> {
    let (mut bounded, mut oversized) = (Vec::new(), Vec::new());
    for (oid, size) in commit_sizes(repository)? {
        if before.contains_key(&oid) {
            continue;
        }
        if size > COMMIT_LIMIT {
            oversized.push(oid);
        } else {
            bounded.push(oid);
        }
    }
    Ok((bounded, oversized))
}

#[test]
fn commit_over_limit_in_any_signing_mode_leaves_branch_and_run_ref_bounded() {
    for (sign, signer) in [
        (false, model::Signer::Gix),
        (true, model::Signer::Gix),
        (true, model::Signer::Git),
    ] {
        let label = format!("sign={sign} signer={signer:?}");
        // Only the signed cases need `ssh-keygen`; the unsigned case runs
        // everywhere.
        if sign
            && gitmonger_fixtures::skip_without_host_tool(
                &format!(
                    "commit_over_limit_in_any_signing_mode_leaves_branch_and_run_ref_bounded ({label})"
                ),
                &["ssh-keygen"],
            )
        {
            continue;
        }
        let (repository, mut plan) = two_unit_split().expect("fixture");
        plan.policy.sign = Some(sign);
        plan.policy.signer = signer;
        let _keys = sign.then(|| configure_ssh_signer(&repository).expect("signer"));
        let head = repository.head_oid().expect("head");
        let commits = commit_sizes(&repository).expect("commits");
        // Unsigned, the second commit exceeds the limit by one byte. Signed,
        // its payload is exactly at the limit, so only the signature header
        // pushes the completed object over it.
        let unsigned_bytes = if sign { COMMIT_LIMIT } else { COMMIT_LIMIT + 1 };
        let error = apply_with_second_commit_resized(&repository, &plan, unsigned_bytes)
            .expect("second commit exceeds the limit");

        assert_eq!(error.code(), "repo.resources", "{label}: {error}");
        assert_eq!(error.exit_code(), 5, "{label}");
        let (bounded, oversized) = new_commits(&repository, &commits).expect("new commits");
        let message = error.to_string();
        let limit = format!("bytes; limit is {COMMIT_LIMIT} bytes");
        match (sign, signer) {
            (false, _) => assert!(
                message.starts_with(&format!("commit object has {} {limit}", COMMIT_LIMIT + 1)),
                "{label}: {message}"
            ),
            (true, model::Signer::Gix) => assert!(
                message.starts_with("commit object has ") && message.contains(&limit),
                "{label}: {message}"
            ),
            (true, model::Signer::Git) => {
                // Git wrote the object before the bounded read refused it;
                // no ref names it.
                let [object] = oversized.as_slice() else {
                    panic!("{label}: Git left {oversized:?}");
                };
                assert!(
                    message.starts_with(&format!("commit or tag `{object}` has ")),
                    "{label}: {message}"
                );
                let reachable = repository.git(&["rev-list", "--all"]).expect("rev-list");
                assert!(!reachable.lines().any(|oid| oid == object), "{label}");
            }
        }
        if !(sign && signer == model::Signer::Git) {
            assert_eq!(oversized, [] as [String; 0], "{label}");
        }

        // The run ref still names the first split commit, the only bounded
        // commit created.
        let run_ref = error.run_ref.clone().expect("run ref is retained");
        let run_head = repository.rev_parse(&run_ref).expect("run head");
        assert_eq!(bounded, std::slice::from_ref(&run_head), "{label}");
        let run_parent = repository.rev_parse(&format!("{run_head}^"));
        assert_eq!(run_parent.expect("run parent"), plan.meta.base, "{label}");
        let refs = repository.git(&["for-each-ref", "--format=%(refname)", "refs/gitmonger/"]);
        assert_eq!(refs.expect("refs").trim(), run_ref, "{label}");
        let branch = repository.head_oid().expect("branch");
        assert_eq!(branch, head, "{label}");
        let status = repository.git(&["status", "--porcelain"]).expect("status");
        assert_eq!(status, "", "{label}");
    }
}
