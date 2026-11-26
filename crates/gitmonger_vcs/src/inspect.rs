//! Read-only inspection of a Git repository.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use gix::bstr::BString;
use thiserror::Error as ThisError;

use crate::limits::{
    MAX_DESCENDANT_COMMITS, MAX_DESCENDANT_OBJECT_BYTES, MAX_INSPECT_OBJECT_BYTES,
    MAX_RANGE_COMMITS, MAX_RANGE_IDENTITY_BYTES, MAX_RANGE_MESSAGE_BYTES,
    MAX_RANGE_MESSAGE_TOTAL_BYTES, MAX_RENAME_COMPARISONS, MAX_SAMPLED_SUBJECT_BYTES,
    MAX_SAMPLED_SUBJECTS, MAX_TAG_DEPTH, TREE_DIFF_BOUNDS,
};
use crate::revision::check_revision_cost;

#[derive(Debug)]
struct TreeChanges {
    entries: Vec<ChangedEntry>,
    renames: Vec<(String, String)>,
}

#[derive(Default)]
struct ExactTreeChanges {
    entries: Vec<ChangedEntry>,
    renames: Vec<(String, String)>,
    sources: Vec<SimilarityCandidate>,
    destinations: Vec<SimilarityCandidate>,
    path_bytes: usize,
}

#[derive(Clone, Copy)]
struct SimilarityCandidate {
    oid: gix::ObjectId,
    mode: gix::object::tree::EntryMode,
    entry_index: usize,
    relation: Option<gix::diff::tree::visit::Relation>,
}

impl SimilarityCandidate {
    fn accepts_rename(self) -> bool {
        self.oid != gix::ObjectId::empty_blob(self.oid.kind())
            || matches!(
                self.relation,
                Some(gix::diff::tree::visit::Relation::ChildOfParent(_))
            )
    }
}

#[derive(Default)]
struct DirectoryCandidates {
    parents: Vec<DirectoryCandidate>,
    tree_ids: std::collections::HashMap<gix::ObjectId, usize>,
}

struct DirectoryCandidate {
    oid: gix::ObjectId,
    path: Vec<u8>,
    relation_id: gix::diff::tree::visit::ChangeId,
}

struct ExactDirectoryRename {
    source: String,
    destination: String,
}

type DirectoryMoves =
    std::collections::HashMap<gix::diff::tree::visit::ChangeId, ExactDirectoryRename>;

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
        // Bound all changed paths before retaining rename candidates. Charge
        // both walks against the same object-read and tree-entry budgets.
        let objects = BoundedObjects::new(&self.repository.objects, bounds);
        let mut changes = collect_tree_changes(base_tree_id, target_tree_id, &mut cache, &objects)?;
        let scored = append_bounded_similarity_renames(&mut changes, &objects, &mut cache);
        if let Some(message) = objects.exhausted.take() {
            return Err(Error::Resources { message });
        }
        scored?;
        Ok(finish_tree_changes(changes.entries, changes.renames))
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

fn can_score_renames(sources: usize, destinations: usize) -> bool {
    (1..=MAX_RENAME_COMPARISONS).contains(&sources.saturating_mul(destinations))
}

fn finish_tree_changes(
    mut entries: Vec<ChangedEntry>,
    mut renames: Vec<(String, String)>,
) -> TreeChanges {
    entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    renames.sort_unstable();
    renames.dedup();
    TreeChanges { entries, renames }
}

#[derive(Clone, Copy)]
struct RenameBlob<'a> {
    oid: gix::ObjectId,
    mode: gix::object::tree::EntryMode,
    path: &'a str,
}

fn append_bounded_similarity_renames(
    changes: &mut ExactTreeChanges,
    objects: &BoundedObjects<'_>,
    cache: &mut gix::diff::blob::Platform,
) -> Result<(), Error> {
    if changes.sources.is_empty() || changes.destinations.is_empty() {
        return Ok(());
    }

    let mut sources = bounded_rename_blobs(&changes.sources, &changes.entries, objects)?;
    let destinations = bounded_rename_blobs(&changes.destinations, &changes.entries, objects)?;
    for destination in destinations {
        let Some(source) = best_rename_source(&sources, destination, cache, objects)? else {
            continue;
        };
        retain_rename(
            &mut changes.renames,
            &mut changes.path_bytes,
            source.path,
            destination.path,
            objects.bounds,
        )?;
        sources.retain(|candidate| candidate.path != source.path);
    }
    Ok(())
}

fn retain_rename(
    renames: &mut Vec<(String, String)>,
    path_bytes: &mut usize,
    source: &str,
    destination: &str,
    bounds: TreeDiffBounds,
) -> Result<(), Error> {
    let total = path_bytes
        .checked_add(source.len())
        .and_then(|bytes| bytes.checked_add(destination.len()))
        .filter(|bytes| *bytes <= bounds.path_bytes)
        .ok_or_else(|| path_text_exceeded("retained changes and renames", bounds))?;
    renames.try_reserve(1).map_err(|error| Error::Resources {
        message: format!("cannot allocate base-to-target renames: {error}"),
    })?;
    renames.push((source.to_owned(), destination.to_owned()));
    *path_bytes = total;
    Ok(())
}

fn candidate_path<'a>(
    entries: &'a [ChangedEntry],
    candidate: &SimilarityCandidate,
) -> Result<&'a str, Error> {
    entries
        .get(candidate.entry_index)
        .map(|entry| entry.path.as_str())
        .ok_or_else(|| Error::Diff {
            message: format!(
                "missing changed path for rename candidate `{}`",
                candidate.oid
            ),
        })
}

