//! Tree lookup and bounded reads, path normalization and hunk-edit
//! validation.

use std::collections::{BTreeSet, TryReserveError};
use std::ops::Bound;

use crate::inspect::{TreeDiffBounds, TreeEntry};
use crate::limits::TREE_DIFF_BOUNDS;

use super::support::resource_error;
use super::{BackendError, HunkEdit, Writer};

#[derive(Clone, Copy)]
pub(super) struct EntryInfo {
    pub(super) oid: gix::ObjectId,
    pub(super) mode: gix::objs::tree::EntryMode,
}

pub(super) struct TreeChange {
    pub(super) path: String,
    pub(super) target_entry: Option<EntryInfo>,
}

impl Writer {
    /// Resolve an exact tree object id from its header, without loading the
    /// tree.
    pub(super) fn tree_id(&self, tree: &str) -> Result<gix::ObjectId, BackendError> {
        let oid = Self::object_id(tree)?;
        let header = self
            .repo
            .find_header(oid)
            .map_err(|source| BackendError::InvalidObject {
                oid: tree.to_owned(),
                message: format!("tree `{tree}` could not be read: {source}"),
            })?;
        if header.kind() != gix::objs::Kind::Tree {
            return Err(BackendError::InvalidObject {
                oid: tree.to_owned(),
                message: format!("object `{tree}` is {}, expected tree", header.kind()),
            });
        }
        Ok(oid)
    }

    /// Load the tree `id`, named `role` in errors (`base tree`, `subtree`),
    /// only after its header shows a tree within the per-tree bound of
    /// [`TREE_DIFF_BOUNDS`], so a caller-named tree cannot force an unbounded
    /// load.
    pub(super) fn bounded_tree(
        &self,
        id: gix::ObjectId,
        role: &str,
    ) -> Result<gix::Tree<'_>, BackendError> {
        let header = self
            .repo
            .find_header(id)
            .map_err(|source| BackendError::Repository {
                code: "repo.tree".to_owned(),
                message: format!("could not read {role} header `{id}`: {source}"),
            })?;
        if header.kind() != gix::objs::Kind::Tree {
            return Err(BackendError::Repository {
                code: "repo.tree".to_owned(),
                message: format!("{role} `{id}` is {}, expected tree", header.kind()),
            });
        }
        let limit = TREE_DIFF_BOUNDS.object_bytes;
        if header.size() > limit {
            return Err(resource_error(format!(
                "{role} `{id}` has {} bytes; limit is {limit} bytes",
                header.size()
            )));
        }
        self.repo
            .find_tree(id)
            .map_err(|source| BackendError::Repository {
                code: "repo.tree".to_owned(),
                message: format!("could not read {role} `{id}`: {source}"),
            })
    }

    /// Refuse caller paths, and hunk-edit paths, beyond the replay bounds
    /// before any is validated or copied: more than [`TREE_DIFF_BOUNDS`]'
    /// entry visits, or more than its path-text bytes in total. Both equal
    /// core's per-plan assignment and assignment path-text caps, so a unit
    /// core accepts always fits.
    pub(super) fn ensure_path_budget<'a>(
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), BackendError> {
        let mut count = 0_usize;
        let mut bytes = 0_usize;
        for path in paths {
            count = count
                .checked_add(1)
                .filter(|count| *count <= TREE_DIFF_BOUNDS.visits)
                .ok_or_else(|| {
                    resource_error(format!(
                        "replay names more than {} paths",
                        TREE_DIFF_BOUNDS.visits
                    ))
                })?;
            bytes = bytes
                .checked_add(path.len())
                .filter(|bytes| *bytes <= TREE_DIFF_BOUNDS.path_bytes)
                .ok_or_else(|| {
                    resource_error(format!(
                        "replay paths exceed {} bytes of path text",
                        TREE_DIFF_BOUNDS.path_bytes
                    ))
                })?;
        }
        Ok(())
    }
}

