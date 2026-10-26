//! Bounded tree traversal, retained-evidence budgets and changed-path
//! coverage.

use super::{
    BTreeMap, BTreeSet, ChangedEntry, Finding, HashSet, MAX_REPEATED_TEXT_BLOB_BYTES,
    MAX_TREE_ENTRY_VISITS, MAX_TREE_EVIDENCE_BYTES, MAX_TREE_OBJECT_BYTES, Severity,
    TREE_EVIDENCE_OVERHEAD, TreeEntry, VcsBackend, VerifyError,
};

#[derive(Default)]
pub(super) struct TreeTraversalBudget {
    pub(super) entry_visits: usize,
    pub(super) bytes: usize,
}

impl TreeTraversalBudget {
    fn ensure_available(&self, retained_bytes: usize) -> Result<(), VerifyError> {
        if self.entry_visits >= MAX_TREE_ENTRY_VISITS {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification tree traversal exceeds {MAX_TREE_ENTRY_VISITS} entry visits"
                ),
            });
        }
        if self.bytes >= MAX_TREE_EVIDENCE_BYTES
            || retained_bytes
                .checked_add(self.bytes)
                .is_none_or(|bytes| bytes >= MAX_TREE_EVIDENCE_BYTES)
        {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification temporary tree evidence exceeds {MAX_TREE_EVIDENCE_BYTES} bytes"
                ),
            });
        }
        Ok(())
    }

    pub(super) fn visit(&mut self, retained_bytes: usize) -> Result<(), VerifyError> {
        self.ensure_available(retained_bytes)?;
        self.entry_visits = self.entry_visits.checked_add(1).ok_or_else(|| {
            super::repeated::allocation_error("tree entry visit count overflowed")
        })?;
        if self.entry_visits > MAX_TREE_ENTRY_VISITS {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification tree traversal exceeds {MAX_TREE_ENTRY_VISITS} entry visits"
                ),
            });
        }
        Ok(())
    }

    pub(super) fn retain(
        &mut self,
        bytes: usize,
        retained_bytes: usize,
        label: &str,
    ) -> Result<(), VerifyError> {
        let total = self.bytes.checked_add(bytes).ok_or_else(|| {
            super::repeated::allocation_error("tree evidence byte count overflowed")
        })?;
        if total > MAX_TREE_EVIDENCE_BYTES
            || retained_bytes
                .checked_add(total)
                .is_none_or(|total| total > MAX_TREE_EVIDENCE_BYTES)
        {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification temporary {label} plus retained evidence exceeds {MAX_TREE_EVIDENCE_BYTES} bytes"
                ),
            });
        }
        self.bytes = total;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct RetainedEvidenceBudget {
    pub(super) bytes: usize,
}

impl RetainedEvidenceBudget {
    pub(super) fn retain(&mut self, bytes: usize, label: &str) -> Result<(), VerifyError> {
        let total = self.bytes.checked_add(bytes).ok_or_else(|| {
            super::repeated::allocation_error("retained tree evidence byte count overflowed")
        })?;
        if total > MAX_TREE_EVIDENCE_BYTES {
            return Err(VerifyError::Resources {
                message: format!(
                    "verification retained {label} exceeds {MAX_TREE_EVIDENCE_BYTES} bytes"
                ),
            });
        }
        self.bytes = total;
        Ok(())
    }
}

pub(super) enum TreeWork {
    Enter { prefix: String, tree: String },
    Exit(String),
}

