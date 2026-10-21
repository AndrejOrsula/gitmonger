//! Exclusive repository operation lock.
//!
//! Persistent `apply`, `undo`, `backups --prune --apply` and gated `verify`
//! hold this lock for their whole run. It lives in Git's common directory,
//! next to the refs and notes it protects, so linked worktrees of one
//! repository exclude each other. The file name predates the rename from
//! "gate lock" and is kept so a lock left by an older release is still seen.
//!
//! The lock file records its owner: process ID and, where the platform
//! exposes them, the process start time, the boot ID and the host name. A lock
//! whose owner provably exited can be removed with [`remove_stale_lock`]; one
//! whose owner is running, or cannot be checked, cannot.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};

use crate::limits::MAX_LOCK_PAYLOAD_BYTES;
use crate::write::{BackendError, Storage, Writer};

const LOCK_FILE: &str = "gitmonger-gate.lock";
const PAYLOAD_HEADER: &str = "gitmonger operation lock v1";

/// Identity of the process that took an operation lock.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LockOwner {
    /// Process ID of the owner.
    pub pid: u32,
    /// Process start time in clock ticks since boot, when the platform exposes it.
    pub start_ticks: Option<u64>,
    /// Kernel boot ID of the owner's host, when the platform exposes it.
    pub boot_id: Option<String>,
    /// Host name of the owner, when the platform exposes it.
    pub host: Option<String>,
}

/// Whether the recorded owner of a lock still runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OwnerState {
    /// The owner process still runs on this host.
    Running,
    /// The owner provably exited; the reason says how this was established.
    Exited(String),
    /// Liveness cannot be established from this host; the reason says why.
    Unknown(String),
}

/// An operation lock file found on disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LockInspection {
    /// Path of the lock file.
    pub path: PathBuf,
    /// Recorded owner, or `None` for an empty or unrecognised payload, such as
    /// the empty file older releases wrote.
    pub owner: Option<LockOwner>,
    /// Liveness of the recorded owner.
    pub state: OwnerState,
    payload: Vec<u8>,
}

/// RAII guard for the repository's exclusive operation lock.
///
/// Dropping the guard removes the lock file if it still holds this guard's
/// payload. A process that exits without running destructors leaves the file
/// behind; [`inspect_lock`] and [`remove_stale_lock`] recover from that.
#[must_use = "dropping an OperationLock immediately releases the operation lock"]
#[derive(Debug)]
pub struct OperationLock {
    path: PathBuf,
    payload: Vec<u8>,
}

impl OperationLock {
    /// Take the lock in `common_dir` without waiting.
    ///
    /// # Errors
    ///
    /// Returns `repo.gate_lock` when another operation holds the lock or the
    /// lock file cannot be written.
    pub(crate) fn acquire(common_dir: &Path) -> Result<Self, BackendError> {
        let path = common_dir.join(LOCK_FILE);
        let payload = encode(&current_owner());
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                return Err(lock_error(format!(
                    "operation lock `{}` is held{}; run `gitmonger unlock` to inspect it",
                    path.display(),
                    describe_holder(common_dir)
                )));
            }
            Err(error) => {
                return Err(lock_error(format!(
                    "could not create operation lock `{}`: {error}",
                    path.display()
                )));
            }
        };
        if let Err(error) = file.write_all(&payload).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(lock_error(format!(
                "could not record the owner in operation lock `{}`: {error}",
                path.display()
            )));
        }
        Ok(Self { path, payload })
    }

    /// Return the path of the lock file held by this guard.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl OperationLock {
    /// Remove the lock file with `remove` if it still holds this guard's
    /// payload. `Drop` cannot return a failed removal, so it is logged: the
    /// lock stays until `gitmonger unlock --apply` removes it after this
    /// process exits.
    fn release_with(&self, remove: impl FnOnce(&Path) -> std::io::Result<()>) {
        if !read_payload(&self.path).is_ok_and(|payload| payload == self.payload) {
            return;
        }
        if let Err(error) = remove(&self.path) {
            tracing::warn!(
                path = %self.path.display(),
                %error,
                "could not remove the operation lock; `gitmonger unlock --apply` removes it \
                 once this process has exited"
            );
        }
    }
}

