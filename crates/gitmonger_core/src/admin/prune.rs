//! Prune selection over the inventory.

use super::{AdminError, BackupKind, SlotKey, SlotRef};
use gitmonger_vcs::write::VcsBackend;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Selects the refs that `backups --prune` removes.
///
/// Retain the newest `keep` slots, paired slots and undoable pairs per branch.
pub(super) fn select_prune(
    groups: &BTreeMap<SlotKey, Vec<&SlotRef>>,
    keep: usize,
    valid: &BTreeSet<String>,
    undoable: &BTreeSet<(&str, u64)>,
) -> Vec<String> {
    let mut retained = newest_slots(groups, keep, |_| true);
    retained.extend(newest_slots(groups, keep, super::is_pair));
    retained.extend(undoable.iter().copied());
    let mut selected = Vec::new();
    for (key, members) in groups {
        if retained.contains(&(key.branch.as_str(), key.slot)) {
            continue;
        }
        let paired = super::is_pair(members);
        for entry in members {
            // Preserve backup-only orphans for diagnosis.
            let safe = (paired || matches!(entry.kind, BackupKind::Run | BackupKind::Reparent))
                && valid.contains(&entry.name);
            if safe {
                selected.push(entry.name.clone());
            }
        }
    }
    selected.sort();
    selected
}

/// Retain the newest slots that pass the same completion checks as undo.
pub(super) fn newest_undoable_slots<'a, B: VcsBackend>(
    backend: &B,
    groups: &'a BTreeMap<SlotKey, Vec<&SlotRef>>,
    keep: usize,
    valid: &BTreeSet<String>,
) -> BTreeSet<(&'a str, u64)> {
    newest_slots(groups, keep, |members| {
        let Some((backup, run)) = super::pair(members) else {
            return false;
        };
        members.iter().all(|entry| valid.contains(&entry.name))
            && super::undo::completed_pair(backend, backup, run, members).is_ok()
    })
}

/// Select newest slots matching the supplied retention rule.
fn newest_slots<'a>(
    groups: &'a BTreeMap<SlotKey, Vec<&SlotRef>>,
    keep: usize,
    mut counts: impl FnMut(&[&SlotRef]) -> bool,
) -> BTreeSet<(&'a str, u64)> {
    let mut retained = BTreeSet::new();
    if keep == 0 {
        return retained;
    }

    let mut retained_per_branch = BTreeMap::<&str, usize>::new();
    for (key, members) in groups.iter().rev() {
        let branch = key.branch.as_str();
        if retained_per_branch.get(branch).copied().unwrap_or_default() >= keep {
            continue;
        }
        if counts(members) {
            retained.insert((branch, key.slot));
            *retained_per_branch.entry(branch).or_default() += 1;
        }
    }
    retained
}

pub(super) fn selected_ref_index(selected: &[String]) -> Result<HashSet<&str>, AdminError> {
    let mut index = HashSet::new();
    index.try_reserve(selected.len()).map_err(|error| {
        AdminError::repository(
            "repo.resources",
            format!("could not index selected administrative refs: {error}"),
        )
    })?;
    index.extend(selected.iter().map(String::as_str));
    Ok(index)
}