pub(super) fn flatten_tree<B: VcsBackend>(
    backend: &B,
    root: &str,
    budget: &mut TreeTraversalBudget,
    retained_bytes: usize,
) -> Result<BTreeMap<String, TreeEntry>, VerifyError> {
    let mut entries = BTreeMap::new();
    let mut pending = Vec::new();
    pending.try_reserve(1).map_err(|error| {
        super::repeated::allocation_error(&format!("tree traversal stack: {error}"))
    })?;
    pending.push(TreeWork::Enter {
        prefix: String::new(),
        tree: root.to_owned(),
    });
    let mut ancestors = HashSet::new();
    while let Some(work) = pending.pop() {
        let (prefix, tree) = match work {
            TreeWork::Enter { prefix, tree } => (prefix, tree),
            TreeWork::Exit(tree) => {
                ancestors.remove(&tree);
                continue;
            }
        };
        budget.ensure_available(retained_bytes)?;
        ancestors.try_reserve(1).map_err(|error| {
            super::repeated::allocation_error(&format!("tree ancestor set: {error}"))
        })?;
        if !ancestors.insert(tree.clone()) {
            return Err(VerifyError::InvalidTree {
                tree,
                message: "tree graph contains a cycle along one path".to_owned(),
            });
        }
        let children = backend
            .read_tree_bounded(&tree, MAX_TREE_OBJECT_BYTES)
            .map_err(VerifyError::Backend)?;
        pending.try_reserve(1).map_err(|error| {
            super::repeated::allocation_error(&format!("tree traversal stack: {error}"))
        })?;
        pending.push(TreeWork::Exit(tree.clone()));
        for (name, entry) in children {
            budget.visit(retained_bytes)?;
            let child_bytes = name
                .len()
                .checked_add(entry.oid.len())
                .and_then(|bytes| bytes.checked_add(TREE_EVIDENCE_OVERHEAD))
                .ok_or_else(|| {
                    super::repeated::allocation_error("tree entry accounting overflowed")
                })?;
            budget.retain(child_bytes, retained_bytes, "tree evidence")?;
            if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                return Err(VerifyError::InvalidTree {
                    tree: tree.clone(),
                    message: format!("tree entry name {name} is not an immediate name"),
                });
            }
            let path = join_tree_path(&prefix, &name, &tree)?;
            budget.retain(
                path.len()
                    .checked_add(TREE_EVIDENCE_OVERHEAD)
                    .ok_or_else(|| {
                        super::repeated::allocation_error("tree path accounting overflowed")
                    })?,
                retained_bytes,
                "tree paths",
            )?;
            if super::support::is_tree_mode(entry.mode) {
                pending.try_reserve(1).map_err(|error| {
                    super::repeated::allocation_error(&format!("tree traversal stack: {error}"))
                })?;
                pending.push(TreeWork::Enter {
                    prefix: path,
                    tree: entry.oid,
                });
            } else if entries.insert(path.clone(), entry).is_some() {
                return Err(VerifyError::InvalidTree {
                    tree: tree.clone(),
                    message: format!("tree contains duplicate path {path}"),
                });
            }
        }
    }
    Ok(entries)
}

pub(super) fn join_tree_path(prefix: &str, name: &str, tree: &str) -> Result<String, VerifyError> {
    let separator = usize::from(!prefix.is_empty());
    let capacity = prefix
        .len()
        .checked_add(separator)
        .and_then(|length| length.checked_add(name.len()))
        .ok_or_else(|| VerifyError::InvalidTree {
            tree: tree.to_owned(),
            message: "tree entry path length overflowed usize".to_owned(),
        })?;
    let mut path = String::new();
    path.try_reserve(capacity)
        .map_err(|error| super::repeated::allocation_error(&format!("tree entry path: {error}")))?;
    path.push_str(prefix);
    if !prefix.is_empty() {
        path.push('/');
    }
    path.push_str(name);
    Ok(path)
}

