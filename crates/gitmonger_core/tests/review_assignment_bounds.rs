//! Regressions for assignment resource bounds in the public checker APIs.

use std::collections::BTreeMap;

use gitmonger_core::hunks::Catalog;
use gitmonger_core::{Hunk, Meta, Plan, PlanFormat, Policy, Snapshot, Timestamps, Unit};

fn snapshot() -> Snapshot {
    Snapshot {
        descendants: None,
        range: None,
        head: Some(String::from("target")),
        branch: Some(String::from("main")),
        target: String::from("target"),
        base: String::from("base"),
        target_tree: String::from("target-tree"),
        base_tree: String::from("base-tree"),
        parent_count: 1,
        target_parent: Some(String::from("base")),
        dirty: false,
        changes: Vec::new(),
        renames: Vec::new(),
        subjects: Vec::new(),
    }
}

fn plan(paths: Vec<String>) -> Plan {
    Plan {
        meta: Meta {
            target: String::from("target"),
            base: String::from("base"),
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: Policy::default(),
        units: vec![Unit {
            message: String::from("message"),
            body: None,
            paths,
            hunks: Vec::new(),
        }],
    }
}

fn assert_resource_rejection(plan: &Plan) {
    let snapshot = snapshot();
    let plain_report = gitmonger_core::check(plan, &snapshot);
    let catalogued = gitmonger_core::check_with_catalog(
        plan,
        &snapshot,
        &Catalog {
            paths: BTreeMap::new(),
        },
    );
    for (checker, report) in [("check", plain_report), ("check_with_catalog", catalogued)] {
        assert_eq!(
            report.findings.len(),
            1,
            "{checker} should return one resource-limit finding"
        );
        assert_eq!(
            report.findings[0].code, "plan.resources",
            "{checker} should identify the resource-limit error"
        );
        assert_eq!(
            report.summary.assigned, 0,
            "{checker} should reject before counting assignments"
        );
    }
}

#[test]
fn pure_checkers_reject_assignment_overflow_before_collecting_findings() {
    let paths = vec![String::new(); 1_000_001];
    assert_resource_rejection(&plan(paths));
}

#[test]
fn pure_checkers_reject_path_text_overflow_before_cloning() {
    let path = "x".repeat(64 * 1024 * 1024 + 1);
    assert_resource_rejection(&plan(vec![path]));
}

#[test]
fn hunk_paths_are_included_in_the_path_text_bound() {
    let path = "x".repeat(64 * 1024 * 1024 + 1);
    let mut input = plan(Vec::new());
    input.units[0].hunks.push(Hunk {
        path,
        index: 1,
        fingerprint: String::from("12345678"),
        lines: None,
    });
    assert_resource_rejection(&input);
}

#[test]
fn repository_checker_uses_the_same_assignment_bounds() {
    let fixture = gitmonger_fixtures::rust_crate_fixture().expect("fixture");
    let mut input = gitmonger_core::model::parse(fixture.reference_plan(), PlanFormat::Toml)
        .expect("reference plan");

    let path = "x".repeat(64 * 1024 * 1024 + 1);
    input.units[0].paths.push(path);
    let error = gitmonger_core::check_repository(fixture.fixture().repository().path(), &input)
        .expect_err("oversized plan is rejected");
    assert_eq!(
        error.code(),
        "plan.resources",
        "repository checker should reject oversized assignment text"
    );
}
