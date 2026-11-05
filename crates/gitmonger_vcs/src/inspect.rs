//! Read-only inspection of a Git repository.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use gix::bstr::BString;
use thiserror::Error as ThisError;

use crate::limits::{
    MAX_DESCENDANT_COMMITS, MAX_DESCENDANT_OBJECT_BYTES, MAX_INSPECT_OBJECT_BYTES,
    MAX_RANGE_COMMITS, MAX_RANGE_IDENTITY_BYTES, MAX_RANGE_MESSAGE_BYTES,
    MAX_RANGE_MESSAGE_TOTAL_BYTES, MAX_SAMPLED_SUBJECT_BYTES, MAX_SAMPLED_SUBJECTS, MAX_TAG_DEPTH,
    TREE_DIFF_BOUNDS,
};
use crate::revision::check_revision_cost;

#[derive(Debug)]
struct TreeChanges {
    entries: Vec<ChangedEntry>,
    renames: Vec<(String, String)>,
}

/// A read-only Git repository backend.
#[derive(Debug)]
pub struct GitBackend {
    repository: gix::Repository,
}

/// A repository snapshot used by planning and checking.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Snapshot {
    /// The object id currently pointed to by `HEAD`, if it is born.
    pub head: Option<String>,
    /// The full `refs/heads/` name, or `None` for a detached `HEAD`.
    pub branch: Option<String>,
    /// The resolved target commit object id.
    pub target: String,
    /// The resolved base commit object id.
    pub base: String,
    /// Source commits when the target was supplied as a range.
    pub range: Option<RangeInput>,
    /// Validated single-parent source suffix from target to current HEAD,
    /// oldest first. Absent for a tip target or an unsupported suffix.
    pub descendants: Option<Vec<String>>,
    /// The target commit's tree object id.
    pub target_tree: String,
    /// The base commit's tree object id.
    pub base_tree: String,
    /// The number of parents of the target commit.
    pub parent_count: usize,
    /// The resolved first parent of the target, absent for a root commit.
    pub target_parent: Option<String>,
    /// Whether tracked, indexed, or non-ignored untracked state exists.
    pub dirty: bool,
    /// Path-wise changes from the base tree to the target tree.
    pub changes: Vec<ChangedEntry>,
    /// Rename pairs `(old_path, new_path)` detected in the tree diff.
    pub renames: Vec<(String, String)>,
    /// The newest first-parent commit subjects, bounded to 100 entries.
    pub subjects: Vec<String>,
}

impl Snapshot {
    /// Return the canonical plan target, retaining range input when present.
    #[must_use]
    pub fn plan_target(&self) -> String {
        self.range.as_ref().map_or_else(
            || self.target.clone(),
            |_| format!("{}..{}", self.base, self.target),
        )
    }
}

/// Bounded source history for a range target.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RangeInput {
    /// Commits after the base, ordered from oldest to newest.
    pub commits: Vec<RangeSource>,
    /// The base commit's author identity.
    pub base_author: crate::Signature,
}

/// Authorship and message data from one source range commit.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RangeSource {
    /// Full source commit object id.
    pub oid: String,
    /// Source commit author identity, including its timestamp offset.
    pub author: crate::Signature,
    /// Exact UTF-8 source commit message.
    pub message: String,
}

/// One path-wise change between two trees.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ChangedEntry {
    /// Repository-relative path.
    pub path: String,
    /// Entry in the base tree, if present.
    pub before: Option<TreeEntry>,
    /// Entry in the target tree, if present.
    pub after: Option<TreeEntry>,
}

/// The object id and mode of one tree entry.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TreeEntry {
    /// Blob, tree, gitlink, or symlink object id.
    pub oid: String,
    /// Git tree mode, represented as its numeric octal value.
    pub mode: u32,
}

/// Errors returned by read-only repository inspection.
#[derive(Debug, ThisError)]
pub enum Error {
    /// The supplied path is not a repository that can be opened.
    #[error("{message}")]
    NoRepository {
        /// The path supplied to [`GitBackend::open`].
        path: PathBuf,
        /// Human-readable context from the repository opener.
        message: String,
    },
    /// A revision did not resolve to a commit.
    #[error("{message}")]
    InvalidRevision {
        /// The revision expression that failed.
        revision: String,
        /// Human-readable failure context.
        message: String,
    },
    /// `auto` cannot resolve a parent for a root target commit.
    #[error("{message}")]
    RootTarget {
        /// The resolved root target object id.
        target: String,
        /// Human-readable failure context.
        message: String,
    },
    /// A range expression is malformed, empty, or has an explicit base that
    /// does not match its range base.
    #[error("{message}")]
    InvalidRange {
        /// The range expression that failed validation.
        range: String,
        /// Human-readable failure context.
        message: String,
    },
    /// A range is not a non-empty, single-parent chain.
    #[error("{message}")]
    NonLinearRange {
        /// The range expression that failed validation.
        range: String,
        /// Human-readable failure context.
        message: String,
    },
    /// Legacy range-refusal error retained for source compatibility.
    #[error("{message}")]
    RangeUnsupported {
        /// The range expression that was refused.
        revision: String,
        /// Human-readable failure context.
        message: String,
    },
    /// Git stores paths as bytes, while the v1 plan stores UTF-8 strings.
    #[error("{message}")]
    NonUtf8Path {
        /// The original path bytes.
        path: Vec<u8>,
        /// Human-readable failure context.
        message: String,
    },
    /// `HEAD` could not be read without loss.
    #[error("{message}")]
    Head {
        /// Human-readable failure context.
        message: String,
    },
    /// Working-copy or index status could not be read.
    #[error("{message}")]
    Status {
        /// Human-readable failure context.
        message: String,
    },
    /// The tree diff could not be read.
    #[error("{message}")]
    Diff {
        /// Human-readable failure context.
        message: String,
    },
    /// Inspection exceeded an object or retained-text safety bound.
    #[error("{message}")]
    Resources {
        /// Human-readable failure context.
        message: String,
    },
    /// A commit subject could not be represented as UTF-8.
    #[error("{message}")]
    NonUtf8Subject {
        /// Human-readable failure context.
        message: String,
    },
}

