//! The [`VcsBackend`] implementation for [`Writer`].

use std::path::PathBuf;

use crate::inspect::{Snapshot, TreeEntry};
use crate::limits::{
    MAX_GIT_STDERR_BYTES, MAX_GIT_STDOUT_BYTES, MAX_PUBLICATION_COMMITS, MAX_REMOTE_REFS,
};
use crate::{CheckoutState, Dirty, OperationLock};

use super::{
    BackendError, CommitRecord, CommitSpec, HunkEdit, Published, RefEdit, RefValue, RepoState,
    SignMode, Signature, VcsBackend, Writer,
};

impl VcsBackend for Writer {
    fn inspect(&self, target: &str, base: &str) -> Result<Snapshot, BackendError> {
        self.inspector
            .inspect(target, base)
            .map_err(BackendError::Inspect)
    }

    fn state(&self) -> Result<RepoState, BackendError> {
        let head = self
            .repo
            .head()
            .map_err(|source| BackendError::Repository {
                code: "repo.head".to_owned(),
                message: format!("could not read HEAD: {source}"),
            })?;
        let branch = head
            .referent_name()
            .map(|name| std::str::from_utf8(name.as_bstr()))
            .transpose()
            .map_err(|source| BackendError::Repository {
                code: "repo.head".to_owned(),
                message: format!("branch name is not UTF-8: {source}"),
            })?
            .map(ToOwned::to_owned);
        let head = head.id().map(|id| id.to_string());
        let status = self
            .repo
            .status(gix::progress::Discard)
            .map_err(|source| BackendError::Repository {
                code: "repo.status".to_owned(),
                message: format!("could not initialize repository status: {source}"),
            })?
            .untracked_files(gix::status::UntrackedFiles::Files);
        let changes = status
            .into_iter(Vec::<gix::bstr::BString>::new())
            .map_err(|source| BackendError::Repository {
                code: "repo.status".to_owned(),
                message: format!("could not inspect repository status: {source}"),
            })?;
        let mut dirty = false;
        for item in changes {
            item.map_err(|source| BackendError::Repository {
                code: "repo.status".to_owned(),
                message: format!("could not inspect repository status: {source}"),
            })?;
            dirty = true;
        }
        Ok(RepoState {
            head,
            branch,
            dirty,
        })
    }

