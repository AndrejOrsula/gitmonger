//! Explicit foreign verification gates and working-copy restoration.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gitmonger_core::{CacheMode, GateOptions, VerifyOptions};
use gitmonger_fixtures::{GitRepository, skip_without_host_tool};
use gitmonger_vcs::{Storage, Writer};
use tempfile::TempDir;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

fn ensure(condition: bool, message: impl Into<String>) -> Result {
    if condition {
        Ok(())
    } else {
        Err(message.into().into())
    }
}

struct SignedHistory {
    repository: GitRepository,
    _signer_home: TempDir,
    base: String,
    head: String,
    against: String,
}

fn files(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut result = BTreeMap::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            result.extend(files(&path)?);
        } else {
            let bytes = fs::read(&path)?;
            result.insert(path, bytes);
        }
    }
    Ok(result)
}

fn repository_refs(repository: &GitRepository) -> Result<String> {
    Ok(repository
        .git(&["for-each-ref", "--format=%(refname) %(objectname)"])?
        .trim()
        .to_owned())
}

fn object_state(repository: &GitRepository) -> Result<String> {
    Ok(repository.git(&["count-objects", "-v"])?.trim().to_owned())
}

fn gate_options() -> VerifyOptions {
    VerifyOptions {
        require_good_signature: false,
        allow_unsigned: false,
        gate: Some(GateOptions {
            argv: vec![
                "git".to_owned(),
                "status".to_owned(),
                "--porcelain".to_owned(),
            ],
            keep_going: false,
            cache: CacheMode::Use,
            timeout: None,
        }),
    }
}

fn signed_history() -> Result<SignedHistory> {
    let repository = GitRepository::new()?;
    repository.write_file("src/data.txt", b"a\nb\n")?;
    repository.add_all()?;
    let base = repository.commit_at("fixture: base", 1_700_000_000)?;

    let signer_home = tempfile::tempdir()?;
    let private_key = signer_home.path().join("signing-key");
    let private_key_text = private_key
        .to_str()
        .ok_or("signing key path is not UTF-8")?;
    let key = Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "gitmonger verify gate",
            "-f",
            private_key_text,
        ])
        .status()?;
    if !key.success() {
        return Err("ssh-keygen failed".into());
    }
    let public_key = fs::read_to_string(private_key.with_extension("pub"))?;
    let allowed_signers = signer_home.path().join("allowed-signers");
    fs::write(
        &allowed_signers,
        format!("fixture@gitmonger.invalid namespaces=\"git\" {public_key}"),
    )?;
    let allowed_signers_text = allowed_signers
        .to_str()
        .ok_or("allowed signers path is not UTF-8")?;
    repository.git(&["config", "gpg.format", "ssh"])?;
    repository.git(&["config", "user.signingKey", private_key_text])?;
    repository.git(&["config", "gpg.ssh.allowedSignersFile", allowed_signers_text])?;
    repository.git(&["config", "commit.gpgSign", "true"])?;

    repository.write_file("src/data.txt", b"A\nb\n")?;
    repository.add_all()?;
    let _first = repository.commit_at("fixture: first", 1_700_000_001)?;
    repository.write_file("src/data.txt", b"A\nB\n")?;
    repository.add_all()?;
    let against = repository.commit_at("fixture: against", 1_700_000_002)?;

    repository.git(&["checkout", "--quiet", "-b", "split", &base])?;
    repository.write_file("src/data.txt", b"A\nb\n")?;
    repository.add_all()?;
    let _split_first = repository.commit_at("fixture: first", 1_700_000_003)?;
    repository.write_file("src/data.txt", b"A\nB\n")?;
    repository.add_all()?;
    let head = repository.commit_at("fixture: against", 1_700_000_004)?;

    let status = repository.git(&["show", "-s", "--format=%G?", &head])?;
    if status.trim() != "G" {
        return Err(format!("expected a good SSH signature, got {status}").into());
    }
    Ok(SignedHistory {
        repository,
        _signer_home: signer_home,
        base,
        head,
        against,
    })
}