fn bounded_rename_blobs<'a>(
    candidates: &[SimilarityCandidate],
    entries: &'a [ChangedEntry],
    objects: &BoundedObjects<'_>,
) -> Result<Vec<RenameBlob<'a>>, Error> {
    let mut blobs = Vec::new();
    blobs
        .try_reserve(candidates.len())
        .map_err(|error| Error::Resources {
            message: format!("cannot allocate rename candidates: {error}"),
        })?;
    for candidate in candidates {
        let oid = candidate.oid;
        let header = gix::objs::FindHeader::try_header(objects, &oid)
            .map_err(|error| Error::Diff {
                message: format!("could not read blob header `{oid}` for rename scoring: {error}"),
            })?
            .ok_or_else(|| Error::Diff {
                message: format!("could not find blob `{oid}` for rename scoring"),
            })?;
        if header.kind != gix::objs::Kind::Blob {
            return Err(Error::Diff {
                message: format!("expected blob `{oid}` for rename scoring"),
            });
        }
        if header.size <= objects.bounds.object_bytes {
            blobs.push(RenameBlob {
                oid,
                mode: candidate.mode,
                path: candidate_path(entries, candidate)?,
            });
        }
    }
    blobs.sort_unstable_by_key(|blob| (blob.oid, blob.path));
    Ok(blobs)
}

fn best_rename_source<'a>(
    sources: &[RenameBlob<'a>],
    destination: RenameBlob<'_>,
    cache: &mut gix::diff::blob::Platform,
    objects: &BoundedObjects<'_>,
) -> Result<Option<RenameBlob<'a>>, Error> {
    let mut best: Option<((f32, bool), RenameBlob<'a>)> = None;
    for &source in sources {
        let Some(score) =
            similarity_score(cache, objects, source, destination)?.filter(|score| *score >= 0.5)
        else {
            continue;
        };
        let same_name =
            git_basename(source.path.as_bytes()) == git_basename(destination.path.as_bytes());
        let rank = (score, same_name);
        if best.is_none_or(|(best_rank, _)| rank > best_rank) {
            best = Some((rank, source));
        }
    }
    Ok(best.map(|(_, source)| source))
}

fn similarity_score(
    cache: &mut gix::diff::blob::Platform,
    objects: &BoundedObjects<'_>,
    source: RenameBlob<'_>,
    destination: RenameBlob<'_>,
) -> Result<Option<f32>, Error> {
    use gix::diff::blob::{
        ResourceKind,
        platform::prepare_diff::{Operation, TextChange},
    };

    for (blob, side) in [
        (source, ResourceKind::OldOrSource),
        (destination, ResourceKind::NewOrDestination),
    ] {
        cache
            .set_resource(
                Some(blob.oid),
                blob.mode.kind(),
                gix::bstr::BStr::new(blob.path),
                side,
                objects,
            )
            .map_err(|error| Error::Diff {
                message: format!(
                    "could not prepare `{}` for rename scoring: {error}",
                    blob.path
                ),
            })?;
    }
    let prepared = cache.prepare_diff().map_err(|error| Error::Diff {
        message: format!("could not compare rename candidates: {error}"),
    })?;
    match prepared.operation {
        Operation::SourceOrDestinationIsBinary => Ok(None),
        Operation::ExternalCommand { .. } => Err(Error::Diff {
            message: "external diff is unsupported for rename scoring".to_owned(),
        }),
        Operation::InternalDiff {
            algorithm,
            change: TextChange::Modification(pair),
        } => crate::diff::line_similarity(
            pair.before().as_slice(),
            pair.after().as_slice(),
            algorithm,
        )
        .map(Some)
        .map_err(|message| Error::Resources { message }),
        Operation::NeitherExists | Operation::InternalDiff { .. } => Err(Error::Diff {
            message: "missing source or destination blob for rename scoring".to_owned(),
        }),
    }
}

fn visit_raw_changes<'a>(
    base_tree: gix::objs::TreeRefIter<'a>,
    target_tree: gix::objs::TreeRefIter<'a>,
    cache: &mut gix::diff::blob::Platform,
    objects: &BoundedObjects<'_>,
    mut visit: impl FnMut(gix::diff::tree_with_rewrites::ChangeRef<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut failure = None;
    let outcome = gix::diff::tree_with_rewrites(
        base_tree,
        target_tree,
        cache,
        &mut gix::diff::tree::State::default(),
        objects,
        |change| {
            Ok(match visit(change) {
                Ok(()) => std::ops::ControlFlow::Continue(()),
                Err(error) => {
                    failure = Some(error);
                    std::ops::ControlFlow::Break(())
                }
            })
        },
        gix::diff::Options::default().into(),
    );
    if let Some(message) = objects.exhausted.take() {
        return Err(Error::Resources { message });
    }
    if let Some(error) = failure {
        return Err(error);
    }
    outcome.map(|_| ()).map_err(|source| Error::Diff {
        message: format!("could not compare base and target trees: {source}"),
    })
}

