//! Public CLI regressions for defaults applied to newly authored plans.
#![forbid(unsafe_code)]

#[path = "support/runner.rs"]
mod runner;
use runner::cli;

use serde_json::Value;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

type TestResult<T> = Result<T, Box<dyn Error>>;

const PLAN_INPUT_LIMIT: usize = 8 * 1024 * 1024;

fn range_plan(base: &str, head: &str, message: &str, body: Option<&str>) -> String {
    let body = body.map_or_else(String::new, |body| format!("body = {body:?}\n"));
    format!(
        "[meta]\ntarget = \"{base}..{head}\"\nbase = \"{base}\"\n\n[policy]\nstyle = \"conventional\"\ngate = [\"true\"]\n\n[[unit]]\nmessage = {message:?}\n{body}paths = [\"delete-readd.txt\", \"net-added.txt\"]\n"
    )
}

fn write_plan(text: &str) -> TestResult<tempfile::NamedTempFile> {
    let plan = tempfile::NamedTempFile::with_suffix(".toml")?;
    fs::write(plan.path(), text)?;
    Ok(plan)
}

fn json(output: &std::process::Output) -> serde_json::Result<Value> {
    serde_json::from_slice(&output.stdout)
}

fn configure_ssh_signing(
    repository: &gitmonger_fixtures::GitRepository,
    directory: &std::path::Path,
) -> TestResult<()> {
    repository.git(&["config", "user.name", "Configured Runner"])?;
    repository.git(&["config", "user.email", "runner@example.invalid"])?;
    repository.git(&["config", "commit.gpgsign", "false"])?;

    let key = directory.join("signing-key");
    let generated = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .output()?;
    if !generated.status.success() {
        return Err(format!("ssh-keygen failed: {generated:?}").into());
    }
    let public_key = fs::read_to_string(format!("{}.pub", key.display()))?;
    let allowed = directory.join("allowed_signers");
    fs::write(
        &allowed,
        format!("runner@example.invalid {}\n", public_key.trim()),
    )?;
    for (name, value) in [
        ("gpg.format", "ssh"),
        (
            "user.signingkey",
            key.to_str()
                .ok_or_else(|| std::io::Error::other("non-UTF-8 signing-key path"))?,
        ),
        (
            "gpg.ssh.allowedSignersFile",
            allowed
                .to_str()
                .ok_or_else(|| std::io::Error::other("non-UTF-8 allowed-signers path"))?,
        ),
    ] {
        repository.git(&["config", name, value])?;
    }
    Ok(())
}

fn assert_signed_commit_records(records: &str, source: &str) {
    let metadata = source.trim_end();
    let fields = metadata.split('\u{1f}').collect::<Vec<_>>();
    assert_eq!(fields.len(), 4, "source metadata: {source:?}");
    assert!(
        fields
            .iter()
            .take(2)
            .all(|identity| { *identity != "Configured Runner <runner@example.invalid>" }),
        "source author and committer must differ from the operator: {metadata}"
    );
    let message = concat!(
        "feat: update fixture content\n\n",
        "Co-Authored-By: Contributor One <contributor-one@gitmonger.invalid>\n",
        "Co-Authored-By: Contributor Two <contributor-two@gitmonger.invalid>\n",
        "Signed-off-by: Configured Runner <runner@example.invalid>"
    );
    let expected = format!("{metadata}\u{1f}G\u{1f}{message}");
    let mut commits = records
        .split('\0')
        .map(|row| row.trim_matches('\n'))
        .filter(|row| !row.is_empty())
        .peekable();
    assert!(commits.peek().is_some(), "expected split commits");
    for commit in commits {
        assert_eq!(commit, expected);
    }
}

#[cfg(unix)]
fn fake_jj(output: &str) -> TestResult<(tempfile::TempDir, PathBuf)> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("jj");
    let script = format!("#!/bin/sh\nprintf '%b' {output:?}\n");
    gitmonger_fixtures::write_executable(&path, script.as_bytes())?;
    Ok((directory, path))
}

#[test]
fn generated_plan_uses_brief_signed_defaults() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let help = cli(repository.path(), &["--help"]).expect("help subprocess");
    assert_eq!(help.status.code(), Some(0), "{help:?}");
    let help_text = String::from_utf8(help.stdout).expect("help UTF-8");
    for command in ["plan", "check", "apply", "verify"] {
        assert!(
            help_text.contains(command),
            "missing {command} in {help_text}"
        );
    }
    let target = fixture.fixture().target_oid();
    let output = cli(
        repository.path(),
        &["plan", target, "--strategy", "dir", "--format", "json"],
    )
    .expect("plan subprocess");

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report = json(&output).expect("CLI result JSON");
    let plan = &report["plan"];
    assert_eq!(plan["policy"]["sign"], true);
    assert_eq!(plan["policy"]["signoff"], true);
    assert_eq!(plan["policy"]["subject_max"], 50);
    assert_eq!(plan["policy"]["subject_only"], true);
}

