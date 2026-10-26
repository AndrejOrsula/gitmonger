//! Prune selection over the inventory.

use super::{AdminError, BackupKind, SlotKey, SlotRef};
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub(super) fn select_prune(
    groups: &BTreeMap<SlotKey, Vec<&SlotRef>>,
    keep: usize,
    valid: &BTreeSet<String>,
) -> Vec<String> {
    let mut by_branch: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    for key in groups.keys() {
        by_branch
            .entry(key.branch.as_str())
            .or_default()
            .push(key.slot);
    }
    for slots in by_branch.values_mut() {
        slots.sort_unstable_by(|left, right| right.cmp(left));
        slots.dedup();
    }
    let retained = by_branch
        .iter()
        .flat_map(|(branch, slots)| slots.iter().take(keep).map(|slot| (*branch, *slot)))
        .collect::<BTreeSet<_>>();
    let mut selected = Vec::new();
    for (key, members) in groups {
        if retained.contains(&(key.branch.as_str(), key.slot)) {
            continue;
        }
        let paired = super::is_pair(members);
        for entry in members {
            // A backup-only orphan is retained for diagnosis.  A run-only
            // object is a failed build result and can be pruned once its
            // object is proven readable; malformed refs never reach here.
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