impl Writer {
    /// Read immediate tree entries only when the tree object is within
    /// `limit` bytes. The object header is inspected before decoding, so an
    /// oversized or malformed tree cannot force a large decode first.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when the object id is invalid, the object
    /// is not a tree, its size exceeds `limit`, or the tree cannot be read.
    pub fn read_tree_bounded(
        &self,
        tree: &str,
        limit: usize,
    ) -> Result<Vec<(String, TreeEntry)>, BackendError> {
        let tree_id = Self::object_id(tree)?;
        let header =
            self.repo
                .find_header(tree_id)
                .map_err(|source| BackendError::InvalidObject {
                    oid: tree.to_owned(),
                    message: format!("could not read tree header `{tree}`: {source}"),
                })?;
        if header.kind() != gix::objs::Kind::Tree {
            return Err(BackendError::InvalidObject {
                oid: tree.to_owned(),
                message: format!("object `{tree}` is {}, expected tree", header.kind()),
            });
        }
        let size = usize::try_from(header.size()).map_err(|_| {
            BackendError::new(
                "repo.resources",
                format!("tree `{tree}` exceeds addressable memory"),
            )
        })?;
        if size > limit {
            return Err(BackendError::new(
                "repo.resources",
                format!("tree `{tree}` has {size} bytes; limit is {limit} bytes"),
            ));
        }
        let tree_name = tree.to_owned();
        let tree = self
            .repo
            .find_tree(tree_id)
            .map_err(|source| BackendError::InvalidObject {
                oid: tree_name.clone(),
                message: format!("could not read tree `{tree_name}`: {source}"),
            })?;
        let decoded = tree
            .decode()
            .map_err(|source| BackendError::InvalidObject {
                oid: tree_name.clone(),
                message: format!("could not decode tree `{tree_name}`: {source}"),
            })?;
        let mut entries = Vec::new();
        entries
            .try_reserve(decoded.entries.len())
            .map_err(|error| {
                BackendError::new(
                    "repo.resources",
                    format!("could not reserve tree `{tree_name}` entries: {error}"),
                )
            })?;
        for entry in decoded.entries {
            let name =
                std::str::from_utf8(entry.filename).map_err(|source| BackendError::Repository {
                    code: "repo.non_utf8_path".to_owned(),
                    message: format!("tree `{tree_name}` contains a non-UTF-8 path: {source}"),
                })?;
            let mut owned_name = String::new();
            owned_name.try_reserve(name.len()).map_err(|error| {
                BackendError::new(
                    "repo.resources",
                    format!("could not reserve tree `{tree_name}` path: {error}"),
                )
            })?;
            owned_name.push_str(name);
            let oid = entry.oid.to_string();
            entries.push((
                owned_name,
                TreeEntry {
                    oid,
                    mode: u32::from(entry.mode.value()),
                },
            ));
        }
        Ok(entries)
    }
}

impl Writer {
    /// Look up the entry at `path` below `root`, one `/`-separated component
    /// at a time. Each intermediate tree is loaded through
    /// [`Self::bounded_tree`]; an intermediate entry that is not a tree ends
    /// the lookup without loading its object.
    fn lookup_entry(
        &self,
        root: &gix::Tree<'_>,
        path: &str,
    ) -> Result<Option<EntryInfo>, BackendError> {
        let mut components = path.split('/').peekable();
        let mut subtree = None;
        while let Some(component) = components.next() {
            let tree = subtree.as_ref().unwrap_or(root);
            let Some(entry) = tree.find_entry(component.as_bytes()) else {
                return Ok(None);
            };
            let info = EntryInfo {
                oid: entry.object_id(),
                mode: entry.mode(),
            };
            if components.peek().is_none() {
                return Ok(Some(info));
            }
            if !info.mode.is_tree() {
                return Ok(None);
            }
            subtree = Some(self.bounded_tree(info.oid, "subtree")?);
        }
        Ok(None)
    }

    fn collect_leaves(
        &self,
        tree_id: gix::ObjectId,
        prefix: &str,
        output: &mut Vec<String>,
    ) -> Result<(), BackendError> {
        self.collect_leaves_bounded(tree_id, prefix, output, TREE_DIFF_BOUNDS)
    }