impl Drop for OperationLock {
    fn drop(&mut self) {
        self.release_with(|path| std::fs::remove_file(path));
    }
}

impl Writer {
    /// Take the exclusive operation lock in the repository's common directory.
    ///
    /// Memory-backed writers cannot take the lock because they do not persist
    /// repository state.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError::Unsupported`] for memory storage, or
    /// `repo.gate_lock` when the lock is held or cannot be created.
    pub fn acquire_operation_lock(&self) -> Result<OperationLock, BackendError> {
        if self.storage == Storage::Memory {
            return Err(BackendError::Unsupported {
                operation: "operation lock".to_owned(),
                message: "operation locks are unavailable in memory storage".to_owned(),
            });
        }
        OperationLock::acquire(&self.common_dir())
    }

    /// Return the operation lock file's path in this repository.
    #[must_use]
    pub fn operation_lock_path(&self) -> PathBuf {
        self.common_dir().join(LOCK_FILE)
    }

    /// Git's common directory, with the `worktrees/<name>/../..` spelling a
    /// linked worktree reports resolved, so every worktree names one path.
    fn common_dir(&self) -> PathBuf {
        let common_dir = self.repo.common_dir();
        std::fs::canonicalize(common_dir).unwrap_or_else(|_| common_dir.to_owned())
    }
}

/// Inspect the operation lock in `common_dir`, if one exists.
///
/// # Errors
///
/// Returns `repo.gate_lock` when the lock file exists but cannot be read.
pub fn inspect_lock(common_dir: &Path) -> Result<Option<LockInspection>, BackendError> {
    let path = common_dir.join(LOCK_FILE);
    let payload = match read_payload(&path) {
        Ok(payload) => payload,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(lock_error(format!(
                "could not read operation lock `{}`: {error}",
                path.display()
            )));
        }
    };
    let owner = decode(&payload);
    let state = owner.as_ref().map_or_else(
        || {
            OwnerState::Unknown(
                "the lock records no owner (an older release or an interrupted write)".to_owned(),
            )
        },
        owner_state,
    );
    Ok(Some(LockInspection {
        path,
        owner,
        state,
        payload,
    }))
}

/// Remove an inspected lock whose owner provably exited.
///
/// The file is removed only while it still holds the inspected payload, so a
/// lock taken by a new operation after the inspection is left alone.
///
/// # Errors
///
/// Returns `repo.gate_lock` when the owner is running or its liveness is
/// unknown, when the lock changed since the inspection, or on an I/O failure.
pub fn remove_stale_lock(inspection: &LockInspection) -> Result<(), BackendError> {
    let path = &inspection.path;
    match &inspection.state {
        OwnerState::Exited(_) => {}
        OwnerState::Running => {
            return Err(lock_error(format!(
                "refusing to remove operation lock `{}`: its owner is still running",
                path.display()
            )));
        }
        OwnerState::Unknown(reason) => {
            return Err(lock_error(format!(
                "refusing to remove operation lock `{}`: {reason}; confirm that no gitmonger \
                 process uses this repository, then delete the file",
                path.display()
            )));
        }
    }
    match read_payload(path) {
        Ok(current) if current == inspection.payload => {}
        Ok(_) => {
            return Err(lock_error(format!(
                "operation lock `{}` changed since it was inspected; inspect it again",
                path.display()
            )));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(lock_error(format!(
                "could not reread operation lock `{}`: {error}",
                path.display()
            )));
        }
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(lock_error(format!(
            "could not remove operation lock `{}`: {error}",
            path.display()
        ))),
    }
}

fn lock_error(message: String) -> BackendError {
    BackendError::Repository {
        code: "repo.gate_lock".to_owned(),
        message,
    }
}