pub(super) fn tree_changes(
    before: &BTreeMap<String, TreeEntry>,
    after: &BTreeMap<String, TreeEntry>,
    budget: &mut TreeTraversalBudget,
    retained_bytes: usize,
) -> Result<Vec<ChangedEntry>, VerifyError> {
    let mut before = before.iter().peekable();
    let mut after = after.iter().peekable();
    let mut changes = Vec::new();
    loop {
        let next = match (before.peek(), after.peek()) {
            (None, None) => break,
            (Some((path, entry)), None) => (path.as_str(), Some(*entry), None),
            (None, Some((path, entry))) => (path.as_str(), None, Some(*entry)),
            (Some((before_path, before_entry)), Some((after_path, after_entry))) => {
                match before_path.cmp(after_path) {
                    std::cmp::Ordering::Less => (before_path.as_str(), Some(*before_entry), None),
                    std::cmp::Ordering::Greater => (after_path.as_str(), None, Some(*after_entry)),
                    std::cmp::Ordering::Equal => (
                        before_path.as_str(),
                        Some(*before_entry),
                        Some(*after_entry),
                    ),
                }
            }
        };
        match (before.peek(), after.peek()) {
            (Some((before_path, _)), Some((after_path, _))) if before_path == after_path => {
                before.next();
                after.next();
            }
            (Some((before_path, _)), _) if before_path.as_str() == next.0 => {
                before.next();
            }
            (_, Some((after_path, _))) if after_path.as_str() == next.0 => {
                after.next();
            }
            _ => {
                return Err(super::repeated::allocation_error(
                    "tree change merge lost its cursor",
                ));
            }
        }
        if next.1 != next.2 {
            append_tree_change(&mut changes, budget, retained_bytes, next.0, next.1, next.2)?;
        }
    }
    Ok(changes)
}

pub(super) fn append_tree_change(
    changes: &mut Vec<ChangedEntry>,
    budget: &mut TreeTraversalBudget,
    retained_bytes: usize,
    path: &str,
    before: Option<&TreeEntry>,
    after: Option<&TreeEntry>,
) -> Result<(), VerifyError> {
    let mut bytes = path
        .len()
        .checked_add(TREE_EVIDENCE_OVERHEAD)
        .ok_or_else(|| {
            super::repeated::allocation_error("tree change path accounting overflowed")
        })?;
    for entry in [before, after].into_iter().flatten() {
        bytes = bytes
            .checked_add(entry.oid.len())
            .and_then(|bytes| bytes.checked_add(TREE_EVIDENCE_OVERHEAD))
            .ok_or_else(|| {
                super::repeated::allocation_error("tree change accounting overflowed")
            })?;
    }
    budget.retain(bytes, retained_bytes, "tree changes")?;
    changes
        .try_reserve(1)
        .map_err(|error| super::repeated::allocation_error(&format!("tree changes: {error}")))?;
    changes.push(ChangedEntry {
        path: path.to_owned(),
        before: before.cloned(),
        after: after.cloned(),
    });
    Ok(())
}

