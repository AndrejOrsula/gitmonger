//! In-place working-copy checkout for administrative replay.
//!
//! The writer owns it because checkout changes files as well as Git objects.
//! Git's `read-tree` preserves index and work-tree behavior; explicit
//! repository and work-tree paths bind commands to the opened repository.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(test)]
use std::cell::RefCell;

use crate::git_command;
use crate::limits::{
    MAX_GIT_PATH_RECORDS, MAX_GIT_STDERR_BYTES, MAX_GIT_STDOUT_BYTES, MAX_PATH_TEXT_BYTES,
};
use crate::revision::check_revision_cost;
use crate::write::{BackendError, Storage, Writer};

#[cfg(test)]
thread_local! {
    static RESTORE_CHECKOUT_HOOK: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
}

#[cfg(test)]
fn run_restore_checkout_hook() {
    RESTORE_CHECKOUT_HOOK.with(|hook| {
        if let Some(callback) = hook.borrow_mut().as_mut() {
            callback();
        }
    });
}

#[cfg(test)]
struct RestoreCheckoutHookGuard;

#[cfg(test)]
fn install_restore_checkout_hook(callback: impl FnMut() + 'static) -> RestoreCheckoutHookGuard {
    RESTORE_CHECKOUT_HOOK.with(|hook| {
        let previous = hook.borrow_mut().replace(Box::new(callback));
        assert!(
            previous.is_none(),
            "restore checkout hook already installed"
        );
    });
    RestoreCheckoutHookGuard
}

#[cfg(test)]
impl Drop for RestoreCheckoutHookGuard {
    fn drop(&mut self) {
        RESTORE_CHECKOUT_HOOK.with(|hook| {
            hook.borrow_mut().take();
        });
    }
}

/// The repository state needed to restore `HEAD` after an in-place check.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckoutState {
    /// The full object id that `HEAD` named when the state was captured.
    pub head: String,
    /// The full symbolic reference for `HEAD`, or `None` for detached `HEAD`.
    pub branch: Option<String>,
}

/// Paths changed relative to a checkout target.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Dirty {
    /// Tracked paths changed in the index or working copy.
    pub tracked: Vec<PathBuf>,
    /// Untracked and ignored paths present in the working copy.
    pub untracked: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StatusKind {
    Tracked,
    Untracked,
    Ignored,
}

impl Writer {
    /// Return the current `HEAD` object and symbolic branch.
    ///
    /// This is read-only and is available for both persistent and memory
    /// storage. An unborn `HEAD` cannot be used for an in-place check.
    ///
    /// # Errors
    ///
    /// Returns a repository error when `HEAD` cannot be read, is unborn, or
    /// contains a non-UTF-8 symbolic reference.
    pub fn checkout_state(&self) -> Result<CheckoutState, BackendError> {
        let head = self
            .repo
            .head()
            .map_err(|source| BackendError::Repository {
                code: "repo.head".to_owned(),
                message: format!("could not read HEAD: {source}"),
            })?;
        let head_id = head.id().ok_or_else(|| {
            BackendError::new(
                "repo.unborn",
                "cannot capture checkout state for an unborn HEAD",
            )
        })?;
        let branch = head
            .referent_name()
            .map(|name| std::str::from_utf8(name.as_bstr()))
            .transpose()
            .map_err(|source| {
                BackendError::new(
                    "repo.non_utf8_path",
                    format!("HEAD symbolic reference is not UTF-8: {source}"),
                )
            })?
            .map(ToOwned::to_owned);
        Ok(CheckoutState {
            head: head_id.to_string(),
            branch,
        })
    }

    /// Return the repository work-tree path.
    ///
    /// # Errors
    ///
    /// Returns `repo.no_worktree` for a bare repository.
    pub fn work_dir(&self) -> Result<PathBuf, BackendError> {
        self.repo.workdir().map(Path::to_owned).ok_or_else(|| {
            BackendError::new(
                "repo.no_worktree",
                "in-place checkout requires a repository work-tree",
            )
        })
    }

    /// Check out `commit` into the repository work-tree on a detached `HEAD`.
    ///
    /// The current branch reference is never updated. Tracked changes are
    /// rejected before Git is invoked; unrelated untracked and ignored files
    /// remain in place. Git hooks are disabled for this administrative
    /// checkout so a hook cannot become an implicit second check.
    ///
    /// # Errors
    ///
    /// Returns `repo.dirty` for tracked changes, `repo.untracked_clobber` when
    /// an untracked path conflicts with the target, or a repository/process
    /// error when Git cannot complete the checkout.
    pub fn checkout(&mut self, commit: &str) -> Result<(), BackendError> {
        self.reject_checkout_memory("checkout")?;
        let work_dir = self.work_dir()?;
        let current = self.checkout_state()?;
        let commit = self.resolve_checkout_commit(commit)?.to_string();
        let dirty = self.dirtied_against(&current.head)?;
        if !dirty.tracked.is_empty() {
            return Err(BackendError::new(
                "repo.dirty",
                format!(
                    "tracked paths are dirty before checkout: {}",
                    format_paths(&dirty.tracked)
                ),
            ));
        }
        self.refuse_untracked_clobber(&commit, &work_dir)?;
        self.checkout_detached(&commit)
    }

    /// Return tracked and untracked paths relative to `commit`.
    ///
    /// Staged, unstaged, and deleted tracked paths are reported in `tracked`.
    /// A staged addition absent from `commit` is tracked for this purpose; the
    /// restore operation removes its index entry while preserving its bytes as
    /// untracked output. Ignored paths are included in `untracked` so every
    /// checkout can protect them from clobbering.
    ///
    /// # Errors
    ///
    /// Returns a repository error when Git status or diff output cannot be
    /// read, or when a path is not valid UTF-8 for the public path model.
    pub fn dirtied_against(&self, commit: &str) -> Result<Dirty, BackendError> {
        let work_dir = self.work_dir()?;
        let commit = self.resolve_checkout_commit(commit)?.to_string();
        let status_matches_head = self
            .checkout_state()
            .is_ok_and(|state| state.head == commit);
        let mut scan = DirtyScan::new(MAX_GIT_PATH_RECORDS);
        for cached in [false, true] {
            scan.diff(&self.git_bytes(&work_dir, diff_args(&commit, cached))?)?;
        }
        let status = self.git_bytes(
            &work_dir,
            [
                "status",
                "--porcelain=v1",
                "--no-renames",
                "--untracked-files=all",
                "--ignored=matching",
                "-z",
            ],
        )?;
        scan.status(&status, status_matches_head)?;
        Ok(scan.finish())
    }

    /// Restore selected tracked paths to `commit` in both index and work-tree.
    ///
    /// Paths absent from `commit` are removed from the index only, preserving
    /// their working-copy bytes as untracked output. All other untracked and
    /// ignored paths are left untouched. The operation refuses before writing
    /// if any untracked path conflicts with the target tree.
    ///
    /// # Errors
    ///
    /// Returns a repository error when the repository is bare, memory-backed,
    /// the target is invalid, a path is invalid, an untracked path would be
    /// clobbered, or Git rejects restoration. Returns `repo.resources`, before
    /// any change, for more paths or path text than a checkout scan retains.
    pub fn restore_tracked(&mut self, commit: &str, paths: &[PathBuf]) -> Result<(), BackendError> {
        self.reject_checkout_memory("restore_tracked")?;
        if paths.is_empty() {
            return Ok(());
        }
        check_restore_paths(paths)?;
        let work_dir = self.work_dir()?;
        let commit = self.resolve_checkout_commit(commit)?.to_string();
        let (present, absent) = self.classify_restore_paths(&commit, &work_dir, paths)?;
        self.git_restore(&work_dir, &commit, &["--staged", "--worktree"], present)?;
        self.git_restore(&work_dir, &commit, &["--staged"], absent)
    }