impl Error {
    /// Return the stable machine-readable repository error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Resources { .. } => "repo.resources",
            Self::NoRepository { .. } => "repo.no_repository",
            Self::InvalidRevision { .. } => "repo.invalid_revision",
            Self::RootTarget { .. } => "repo.root_target",
            Self::InvalidRange { .. } => "repo.invalid_range",
            Self::NonLinearRange { .. } => "repo.non_linear_range",
            Self::RangeUnsupported { .. } => "repo.range_unsupported",
            Self::NonUtf8Path { .. } => "repo.non_utf8_path",
            Self::Head { .. } => "repo.head",
            Self::Status { .. } => "repo.status",
            Self::Diff { .. } => "repo.diff",
            Self::NonUtf8Subject { .. } => "repo.non_utf8_subject",
        }
    }

    /// Return the human-readable error message without changing its bytes.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Resources { message }
            | Self::NoRepository { message, .. }
            | Self::InvalidRevision { message, .. }
            | Self::RootTarget { message, .. }
            | Self::InvalidRange { message, .. }
            | Self::NonLinearRange { message, .. }
            | Self::RangeUnsupported { message, .. }
            | Self::NonUtf8Path { message, .. }
            | Self::Head { message }
            | Self::Status { message }
            | Self::Diff { message }
            | Self::NonUtf8Subject { message } => message,
        }
    }
}