impl DirectoryCandidates {
    fn record(
        &mut self,
        change: &gix::diff::tree_with_rewrites::ChangeRef<'_>,
    ) -> Result<(), Error> {
        use gix::diff::tree::visit::Relation;
        let (mode, oid) = change.entry_mode_and_id();
        if !mode.is_tree() {
            return Ok(());
        }
        let Some(relation) = change.relation() else {
            return Ok(());
        };
        self.tree_ids
            .try_reserve(1)
            .map_err(|error| Error::Resources {
                message: format!("cannot allocate directory identities: {error}"),
            })?;
        *self.tree_ids.entry(oid.to_owned()).or_default() += 1;
        if let Relation::Parent(relation_id) = relation {
            self.parents
                .try_reserve(1)
                .map_err(|error| Error::Resources {
                    message: format!("cannot allocate exact directory candidates: {error}"),
                })?;
            let location = change.location();
            let mut path = Vec::new();
            path.try_reserve(location.len())
                .map_err(|error| Error::Resources {
                    message: format!("cannot allocate exact directory path: {error}"),
                })?;
            path.extend_from_slice(location);
            self.parents.push(DirectoryCandidate {
                oid: oid.to_owned(),
                path,
                relation_id,
            });
        }
        Ok(())
    }

    /// An exact tree match consumes one occurrence on either side. The v1
    /// limit counts the unpaired directories, including nested ones.
    fn unmatched_against(&self, other: &Self) -> usize {
        self.tree_ids
            .iter()
            .map(|(oid, count)| {
                count.saturating_sub(other.tree_ids.get(oid).copied().unwrap_or_default())
            })
            .sum()
    }
}

fn git_basename(path: &[u8]) -> &[u8] {
    path.rsplit(|byte| *byte == b'/').next().unwrap_or(path)
}

type ExactKey<'a> = (
    gix::ObjectId,
    gix::object::tree::EntryKind,
    Option<&'a [u8]>,
    &'a [u8],
);

/// Available sources for a tree or leaf rename. The preflight bounds the
/// number and total path bytes of inputs. Both keys borrow the same path.
struct ExactSources<'a, T> {
    available: std::collections::BTreeMap<ExactKey<'a>, (&'a [u8], T)>,
}

impl<'a, T: Copy> ExactSources<'a, T> {
    fn new() -> Self {
        Self {
            available: std::collections::BTreeMap::new(),
        }
    }

    fn insert(
        &mut self,
        oid: gix::ObjectId,
        kind: gix::object::tree::EntryKind,
        path: &'a [u8],
        value: T,
    ) {
        let kind = compatible_rename_kind(kind);
        for name in [None, Some(git_basename(path))] {
            self.available
                .insert((oid, kind, name, path), (path, value));
        }
    }

    fn take_exact(
        &mut self,
        oid: gix::ObjectId,
        kind: gix::object::tree::EntryKind,
        expected: &[u8],
    ) -> Option<T> {
        let kind = compatible_rename_kind(kind);
        let (path, value) = self.available.get(&(oid, kind, None, expected)).copied()?;
        self.available.remove(&(oid, kind, None, path));
        self.available
            .remove(&(oid, kind, Some(git_basename(path)), path));
        Some(value)
    }

    fn take(
        &mut self,
        oid: gix::ObjectId,
        kind: gix::object::tree::EntryKind,
        destination: &[u8],
    ) -> Option<T> {
        let kind = compatible_rename_kind(kind);
        let find = |name| {
            self.available
                .range((oid, kind, name, &[][..])..)
                .next()
                .filter(|((id, candidate_kind, basename, _), _)| {
                    (*id, *candidate_kind, *basename) == (oid, kind, name)
                })
                .map(|(_, (path, _))| *path)
        };
        let selected = find(Some(git_basename(destination))).or_else(|| find(None))?;
        self.take_exact(oid, kind, selected)
    }
}

fn compatible_rename_kind(kind: gix::object::tree::EntryKind) -> gix::object::tree::EntryKind {
    use gix::object::tree::EntryKind;
    match kind {
        EntryKind::BlobExecutable => EntryKind::Blob,
        other => other,
    }
}

fn pair_exact_directories(
    sources: &[DirectoryCandidate],
    destinations: &mut [DirectoryCandidate],
) -> Result<DirectoryMoves, Error> {
    let kind = gix::object::tree::EntryKind::Tree;
    let mut available = ExactSources::new();
    for source in sources {
        available.insert(source.oid, kind, &source.path, source);
    }
    destinations.sort_unstable_by(|left, right| {
        left.oid
            .cmp(&right.oid)
            .then_with(|| left.path.cmp(&right.path))
    });
    let mut moves = DirectoryMoves::new();
    moves
        .try_reserve(sources.len().min(destinations.len()))
        .map_err(|error| Error::Resources {
            message: format!("cannot allocate exact directory matches: {error}"),
        })?;
    for destination in destinations {
        if let Some(source) = available.take(destination.oid, kind, &destination.path) {
            moves.insert(
                destination.relation_id,
                ExactDirectoryRename {
                    source: path_string(&source.path)?,
                    destination: path_string(&destination.path)?,
                },
            );
        }
    }
    Ok(moves)
}

fn collect_tree_changes(
    base_tree_id: gix::ObjectId,
    target_tree_id: gix::ObjectId,
    cache: &mut gix::diff::blob::Platform,
    objects: &BoundedObjects<'_>,
) -> Result<ExactTreeChanges, Error> {
    let bounds = objects.bounds;
    let mut base_buffer = Vec::new();
    let base_tree = objects.root_tree(base_tree_id, "base", &mut base_buffer)?;
    let mut target_buffer = Vec::new();
    let target_tree = objects.root_tree(target_tree_id, "target", &mut target_buffer)?;
    let mut path_bytes = 0usize;
    visit_raw_changes(base_tree, target_tree, cache, objects, |change| {
        path_bytes = path_bytes
            .checked_add(change.location().len())
            .filter(|bytes| *bytes <= bounds.path_bytes)
            .ok_or_else(|| path_text_exceeded("changed paths", bounds))?;
        Ok(())
    })?;

    let base_tree = objects.root_tree(base_tree_id, "base", &mut base_buffer)?;
    let target_tree = objects.root_tree(target_tree_id, "target", &mut target_buffer)?;
    collect_exact_tree_changes(base_tree, target_tree, cache, objects, bounds)
}