    /// Refuse an untracked clobber and split `paths` by presence in `commit`.
    fn classify_restore_paths(
        &self,
        commit: &str,
        work_dir: &Path,
        paths: &[PathBuf],
    ) -> Result<(Vec<String>, Vec<String>), BackendError> {
        self.refuse_untracked_clobber(commit, work_dir)?;
        let target_paths = self.target_paths(commit, work_dir)?;
        partition_restore_paths(paths, &target_paths)
    }

    /// Run `git restore` for any `paths` with literal pathspecs.
    fn git_restore(
        &self,
        work_dir: &Path,
        commit: &str,
        targets: &[&str],
        paths: Vec<String>,
    ) -> Result<(), BackendError> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut args = vec![
            "--literal-pathspecs".to_owned(),
            "restore".to_owned(),
            "--source".to_owned(),
            commit.to_owned(),
        ];
        args.extend(targets.iter().map(|target| (*target).to_owned()));
        args.push("--".to_owned());
        args.extend(paths);
        self.git_bytes(work_dir, args).map(drop)
    }

    /// Restore the work-tree and original symbolic/detached `HEAD`.
    ///
    /// The original branch must still point at [`CheckoutState::head`]. The
    /// branch is checked before and after the tree restore, and reattachment
    /// holds the branch's ref lock while compare-and-swapping `HEAD`.
    /// Git hooks are disabled for the tree restore.
    ///
    /// # Errors
    ///
    /// Returns `repo.branch_moved` or `repo.head_changed` when concurrent
    /// state is detected, `repo.dirty` when tracked content remains changed,
    /// `repo.untracked_clobber` for a protected output, or an explicit
    /// restoration error when the work-tree or `HEAD` edit fails.
    pub fn restore_checkout(&mut self, state: &CheckoutState) -> Result<(), BackendError> {
        self.restore_checkout_inner(state, false)
    }

    /// Restore `HEAD` without clearing tracked changes found after check cleanup.
    ///
    /// This is the check recovery path. Direct callers retain the
    /// `restore_checkout` behavior that cleans tracked edits.
    ///
    /// # Errors
    ///
    /// Returns `repo.dirty` when tracked paths remain changed at recovery time,
    /// or the same errors as [`Self::restore_checkout`].
    pub fn restore_checkout_checked(&mut self, state: &CheckoutState) -> Result<(), BackendError> {
        self.restore_checkout_inner(state, true)
    }

    fn restore_checkout_inner(
        &mut self,
        state: &CheckoutState,
        refuse_tracked: bool,
    ) -> Result<(), BackendError> {
        self.reject_checkout_memory("restore_checkout")?;
        let work_dir = self.work_dir()?;
        let original = self.resolve_checkout_commit(&state.head)?.to_string();
        self.ensure_restore_head_shape(state)?;
        if let Some(branch) = state.branch.as_deref() {
            self.ensure_branch_matches(branch, &original)?;
        }
        let current = self.checkout_state()?;
        if refuse_tracked || current.head != original {
            let dirty = self.dirtied_against(&current.head)?;
            if refuse_tracked && !dirty.tracked.is_empty() {
                return Err(BackendError::new(
                    "repo.dirty",
                    format!(
                        "refusing checkout restoration with tracked changes: {}",
                        format_paths(&dirty.tracked)
                    ),
                ));
            }
            if current.head != original && !dirty.tracked.is_empty() {
                self.restore_tracked(&current.head, &dirty.tracked)?;
            }
        }
        self.refuse_untracked_clobber(&original, &work_dir)?;
        self.checkout_detached(&original)?;
        let branch_lock = if let Some(branch) = state.branch.as_deref() {
            self.ensure_branch_matches(branch, &original)?;
            #[cfg(test)]
            run_restore_checkout_hook();
            Some(self.restore_symbolic_head(branch, &original)?)
        } else {
            None
        };
        self.verify_restored_checkout(state, &original)?;
        drop(branch_lock);
        Ok(())
    }

    /// Replace the checked-out tree with `to`, using `from` as Git's known
    /// current tree.
    ///
    /// `HEAD` remains symbolic when it was symbolic.  Git refuses tracked
    /// changes that cannot be merged and this method performs an additional
    /// path-level check so an untracked file is never overwritten by the
    /// target tree.  The check allows unrelated untracked files to remain in
    /// the work-tree.
    ///
    /// # Errors
    ///
    /// Returns a repository error when the repository is bare, the target
    /// cannot be inspected, an untracked path would be clobbered, or Git
    /// rejects the index/work-tree update.
    pub fn checkout_tree(&mut self, from: &str, to: &str) -> Result<(), BackendError> {
        if self.storage == Storage::Memory {
            return Err(BackendError::Unsupported {
                operation: "checkout_tree".to_owned(),
                message: "checkout_tree is unavailable in memory storage".to_owned(),
            });
        }
        let work_dir = self.repo.workdir().ok_or_else(|| {
            BackendError::new(
                "repo.no_worktree",
                "cannot check out a tree in a bare repository",
            )
        })?;
        let from = self.resolve_tree_oid(from)?;
        let to = self.resolve_tree_oid(to)?;
        self.refuse_untracked_clobber(&to, work_dir)?;

        let mut command = git_command::repository(self.repo.git_dir(), Some(work_dir));
        command
            .arg("read-tree")
            .arg("-u")
            .arg("-m")
            .arg(&from)
            .arg(&to)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let (status, stdout, stderr) = bounded_command_output(command)?;
        if status.success() {
            return Ok(());
        }

        let detail = command_output(&stderr, &stdout);
        let code = git_command::checkout_error(&detail);
        Err(BackendError::new(
            code,
            format!("Git read-tree {from} -> {to} failed: {detail}"),
        ))
    }

    fn reject_checkout_memory(&self, operation: &str) -> Result<(), BackendError> {
        if self.storage == Storage::Memory {
            return Err(BackendError::Unsupported {
                operation: operation.to_owned(),
                message: format!("{operation} is unavailable in memory storage"),
            });
        }
        Ok(())
    }

    fn resolve_checkout_commit(&self, revision: &str) -> Result<gix::ObjectId, BackendError> {
        if revision.is_empty() {
            return Err(BackendError::InvalidInput {
                message: "revision is empty".to_owned(),
            });
        }
        check_revision_cost(revision)
            .map_err(|message| BackendError::new("repo.resources", message))?;
        let id = self
            .repo
            .rev_parse_single(revision)
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("revision `{revision}` could not be resolved: {source}"),
            })?
            .detach();
        let object = self
            .repo
            .find_object(id)
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("revision `{revision}` could not be read: {source}"),
            })?;
        object
            .peel_to_commit()
            .map(|commit| commit.id().detach())
            .map_err(|source| BackendError::InvalidObject {
                oid: revision.to_owned(),
                message: format!("revision `{revision}` is not a commit: {source}"),
            })
    }

    fn checkout_detached(&self, commit: &str) -> Result<(), BackendError> {
        let work_dir = self.work_dir()?;
        let mut command = self.bound_git(&work_dir);
        let hooks_path = self.repo.git_dir().join("HEAD");
        if !hooks_path.is_file() {
            return Err(BackendError::new(
                "repo.hooks",
                format!(
                    "repository HEAD path is not a regular file: {}",
                    hooks_path.display()
                ),
            ));
        }
        let hooks_path = hooks_path.to_str().ok_or_else(|| {
            BackendError::new("repo.non_utf8_path", "repository hooks path is not UTF-8")
        })?;
        command
            .arg("-c")
            .arg(format!("core.hooksPath={hooks_path}"))
            .arg("checkout")
            .arg("--quiet")
            .arg("--no-guess")
            .arg("--detach")
            .arg("--no-overwrite-ignore");
        command
            .arg(commit)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (status, stdout, stderr) = bounded_command_output(command)?;
        if status.success() {
            return Ok(());
        }
        let detail = command_output(&stderr, &stdout);
        let code = git_command::checkout_error(&detail);
        Err(BackendError::new(
            code,
            format!("Git checkout to {commit} failed: {detail}"),
        ))
    }

    fn target_paths(&self, commit: &str, work_dir: &Path) -> Result<Vec<Vec<u8>>, BackendError> {
        let bytes = self.git_bytes(work_dir, ["ls-tree", "-r", "--name-only", "-z", commit])?;
        let mut paths = Vec::new();
        for path in nul_paths(&bytes) {
            checked_path_record(paths.len(), MAX_GIT_PATH_RECORDS)?;
            paths.try_reserve(1).map_err(|error| {
                BackendError::new(
                    "repo.resources",
                    format!("cannot allocate target path index: {error}"),
                )
            })?;
            paths.push(path.to_vec());
        }
        paths.sort_unstable();
        Ok(paths)
    }

    fn ensure_restore_head_shape(&self, state: &CheckoutState) -> Result<(), BackendError> {
        let head = self
            .repo
            .head()
            .map_err(|source| BackendError::Repository {
                code: "repo.head".to_owned(),
                message: format!("could not read HEAD before restoration: {source}"),
            })?;
        let branch = head
            .referent_name()
            .map(|name| std::str::from_utf8(name.as_bstr()))
            .transpose()
            .map_err(|source| {
                BackendError::new(
                    "repo.non_utf8_path",
                    format!("HEAD symbolic reference is not UTF-8: {source}"),
                )
            })?;
        let shape_changed = match (state.branch.as_deref(), branch) {
            (Some(expected), Some(actual)) => expected != actual,
            (Some(_) | None, None) => false,
            (None, Some(_)) => true,
        };
        if shape_changed {
            return Err(BackendError::new(
                "repo.head_changed",
                format!(
                    "HEAD changed during checks: expected `{}`, found `{}`",
                    state.branch.as_deref().unwrap_or("detached"),
                    branch.unwrap_or("detached")
                ),
            ));
        }
        Ok(())
    }

    fn ensure_branch_matches(&self, branch: &str, expected: &str) -> Result<(), BackendError> {
        let mut reference = self
            .repo
            .try_find_reference(branch)
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not read original branch `{branch}`: {source}"),
            })?
            .ok_or_else(|| {
                BackendError::new(
                    "repo.branch_moved",
                    format!("original branch `{branch}` no longer exists"),
                )
            })?;
        let actual = reference
            .peel_to_id()
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not resolve original branch `{branch}`: {source}"),
            })?
            .to_string();
        if actual != expected {
            return Err(BackendError::new(
                "repo.branch_moved",
                format!("original branch `{branch}` moved from `{expected}` to `{actual}`"),
            ));
        }
        Ok(())
    }

    fn verify_restored_checkout(
        &self,
        state: &CheckoutState,
        expected: &str,
    ) -> Result<(), BackendError> {
        if let Some(branch) = state.branch.as_deref() {
            self.ensure_branch_matches(branch, expected)?;
        }
        let current = self.checkout_state()?;
        if current.head != expected {
            return Err(BackendError::new(
                "repo.head_changed",
                format!(
                    "HEAD changed during restoration: expected `{expected}`, found `{}`",
                    current.head
                ),
            ));
        }
        if current.branch != state.branch {
            return Err(BackendError::new(
                "repo.head_changed",
                format!(
                    "HEAD shape changed during restoration: expected `{}`, found `{}`",
                    state.branch.as_deref().unwrap_or("detached"),
                    current.branch.as_deref().unwrap_or("detached")
                ),
            ));
        }
        let dirty = self.dirtied_against(expected)?;
        if !dirty.tracked.is_empty() {
            return Err(BackendError::new(
                "repo.dirty",
                format!(
                    "tracked paths changed during restoration: {}",
                    format_paths(&dirty.tracked)
                ),
            ));
        }
        Ok(())
    }

    fn restore_symbolic_head(
        &self,
        branch: &str,
        expected: &str,
    ) -> Result<gix::lock::Marker, BackendError> {
        let head = self
            .repo
            .try_find_reference("HEAD")
            .map_err(|source| BackendError::Repository {
                code: "repo.head".to_owned(),
                message: format!("could not read detached HEAD before restoration: {source}"),
            })?
            .ok_or_else(|| BackendError::new("repo.head", "HEAD reference is missing"))?;
        let head_target = head.target();
        let actual = head_target.try_id().ok_or_else(|| {
            BackendError::new(
                "repo.head_changed",
                "HEAD became symbolic before restoration",
            )
        })?;
        let expected_id = gix::ObjectId::from_hex(expected.as_bytes()).map_err(|source| {
            BackendError::new(
                "repo.invalid_object",
                format!("invalid expected HEAD object `{expected}`: {source}"),
            )
        })?;
        if actual != expected_id.as_ref() {
            return Err(BackendError::new(
                "repo.head_changed",
                format!("HEAD moved from `{expected}` to `{actual}` during restoration"),
            ));
        }
        let name: gix::refs::FullName = branch.to_owned().try_into().map_err(|source| {
            BackendError::new("repo.head", format!("invalid branch `{branch}`: {source}"))
        })?;
        let branch_lock = self.hold_branch_lock(branch)?;
        self.ensure_branch_matches(branch, expected)?;
        let branch_reference = self
            .repo
            .try_find_reference(branch)
            .map_err(|source| BackendError::Repository {
                code: "repo.refs".to_owned(),
                message: format!("could not read original branch `{branch}`: {source}"),
            })?
            .ok_or_else(|| {
                BackendError::new(
                    "repo.branch_moved",
                    format!("original branch `{branch}` no longer exists"),
                )
            })?;
        let branch_target = branch_reference.target();
        let branch_id = branch_target.try_id().ok_or_else(|| {
            BackendError::new(
                "repo.branch_moved",
                format!("original branch `{branch}` is no longer a direct reference"),
            )
        })?;
        if branch_id != expected_id.as_ref() {
            return Err(BackendError::new(
                "repo.branch_moved",
                format!("original branch `{branch}` moved from `{expected}` to `{branch_id}`"),
            ));
        }
        let head_name = "HEAD".to_owned().try_into().map_err(|source| {
            BackendError::new("repo.head", format!("invalid HEAD name: {source}"))
        })?;
        let edit = gix::refs::transaction::RefEdit {
            change: gix::refs::transaction::Change::Update {
                log: gix::refs::transaction::LogChange {
                    mode: gix::refs::transaction::RefLog::AndReference,
                    force_create_reflog: false,
                    message: "gitmonger restore checkout".into(),
                },
                expected: gix::refs::transaction::PreviousValue::MustExistAndMatch(
                    gix::refs::Target::Object(actual.to_owned()),
                ),
                new: gix::refs::Target::Symbolic(name.clone()),
            },
            name: head_name,
            deref: false,
        };
        self.repo
            .edit_reference(edit)
            .map(|_| branch_lock)
            .map_err(|source| {
                BackendError::new(
                    "repo.head_restore",
                    format!("could not reattach HEAD to `{branch}` while guarded: {source}"),
                )
            })
    }

    fn hold_branch_lock(&self, branch: &str) -> Result<gix::lock::Marker, BackendError> {
        let relative = branch.strip_prefix("refs/").ok_or_else(|| {
            BackendError::new(
                "repo.head_restore",
                format!("cannot guard non-reference branch `{branch}`"),
            )
        })?;
        let resource = self.repo.common_dir().join("refs").join(relative);
        gix::lock::Marker::acquire_to_hold_resource(
            &resource,
            gix::lock::acquire::Fail::Immediately,
            Some(self.repo.common_dir().to_owned()),
            gix_fs::SharedPermissions::Umask,
        )
        .map_err(|source| {
            BackendError::new(
                "repo.head_restore",
                format!("could not guard original branch `{branch}`: {source}"),
            )
        })
    }

    fn resolve_tree_oid(&self, value: &str) -> Result<String, BackendError> {
        check_revision_cost(value)
            .map_err(|message| BackendError::new("repo.resources", message))?;
        let id = self
            .repo
            .rev_parse_single(value)
            .map_err(|error| {
                BackendError::new(
                    "repo.invalid_object",
                    format!("checkout source `{value}` could not be resolved: {error}"),
                )
            })?
            .detach();
        let object = self.repo.find_object(id).map_err(|error| {
            BackendError::new(
                "repo.invalid_object",
                format!("checkout source `{value}` could not be read: {error}"),
            )
        })?;
        object
            .peel_to_tree()
            .map(|tree| tree.id.to_string())
            .map_err(|error| {
                BackendError::new(
                    "repo.invalid_object",
                    format!("checkout source `{value}` is not tree-like: {error}"),
                )
            })
    }

    fn refuse_untracked_clobber(&self, target: &str, work_dir: &Path) -> Result<(), BackendError> {
        let status = self.git_bytes(
            work_dir,
            [
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "--ignored=matching",
                "-z",
            ],
        )?;
        let mut untracked = status_paths(&status);
        let Some(first) = untracked.next() else {
            return Ok(());
        };
        let target_paths =
            self.git_bytes(work_dir, ["ls-tree", "-r", "--name-only", "-z", target])?;
        let mut records = PathRecordBudget::new(MAX_GIT_PATH_RECORDS);
        find_untracked_clobber(
            &target_paths,
            std::iter::once(first).chain(untracked),
            &mut records,
        )
    }

    fn bound_git(&self, work_dir: &Path) -> Command {
        git_command::repository(self.repo.git_dir(), Some(work_dir))
    }

    fn git_bytes<I, S>(&self, work_dir: &Path, args: I) -> Result<Vec<u8>, BackendError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = self.bound_git(work_dir);
        for arg in args {
            command.arg(arg.as_ref());
        }
        let (status, stdout, stderr) = bounded_command_output(command)?;
        if !status.success() {
            let detail = command_output(&stderr, &stdout);
            return Err(BackendError::new(
                "repo.checkout",
                format!("Git command failed: {detail}"),
            ));
        }
        Ok(stdout)
    }
}

