//! The administrative ref inventory: slot parsing, grouping, pairing and
//! orphan findings.

use super::{
    AdminError, AdminSummary, BACKUP_PREFIX, BackupKind, BackupRef, REPARENT_PREFIX, RUN_PREFIX,
};
use crate::{Finding, Severity};
use gitmonger_vcs::write::VcsBackend;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub(super) struct SlotRef {
    pub(super) name: String,
    pub(super) oid: String,
    pub(super) branch: String,
    pub(super) slot: u64,
    pub(super) kind: BackupKind,
}

impl SlotRef {
    pub(super) fn to_report(&self) -> BackupRef {
        BackupRef {
            name: self.name.clone(),
            oid: self.oid.clone(),
            branch: self.branch.clone(),
            slot: self.slot,
            kind: self.kind,
        }
    }
}

#[derive(Debug)]
pub(super) struct Inventory {
    pub(super) all_refs: usize,
    pub(super) malformed: usize,
    pub(super) entries: Vec<SlotRef>,
    pub(super) findings: Vec<Finding>,
}

#[derive(Debug)]
pub(super) struct Completed {
    pub(super) backup: SlotRef,
    pub(super) run: SlotRef,
}

pub(super) fn inventory<B: VcsBackend>(backend: &B) -> Result<Inventory, AdminError> {
    let mut refs = Vec::new();
    for prefix in [BACKUP_PREFIX, RUN_PREFIX, REPARENT_PREFIX] {
        refs.extend(crate::resource::gitmonger_refs(backend, prefix).map_err(AdminError::from)?);
    }
    refs.sort_by(|left, right| left.name.cmp(&right.name));
    let all_refs = refs.len();

    let mut entries = Vec::new();
    let mut findings = Vec::new();
    let mut malformed = 0usize;
    for reference in refs {
        let (prefix, kind) = if reference.name.starts_with(BACKUP_PREFIX) {
            (BACKUP_PREFIX, BackupKind::Backup)
        } else if reference.name.starts_with(RUN_PREFIX) {
            (RUN_PREFIX, BackupKind::Run)
        } else if reference.name.starts_with(REPARENT_PREFIX) {
            (REPARENT_PREFIX, BackupKind::Reparent)
        } else {
            continue;
        };
        match parse_slot_ref(&reference.name, reference.oid, prefix, kind) {
            Ok(entry) => entries.push(entry),
            Err(detail) => {
                malformed = malformed.saturating_add(1);
                findings.push(finding(
                    "admin.malformed_ref",
                    format!(
                        "ignoring malformed administrative ref `{}`: {detail}",
                        reference.name
                    ),
                ));
            }
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(Inventory {
        all_refs,
        malformed,
        entries,
        findings,
    })
}

pub(super) fn parse_slot_ref(
    name: &str,
    oid: String,
    prefix: &str,
    kind: BackupKind,
) -> Result<SlotRef, String> {
    let tail = name
        .strip_prefix(prefix)
        .ok_or_else(|| "ref has the wrong administrative prefix".to_owned())?;
    let (branch, slot_text) = tail
        .rsplit_once('/')
        .ok_or_else(|| "ref must contain a branch and numeric slot".to_owned())?;
    if branch.is_empty() || slot_text.is_empty() {
        return Err("branch and slot must be non-empty".to_owned());
    }
    if !valid_short_branch(branch) {
        return Err("branch component is not a canonical short branch".to_owned());
    }
    let slot = slot_text
        .parse::<u64>()
        .map_err(|_| "slot is not an unsigned decimal number".to_owned())?;
    if slot.to_string() != slot_text {
        return Err("slot is not in canonical decimal form".to_owned());
    }
    Ok(SlotRef {
        name: name.to_owned(),
        oid,
        branch: branch.to_owned(),
        slot,
        kind,
    })
}

pub(super) fn valid_targets<B: VcsBackend>(
    backend: &B,
    entries: &[SlotRef],
    findings: &mut Vec<Finding>,
) -> BTreeSet<String> {
    let mut valid = BTreeSet::new();
    for entry in entries {
        if backend.read_commit(&entry.oid).is_ok() {
            valid.insert(entry.name.clone());
        } else {
            findings.push(finding(
                "admin.invalid_ref_target",
                format!(
                    "recognized {} ref `{}` does not point to a readable commit",
                    kind_name(entry.kind),
                    entry.name
                ),
            ));
        }
    }
    valid
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct SlotKey {
    pub(super) branch: String,
    pub(super) slot: u64,
}

pub(super) fn group_slots(entries: &[SlotRef]) -> BTreeMap<SlotKey, Vec<&SlotRef>> {
    let mut groups: BTreeMap<SlotKey, Vec<&SlotRef>> = BTreeMap::new();
    for entry in entries {
        groups
            .entry(SlotKey {
                branch: entry.branch.clone(),
                slot: entry.slot,
            })
            .or_default()
            .push(entry);
    }
    groups
}

pub(super) fn groups_for_branch<'a>(
    groups: &'a BTreeMap<SlotKey, Vec<&'a SlotRef>>,
    branch: &str,
) -> Vec<&'a Vec<&'a SlotRef>> {
    let mut result = groups
        .iter()
        .filter(|(key, _)| key.branch == branch)
        .map(|(_, members)| members)
        .collect::<Vec<_>>();
    result.sort_by(|left, right| {
        let left_slot = left.first().map_or(0, |entry| entry.slot);
        let right_slot = right.first().map_or(0, |entry| entry.slot);
        right_slot.cmp(&left_slot)
    });
    result
}

pub(super) fn pair<'a>(members: &'a [&'a SlotRef]) -> Option<(&'a SlotRef, &'a SlotRef)> {
    let backup = members
        .iter()
        .copied()
        .find(|entry| entry.kind == BackupKind::Backup);
    let run = members
        .iter()
        .copied()
        .find(|entry| entry.kind == BackupKind::Run);
    backup.zip(run)
}

pub(super) fn is_pair(members: &[&SlotRef]) -> bool {
    pair(members).is_some()
}

pub(super) fn append_orphan_findings(
    groups: &BTreeMap<SlotKey, Vec<&SlotRef>>,
    findings: &mut Vec<Finding>,
) {
    for (key, members) in groups {
        if !is_pair(members) {
            findings.push(finding(
                "admin.orphan_ref",
                format!(
                    "slot {}/{} has no matching backup/run ref",
                    key.branch, key.slot
                ),
            ));
        }
    }
}

/// Refs in slots that lack a backup/run pair, saturating at `usize::MAX`.
pub(super) fn orphan_count(groups: &BTreeMap<SlotKey, Vec<&SlotRef>>) -> usize {
    groups
        .values()
        .filter(|members| !is_pair(members))
        .fold(0usize, |count, members| count.saturating_add(members.len()))
}

pub(super) fn summary_for_inventory(
    inventory: &Inventory,
    groups: &BTreeMap<SlotKey, Vec<&SlotRef>>,
) -> AdminSummary {
    let paired = groups.values().filter(|members| is_pair(members)).count();
    let orphaned = orphan_count(groups);
    AdminSummary {
        refs: inventory.all_refs,
        recognized: inventory.entries.len(),
        paired,
        malformed: inventory.malformed,
        orphaned,
        selected: 0,
        removed: 0,
    }
}

pub(super) fn short_branch(branch: &str) -> Result<&str, AdminError> {
    let short = branch.strip_prefix("refs/heads/").ok_or_else(|| {
        AdminError::repository("repo.detached", "HEAD does not name a local branch")
    })?;
    if !valid_short_branch(short) {
        return Err(AdminError::repository(
            "repo.branch",
            "current branch is not a canonical local branch",
        ));
    }
    Ok(short)
}

pub(super) fn valid_short_branch(branch: &str) -> bool {
    if branch.is_empty()
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.contains("//")
        || branch.contains("..")
        || branch.contains("@{")
    {
        return false;
    }
    if branch.bytes().any(|byte| {
        byte.is_ascii_control()
            || matches!(byte, b' ' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
    }) {
        return false;
    }
    branch.split('/').all(|component| {
        !component.starts_with('.')
            && !component.ends_with('.')
            && !component
                .rsplit_once('.')
                .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("lock"))
    })
}

pub(super) fn kind_name(kind: BackupKind) -> &'static str {
    match kind {
        BackupKind::Backup => "backup",
        BackupKind::Run => "run",
        BackupKind::Reparent => "reparent",
    }
}

pub(super) fn finding(code: &str, message: impl Into<String>) -> Finding {
    Finding {
        code: code.to_owned(),
        severity: Severity::Warn,
        path: None,
        unit: None,
        message: message.into(),
    }
}

pub(super) fn with_findings(mut error: AdminError, findings: &[Finding]) -> AdminError {
    error.findings = findings.to_vec();
    error
}