fn describe_holder(common_dir: &Path) -> String {
    match inspect_lock(common_dir) {
        Ok(Some(LockInspection {
            owner: Some(owner),
            state,
            ..
        })) => {
            let state = match state {
                OwnerState::Running => "running".to_owned(),
                OwnerState::Exited(reason) => format!("exited: {reason}"),
                OwnerState::Unknown(reason) => format!("liveness unknown: {reason}"),
            };
            format!(" by process {} ({state})", owner.pid)
        }
        _ => String::new(),
    }
}

fn read_payload(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut payload = Vec::new();
    File::open(path)?
        .take(MAX_LOCK_PAYLOAD_BYTES)
        .read_to_end(&mut payload)?;
    Ok(payload)
}

fn current_owner() -> LockOwner {
    let pid = std::process::id();
    LockOwner {
        pid,
        start_ticks: process_start_ticks(pid),
        boot_id: proc_text("/proc/sys/kernel/random/boot_id"),
        host: proc_text("/proc/sys/kernel/hostname"),
    }
}

fn encode(owner: &LockOwner) -> Vec<u8> {
    let mut text = format!("{PAYLOAD_HEADER}\npid {}\n", owner.pid);
    if let Some(ticks) = owner.start_ticks {
        let _ = writeln!(text, "start_ticks {ticks}");
    }
    if let Some(boot_id) = &owner.boot_id {
        let _ = writeln!(text, "boot_id {boot_id}");
    }
    if let Some(host) = &owner.host {
        let _ = writeln!(text, "host {host}");
    }
    text.into_bytes()
}

fn decode(payload: &[u8]) -> Option<LockOwner> {
    let text = std::str::from_utf8(payload).ok()?;
    let mut lines = text.lines();
    if lines.next()? != PAYLOAD_HEADER {
        return None;
    }
    let mut owner = LockOwner {
        pid: 0,
        start_ticks: None,
        boot_id: None,
        host: None,
    };
    let mut pid = None;
    for line in lines {
        let (key, value) = line.split_once(' ')?;
        match key {
            "pid" => pid = Some(value.parse().ok()?),
            "start_ticks" => owner.start_ticks = Some(value.parse().ok()?),
            "boot_id" => owner.boot_id = Some(value.to_owned()),
            "host" => owner.host = Some(value.to_owned()),
            _ => {}
        }
    }
    owner.pid = pid?;
    Some(owner)
}

fn owner_state(owner: &LockOwner) -> OwnerState {
    let here = current_owner();
    if here.start_ticks.is_none() || here.host.is_none() || here.boot_id.is_none() {
        return OwnerState::Unknown(
            "this platform exposes no process start times to check the owner".to_owned(),
        );
    }
    if owner.host != here.host {
        return OwnerState::Unknown(format!(
            "the lock was taken on host {}",
            owner.host.as_deref().unwrap_or("(unrecorded)")
        ));
    }
    if owner.boot_id.is_some() && owner.boot_id != here.boot_id {
        return OwnerState::Exited("the host rebooted since the lock was taken".to_owned());
    }
    let Some(recorded) = owner.start_ticks else {
        return OwnerState::Unknown("the lock records no process start time".to_owned());
    };
    match process_start_ticks(owner.pid) {
        None => OwnerState::Exited(format!("process {} no longer exists", owner.pid)),
        Some(ticks) if ticks != recorded => OwnerState::Exited(format!(
            "process ID {} now belongs to a later process",
            owner.pid
        )),
        Some(_) => OwnerState::Running,
    }
}

fn proc_text(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty() && !text.contains('\n')).then(|| text.to_owned())
}

