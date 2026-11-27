//! Read-only importer acceptance against captured hc v0.12.2 output.
#![forbid(unsafe_code)]
#![allow(clippy::panic_in_result_fn)]

use std::collections::BTreeSet;
use std::error::Error;
use std::io;

use gitmonger_core::{ApplyOptions, Hunk, PlanFormat};
use gitmonger_fixtures::GitRepository;
use gitmonger_plan::HcPlan;
use serde_json::{Value, json};

const HC_LOG: &str = include_str!("fixtures/hc_v0_12_2/hc-log.json");
const HC_LOG_FILES_ONLY: &str = include_str!("fixtures/hc_v0_12_2/hc-log-files-only.json");

type TestResult = Result<(), Box<dyn Error>>;

fn repository() -> Result<GitRepository, Box<dyn Error>> {
    use std::fmt::Write as _;

    let repository = GitRepository::new()?;
    let mut base_text = String::new();
    for line in 1..=25 {
        writeln!(&mut base_text, "ordinary line {line:02} unchanged")?;
    }
    repository.write_file("ordinary.txt", base_text.as_bytes())?;
    repository.write_file("line-endings.txt", b"alpha\r\nbeta old\r\ngamma\r\n")?;
    repository.add_all()?;
    repository.commit_at("fixture base", 1_700_000_000)?;

    let mut target_text = base_text
        .lines()
        .map(|line| format!("{line}\n"))
        .collect::<Vec<_>>();
    "ordinary line 02 changed near top\n".clone_into(
        target_text
            .get_mut(1)
            .ok_or_else(|| io::Error::other("fixture line 2"))?,
    );
    "ordinary line 21 changed near bottom\n".clone_into(
        target_text
            .get_mut(20)
            .ok_or_else(|| io::Error::other("fixture line 21"))?,
    );
    repository.write_file("ordinary.txt", target_text.concat().as_bytes())?;
    repository.write_file("line-endings.txt", b"alpha\r\nbeta changed\r\ngamma")?;
    repository.write_file("added.txt", b"entire added file\nwith second line\n")?;
    repository.add_all()?;
    repository.commit_at("fixture target", 1_700_000_001)?;
    Ok(repository)
}

fn inputs(repository: &GitRepository) -> Result<(Value, String), Box<dyn Error>> {
    let target = repository.head_oid()?;
    let prefix = target
        .get(..12)
        .ok_or_else(|| io::Error::other("fixture target ID shorter than hc prefix"))?;
    let rewrite = json!({
        "rewrites": [{
            "commit": prefix,
            "commits": [
                {"message": "Change ordinary line near top", "files": [
                    {"path": "ordinary.txt", "hunks": [0]}
                ]},
                {"message": "Change ordinary line near bottom", "files": [
                    {"path": "ordinary.txt", "hunks": [1]}
                ]},
                {"message": "Preserve line ending changes", "files": [
                    {"path": "line-endings.txt", "hunks": [0]}
                ]},
                {"message": "Add complete file", "files": [
                    {"path": "added.txt"}
                ]}
            ]
        }]
    });
    // Keep the captured hc response intact apart from its source ID: this
    // disposable repository has identical endpoint bytes, not hc's commit ID.
    let evidence = HC_LOG.replacen("aa6986b7ba60", prefix, 1);
    Ok((rewrite, evidence))
}

fn import(
    repository: &GitRepository,
    rewrite: &Value,
    evidence: &str,
) -> Result<HcPlan, Box<dyn Error>> {
    let rewrite = serde_json::to_string(rewrite)?;
    Ok(gitmonger_plan::import_hc(
        repository.path(),
        &rewrite,
        evidence,
    )?)
}

fn rejected(result: Result<HcPlan, Box<dyn Error>>) -> bool {
    match result {
        Err(_) => true,
        Ok(imported) => !imported.report.ok(),
    }
}

