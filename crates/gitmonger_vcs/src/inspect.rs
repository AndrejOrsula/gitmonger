//! Read-only inspection of a Git repository.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use gix::bstr::BString;
use thiserror::Error as ThisError;

const SUBJECT_LIMIT: usize = 100;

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
    /// Revision ranges are reserved for a later API and are refused here.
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
            Self::NoRepository { .. } => "repo.no_repository",
            Self::InvalidRevision { .. } => "repo.invalid_revision",
            Self::RootTarget { .. } => "repo.root_target",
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
            Self::NoRepository { message, .. }
            | Self::InvalidRevision { message, .. }
            | Self::RootTarget { message, .. }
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
    /// `base = "auto"` selects the target's first parent. Revision ranges are
    /// deliberately rejected until range input has a dedicated contract.
    ///
    /// # Errors
    ///
    /// Returns a typed repository error when a revision, tree, path encoding,
    /// repository state, or unsupported range cannot be represented safely.
    pub fn inspect(&self, target: &str, base: &str) -> Result<Snapshot, Error> {
        reject_range(target)?;
        reject_range(base)?;

        let target_commit = self.resolve_commit(target)?;
        let target_id = target_commit.id().detach();
        let target_tree = target_commit
            .tree_id()
            .map_err(|source| Error::InvalidRevision {
                message: format!("target revision `{target}` has no readable tree: {source}"),
                revision: target.to_owned(),
            })?;
        let target_tree_id = target_tree.detach();
        let parent_count = target_commit.parent_ids().count();

        let base_id = if base == "auto" {
            target_commit
                .parent_ids()
                .next()
                .map(gix::Id::detach)
                .ok_or_else(|| Error::RootTarget {
                    message: format!(
                        "target revision `{target}` is a root commit and has no auto base"
                    ),
                    target: target_id.to_string(),
                })?
        } else {
            self.resolve_commit_id(base)?
        };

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
        let dirty = self.is_dirty()?;

        Ok(Snapshot {
            head,
            branch,
            target: target_id.to_string(),
            base: base_id.to_string(),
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
        let object =
            self.repository
                .find_object(id.detach())
                .map_err(|source| Error::InvalidRevision {
                    message: format!("revision `{revision}` could not be read: {source}"),
                    revision: revision.to_owned(),
                })?;
        let commit = object
            .peel_to_commit()
            .map_err(|source| Error::InvalidRevision {
                message: format!("revision `{revision}` does not identify a commit: {source}"),
                revision: revision.to_owned(),
            })?;
        Ok(commit.id().detach())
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
        while subjects.len() < SUBJECT_LIMIT {
            let Some(id) = next.take() else { break };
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

fn reject_range(revision: &str) -> Result<(), Error> {
    if revision.contains("..") {
        return Err(Error::RangeUnsupported {
            message: format!("revision range `{revision}` is unsupported by repository inspection"),
            revision: revision.to_owned(),
        });
    }
    Ok(())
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