fn bounded_command_output(
    command: Command,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), BackendError> {
    bounded_command_output_with_limits(command, MAX_GIT_STDOUT_BYTES, MAX_GIT_STDERR_BYTES)
}

fn bounded_command_output_with_limits(
    command: Command,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), BackendError> {
    let output = git_command::output_with_limits(command, None, stdout_limit, stderr_limit)
        .map_err(|error| {
            BackendError::new("repo.checkout", format!("could not run Git: {error}"))
        })?;
    if output.exceeded {
        return Err(BackendError::new(
            "repo.resources",
            format!(
                "Git output exceeds the {stdout_limit} byte stdout or {stderr_limit} byte stderr limit"
            ),
        ));
    }
    Ok((output.status, output.stdout, output.stderr))
}

fn diff_args(commit: &str, cached: bool) -> Vec<String> {
    let mut args = vec!["diff".to_owned()];
    if cached {
        args.push("--cached".to_owned());
    }
    args.extend([
        "--name-only".to_owned(),
        "--no-renames".to_owned(),
        "--no-ext-diff".to_owned(),
        "-z".to_owned(),
        commit.to_owned(),
        "--".to_owned(),
    ]);
    args
}

fn nul_paths(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
}

fn status_paths(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    status_entries(bytes)
        .filter_map(|(kind, path)| match kind {
            StatusKind::Untracked | StatusKind::Ignored => {
                Some(path.strip_suffix(b"/").unwrap_or(path))
            }
            StatusKind::Tracked => None,
        })
        .filter(|path| !path.is_empty())
}

