//! Core checker regressions for structural path replacements.

use gitmonger_core::{ChangedEntry, Meta, Plan, Policy, Snapshot, Timestamps, TreeEntry, Unit};

fn snapshot(paths: &[(&str, bool)]) -> Snapshot {
    Snapshot {
        head: Some("target".into()),
        branch: Some("refs/heads/main".into()),
        target: "target".into(),
        base: "base".into(),
        range: None,
        descendants: None,
        target_tree: "target-tree".into(),
        base_tree: "base-tree".into(),
        parent_count: 1,
        target_parent: Some("base".into()),
        dirty: false,
        changes: paths
            .iter()
            .map(|(path, added)| ChangedEntry {
                path: (*path).into(),
                before: (!added).then(|| TreeEntry {
                    oid: "before".into(),
                    mode: 0o100_644,
                }),
                after: (*added).then(|| TreeEntry {
                    oid: "after".into(),
                    mode: 0o100_644,
                }),
            })
            .collect(),
        renames: Vec::new(),
        subjects: Vec::new(),
    }
}

fn plan(groups: &[&[&str]]) -> Plan {
    Plan {
        meta: Meta {
            target: "target".into(),
            base: "base".into(),
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: Policy::default(),
        units: groups
            .iter()
            .map(|paths| Unit {
                message: "update paths".into(),
                body: None,
                paths: paths.iter().map(|path| (*path).into()).collect(),
                hunks: Vec::new(),
            })
            .collect(),
    }
}

#[test]
fn split_leaf_to_directory_replacement_is_rejected_before_replay() {
    let mut state = snapshot(&[
        ("assets", false),
        ("old/gui/icon.png", false),
        ("assets/gui/icon.png", true),
        ("assets/gui/other.png", true),
        ("assets-old/icon.png", true),
    ]);
    state
        .renames
        .push(("old/gui/icon.png".into(), "assets/gui/icon.png".into()));
    // Keep the rename pair in one unit; only the structural replacement is split.
    let report = gitmonger_core::check::check(
        &plan(&[
            &["assets"],
            &[
                "assets/gui/icon.png",
                "old/gui/icon.png",
                "assets/gui/other.png",
            ],
            &["assets-old/icon.png"],
        ]),
        &state,
    );
    assert!(
        !report.ok(),
        "splitting a leaf-to-directory replacement should be rejected"
    );
    assert!(
        report.findings.iter().any(|finding| {
            finding.code == "coverage.split_structure" && finding.path.as_deref() == Some("assets")
        }),
        "the split replacement should be reported at `assets`"
    );
    assert!(
        !report
            .findings
            .iter()
            .any(|finding| finding.code == "coverage.split_rename"),
        "the rename pair stays together, so it should not be reported as split"
    );
}

#[test]
fn split_directory_to_leaf_replacement_is_rejected() {
    let state = snapshot(&[
        ("assets", true),
        ("assets/gui/icon.png", false),
        ("assets/sub/other.png", false),
        ("assets-old/icon.png", false),
    ]);
    let report = gitmonger_core::check::check(
        &plan(&[
            &["assets"],
            &["assets/gui/icon.png"],
            &["assets/sub/other.png"],
            &["assets-old/icon.png"],
        ]),
        &state,
    );
    assert!(
        !report.ok(),
        "splitting a directory-to-leaf replacement should be rejected"
    );
    assert!(
        report.findings.iter().any(|finding| {
            finding.code == "coverage.split_structure" && finding.path.as_deref() == Some("assets")
        }),
        "the split replacement should be reported at `assets`"
    );
}

#[test]
fn complete_replacements_pass_and_prefix_lookalikes_stay_independent() {
    for (state, plan) in [
        (
            snapshot(&[
                ("images", false),
                ("images/a.png", true),
                ("images-old/a.png", true),
            ]),
            plan(&[&["images", "images/a.png"], &["images-old/a.png"]]),
        ),
        (
            snapshot(&[
                ("icons", true),
                ("icons/a.png", false),
                ("icons-old/a.png", false),
            ]),
            plan(&[&["icons", "icons/a.png"], &["icons-old/a.png"]]),
        ),
    ] {
        let report = gitmonger_core::check::check(&plan, &state);
        assert!(report.ok(), "{:?}", report.findings);
        assert!(
            !report
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.split_structure"),
            "a complete replacement must not be reported as split"
        );
    }
}