fn collect_exact_tree_changes<'a>(
    base_tree: gix::objs::TreeRefIter<'a>,
    target_tree: gix::objs::TreeRefIter<'a>,
    cache: &mut gix::diff::blob::Platform,
    objects: &BoundedObjects<'_>,
    bounds: TreeDiffBounds,
) -> Result<ExactTreeChanges, Error> {
    let mut changes = ExactTreeChanges::default();
    let mut old_dirs = DirectoryCandidates::default();
    let mut new_dirs = DirectoryCandidates::default();
    visit_raw_changes(base_tree, target_tree, cache, objects, |change| {
        use gix::diff::tree_with_rewrites::ChangeRef;
        match change {
            ChangeRef::Addition { .. } => new_dirs.record(&change)?,
            ChangeRef::Deletion { .. } => old_dirs.record(&change)?,
            _ => {}
        }
        changes.retain_change(change, bounds)
    })?;
    let directories = pair_exact_directories(&old_dirs.parents, &mut new_dirs.parents)?;
    match_exact_leaves(&mut changes, &directories, bounds)?;
    changes.retain_similarity_candidates(
        old_dirs.unmatched_against(&new_dirs),
        new_dirs.unmatched_against(&old_dirs),
    );
    Ok(changes)
}

impl ExactTreeChanges {
    fn retain_similarity_candidates(&mut self, old_dirs: usize, new_dirs: usize) {
        if can_score_renames(
            self.sources.len().saturating_add(old_dirs),
            self.destinations.len().saturating_add(new_dirs),
        ) {
            self.sources.retain(|candidate| candidate.mode.is_blob());
            self.destinations
                .retain(|candidate| candidate.mode.is_blob() && candidate.accepts_rename());
        } else {
            self.sources.clear();
            self.destinations.clear();
        }
    }

    fn retain_change(
        &mut self,
        change: gix::diff::tree_with_rewrites::ChangeRef<'_>,
        bounds: TreeDiffBounds,
    ) -> Result<(), Error> {
        use gix::diff::tree_with_rewrites::ChangeRef;
        let (mode, oid) = change.entry_mode_and_id();
        let candidates = match &change {
            ChangeRef::Deletion { .. } if !mode.is_tree() => Some(&mut self.sources),
            ChangeRef::Addition { .. } if !mode.is_tree() => Some(&mut self.destinations),
            _ => None,
        };
        if let Some(candidates) = candidates {
            candidates
                .try_reserve(1)
                .map_err(|error| Error::Resources {
                    message: format!("cannot allocate rename candidates: {error}"),
                })?;
            candidates.push(SimilarityCandidate {
                oid: oid.to_owned(),
                mode,
                entry_index: self.entries.len(),
                relation: change.relation(),
            });
        }
        let added = append_tree_change(change.into_owned(), &mut self.entries, &mut self.renames)?;
        self.path_bytes = self
            .path_bytes
            .checked_add(added)
            .filter(|bytes| *bytes <= bounds.path_bytes)
            .ok_or_else(|| path_text_exceeded("retained changes and renames", bounds))?;
        Ok(())
    }
}

/// Consult a parent only when it appeared in this same raw tree walk.
fn source_in_moved_directory<T: Copy>(
    available: &mut ExactSources<'_, T>,
    directories: &DirectoryMoves,
    destination: SimilarityCandidate,
    path: &str,
    scratch: &mut String,
) -> Result<Option<T>, Error> {
    use gix::diff::tree::visit::Relation;
    let Some(Relation::ChildOfParent(id)) = destination.relation else {
        return Ok(None);
    };
    let Some(directory) = directories.get(&id) else {
        return Ok(None);
    };
    let Some(suffix) = path
        .strip_prefix(&directory.destination)
        .filter(|suffix| suffix.starts_with('/'))
    else {
        return Err(Error::Diff {
            message: format!("changed path `{path}` lies outside its directory"),
        });
    };
    scratch.clear();
    scratch
        .try_reserve(directory.source.len().saturating_add(suffix.len()))
        .map_err(|error| Error::Resources {
            message: format!("cannot allocate exact source path: {error}"),
        })?;
    scratch.push_str(&directory.source);
    scratch.push_str(suffix);
    Ok(available.take_exact(destination.oid, destination.mode.kind(), scratch.as_bytes()))
}

type IndexedPath<'a> = (usize, &'a str);

fn exact_leaf_sources<'a>(
    entries: &'a [ChangedEntry],
    sources: &[SimilarityCandidate],
) -> Result<ExactSources<'a, IndexedPath<'a>>, Error> {
    let mut available = ExactSources::new();
    for source in sources {
        let path = candidate_path(entries, source)?;
        available.insert(
            source.oid,
            source.mode.kind(),
            path.as_bytes(),
            (source.entry_index, path),
        );
    }
    Ok(available)
}