#[test]
fn captured_hunks_map_to_local_addresses_and_replay_to_the_endpoint_tree() -> TestResult {
    let repository = repository()?;
    let (rewrite, evidence) = inputs(&repository)?;
    let before_head = repository.head_oid()?;
    let before_refs = repository.git(&["for-each-ref", "--format=%(refname) %(objectname)"])?;
    let before_status = repository.git(&["status", "--porcelain"])?;
    let before_index = std::fs::read(repository.path().join(".git/index"))?;
    let target_tree = repository.tree_oid("HEAD")?;

    let imported = import(&repository, &rewrite, &evidence)?;
    assert!(imported.report.ok(), "{:?}", imported.report.findings);
    let serialized = gitmonger_core::model::to_toml(&imported.plan)?;
    assert_eq!(
        gitmonger_core::model::parse(&serialized, PlanFormat::Toml)?,
        imported.plan
    );
    assert_eq!(imported.plan.units.len(), 4);
    assert_eq!(
        imported.plan.units[0].hunks,
        [Hunk {
            path: "ordinary.txt".to_owned(),
            index: 1,
            fingerprint: "2e9cb9da".to_owned(),
            lines: None,
        }]
    );
    assert_eq!(
        imported.plan.units[1].hunks,
        [Hunk {
            path: "ordinary.txt".to_owned(),
            index: 2,
            fingerprint: "5b126cfd".to_owned(),
            lines: None,
        }]
    );
    assert_eq!(
        imported.plan.units[2].hunks,
        [Hunk {
            path: "line-endings.txt".to_owned(),
            index: 1,
            fingerprint: "804011e0".to_owned(),
            lines: None,
        }]
    );
    assert_eq!(imported.plan.units[3].paths, ["added.txt"]);

    let checked = gitmonger_core::check_repository(repository.path(), &imported.plan)?;
    assert!(checked.ok(), "{:?}", checked.findings);
    assert_eq!(repository.head_oid()?, before_head);
    assert_eq!(
        repository.git(&["for-each-ref", "--format=%(refname) %(objectname)"])?,
        before_refs
    );
    assert_eq!(repository.git(&["status", "--porcelain"])?, before_status);
    assert_eq!(
        std::fs::read(repository.path().join(".git/index"))?,
        before_index
    );

    let mut plan = imported.plan;
    plan.policy.sign = Some(false);
    let replay = gitmonger_core::apply(
        repository.path(),
        &plan,
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )?;
    assert!(replay.applied);
    assert_eq!(replay.tree, target_tree);
    assert_eq!(repository.tree_oid("HEAD")?, target_tree);
    Ok(())
}

#[test]
fn empty_or_leading_newline_subjects_cannot_produce_unparseable_plans() -> TestResult {
    let repository = repository()?;
    let (rewrite, evidence) = inputs(&repository)?;

    for message in ["", "\nleading subject"] {
        let mut changed = rewrite.clone();
        changed["rewrites"][0]["commits"][0]["message"] = Value::String(message.to_owned());
        assert!(
            rejected(import(&repository, &changed, &evidence)),
            "message {message:?} must be rejected"
        );
    }
    Ok(())
}