fn status_entries(bytes: &[u8]) -> impl Iterator<Item = (StatusKind, &[u8])> {
    bytes
        .split(|byte| *byte == 0)
        .filter_map(|entry| -> Option<(StatusKind, &[u8])> {
            if entry.len() < 3 || entry[2] != b' ' {
                return None;
            }
            let kind = match &entry[..2] {
                b"??" => StatusKind::Untracked,
                b"!!" => StatusKind::Ignored,
                _ => StatusKind::Tracked,
            };
            let path = entry.get(3..)?;
            let path = path.strip_suffix(b"/").unwrap_or(path);
            (!path.is_empty()).then_some((kind, path))
        })
}

/// Path records read by one working-copy or tree scan.
///
/// A scan may parse several Git outputs. Every record of every output is
/// charged to the same budget, so the limit bounds the scan's total rather
/// than each output separately.
#[derive(Debug)]
struct PathRecordBudget {
    used: usize,
    limit: usize,
}

impl PathRecordBudget {
    const fn new(limit: usize) -> Self {
        Self { used: 0, limit }
    }

    const fn limit(&self) -> usize {
        self.limit
    }

    fn charge(&mut self) -> Result<(), BackendError> {
        self.used = checked_path_record(self.used, self.limit)?;
        Ok(())
    }
}

/// Dirty paths accumulated from the diff and status outputs of one scan.
#[derive(Debug)]
struct DirtyScan {
    records: PathRecordBudget,
    tracked: BTreeSet<PathBuf>,
    untracked: BTreeSet<PathBuf>,
}

