//! Repository opening and shared writer operations.

use std::path::Path;
use std::process::Command;

use gix::discover::upwards::Options as DiscoverOptions;
use gix::objs::Kind as ObjectKind;
use gix::open::{Options as OpenOptions, Permissions};
use gix::{ObjectId, Repository};

use crate::inspect::GitBackend;
use crate::limits::{MAX_COMMIT_BYTES, MAX_TAG_DEPTH};

use super::{BackendError, Storage};

/// The gix-backed writer and read adapter.
#[derive(Debug)]
pub struct Writer {
    /// Repository handle used by adjacent VCS seams.
    pub(crate) repo: Repository,
    /// Object-storage mode selected at open time.
    pub(crate) storage: Storage,
    pub(super) inspector: GitBackend,
}

impl Writer {
    /// Open `path` for object and reference operations.
    ///
    /// # Errors
    ///
    /// Returns a typed backend error when the path cannot be opened as a Git
    /// repository or its read-only inspector cannot be initialized.
    pub fn open(path: &Path, storage: Storage) -> Result<Self, BackendError> {
        // Keep user signing/identity configuration, but bind repository state
        // to the discovered paths instead of ambient object/index/namespace
        // overrides. Git subprocesses use the corresponding redirect filter.
        let mut permissions = Permissions::default();
        let isolated = Permissions::isolated();
        permissions.env.objects = isolated.env.objects;
        permissions.env.git_prefix = isolated.env.git_prefix;
        let options = OpenOptions::default().permissions(permissions);
        let repository =
            gix::discover_opts(path, DiscoverOptions::default(), options).map_err(|source| {
                BackendError::Repository {
                    code: "repo.no_repository".to_owned(),
                    message: format!("could not open repository `{}`: {source}", path.display()),
                }
            })?;
        let repository = match storage {
            Storage::Memory => repository.with_object_memory(),
            Storage::Persistent => repository,
        };
        let inspector = GitBackend::open(path).map_err(BackendError::Inspect)?;
        Ok(Self {
            repo: repository,
            storage,
            inspector,
        })
    }

    /// Return a Git command bound to this repository and protected from Git env redirects.
    pub(crate) fn git_command(&self) -> Command {
        crate::git_command::repository(self.repo.git_dir(), self.repo.workdir())
    }

    pub(super) fn reject_memory(&self, operation: &str) -> Result<(), BackendError> {
        if self.storage == Storage::Memory {
            return Err(BackendError::Unsupported {
                operation: operation.to_owned(),
                message: format!("{operation} is unavailable in memory storage"),
            });
        }
        Ok(())
    }

    pub(super) fn object_id(value: &str) -> Result<ObjectId, BackendError> {
        ObjectId::from_hex(value.as_bytes()).map_err(|source| BackendError::InvalidObject {
            oid: value.to_owned(),
            message: format!("invalid object id `{value}`: {source}"),
        })
    }

    pub(super) fn resolve_commit_id(&self, revision: &str) -> Result<ObjectId, BackendError> {
        if revision.is_empty() {
            return Err(BackendError::InvalidInput {
                message: "revision is empty".to_owned(),
            });
        }
        let mut id = if let Ok(full_id) = ObjectId::from_hex(revision.as_bytes()) {
            if self.repo.has_object(full_id) {
                full_id
            } else {
                self.repo
                    .rev_parse_single(revision)
                    .map_err(|source| BackendError::InvalidObject {
                        oid: revision.to_owned(),
                        message: format!("revision `{revision}` could not be resolved: {source}"),
                    })?
                    .detach()
            }
        } else {
            self.repo
                .rev_parse_single(revision)
                .map_err(|source| BackendError::InvalidObject {
                    oid: revision.to_owned(),
                    message: format!("revision `{revision}` could not be resolved: {source}"),
                })?
                .detach()
        };
        // Check each object header before loading it. Generic object peeling
        // materializes the final commit, which is too early for a size guard.
        for depth in 0..=MAX_TAG_DEPTH {
            let header =
                self.repo
                    .find_header(id)
                    .map_err(|source| BackendError::InvalidObject {
                        oid: revision.to_owned(),
                        message: format!(
                            "revision `{revision}` header could not be read: {source}"
                        ),
                    })?;
            if header.size() > MAX_COMMIT_BYTES {
                return Err(BackendError::new(
                    "repo.resources",
                    format!(
                        "commit or tag `{id}` has {} bytes; limit is {MAX_COMMIT_BYTES} bytes",
                        header.size()
                    ),
                ));
            }
            match header.kind() {
                ObjectKind::Commit => return Ok(id),
                ObjectKind::Tag if depth < MAX_TAG_DEPTH => {
                    let tag =
                        self.repo
                            .find_tag(id)
                            .map_err(|source| BackendError::InvalidObject {
                                oid: revision.to_owned(),
                                message: format!("tag `{id}` could not be read: {source}"),
                            })?;
                    id = tag
                        .target_id()
                        .map_err(|source| BackendError::InvalidObject {
                            oid: revision.to_owned(),
                            message: format!("tag `{id}` target could not be read: {source}"),
                        })?
                        .detach();
                }
                ObjectKind::Tag => {
                    return Err(BackendError::new(
                        "repo.resources",
                        "tag chain exceeds 64 objects",
                    ));
                }
                kind => {
                    return Err(BackendError::InvalidObject {
                        oid: revision.to_owned(),
                        message: format!("revision `{revision}` is {kind}, expected commit or tag"),
                    });
                }
            }
        }
        Err(BackendError::new(
            "repo.resources",
            "tag chain exceeds 64 objects",
        ))
    }
}
