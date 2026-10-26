//! Signature evidence must belong to the audited object and ignore display settings.
#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::process::Command;

use gitmonger_core::model::{Meta, Policy, Signer, Unit};
use gitmonger_core::{ApplyOptions, Plan, Severity, Timestamps, VerifyOptions};
use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{CommitSpec, SignMode, Storage, Writer};
use tempfile::TempDir;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

fn fixture() -> Result<(GitRepository, Plan)> {
    let repository = GitRepository::new()?;
    for path in ["first.txt", "second.txt"] {
        repository.write_file(path, b"base\n")?;
    }
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    for path in ["first.txt", "second.txt"] {
        repository.write_file(path, b"target\n")?;
    }
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    let plan = Plan {
        meta: Meta {
            base,
            target,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: Policy {
            sign: Some(true),
            ..Policy::default()
        },
        units: ["first.txt", "second.txt"]
            .into_iter()
            .map(|path| Unit {
                message: format!("Change {path}"),
                body: None,
                paths: vec![path.to_owned()],
                hunks: Vec::new(),
            })
            .collect(),
    };
    Ok((repository, plan))
}

fn configure_ssh(repository: &GitRepository) -> Result<TempDir> {
    let directory = tempfile::tempdir()?;
    let key = directory.path().join("key");
    let key_text = key.to_str().ok_or("non-UTF-8 key path")?;
    ensure(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f", key_text])
            .status()?
            .success(),
        "ssh-keygen failed",
    )?;
    trust_key(&directory)?;
    repository.git(&["config", "gpg.format", "ssh"])?;
    repository.git(&["config", "user.signingKey", key_text])?;
    repository.git(&[
        "config",
        "gpg.ssh.allowedSignersFile",
        directory
            .path()
            .join("allowed-signers")
            .to_str()
            .ok_or("non-UTF-8 allowed signers path")?,
    ])?;
    repository.git(&["config", "log.showSignature", "true"])?;
    Ok(directory)
}

fn trust_key(directory: &TempDir) -> Result {
    fs::write(
        directory.path().join("allowed-signers"),
        format!(
            "fixture@gitmonger.invalid {}",
            fs::read_to_string(directory.path().join("key.pub"))?
        ),
    )?;
    Ok(())
}

fn oracle_status(repository: &GitRepository, oid: &str) -> Result<String> {
    Ok(repository
        .git(&[
            "--no-replace-objects",
            "show",
            "--no-show-signature",
            "-s",
            "--format=%G?",
            oid,
            "--",
        ])?
        .trim()
        .to_owned())
}

#[test]
fn strict_apply_rejects_untrusted_display_output_then_accepts_trusted_signatures() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "strict_apply_rejects_untrusted_display_output_then_accepts_trusted_signatures",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    for signer in [Signer::Gix, Signer::Git] {
        let (repository, mut plan) = fixture()?;
        plan.policy.signer = signer;
        let keys = configure_ssh(&repository)?;
        fs::write(keys.path().join("allowed-signers"), b"")?;
        let options = ApplyOptions {
            write: true,
            require_good_signature: true,
            ..ApplyOptions::default()
        };
        let Err(error) = gitmonger_core::apply(repository.path(), &plan, &options) else {
            return Err("strict apply published an untrusted SSH signature".into());
        };
        ensure(error.code() == "repo.signature_invalid", &error.to_string())?;
        ensure(error.to_string().contains("status U"), "expected status U")?;
        ensure(
            repository.head_oid()? == plan.meta.target,
            "branch moved on failure",
        )?;
        ensure(
            repository.git(&["status", "--porcelain"])?.is_empty(),
            "dirty on failure",
        )?;

        trust_key(&keys)?;
        let applied = gitmonger_core::apply(repository.path(), &plan, &options)?;
        ensure(
            applied.applied && applied.commits.len() == 2,
            "split not published",
        )?;
        ensure(
            applied.tree == repository.tree_oid(&plan.meta.target)?,
            "tree changed",
        )?;
        for commit in &applied.commits {
            ensure(commit.signature == Some('G'), "reported signature is not G")?;
            ensure(
                oracle_status(&repository, &commit.oid)? == "G",
                "Git rejected signature",
            )?;
        }
        let report = gitmonger_core::verify(
            repository.path(),
            &format!("{}..{}", plan.meta.base, applied.head),
            &plan.meta.target,
            &VerifyOptions {
                require_good_signature: true,
                ..VerifyOptions::default()
            },
        )?;
        ensure(
            report.matches && report.findings.is_empty(),
            &format!("{report:?}"),
        )?;
        ensure(
            gitmonger_core::undo(repository.path(), true)?.applied,
            "undo failed",
        )?;
        ensure(
            repository.head_oid()? == plan.meta.target,
            "undo did not restore target",
        )?;
        ensure(
            repository.git(&["status", "--porcelain"])?.is_empty(),
            "dirty after undo",
        )?;
    }
    Ok(())
}

