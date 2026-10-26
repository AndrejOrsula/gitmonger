//! Apply and verification agree on bounded hunk intermediate content.
#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::process::Command;

use gitmonger_core::model::{Meta, Policy, Unit};
use gitmonger_core::{ApplyOptions, Hunk, Plan, Timestamps, VerifyOptions};
use gitmonger_fixtures::{GitRepository, skip_without_host_tool};
use tempfile::TempDir;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

fn large_hunk_plan(repository: &GitRepository) -> Result<(Plan, usize)> {
    use std::fmt::Write as _;

    let mut separator = String::new();
    for index in 0..12 {
        writeln!(separator, "// unchanged {index}")?;
    }
    let mut before = vec![b'a'; 9 * 1024 * 1024];
    before.push(b'\n');
    before.extend_from_slice(separator.as_bytes());
    let mut after = separator.into_bytes();
    after.extend(std::iter::repeat_n(b'b', 9 * 1024 * 1024));
    after.push(b'\n');
    repository.write_file("lib.rs", &before)?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("lib.rs", &after)?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    let report = gitmonger_core::hunks(repository.path(), &target)?;
    let path = report.paths.first().ok_or("missing hunk path")?;
    ensure(path.path == "lib.rs", "unexpected hunk path")?;
    ensure(path.hunks.len() == 2, "expected two separate hunks")?;
    let plan = Plan {
        meta: Meta {
            target,
            base,
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: Policy {
            sign: Some(true),
            ..Policy::default()
        },
        units: path
            .hunks
            .iter()
            .rev()
            .enumerate()
            .map(|(index, hunk)| Unit {
                message: format!("split unit {}", index + 1),
                body: None,
                paths: Vec::new(),
                hunks: vec![Hunk {
                    path: "lib.rs".to_owned(),
                    index: hunk.index,
                    fingerprint: hunk.fingerprint.clone(),
                    lines: None,
                }],
            })
            .collect(),
    };
    Ok((plan, before.len() + after.len()))
}

#[test]
fn signed_hunk_intermediate_larger_than_endpoint_cap_verifies_and_undoes() -> Result {
    if skip_without_host_tool(
        "signed_hunk_intermediate_larger_than_endpoint_cap_verifies_and_undoes",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let repository = GitRepository::new()?;
    let (plan, endpoint_capacity) = large_hunk_plan(&repository)?;
    let base = plan.meta.base.as_str();
    let target = plan.meta.target.as_str();
    ensure(
        gitmonger_core::check_repository(repository.path(), &plan)?.ok(),
        "invalid plan",
    )?;
    let _signer = configure_ssh_signer(&repository)?;
    let applied = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            require_good_signature: true,
            ..ApplyOptions::default()
        },
    )?;
    let first = applied.commits.first().ok_or("missing split commit")?;
    let bytes = repository
        .git(&["cat-file", "-s", &format!("{}:lib.rs", first.oid)])?
        .trim()
        .parse::<usize>()?;
    ensure(
        bytes > 16 * 1024 * 1024,
        "intermediate must exceed endpoint cap",
    )?;
    ensure(
        bytes <= endpoint_capacity,
        "intermediate exceeds endpoint sum",
    )?;
    for commit in &applied.commits {
        ensure(
            repository
                .git(&["show", "-s", "--format=%G?", &commit.oid])?
                .trim()
                == "G",
            "Git did not verify the created signature",
        )?;
    }
    ensure(
        repository.tree_oid(&applied.head)? == repository.tree_oid(target)?,
        "final tree differs from target",
    )?;
    let verified = gitmonger_core::verify(
        repository.path(),
        &format!("{base}..{}", applied.head),
        target,
        &VerifyOptions {
            require_good_signature: true,
            ..VerifyOptions::default()
        },
    )?;
    ensure(
        verified.exit_code() == 0 && verified.matches && verified.findings.is_empty(),
        &format!("verification failed: {:?}", verified.findings),
    )?;
    ensure(
        gitmonger_core::undo(repository.path(), true)?.applied,
        "undo was not applied",
    )?;
    ensure(
        repository.head_oid()? == target,
        "undo did not restore target",
    )?;
    ensure(
        repository.git(&["status", "--porcelain"])?.is_empty(),
        "dirty after undo",
    )?;
    Ok(())
}

#[test]
fn repeated_text_rejects_blob_above_combined_endpoint_capacity() -> Result {
    let repository = GitRepository::new()?;
    repository.write_file("lib.rs", b"a\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("lib.rs", b"b\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    repository.git(&["checkout", "--quiet", "--detach", &base])?;
    repository.write_file("lib.rs", b"invented\n")?;
    repository.add_all()?;
    repository.commit_at("invented intermediate", 1_700_000_002)?;
    repository.write_file("lib.rs", b"b\n")?;
    repository.add_all()?;
    let head = repository.commit_at("same final tree", 1_700_000_003)?;
    let error = gitmonger_core::verify(
        repository.path(),
        &format!("{base}..{head}"),
        &target,
        &VerifyOptions::default(),
    )
    .err()
    .ok_or("intermediate read must respect the combined endpoint capacity")?;
    ensure(
        error.code() == "repo.resources",
        "unexpected rejection code",
    )?;
    ensure(
        error.to_string().contains("limit is 4 bytes"),
        "wrong intermediate limit",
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

fn configure_ssh_signer(repository: &GitRepository) -> Result<TempDir> {
    let directory = tempfile::tempdir()?;
    let key = directory.path().join("signing-key");
    let key_text = key.to_str().ok_or("non-UTF-8 key path")?;
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f", key_text])
        .status()?;
    if !status.success() {
        return Err("ssh-keygen failed".into());
    }
    let allowed = directory.path().join("allowed-signers");
    fs::write(
        &allowed,
        format!(
            "fixture@gitmonger.invalid namespaces=\"git\" {}",
            fs::read_to_string(key.with_extension("pub"))?
        ),
    )?;
    repository.git(&["config", "gpg.format", "ssh"])?;
    repository.git(&["config", "user.signingKey", key_text])?;
    repository.git(&[
        "config",
        "gpg.ssh.allowedSignersFile",
        allowed.to_str().ok_or("non-UTF-8 allowed signers path")?,
    ])?;
    Ok(directory)
}
