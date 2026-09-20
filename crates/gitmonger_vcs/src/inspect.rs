//! Read-only inspection of a Git repository.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use gix::bstr::BString;
use thiserror::Error as ThisError;

const SUBJECT_LIMIT: usize = 100;
const OBJECT_BYTES_LIMIT: u64 = 16 * 1024 * 1024;
const SUBJECT_BYTES_LIMIT: usize = 64 * 1024 * 1024;
const TAG_DEPTH_LIMIT: usize = 64;
const RANGE_COMMIT_LIMIT: usize = 10_000;
const RANGE_MESSAGE_LIMIT: usize = 1024 * 1024;
const RANGE_MESSAGE_TOTAL_LIMIT: usize = 64 * 1024 * 1024;
const RANGE_IDENTITY_LIMIT: usize = 1024 * 1024;
const DESCENDANT_LIMIT: usize = 4096;

type TreeChanges = (Vec<ChangedEntry>, Vec<(String, String)>);

/// A read-only Git repository backend.
pub struct GitBackend {
    repository: gix::Repository,
}

/// A repository snapshot used by planning and checking.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Snapshot {
    /// The object id currently pointed to by `HEAD`, if it is born.
    pub head: Option<String>,
    /// The full branch reference name, or `None` for a detached `HEAD`.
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
        let parsed_range = parse_range(target)?;
        if base.contains("..") {
            return Err(invalid_range(
                base,
                "explicit base must be one revision, not a range",
            ));
        }

        let target_commit = match parsed_range {
            Some((_, head)) => self.resolve_commit(head)?,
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

        let changes = self.tree_changes(base_tree_id, target_tree_id)?;
        let subjects = self.subjects(target_id)?;
        let (head, branch) = self.head_state()?;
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
            changes: changes.0,
            renames: changes.1,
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
            if descendants.len() == DESCENDANT_LIMIT {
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
            if header.size() > 16 * 1024 * 1024 || object_bytes > 64 * 1024 * 1024 {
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
            if commits.len() >= RANGE_COMMIT_LIMIT {
                return Err(invalid_range(
                    range,
                    format!("range exceeds the {RANGE_COMMIT_LIMIT}-commit limit"),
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
        if source_message.len() > RANGE_MESSAGE_LIMIT {
            return Err(invalid_range(
                range,
                format!(
                    "range commit `{current}` message exceeds the {RANGE_MESSAGE_LIMIT}-byte limit"
                ),
            ));
        }
        *message_bytes = message_bytes
            .checked_add(source_message.len())
            .ok_or_else(|| invalid_range(range, "range message size overflow"))?;
        if *message_bytes > RANGE_MESSAGE_TOTAL_LIMIT {
            return Err(invalid_range(
                range,
                format!(
                    "range messages exceed the {RANGE_MESSAGE_TOTAL_LIMIT}-byte aggregate limit"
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

    fn resolve_commit_id(&self, revision: &str) -> Result<gix::ObjectId, Error> {
        if revision.is_empty() {
            return Err(Error::InvalidRevision {
                message: "revision is empty".to_owned(),
                revision: revision.to_owned(),
            });
        }
        let id = self
            .repository
            .rev_parse_single(revision)
            .map_err(|source| Error::InvalidRevision {
                message: format!("revision `{revision}` could not be resolved: {source}"),
                revision: revision.to_owned(),
            })?;
        let mut id = id.detach();
        for depth in 0..=TAG_DEPTH_LIMIT {
            let kind = self.check_object_header(id)?;
            match kind {
                gix::objs::Kind::Commit => return Ok(id),
                gix::objs::Kind::Tag if depth < TAG_DEPTH_LIMIT => {
                    let tag =
                        self.repository
                            .find_tag(id)
                            .map_err(|source| Error::InvalidRevision {
                                revision: revision.into(),
                                message: format!("cannot read tag `{id}`: {source}"),
                            })?;
                    id = tag
                        .target_id()
                        .map_err(|source| Error::InvalidRevision {
                            revision: revision.into(),
                            message: format!("cannot read tag `{id}` target: {source}"),
                        })?
                        .detach();
                }
                gix::objs::Kind::Tag => break,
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

    fn check_object_header(&self, id: gix::ObjectId) -> Result<gix::objs::Kind, Error> {
        let header = self
            .repository
            .find_header(id)
            .map_err(|source| Error::InvalidRevision {
                revision: id.to_string(),
                message: format!("cannot inspect object `{id}` header: {source}"),
            })?;
        if header.size() > OBJECT_BYTES_LIMIT {
            return Err(Error::Resources {
                message: format!("object `{id}` exceeds {OBJECT_BYTES_LIMIT} bytes"),
            });
        }
        Ok(header.kind())
    }

    fn tree_changes(
        &self,
        base_tree_id: gix::ObjectId,
        target_tree_id: gix::ObjectId,
    ) -> Result<TreeChanges, Error> {
        let base_tree = self
            .repository
            .find_tree(base_tree_id)
            .map_err(|source| Error::Diff {
                message: format!("could not read base tree `{base_tree_id}`: {source}"),
            })?;
        let target_tree = self
            .repository
            .find_tree(target_tree_id)
            .map_err(|source| Error::Diff {
                message: format!("could not read target tree `{target_tree_id}`: {source}"),
            })?;
        let options =
            gix::diff::Options::default().with_rewrites(Some(gix::diff::Rewrites::default()));
        let changes = self
            .repository
            .diff_tree_to_tree(Some(&base_tree), Some(&target_tree), Some(options))
            .map_err(|source| Error::Diff {
                message: format!("could not compare base and target trees: {source}"),
            })?;

        let mut entries = Vec::with_capacity(changes.len());
        let mut renames = Vec::new();
        for change in changes {
            append_tree_change(change, &mut entries, &mut renames)?;
        }

        entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        renames.sort_unstable();
        renames.dedup();
        Ok((entries, renames))
    }

    fn subjects(&self, target_id: gix::ObjectId) -> Result<Vec<String>, Error> {
        let mut subjects = Vec::with_capacity(SUBJECT_LIMIT);
        let mut next = Some(target_id);
        let mut retained_bytes = 0usize;
        while subjects.len() < SUBJECT_LIMIT {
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
                .filter(|bytes| *bytes <= SUBJECT_BYTES_LIMIT)
                .ok_or_else(|| Error::Resources {
                    message: "sampled subject text exceeds 64 MiB".into(),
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
            .into_iter(Vec::<BString>::new())
            .map_err(|source| Error::Status {
                message: format!("could not inspect repository status: {source}"),
            })?;
        let mut dirty = false;
        for item in changes {
            item.map_err(|source| Error::Status {
                message: format!("could not inspect repository status: {source}"),
            })?;
            dirty = true;
        }
        Ok(dirty)
    }
}

fn append_tree_change(
    change: gix::object::tree::diff::ChangeDetached,
    entries: &mut Vec<ChangedEntry>,
    renames: &mut Vec<(String, String)>,
) -> Result<(), Error> {
    match change {
        gix::object::tree::diff::ChangeDetached::Addition {
            location,
            entry_mode,
            id,
            ..
        } => {
            if !entry_mode.is_tree() {
                entries.push(ChangedEntry {
                    path: path_string(location.as_ref())?,
                    before: None,
                    after: Some(tree_entry(id, entry_mode)),
                });
            }
        }
        gix::object::tree::diff::ChangeDetached::Deletion {
            location,
            entry_mode,
            id,
            ..
        } => {
            if !entry_mode.is_tree() {
                entries.push(ChangedEntry {
                    path: path_string(location.as_ref())?,
                    before: Some(tree_entry(id, entry_mode)),
                    after: None,
                });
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
                entries.push(ChangedEntry {
                    path: path_string(location.as_ref())?,
                    before,
                    after,
                });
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
                    entries.push(ChangedEntry {
                        path: destination_path,
                        before: None,
                        after: Some(tree_entry(id, entry_mode)),
                    });
                }
            } else {
                if !source_entry_mode.is_tree() {
                    entries.push(ChangedEntry {
                        path: source_path.clone(),
                        before: Some(tree_entry(source_id, source_entry_mode)),
                        after: None,
                    });
                }
                if !entry_mode.is_tree() {
                    entries.push(ChangedEntry {
                        path: destination_path.clone(),
                        before: None,
                        after: Some(tree_entry(id, entry_mode)),
                    });
                }
                if !source_entry_mode.is_tree() && !entry_mode.is_tree() {
                    renames.push((source_path, destination_path));
                }
            }
        }
    }
    Ok(())
}

fn parse_range(range: &str) -> Result<Option<(&str, &str)>, Error> {
    if !range.contains("..") {
        return Ok(None);
    }
    let mut parts = range.split("..");
    let base = parts.next().unwrap_or_default();
    let head = parts.next().unwrap_or_default();
    if parts.next().is_some() || base.is_empty() || head.is_empty() || range.contains("...") {
        return Err(invalid_range(
            range,
            "expected non-empty base and head with exactly one `..` separator",
        ));
    }
    Ok(Some((base, head)))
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

fn account_range_identity(
    range: &str,
    retained_bytes: &mut usize,
    author: &crate::Signature,
) -> Result<(), Error> {
    *retained_bytes = retained_bytes
        .checked_add(author.name.len())
        .and_then(|bytes| bytes.checked_add(author.email.len()))
        .filter(|bytes| *bytes <= RANGE_MESSAGE_TOTAL_LIMIT)
        .ok_or_else(|| invalid_range(range, "range messages and identities exceed 64 MiB"))?;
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
    if identity_bytes > RANGE_IDENTITY_LIMIT {
        return Err(Error::InvalidRevision {
            message: format!(
                "author identity in `{id}` exceeds the {RANGE_IDENTITY_LIMIT}-byte limit"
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

#[cfg(test)]
mod tests {
    use super::{RANGE_MESSAGE_TOTAL_LIMIT, account_range_identity};

    #[test]
    fn range_identity_counts_against_retained_message_budget() {
        let author = crate::Signature {
            name: "name".into(),
            email: "email".into(),
            seconds: 0,
            offset: 0,
        };
        let mut retained = RANGE_MESSAGE_TOTAL_LIMIT - 9;
        account_range_identity("base..head", &mut retained, &author).expect("exact limit");
        assert_eq!(retained, RANGE_MESSAGE_TOTAL_LIMIT);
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