impl GitBackend {
    /// Open `path` for read-only inspection.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoRepository`] when `path` cannot be opened as a Git
    /// repository.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref().to_owned();
        let options = gix::open::Options::default().permissions(gix::open::Permissions::isolated());
        let location = path_string_for_message(&path);
        let repository =
            gix::discover_opts(&path, gix::discover::upwards::Options::default(), options)
                .map_err(|source| Error::NoRepository {
                    message: format!("could not open repository {location}: {source}"),
                    path,
                })?;
        Ok(Self { repository })
    }

    /// Inspect a target commit and its base without writing repository state.
    ///
    /// `base = "auto"` selects the target's first parent. A target in the
    /// strict `base..head` form selects the resolved range base and records
    /// bounded source history in [`Snapshot::range`].
    ///
    /// # Errors
    ///
    /// Returns a typed repository error when a revision, tree, path encoding,
    /// repository state, or range cannot be represented safely.
    pub fn inspect(&self, target: &str, base: &str) -> Result<Snapshot, Error> {
        let (head, branch) = self.head_state()?;
        let parsed_range = parse_range(target)?;
        if base.contains("..") {
            return Err(invalid_range(
                base,
                "explicit base must be one revision, not a range",
            ));
        }

        let target_commit = match parsed_range {
            Some((_, range_head)) => self.resolve_commit(range_head)?,
            None => self.resolve_commit(target)?,
        };
        let target_id = target_commit.id().detach();
        let target_tree = target_commit
            .tree_id()
            .map_err(|source| Error::InvalidRevision {
                message: format!("target revision `{target}` has no readable tree: {source}"),
                revision: target.to_owned(),
            })?;
        let target_tree_id = target_tree.detach();
        let parent_count = target_commit.parent_ids().count();

        let (base_id, range) = if let Some((range_base, _)) = parsed_range {
            let range_base_id = self.resolve_commit_id(range_base)?;
            if base != "auto" {
                let explicit_base = self.resolve_commit_id(base).map_err(|error| {
                    invalid_range(
                        target,
                        format!(
                            "explicit base `{base}` could not be resolved: {}",
                            error.message()
                        ),
                    )
                })?;
                if explicit_base != range_base_id {
                    return Err(invalid_range(
                        target,
                        format!(
                            "explicit base `{base}` resolves to `{explicit_base}`, but the range base resolves to `{range_base_id}`"
                        ),
                    ));
                }
            }
            let range = self.read_range(target, range_base_id, target_id)?;
            (range_base_id, Some(range))
        } else if base == "auto" {
            let base_id = target_commit
                .parent_ids()
                .next()
                .map(gix::Id::detach)
                .ok_or_else(|| Error::RootTarget {
                    message: format!(
                        "target revision `{target}` is a root commit and has no auto base"
                    ),
                    target: target_id.to_string(),
                })?;
            (base_id, None)
        } else {
            (self.resolve_commit_id(base)?, None)
        };
        self.ensure_head_unchanged(head.as_deref(), branch.as_deref())?;

        self.check_object_header(base_id)?;
        let base_commit =
            self.repository
                .find_commit(base_id)
                .map_err(|source| Error::InvalidRevision {
                    message: format!("base revision `{base}` is not a readable commit: {source}"),
                    revision: base.to_owned(),
                })?;
        let base_tree = base_commit
            .tree_id()
            .map_err(|source| Error::InvalidRevision {
                message: format!("base revision `{base}` has no readable tree: {source}"),
                revision: base.to_owned(),
            })?;
        let base_tree_id = base_tree.detach();

        let changes = self.tree_changes(base_tree_id, target_tree_id, TREE_DIFF_BOUNDS)?;
        let subjects = self.subjects(target_id)?;
        let descendants = self.descendant_chain(target_id, head.as_deref())?;
        let dirty = self.is_dirty()?;

        Ok(Snapshot {
            head,
            branch,
            target: target_id.to_string(),
            base: base_id.to_string(),
            range,
            descendants,
            target_tree: target_tree_id.to_string(),
            base_tree: base_tree_id.to_string(),
            parent_count,
            target_parent: target_commit
                .parent_ids()
                .next()
                .map(|parent| parent.to_string()),
            dirty,
            changes: changes.entries,
            renames: changes.renames,
            subjects,
        })
    }

    fn descendant_chain(
        &self,
        target: gix::ObjectId,
        head: Option<&str>,
    ) -> Result<Option<Vec<String>>, Error> {
        let Some(head) = head else { return Ok(None) };
        let mut current = self.resolve_commit_id(head)?;
        if current == target {
            return Ok(None);
        }
        let mut descendants = Vec::new();
        let mut object_bytes = 0_u64;
        while current != target {
            if descendants.len() == MAX_DESCENDANT_COMMITS {
                return Ok(None);
            }
            let header =
                self.repository
                    .find_header(current)
                    .map_err(|source| Error::InvalidRevision {
                        message: format!("cannot inspect descendant header `{current}`: {source}"),
                        revision: current.to_string(),
                    })?;
            object_bytes = object_bytes.saturating_add(header.size());
            if header.size() > MAX_INSPECT_OBJECT_BYTES
                || object_bytes > MAX_DESCENDANT_OBJECT_BYTES
            {
                return Ok(None);
            }
            let commit =
                self.repository
                    .find_commit(current)
                    .map_err(|source| Error::InvalidRevision {
                        message: format!("cannot inspect descendant `{current}`: {source}"),
                        revision: current.to_string(),
                    })?;
            let mut parents = commit.parent_ids();
            let Some(parent) = parents.next() else {
                return Ok(None);
            };
            if parents.next().is_some() {
                return Ok(None);
            }
            descendants
                .try_reserve(1)
                .map_err(|error| Error::InvalidRevision {
                    message: format!("cannot allocate descendant evidence: {error}"),
                    revision: current.to_string(),
                })?;
            descendants.push(current.to_string());
            current = parent.detach();
        }
        descendants.reverse();
        Ok(Some(descendants))
    }

    fn read_range(
        &self,
        range: &str,
        base_id: gix::ObjectId,
        head_id: gix::ObjectId,
    ) -> Result<RangeInput, Error> {
        if base_id == head_id {
            return Err(invalid_range(
                range,
                "range must contain at least one commit",
            ));
        }

        let mut current = head_id;
        let mut seen = std::collections::HashSet::new();
        let mut commits = Vec::new();
        let mut message_bytes = 0_usize;

        loop {
            if current == base_id {
                break;
            }
            seen.try_reserve(1)
                .map_err(|_| invalid_range(range, "cannot allocate range traversal"))?;
            if !seen.insert(current) {
                return Err(nonlinear_range(
                    range,
                    format!("first-parent traversal repeated commit `{current}`"),
                ));
            }
            if commits.len() >= MAX_RANGE_COMMITS {
                return Err(invalid_range(
                    range,
                    format!("range exceeds the {MAX_RANGE_COMMITS}-commit limit"),
                ));
            }

            let (source, parent) = self.read_range_source(range, current, &mut message_bytes)?;
            commits
                .try_reserve(1)
                .map_err(|_| invalid_range(range, "cannot allocate range sources"))?;
            commits.push(source);
            current = parent;
        }

        if commits.is_empty() {
            return Err(invalid_range(
                range,
                "range must contain at least one commit",
            ));
        }
        let base_author = self.commit_author(base_id)?;
        account_range_identity(range, &mut message_bytes, &base_author)?;
        commits.reverse();
        Ok(RangeInput {
            commits,
            base_author,
        })
    }

    fn read_range_source(
        &self,
        range: &str,
        current: gix::ObjectId,
        message_bytes: &mut usize,
    ) -> Result<(RangeSource, gix::ObjectId), Error> {
        self.check_object_header(current)?;
        let commit =
            self.repository
                .find_commit(current)
                .map_err(|source| Error::InvalidRevision {
                    message: format!("could not read range commit `{current}`: {source}"),
                    revision: current.to_string(),
                })?;
        let mut parents = commit.parent_ids();
        let parent = parents.next().map(gix::Id::detach);
        if parents.next().is_some() {
            return Err(nonlinear_range(
                range,
                format!("range commit `{current}` has more than one parent"),
            ));
        }
        let Some(parent) = parent else {
            return Err(nonlinear_range(
                range,
                format!("range commit `{current}` has no parent in the requested chain"),
            ));
        };
        let decoded = commit.decode().map_err(|source| Error::InvalidRevision {
            message: format!("could not decode range commit `{current}`: {source}"),
            revision: current.to_string(),
        })?;
        let source_message: &[u8] = decoded.message.as_ref();
        if source_message.len() > MAX_RANGE_MESSAGE_BYTES {
            return Err(invalid_range(
                range,
                format!(
                    "range commit `{current}` message exceeds the {MAX_RANGE_MESSAGE_BYTES}-byte limit"
                ),
            ));
        }
        *message_bytes = message_bytes
            .checked_add(source_message.len())
            .ok_or_else(|| invalid_range(range, "range message size overflow"))?;
        if *message_bytes > MAX_RANGE_MESSAGE_TOTAL_BYTES {
            return Err(invalid_range(
                range,
                format!(
                    "range messages exceed the {MAX_RANGE_MESSAGE_TOTAL_BYTES}-byte aggregate limit"
                ),
            ));
        }
        let author = signature_from_actor(
            decoded.author().map_err(|source| Error::InvalidRevision {
                message: format!("could not decode author in range commit `{current}`: {source}"),
                revision: current.to_string(),
            })?,
            current,
        )?;
        account_range_identity(range, message_bytes, &author)?;
        let message = std::str::from_utf8(source_message)
            .map_err(|source| Error::InvalidRevision {
                message: format!("range commit `{current}` message is not UTF-8: {source}"),
                revision: current.to_string(),
            })?
            .to_owned();
        Ok((
            RangeSource {
                oid: current.to_string(),
                author,
                message,
            },
            parent,
        ))
    }

    fn commit_author(&self, id: gix::ObjectId) -> Result<crate::Signature, Error> {
        self.check_object_header(id)?;
        let commit = self
            .repository
            .find_commit(id)
            .map_err(|source| Error::InvalidRevision {
                message: format!("could not read range base `{id}`: {source}"),
                revision: id.to_string(),
            })?;
        let decoded = commit.decode().map_err(|source| Error::InvalidRevision {
            message: format!("could not decode range base `{id}`: {source}"),
            revision: id.to_string(),
        })?;
        signature_from_actor(
            decoded.author().map_err(|source| Error::InvalidRevision {
                message: format!("could not decode author in range base `{id}`: {source}"),
                revision: id.to_string(),
            })?,
            id,
        )
    }

    fn resolve_commit(&self, revision: &str) -> Result<gix::Commit<'_>, Error> {
        let id = self.resolve_commit_id(revision)?;
        self.repository
            .find_commit(id)
            .map_err(|source| Error::InvalidRevision {
                message: format!("revision `{revision}` is not a readable commit: {source}"),
                revision: revision.to_owned(),
            })
    }

    /// Revisions such as `HEAD~1`, a branch name or `@{u}` resolve against the
    /// live refs. Re-reading HEAD after every revision resolved proves they saw
    /// the state a snapshot reports, instead of mixing two.
    fn ensure_head_unchanged(&self, head: Option<&str>, branch: Option<&str>) -> Result<(), Error> {
        let (current_head, current_branch) = self.head_state()?;
        if current_head.as_deref() == head && current_branch.as_deref() == branch {
            Ok(())
        } else {
            Err(Error::Head {
                message: "HEAD moved while the target and base were resolved; retry".to_owned(),
            })
        }
    }

    fn resolve_commit_id(&self, revision: &str) -> Result<gix::ObjectId, Error> {
        let mut id = self.parse_revision(revision)?;
        for _ in 0..=MAX_TAG_DEPTH {
            match self.check_object_header(id)? {
                gix::objs::Kind::Commit => return Ok(id),
                gix::objs::Kind::Tag => id = self.tag_target(id, revision)?,
                _ => {
                    return Err(Error::InvalidRevision {
                        revision: revision.into(),
                        message: format!("revision `{revision}` does not identify a commit"),
                    });
                }
            }
        }
        Err(Error::Resources {
            message: "tag chain exceeds 64 objects".into(),
        })
    }

    /// Resolve a non-empty, affordable expression to an object id.
    fn parse_revision(&self, revision: &str) -> Result<gix::ObjectId, Error> {
        if revision.is_empty() {
            return Err(Error::InvalidRevision {
                message: "revision is empty".to_owned(),
                revision: revision.to_owned(),
            });
        }
        check_revision_cost(revision).map_err(|message| Error::Resources { message })?;
        self.repository
            .rev_parse_single(revision)
            .map(gix::Id::detach)
            .map_err(|source| Error::InvalidRevision {
                message: format!("revision `{revision}` could not be resolved: {source}"),
                revision: revision.to_owned(),
            })
    }

    /// Read the object a tag points to.
    fn tag_target(&self, id: gix::ObjectId, revision: &str) -> Result<gix::ObjectId, Error> {
        let tag = self
            .repository
            .find_tag(id)
            .map_err(|source| Error::InvalidRevision {
                revision: revision.into(),
                message: format!("cannot read tag `{id}`: {source}"),
            })?;
        tag.target_id()
            .map(gix::Id::detach)
            .map_err(|source| Error::InvalidRevision {
                revision: revision.into(),
                message: format!("cannot read tag `{id}` target: {source}"),
            })
    }

    fn check_object_header(&self, id: gix::ObjectId) -> Result<gix::objs::Kind, Error> {
        let header = self
            .repository
            .find_header(id)
            .map_err(|source| Error::InvalidRevision {
                revision: id.to_string(),
                message: format!("cannot inspect object `{id}` header: {source}"),
            })?;
        if header.size() > MAX_INSPECT_OBJECT_BYTES {
            return Err(Error::Resources {
                message: format!("object `{id}` exceeds {MAX_INSPECT_OBJECT_BYTES} bytes"),
            });
        }
        Ok(header.kind())
    }

    fn tree_changes(
        &self,
        base_tree_id: gix::ObjectId,
        target_tree_id: gix::ObjectId,
        bounds: TreeDiffBounds,
    ) -> Result<TreeChanges, Error> {
        let mut cache = self
            .repository
            .diff_resource_cache_for_tree_diff()
            .map_err(|source| Error::Diff {
                message: format!("could not prepare the tree comparison: {source}"),
            })?;
        // Larger blobs are treated as binary, so they pair as renames only by
        // identity and are never loaded for similarity.
        let threshold = &mut cache.filter.options.large_file_threshold_bytes;
        if *threshold == 0 || *threshold > bounds.object_bytes {
            *threshold = bounds.object_bytes;
        }
        // Rename tracking buffers every addition and deletion with its path
        // before any callback runs, so a first pass without it bounds the
        // changed path text before that buffer exists.
        // Both passes use the same counters: otherwise the nominal total
        // budget could be spent once during the preflight and again while
        // retaining the final changes.
        let objects = BoundedObjects::new(&self.repository.objects, bounds);
        let mut base_buffer = Vec::new();
        let base_tree = objects.root_tree(base_tree_id, "base", &mut base_buffer)?;
        let mut target_buffer = Vec::new();
        let target_tree = objects.root_tree(target_tree_id, "target", &mut target_buffer)?;
        let mut path_bytes = 0_usize;
        let mut exceeded = false;
        let outcome = gix::diff::tree_with_rewrites(
            base_tree,
            target_tree,
            &mut cache,
            &mut gix::diff::tree::State::default(),
            &objects,
            |change| {
                if let Some(bytes) = path_bytes
                    .checked_add(change.location().len())
                    .filter(|bytes| *bytes <= bounds.path_bytes)
                {
                    path_bytes = bytes;
                    Ok(std::ops::ControlFlow::Continue(()))
                } else {
                    exceeded = true;
                    Ok(std::ops::ControlFlow::Break(()))
                }
            },
            gix::diff::Options::default().into(),
        );
        if let Some(message) = objects.exhausted.take() {
            return Err(Error::Resources { message });
        }
        if exceeded {
            return Err(path_text_exceeded("changed paths", bounds));
        }
        outcome.map_err(|source| Error::Diff {
            message: format!("could not compare base and target trees: {source}"),
        })?;

        let base_tree = objects.root_tree(base_tree_id, "base", &mut base_buffer)?;
        let target_tree = objects.root_tree(target_tree_id, "target", &mut target_buffer)?;
        let options =
            gix::diff::Options::default().with_rewrites(Some(gix::diff::Rewrites::default()));

        let mut entries = Vec::new();
        let mut renames = Vec::new();
        let mut path_bytes = 0_usize;
        let mut failure = None;
        let outcome = gix::diff::tree_with_rewrites(
            base_tree,
            target_tree,
            &mut cache,
            &mut gix::diff::tree::State::default(),
            &objects,
            |change| {
                let retained = append_tree_change(change.into_owned(), &mut entries, &mut renames)
                    .and_then(|added| {
                        path_bytes = path_bytes
                            .checked_add(added)
                            .filter(|bytes| *bytes <= bounds.path_bytes)
                            .ok_or_else(|| {
                                path_text_exceeded("retained changes and renames", bounds)
                            })?;
                        Ok(())
                    });
                Ok(match retained {
                    Ok(()) => std::ops::ControlFlow::Continue(()),
                    Err(error) => {
                        failure = Some(error);
                        std::ops::ControlFlow::Break(())
                    }
                })
            },
            options.into(),
        );
        if let Some(message) = objects.exhausted.take() {
            return Err(Error::Resources { message });
        }
        if let Some(error) = failure {
            return Err(error);
        }
        outcome.map_err(|source| Error::Diff {
            message: format!("could not compare base and target trees: {source}"),
        })?;

        entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        renames.sort_unstable();
        renames.dedup();
        Ok(TreeChanges { entries, renames })
    }

    fn subjects(&self, target_id: gix::ObjectId) -> Result<Vec<String>, Error> {
        let mut subjects = Vec::with_capacity(MAX_SAMPLED_SUBJECTS);
        let mut next = Some(target_id);
        let mut retained_bytes = 0usize;
        while subjects.len() < MAX_SAMPLED_SUBJECTS {
            let Some(id) = next.take() else { break };
            self.check_object_header(id)?;
            let commit =
                self.repository
                    .find_commit(id)
                    .map_err(|source| Error::InvalidRevision {
                        message: format!("could not read first-parent history at `{id}`: {source}"),
                        revision: id.to_string(),
                    })?;
            let message = commit.message().map_err(|source| Error::InvalidRevision {
                message: format!("could not decode commit `{id}` message: {source}"),
                revision: id.to_string(),
            })?;
            let subject: &[u8] = message.title;
            let subject = subject
                .split(|byte| *byte == b'\n' || *byte == b'\r')
                .next()
                .unwrap_or_default();
            let subject = std::str::from_utf8(subject).map_err(|source| Error::NonUtf8Subject {
                message: format!("commit `{id}` subject is not UTF-8: {source}"),
            })?;
            retained_bytes = retained_bytes
                .checked_add(subject.len())
                .filter(|bytes| *bytes <= MAX_SAMPLED_SUBJECT_BYTES)
                .ok_or_else(|| Error::Resources {
                    message: format!(
                        "sampled subject text exceeds {} MiB",
                        MAX_SAMPLED_SUBJECT_BYTES / MIB
                    ),
                })?;
            subjects.push(subject.to_owned());
            next = commit.parent_ids().next().map(gix::Id::detach);
        }
        Ok(subjects)
    }

    fn head_state(&self) -> Result<(Option<String>, Option<String>), Error> {
        let head = self.repository.head().map_err(|source| Error::Head {
            message: format!("could not read HEAD: {source}"),
        })?;
        let head_id = head.id().map(|id| id.to_string());
        let branch = head
            .referent_name()
            .map(|name| std::str::from_utf8(name.as_bstr()))
            .transpose()
            .map_err(|source| Error::Head {
                message: format!("current branch name is not UTF-8: {source}"),
            })?
            .map(ToOwned::to_owned);
        if let Some(referent) = branch.as_deref()
            && !referent.starts_with("refs/heads/")
        {
            return Err(Error::Head {
                message: format!("HEAD refers to `{referent}`, which is not a local branch"),
            });
        }
        Ok((head_id, branch))
    }

    fn is_dirty(&self) -> Result<bool, Error> {
        let status = self
            .repository
            .status(gix::progress::Discard)
            .map_err(|source| Error::Status {
                message: format!("could not initialize repository status: {source}"),
            })?
            .untracked_files(gix::status::UntrackedFiles::Files);
        let changes = status
            .into_iter(std::iter::empty::<BString>())
            .map_err(|source| Error::Status {
                message: format!("could not inspect repository status: {source}"),
            })?;
        let changes = changes.map(|change| {
            change.map(|_| ()).map_err(|source| Error::Status {
                message: format!("could not inspect repository status: {source}"),
            })
        });
        has_status_change(changes)
    }
}