impl DirtyScan {
    const fn new(limit: usize) -> Self {
        Self {
            records: PathRecordBudget::new(limit),
            tracked: BTreeSet::new(),
            untracked: BTreeSet::new(),
        }
    }

    /// Add the NUL-separated paths of one `git diff --name-only -z` output.
    fn diff(&mut self, output: &[u8]) -> Result<(), BackendError> {
        let limit = self.records.limit();
        for path in nul_paths(output) {
            self.records.charge()?;
            insert_dirty_path(&mut self.tracked, path, 0, limit)?;
        }
        Ok(())
    }

    /// Add the entries of one `git status --porcelain=v1 -z` output.
    fn status(&mut self, output: &[u8], status_matches_head: bool) -> Result<(), BackendError> {
        let limit = self.records.limit();
        for (kind, path) in status_entries(output) {
            self.records.charge()?;
            match kind {
                StatusKind::Tracked if status_matches_head => {
                    insert_dirty_path(&mut self.tracked, path, self.untracked.len(), limit)?;
                }
                StatusKind::Untracked | StatusKind::Ignored => {
                    insert_dirty_path(&mut self.untracked, path, self.tracked.len(), limit)?;
                }
                StatusKind::Tracked => {}
            }
        }
        Ok(())
    }

    fn finish(self) -> Dirty {
        Dirty {
            tracked: self.tracked.into_iter().collect(),
            untracked: self.untracked.into_iter().collect(),
        }
    }
}

/// Refuse when an untracked or ignored path conflicts with a target listing.
///
/// `target_paths` is one `git ls-tree -r --name-only -z` output. Its records
/// and the untracked records share `records`.
fn find_untracked_clobber<'u>(
    target_paths: &[u8],
    untracked: impl Iterator<Item = &'u [u8]>,
    records: &mut PathRecordBudget,
) -> Result<(), BackendError> {
    let mut indexed_target_paths = Vec::new();
    for path in nul_paths(target_paths) {
        records.charge()?;
        indexed_target_paths.try_reserve(1).map_err(|error| {
            BackendError::new(
                "repo.resources",
                format!("cannot allocate target path index: {error}"),
            )
        })?;
        indexed_target_paths.push(path);
    }
    indexed_target_paths.sort_unstable();
    for path in untracked {
        records.charge()?;
        if sorted_paths_conflict(&indexed_target_paths, path) {
            let path = String::from_utf8_lossy(path);
            return Err(BackendError::new(
                "repo.untracked_clobber",
                format!("untracked path `{path}` would be overwritten by checkout"),
            ));
        }
    }
    Ok(())
}

fn checked_path_record(records: usize, limit: usize) -> Result<usize, BackendError> {
    records
        .checked_add(1)
        .filter(|count| *count <= limit)
        .ok_or_else(|| path_record_limit(limit))
}

fn path_record_limit(limit: usize) -> BackendError {
    BackendError::new(
        "repo.resources",
        format!("Git output exceeds {limit} path records"),
    )
}

fn insert_dirty_path(
    paths: &mut BTreeSet<PathBuf>,
    path: &[u8],
    other_path_count: usize,
    limit: usize,
) -> Result<(), BackendError> {
    let path = path_from_bytes(path)?;
    if !paths.contains(&path) && paths.len().saturating_add(other_path_count) >= limit {
        return Err(path_record_limit(limit));
    }
    paths.insert(path);
    Ok(())
}

fn sorted_path_present<T: AsRef<[u8]>>(target_paths: &[T], path: &[u8]) -> bool {
    if target_paths
        .binary_search_by(|candidate| candidate.as_ref().cmp(path))
        .is_ok()
    {
        return true;
    }
    let next = target_paths.partition_point(|candidate| {
        let candidate = candidate.as_ref();
        match candidate.strip_prefix(path) {
            Some(rest) => rest.first().is_none_or(|byte| *byte < b'/'),
            None => candidate < path,
        }
    });
    target_paths.get(next).is_some_and(|candidate| {
        let candidate = candidate.as_ref();
        candidate.starts_with(path) && candidate.get(path.len()) == Some(&b'/')
    })
}

fn sorted_paths_conflict(target_paths: &[&[u8]], path: &[u8]) -> bool {
    sorted_path_present(target_paths, path)
        || path.iter().enumerate().any(|(index, byte)| {
            *byte == b'/'
                && target_paths
                    .binary_search_by(|candidate| (*candidate).cmp(&path[..index]))
                    .is_ok()
        })
}

fn path_from_bytes(path: &[u8]) -> Result<PathBuf, BackendError> {
    let path = std::str::from_utf8(path).map_err(|source| {
        BackendError::new(
            "repo.non_utf8_path",
            format!("Git returned a non-UTF-8 path: {source}"),
        )
    })?;
    Ok(PathBuf::from(path))
}

fn path_to_git(path: &Path) -> Result<String, BackendError> {
    let path = path.to_str().ok_or_else(|| {
        BackendError::new("repo.non_utf8_path", "checkout path is not valid UTF-8")
    })?;
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains("//")
        || path
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
    {
        return Err(BackendError::new(
            "repo.path_conflict",
            format!("invalid checkout path `{path}`"),
        ));
    }
    Ok(path.to_owned())
}

fn format_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn command_output(stderr: &[u8], stdout: &[u8]) -> String {
    let bytes = if stderr.is_empty() { stdout } else { stderr };
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    if text.is_empty() {
        "no diagnostic output".to_owned()
    } else {
        text.to_owned()
    }
}

/// Split unique paths into those present in and absent from the target.
fn partition_restore_paths(
    paths: &[PathBuf],
    target_paths: &[Vec<u8>],
) -> Result<(Vec<String>, Vec<String>), BackendError> {
    let mut present = Vec::new();
    let mut absent = Vec::new();
    let mut seen = BTreeSet::new();
    for path in paths {
        let path = path_to_git(path)?;
        if !seen.insert(path.clone()) {
            continue;
        }
        if sorted_path_present(target_paths, path.as_bytes()) {
            present.push(path);
        } else {
            absent.push(path);
        }
    }
    Ok((present, absent))
}