    fn read_commit(&self, revision: &str) -> Result<CommitRecord, BackendError> {
        let id = self.resolve_commit_id(revision)?;
        let commit = self
            .repo
            .find_commit(id)
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not read commit `{revision}`: {source}"),
            })?;
        let decoded = commit
            .decode()
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not decode commit `{revision}`: {source}"),
            })?;
        let author = Self::signature_from_actor(decoded.author().map_err(|source| {
            BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not decode author in `{revision}`: {source}"),
            }
        })?)?;
        let committer = Self::signature_from_actor(decoded.committer().map_err(|source| {
            BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not decode committer in `{revision}`: {source}"),
            }
        })?)?;
        let message = String::from_utf8(decoded.message.to_vec()).map_err(|source| {
            BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("commit message `{revision}` is not UTF-8: {source}"),
            }
        })?;
        let mut extra_headers = Vec::new();
        if let Some(encoding) = &decoded.encoding {
            extra_headers.push(("encoding".to_owned(), encoding.to_vec()));
        }
        for (name, value) in &decoded.extra_headers {
            let name =
                String::from_utf8(name.to_vec()).map_err(|source| BackendError::InvalidObject {
                    oid: revision.to_owned(),
                    message: format!("commit header name in `{revision}` is not UTF-8: {source}"),
                })?;
            extra_headers.push((name, value.as_ref().to_vec()));
        }
        Ok(CommitRecord {
            oid: id.to_string(),
            tree: decoded.tree().to_string(),
            parents: decoded.parents().map(|parent| parent.to_string()).collect(),
            author,
            committer,
            message,
            extra_headers,
        })
    }

    fn tree_of(&self, revision: &str) -> Result<String, BackendError> {
        let id = self.resolve_commit_id(revision)?;
        let commit = self
            .repo
            .find_commit(id)
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not read commit `{revision}`: {source}"),
            })?;
        commit
            .tree_id()
            .map(|tree| tree.to_string())
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("could not read tree for `{revision}`: {source}"),
            })
    }

    fn build_tree(
        &mut self,
        base_tree: &str,
        target_tree: &str,
        paths: &[String],
    ) -> Result<String, BackendError> {
        Self::ensure_path_budget(paths.iter().map(String::as_str))?;
        let base_id = self.tree_id(base_tree)?;
        let target_id = self.tree_id(target_tree)?;
        let base = self.bounded_tree(base_id, "base tree")?;
        let target = self.bounded_tree(target_id, "target tree")?;
        let paths = Self::normalized_paths(paths)?;
        let changes = self.validate_tree_changes(&base, &target, &paths)?;

        let mut editor =
            self.repo
                .edit_tree(base_id)
                .map_err(|source| BackendError::Repository {
                    code: "repo.tree".to_owned(),
                    message: format!("could not edit base tree `{base_tree}`: {source}"),
                })?;
        let mut deletions = changes
            .iter()
            .filter(|change| change.target_entry.is_none())
            .collect::<Vec<_>>();
        deletions.sort_unstable_by(|left, right| {
            super::trees::path_depth(&right.path)
                .cmp(&super::trees::path_depth(&left.path))
                .then_with(|| left.path.cmp(&right.path))
        });
        for change in deletions {
            editor
                .remove_leaf(&change.path)
                .map_err(|source| Self::path_conflict(&change.path, source.to_string()))?;
        }
        let mut additions = changes
            .iter()
            .filter(|change| change.target_entry.is_some())
            .collect::<Vec<_>>();
        additions.sort_unstable_by(|left, right| {
            super::trees::path_depth(&left.path)
                .cmp(&super::trees::path_depth(&right.path))
                .then_with(|| left.path.cmp(&right.path))
        });
        for change in additions {
            if let Some(target_entry) = change.target_entry {
                editor
                    .upsert(&change.path, target_entry.mode.kind(), target_entry.oid)
                    .map_err(|source| Self::path_conflict(&change.path, source.to_string()))?;
            }
        }
        let tree =
            editor
                .write()
                .map(gix::Id::detach)
                .map_err(|source| BackendError::Repository {
                    code: "repo.write".to_owned(),
                    message: format!("could not write replay tree: {source}"),
                })?;
        self.ensure_written_trees(tree, changes.iter().map(|change| change.path.as_str()))?;
        Ok(tree.to_string())
    }

    fn build_tree_with_hunks(
        &mut self,
        base_tree: &str,
        target_tree: &str,
        paths: &[String],
        hunks: &[HunkEdit],
    ) -> Result<String, BackendError> {
        if hunks.is_empty() {
            return self.build_tree(base_tree, target_tree, paths);
        }

        Self::ensure_path_budget(
            paths
                .iter()
                .map(String::as_str)
                .chain(hunks.iter().map(|hunk| hunk.path.as_str())),
        )?;
        let full_paths = Self::normalized_paths_strict(paths)?;
        let order = {
            let base_id = self.tree_id(base_tree)?;
            let target_id = self.tree_id(target_tree)?;
            let base = self.bounded_tree(base_id, "base tree")?;
            let target = self.bounded_tree(target_id, "target tree")?;
            self.validate_hunk_edits(&base, &target, &full_paths, hunks)?
        };

        // Build all whole-path edits first. The second editor only changes
        // explicit hunk blobs and therefore never reads or applies text.
        let whole_tree = self.build_tree(base_tree, target_tree, paths)?;
        let whole_tree_id = self.tree_id(&whole_tree)?;
        let mut editor =
            self.repo
                .edit_tree(whole_tree_id)
                .map_err(|source| BackendError::Repository {
                    code: "repo.tree".to_owned(),
                    message: format!("could not edit hunk tree `{whole_tree}`: {source}"),
                })?;
        for index in order {
            let hunk = &hunks[index];
            let kind = Self::hunk_kind(&hunk.path, hunk.mode)?;
            match &hunk.bytes {
                Some(bytes) => {
                    let blob = self
                        .repo
                        .write_blob(bytes)
                        .map_err(|source| BackendError::Repository {
                            code: "repo.write".to_owned(),
                            message: format!(
                                "could not write hunk blob for `{}`: {source}",
                                hunk.path
                            ),
                        })?
                        .detach();
                    editor
                        .upsert(&hunk.path, kind, blob)
                        .map_err(|source| Self::path_conflict(&hunk.path, source.to_string()))?;
                }
                None => {
                    editor
                        .remove_leaf(&hunk.path)
                        .map_err(|source| Self::path_conflict(&hunk.path, source.to_string()))?;
                }
            }
        }
        let tree =
            editor
                .write()
                .map(gix::Id::detach)
                .map_err(|source| BackendError::Repository {
                    code: "repo.write".to_owned(),
                    message: format!("could not write hunk replay tree: {source}"),
                })?;
        self.ensure_written_trees(tree, hunks.iter().map(|hunk| hunk.path.as_str()))?;
        Ok(tree.to_string())
    }

    fn commit(&mut self, spec: &CommitSpec) -> Result<String, BackendError> {
        let commit = self.commit_object(spec)?;
        match spec.sign {
            SignMode::Off => self.write_unsigned_commit(commit),
            SignMode::Native => {
                self.reject_memory("native signing")?;
                // A signature only adds bytes: bound the payload before the
                // signer serializes and receives it.
                super::support::ensure_commit_bytes(&commit, "commit payload to sign")?;
                let options = self.repo.commit_signing_options().map_err(|source| {
                    BackendError::Repository {
                        code: "repo.signing".to_owned(),
                        message: format!(
                            "could not resolve native signing configuration: {source}"
                        ),
                    }
                })?;
                let signed = commit
                    .sign(options)
                    .map_err(|source| BackendError::Repository {
                        code: "repo.signing".to_owned(),
                        message: format!("could not sign commit natively: {source}"),
                    })?;
                // The signature header counts against the same limit.
                self.write_unsigned_commit(signed)
            }
            SignMode::GitBinary => {
                super::support::ensure_commit_bytes(&commit, "commit payload to sign")?;
                self.commit_git_binary(spec)
            }
        }
    }

    fn store_plan(
        &mut self,
        parent: &str,
        text: &str,
        committer: &Signature,
    ) -> Result<String, BackendError> {
        // Resolve the parent and size the commit (a plan commit is never
        // signed) before the blob and tree are written, so a refused plan
        // leaves no unreachable objects.
        let mut spec = CommitSpec {
            tree: String::new(),
            parents: vec![self.resolve_commit_id(parent)?.to_string()],
            author: committer.clone(),
            committer: committer.clone(),
            message: text.to_owned(),
            extra_headers: Vec::new(),
            sign: SignMode::Off,
        };
        self.ensure_unsigned_commit_fits(&spec, "plan commit")?;
        let blob = self
            .repo
            .write_blob(text.as_bytes())
            .map_err(|source| BackendError::Repository {
                code: "repo.write".to_owned(),
                message: format!("could not write plan blob: {source}"),
            })?
            .detach();
        let tree = gix::objs::Tree {
            entries: vec![gix::objs::tree::Entry {
                mode: gix::objs::tree::EntryKind::Blob.into(),
                filename: "plan.toml".into(),
                oid: blob,
            }],
        };
        let tree = self
            .repo
            .write_object(tree)
            .map_err(|source| BackendError::Repository {
                code: "repo.write".to_owned(),
                message: format!("could not write plan tree: {source}"),
            })?
            .detach();
        spec.tree = tree.to_string();
        self.commit(&spec)
    }

    fn runner(&self) -> Result<Signature, BackendError> {
        let configured = self
            .repo
            .committer()
            .ok_or_else(|| BackendError::Repository {
                code: "repo.identity".to_owned(),
                message: "repository committer identity is not configured".to_owned(),
            })?;
        let configured = configured.map_err(|source| BackendError::Repository {
            code: "repo.identity".to_owned(),
            message: format!("could not read repository committer identity: {source}"),
        })?;
        Self::signature_from_actor(configured)
    }

    fn signing_default(&self) -> Result<bool, BackendError> {
        self.repo
            .config_snapshot()
            .try_boolean("commit.gpgSign")
            .map(|value| value.unwrap_or(false))
            .map_err(|source| BackendError::Repository {
                code: "repo.signing".to_owned(),
                message: format!("could not resolve default signing configuration: {source}"),
            })
    }

    fn signature_state(&self, oid: &str) -> Result<char, BackendError> {
        let object = Self::object_id(oid)?;
        let mut command = self.git_command();
        // Audit this object's bytes, not a refs/replace substitute. Display
        // diagnostics can start with "Good" even when the actual status is U.
        command.args([
            "--no-replace-objects",
            "show",
            "--no-show-signature",
            "--no-notes",
            "--no-color",
            "-s",
            "--format=%G?",
            &object.to_string(),
            "--",
        ]);
        let display = format!("{command:?}");
        let output =
            crate::git_command::output(command).map_err(|source| BackendError::Process {
                message: format!("could not run {display}: {source}"),
            })?;
        if output.exceeded {
            return Err(BackendError::new(
                "repo.resources",
                format!(
                    "Git output exceeds the {MAX_GIT_STDOUT_BYTES} byte stdout or {MAX_GIT_STDERR_BYTES} byte stderr limit"
                ),
            ));
        }
        if !output.status.success() {
            return Err(BackendError::Process {
                message: format!(
                    "{display} failed with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ),
            });
        }
        parse_signature_status(&output.stdout).ok_or_else(|| BackendError::Process {
            message: format!(
                "{display} returned malformed signature status: {:?}",
                String::from_utf8_lossy(&output.stdout)
            ),
        })
    }

    fn ref_value(&self, name: &str) -> Result<Option<String>, BackendError> {
        self.ref_target(name)
    }

    fn refs(&self, prefix: &str) -> Result<Vec<RefValue>, BackendError> {
        self.refs_with_prefix(prefix, usize::MAX)
    }

    fn refs_bounded(&self, prefix: &str, limit: usize) -> Result<Vec<RefValue>, BackendError> {
        self.refs_with_prefix(prefix, limit)
    }

    fn edit_refs(&mut self, edits: &[RefEdit], committer: &Signature) -> Result<(), BackendError> {
        self.reject_memory("reference edits")?;
        let mut prepared = Vec::new();
        for edit in edits {
            let name = Self::ref_name(&edit.name)?;
            let expected = match &edit.expected {
                Some(oid) => gix::refs::transaction::PreviousValue::MustExistAndMatch(
                    gix::refs::Target::Object(Self::object_id(oid)?),
                ),
                None => gix::refs::transaction::PreviousValue::MustNotExist,
            };
            let change = match &edit.new {
                Some(oid) => gix::refs::transaction::Change::Update {
                    log: gix::refs::transaction::LogChange {
                        mode: gix::refs::transaction::RefLog::AndReference,
                        force_create_reflog: false,
                        message: "gitmonger".into(),
                    },
                    expected,
                    new: gix::refs::Target::Object(Self::object_id(oid)?),
                },
                None if edit.expected.is_some() => gix::refs::transaction::Change::Delete {
                    expected,
                    log: gix::refs::transaction::RefLog::AndReference,
                },
                None => {
                    return Err(BackendError::RefEdit {
                        name: edit.name.clone(),
                        message: "deleting a reference requires an expected object id".to_owned(),
                    });
                }
            };
            prepared.push(gix::refs::transaction::RefEdit {
                change,
                name,
                deref: false,
            });
        }
        if prepared.is_empty() {
            return Ok(());
        }
        let actor = Self::actor(committer)?;
        let mut time_buf = gix::date::parse::TimeBuf::default();
        let actor = actor.to_ref(&mut time_buf);
        self.repo
            .refs
            .transaction()
            .prepare(
                prepared,
                gix::lock::acquire::Fail::Immediately,
                gix::lock::acquire::Fail::Immediately,
            )
            .map_err(|source| BackendError::Repository {
                code: "repo.ref_prepare".to_owned(),
                message: format!("could not prepare reference edits: {source}"),
            })?
            .commit(Some(actor))
            .map(|_| ())
            .map_err(|source| BackendError::Repository {
                code: "repo.ref_commit".to_owned(),
                message: format!("reference edits were only partially applied: {source}"),
            })
    }

    fn published(&self, target: &str, branch: &str) -> Result<Published, BackendError> {
        let target = self.resolve_commit_id(target)?;
        let remote_values = self.refs_with_prefix("refs/remotes/", MAX_REMOTE_REFS)?;
        let mut remote_refs =
            self.remote_refs_containing(target, remote_values, MAX_PUBLICATION_COMMITS)?;
        remote_refs.sort_unstable();
        let upstream = self
            .repo
            .try_find_reference(branch)
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not read branch `{branch}`: {source}"),
            })?
            .and_then(|reference| reference.remote_tracking_ref_name(gix::remote::Direction::Fetch))
            .transpose()
            .map_err(|source| BackendError::Repository {
                code: "repo.upstream".to_owned(),
                message: format!("could not resolve upstream for `{branch}`: {source}"),
            })?
            .map(|name| name.to_string());
        Ok(Published {
            remote_refs,
            upstream,
        })
    }

    fn read_blob(&self, oid: &str) -> Result<Vec<u8>, BackendError> {
        let oid_value = Self::object_id(oid)?;
        self.repo
            .find_blob(oid_value)
            .map(|blob| blob.data.clone())
            .map_err(|source| BackendError::InvalidObject {
                oid: oid.to_owned(),
                message: format!("could not read blob `{oid}`: {source}"),
            })
    }

    fn read_blob_bounded(&self, oid: &str, limit: usize) -> Result<Vec<u8>, BackendError> {
        Self::read_blob_bounded(self, oid, limit)
    }

    fn read_tree(&self, tree: &str) -> Result<Vec<(String, TreeEntry)>, BackendError> {
        Self::read_tree_bounded(self, tree, usize::MAX)
    }

    fn read_tree_bounded(
        &self,
        tree: &str,
        limit: usize,
    ) -> Result<Vec<(String, TreeEntry)>, BackendError> {
        Self::read_tree_bounded(self, tree, limit)
    }

    fn work_dir(&self) -> Result<PathBuf, BackendError> {
        Self::work_dir(self)
    }

    fn checkout_state(&self) -> Result<CheckoutState, BackendError> {
        Self::checkout_state(self)
    }

    fn checkout(&mut self, commit: &str) -> Result<(), BackendError> {
        Self::checkout(self, commit)
    }

    fn dirtied_against(&self, commit: &str) -> Result<Dirty, BackendError> {
        Self::dirtied_against(self, commit)
    }

    fn restore_tracked(&mut self, commit: &str, paths: &[PathBuf]) -> Result<(), BackendError> {
        Self::restore_tracked(self, commit, paths)
    }

    fn restore_checkout(&mut self, state: &CheckoutState) -> Result<(), BackendError> {
        Self::restore_checkout(self, state)
    }

    fn restore_checkout_checked(&mut self, state: &CheckoutState) -> Result<(), BackendError> {
        Self::restore_checkout_checked(self, state)
    }

    fn gate_note(&self, tree: &str) -> Result<Option<Vec<u8>>, BackendError> {
        Self::gate_note(self, tree)
    }

    fn write_gate_note(
        &mut self,
        tree: &str,
        note: &[u8],
        committer: &Signature,
    ) -> Result<(), BackendError> {
        Self::write_gate_note(self, tree, note, committer)
    }

    fn acquire_operation_lock(&self) -> Result<OperationLock, BackendError> {
        Self::acquire_operation_lock(self)
    }
}

pub(super) fn parse_signature_status(output: &[u8]) -> Option<char> {
    match output {
        [status, b'\n'] | [status, b'\r', b'\n']
            if matches!(
                status,
                b'G' | b'B' | b'U' | b'X' | b'Y' | b'R' | b'E' | b'N'
            ) =>
        {
            Some(char::from(*status))
        }
        _ => None,
    }
}