pub(super) fn append_unknown_output_findings(
    findings: &mut Vec<Finding>,
    source_paths: &BTreeSet<String>,
    per_commit_changes: &[Vec<ChangedEntry>],
    retained: &mut RetainedEvidenceBudget,
) -> Result<(), VerifyError> {
    let mut unknown = BTreeSet::new();
    for changes in per_commit_changes {
        for change in changes {
            if !source_paths.contains(&change.path) {
                if unknown.contains(&change.path) {
                    continue;
                }
                retained.retain(
                    change
                        .path
                        .len()
                        .checked_add(TREE_EVIDENCE_OVERHEAD)
                        .ok_or_else(|| {
                            super::repeated::allocation_error("unknown path accounting overflowed")
                        })?,
                    "unknown verification paths",
                )?;
                unknown.insert(change.path.clone());
            }
        }
    }
    for path in unknown {
        findings.try_reserve(1).map_err(|error| {
            super::repeated::allocation_error(&format!("unknown path findings: {error}"))
        })?;
        findings.push(super::support::finding(
            "coverage.unknown",
            Severity::Error,
            Some(path.clone()),
            None,
            format!("output history changes path {path} absent from net base..against diff"),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(super) struct CommitPathChange {
    pub(super) commit: usize,
    pub(super) before: Option<TreeEntry>,
    pub(super) after: Option<TreeEntry>,
}

pub(super) fn audit_coverage<B: VcsBackend>(
    backend: &B,
    source_changes: &BTreeMap<String, ChangedEntry>,
    output_changes: &BTreeMap<String, Vec<CommitPathChange>>,
    findings: &mut Vec<Finding>,
) -> Result<(), VerifyError> {
    for (path, source) in source_changes {
        let Some(changes) = output_changes.get(path) else {
            findings.push(super::support::finding(
                "coverage.missing",
                Severity::Error,
                Some(path.clone()),
                None,
                format!("net-changed path {path} is absent from the output history"),
            ));
            continue;
        };
        if changes.len() == 1 {
            let Some(change) = changes.first() else {
                findings.push(super::support::finding(
                    "coverage.missing",
                    Severity::Error,
                    Some(path.clone()),
                    None,
                    format!("net-changed path {path} has an empty output transition"),
                ));
                continue;
            };
            if change.before != source.before || change.after != source.after {
                findings.push(super::support::finding(
                    "coverage.missing",
                    Severity::Error,
                    Some(path.clone()),
                    Some(change.commit),
                    format!(
                        "sole transition for {path} does not reproduce the complete net tree entry"
                    ),
                ));
            }
            continue;
        }

        if !is_regular_transition(source)
            || changes
                .iter()
                .any(|change| !is_regular_same_mode_transition(change))
        {
            findings.push(super::support::finding(
                "coverage.duplicate",
                Severity::Error,
                Some(path.clone()),
                None,
                format!(
                    "path {path} is touched {} times; binary, symlink, gitlink, or mode transitions require one whole-entry transition",
                    changes.len()
                ),
            ));
            continue;
        }

        let base_bytes = read_entry_bytes(
            backend,
            source.before.as_ref(),
            MAX_REPEATED_TEXT_BLOB_BYTES,
        )?;
        let target_bytes =
            read_entry_bytes(backend, source.after.as_ref(), MAX_REPEATED_TEXT_BLOB_BYTES)?;
        // A hunk subset can add target content before removing base content.
        // Bound intermediate reads by both endpoints, not either one alone.
        let intermediate_limit = base_bytes
            .len()
            .checked_add(target_bytes.len())
            .ok_or_else(|| {
                super::repeated::allocation_error("combined endpoint blob length overflow")
            })?;
        let audit = super::repeated::audit_repeated_text(
            backend,
            &base_bytes,
            &target_bytes,
            changes,
            intermediate_limit,
        )?;
        if audit.overlap {
            findings.push(super::support::finding(
                "coverage.duplicate",
                Severity::Error,
                Some(path.clone()),
                audit.commit,
                format!(
                    "repeated path {path} has overlapping logical text hunks at stable base positions"
                ),
            ));
        }
    }
    Ok(())
}

pub(super) fn is_regular_transition(change: &ChangedEntry) -> bool {
    let (Some(before), Some(after)) = (change.before.as_ref(), change.after.as_ref()) else {
        return false;
    };
    super::support::is_regular_mode(before.mode)
        && super::support::is_regular_mode(after.mode)
        && before.mode == after.mode
}

pub(super) fn is_regular_same_mode_transition(change: &CommitPathChange) -> bool {
    let (Some(before), Some(after)) = (change.before.as_ref(), change.after.as_ref()) else {
        return false;
    };
    super::support::is_regular_mode(before.mode) && before.mode == after.mode
}

pub(super) fn read_entry_bytes<B: VcsBackend>(
    backend: &B,
    entry: Option<&TreeEntry>,
    limit: usize,
) -> Result<Vec<u8>, VerifyError> {
    let Some(entry) = entry else {
        return Ok(Vec::new());
    };
    backend
        .read_blob_bounded(&entry.oid, limit)
        .map_err(VerifyError::Backend)
}

pub(super) fn commit_changes<B: VcsBackend>(
    backend: &B,
    record: &gitmonger_vcs::CommitRecord,
    retained_bytes: usize,
) -> Result<Vec<ChangedEntry>, VerifyError> {
    let parent = record
        .parents
        .first()
        .ok_or_else(|| VerifyError::NonLinearRange {
            range: record.oid.clone(),
            message: "range commit has no parent".to_owned(),
        })?;
    let parent_record = backend.read_commit(parent).map_err(VerifyError::Backend)?;
    if parent_record.tree == record.tree {
        return Ok(Vec::new());
    }
    let parent_tree = parent_record.tree.clone();
    drop(parent_record);
    let mut budget = TreeTraversalBudget::default();
    let before = flatten_tree(backend, &parent_tree, &mut budget, retained_bytes)?;
    let after = flatten_tree(backend, &record.tree, &mut budget, retained_bytes)?;
    tree_changes(&before, &after, &mut budget, retained_bytes)
}