fn has_status_change<E>(mut changes: impl Iterator<Item = Result<(), E>>) -> Result<bool, E> {
    match changes.next() {
        Some(item) => item.map(|()| true),
        None => Ok(false),
    }
}

fn path_text_exceeded(text: &str, bounds: TreeDiffBounds) -> Error {
    Error::Resources {
        message: format!("{text} exceed {} bytes of path text", bounds.path_bytes),
    }
}

/// Retain one tree change and return the bytes of path text it added.
fn append_tree_change(
    change: gix::object::tree::diff::ChangeDetached,
    entries: &mut Vec<ChangedEntry>,
    renames: &mut Vec<(String, String)>,
) -> Result<usize, Error> {
    entries.try_reserve(2).map_err(|source| Error::Resources {
        message: format!("cannot allocate base-to-target changes: {source}"),
    })?;
    renames.try_reserve(1).map_err(|source| Error::Resources {
        message: format!("cannot allocate base-to-target renames: {source}"),
    })?;
    let mut added = 0;
    let mut retain = |path: String, before, after| {
        added += path.len();
        entries.push(ChangedEntry {
            path,
            before,
            after,
        });
    };
    match change {
        gix::object::tree::diff::ChangeDetached::Addition {
            location,
            entry_mode,
            id,
            ..
        } => {
            if !entry_mode.is_tree() {
                retain(
                    path_string(location.as_ref())?,
                    None,
                    Some(tree_entry(id, entry_mode)),
                );
            }
        }
        gix::object::tree::diff::ChangeDetached::Deletion {
            location,
            entry_mode,
            id,
            ..
        } => {
            if !entry_mode.is_tree() {
                retain(
                    path_string(location.as_ref())?,
                    Some(tree_entry(id, entry_mode)),
                    None,
                );
            }
        }
        gix::object::tree::diff::ChangeDetached::Modification {
            location,
            previous_entry_mode,
            previous_id,
            entry_mode,
            id,
        } => {
            let before = (!previous_entry_mode.is_tree())
                .then(|| tree_entry(previous_id, previous_entry_mode));
            let after = (!entry_mode.is_tree()).then(|| tree_entry(id, entry_mode));
            if before.is_some() || after.is_some() {
                retain(path_string(location.as_ref())?, before, after);
            }
        }
        gix::object::tree::diff::ChangeDetached::Rewrite {
            source_location,
            source_entry_mode,
            source_id,
            entry_mode,
            location,
            id,
            copy,
            ..
        } => {
            let source_path = path_string(source_location.as_ref())?;
            let destination_path = path_string(location.as_ref())?;
            if copy {
                if !entry_mode.is_tree() {
                    retain(destination_path, None, Some(tree_entry(id, entry_mode)));
                }
            } else {
                if !source_entry_mode.is_tree() {
                    retain(
                        source_path.clone(),
                        Some(tree_entry(source_id, source_entry_mode)),
                        None,
                    );
                }
                if !entry_mode.is_tree() {
                    retain(
                        destination_path.clone(),
                        None,
                        Some(tree_entry(id, entry_mode)),
                    );
                }
                if !source_entry_mode.is_tree() && !entry_mode.is_tree() {
                    added += source_path.len() + destination_path.len();
                    renames.push((source_path, destination_path));
                }
            }
        }
    }
    Ok(added)
}

