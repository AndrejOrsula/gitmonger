//! hc import acceptance at the process boundary.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use gitmonger_fixtures::GitRepository;
use serde_json::{Value, json};

/// Run gitmonger without inherited log filters, so stderr carries findings
/// only.
fn cli(repository: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_gitmonger"))
        .current_dir(repository)
        .args(args)
        .env_remove("GITMONGER_LOG")
        .env_remove("RUST_LOG")
        .output()
}

fn json(output: &Output) -> Result<Value, serde_json::Error> {
    serde_json::from_slice(&output.stdout)
}

fn check(condition: bool, context: impl std::fmt::Display) {
    assert!(condition, "{context}");
}

fn check_eq<A, B>(actual: &A, expected: &B, context: impl std::fmt::Display)
where
    A: std::fmt::Debug + PartialEq<B>,
    B: std::fmt::Debug,
{
    assert_eq!(actual, expected, "{context}");
}

macro_rules! check_eq {
    ($actual:expr, $expected:expr) => {
        check_eq(&$actual, &$expected, "values differ")
    };
    ($actual:expr, $expected:expr, $context:expr) => {
        check_eq(&$actual, &$expected, $context)
    };
}

fn state(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    fn visit(directory: &Path, entries: &mut BTreeMap<PathBuf, Vec<u8>>) -> std::io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                visit(&path, entries)?;
            } else if kind.is_symlink() {
                let mut bytes = b"link\0".to_vec();
                bytes.extend_from_slice(fs::read_link(&path)?.as_os_str().as_encoded_bytes());
                entries.insert(path, bytes);
            } else {
                let mut bytes = b"file\0".to_vec();
                bytes.extend_from_slice(&fs::read(&path)?);
                entries.insert(path, bytes);
            }
        }
        Ok(())
    }

    let mut entries = BTreeMap::new();
    visit(root, &mut entries)?;
    Ok(entries)
}

fn hc_repository() -> Result<(GitRepository, String, String), Box<dyn std::error::Error>> {
    use std::fmt::Write as FmtWrite;

    let repository = GitRepository::new()?;
    let ordinary = (1..=25).fold(String::new(), |mut text, line| {
        let _ = writeln!(text, "ordinary line {line:02} unchanged");
        text
    });
    repository.write_file("ordinary.txt", ordinary.as_bytes())?;
    repository.write_file("line-endings.txt", b"alpha\r\nbeta old\r\ngamma\r\n")?;
    repository.add_all()?;
    let base = repository.commit_at("fixture base", 1_700_000_000)?;

    let mut lines = ordinary.lines().collect::<Vec<_>>();
    lines[1] = "ordinary line 02 changed near top";
    lines[20] = "ordinary line 21 changed near bottom";
    let target_ordinary = format!("{}\n", lines.join("\n"));
    repository.write_file("ordinary.txt", target_ordinary.as_bytes())?;
    repository.write_file("line-endings.txt", b"alpha\r\nbeta changed\r\ngamma")?;
    repository.write_file("added.txt", b"entire added file\nwith second line\n")?;
    repository.add_all()?;
    let target = repository.commit_at("fixture target", 1_700_000_001)?;
    Ok((repository, base, target))
}

fn hc_log(target: &str) -> Result<String, serde_json::Error> {
    let mut log: Value = serde_json::from_str(include_str!(
        "../../gitmonger_plan/tests/fixtures/hc_v0_12_2/hc-log.json"
    ))?;
    if let Some(commit) = log["commits"]
        .as_array_mut()
        .and_then(|rows| rows.first_mut())
    {
        commit["sha"] = json!(target.get(..12).unwrap_or(target));
    }
    serde_json::to_string(&log)
}

fn hc_rewrite(target: &str) -> Result<String, serde_json::Error> {
    serde_json::to_string(&json!({
        "rewrites": [{
            "commit": target.get(..12).unwrap_or(target),
            "commits": [{
                "message": "fixture: imported rewrite",
                "files": [
                    {"path": "added.txt"},
                    {"path": "line-endings.txt"},
                    {"path": "ordinary.txt", "hunks": [0, 1]}
                ]
            }]
        }]
    }))
}