#[test]
fn canonical_saved_plan_keeps_its_unsigned_message_policy() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let mut parsed = gitmonger::model::parse(fixture.reference_plan(), gitmonger::PlanFormat::Toml)
        .expect("canonical saved plan");
    parsed.policy.signoff = false;
    parsed.policy.subject_max = 0;
    parsed.policy.subject_only = false;
    let plan = write_plan(&gitmonger::model::to_toml(&parsed).expect("serialize saved plan"))
        .expect("plan file");
    let path = plan.path().to_str().expect("UTF-8 plan path");
    let output =
        cli(repository.path(), &["apply", path, "--format", "json"]).expect("saved plan preview");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report = json(&output).expect("apply result JSON");
    let message = report["commits"][0]["message"]
        .as_str()
        .expect("preview commit message");
    assert!(!message.contains("Signed-off-by:"), "{message}");
}

#[cfg(unix)]
#[test]
fn export_jj_refuses_native_signing_and_accepts_explicit_unsigned_opt_out() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let target = fixture.fixture().target_oid();
    let paths = fixture
        .paths()
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let (first_path, remaining_paths) = paths.split_first().expect("fixture paths");
    assert!(!remaining_paths.is_empty(), "expected paths for a split");
    let plan_text = |policy: &str| {
        format!(
            "[meta]\ntarget = {target:?}\n\n{policy}[[unit]]\nmessage = \"First change\"\npaths = [{first_path:?}]\n\n[[unit]]\nmessage = \"Remaining changes\"\npaths = [{}]\n",
            remaining_paths
                .iter()
                .map(|path| format!("{path:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let plan = tempfile::NamedTempFile::with_suffix(".toml").expect("jj plan");
    fs::write(plan.path(), plan_text("")).expect("write native plan");
    let plan_path = plan.path().to_str().expect("UTF-8 plan path");
    let (_jj_directory, jj) = fake_jj(&format!("jjchange {target}\\n")).expect("fake jj");
    let jj_path = jj.to_str().expect("UTF-8 jj path");

    let denied = cli(
        repository.path(),
        &[
            "export-jj",
            plan_path,
            "--jj-command",
            jj_path,
            "--format",
            "json",
        ],
    )
    .expect("native jj export refusal");
    assert_eq!(denied.status.code(), Some(2), "{denied:?}");
    let denied = json(&denied).expect("refusal result JSON");
    assert_eq!(denied["findings"][0]["code"], "jj.unsupported");
    assert!(
        denied["findings"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("native `apply` for signed commits"))
    );
    assert!(denied.get("script").is_none());

    fs::write(
        plan.path(),
        plan_text("[policy]\nsign = false\nsignoff = false\n\n"),
    )
    .expect("write explicit unsigned plan");
    let exported = cli(
        repository.path(),
        &[
            "export-jj",
            plan_path,
            "--jj-command",
            jj_path,
            "--format",
            "json",
        ],
    )
    .expect("explicit unsigned jj export");
    assert_eq!(exported.status.code(), Some(0), "{exported:?}");
    let exported = json(&exported).expect("export result JSON");
    assert_eq!(exported["command"], "export-jj");
    assert_eq!(exported["commit_id"], target);
    assert!(exported["script"].as_str().is_some_and(|script| {
        script.contains("split --revision") && script.contains("gitmonger verify")
    }));
}

#[test]
fn minimal_authored_plan_gets_defaults_while_preserving_partial_policy() {
    let fixture = gitmonger_fixtures::blob_fixture().expect("fixture");
    let repository = fixture.fixture().repository();
    let target = fixture.fixture().target_oid();
    let paths = fixture
        .paths()
        .iter()
        .map(|path| format!("\"{}\"", path.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(", ");
    let plan_text = format!(
        "[meta]\ntarget = \"{target}\"\n\n[policy]\nstyle = \"conventional\"\ngate = [\"gitmonger-test-gate\"]\n\n[[unit]]\nmessage = \"feat: update fixture\"\npaths = [{paths}]\n"
    );
    let plan = write_plan(&plan_text).expect("plan file");
    let path = plan.path().to_str().expect("UTF-8 plan path");

    let output = cli(repository.path(), &["apply", path, "--format", "json"])
        .expect("apply preview subprocess");

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report = json(&output).expect("apply result JSON");
    assert_eq!(report["applied"], false);
    assert_eq!(report["unsigned_preview"], true);
    let message = report["commits"][0]["message"]
        .as_str()
        .expect("preview commit message");
    assert_eq!(message.lines().next(), Some("feat: update fixture"));
    assert!(message.contains("Signed-off-by:"), "{message}");
}

#[test]
fn valid_brief_plan_at_exact_input_limit_is_accepted() {
    let fixture = gitmonger_fixtures::ranges::range_fixture(false).expect("range fixture");
    let body_prefix = concat!(
        "Signed-off-by: gitmonger fixture <fixture@gitmonger.invalid>\n",
        "X-Padding: "
    );
    let base_text = range_plan(
        &fixture.base,
        &fixture.head,
        "feat: exact-size plan",
        Some(body_prefix),
    );
    let base_len = base_text.trim_end().len();
    let padding_len = PLAN_INPUT_LIMIT
        .checked_sub(base_len)
        .expect("plan template below the byte limit");
    let body = format!("{body_prefix}{}", "x".repeat(padding_len));
    let plan_text = range_plan(
        &fixture.base,
        &fixture.head,
        "feat: exact-size plan",
        Some(&body),
    );
    let plan_text = plan_text.trim_end();
    assert_eq!(plan_text.len(), PLAN_INPUT_LIMIT);
    assert_eq!(plan_text.as_bytes().last(), Some(&b']'));

    let plan = write_plan(plan_text).expect("exact-size plan file");
    assert_eq!(
        fs::metadata(plan.path()).expect("plan metadata").len(),
        PLAN_INPUT_LIMIT as u64
    );
    let path = plan.path().to_str().expect("UTF-8 plan path");
    let output = cli(
        fixture.repository.path(),
        &["check", path, "--format", "json"],
    )
    .expect("check exact-size plan");

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report = json(&output).expect("check result JSON");
    assert_eq!(report["command"], "check");
    assert_eq!(report["ok"], true);
}

#[test]
fn partial_policy_retains_its_conventional_style_requirement() {
    let fixture = gitmonger_fixtures::ranges::range_fixture(false).expect("range fixture");
    let plan = write_plan(&range_plan(
        &fixture.base,
        &fixture.head,
        "Update fixture files",
        None,
    ))
    .expect("plan file");
    let path = plan.path().to_str().expect("UTF-8 plan path");
    let output = cli(
        fixture.repository.path(),
        &["check", path, "--format", "json"],
    )
    .expect("check retained style policy");
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let report = json(&output).expect("check result JSON");
    assert!(report["findings"].as_array().is_some_and(|findings| {
        findings
            .iter()
            .any(|finding| finding["code"] == "message.style")
    }));
}

#[test]
fn minimal_plan_defaults_signing_and_signoff_with_source_metadata_preserved() {
    let fixture = gitmonger_fixtures::ranges::range_fixture(false).expect("range fixture");
    let repository = &fixture.repository;
    let signing = tempfile::tempdir().expect("signing directory");
    configure_ssh_signing(repository, signing.path()).expect("configure SSH signing");

    let plan = write_plan(&range_plan(
        &fixture.base,
        &fixture.head,
        "feat: update fixture content",
        None,
    ))
    .expect("plan file");
    let source = repository
        .git(&[
            "show",
            "-s",
            "--format=%an <%ae>%x1f%cn <%ce>%x1f%aI%x1f%cI",
            &fixture.head,
        ])
        .expect("read source commit metadata");
    let plan_path = plan.path().to_str().expect("UTF-8 plan path");
    let applied = cli(
        repository.path(),
        &[
            "apply",
            plan_path,
            "--apply",
            "--gate",
            "--no-gate-cache",
            "--format",
            "json",
        ],
    )
    .expect("apply subprocess");
    assert_eq!(applied.status.code(), Some(0), "{applied:?}");
    let applied_report = json(&applied).expect("apply result JSON");
    assert_eq!(applied_report["applied"], true);
    assert!(
        applied_report["gate"]["runs"]
            .as_array()
            .is_some_and(|runs| {
                !runs.is_empty()
                    && runs
                        .iter()
                        .all(|run| run["result"]["status"]["success"] == true)
            })
    );

    let range = format!("{}..HEAD", fixture.base);
    let records = repository
        .git(&[
            "log",
            "--format=%an <%ae>%x1f%cn <%ce>%x1f%aI%x1f%cI%x1f%G?%x1f%B%x00",
            "--reverse",
            &range,
        ])
        .expect("read rewritten commit metadata");
    assert_signed_commit_records(&records, &source);

    let verified = cli(
        repository.path(),
        &[
            "verify",
            &range,
            "--against",
            &fixture.head,
            "--require-good-signature",
            "--format",
            "json",
        ],
    )
    .expect("verify signed split");
    assert_eq!(verified.status.code(), Some(0), "{verified:?}");
    assert_eq!(
        json(&verified).expect("verify result JSON")["matches"],
        true
    );
}

#[test]
fn default_subject_policy_refuses_prose_and_long_unicode_subjects() {
    let fixture = gitmonger_fixtures::ranges::range_fixture(false).expect("range fixture");
    let valid_unicode = format!("feat: {}", "é".repeat(44));
    let accepted = write_plan(&range_plan(
        &fixture.base,
        &fixture.head,
        &valid_unicode,
        None,
    ))
    .expect("plan file");
    let accepted_path = accepted.path().to_str().expect("UTF-8 plan path");
    let checked = cli(
        fixture.repository.path(),
        &["check", accepted_path, "--format", "json"],
    )
    .expect("check 50-scalar subject");
    assert_eq!(checked.status.code(), Some(0), "{checked:?}");

    let long_unicode = format!("feat: {}", "é".repeat(45));
    for (message, body) in [
        ("feat: valid subject", Some("explain the change")),
        (long_unicode.as_str(), None),
    ] {
        let plan = write_plan(&range_plan(&fixture.base, &fixture.head, message, body))
            .expect("plan file");
        let path = plan.path().to_str().expect("UTF-8 plan path");
        let checked = cli(
            fixture.repository.path(),
            &["check", path, "--format", "json"],
        )
        .expect("check authored message");
        assert_eq!(checked.status.code(), Some(2), "{checked:?}");
        let report = json(&checked).expect("check result JSON");
        assert!(
            report["findings"].as_array().is_some_and(|findings| {
                findings.iter().any(|finding| {
                    finding["code"] == "policy.subject_only"
                        || finding["code"] == "message.subject_too_long"
                })
            }),
            "{report}"
        );
    }
}

#[test]
fn explicit_policy_optouts_allow_prose_and_omit_signoff() {
    let fixture = gitmonger_fixtures::ranges::range_fixture(false).expect("range fixture");
    let text = range_plan(
        &fixture.base,
        &fixture.head,
        "Update fixture files",
        Some("explain the change"),
    )
    .replace(
        "style = \"conventional\"\ngate = [\"true\"]",
        "sign = false\nsignoff = false\nsubject_max = 0\nsubject_only = false\nstyle = \"none\"\ngate = [\"true\"]",
    );
    let plan = write_plan(&text).expect("plan file");
    let path = plan.path().to_str().expect("UTF-8 plan path");
    let output = cli(
        fixture.repository.path(),
        &["apply", path, "--format", "json"],
    )
    .expect("explicit optout preview");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report = json(&output).expect("apply result JSON");
    let message = report["commits"][0]["message"]
        .as_str()
        .expect("preview commit message");
    assert!(message.contains("explain the change"), "{message}");
    assert!(!message.contains("Signed-off-by:"), "{message}");
}

#[test]
fn signing_failure_leaves_branch_refs_and_worktree_unchanged() {
    let fixture = gitmonger_fixtures::ranges::range_fixture(false).expect("range fixture");
    let repository = &fixture.repository;
    repository
        .git(&["config", "user.name", "Configured Runner"])
        .expect("configure runner name");
    repository
        .git(&["config", "user.email", "runner@example.invalid"])
        .expect("configure runner email");
    repository
        .git(&["config", "commit.gpgsign", "false"])
        .expect("disable Git signing default");
    repository
        .git(&["config", "gpg.format", "ssh"])
        .expect("configure SSH signing");
    repository
        .git(&["config", "user.signingkey", "missing-ephemeral-key"])
        .expect("configure missing signing key");

    let plan = write_plan(&range_plan(
        &fixture.base,
        &fixture.head,
        "feat: update fixture content",
        None,
    ))
    .expect("plan file");
    let path = plan.path().to_str().expect("UTF-8 plan path");
    let before_head = repository.head_oid().expect("initial HEAD");
    let before_refs = repository
        .git(&["for-each-ref", "--format=%(refname)=%(objectname)"])
        .expect("initial refs");
    let before_status = repository
        .git(&["status", "--porcelain=v1"])
        .expect("initial status");

    let failed = cli(
        repository.path(),
        &["apply", path, "--apply", "--format", "json"],
    )
    .expect("apply with unavailable signer");
    assert_ne!(failed.status.code(), Some(0), "{failed:?}");
    assert_eq!(
        repository.head_oid().expect("HEAD after failure"),
        before_head
    );
    assert_eq!(
        repository
            .git(&["for-each-ref", "--format=%(refname)=%(objectname)"])
            .expect("refs after failure"),
        before_refs
    );
    assert_eq!(
        repository
            .git(&["status", "--porcelain=v1"])
            .expect("status after failure"),
        before_status
    );
    assert!(repository.git(&["diff", "--quiet"]).is_ok());
}