/// How a revision argument reads under the strict two-dot range grammar.
///
/// The grammar is `base..head` with exactly one `..` separator, both sides
/// non-empty, and no `...` form.  It is shared by inspection and history
/// verification; each caller words its own error for the rejected shapes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeSyntax<'a> {
    /// The argument contains no `..` separator.
    Revision,
    /// A strict `base..head` range.
    TwoDot {
        /// Text before the separator.
        base: &'a str,
        /// Text after the separator.
        head: &'a str,
    },
    /// The argument contains `..` but is not a strict `base..head` range:
    /// a side is empty, the separator repeats, or it uses the `...` form.
    Malformed,
}

/// Classify `range` under the strict two-dot range grammar.
///
/// ```
/// use gitmonger_vcs::inspect::{RangeSyntax, range_syntax};
///
/// assert_eq!(
///     range_syntax("main..topic"),
///     RangeSyntax::TwoDot { base: "main", head: "topic" }
/// );
/// assert_eq!(range_syntax("HEAD~2"), RangeSyntax::Revision);
/// assert_eq!(range_syntax("main...topic"), RangeSyntax::Malformed);
/// ```
#[must_use]
pub fn range_syntax(range: &str) -> RangeSyntax<'_> {
    let mut parts = range.split("..");
    let base = parts.next().unwrap_or_default();
    let Some(head) = parts.next() else {
        return RangeSyntax::Revision;
    };
    if parts.next().is_some() || base.is_empty() || head.is_empty() || range.contains("...") {
        return RangeSyntax::Malformed;
    }
    RangeSyntax::TwoDot { base, head }
}