fn signed_alternative(repository: &GitRepository, target: &str) -> Result<String> {
    use gitmonger_vcs::VcsBackend;

    let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
    let source = writer.read_commit(target)?;
    Ok(writer.commit(&CommitSpec {
        tree: source.tree,
        parents: source.parents,
        author: source.author,
        committer: source.committer,
        message: "Signed alternative payload\n".to_owned(),
        extra_headers: Vec::new(),
        sign: SignMode::Native,
    })?)
}

#[test]
fn foreign_verify_preserves_untrusted_status_under_signature_display() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "foreign_verify_preserves_untrusted_status_under_signature_display",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let (repository, plan) = fixture()?;
    let keys = configure_ssh(&repository)?;
    let signed = signed_alternative(&repository, &plan.meta.target)?;
    fs::write(keys.path().join("allowed-signers"), b"")?;
    ensure(
        oracle_status(&repository, &signed)? == "U",
        "fixture is not untrusted",
    )?;
    for strict in [true, false] {
        let report = gitmonger_core::verify(
            repository.path(),
            &format!("{}..{signed}", plan.meta.base),
            &plan.meta.target,
            &VerifyOptions {
                require_good_signature: strict,
                ..VerifyOptions::default()
            },
        )?;
        ensure(report.matches != strict, "strict/default D2 policy changed")?;
        ensure(
            report
                .commits
                .first()
                .is_some_and(|commit| commit.signature == 'U'),
            "wrong signature status",
        )?;
        ensure(report.findings.len() == 1, &format!("{report:?}"))?;
        let finding = report.findings.first().ok_or("missing signature finding")?;
        ensure(
            finding.code == "verify.signature"
                && finding.severity
                    == if strict {
                        Severity::Error
                    } else {
                        Severity::Warn
                    },
            &format!("{finding:?}"),
        )?;
    }
    Ok(())
}

#[test]
fn foreign_verify_rejects_unsigned_object_despite_good_signed_replacement() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "foreign_verify_rejects_unsigned_object_despite_good_signed_replacement",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let (repository, plan) = fixture()?;
    let _keys = configure_ssh(&repository)?;
    let signed = signed_alternative(&repository, &plan.meta.target)?;
    ensure(
        oracle_status(&repository, &signed)? == "G",
        "replacement not signed",
    )?;
    ensure(
        oracle_status(&repository, &plan.meta.target)? == "N",
        "source is signed",
    )?;
    repository.git(&["replace", &plan.meta.target, &signed])?;
    ensure(
        repository
            .git(&[
                "show",
                "--no-show-signature",
                "-s",
                "--format=%G?",
                &plan.meta.target,
            ])?
            .trim()
            == "G",
        "Git replacement fixture is not active",
    )?;
    for strict in [false, true] {
        let report = gitmonger_core::verify(
            repository.path(),
            &format!("{}..{}", plan.meta.base, plan.meta.target),
            &plan.meta.target,
            &VerifyOptions {
                require_good_signature: strict,
                ..VerifyOptions::default()
            },
        )?;
        ensure(
            !report.matches && report.exit_code() == 4,
            "replacement signature was accepted",
        )?;
        ensure(
            report
                .commits
                .first()
                .is_some_and(|commit| commit.oid == plan.meta.target && commit.signature == 'N'),
            "signature was not attributed to the original unsigned object",
        )?;
        ensure(
            report.findings.len() == 1
                && report
                    .findings
                    .first()
                    .is_some_and(|finding| finding.code == "verify.signature"),
            &format!("{report:?}"),
        )?;
    }
    ensure(
        repository.head_oid()? == plan.meta.target,
        "verify moved HEAD",
    )?;
    ensure(
        repository.git(&["status", "--porcelain"])?.is_empty(),
        "verify dirtied checkout",
    )?;
    Ok(())
}

fn ensure(condition: bool, message: &str) -> Result {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}