/// Refuse a caller-built path list larger than a checkout scan could retain.
fn check_restore_paths(paths: &[PathBuf]) -> Result<(), BackendError> {
    if paths.len() > MAX_GIT_PATH_RECORDS {
        return Err(BackendError::new(
            "repo.resources",
            format!(
                "restoration names {} paths; limit is {MAX_GIT_PATH_RECORDS}",
                paths.len()
            ),
        ));
    }
    let bytes = paths.iter().fold(0_usize, |total, path| {
        total.saturating_add(path.as_os_str().len())
    });
    if bytes > MAX_PATH_TEXT_BYTES {
        return Err(BackendError::new(
            "repo.resources",
            format!("restoration path text exceeds {MAX_PATH_TEXT_BYTES} bytes"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::error::Error as StdError;
    use std::fs;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use gitmonger_fixtures::GitRepository;

    use super::{
        CheckoutState, DirtyScan, PathRecordBudget, bounded_command_output_with_limits,
        checked_path_record, find_untracked_clobber, install_restore_checkout_hook,
        sorted_paths_conflict, status_paths,
    };
    use crate::write::{Storage, Writer};

    type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

    #[test]
    fn detects_file_and_directory_untracked_collisions() {
        let paths: [&[u8]; 2] = [b"a", b"a/b"];
        assert!(sorted_paths_conflict(&paths, b"a"));
        assert!(sorted_paths_conflict(&paths, b"a/b"));
        assert!(sorted_paths_conflict(&paths, b"a/b/c"));
        assert!(!sorted_paths_conflict(&paths, b"ab"));
        assert!(sorted_paths_conflict(&paths, b"a/c"));
    }

    #[test]
    fn parses_untracked_and_ignored_status_records() {
        let paths =
            status_paths(b"?? one.txt\0!! ignored.txt\0 M tracked.txt\0").collect::<Vec<_>>();
        assert_eq!(paths, [b"one.txt".as_slice(), b"ignored.txt".as_slice()]);
    }

    #[test]
    fn sorted_conflict_lookup_keeps_literal_boundary_rules() {
        let paths: [&[u8]; 4] = [b"a", b"a/child", b"a.txt", b"z/child"];
        assert!(sorted_paths_conflict(&paths, b"a"));
        assert!(sorted_paths_conflict(&paths, b"a/child/grandchild"));
        assert!(sorted_paths_conflict(&paths, b"z"));
        assert!(!sorted_paths_conflict(&paths, b"ab"));
        assert!(sorted_paths_conflict(&paths, b"a/childish"));
        let child_only: [&[u8]; 1] = [b"a/child"];
        assert!(!sorted_paths_conflict(&child_only, b"a/childish"));
        assert!(sorted_paths_conflict(&paths, b"a.txt/child"));
    }

    #[test]
    fn sorted_conflict_lookup_skips_lexical_sibling_before_descendant() {
        let paths: [&[u8]; 2] = [b"a!", b"a/b"];
        assert!(sorted_paths_conflict(&paths, b"a"));
        let non_utf8: [&[u8]; 2] = [b"a!", b"a/\xff"];
        assert!(sorted_paths_conflict(&non_utf8, b"a"));
    }

    #[test]
    fn path_record_limit_is_checked_before_retaining_the_next_record() {
        assert_eq!(checked_path_record(0, 2).expect("first"), 1);
        assert_eq!(checked_path_record(1, 2).expect("second"), 2);
        assert_eq!(
            checked_path_record(2, 2)
                .expect_err("third exceeds injected cap")
                .code(),
            "repo.resources"
        );
    }

    #[test]
    fn dirty_scan_shares_one_record_limit_across_git_outputs() {
        let unstaged: &[u8] = b"a.txt\0b.txt\0";
        let staged: &[u8] = b"a.txt\0b.txt\0";
        let status: &[u8] = b" M a.txt\0?? u.txt\0";

        let mut alone = DirtyScan::new(3);
        alone
            .diff(unstaged)
            .expect("unstaged diff alone is under the cap");
        let mut alone = DirtyScan::new(3);
        alone
            .diff(staged)
            .expect("staged diff alone is under the cap");
        let mut alone = DirtyScan::new(3);
        alone
            .status(status, true)
            .expect("status alone is under the cap");

        let mut diffs = DirtyScan::new(3);
        diffs.diff(unstaged).expect("first diff is under the cap");
        let error = diffs
            .diff(staged)
            .expect_err("both diffs together exceed the cap");
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(error.message(), "Git output exceeds 3 path records");

        let mut diff_and_status = DirtyScan::new(3);
        diff_and_status
            .diff(unstaged)
            .expect("diff is under the cap");
        let error = diff_and_status
            .status(status, true)
            .expect_err("diff and status together exceed the cap");
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(error.message(), "Git output exceeds 3 path records");

        let mut within = DirtyScan::new(4);
        within.diff(unstaged).expect("first diff fits the cap");
        within.diff(staged).expect("second diff fits the cap");
        let dirty = within.finish();
        assert_eq!(
            dirty.tracked,
            [PathBuf::from("a.txt"), PathBuf::from("b.txt")]
        );
        assert_eq!(dirty.untracked, [] as [PathBuf; 0]);
    }

    #[test]
    fn untracked_clobber_check_shares_one_record_limit_across_git_outputs() {
        let target: &[u8] = b"x.txt\0y.txt\0";
        let untracked: [&[u8]; 2] = [b"u.txt", b"v.txt"];

        find_untracked_clobber(target, std::iter::empty(), &mut PathRecordBudget::new(3))
            .expect("target listing alone is under the cap");
        find_untracked_clobber(
            b"",
            untracked.iter().copied(),
            &mut PathRecordBudget::new(3),
        )
        .expect("untracked status alone is under the cap");

        let error = find_untracked_clobber(
            target,
            untracked.iter().copied(),
            &mut PathRecordBudget::new(3),
        )
        .expect_err("target listing and status together exceed the cap");
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(error.message(), "Git output exceeds 3 path records");

        find_untracked_clobber(
            target,
            untracked.iter().copied(),
            &mut PathRecordBudget::new(4),
        )
        .expect("both outputs fit the cap");
    }

    #[test]
    fn command_output_limit_returns_a_resource_error() -> Result {
        let mut command = Command::new("git");
        command.arg("--version");
        let Err(error) = bounded_command_output_with_limits(command, 1, 1) else {
            return Err("Git version output exceeded no limit".into());
        };
        if error.code() != "repo.resources" || !error.message().contains("1 byte stdout") {
            return Err(format!("unexpected output limit error: {error}").into());
        }
        Ok(())
    }

    #[test]
    fn memory_writer_cannot_change_the_working_copy() -> Result {
        let repository = GitRepository::new()?;
        repository.write_file("tracked.txt", b"tracked\n")?;
        repository.add_all()?;
        repository.commit_at("initial", 1_700_000_000)?;
        let mut writer = Writer::open(repository.path(), Storage::Memory)?;
        let error = match writer.checkout_tree("HEAD", "HEAD") {
            Ok(()) => return Err("memory storage unexpectedly allowed checkout".into()),
            Err(error) => error,
        };
        if error.code() != "repo.unsupported" {
            return Err(format!("unexpected error code: {}", error.code()).into());
        }
        Ok(())
    }

    #[test]
    fn ignored_untracked_target_path_is_not_clobbered() -> Result {
        let repository = GitRepository::new()?;
        repository.write_file("old.txt", b"old\n")?;
        repository.add_all()?;
        let base = repository.commit_at("base", 1_700_000_000)?;
        repository.remove_file("old.txt")?;
        repository.write_file(".gitignore", b"old.txt\n")?;
        repository.write_file("new.txt", b"new\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_001)?;
        repository.write_file("old.txt", b"user\n")?;

        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let error = match writer.checkout_tree(&target, &base) {
            Ok(()) => return Err("checkout unexpectedly overwrote ignored content".into()),
            Err(error) => error,
        };
        if error.code() != "repo.untracked_clobber" {
            return Err(format!("unexpected error code: {}", error.code()).into());
        }
        if fs::read(repository.path().join("old.txt"))? != b"user\n" {
            return Err("untracked content changed".into());
        }
        Ok(())
    }

    #[test]
    fn checkout_detaches_then_restores_symbolic_head_and_untracked_files() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.write_file(".gitignore", b"ignored.txt\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("tracked.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;
            repository.write_file("output.log", b"gate output\n")?;
            repository.write_file("ignored.txt", b"keep\n")?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let state = writer.checkout_state()?;
            assert_eq!(state.head, target);
            assert_eq!(state.branch.as_deref(), Some("refs/heads/main"));
            writer.checkout(&base)?;
            assert_eq!(repository.head_oid()?, base);
            assert!(
                repository
                    .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
                    .is_err()
            );
            assert_eq!(fs::read(repository.path().join("tracked.txt"))?, b"base\n");
            assert_eq!(
                fs::read(repository.path().join("output.log"))?,
                b"gate output\n"
            );
            assert_eq!(fs::read(repository.path().join("ignored.txt"))?, b"keep\n");
            assert_eq!(repository.rev_parse("refs/heads/main")?, target);

            writer.restore_checkout(&state)?;
            assert_eq!(repository.head_oid()?, target);
            assert_eq!(
                repository
                    .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])?
                    .trim(),
                "main"
            );
            assert_eq!(
                fs::read(repository.path().join("tracked.txt"))?,
                b"target\n"
            );
            assert_eq!(
                fs::read(repository.path().join("output.log"))?,
                b"gate output\n"
            );
            assert_eq!(fs::read(repository.path().join("ignored.txt"))?, b"keep\n");
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn checkout_restores_an_original_detached_head() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("tracked.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;
            repository.git(&["checkout", "--quiet", "--detach", &target])?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let state = writer.checkout_state()?;
            assert_eq!(state.branch, None);
            writer.checkout(&base)?;
            writer.restore_checkout(&state)?;
            assert_eq!(repository.head_oid()?, target);
            assert!(
                repository
                    .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
                    .is_err()
            );
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn restore_checkout_checked_refuses_tracked_edit_at_same_head() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let head = repository.commit_at("base", 1_700_000_000)?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let state = writer.checkout_state()?;
            repository.write_file("tracked.txt", b"late edit\n")?;
            repository.git(&["add", "--", "tracked.txt"])?;

            let error = writer
                .restore_checkout_checked(&state)
                .expect_err("same-head tracked edit must be preserved");
            assert_eq!(error.code(), "repo.dirty");
            assert_eq!(repository.head_oid()?, head);
            assert_eq!(
                repository
                    .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])?
                    .trim(),
                "main"
            );
            assert_eq!(
                fs::read(repository.path().join("tracked.txt"))?,
                b"late edit\n"
            );
            assert_eq!(
                repository.git(&["show", ":tracked.txt"])?.trim(),
                "late edit"
            );
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn checkout_rejects_tracked_changes_but_allows_untracked_output() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("tracked.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;
            repository.write_file("tracked.txt", b"user edit\n")?;
            repository.write_file("output.log", b"untracked\n")?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let error = writer
                .checkout(&target)
                .expect_err("tracked edits must reject checkout");
            assert_eq!(error.code(), "repo.dirty");
            assert_eq!(repository.head_oid()?, target);
            assert_eq!(
                fs::read(repository.path().join("tracked.txt"))?,
                b"user edit\n"
            );

            repository.write_file("tracked.txt", b"target\n")?;
            writer.checkout(&base)?;
            assert_eq!(repository.head_oid()?, base);
            assert_eq!(
                fs::read(repository.path().join("output.log"))?,
                b"untracked\n"
            );
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn dirtied_against_reports_index_worktree_deletion_and_untracked_paths() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("staged.txt", b"base\n")?;
            repository.write_file("deleted.txt", b"delete me\n")?;
            repository.write_file("unstaged.txt", b"base\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_000)?;
            repository.write_file("staged.txt", b"staged\n")?;
            repository.add_all()?;
            repository.write_file("unstaged.txt", b"unstaged\n")?;
            repository.git(&["rm", "--quiet", "--cached", "deleted.txt"])?;
            repository.write_file("untracked.txt", b"untracked\n")?;

            let writer = Writer::open(repository.path(), Storage::Persistent)?;
            let dirty = writer.dirtied_against(&target)?;
            assert!(dirty.tracked.contains(&PathBuf::from("staged.txt")));
            assert!(dirty.tracked.contains(&PathBuf::from("unstaged.txt")));
            assert!(dirty.tracked.contains(&PathBuf::from("deleted.txt")));
            assert!(dirty.untracked.contains(&PathBuf::from("untracked.txt")));
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn dirtied_against_uses_the_requested_commit_not_head_status() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("tracked.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;
            repository.git(&["read-tree", "-m", "-u", &base])?;

            let writer = Writer::open(repository.path(), Storage::Persistent)?;
            let dirty = writer.dirtied_against(&base)?;
            assert_eq!(dirty.tracked, [] as [PathBuf; 0]);
            assert_eq!(dirty.untracked, [] as [PathBuf; 0]);
            assert_eq!(repository.head_oid()?, target);
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn restore_tracked_restores_files_and_unstages_gate_additions() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("changed.txt", b"target\n")?;
            repository.write_file("deleted.txt", b"restore\n")?;
            repository.write_file("*.txt", b"literal\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_000)?;
            repository.write_file("changed.txt", b"gate edit\n")?;
            repository.remove_file("deleted.txt")?;
            repository.write_file("*.txt", b"gate literal\n")?;
            repository.write_file("gate-output.txt", b"keep as output\n")?;
            repository.write_file("user-output.txt", b"user\n")?;
            repository.git(&["add", "--", "gate-output.txt"])?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let dirty = writer.dirtied_against(&target)?;
            assert!(dirty.tracked.contains(&PathBuf::from("changed.txt")));
            assert!(dirty.tracked.contains(&PathBuf::from("deleted.txt")));
            assert!(dirty.tracked.contains(&PathBuf::from("*.txt")));
            assert!(dirty.tracked.contains(&PathBuf::from("gate-output.txt")));
            writer.restore_tracked(&target, &dirty.tracked)?;

            assert_eq!(
                fs::read(repository.path().join("changed.txt"))?,
                b"target\n"
            );
            assert_eq!(
                fs::read(repository.path().join("deleted.txt"))?,
                b"restore\n"
            );
            assert_eq!(fs::read(repository.path().join("*.txt"))?, b"literal\n");
            assert_eq!(
                fs::read(repository.path().join("gate-output.txt"))?,
                b"keep as output\n"
            );
            assert_eq!(
                fs::read(repository.path().join("user-output.txt"))?,
                b"user\n"
            );
            let status = repository.git(&["status", "--porcelain=v1", "--", "gate-output.txt"])?;
            assert_eq!(status.trim(), "?? gate-output.txt");
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn restore_tracked_finds_descendants_after_a_lexical_sibling() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("a!", b"sibling\n")?;
            repository.write_file("a/b", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_000)?;
            repository.write_file("a/b", b"user edit\n")?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            writer.restore_tracked(&target, &[PathBuf::from("a")])?;

            assert_eq!(fs::read(repository.path().join("a/b"))?, b"target\n");
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn restore_checkout_preserves_staged_gate_output() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("tracked.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let state = writer.checkout_state()?;
            writer.checkout(&base)?;
            repository.write_file("gate-output.txt", b"staged output\n")?;
            repository.git(&["add", "--", "gate-output.txt"])?;
            writer.restore_checkout(&state)?;

            assert_eq!(repository.head_oid()?, target);
            assert_eq!(
                fs::read(repository.path().join("gate-output.txt"))?,
                b"staged output\n"
            );
            let status = repository.git(&["status", "--porcelain=v1", "--", "gate-output.txt"])?;
            assert_eq!(status.trim(), "?? gate-output.txt");
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn ignored_checkout_target_is_protected() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file(".gitignore", b"generated.txt\n")?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("generated.txt", b"committed\n")?;
            repository.git(&["add", "--force", "--", "generated.txt"])?;
            let target = repository.commit_at("target", 1_700_000_001)?;
            repository.git(&["reset", "--quiet", "--hard", &base])?;
            repository.write_file("generated.txt", b"user\n")?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let error = writer
                .checkout(&target)
                .expect_err("ignored target must be protected");
            assert_eq!(error.code(), "repo.untracked_clobber");
            assert_eq!(repository.head_oid()?, base);
            assert_eq!(
                fs::read(repository.path().join("generated.txt"))?,
                b"user\n"
            );
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn restore_reports_a_moved_original_branch() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("tracked.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let state = writer.checkout_state()?;
            writer.checkout(&base)?;
            repository.git(&["update-ref", "refs/heads/main", &base])?;
            let error = writer
                .restore_checkout(&state)
                .expect_err("moved branch must not be reattached");
            assert_eq!(error.code(), "repo.branch_moved");
            assert_eq!(repository.head_oid()?, base);
            assert_eq!(repository.rev_parse("refs/heads/main")?, base);
            assert_ne!(target, base);
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn restore_does_not_reattach_while_the_original_branch_is_moving() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("tracked.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let state = writer.checkout_state()?;
            writer.checkout(&base)?;

            let marker_resource = repository.path().join(".git/refs/heads/main");
            let marker_slot = Rc::new(RefCell::new(None));
            let updater_slot = Rc::new(RefCell::new(None));
            let (started_sender, started_receiver) = mpsc::channel();
            let updater_path = repository.path().to_owned();
            let updater_target = base.clone();
            let marker_slot_hook = Rc::clone(&marker_slot);
            let updater_slot_hook = Rc::clone(&updater_slot);
            let hook = install_restore_checkout_hook(move || {
                let marker = gix::lock::Marker::acquire_to_hold_resource(
                    &marker_resource,
                    gix::lock::acquire::Fail::Immediately,
                    None,
                    gix_fs::SharedPermissions::Umask,
                )
                .expect("branch marker");
                let path = updater_path.clone();
                let target = updater_target.clone();
                let sender = started_sender.clone();
                let handle = thread::spawn(move || {
                    sender.send(()).expect("branch updater start");
                    let deadline = Instant::now() + Duration::from_secs(10);
                    loop {
                        let mut command = Command::new("git");
                        for (name, _) in std::env::vars_os() {
                            if name.to_string_lossy().starts_with("GIT_") {
                                command.env_remove(name);
                            }
                        }
                        let status = command
                            .current_dir(&path)
                            .args(["update-ref", "refs/heads/main", &target])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .expect("branch update");
                        if status.success() {
                            return Ok(());
                        }
                        let last_status = status.code();
                        if Instant::now() >= deadline {
                            return Err(format!(
                                "branch update deadline expired; last raw status: {last_status:?}"
                            ));
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                });
                started_receiver.recv().expect("branch updater ready");
                marker_slot_hook.borrow_mut().replace(marker);
                updater_slot_hook.borrow_mut().replace(handle);
            });

            let result = writer.restore_checkout(&state);
            drop(hook);
            drop(marker_slot.borrow_mut().take());
            let updater = updater_slot
                .borrow_mut()
                .take()
                .ok_or("branch updater was not installed")?;
            let updater_result = updater
                .join()
                .map_err(|_| std::io::Error::other("branch updater panicked"))?;
            if let Err(message) = updater_result {
                return Err(std::io::Error::other(message).into());
            }

            let error = result.expect_err("a concurrent branch move must prevent reattachment");
            assert_eq!(error.code(), "repo.head_restore");
            assert_eq!(repository.rev_parse("refs/heads/main")?, base);
            assert_eq!(repository.head_oid()?, target);
            assert!(
                repository
                    .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
                    .is_err()
            );
            assert_ne!(target, base);
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn restore_reports_a_branch_move_after_the_final_precheck() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("tracked.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let state = writer.checkout_state()?;
            writer.checkout(&base)?;

            let path = repository.path().to_owned();
            let branch_target = base.clone();
            let hook = install_restore_checkout_hook(move || {
                let mut command = Command::new("git");
                for (name, _) in std::env::vars_os() {
                    if name.to_string_lossy().starts_with("GIT_") {
                        command.env_remove(name);
                    }
                }
                let status = command
                    .current_dir(path.as_path())
                    .args(["update-ref", "refs/heads/main", &branch_target])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .expect("branch update");
                assert!(status.success(), "branch update status: {status:?}");
            });

            let result = writer.restore_checkout(&state);
            drop(hook);
            let error = result.expect_err("a post-precheck branch move must be rejected");
            assert_eq!(error.code(), "repo.branch_moved");
            assert_eq!(repository.rev_parse("refs/heads/main")?, base);
            assert_eq!(repository.head_oid()?, target);
            assert!(
                repository
                    .git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
                    .is_err()
            );
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[test]
    fn memory_storage_rejects_all_worktree_writes() {
        (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"tracked\n")?;
            repository.add_all()?;
            let head = repository.commit_at("initial", 1_700_000_000)?;
            let mut writer = Writer::open(repository.path(), Storage::Memory)?;
            assert_eq!(
                writer.checkout(&head).expect_err("memory checkout").code(),
                "repo.unsupported"
            );
            assert_eq!(
                writer
                    .restore_tracked(&head, &[PathBuf::from("tracked.txt")])
                    .expect_err("memory restore")
                    .code(),
                "repo.unsupported"
            );
            let state = CheckoutState {
                head,
                branch: Some("refs/heads/main".to_owned()),
            };
            assert_eq!(
                writer
                    .restore_checkout(&state)
                    .expect_err("memory restore")
                    .code(),
                "repo.unsupported"
            );
            Ok(())
        })()
        .expect("checkout fixture");
    }

    #[cfg(unix)]
    #[test]
    fn checkout_disables_post_checkout_hooks() {
        (|| -> Result {
            use std::os::unix::fs::PermissionsExt;

            let repository = GitRepository::new()?;
            repository.write_file("tracked.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("tracked.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;
            fs::create_dir_all(repository.path().join(".git/hooks"))?;
            let hook = repository.path().join(".git/hooks/post-checkout");
            fs::write(&hook, b"#!/bin/sh\nprintf hook > hook-ran.txt\n")?;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            writer.checkout(&base)?;
            assert!(!repository.path().join("hook-ran.txt").exists());
            assert_eq!(repository.head_oid()?, base);
            assert_ne!(target, base);
            Ok(())
        })()
        .expect("checkout fixture");
    }
}
