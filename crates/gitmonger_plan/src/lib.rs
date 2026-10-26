#![forbid(unsafe_code)]
//! Planner backend boundary and built-in planning strategies.

mod dependency;
pub use dependency::{Dependency, DependencyPlan, dependency};
mod backend;
pub use backend::{DraftPlan, PlanContext, PlannerBackend};
mod directory;
pub(crate) use directory::BUILT_IN_COUPLES;
pub use directory::{Directory, directory};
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
        let plan = super::directory(&input);
        input.changes.reverse();
        let reordered = super::directory(&input);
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
    fn style_threshold_is_eighty_percent_and_empty_history_is_plain() {
        let mut input = snapshot(&["file"]);
        assert_eq!(super::directory(&input).policy.style, MessageStyle::None);
        input.subjects = ["feat: a", "fix: b", "docs: c", "chore: d", "plain"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            super::directory(&input).policy.style,
            MessageStyle::Conventional
        );
        input.subjects.push("another plain subject".into());
        assert_eq!(super::directory(&input).policy.style, MessageStyle::None);
    }
}