/// Reserve every matching relative path before offering the remaining
/// destinations to the ordinary object-ID matcher.
fn reserve_directory_leaves<'a>(
    available: &mut ExactSources<'a, IndexedPath<'a>>,
    directories: &DirectoryMoves,
    entries: &'a [ChangedEntry],
    destinations: &[SimilarityCandidate],
    mut record: impl FnMut(IndexedPath<'a>, SimilarityCandidate, &'a str) -> Result<(), Error>,
) -> Result<Vec<(SimilarityCandidate, &'a str)>, Error> {
    let mut pending = Vec::new();
    pending
        .try_reserve(destinations.len())
        .map_err(|error| Error::Resources {
            message: format!("cannot allocate remaining rename destinations: {error}"),
        })?;
    let mut scratch = String::new();
    for &destination in destinations {
        let path = candidate_path(entries, &destination)?;
        if let Some(source) =
            source_in_moved_directory(available, directories, destination, path, &mut scratch)?
        {
            record(source, destination, path)?;
        } else if destination.accepts_rename() {
            pending.push((destination, path));
        }
    }
    pending.sort_unstable_by_key(|(destination, path)| (destination.oid, *path));
    Ok(pending)
}

fn match_exact_leaves(
    changes: &mut ExactTreeChanges,
    directories: &DirectoryMoves,
    bounds: TreeDiffBounds,
) -> Result<(), Error> {
    let max_pairs = changes.sources.len().min(changes.destinations.len());
    if max_pairs == 0 {
        return Ok(());
    }
    let mut available = exact_leaf_sources(&changes.entries, &changes.sources)?;
    let mut matched = std::collections::HashSet::new();
    matched
        .try_reserve(max_pairs.saturating_mul(2))
        .map_err(|error| Error::Resources {
            message: format!("cannot allocate exact rename matches: {error}"),
        })?;
    let mut record = |(source_index, source_path): IndexedPath<'_>,
                      destination: SimilarityCandidate,
                      path: &str|
     -> Result<(), Error> {
        retain_rename(
            &mut changes.renames,
            &mut changes.path_bytes,
            source_path,
            path,
            bounds,
        )?;
        matched.insert(source_index);
        matched.insert(destination.entry_index);
        Ok(())
    };
    let pending = reserve_directory_leaves(
        &mut available,
        directories,
        &changes.entries,
        &changes.destinations,
        &mut record,
    )?;
    for (destination, path) in pending {
        if let Some(source) =
            available.take(destination.oid, destination.mode.kind(), path.as_bytes())
        {
            record(source, destination, path)?;
        }
    }
    changes
        .sources
        .retain(|candidate| !matched.contains(&candidate.entry_index));
    changes
        .destinations
        .retain(|candidate| !matched.contains(&candidate.entry_index));
    Ok(())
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

/// Classify an argument as a revision, two-dot range, or malformed range.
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
        TreeDiffBounds, account_range_identity, append_tree_change, can_score_renames, parse_range,
        range_syntax,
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

    fn commit_trees(
        repository: &GitRepository,
        base: &str,
        target: &str,
    ) -> Result<(gix::ObjectId, gix::ObjectId), Box<dyn std::error::Error>> {
        let tree = |revision: &str| -> Result<gix::ObjectId, Box<dyn std::error::Error>> {
            Ok(gix::ObjectId::from_hex(
                repository.tree_oid(revision)?.as_bytes(),
            )?)
        };
        Ok((tree(base)?, tree(target)?))
    }

    /// A flat rename with an edit, an identical rename and a modification.
    fn renamed_trees()
    -> Result<(GitRepository, gix::ObjectId, gix::ObjectId), Box<dyn std::error::Error>> {
        let repository = GitRepository::new()?;
        let mut lines = String::new();
        for line in 0..2_000 {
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
        let (base, target) = commit_trees(&repository, &base, &target)?;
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
    fn unmatched_directories_count_toward_the_saved_rename_limit() -> TestResult {
        let repository = GitRepository::new()?;
        let nested = "group/".repeat(30);
        let before = format!("before/{nested}report");
        let after = format!("after/{nested}report");
        repository.write_file(&before, b"one\ntwo\nthree\nbefore\n")?;
        repository.add_all()?;
        repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file(&before)?;
        repository.write_file(&after, b"one\ntwo\nthree\nafter\n")?;
        repository.add_all()?;
        repository.commit_at("changed", 1_700_000_001)?;

        // Each side has one file and 31 unmatched directories. The v1
        // comparison limit skips all 32 * 32 possible pairings.
        let snapshot = GitBackend::open(repository.path())?.inspect("HEAD", "auto")?;
        assert_eq!(snapshot.changes.len(), 2);
        assert_eq!(snapshot.renames, []);
        Ok(())
    }

    #[test]
    fn only_empty_children_of_moved_directories_are_rename_destinations() -> TestResult {
        let repository = GitRepository::new()?;
        repository.write_file("root-old", b"")?;
        repository.write_file("before/empty", b"")?;
        repository.write_file("before/anchor", b"old\n")?;
        repository.add_all()?;
        repository.commit_at("base", 1_700_000_000)?;
        for path in ["root-old", "before/empty", "before/anchor"] {
            repository.remove_file(path)?;
        }
        repository.write_file("root-new", b"")?;
        repository.write_file("after/empty", b"")?;
        repository.write_file("after/anchor", b"new\n")?;
        repository.add_all()?;
        repository.commit_at("changed", 1_700_000_001)?;

        let snapshot = GitBackend::open(repository.path())?.inspect("HEAD", "auto")?;
        assert_eq!(snapshot.changes.len(), 6);
        assert_eq!(
            snapshot.renames,
            [("before/empty".into(), "after/empty".into())]
        );
        Ok(())
    }

    #[test]
    fn duplicate_blob_prefers_the_same_basename_after_one_hundred_sources() -> TestResult {
        let repository = GitRepository::new()?;
        for number in 0..100 {
            repository.write_file(format!("a/{number:03}"), b"same\n")?;
        }
        repository.write_file("z/chosen", b"same\n")?;
        repository.add_all()?;
        repository.commit_at("base", 1_700_000_000)?;
        for number in 0..100 {
            repository.remove_file(format!("a/{number:03}"))?;
        }
        repository.remove_file("z/chosen")?;
        repository.write_file("chosen", b"same\n")?;
        repository.add_all()?;
        repository.commit_at("changed", 1_700_000_001)?;

        let snapshot = GitBackend::open(repository.path())?.inspect("HEAD", "auto")?;
        assert_eq!(snapshot.changes.len(), 102);
        assert_eq!(snapshot.renames, [("z/chosen".into(), "chosen".into())]);
        Ok(())
    }

    #[test]
    fn exact_directory_moves_keep_duplicate_file_ids_with_their_directory() -> TestResult {
        let repository = GitRepository::new()?;
        repository.write_file("A/a.txt", b"A anchor\n")?;
        repository.write_file("A/x.txt", b"duplicate\n")?;
        repository.write_file("B/b.txt", b"B anchor\n")?;
        repository.write_file("B/x.txt", b"duplicate\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;

        for path in ["A/a.txt", "A/x.txt", "B/b.txt", "B/x.txt"] {
            repository.remove_file(path)?;
        }
        repository.write_file("z/a.txt", b"A anchor\n")?;
        repository.write_file("z/x.txt", b"duplicate\n")?;
        repository.write_file("a/b.txt", b"B anchor\n")?;
        repository.write_file("a/x.txt", b"duplicate\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base, &target)?;
        let backend = GitBackend::open(repository.path())?;
        let changes = backend.tree_changes(base, target, TREE_DIFF_BOUNDS)?;

        assert_eq!(
            changes.renames,
            [
                ("A/a.txt".to_owned(), "z/a.txt".to_owned()),
                ("A/x.txt".to_owned(), "z/x.txt".to_owned()),
                ("B/b.txt".to_owned(), "a/b.txt".to_owned()),
                ("B/x.txt".to_owned(), "a/x.txt".to_owned()),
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
    fn edited_renames_include_the_object_bound_and_prefer_equal_score_basenames() -> TestResult {
        let repository = GitRepository::new()?;
        let common = "a".repeat(63);
        let old = format!("{common}\n{}\n", "x".repeat(63));
        let new = format!("{common}\n{}\n", "y".repeat(63));
        let sources = ["A/alpha", "B/unused", "C/preferred"];
        for path in sources {
            repository.write_file(path, old.as_bytes())?;
        }
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        for path in sources {
            repository.remove_file(path)?;
        }
        for path in ["new/first", "new/preferred"] {
            repository.write_file(path, new.as_bytes())?;
        }
        repository.add_all()?;
        let target = repository.commit_at("changed", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base, &target)?;
        let bounds = TreeDiffBounds {
            object_bytes: u64::try_from(old.len())?,
            ..TREE_DIFF_BOUNDS
        };
        let changes = GitBackend::open(repository.path())?.tree_changes(base, target, bounds)?;

        assert_eq!(changes.entries.len(), 5);
        assert_eq!(
            changes.renames,
            [
                ("A/alpha".into(), "new/first".into()),
                ("C/preferred".into(), "new/preferred".into()),
            ]
        );
        Ok(())
    }

    #[test]
    fn one_source_cannot_be_reused_for_multiple_edited_destinations() -> TestResult {
        let repository = GitRepository::new()?;
        let old = b"first line\nsecond line\nthird line\n";
        let new = b"first line\nsecond line\nchanged line\n";
        repository.write_file("old.txt", old)?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("old.txt")?;
        for path in ["new-a.txt", "new-b.txt"] {
            repository.write_file(path, new)?;
        }
        repository.add_all()?;
        let target = repository.commit_at("changed", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base, &target)?;
        let changes =
            GitBackend::open(repository.path())?.tree_changes(base, target, TREE_DIFF_BOUNDS)?;

        assert_eq!(changes.entries.len(), 3);
        assert_eq!(changes.renames, [("old.txt".into(), "new-a.txt".into())]);
        Ok(())
    }

    #[test]
    fn changed_paths_fit_the_exact_path_text_budget() -> TestResult {
        let repository = GitRepository::new()?;
        repository.write_file("old.txt", b"old\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("old.txt")?;
        repository.write_file("new.txt", b"new\n")?;
        repository.add_all()?;
        let target = repository.commit_at("changed", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base, &target)?;
        let bounds = TreeDiffBounds {
            path_bytes: "old.txt".len() + "new.txt".len(),
            ..TREE_DIFF_BOUNDS
        };
        let changes = GitBackend::open(repository.path())?.tree_changes(base, target, bounds)?;

        assert_eq!(changes.entries.len(), 2);
        assert_eq!(changes.renames, []);
        Ok(())
    }

    #[test]
    fn exact_rename_pairs_large_blobs_without_reading_them() -> TestResult {
        let repository = GitRepository::new()?;
        let contents = [b'x'; 256];
        repository.write_file("old.txt", &contents)?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.rename("old.txt", "new.txt")?;
        repository.add_all()?;
        let target = repository.commit_at("changed", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base, &target)?;
        let bounds = TreeDiffBounds {
            object_bytes: 128,
            ..TREE_DIFF_BOUNDS
        };
        let changes = GitBackend::open(repository.path())?.tree_changes(base, target, bounds)?;

        assert_eq!(changes.entries.len(), 2);
        assert_eq!(changes.renames, [("old.txt".into(), "new.txt".into())]);
        Ok(())
    }

    #[test]
    fn gitlink_destination_is_not_loaded_as_a_similarity_blob() -> TestResult {
        let repository = GitRepository::new()?;
        repository.write_file("old.txt", b"removed blob\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("old.txt")?;
        repository.add_all()?;
        repository.stage_gitlink("submodule", &base)?;
        let target = repository.commit_at("changed", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base, &target)?;
        let changes =
            GitBackend::open(repository.path())?.tree_changes(base, target, TREE_DIFF_BOUNDS)?;

        assert_eq!(changes.entries.len(), 2);
        assert_eq!(changes.renames, []);
        Ok(())
    }

    #[test]
    fn one_sided_missing_blob_is_not_loaded_for_similarity() -> TestResult {
        let repository = GitRepository::new()?;
        let missing_commit = "1111111111111111111111111111111111111111";
        repository.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{missing_commit},old/submodule"),
        ])?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.git(&["update-index", "--force-remove", "old/submodule"])?;
        let missing_blob = "2222222222222222222222222222222222222222";
        repository.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{missing_blob},new.txt"),
        ])?;
        let base = gix::ObjectId::from_hex(repository.tree_oid(&base)?.as_bytes())?;
        let target = gix::ObjectId::from_hex(
            repository
                .git(&["write-tree", "--missing-ok"])?
                .trim()
                .as_bytes(),
        )?;
        let changes =
            GitBackend::open(repository.path())?.tree_changes(base, target, TREE_DIFF_BOUNDS)?;

        assert_eq!(changes.entries.len(), 2);
        assert_eq!(changes.renames, []);
        Ok(())
    }

    #[test]
    fn bounded_similarity_keeps_small_renames_and_skips_large_blob_reads() -> TestResult {
        let repository = GitRepository::new()?;
        let mut large = String::new();
        let mut small = String::new();
        for line in 0..1_000 {
            writeln!(large, "large line {line}")?;
        }
        for line in 0..12 {
            writeln!(small, "small line {line}")?;
        }
        let large_old = large.replace("large line 3\n", "older large line\n");
        let large_edited = large.replace("large line 7\n", "edited large line\n");
        let small_edited = small.replace("small line 7\n", "edited small\n");
        repository.write_file("large-identical-old.txt", large.as_bytes())?;
        repository.write_file("large-edited-old.txt", large_old.as_bytes())?;
        repository.write_file("small-old.txt", small.as_bytes())?;
        repository.add_all()?;
        let base_commit = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("large-identical-old.txt")?;
        repository.remove_file("large-edited-old.txt")?;
        repository.remove_file("small-old.txt")?;
        repository.write_file("large-identical-new.txt", large.as_bytes())?;
        repository.write_file("large-edited-new.txt", large_edited.as_bytes())?;
        repository.write_file("small-new.txt", small_edited.as_bytes())?;
        repository.add_all()?;
        let target_commit = repository.commit_at("target", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base_commit, &target_commit)?;
        let backend = GitBackend::open(repository.path())?;
        let tree_size = |id| -> Result<u64, Box<dyn std::error::Error>> {
            Ok(backend.repository.find_header(id)?.size())
        };
        let small_blob_size =
            |commit: &str, path: &str| -> Result<u64, Box<dyn std::error::Error>> {
                let id = repository.git(&["rev-parse", &format!("{commit}:{path}")])?;
                let id = gix::ObjectId::from_hex(id.trim().as_bytes())?;
                Ok(backend.repository.find_header(id)?.size())
            };
        let changed_paths = [
            "large-identical-old.txt",
            "large-edited-old.txt",
            "small-old.txt",
            "large-identical-new.txt",
            "large-edited-new.txt",
            "small-new.txt",
        ];
        let retained_path_bytes = changed_paths.iter().map(|path| path.len()).sum::<usize>()
            + "large-identical-old.txt".len()
            + "large-identical-new.txt".len()
            + "small-old.txt".len()
            + "small-new.txt".len();
        let total_bytes = 8 * (tree_size(base)? + tree_size(target)?)
            + small_blob_size(&base_commit, "small-old.txt")?
            + small_blob_size(&target_commit, "small-new.txt")?;
        let bounds = TreeDiffBounds {
            object_bytes: 200,
            path_bytes: retained_path_bytes,
            // Allow tree reads for both comparisons and attribute lookups,
            // plus the two in-bound blobs. An oversized blob read exceeds it.
            total_bytes,
            ..TREE_DIFF_BOUNDS
        };
        assert!(small_blob_size(&base_commit, "large-identical-old.txt")? > total_bytes);
        assert!(small_blob_size(&target_commit, "large-edited-new.txt")? > total_bytes);

        let changes = backend.tree_changes(base, target, bounds)?;
        assert_eq!(
            changes.renames,
            [
                (
                    "large-identical-old.txt".to_owned(),
                    "large-identical-new.txt".to_owned()
                ),
                ("small-old.txt".to_owned(), "small-new.txt".to_owned()),
            ]
        );
        assert_eq!(changes.entries.len(), 6);

        let error = backend
            .tree_changes(
                base,
                target,
                TreeDiffBounds {
                    path_bytes: retained_path_bytes - 1,
                    ..bounds
                },
            )
            .expect_err("the mixed exact and fuzzy renames repeat retained paths");
        assert_eq!(error.code(), "repo.resources");
        Ok(())
    }

    #[test]
    fn reordered_lines_do_not_meet_saved_plan_rename_similarity() -> TestResult {
        let repository = GitRepository::new()?;
        let mut before = String::new();
        let mut after = String::new();
        for line in 0..8 {
            writeln!(before, "stable line {line}")?;
            writeln!(after, "stable line {}", 7 - line)?;
        }
        repository.write_file("old.txt", before.as_bytes())?;
        repository.add_all()?;
        let base_commit = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("old.txt")?;
        repository.write_file("new.txt", after.as_bytes())?;
        repository.add_all()?;
        let target_commit = repository.commit_at("target", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base_commit, &target_commit)?;
        let backend = GitBackend::open(repository.path())?;

        let changes = backend.tree_changes(base, target, TREE_DIFF_BOUNDS)?;
        assert_eq!(changes.renames, []);
        assert_eq!(changes.entries.len(), 2);
        Ok(())
    }

    #[test]
    fn one_sided_blob_changes_do_not_load_similarity_data() -> TestResult {
        let repository = GitRepository::new()?;
        repository.write_file("kept.txt", b"same\n")?;
        repository.add_all()?;
        let base_commit = repository.commit_at("base", 1_700_000_000)?;
        repository.write_file("only-add.txt", &vec![b'x'; 260])?;
        repository.add_all()?;
        let target_commit = repository.commit_at("target", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base_commit, &target_commit)?;
        let backend = GitBackend::open(repository.path())?;
        let tree_size = |id| -> Result<u64, Box<dyn std::error::Error>> {
            Ok(backend.repository.find_header(id)?.size())
        };
        let bounds = TreeDiffBounds {
            object_bytes: 200,
            total_bytes: 2 * (tree_size(base)? + tree_size(target)?),
            ..TREE_DIFF_BOUNDS
        };

        let changes = backend.tree_changes(base, target, bounds)?;
        assert_eq!(changes.renames, []);
        assert_eq!(changes.entries.len(), 1);
        Ok(())
    }

    #[test]
    fn configured_large_file_threshold_skips_similarity_below_object_bound() -> TestResult {
        let repository = GitRepository::new()?;
        let mut before = String::new();
        for line in 0..500 {
            writeln!(before, "before line {line}")?;
        }
        let after = before.replace("before line 8\n", "after line 8\n");
        repository.write_file("old.txt", before.as_bytes())?;
        repository.add_all()?;
        let base_commit = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("old.txt")?;
        repository.write_file("new.txt", after.as_bytes())?;
        repository.add_all()?;
        let target_commit = repository.commit_at("target", 1_700_000_001)?;
        repository.git(&["config", "core.bigFileThreshold", "1"])?;
        let (base, target) = commit_trees(&repository, &base_commit, &target_commit)?;
        let backend = GitBackend::open(repository.path())?;
        let tree_size = |id| -> Result<u64, Box<dyn std::error::Error>> {
            Ok(backend.repository.find_header(id)?.size())
        };
        let bounds = TreeDiffBounds {
            object_bytes: 20_000,
            // Tree reads and attribute lookups fit; the blob would not.
            total_bytes: 8 * (tree_size(base)? + tree_size(target)?),
            ..TREE_DIFF_BOUNDS
        };

        let changes = backend.tree_changes(base, target, bounds)?;
        assert_eq!(changes.renames, []);
        assert_eq!(changes.entries.len(), 2);
        Ok(())
    }

    #[test]
    fn binary_blobs_within_object_bound_pair_only_by_identity() -> TestResult {
        let repository = GitRepository::new()?;
        let mut before = vec![b'a'; 180];
        before[40] = 0;
        let mut after = before.clone();
        after[90] = b'b';
        repository.write_file("old.bin", &before)?;
        repository.add_all()?;
        let base_commit = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("old.bin")?;
        repository.write_file("new.bin", &after)?;
        repository.add_all()?;
        let target_commit = repository.commit_at("target", 1_700_000_001)?;
        let (base, target) = commit_trees(&repository, &base_commit, &target_commit)?;
        let backend = GitBackend::open(repository.path())?;
        let bounds = TreeDiffBounds {
            object_bytes: 200,
            ..TREE_DIFF_BOUNDS
        };

        let changes = backend.tree_changes(base, target, bounds)?;
        assert_eq!(changes.renames, []);
        assert_eq!(changes.entries.len(), 2);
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
        let (base, target) = commit_trees(&repository, &base, &target)?;
        let backend = GitBackend::open(repository.path())?;
        let bounds = TreeDiffBounds {
            visits: 2,
            ..TREE_DIFF_BOUNDS
        };

        let error = backend
            .tree_changes(base, target, bounds)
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

    #[test]
    fn rename_comparison_limit_matches_the_pre_upgrade_work_bound() {
        assert!(can_score_renames(20, 50));
        assert!(!can_score_renames(0, usize::MAX));
        assert!(!can_score_renames(1_001, 1));
        assert!(!can_score_renames(usize::MAX, usize::MAX));
    }
}