    /// Append the leaf paths below `tree_id` to `output`, depth first.
    ///
    /// `bounds` limits one tree object, all tree objects read, the entries
    /// visited and the path text built. Every leaf and pending subtree is a
    /// visited entry whose path counts as path text, so the output and the
    /// traversal stack are bounded too; both grow by fallible reservation.
    pub(super) fn collect_leaves_bounded(
        &self,
        tree_id: gix::ObjectId,
        prefix: &str,
        output: &mut Vec<String>,
        bounds: TreeDiffBounds,
    ) -> Result<(), BackendError> {
        let exceeded = |what: String| resource_error(format!("leaves below `{prefix}` {what}"));
        let reserve_error = |error: TryReserveError| exceeded(format!("cannot be held: {error}"));
        let mut tree_bytes = 0_u64;
        let mut visits = 0_usize;
        let mut path_bytes = prefix.len();
        if path_bytes > bounds.path_bytes {
            return Err(exceeded(format!(
                "exceed {} bytes of path text",
                bounds.path_bytes
            )));
        }
        let mut root = String::new();
        root.try_reserve_exact(prefix.len())
            .map_err(reserve_error)?;
        root.push_str(prefix);
        let mut pending = Vec::new();
        pending.try_reserve(1).map_err(reserve_error)?;
        pending.push((tree_id, root));
        while let Some((current_id, current_prefix)) = pending.pop() {
            let header =
                self.repo
                    .find_header(current_id)
                    .map_err(|source| BackendError::Repository {
                        code: "repo.tree".to_owned(),
                        message: format!("could not read tree header `{current_id}`: {source}"),
                    })?;
            if header.kind() != gix::objs::Kind::Tree {
                return Err(BackendError::Repository {
                    code: "repo.tree".to_owned(),
                    message: format!("object `{current_id}` is {}, expected tree", header.kind()),
                });
            }
            if header.size() > bounds.object_bytes {
                return Err(exceeded(format!(
                    "include tree `{current_id}` with {} bytes; limit is {} bytes",
                    header.size(),
                    bounds.object_bytes
                )));
            }
            tree_bytes = tree_bytes
                .checked_add(header.size())
                .filter(|bytes| *bytes <= bounds.total_bytes)
                .ok_or_else(|| {
                    exceeded(format!(
                        "exceed {} bytes of tree objects",
                        bounds.total_bytes
                    ))
                })?;
            let tree =
                self.repo
                    .find_tree(current_id)
                    .map_err(|source| BackendError::Repository {
                        code: "repo.tree".to_owned(),
                        message: format!("could not read tree `{current_id}`: {source}"),
                    })?;
            let decoded = tree.decode().map_err(|source| BackendError::Repository {
                code: "repo.tree".to_owned(),
                message: format!("could not decode tree `{current_id}`: {source}"),
            })?;
            for entry in decoded.entries.into_iter().rev() {
                visits = visits
                    .checked_add(1)
                    .filter(|visits| *visits <= bounds.visits)
                    .ok_or_else(|| exceeded(format!("exceed {} tree entries", bounds.visits)))?;
                let name = std::str::from_utf8(entry.filename).map_err(|source| {
                    BackendError::Repository {
                        code: "repo.non_utf8_path".to_owned(),
                        message: format!("tree `{current_id}` contains a non-UTF-8 path: {source}"),
                    }
                })?;
                let path_text =
                    || exceeded(format!("exceed {} bytes of path text", bounds.path_bytes));
                let length = current_prefix
                    .len()
                    .checked_add(usize::from(!current_prefix.is_empty()))
                    .and_then(|length| length.checked_add(name.len()))
                    .ok_or_else(path_text)?;
                path_bytes = path_bytes
                    .checked_add(length)
                    .filter(|bytes| *bytes <= bounds.path_bytes)
                    .ok_or_else(path_text)?;
                let mut path = String::new();
                path.try_reserve_exact(length).map_err(reserve_error)?;
                if !current_prefix.is_empty() {
                    path.push_str(&current_prefix);
                    path.push('/');
                }
                path.push_str(name);
                if entry.mode.is_tree() {
                    pending.try_reserve(1).map_err(reserve_error)?;
                    pending.push((entry.oid.into(), path));
                } else {
                    output.try_reserve(1).map_err(reserve_error)?;
                    output.push(path);
                }
            }
        }
        Ok(())
    }

