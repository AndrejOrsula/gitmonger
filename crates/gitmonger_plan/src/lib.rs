#![forbid(unsafe_code)]
//! Planner backend boundary and built-in planning strategies.

mod dep;
pub use dep::{Dependency, DependencyPlan, dependency};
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

use std::collections::{BTreeMap, BTreeSet};

use gitmonger_core::{
    MessageStyle, Meta, Plan, Policy, Snapshot, Timestamps, Unit, is_conventional,
};

/// Read-only input shared by planner backends.
#[derive(Debug)]
pub struct PlanContext<'a> {
    /// Resolved repository state, changed paths and advisory subject sample.
    pub snapshot: &'a Snapshot,
}

/// A planner's output: grouping, ordering and messages only.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DraftPlan {
    /// Ordered proposed commit units.
    pub units: Vec<Unit>,
}

/// Replaceable planning boundary; policy remains outside the backend output.
pub trait PlannerBackend {
    /// Backend-specific planning failure.
    type Error: std::error::Error;

    /// Propose ordered units for a read-only context.
    ///
    /// # Errors
    ///
    /// Returns the backend's error if it cannot produce a draft.
    fn propose(&self, context: &PlanContext<'_>) -> Result<DraftPlan, Self::Error>;
}

/// Deterministic directory grouping backend.
#[derive(Debug)]
pub struct Directory;

impl PlannerBackend for Directory {
    type Error = std::convert::Infallible;

    fn propose(&self, context: &PlanContext<'_>) -> Result<DraftPlan, Self::Error> {
        Ok(DraftPlan {
            units: directory_units(context.snapshot),
        })
    }
}

/// Manifest and lockfile groups that the dependency and churn planners keep
/// in one unit when members share a directory.  Members are bare file names,
/// matched against a path's final component.
const BUILT_IN_COUPLES: &[&[&str]] = &[
    &["Cargo.toml", "Cargo.lock"],
    &[
        "package.json",
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
    ],
    &["pyproject.toml", "uv.lock", "poetry.lock"],
];

fn directory_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

/// Group changed paths by their immediate directory, keeping renames together.
///
/// Directory components connected by a rename become one unit. Both groups
/// and paths are sorted so repository traversal order does not affect output.
/// Message style is inferred only to pre-fill the editable plan policy.
#[must_use]
fn directory_units(snapshot: &Snapshot) -> Vec<Unit> {
    let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in &snapshot.changes {
        groups
            .entry(directory_of(&entry.path).to_owned())
            .or_default()
            .insert(entry.path.clone());
    }
    let mut links: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (old, new) in &snapshot.renames {
        let old = directory_of(old);
        let new = directory_of(new);
        links
            .entry(old.to_owned())
            .or_default()
            .insert(new.to_owned());
        links
            .entry(new.to_owned())
            .or_default()
            .insert(old.to_owned());
    }
    for paths in structural::replacement_groups(snapshot) {
        let directories = paths
            .iter()
            .map(|path| directory_of(path))
            .collect::<BTreeSet<_>>();
        if let Some(root) = directories.first() {
            for directory in directories.iter().skip(1) {
                links
                    .entry((*root).to_owned())
                    .or_default()
                    .insert((*directory).to_owned());
                links
                    .entry((*directory).to_owned())
                    .or_default()
                    .insert((*root).to_owned());
            }
        }
    }
    let conventional = sampled_style(snapshot) == MessageStyle::Conventional;
    let mut units = Vec::new();
    while let Some((root, mut paths)) = groups.pop_first() {
        let mut pending = BTreeSet::from([root.clone()]);
        let mut visited = BTreeSet::new();
        while let Some(group) = pending.pop_first() {
            if !visited.insert(group.clone()) {
                continue;
            }
            if let Some(neighbors) = links.get(&group) {
                pending.extend(neighbors.iter().filter(|p| !visited.contains(*p)).cloned());
            }
            if let Some(more) = groups.remove(&group) {
                paths.extend(more);
            }
        }
        let location = if root.is_empty() {
            "root files".to_owned()
        } else {
            format!("files in {root:?}")
        };
        let message = if conventional {
            format!("chore: update {location}")
        } else {
            format!("Update {location}")
        };
        units.push(Unit {
            message,
            body: None,
            paths: paths.into_iter().collect(),
            hunks: Vec::new(),
        });
    }
    units
}

fn sampled_style(snapshot: &Snapshot) -> MessageStyle {
    let mut conventional = 0_u32;
    let mut sampled = 0_u32;
    for subject in snapshot.subjects.iter().take(100) {
        sampled += 1;
        if is_conventional(subject) {
            conventional += 1;
        }
    }
    let conventional = sampled > 0 && conventional * 5 >= sampled * 4;
    if conventional {
        MessageStyle::Conventional
    } else {
        MessageStyle::None
    }
}

/// Wrap a directory draft with resolved metadata and default policy.
#[must_use]
pub fn directory(snapshot: &Snapshot) -> Plan {
    let draft = Directory
        .propose(&PlanContext { snapshot })
        .unwrap_or_else(|never| match never {});
    Plan {
        meta: Meta {
            target: snapshot.plan_target(),
            base: snapshot.base.clone(),
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: Policy {
            style: sampled_style(snapshot),
            ..Policy::default()
        },
        units: draft.units,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitmonger_core::{ChangedEntry, TreeEntry};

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
        let plan = directory(&input);
        input.changes.reverse();
        let reordered = directory(&input);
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
        assert_eq!(directory(&input).policy.style, MessageStyle::None);
        input.subjects = ["feat: a", "fix: b", "docs: c", "chore: d", "plain"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(directory(&input).policy.style, MessageStyle::Conventional);
        input.subjects.push("another plain subject".into());
        assert_eq!(directory(&input).policy.style, MessageStyle::None);
    }
}
