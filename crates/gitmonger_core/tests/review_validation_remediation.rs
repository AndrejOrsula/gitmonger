//! Review regressions for pure plan validation and provenance messages.
#![forbid(unsafe_code)]

use gitmonger_core::model::{Meta, Plan, Policy, Timestamps, Unit};
use gitmonger_core::{ApplyOptions, ChangedEntry, CheckReport, Snapshot, TreeEntry, VerifyOptions};
use gitmonger_fixtures::GitRepository;

fn snapshot(paths: &[&str]) -> Snapshot {
    Snapshot {
        descendants: None,
        range: None,
        head: Some("target".to_owned()),
        branch: Some("main".to_owned()),
        target: "target".to_owned(),
        base: "base".to_owned(),
        target_tree: "target-tree".to_owned(),
        base_tree: "base-tree".to_owned(),
        parent_count: 1,
        target_parent: Some("base".to_owned()),
        dirty: false,
        changes: paths
            .iter()
            .map(|path| ChangedEntry {
                path: (*path).to_owned(),
                before: None,
                after: Some(TreeEntry {
                    oid: "blob".to_owned(),
                    mode: 0o100_644,
                }),
            })
            .collect(),
        renames: Vec::new(),
        subjects: Vec::new(),
    }
}

fn plan(unit_count: usize) -> Plan {
    Plan {
        meta: Meta {
            target: "target".to_owned(),
            base: "base".to_owned(),
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: Policy::default(),
        units: (0..unit_count)
            .map(|_| Unit {
                message: "split target".to_owned(),
                body: None,
                paths: vec!["a".to_owned()],
                hunks: Vec::new(),
            })
            .collect(),
    }
}

fn has_code(report: &CheckReport, code: &str) -> bool {
    report.findings.iter().any(|finding| finding.code == code)
}

#[test]
fn pure_check_rejects_timestamp_metadata_contradictions_without_reading_schedule() {
    let snapshot = snapshot(&["a"]);

    let mut missing_path = plan(1);
    missing_path.meta.timestamps = Timestamps::Schedule;
    let report = gitmonger_core::check(&missing_path, &snapshot);
    assert!(
        has_code(&report, "plan.schedule"),
        "schedule timestamps without a schedule path should report plan.schedule; findings: {:?}",
        report.findings
    );

    let mut preserve_with_path = plan(1);
    preserve_with_path.meta.schedule = Some("schedule-does-not-exist.toml".to_owned());
    let report = gitmonger_core::check(&preserve_with_path, &snapshot);
    assert!(
        has_code(&report, "plan.schedule"),
        "preserve timestamps with a schedule path should report plan.schedule; findings: {:?}",
        report.findings
    );

    let mut schedule_with_path = plan(1);
    schedule_with_path.meta.timestamps = Timestamps::Schedule;
    schedule_with_path.meta.schedule = Some("schedule-does-not-exist.toml".to_owned());
    let report = gitmonger_core::check(&schedule_with_path, &snapshot);
    assert!(
        !has_code(&report, "plan.schedule"),
        "schedule timestamps with a schedule path should not report plan.schedule; findings: {:?}",
        report.findings
    );
}

#[test]
fn pure_check_enforces_split_unit_limit() {
    let report = gitmonger_core::check(&plan(100_001), &snapshot(&["a"]));
    let finding = report
        .findings
        .iter()
        .find(|finding| finding.code == "plan.resources")
        .expect("split unit resource finding");
    assert!(finding.message.contains("100001"));
    assert!(finding.message.contains("100000"));
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.exit_code(), 2);
    assert_eq!(report.summary.units, 100_001);
    assert_eq!(report.summary.paths, 1);
    assert_eq!(report.summary.assigned, 0);
}

#[test]
fn verify_preserves_authored_trailing_body_newline() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("a.txt", b"base\n")
        .expect("base file");
    repository.add_all().expect("stage base");
    let base = repository
        .commit_at("fixture: base", 1_700_000_000)
        .expect("base");
    repository
        .write_file("a.txt", b"target\n")
        .expect("target file");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("fixture: target", 1_700_000_001)
        .expect("target");

    let applied = gitmonger_core::apply(
        repository.path(),
        &Plan {
            meta: Meta {
                target: target.clone(),
                base: base.clone(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy {
                sign: Some(false),
                ..Policy::default()
            },
            units: vec![Unit {
                message: "split target".to_owned(),
                body: Some("details\n".to_owned()),
                paths: vec!["a.txt".to_owned()],
                hunks: Vec::new(),
            }],
        },
        &ApplyOptions {
            write: true,
            ..ApplyOptions::default()
        },
    )
    .expect("apply");

    let report = gitmonger_core::verify(
        repository.path(),
        &format!("{base}..{}", applied.head),
        &target,
        &VerifyOptions::default(),
    )
    .expect("verify");
    assert!(
        report
            .findings
            .iter()
            .all(|finding| finding.code != "verify.plan_drift"),
        "unexpected findings: {:?}",
        report.findings
    );
}