#[test]
fn import_hc_emits_a_checked_plan_and_leaves_repository_state_unchanged()
-> Result<(), Box<dyn std::error::Error>> {
    let (repository, base, target) = hc_repository()?;
    let root = repository.path();
    let before = state(root)?;
    let rewrite_file = tempfile::NamedTempFile::with_suffix(".json")?;
    let evidence_file = tempfile::NamedTempFile::with_suffix(".json")?;
    fs::write(rewrite_file.path(), hc_rewrite(&target)?)?;
    fs::write(evidence_file.path(), hc_log(&target)?)?;
    let rewrite_path = rewrite_file
        .path()
        .to_str()
        .ok_or("rewrite path is not UTF-8")?;
    let evidence_path = evidence_file
        .path()
        .to_str()
        .ok_or("evidence path is not UTF-8")?;
    let output = cli(
        root,
        &[
            "import-hc",
            rewrite_path,
            "--evidence",
            evidence_path,
            "--format",
            "json",
        ],
    )?;

    check_eq!(output.status.code(), Some(0), format!("{output:?}"));
    let envelope = json(&output)?;
    check_eq!(envelope["schema"], "gitmonger.result.v1");
    check_eq!(envelope["command"], "import-hc");
    check_eq!(envelope["ok"], true);
    check_eq!(envelope["plan"]["meta"]["target"], target);
    check_eq!(envelope["plan"]["meta"]["base"], base);
    check_eq!(envelope["plan"]["unit"].as_array().map(Vec::len), Some(1));
    check_eq!(
        envelope["plan"]["unit"][0]["message"],
        "fixture: imported rewrite"
    );

    let human = cli(
        root,
        &["import-hc", rewrite_path, "--evidence", evidence_path],
    )?;
    check_eq!(human.status.code(), Some(0), "{human:?}");
    check(
        !human.stdout.starts_with(b"{"),
        "human output is canonical TOML",
    );
    let parsed = gitmonger::model::parse(
        std::str::from_utf8(&human.stdout)?,
        gitmonger::PlanFormat::Toml,
    )?;
    check_eq!(parsed.meta.target, target);
    check(human.stderr.is_empty(), "successful import has no findings");
    check_eq!(state(root)?, before);
    Ok(())
}

#[test]
fn import_hc_reports_missing_evidence_as_usage_error() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let rewrite = tempfile::NamedTempFile::with_suffix(".json")?;
    fs::write(rewrite.path(), br#"{"rewrites":[]}"#)?;
    let rewrite_path = rewrite.path().to_str().ok_or("rewrite path is not UTF-8")?;

    let output = cli(
        directory.path(),
        &["import-hc", rewrite_path, "--format", "json"],
    )?;

    check_eq!(output.status.code(), Some(1), "{output:?}");
    let envelope = json(&output)?;
    check_eq!(envelope["command"], "usage");
    check_eq!(envelope["findings"][0]["code"], "usage");
    Ok(())
}