#[test]
fn imported_messages_preserve_body_line_endings_and_parse_as_v1_toml() -> TestResult {
    let repository = repository()?;
    let (rewrite, evidence) = inputs(&repository)?;

    for (message, subject, body) in [
        ("Subject\n\nBody\n\n", "Subject", "Body\n\n"),
        ("Subject\r\n\r\nBody\r\n\r\n", "Subject", "Body\r\n\r\n"),
        ("Subject\r\n\nBody\n\n", "Subject", "Body\n\n"),
        ("Subject\n\r\nBody\r\n", "Subject", "Body\r\n"),
        ("Subject\n\n\nBody\n\n", "Subject", "\nBody\n\n"),
    ] {
        let mut changed = rewrite.clone();
        changed["rewrites"][0]["commits"][0]["message"] = Value::String(message.to_owned());
        let imported = import(&repository, &changed, &evidence)?;
        assert!(
            imported.report.findings.iter().any(|finding| {
                finding.code == "policy.subject_only" && finding.unit == Some(1)
            }),
            "preserved prose must be an actionable repair finding: {:?}",
            imported.report.findings
        );
        assert_eq!(imported.plan.units[0].message, subject);
        assert_eq!(imported.plan.units[0].body.as_deref(), Some(body));

        let serialized = gitmonger_core::model::to_toml(&imported.plan)?;
        assert_eq!(
            gitmonger_core::model::parse(&serialized, PlanFormat::Toml)?,
            imported.plan
        );

        let mut intentional = imported.plan.clone();
        intentional.policy.subject_only = false;
        let opted_out = gitmonger_core::check_repository(repository.path(), &intentional)?;
        assert!(opted_out.ok(), "{:?}", opted_out.findings);
    }

    let long_subject = "x".repeat(gitmonger_core::Policy::BRIEF_SUBJECT_MAX + 1);
    let mut changed = rewrite;
    changed["rewrites"][0]["commits"][0]["message"] = Value::String(long_subject.clone());
    let imported = import(&repository, &changed, &evidence)?;
    assert_eq!(imported.plan.units[0].message, long_subject);
    assert!(imported.plan.units[0].body.is_none());
    assert!(
        imported.report.findings.iter().any(|finding| {
            finding.code == "message.subject_too_long" && finding.unit == Some(1)
        })
    );
    Ok(())
}

#[test]
fn whole_path_assignments_accept_omitted_empty_and_null_hunk_lists() -> TestResult {
    let repository = repository()?;
    let (_, evidence) = inputs(&repository)?;
    let prefix = repository.head_oid()?;
    let prefix = prefix
        .get(..12)
        .ok_or_else(|| io::Error::other("fixture target ID shorter than hc prefix"))?;
    let rewrite = json!({
        "rewrites": [{
            "commit": prefix,
            "commits": [{"message": "Take endpoint paths", "files": [
                {"path": "ordinary.txt"},
                {"path": "line-endings.txt", "hunks": []},
                {"path": "added.txt", "hunks": null}
            ]}]
        }]
    });
    let imported = import(&repository, &rewrite, &evidence)?;
    assert!(imported.report.ok(), "{:?}", imported.report.findings);
    let assigned = imported.plan.units[0]
        .paths
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        assigned,
        BTreeSet::from(["added.txt", "line-endings.txt", "ordinary.txt"])
    );
    assert_eq!(imported.plan.units[0].hunks, []);
    Ok(())
}