/// Field 22 of `/proc/<pid>/stat`, counted after the parenthesised command
/// name, which may itself contain spaces and parentheses.
fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;

    use gitmonger_fixtures::GitRepository;

    use super::{
        LockOwner, OwnerState, Writer, decode, encode, inspect_lock, owner_state,
        process_start_ticks, remove_stale_lock,
    };
    use crate::{BackendError, Storage};

    type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

    fn this_process() -> LockOwner {
        super::current_owner()
    }

    /// Collects what a `tracing` subscriber writes.
    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("poisoned capture"))?
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failed_lock_removal_is_logged_and_leaves_the_lock() {
        let result = (|| -> Result {
            let repository = GitRepository::new()?;
            let writer = Writer::open(repository.path(), Storage::Persistent)?;
            let lock = writer.acquire_operation_lock()?;
            let captured = Captured::default();
            let sink = captured.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || sink.clone())
                .with_ansi(false)
                .without_time()
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                lock.release_with(|_| Err(std::io::Error::other("injected removal failure")));
            });
            let logged = String::from_utf8(captured.0.lock().map_err(|_| "poisoned")?.clone())?;
            assert!(logged.contains("WARN"), "no warning logged: {logged}");
            assert!(logged.contains("injected removal failure"), "{logged}");
            assert!(
                logged.contains(&lock.path().display().to_string()),
                "{logged}"
            );
            assert!(logged.contains("gitmonger unlock --apply"), "{logged}");
            assert!(
                lock.path().is_file(),
                "the lock must stay after a failed removal"
            );
            let path = lock.path().to_owned();
            drop(lock);
            assert!(!path.exists());
            Ok(())
        })();
        result.expect("operation lock fixture");
    }

    #[test]
    fn persistent_operation_lock_is_exclusive_and_released() {
        let result = (|| -> Result {
            let repository = GitRepository::new()?;
            let writer = Writer::open(repository.path(), Storage::Persistent)?;
            let second_writer = Writer::open(repository.path(), Storage::Persistent)?;
            let lock_path = repository.path().join(".git/gitmonger-gate.lock");

            let first = writer.acquire_operation_lock()?;
            assert_eq!(first.path(), lock_path);
            assert_eq!(writer.operation_lock_path(), lock_path);
            assert!(lock_path.is_file());
            assert!(!repository.path().join(".git/index.lock").exists());
            let second = second_writer
                .acquire_operation_lock()
                .expect_err("a second operation must fail while the first owns the lock");
            assert!(matches!(
                second,
                BackendError::Repository { ref code, ref message }
                    if code == "repo.gate_lock" && message.contains("gitmonger unlock")
            ));

            drop(first);
            assert!(!lock_path.exists());
            let retry = writer.acquire_operation_lock()?;
            assert!(lock_path.is_file());
            drop(retry);
            assert!(!lock_path.exists());
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn linked_worktrees_share_one_lock_in_the_common_directory() {
        let result = (|| -> Result {
            let repository = GitRepository::new()?;
            repository.write_file("file.txt", b"content\n")?;
            repository.add_all()?;
            repository.commit_at("initial", 1_700_000_000)?;
            let worktrees = tempfile::tempdir()?;
            let linked = worktrees.path().join("linked");
            let linked_arg = linked.to_str().ok_or("non-UTF-8 temporary path")?;
            repository.git(&["worktree", "add", "-q", "-b", "linked", linked_arg])?;
            let main = Writer::open(repository.path(), Storage::Persistent)?;
            let other = Writer::open(&linked, Storage::Persistent)?;
            assert_eq!(main.operation_lock_path(), other.operation_lock_path());
            let held = main.acquire_operation_lock()?;
            let error = other
                .acquire_operation_lock()
                .expect_err("a linked worktree must not take the lock concurrently");
            assert_eq!(error.code(), "repo.gate_lock");
            drop(held);
            drop(other.acquire_operation_lock()?);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn memory_writer_cannot_acquire_operation_lock() {
        let result = (|| -> Result {
            let repository = GitRepository::new()?;
            let writer = Writer::open(repository.path(), Storage::Memory)?;
            let error = writer
                .acquire_operation_lock()
                .expect_err("memory storage must not take a repository lock");
            assert_eq!(error.code(), "repo.unsupported");
            assert!(!repository.path().join(".git/gitmonger-gate.lock").exists());
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn payload_round_trips_and_rejects_foreign_content() {
        let owner = LockOwner {
            pid: 42,
            start_ticks: Some(7),
            boot_id: Some("boot".to_owned()),
            host: Some("host".to_owned()),
        };
        assert_eq!(decode(&encode(&owner)), Some(owner));
        assert_eq!(decode(b""), None);
        assert_eq!(decode(b"something else\npid 1\n"), None);
        assert_eq!(decode(b"gitmonger operation lock v1\npid x\n"), None);
        assert_eq!(decode(b"gitmonger operation lock v1\nhost h\n"), None);
    }

    #[test]
    fn owner_state_tells_running_from_exited() {
        let here = this_process();
        if here.start_ticks.is_none() || here.boot_id.is_none() || here.host.is_none() {
            // Without /proc nothing can be proven; the state must say so.
            assert!(matches!(owner_state(&here), OwnerState::Unknown(_)));
            return;
        }
        assert_eq!(owner_state(&here), OwnerState::Running);
        let rebooted = LockOwner {
            boot_id: Some("another-boot".to_owned()),
            ..here.clone()
        };
        assert!(matches!(owner_state(&rebooted), OwnerState::Exited(_)));
        let reused = LockOwner {
            start_ticks: here.start_ticks.map(|ticks| ticks + 1),
            ..here.clone()
        };
        assert!(matches!(owner_state(&reused), OwnerState::Exited(_)));
        let elsewhere = LockOwner {
            host: Some("another-host".to_owned()),
            ..here.clone()
        };
        assert!(matches!(owner_state(&elsewhere), OwnerState::Unknown(_)));
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        child.wait().expect("wait for true");
        assert_eq!(process_start_ticks(pid), None, "reaped child still listed");
        let gone = LockOwner { pid, ..here };
        assert!(matches!(owner_state(&gone), OwnerState::Exited(_)));
    }

    #[test]
    fn stale_lock_is_removed_and_a_live_or_unknown_one_is_kept() {
        let result = (|| -> Result {
            let repository = GitRepository::new()?;
            let writer = Writer::open(repository.path(), Storage::Persistent)?;
            let common = repository.path().join(".git");
            let path = writer.operation_lock_path();
            assert_eq!(inspect_lock(&common)?, None);

            let held = writer.acquire_operation_lock()?;
            let live = inspect_lock(&common)?.expect("held lock is visible");
            assert_eq!(
                live.owner.as_ref().map(|owner| owner.pid),
                Some(std::process::id())
            );
            if live.state == OwnerState::Running {
                let error = remove_stale_lock(&live).expect_err("a live owner keeps its lock");
                assert_eq!(error.code(), "repo.gate_lock");
                assert!(path.is_file());
            }
            drop(held);

            // An empty file, as older releases left behind, cannot be proven stale.
            std::fs::write(&path, b"")?;
            let legacy = inspect_lock(&common)?.expect("legacy lock is visible");
            assert_eq!(legacy.owner, None);
            assert!(matches!(legacy.state, OwnerState::Unknown(_)));
            assert!(remove_stale_lock(&legacy).is_err());
            assert!(path.is_file());

            // A recorded owner on this boot whose process ID no longer exists.
            let here = this_process();
            if here.start_ticks.is_some() && here.boot_id.is_some() && here.host.is_some() {
                let mut child = std::process::Command::new("true").spawn()?;
                let pid = child.id();
                child.wait()?;
                let dead = LockOwner { pid, ..here };
                std::fs::write(&path, encode(&dead))?;
                let stale = inspect_lock(&common)?.expect("stale lock is visible");
                assert!(matches!(stale.state, OwnerState::Exited(_)));
                // A lock rewritten after the inspection is not removed.
                std::fs::write(&path, b"")?;
                assert!(remove_stale_lock(&stale).is_err());
                std::fs::write(&path, encode(&dead))?;
                remove_stale_lock(&stale)?;
                assert!(!path.exists());
                drop(writer.acquire_operation_lock()?);
            }
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }
}