#[test]
fn gated_verify_restores_detached_head_and_writes_no_gate_notes() -> Result {
    if skip_without_host_tool(
        "gated_verify_restores_detached_head_and_writes_no_gate_notes",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let history = signed_history()?;
    let repository = &history.repository;
    repository.git(&["checkout", "--quiet", "--detach", &history.head])?;
    let before_files = files(repository.path())?;
    let before_refs = repository_refs(repository)?;
    let before_objects = object_state(repository)?;

    let report = gitmonger_core::verify(
        repository.path(),
        &format!("{}..{}", history.base, history.head),
        &history.against,
        &gate_options(),
    )?;
    let gate = report.gate.as_ref().ok_or("gate report is missing")?;
    ensure(gate.restored, "gate did not restore the original checkout")?;
    ensure(
        report.exit_code() == 0,
        format!("gate verification findings: {:?}", report.findings),
    )?;
    ensure(
        repository.head_oid()? == history.head,
        "gate changed detached HEAD",
    )?;
    ensure(
        repository
            .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .is_err(),
        "gate attached the detached HEAD",
    )?;
    ensure(
        files(repository.path())? == before_files,
        "gate changed working-copy files",
    )?;
    ensure(
        repository_refs(repository)? == before_refs,
        "gate changed repository refs",
    )?;
    ensure(
        object_state(repository)? == before_objects,
        "gate changed repository objects",
    )?;
    ensure(
        !repository.path().join(".git/gitmonger-gate.lock").exists(),
        "operation lock was not released",
    )?;
    ensure(
        repository
            .git(&[
                "for-each-ref",
                "--format=%(refname)",
                "refs/notes/gitmonger/gate",
            ])?
            .trim()
            .is_empty(),
        "gated verify wrote cache notes",
    )?;
    Ok(())
}

#[test]
fn gated_verify_refuses_dirty_working_copy_before_checkout() -> Result {
    if skip_without_host_tool(
        "gated_verify_refuses_dirty_working_copy_before_checkout",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let history = signed_history()?;
    let repository = &history.repository;
    repository.write_file("untracked.txt", b"keep\n")?;
    let before_files = files(repository.path())?;
    let before_head = repository.head_oid()?;
    let before_refs = repository_refs(repository)?;
    let before_objects = object_state(repository)?;

    let Err(error) = gitmonger_core::verify(
        repository.path(),
        &format!("{}..{}", history.base, history.head),
        &history.against,
        &gate_options(),
    ) else {
        return Err("dirty gated verify unexpectedly succeeded".into());
    };
    ensure(
        error.code() == "repo.dirty",
        format!("wrong dirty-working-copy error code: {}", error.code()),
    )?;
    ensure(
        error.exit_code() == 5,
        format!("wrong dirty-working-copy exit code: {}", error.exit_code()),
    )?;
    ensure(
        repository.head_oid()? == before_head,
        "dirty verify changed HEAD",
    )?;
    ensure(
        files(repository.path())? == before_files,
        "dirty verify changed working-copy files",
    )?;
    ensure(
        repository_refs(repository)? == before_refs,
        "dirty verify changed repository refs",
    )?;
    ensure(
        object_state(repository)? == before_objects,
        "dirty verify changed repository objects",
    )?;
    ensure(
        !repository.path().join(".git/gitmonger-gate.lock").exists(),
        "dirty verify left an operation lock",
    )?;
    Ok(())
}

#[test]
fn backend_verify_rejects_explicit_gate_options() -> Result {
    if skip_without_host_tool(
        "backend_verify_rejects_explicit_gate_options",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let history = signed_history()?;
    let backend = Writer::open(history.repository.path(), Storage::Memory)?;
    let Err(error) = gitmonger_core::verify::verify_with_backend(
        &backend,
        &format!("{}..{}", history.base, history.head),
        &history.against,
        &gate_options(),
    ) else {
        return Err("backend verify silently ignored gate options".into());
    };
    ensure(
        error.code() == "usage",
        format!(
            "backend verify returned the wrong gate-options error code: {}",
            error.code()
        ),
    )?;
    ensure(
        error.exit_code() == 1,
        format!(
            "backend verify returned the wrong exit code: {}",
            error.exit_code()
        ),
    )?;
    Ok(())
}