#[test]
fn import_hc_classifies_bounded_input_errors_for_each_file()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let small = tempfile::NamedTempFile::with_suffix(".json")?;
    let large = tempfile::NamedTempFile::with_suffix(".json")?;
    fs::write(small.path(), br#"{"rewrites":[]}"#)?;
    fs::write(
        large.path(),
        vec![b'x'; gitmonger_cli::interop::MAX_HC_INPUT_BYTES + 1],
    )?;
    let small_path = small.path().to_str().ok_or("input path is not UTF-8")?;
    let large_path = large.path().to_str().ok_or("input path is not UTF-8")?;

    for args in [
        vec![
            "import-hc",
            large_path,
            "--evidence",
            small_path,
            "--format",
            "json",
        ],
        vec![
            "import-hc",
            small_path,
            "--evidence",
            large_path,
            "--format",
            "json",
        ],
    ] {
        let output = cli(directory.path(), &args)?;
        check_eq!(output.status.code(), Some(2), "{output:?}");
        let envelope = json(&output)?;
        check_eq!(envelope["command"], "import-hc");
        check_eq!(envelope["findings"][0]["code"], "hc.input_limit");
    }

    fs::write(small.path(), br#"{"rewrites":[]}"#)?;
    fs::write(large.path(), [0xff])?;
    let invalid_utf8 = cli(
        directory.path(),
        &[
            "import-hc",
            small_path,
            "--evidence",
            large_path,
            "--format",
            "json",
        ],
    )?;
    check_eq!(invalid_utf8.status.code(), Some(2), "{invalid_utf8:?}");
    let envelope = json(&invalid_utf8)?;
    check_eq!(envelope["findings"][0]["code"], "hc.input_utf8");

    let missing = directory.path().join("missing-evidence.json");
    let missing_path = missing.to_str().ok_or("missing path is not UTF-8")?;
    let unreadable = cli(
        directory.path(),
        &[
            "import-hc",
            small_path,
            "--evidence",
            missing_path,
            "--format",
            "json",
        ],
    )?;
    check_eq!(unreadable.status.code(), Some(1), "{unreadable:?}");
    check_eq!(json(&unreadable)?["findings"][0]["code"], "hc.input");
    Ok(())
}

#[test]
fn import_hc_classifies_malformed_and_stale_evidence() -> Result<(), Box<dyn std::error::Error>> {
    let (repository, _base, target) = hc_repository()?;
    let root = repository.path();
    let rewrite = tempfile::NamedTempFile::with_suffix(".json")?;
    let evidence = tempfile::NamedTempFile::with_suffix(".json")?;
    fs::write(rewrite.path(), b"{")?;
    fs::write(evidence.path(), hc_log(&target)?)?;
    let rewrite_path = rewrite.path().to_str().ok_or("rewrite path is not UTF-8")?;
    let evidence_path = evidence
        .path()
        .to_str()
        .ok_or("evidence path is not UTF-8")?;

    let malformed_rewrite = cli(
        root,
        &[
            "import-hc",
            rewrite_path,
            "--evidence",
            evidence_path,
            "--format",
            "json",
        ],
    )?;
    check_eq!(
        malformed_rewrite.status.code(),
        Some(2),
        "{malformed_rewrite:?}"
    );
    check_eq!(
        json(&malformed_rewrite)?["findings"][0]["code"],
        "hc.rewrite_schema"
    );

    fs::write(rewrite.path(), hc_rewrite(&target)?)?;
    fs::write(evidence.path(), b"{")?;
    let malformed_evidence = cli(
        root,
        &[
            "import-hc",
            rewrite_path,
            "--evidence",
            evidence_path,
            "--format",
            "json",
        ],
    )?;
    check_eq!(
        malformed_evidence.status.code(),
        Some(2),
        "{malformed_evidence:?}"
    );
    check_eq!(
        json(&malformed_evidence)?["findings"][0]["code"],
        "hc.evidence_schema"
    );

    let mut stale: Value = serde_json::from_str(&hc_log(&target)?)?;
    let hunk = stale["commits"][0]["files"]
        .as_array_mut()
        .and_then(|files| files.iter_mut().find(|file| file["path"] == "ordinary.txt"))
        .and_then(|file| file["hunks"].as_array_mut())
        .and_then(|hunks| hunks.first_mut())
        .ok_or("ordinary.txt evidence hunk is absent")?;
    hunk["fingerprint"] = json!("000000000000");
    fs::write(evidence.path(), serde_json::to_vec(&stale)?)?;

    let stale_evidence = cli(
        root,
        &[
            "import-hc",
            rewrite_path,
            "--evidence",
            evidence_path,
            "--format",
            "json",
        ],
    )?;
    check_eq!(stale_evidence.status.code(), Some(2), "{stale_evidence:?}");
    check_eq!(
        json(&stale_evidence)?["findings"][0]["code"],
        "hc.unsupported"
    );
    Ok(())
}
