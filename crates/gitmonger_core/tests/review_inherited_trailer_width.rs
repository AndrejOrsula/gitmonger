//! Actionable diagnostics for inherited range trailers.
#![forbid(unsafe_code)]

use gitmonger_core::{Meta, Plan, Policy, Timestamps, Unit};
use gitmonger_fixtures::ranges;
use gitmonger_vcs::GitBackend;

fn plan(base: &str, head: &str) -> Plan {
    Plan {
        meta: Meta {
            target: format!("{base}..{head}"),
            base: base.to_owned(),
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: Policy {
            sign: Some(false),
            ..Policy::default()
        },
        units: ["net-added.txt", "delete-readd.txt"]
            .into_iter()
            .map(|path| Unit {
                message: format!("update {path}"),
                body: None,
                paths: vec![path.to_owned()],
                hunks: Vec::new(),
            })
            .collect(),
    }
}

#[test]
fn inherited_trailer_width_finding_identifies_policy_and_unit() {
    let fixture = ranges::range_fixture(false).expect("range fixture");
    let repository = fixture.repository;
    let input = plan(&fixture.base, &fixture.head);
    let backend = GitBackend::open(repository.path()).expect("backend");
    let mut snapshot = backend
        .inspect(&input.meta.target, &input.meta.base)
        .expect("range snapshot");
    let line = format!("Co-Authored-By: {}", "x".repeat(67));
    assert_eq!(line.chars().count(), 83);
    let source = snapshot.range.as_mut().expect("range");
    for commit in &mut source.commits {
        commit.message = "source\n\n".to_owned();
    }
    let first = source.commits.first_mut().expect("source commit");
    first.message.push_str(&line);
    first.message.push('\n');

    let report = gitmonger_core::check(&input, &snapshot);
    let wrap_findings = report
        .findings
        .iter()
        .filter(|finding| finding.code == "message.body_wrap")
        .collect::<Vec<_>>();
    assert_eq!(wrap_findings.len(), 2);
    for (index, finding) in wrap_findings.iter().enumerate() {
        let unit = index + 1;
        assert_eq!(finding.unit, Some(unit));
        assert!(finding.message.contains("inherited range trailer"));
        assert!(finding.message.contains("83 Unicode scalar values"));
        assert!(finding.message.contains("policy.body_wrap to at least 83"));
        assert!(finding.message.contains(&format!("unit {unit}")));
    }

    let mut wider = input.clone();
    wider.policy.body_wrap = 83;
    let wider_report = gitmonger_core::check(&wider, &snapshot);
    assert!(
        !wider_report
            .findings
            .iter()
            .any(|finding| finding.code == "message.body_wrap")
    );

    let mut denied = input.clone();
    denied.policy.deny_trailers = vec!["Co-Authored-By".to_owned()];
    let denied_report = gitmonger_core::check(&denied, &snapshot);
    assert!(
        !denied_report
            .findings
            .iter()
            .any(|finding| finding.code == "message.body_wrap")
    );

    let mut authored = input;
    authored.units[0].body = Some(line.clone());
    let authored_report = gitmonger_core::check(&authored, &snapshot);
    let authored_finding = authored_report
        .findings
        .iter()
        .find(|finding| finding.code == "message.body_wrap" && finding.unit == Some(1))
        .expect("authored overlong trailer remains checked");
    assert!(authored_finding.message.starts_with("body line 1 is 83"));
    assert!(!authored_finding.message.contains("inherited range trailer"));
}