fn parse_range(range: &str) -> Result<Option<(&str, &str)>, Error> {
    match range_syntax(range) {
        RangeSyntax::Revision => Ok(None),
        RangeSyntax::TwoDot { base, head } => Ok(Some((base, head))),
        RangeSyntax::Malformed => Err(invalid_range(
            range,
            "expected non-empty base and head with exactly one `..` separator",
        )),
    }
}

fn invalid_range(range: impl Into<String>, message: impl Into<String>) -> Error {
    Error::InvalidRange {
        range: range.into(),
        message: message.into(),
    }
}

fn nonlinear_range(range: impl Into<String>, message: impl Into<String>) -> Error {
    Error::NonLinearRange {
        range: range.into(),
        message: message.into(),
    }
}

/// Bytes per MiB, the unit in which two retention messages state their
/// limits; both limits are whole MiB.
const MIB: usize = 1024 * 1024;
const _: () = assert!(
    MAX_SAMPLED_SUBJECT_BYTES.is_multiple_of(MIB)
        && MAX_RANGE_MESSAGE_TOTAL_BYTES.is_multiple_of(MIB)
);

fn account_range_identity(
    range: &str,
    retained_bytes: &mut usize,
    author: &crate::Signature,
) -> Result<(), Error> {
    *retained_bytes = retained_bytes
        .checked_add(author.name.len())
        .and_then(|bytes| bytes.checked_add(author.email.len()))
        .filter(|bytes| *bytes <= MAX_RANGE_MESSAGE_TOTAL_BYTES)
        .ok_or_else(|| {
            invalid_range(
                range,
                format!(
                    "range messages and identities exceed {} MiB",
                    MAX_RANGE_MESSAGE_TOTAL_BYTES / MIB
                ),
            )
        })?;
    Ok(())
}

fn signature_from_actor(
    signature: gix::actor::SignatureRef<'_>,
    id: gix::ObjectId,
) -> Result<crate::Signature, Error> {
    let identity_bytes = signature
        .name
        .len()
        .checked_add(signature.email.len())
        .ok_or_else(|| Error::InvalidRevision {
            message: format!("author identity in `{id}` is too large"),
            revision: id.to_string(),
        })?;
    if identity_bytes > MAX_RANGE_IDENTITY_BYTES {
        return Err(Error::InvalidRevision {
            message: format!(
                "author identity in `{id}` exceeds the {MAX_RANGE_IDENTITY_BYTES}-byte limit"
            ),
            revision: id.to_string(),
        });
    }
    let owned = signature
        .to_owned()
        .map_err(|source| Error::InvalidRevision {
            message: format!("could not parse author in `{id}`: {source}"),
            revision: id.to_string(),
        })?;
    let name =
        std::str::from_utf8(owned.name.as_ref()).map_err(|source| Error::InvalidRevision {
            message: format!("author name in `{id}` is not UTF-8: {source}"),
            revision: id.to_string(),
        })?;
    let email =
        std::str::from_utf8(owned.email.as_ref()).map_err(|source| Error::InvalidRevision {
            message: format!("author email in `{id}` is not UTF-8: {source}"),
            revision: id.to_string(),
        })?;
    Ok(crate::Signature {
        name: name.to_owned(),
        email: email.to_owned(),
        seconds: owned.time.seconds,
        offset: owned.time.offset,
    })
}

fn path_string(path: &[u8]) -> Result<String, Error> {
    std::str::from_utf8(path)
        .map(ToOwned::to_owned)
        .map_err(|source| Error::NonUtf8Path {
            message: format!("Git path is not UTF-8 ({}): {source}", bytes_hex(path)),
            path: path.to_vec(),
        })
}

fn path_string_for_message(path: &Path) -> String {
    path.to_str().map_or_else(
        || {
            format!(
                "(path bytes: {})",
                bytes_hex(path.as_os_str().as_encoded_bytes())
            )
        },
        |path| format!("`{path}`"),
    )
}

fn bytes_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut output = String::with_capacity(bytes.len().saturating_mul(3));
    for (index, byte) in bytes.iter().copied().enumerate() {
        if index != 0 {
            output.push(' ');
        }
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn tree_entry(id: gix::ObjectId, mode: gix::objs::tree::EntryMode) -> TreeEntry {
    TreeEntry {
        oid: id.to_string(),
        mode: u32::from(mode.value()),
    }
}

/// Bounds for the snapshot's base-to-target tree comparison. Replay's leaf
/// collection below a replaced directory reuses the same budget.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TreeDiffBounds {
    /// Bytes of one tree, and the size above which a blob is not loaded for
    /// rename similarity.
    pub(crate) object_bytes: u64,
    /// Bytes of all trees and similarity blobs read.
    pub(crate) total_bytes: u64,
    /// Tree entries decoded, which also bounds the changes gix buffers for
    /// rename tracking.
    pub(crate) visits: usize,
    /// Bytes of retained change and rename path text.
    pub(crate) path_bytes: usize,
}

/// Object source for the tree comparison: every object gix reads is checked
/// by header before decompression and accounted against [`TreeDiffBounds`].
struct BoundedObjects<'repo> {
    objects: &'repo gix::OdbHandle,
    bounds: TreeDiffBounds,
    bytes: Cell<u64>,
    visits: Cell<usize>,
    exhausted: Cell<Option<String>>,
}

impl<'repo> BoundedObjects<'repo> {
    fn new(objects: &'repo gix::OdbHandle, bounds: TreeDiffBounds) -> Self {
        Self {
            objects,
            bounds,
            bytes: Cell::new(0),
            visits: Cell::new(0),
            exhausted: Cell::new(None),
        }
    }