    /// Check the trees an edit wrote below `root` against
    /// [`TREE_DIFF_BOUNDS`], so a replay tree that gitmonger's readers would
    /// refuse is never returned.
    pub(super) fn ensure_written_trees<'a>(
        &self,
        root: gix::ObjectId,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), BackendError> {
        self.ensure_written_trees_bounded(root, paths, TREE_DIFF_BOUNDS)
    }

    /// Check `root` and each tree below it that holds a changed path, the
    /// trees an edit of `paths` wrote, against `bounds`: each tree within its
    /// object bytes, and together within its total bytes and entry visits.
    /// Trees beside the changed paths are not read.
    pub(super) fn ensure_written_trees_bounded<'a>(
        &self,
        root: gix::ObjectId,
        paths: impl IntoIterator<Item = &'a str>,
        bounds: TreeDiffBounds,
    ) -> Result<(), BackendError> {
        let reserve_error = |error: TryReserveError| {
            resource_error(format!("written trees cannot be checked: {error}"))
        };
        // Directories holding a changed path; the caller's path budget bounds them.
        let mut directories = BTreeSet::new();
        for path in paths {
            for (index, _) in path.match_indices('/') {
                if let Some(directory) = path.get(..index) {
                    directories.insert(directory.as_bytes());
                }
            }
        }
        let mut tree_bytes = 0_u64;
        let mut visits = 0_usize;
        let mut child = Vec::new();
        let mut pending = Vec::new();
        pending.try_reserve(1).map_err(reserve_error)?;
        pending.push((root, Vec::new()));
        while let Some((current_id, prefix)) = pending.pop() {
            let header =
                self.repo
                    .find_header(current_id)
                    .map_err(|source| BackendError::Repository {
                        code: "repo.tree".to_owned(),
                        message: format!("could not read tree header `{current_id}`: {source}"),
                    })?;
            if header.kind() != gix::objs::Kind::Tree {
                return Err(BackendError::Repository {
                    code: "repo.tree".to_owned(),
                    message: format!("object `{current_id}` is {}, expected tree", header.kind()),
                });
            }
            if header.size() > bounds.object_bytes {
                let name = if prefix.is_empty() {
                    "root tree".to_owned()
                } else {
                    format!("tree `{}`", String::from_utf8_lossy(&prefix))
                };
                return Err(resource_error(format!(
                    "written {name} has {} bytes; limit is {} bytes",
                    header.size(),
                    bounds.object_bytes
                )));
            }
            tree_bytes = tree_bytes
                .checked_add(header.size())
                .filter(|bytes| *bytes <= bounds.total_bytes)
                .ok_or_else(|| {
                    resource_error(format!(
                        "written trees exceed {} bytes of tree objects",
                        bounds.total_bytes
                    ))
                })?;
            let tree =
                self.repo
                    .find_tree(current_id)
                    .map_err(|source| BackendError::Repository {
                        code: "repo.tree".to_owned(),
                        message: format!("could not read tree `{current_id}`: {source}"),
                    })?;
            let decoded = tree.decode().map_err(|source| BackendError::Repository {
                code: "repo.tree".to_owned(),
                message: format!("could not decode tree `{current_id}`: {source}"),
            })?;
            for entry in decoded.entries {
                visits = visits
                    .checked_add(1)
                    .filter(|visits| *visits <= bounds.visits)
                    .ok_or_else(|| {
                        resource_error(format!(
                            "written trees exceed {} tree entries",
                            bounds.visits
                        ))
                    })?;
                if !entry.mode.is_tree() {
                    continue;
                }
                child.clear();
                let separator = usize::from(!prefix.is_empty());
                let length = prefix
                    .len()
                    .checked_add(separator)
                    .and_then(|length| length.checked_add(entry.filename.len()))
                    .ok_or_else(|| resource_error("written tree path overflows"))?;
                child.try_reserve(length).map_err(reserve_error)?;
                child.extend_from_slice(&prefix);
                if separator == 1 {
                    child.push(b'/');
                }
                child.extend_from_slice(entry.filename);
                if directories.contains(child.as_slice()) {
                    let mut path = Vec::new();
                    path.try_reserve_exact(child.len()).map_err(reserve_error)?;
                    path.extend_from_slice(&child);
                    pending.try_reserve(1).map_err(reserve_error)?;
                    pending.push((entry.oid.into(), path));
                }
            }
        }
        Ok(())
    }

    pub(super) fn normalized_paths(paths: &[String]) -> Result<BTreeSet<String>, BackendError> {
        let mut normalized = BTreeSet::new();
        for path in paths {
            Self::validate_path(path)?;
            normalized.insert(path.clone());
        }
        Ok(normalized)
    }

    pub(super) fn normalized_paths_strict(
        paths: &[String],
    ) -> Result<BTreeSet<String>, BackendError> {
        let mut normalized = BTreeSet::new();
        for path in paths {
            Self::validate_path(path)?;
            if !normalized.insert(path.clone()) {
                return Err(Self::path_conflict(
                    path,
                    format!("duplicate repository path `{path}`"),
                ));
            }
        }
        Ok(normalized)
    }

    fn validate_path(path: &str) -> Result<(), BackendError> {
        if path.is_empty() || path.starts_with('/') || path.ends_with('/') || path.contains("//") {
            return Err(Self::path_conflict(
                path,
                format!("invalid repository path `{path}`"),
            ));
        }
        if path
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
        {
            return Err(Self::path_conflict(
                path,
                format!("invalid repository path `{path}`"),
            ));
        }
        Ok(())
    }

    pub(super) fn path_conflict(path: &str, message: impl Into<String>) -> BackendError {
        BackendError::PathConflict {
            path: path.to_owned(),
            message: message.into(),
        }
    }

    fn ancestors(path: &str) -> impl Iterator<Item = &str> {
        path.match_indices('/').map(|(index, _)| &path[..index])
    }

    /// Whether one path equals or contains the other; the scan-free
    /// [`Self::overlaps_any`] is checked against this definition.
    #[cfg(test)]
    pub(super) fn paths_overlap(left: &str, right: &str) -> bool {
        left == right
            || left
                .strip_prefix(right)
                .is_some_and(|suffix| suffix.starts_with('/'))
            || right
                .strip_prefix(left)
                .is_some_and(|suffix| suffix.starts_with('/'))
    }

    /// Whether `path` equals, lies inside or contains any member of `paths`,
    /// without a scan: each ancestor of `path` is looked up directly, and
    /// every descendant sorts in the contiguous range that starts at `path/`.
    pub(super) fn overlaps_any(paths: &BTreeSet<String>, path: &str) -> bool {
        if paths.contains(path) {
            return true;
        }
        if path
            .match_indices('/')
            .filter_map(|(index, _)| path.get(..index))
            .any(|ancestor| paths.contains(ancestor))
        {
            return true;
        }
        let children = format!("{path}/");
        paths
            .range::<str, _>((Bound::Included(children.as_str()), Bound::Unbounded))
            .next()
            .is_some_and(|next| next.starts_with(&children))
    }

    pub(super) fn hunk_kind(
        path: &str,
        mode: u32,
    ) -> Result<gix::objs::tree::EntryKind, BackendError> {
        match mode {
            0o100_644 => Ok(gix::objs::tree::EntryKind::Blob),
            0o100_755 => Ok(gix::objs::tree::EntryKind::BlobExecutable),
            _ => Err(Self::path_conflict(
                path,
                format!("hunk path `{path}` has unsupported regular-file mode {mode:o}"),
            )),
        }
    }

    pub(super) fn validate_hunk_edits(
        &self,
        base: &gix::Tree<'_>,
        target: &gix::Tree<'_>,
        full_paths: &BTreeSet<String>,
        hunks: &[HunkEdit],
    ) -> Result<Vec<usize>, BackendError> {
        let mut hunk_paths = BTreeSet::<String>::new();
        for hunk in hunks {
            Self::validate_path(&hunk.path)?;
            if Self::overlaps_any(&hunk_paths, &hunk.path) {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` overlaps another hunk edit", hunk.path),
                ));
            }
            hunk_paths.insert(hunk.path.clone());
            let _ = Self::hunk_kind(&hunk.path, hunk.mode)?;
            if Self::overlaps_any(full_paths, &hunk.path) {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` overlaps a whole-path edit", hunk.path),
                ));
            }
            let base_entry = self.lookup_entry(base, &hunk.path)?;
            let target_entry = self.lookup_entry(target, &hunk.path)?;
            if base_entry.is_none() && target_entry.is_none() {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` is absent from both trees", hunk.path),
                ));
            }
            if base_entry.is_some_and(|entry| entry.mode.is_tree())
                || target_entry.is_some_and(|entry| entry.mode.is_tree())
            {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` would replace a directory", hunk.path),
                ));
            }
            for ancestor in Self::ancestors(&hunk.path) {
                if self
                    .lookup_entry(base, ancestor)?
                    .is_some_and(|entry| !entry.mode.is_tree())
                    || self
                        .lookup_entry(target, ancestor)?
                        .is_some_and(|entry| !entry.mode.is_tree())
                {
                    return Err(Self::path_conflict(
                        &hunk.path,
                        format!("hunk path `{}` crosses a blob ancestor", hunk.path),
                    ));
                }
            }
            if hunk.bytes.is_some()
                && (base_entry.is_some_and(|entry| !entry.mode.is_blob())
                    || target_entry.is_some_and(|entry| !entry.mode.is_blob()))
            {
                return Err(Self::path_conflict(
                    &hunk.path,
                    format!("hunk path `{}` is not a regular file", hunk.path),
                ));
            }
        }
        let mut order = (0..hunks.len()).collect::<Vec<_>>();
        order.sort_unstable_by(|left, right| hunks[*left].path.cmp(&hunks[*right].path));
        Ok(order)
    }

    pub(super) fn validate_tree_changes(
        &self,
        base: &gix::Tree<'_>,
        target: &gix::Tree<'_>,
        paths: &BTreeSet<String>,
    ) -> Result<Vec<TreeChange>, BackendError> {
        let mut changes = Vec::new();
        for path in paths {
            let base_entry = self.lookup_entry(base, path)?;
            let target_entry = self.lookup_entry(target, path)?;
            for ancestor in Self::ancestors(path) {
                if let Some(entry) = self.lookup_entry(target, ancestor)?
                    && !entry.mode.is_tree()
                    && !(target_entry.is_none() && paths.contains(ancestor))
                {
                    return Err(Self::path_conflict(
                        path,
                        format!("target file `{ancestor}` would be clobbered by child `{path}`"),
                    ));
                }
                if let Some(entry) = self.lookup_entry(base, ancestor)?
                    && !entry.mode.is_tree()
                    && !paths.contains(ancestor)
                {
                    return Err(Self::path_conflict(
                        path,
                        format!("base file `{ancestor}` would be clobbered by child `{path}`"),
                    ));
                }
            }
            let target_leaf = target_entry.filter(|entry| !entry.mode.is_tree());
            if target_entry.is_some_and(|entry| entry.mode.is_tree())
                && base_entry.is_some_and(|entry| entry.mode.is_tree())
            {
                return Err(Self::path_conflict(
                    path,
                    format!("`{path}` names a directory in both trees"),
                ));
            }
            if let Some(base_entry) = base_entry
                .filter(|entry| entry.mode.is_tree())
                .filter(|_| target_leaf.is_some() || target_entry.is_none())
            {
                let mut leaves = Vec::new();
                self.collect_leaves(base_entry.oid, path, &mut leaves)?;
                if let Some(unassigned) = leaves.iter().find(|leaf| !paths.contains(*leaf)) {
                    return Err(Self::path_conflict(
                        path,
                        format!("replacing `{path}` would lose unassigned leaf `{unassigned}`"),
                    ));
                }
            }
            if let Some(target_entry) = target_entry
                .filter(|entry| entry.mode.is_tree())
                .filter(|_| base_entry.is_some_and(|entry| !entry.mode.is_tree()))
            {
                let mut leaves = Vec::new();
                self.collect_leaves(target_entry.oid, path, &mut leaves)?;
                if let Some(unassigned) = leaves.iter().find(|leaf| !paths.contains(*leaf)) {
                    return Err(Self::path_conflict(
                        path,
                        format!(
                            "replacing `{path}` would omit unassigned target leaf `{unassigned}`"
                        ),
                    ));
                }
            }
            changes.push(TreeChange {
                path: path.clone(),
                target_entry: target_leaf,
            });
        }
        Ok(changes)
    }
}

pub(super) fn path_depth(path: &str) -> usize {
    path.bytes().filter(|byte| *byte == b'/').count()
}