#[test]
fn importer_requires_one_strict_rewrite_and_one_matching_log_commit() -> TestResult {
    let repository = repository()?;
    let (rewrite, evidence) = inputs(&repository)?;

    let mut extra_rewrite = rewrite.clone();
    extra_rewrite["extra"] = Value::Bool(true);
    assert!(import(&repository, &extra_rewrite, &evidence).is_err());

    let mut multiple = rewrite.clone();
    multiple["rewrites"]
        .as_array_mut()
        .ok_or_else(|| io::Error::other("fixture rewrites array"))?
        .push(rewrite["rewrites"][0].clone());
    assert!(import(&repository, &multiple, &evidence).is_err());

    let mut multiple_logs = serde_json::from_str::<Value>(&evidence)?;
    let first_log = multiple_logs["commits"][0].clone();
    multiple_logs["commits"]
        .as_array_mut()
        .ok_or_else(|| io::Error::other("fixture commits array"))?
        .push(first_log);
    assert!(
        import(
            &repository,
            &rewrite,
            &serde_json::to_string(&multiple_logs)?
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn stale_hc_content_fingerprint_span_path_and_source_are_rejected() -> TestResult {
    let repository = repository()?;
    let (rewrite, evidence) = inputs(&repository)?;

    let mut changed = serde_json::from_str::<Value>(&evidence)?;
    changed["commits"][0]["files"][2]["hunks"][0]["content"] =
        Value::String("-different old\n+different new".to_owned());
    assert!(import(&repository, &rewrite, &serde_json::to_string(&changed)?).is_err());

    let mut changed = serde_json::from_str::<Value>(&evidence)?;
    changed["commits"][0]["files"][2]["hunks"][0]["fingerprint"] =
        Value::String("000000000000".to_owned());
    assert!(import(&repository, &rewrite, &serde_json::to_string(&changed)?).is_err());

    let mut changed = serde_json::from_str::<Value>(&evidence)?;
    changed["commits"][0]["files"][2]["hunks"][0]["header"] =
        Value::String("@@ -3,2 +3,2 @@".to_owned());
    assert!(import(&repository, &rewrite, &serde_json::to_string(&changed)?).is_err());

    let mut changed = rewrite.clone();
    changed["rewrites"][0]["commits"][0]["files"][0]["path"] =
        Value::String("elsewhere.txt".to_owned());
    assert!(import(&repository, &changed, &evidence).is_err());

    let mut changed = rewrite;
    changed["rewrites"][0]["commit"] = Value::String("deadbeef".to_owned());
    assert!(import(&repository, &changed, &evidence).is_err());
    Ok(())
}

#[test]
fn hunk_assignments_reject_files_only_evidence_and_invalid_indices() -> TestResult {
    let repository = repository()?;
    let (rewrite, evidence) = inputs(&repository)?;
    let target = repository.head_oid()?;
    let prefix = target
        .get(..12)
        .ok_or_else(|| io::Error::other("fixture target ID shorter than hc prefix"))?;
    let files_only = HC_LOG_FILES_ONLY.replacen("aa6986b7ba60", prefix, 1);
    assert!(import(&repository, &rewrite, &files_only).is_err());

    let mut changed = rewrite.clone();
    changed["rewrites"][0]["commits"][0]["files"][0]["hunks"] = json!([99]);
    assert!(import(&repository, &changed, &evidence).is_err());

    let mut changed = rewrite;
    changed["rewrites"][0]["commits"][1]["files"][0]["hunks"] = json!([0, 1]);
    assert!(import(&repository, &changed, &evidence).is_err());
    Ok(())
}

#[test]
fn missing_duplicate_and_truncated_hunk_evidence_never_yields_a_valid_plan() -> TestResult {
    let repository = repository()?;
    let (rewrite, evidence) = inputs(&repository)?;

    let mut missing = rewrite.clone();
    missing["rewrites"][0]["commits"][1]["files"] = json!([]);
    assert!(rejected(import(&repository, &missing, &evidence)));

    let mut duplicate = rewrite.clone();
    duplicate["rewrites"][0]["commits"][1]["files"][0]["hunks"] = json!([0]);
    assert!(rejected(import(&repository, &duplicate, &evidence)));

    let mut marked_truncated = serde_json::from_str::<Value>(&evidence)?;
    marked_truncated["commits"][0]["files"][2]["hunks"][0]["content_truncated"] = Value::Bool(true);
    assert!(rejected(import(
        &repository,
        &rewrite,
        &serde_json::to_string(&marked_truncated)?
    )));

    let mut truncated = serde_json::from_str::<Value>(&evidence)?;
    truncated["commits"][0]["files"][2]["hunks"][0]["content"] =
        Value::String("-ordinary line 02 unchanged".to_owned());
    assert!(rejected(import(
        &repository,
        &rewrite,
        &serde_json::to_string(&truncated)?
    )));
    Ok(())
}

#[test]
fn importer_rejects_each_json_input_over_eight_mib() -> TestResult {
    let repository = repository()?;
    let (rewrite, evidence) = inputs(&repository)?;
    let padding = " ".repeat(8 * 1024 * 1024 + 1);
    let oversized_rewrite = format!("{}{padding}", serde_json::to_string(&rewrite)?);
    assert!(gitmonger_plan::import_hc(repository.path(), &oversized_rewrite, &evidence).is_err());
    let oversized_evidence = format!("{evidence}{padding}");
    assert!(
        gitmonger_plan::import_hc(
            repository.path(),
            &serde_json::to_string(&rewrite)?,
            &oversized_evidence
        )
        .is_err()
    );
    Ok(())
}