    fn root_tree<'a>(
        &self,
        id: gix::ObjectId,
        side: &str,
        buffer: &'a mut Vec<u8>,
    ) -> Result<gix::objs::TreeRefIter<'a>, Error> {
        match gix::objs::Find::try_find(self, &id, buffer) {
            Ok(Some(data)) if data.kind == gix::objs::Kind::Tree => Ok(
                gix::objs::TreeRefIter::from_bytes(data.data, data.object_hash),
            ),
            Ok(_) => Err(Error::Diff {
                message: format!("{side} tree `{id}` is not a readable tree"),
            }),
            Err(source) => Err(self.exhausted.take().map_or_else(
                || Error::Diff {
                    message: format!("could not read {side} tree `{id}`: {source}"),
                },
                |message| Error::Resources { message },
            )),
        }
    }

    fn exhaust(&self, message: String) -> gix::Error {
        self.exhausted.set(Some(message.clone()));
        gix::Error::from_error(gix::error::Message::new(message))
    }
}

impl gix::objs::Find for BoundedObjects<'_> {
    fn try_find<'a>(
        &self,
        id: &gix::oid,
        buffer: &'a mut Vec<u8>,
    ) -> gix::Result<Option<gix::objs::Data<'a>>> {
        let Some(header) = gix::objs::FindHeader::try_header(self.objects, id)? else {
            return Ok(None);
        };
        if header.kind == gix::objs::Kind::Tree && header.size > self.bounds.object_bytes {
            return Err(self.exhaust(format!(
                "tree `{id}` exceeds {} bytes",
                self.bounds.object_bytes
            )));
        }
        let bytes = self
            .bytes
            .get()
            .checked_add(header.size)
            .filter(|bytes| *bytes <= self.bounds.total_bytes)
            .ok_or_else(|| {
                self.exhaust(format!(
                    "base-to-target comparison exceeds {} bytes of trees and similarity blobs",
                    self.bounds.total_bytes
                ))
            })?;
        self.bytes.set(bytes);
        let Some(data) = self.objects.try_find(id, buffer)? else {
            return Ok(None);
        };
        if data.kind == gix::objs::Kind::Tree {
            let entries = gix::objs::TreeRefIter::from_bytes(data.data, data.object_hash).count();
            let visits = self
                .visits
                .get()
                .checked_add(entries)
                .filter(|visits| *visits <= self.bounds.visits)
                .ok_or_else(|| {
                    self.exhaust(format!(
                        "base-to-target comparison exceeds {} tree entry visits",
                        self.bounds.visits
                    ))
                })?;
            self.visits.set(visits);
        }
        Ok(Some(data))
    }
}

