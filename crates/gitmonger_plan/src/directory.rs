use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use gitmonger_core::{MessageStyle, Meta, Plan, Policy, Snapshot, Timestamps, Unit};

use crate::{DraftPlan, PlanContext, PlannerBackend};

/// Deterministic directory grouping backend.
#[derive(Debug)]
pub struct Directory;

impl PlannerBackend for Directory {
    type Error = Infallible;

    fn propose(&self, context: &PlanContext<'_>) -> Result<DraftPlan, Self::Error> {
        Ok(DraftPlan {
            units: directory_units(context.snapshot),
        })
    }
}

/// Manifest and lockfile groups that the dependency and churn planners keep
/// in one unit when members share a directory.  Members are bare file names,
/// matched against a path's final component.
pub(crate) const BUILT_IN_COUPLES: &[&[&str]] = &[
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
    for paths in crate::structural::replacement_groups(snapshot) {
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
        if gitmonger_core::is_conventional(subject) {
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
