#![forbid(unsafe_code)]
//! Build Git split plans from repository data or imported plans.

mod dependency;
pub use dependency::{Dependency, DependencyPlan, dependency};
mod backend;
pub use backend::{DraftPlan, PlanContext, PlannerBackend};
mod directory;
pub(crate) use directory::BUILT_IN_COUPLES;
pub use directory::{Directory, DirectoryError, directory};
pub mod churn;
mod structural;
pub use churn::{Churn, ChurnError, ChurnPlan, churn};
pub mod forge;
pub use forge::{ForgeCommand, ForgeError, ForgeOptions, ForgeProvider, ForgeReport, forge};
pub mod hc;
pub mod jj;
pub mod limits;
mod process;
pub mod todo;
pub use hc::{HcError, HcPlan, import_hc};
pub use todo::{TodoError, TodoPlan, import_todo};

#[cfg(test)]
mod tests {
    use super::BUILT_IN_COUPLES;
    use gitmonger_core::limits::{MAX_PLAN_ASSIGNMENTS, MAX_PLAN_PATH_BYTES};
    use gitmonger_core::{ChangedEntry, MessageStyle, Snapshot, TreeEntry};
    use std::collections::BTreeSet;

    fn snapshot(paths: &[&str]) -> Snapshot {
        Snapshot {
            range: None,
            descendants: None,
            head: Some("target".into()),
            branch: Some("refs/heads/main".into()),
            target: "target".into(),
            base: "base".into(),
            target_tree: "target-tree".into(),
            base_tree: "base-tree".into(),
            parent_count: 1,
            target_parent: Some("base".into()),
            dirty: false,
            changes: paths
                .iter()
                .map(|path| ChangedEntry {
                    path: (*path).into(),
                    before: None,
                    after: Some(TreeEntry {
                        oid: "blob".into(),
                        mode: 0o100_644,
                    }),
                })
                .collect(),
            renames: Vec::new(),
            subjects: Vec::new(),
        }
    }

    #[test]
    fn built_in_couple_members_are_distinct_file_names() {
        let mut seen = BTreeSet::new();
        for group in BUILT_IN_COUPLES {
            assert!(group.len() >= 2, "{group:?}");
            for member in *group {
                assert!(!member.is_empty() && !member.contains('/'), "{member}");
                assert!(seen.insert(*member), "{member}");
            }
        }
    }

    #[test]
    fn directory_plan_is_deterministic_and_keeps_cross_directory_renames() {
        let mut input = snapshot(&["new/name", "docs/readme", "old/name", "README"]);
        input.renames.push(("old/name".into(), "new/name".into()));
        let plan = super::directory(&input).expect("bounded snapshot");
        input.changes.reverse();
        let reordered = super::directory(&input).expect("bounded snapshot");
        assert_eq!(plan, reordered);
        assert_eq!(plan.units.len(), 3);
        assert!(
            plan.units
                .iter()
                .any(|unit| unit.paths == ["new/name", "old/name"])
        );
        assert!(gitmonger_core::check(&plan, &input).ok());
    }

    #[test]
    fn directory_subjects_are_brief_for_long_unicode_and_odd_paths() {
        let long = format!("{}/文件", "深".repeat(80));
        let odd = "line\nbreak/quote\".txt";
        let plan = super::directory(&snapshot(&[&long, odd])).expect("bounded snapshot");
        for unit in &plan.units {
            assert!(unit.message.chars().count() <= 50, "{:?}", unit.message);
            assert!(
                !unit.message.chars().any(char::is_control),
                "{:?}",
                unit.message
            );
        }
        assert_eq!(
            plan.policy.subject_max,
            gitmonger_core::Policy::BRIEF_SUBJECT_MAX
        );
        assert!(plan.units.iter().any(|unit| unit.message == "Update files"));
        assert!(
            plan.units
                .iter()
                .any(|unit| unit.message.starts_with("Update files in"))
        );
    }

    #[test]
    fn directory_subject_at_limit_keeps_specific_unicode_directory() {
        let directory = "界".repeat(32);
        let path = format!("{directory}/a");
        let plan = super::directory(&snapshot(&[&path])).expect("bounded snapshot");
        let subject = &plan.units.first().expect("directory unit").message;
        assert_eq!(subject.chars().count(), 50);
        assert_eq!(subject, &format!("Update files in \"{directory}\""));
    }

    #[test]
    fn conventional_fallback_keeps_its_category_and_style() {
        let long = format!("{}/file", "界".repeat(100));
        let input = snapshot(&[&long]);
        let plan = super::directory(&input).expect("bounded snapshot");
        assert_eq!(
            plan.units.first().expect("directory unit").message,
            "Update files"
        );

        let mut input = input;
        input.subjects = ["feat: one", "fix: two", "docs: three", "chore: four"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let plan = super::directory(&input).expect("bounded snapshot");
        assert_eq!(
            plan.units.first().expect("directory unit").message,
            "chore: update files"
        );
        assert_eq!(plan.policy.subject_max, 50);
    }

    #[test]
    fn directory_refuses_more_changes_than_a_plan_can_assign() {
        let mut input = snapshot(&[]);
        input.changes = vec![snapshot(&["a"]).changes[0].clone(); MAX_PLAN_ASSIGNMENTS + 1];
        let error = super::directory(&input).expect_err("too many changes");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.to_string().contains("1000001 paths"), "{error}");
    }

    #[test]
    fn directory_refuses_more_path_text_than_a_plan_can_assign() {
        let long = "p".repeat(MAX_PLAN_PATH_BYTES + 1);
        let error = super::directory(&snapshot(&[long.as_str()])).expect_err("too much text");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.to_string().contains("path text"), "{error}");
    }

    #[test]
    fn directory_refuses_oversized_renames() {
        let mut input = snapshot(&["a"]);
        let long = "p".repeat(MAX_PLAN_PATH_BYTES);
        input.renames.push((long, "b".into()));
        let error = super::directory(&input).expect_err("too much rename text");
        assert_eq!(error.code(), "repo.resources");
        input.renames = vec![("a".into(), "b".into()); MAX_PLAN_ASSIGNMENTS + 1];
        let error = super::directory(&input).expect_err("too many renames");
        assert_eq!(error.code(), "repo.resources");
    }

    #[test]
    fn directory_accepts_the_plan_limits() {
        let mut input = snapshot(&[]);
        input.changes = vec![snapshot(&["a"]).changes[0].clone(); MAX_PLAN_ASSIGNMENTS];
        input.renames = vec![("a".into(), "b".into()); MAX_PLAN_ASSIGNMENTS];
        assert!(super::directory(&input).is_ok());
        let long = "p".repeat(MAX_PLAN_PATH_BYTES);
        assert!(super::directory(&snapshot(&[long.as_str()])).is_ok());
    }

    #[test]
    fn style_threshold_is_eighty_percent_and_empty_history_is_plain() {
        let mut input = snapshot(&["file"]);
        assert_eq!(
            super::directory(&input)
                .expect("bounded snapshot")
                .policy
                .style,
            MessageStyle::None
        );
        input.subjects = ["feat: a", "fix: b", "docs: c", "chore: d", "plain"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            super::directory(&input)
                .expect("bounded snapshot")
                .policy
                .style,
            MessageStyle::Conventional
        );
        input.subjects.push("another plain subject".into());
        assert_eq!(
            super::directory(&input)
                .expect("bounded snapshot")
                .policy
                .style,
            MessageStyle::None
        );
    }
}
