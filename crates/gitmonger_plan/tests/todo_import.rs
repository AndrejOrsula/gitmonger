//! Native policy findings for full-message todo imports.
#![forbid(unsafe_code)]

use gitmonger_core::PlanFormat;
use gitmonger_fixtures::GitRepository;

fn import_message(message: &str) -> Result<gitmonger_plan::TodoPlan, Box<dyn std::error::Error>> {
    let repository = GitRepository::new()?;
    repository.write_file("base.txt", b"base\n")?;
    repository.add_all()?;
    let base = repository.commit_at("base", 1_700_000_000)?;
    repository.write_file("change.txt", b"change\n")?;
    repository.add_all()?;
    let target = repository.commit_at(message, 1_700_000_001)?;
    let todo = format!("pick {target} imported subject\n");
    let range = format!("{base}..{target}");
    Ok(gitmonger_plan::import_todo(
        repository.path(),
        &range,
        &todo,
    )?)
}

#[test]
fn import_preserves_prose_body_as_repairable_native_policy_finding() {
    let imported =
        import_message("Subject\n\nKeep the original explanation.\n").expect("import todo");

    assert_eq!(imported.plan.units[0].message, "Subject");
    assert_eq!(
        imported.plan.units[0].body.as_deref(),
        Some("Keep the original explanation.")
    );
    assert!(
        imported
            .report
            .findings
            .iter()
            .any(|finding| { finding.code == "policy.subject_only" && finding.unit == Some(1) })
    );

    let serialized = gitmonger_core::model::to_toml(&imported.plan).expect("serialize plan");
    let reparsed = gitmonger_core::model::parse(&serialized, PlanFormat::Toml).expect("parse plan");
    assert_eq!(reparsed, imported.plan);
}

#[test]
fn import_preserves_overlong_subject_as_repairable_finding() {
    let message = "x".repeat(gitmonger_core::Policy::BRIEF_SUBJECT_MAX + 1);
    let imported = import_message(&message).expect("import todo");

    assert_eq!(imported.plan.units[0].message, message);
    assert!(imported.plan.units[0].body.is_none());
    assert!(
        imported.report.findings.iter().any(|finding| {
            finding.code == "message.subject_too_long" && finding.unit == Some(1)
        })
    );
}
