use std::collections::{BTreeMap, BTreeSet};

use gitmonger_core::limits::{MAX_PLAN_ASSIGNMENTS, MAX_PLAN_PATH_BYTES};
use gitmonger_core::{MessageStyle, Meta, Plan, Policy, Snapshot, Timestamps, Unit};

use crate::{DraftPlan, PlanContext, PlannerBackend};

/// Deterministic directory grouping backend.
#[derive(Debug)]
pub struct Directory;

/// A caller-built snapshot holds more paths than one plan can assign.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct DirectoryError {
    message: String,
}

impl DirectoryError {
    /// Stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        "repo.resources"
    }
}

impl PlannerBackend for Directory {
    type Error = DirectoryError;

    fn propose(&self, context: &PlanContext<'_>) -> Result<DraftPlan, Self::Error> {
        check_snapshot(context.snapshot)?;
        Ok(DraftPlan {
            units: directory_units(context.snapshot),
        })
    }
}

/// Refuse a snapshot beyond the plan bounds before copying any of its paths.
///
/// Repository inspection already stays within budgets of its own; this covers
/// snapshots a caller builds directly.
fn check_snapshot(snapshot: &Snapshot) -> Result<(), DirectoryError> {
    let change_bytes = snapshot.changes.iter().fold(0_usize, |total, entry| {
        total.saturating_add(entry.path.len())
    });
    check_paths(snapshot.changes.len(), change_bytes)?;
    let rename_bytes = snapshot.renames.iter().fold(0_usize, |total, (old, new)| {
        total.saturating_add(old.len()).saturating_add(new.len())
    });
    check_paths(snapshot.renames.len(), rename_bytes)
}

fn check_paths(count: usize, bytes: usize) -> Result<(), DirectoryError> {
    let message = if count > MAX_PLAN_ASSIGNMENTS {
        format!("snapshot names {count} paths; limit is {MAX_PLAN_ASSIGNMENTS}")
    } else if bytes > MAX_PLAN_PATH_BYTES {
        format!("snapshot path text exceeds {MAX_PLAN_PATH_BYTES} bytes")
    } else {
        return Ok(());
    };
    Err(DirectoryError { message })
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
    let style = sampled_style(snapshot);
    let mut units = Vec::new();
    while let Some((root, paths)) = groups.pop_first() {
        let paths = collect_linked_paths(&root, paths, &mut groups, &links);
        let location = if root.is_empty() {
            "root files".to_owned()
        } else {
            format!("files in {root:?}")
        };
        let message = update_subject(style, &location, "files");
        units.push(Unit {
            message,
            body: None,
            paths: paths.into_iter().collect(),
            hunks: Vec::new(),
        });
    }
    units
}

fn collect_linked_paths(
    root: &str,
    mut paths: BTreeSet<String>,
    groups: &mut BTreeMap<String, BTreeSet<String>>,
    links: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeSet<String> {
    let mut pending = BTreeSet::from([root.to_owned()]);
    let mut visited = BTreeSet::new();
    while let Some(group) = pending.pop_first() {
        if !visited.insert(group.clone()) {
            continue;
        }
        if let Some(neighbors) = links.get(&group) {
            pending.extend(
                neighbors
                    .iter()
                    .filter(|path| !visited.contains(*path))
                    .cloned(),
            );
        }
        if let Some(more) = groups.remove(&group) {
            paths.extend(more);
        }
    }
    paths
}

/// Construct a generated, one-line subject within the brief policy's limit.
///
/// Short labels retain their established wording. Oversized labels collapse
/// to a caller-provided category, avoiding misleading partial filenames.
pub(crate) fn update_subject(style: MessageStyle, label: &str, fallback: &str) -> String {
    let prefix = if style == MessageStyle::Conventional {
        "chore: update "
    } else {
        "Update "
    };
    let candidate = format!("{prefix}{label}");
    if candidate.chars().count() <= Policy::BRIEF_SUBJECT_MAX
        && !candidate
            .chars()
            .any(|character| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}'))
    {
        candidate
    } else {
        format!("{prefix}{fallback}")
    }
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
///
/// # Errors
///
/// Returns [`DirectoryError`] when the snapshot holds more paths or path text
/// than one plan can assign. The plan is never truncated to fit.
pub fn directory(snapshot: &Snapshot) -> Result<Plan, DirectoryError> {
    let draft = Directory.propose(&PlanContext { snapshot })?;
    Ok(Plan {
        meta: Meta {
            target: snapshot.plan_target(),
            base: snapshot.base.clone(),
            timestamps: Timestamps::Preserve,
            schedule: None,
        },
        policy: Policy {
            style: sampled_style(snapshot),
            ..Policy::brief_signed()
        },
        units: draft.units,
    })
}