impl gix::objs::FindHeader for BoundedObjects<'_> {
    fn try_header(&self, id: &gix::oid) -> gix::Result<Option<gix::objs::Header>> {
        self.objects.try_header(id)
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use std::cell::Cell;
    use std::fmt::Write as _;

    use gitmonger_fixtures::GitRepository;

    use super::{
        GitBackend, MAX_RANGE_MESSAGE_TOTAL_BYTES, RangeSyntax, TREE_DIFF_BOUNDS, TreeChanges,
        TreeDiffBounds, account_range_identity, append_tree_change, parse_range, range_syntax,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn range_syntax_accepts_only_strict_two_dot_ranges() {
        assert_eq!(
            range_syntax("base..head"),
            RangeSyntax::TwoDot {
                base: "base",
                head: "head"
            }
        );
        for revision in ["", "base", "HEAD~2", "a.b", "refs/heads/main"] {
            assert_eq!(range_syntax(revision), RangeSyntax::Revision, "{revision}");
        }
        for range in [
            "..",
            "..head",
            "base..",
            "base...head",
            "a..b..c",
            "a....b",
            "...",
        ] {
            assert_eq!(range_syntax(range), RangeSyntax::Malformed, "{range}");
        }
        assert!(matches!(parse_range("base"), Ok(None)));
        assert!(matches!(
            parse_range("base..head"),
            Ok(Some(("base", "head")))
        ));
        let error = parse_range("base...head").expect_err("three-dot range");
        assert_eq!(
            error.message(),
            "expected non-empty base and head with exactly one `..` separator"
        );
    }

    #[test]
    fn dirty_status_stops_at_first_change() {
        let yielded = Cell::new(0);
        let changes = std::iter::from_fn(|| {
            yielded.set(yielded.get() + 1);
            Some(Ok::<(), ()>(()))
        });
        assert!(super::has_status_change(changes).expect("status item"));
        assert_eq!(yielded.get(), 1);
    }

    #[test]
    fn head_state_rejects_non_branch_symbolic_referents_with_their_name() -> TestResult {
        let repository = GitRepository::new()?;
        let backend = GitBackend::open(repository.path())?;
        repository.git(&["symbolic-ref", "HEAD", "refs/custom/x"])?;

        let error = backend
            .head_state()
            .expect_err("non-branch HEAD is rejected");
        assert_eq!(error.code(), "repo.head");
        assert_eq!(
            error.message(),
            "HEAD refers to `refs/custom/x`, which is not a local branch"
        );
        Ok(())
    }

    #[test]
    fn head_state_accepts_local_branch_and_detached_head() -> TestResult {
        let (repository, _, _) = renamed_trees()?;
        let backend = GitBackend::open(repository.path())?;

        let (head, branch) = backend.head_state()?;
        assert!(head.is_some());
        assert!(
            branch
                .as_deref()
                .is_some_and(|name| name.starts_with("refs/heads/"))
        );

        repository.git(&["checkout", "--detach"])?;
        let (head, branch) = backend.head_state()?;
        assert!(head.is_some());
        assert_eq!(branch, None);
        Ok(())
    }

    #[test]
    fn inspect_reports_the_head_its_target_resolved_from() -> TestResult {
        let (repository, _, _) = renamed_trees()?;
        let expected = repository.git(&["rev-parse", "HEAD"])?;
        let backend = GitBackend::open(repository.path())?;

        let snapshot = backend.inspect("HEAD", "auto")?;
        assert_eq!(snapshot.target, expected.trim());
        assert_eq!(snapshot.head.as_deref(), Some(expected.trim()));
        Ok(())
    }

    /// A flat rename with an edit, an identical rename and a modification.
    fn renamed_trees()
    -> Result<(GitRepository, gix::ObjectId, gix::ObjectId), Box<dyn std::error::Error>> {
        let repository = GitRepository::new()?;
        let mut lines = String::new();
        for line in 0..40 {
            writeln!(lines, "line {line}")?;
        }
        repository.write_file("old.txt", lines.as_bytes())?;
        repository.write_file("same-old.txt", lines.replace("line", "same").as_bytes())?;
        repository.write_file("kept.txt", b"before\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("old.txt")?;
        repository.remove_file("same-old.txt")?;
        repository.write_file("new.txt", lines.replace("line 7\n", "edited\n").as_bytes())?;
        repository.write_file("same-new.txt", lines.replace("line", "same").as_bytes())?;
        repository.write_file("kept.txt", b"after\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_001)?;
        let tree = |commit: &str| -> Result<gix::ObjectId, Box<dyn std::error::Error>> {
            let id = repository.git(&["rev-parse", &format!("{commit}^{{tree}}")])?;
            Ok(gix::ObjectId::from_hex(id.trim().as_bytes())?)
        };
        let (base, target) = (tree(&base)?, tree(&target)?);
        Ok((repository, base, target))
    }

    fn changes(
        bounds: TreeDiffBounds,
    ) -> Result<Result<TreeChanges, super::Error>, Box<dyn std::error::Error>> {
        let (repository, base, target) = renamed_trees()?;
        let backend = GitBackend::open(repository.path())?;
        Ok(backend.tree_changes(base, target, bounds))
    }

    fn resources(bounds: TreeDiffBounds, expected: &str) -> TestResult {
        let error = changes(bounds)?.expect_err("bound is exceeded");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains(expected), "{}", error.message());
        Ok(())
    }

    #[test]
    fn bounded_tree_changes_match_the_unbounded_gix_comparison() -> TestResult {
        let (repository, base, target) = renamed_trees()?;
        let backend = GitBackend::open(repository.path())?;
        let bounded = backend.tree_changes(base, target, TREE_DIFF_BOUNDS)?;

        let gix = &backend.repository;
        let options =
            gix::diff::Options::default().with_rewrites(Some(gix::diff::Rewrites::default()));
        let mut entries = Vec::new();
        let mut renames = Vec::new();
        for change in gix.diff_tree_to_tree(
            Some(&gix.find_tree(base)?),
            Some(&gix.find_tree(target)?),
            Some(options),
        )? {
            append_tree_change(change, &mut entries, &mut renames)?;
        }
        entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        renames.sort_unstable();

        assert_eq!(bounded.entries, entries);
        assert_eq!(bounded.renames, renames);
        assert_eq!(
            bounded.renames,
            [
                ("old.txt".to_owned(), "new.txt".to_owned()),
                ("same-old.txt".to_owned(), "same-new.txt".to_owned()),
            ]
        );
        Ok(())
    }

    #[test]
    fn blobs_over_the_object_bound_pair_as_renames_only_when_identical() -> TestResult {
        let bounds = TreeDiffBounds {
            object_bytes: 200,
            ..TREE_DIFF_BOUNDS
        };
        let changes = changes(bounds)??;
        assert_eq!(
            changes.renames,
            [("same-old.txt".to_owned(), "same-new.txt".to_owned())]
        );
        assert_eq!(changes.entries.len(), 5);
        Ok(())
    }

    #[test]
    fn tree_comparison_rejects_an_oversized_tree_before_decoding() -> TestResult {
        let bounds = TreeDiffBounds {
            object_bytes: 16,
            ..TREE_DIFF_BOUNDS
        };
        resources(bounds, "exceeds 16 bytes")
    }

    #[test]
    fn tree_comparison_bounds_trees_and_similarity_blobs_read() -> TestResult {
        let (repository, base, target) = renamed_trees()?;
        let backend = GitBackend::open(repository.path())?;
        let size = |id| {
            backend
                .repository
                .find_header(id)
                .map(|header| header.size())
        };
        let bounds = TreeDiffBounds {
            total_bytes: size(base)? + size(target)?,
            ..TREE_DIFF_BOUNDS
        };
        let error = backend
            .tree_changes(base, target, bounds)
            .expect_err("similarity blob exceeds the aggregate bound");
        assert_eq!(error.code(), "repo.resources");
        assert!(
            error.message().contains("similarity blobs"),
            "{}",
            error.message()
        );
        Ok(())
    }

    #[test]
    fn tree_comparison_bounds_entry_visits() -> TestResult {
        let bounds = TreeDiffBounds {
            visits: 5,
            ..TREE_DIFF_BOUNDS
        };
        resources(bounds, "5 tree entry visits")
    }

    #[test]
    fn tree_comparison_entry_budget_is_aggregate_across_passes() -> TestResult {
        let repository = GitRepository::new()?;
        repository.write_file("old.txt", b"same bytes\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.rename("old.txt", "new.txt")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_001)?;
        let tree = |commit: &str| -> Result<gix::ObjectId, Box<dyn std::error::Error>> {
            let id = repository.git(&["rev-parse", &format!("{commit}^{{tree}}")])?;
            Ok(gix::ObjectId::from_hex(id.trim().as_bytes())?)
        };
        let backend = GitBackend::open(repository.path())?;
        let bounds = TreeDiffBounds {
            visits: 2,
            ..TREE_DIFF_BOUNDS
        };

        let error = backend
            .tree_changes(tree(&base)?, tree(&target)?, bounds)
            .expect_err("two passes must share the entry visit budget");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains("2 tree entry visits"));
        Ok(())
    }

    #[test]
    fn tree_comparison_bounds_changed_path_text_before_rename_tracking() -> TestResult {
        let bounds = TreeDiffBounds {
            path_bytes: 8,
            ..TREE_DIFF_BOUNDS
        };
        resources(bounds, "changed paths exceed 8 bytes of path text")
    }

    #[test]
    fn tree_comparison_bounds_retained_rename_path_text() -> TestResult {
        // 46 bytes of changed paths pass; the two rename pairs repeat 38.
        let bounds = TreeDiffBounds {
            path_bytes: 60,
            ..TREE_DIFF_BOUNDS
        };
        resources(bounds, "retained changes and renames exceed 60 bytes")
    }

    #[test]
    fn range_identity_counts_against_retained_message_budget() {
        let author = crate::Signature {
            name: "name".into(),
            email: "email".into(),
            seconds: 0,
            offset: 0,
        };
        let mut retained = MAX_RANGE_MESSAGE_TOTAL_BYTES - 9;
        account_range_identity("base..head", &mut retained, &author).expect("exact limit");
        assert_eq!(retained, MAX_RANGE_MESSAGE_TOTAL_BYTES);
        assert_eq!(
            account_range_identity("base..head", &mut retained, &author)
                .expect_err("identity exceeds aggregate limit")
                .code(),
            "repo.invalid_range"
        );
        let mut overflow = usize::MAX;
        assert!(account_range_identity("base..head", &mut overflow, &author).is_err());
    }
}
