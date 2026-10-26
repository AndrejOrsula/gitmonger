//! Repeated-line coverage and output-unit attribution regressions.
#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::process::Command;

use gitmonger_core::model::{Meta, Policy, Unit};
use gitmonger_core::{ApplyOptions, Hunk, Plan, Timestamps, VerifyOptions};
use gitmonger_fixtures::GitRepository;
use tempfile::TempDir;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

fn repeated_lines_plan(repository: &GitRepository, order: &[usize]) -> Result<Plan> {
    let before = comment_lines("aedbaacbeefcacdefbcddb")?;
    let after = comment_lines("dbaabcbeefacdcd")?;
    repository.write_file("lib.rs", before.as_bytes())?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("lib.rs", after.as_bytes())?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    let report = gitmonger_core::hunks(repository.path(), &target)?;
    let path = report.paths.first().ok_or("missing hunk path")?;
    ensure(path.hunks.len() == 5, "expected five canonical hunks")?;
    let mut units = Vec::new();
    for &index in order {
        let hunk = path
            .hunks
            .iter()
            .find(|hunk| hunk.index == index)
            .ok_or("missing requested hunk")?;
        units.push(Unit {
            message: format!("Apply canonical hunk {index}"),
            body: None,
            paths: Vec::new(),
            hunks: vec![Hunk {
                path: "lib.rs".to_owned(),
                index,
                fingerprint: hunk.fingerprint.clone(),
                lines: None,
            }],
        });
    }
    Ok(Plan {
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
        units,
    })
}

#[test]
fn repeated_line_hunk_series_verifies_with_and_without_provenance() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "repeated_line_hunk_series_verifies_with_and_without_provenance",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    for order in [[1, 2, 3, 4, 5], [5, 4, 3, 2, 1], [3, 5, 2, 1, 4]] {
        let repository = GitRepository::new()?;
        let plan = repeated_lines_plan(&repository, &order)?;
        let check_report = gitmonger_core::check_repository(repository.path(), &plan)?;
        ensure(
            check_report.ok(),
            &format!("invalid plan: {:?}", check_report.findings),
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
        ensure(
            repository.tree_oid(&applied.head)? == repository.tree_oid(&plan.meta.target)?,
            "final tree differs from target",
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
        let plan_ref = applied.plan_ref.as_deref().ok_or("missing plan ref")?;
        let provenance = repository.git(&["rev-parse", plan_ref])?;
        for stored in [true, false] {
            if !stored {
                repository.git(&["update-ref", "-d", plan_ref, provenance.trim()])?;
            }
            let verified = gitmonger_core::verify(
                repository.path(),
                &format!("{}..{}", plan.meta.base, applied.head),
                &plan.meta.target,
                &VerifyOptions {
                    require_good_signature: true,
                    ..VerifyOptions::default()
                },
            )?;
            ensure(
                verified.exit_code() == 0 && verified.matches && verified.findings.is_empty(),
                &format!(
                    "order {order:?}, stored plan {stored}: {:?}",
                    verified.findings
                ),
            )?;
        }
        repository.git(&["update-ref", plan_ref, provenance.trim()])?;
        ensure(
            gitmonger_core::undo(repository.path(), true)?.applied,
            "undo was not applied",
        )?;
        ensure(
            repository.head_oid()? == plan.meta.target,
            "undo changed target",
        )?;
        ensure(
            repository.git(&["status", "--porcelain"])?.is_empty(),
            "dirty after undo",
        )?;
    }
    Ok(())
}

#[test]
fn repeated_path_overlap_names_the_actual_output_commit() -> Result {
    if gitmonger_fixtures::skip_without_host_tool(
        "repeated_path_overlap_names_the_actual_output_commit",
        &["ssh-keygen"],
    ) {
        return Ok(());
    }
    let repository = GitRepository::new()?;
    repository.write_file("lib.rs", b"// a\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("lib.rs", b"// b\n")?;
    for path in ["first.txt", "second.txt", "between.txt"] {
        repository.write_file(path, b"new file\n")?;
    }
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    let _signer = configure_ssh_signer(&repository)?;
    repository.git(&["config", "commit.gpgsign", "true"])?;
    repository.git(&["checkout", "--quiet", "--detach", &base])?;
    for (path, content) in [
        ("first.txt", "new file\n"),
        ("second.txt", "new file\n"),
        ("lib.rs", "// c\n"),
        ("between.txt", "new file\n"),
        ("lib.rs", "// b\n"),
    ] {
        repository.write_file(path, content.as_bytes())?;
        repository.add_all()?;
        repository.commit_at(path, 1_700_000_002)?;
    }
    let head = repository.head_oid()?;
    let verified = gitmonger_core::verify(
        repository.path(),
        &format!("{base}..{head}"),
        &target,
        &VerifyOptions {
            require_good_signature: true,
            ..VerifyOptions::default()
        },
    )?;
    ensure(verified.exit_code() == 2, "overlap must remain rejected")?;
    ensure(
        verified.findings.len() == 1,
        "unexpected additional findings",
    )?;
    let finding = verified.findings.first().ok_or("missing overlap finding")?;
    ensure(
        finding.code == "coverage.duplicate"
            && finding.path.as_deref() == Some("lib.rs")
            && finding.unit == Some(5),
        &format!("overlap did not name output unit 5: {finding:?}"),
    )?;
    Ok(())
}

fn comment_lines(symbols: &str) -> Result<String> {
    use std::fmt::Write as _;

    let mut output = String::new();
    for symbol in symbols.chars() {
        writeln!(output, "// {symbol}")?;
    }
    Ok(output)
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
            "fixture@gitmonger.invalid {}",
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
