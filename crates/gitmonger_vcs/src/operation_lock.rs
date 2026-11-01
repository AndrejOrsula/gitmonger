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
//!
//! A stable sibling guard file serializes every lock-file creation, removal
//! and release. It is retained after use so waiters and linked worktrees lock
//! the same filesystem object.

use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::limits::{MAX_GIT_STDERR_BYTES, MAX_LOCK_PAYLOAD_BYTES};
use crate::write::{BackendError, Storage, Writer};

const LOCK_FILE: &str = "gitmonger-gate.lock";
const COORDINATION_FILE: &str = "gitmonger-gate.lock.guard";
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
        use std::io::Write as _;

        let path = common_dir.join(LOCK_FILE);
        let _coordination = coordination_try_lock(common_dir).map_err(|error| {
            if error.kind() == ErrorKind::WouldBlock {
                lock_error(format!(
                    "operation lock `{}` is held{}; run `gitmonger unlock` to inspect it",
                    path.display(),
                    describe_holder(common_dir)
                ))
            } else {
                lock_error(format!(
                    "could not coordinate operation lock `{}`: {error}",
                    path.display()
                ))
            }
        })?;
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
        let Some(common_dir) = self.path.parent() else {
            return;
        };
        let _coordination = match coordination_lock(common_dir) {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(
                    path = %self.path.display(),
                    %error,
                    "could not coordinate operation lock release"
                );
                return;
            }
        };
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

    /// Return whether the operation lock and its coordination guard are absent.
    ///
    /// This read-only result is a conservative hint for callers deciding whether
    /// they can do validation before the first persistent operation bootstraps
    /// the stable guard file. Existing entries, including symlinks, and metadata
    /// errors return `false`. The result can become stale immediately; callers
    /// must still acquire the operation lock and repeat validation under it
    /// before writing.
    #[must_use]
    pub fn operation_lock_files_absent(&self) -> bool {
        fn is_missing(path: &Path) -> bool {
            matches!(
                std::fs::symlink_metadata(path),
                Err(error) if error.kind() == ErrorKind::NotFound
            )
        }

        let common_dir = self.common_dir();
        is_missing(&common_dir.join(LOCK_FILE)) && is_missing(&common_dir.join(COORDINATION_FILE))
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
        |owner| {
            owner_state_with_namespace(
                owner,
                payload_pid_namespace(&payload).as_deref(),
                process_start_ticks,
            )
        },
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
/// The file is removed under the repository's coordination lock only while it
/// still holds the inspected payload and its owner is still proven exited.
/// Acquisitions and guard releases use the same coordination lock.
///
/// # Errors
///
/// Returns `repo.gate_lock` when the owner is running or its liveness is
/// unknown, when the lock changed since the inspection, or on an I/O failure.
pub fn remove_stale_lock(inspection: &LockInspection) -> Result<(), BackendError> {
    remove_stale_lock_with(inspection, |_| {})
}

fn remove_stale_lock_with(
    inspection: &LockInspection,
    before_remove: impl FnOnce(&Path),
) -> Result<(), BackendError> {
    let path = &inspection.path;
    let common_dir = path
        .parent()
        .ok_or_else(|| lock_error(format!("operation lock `{}` has no parent", path.display())))?;
    let _coordination = coordination_lock(common_dir).map_err(|error| {
        lock_error(format!(
            "could not coordinate operation lock `{}` removal: {error}",
            path.display()
        ))
    })?;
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
    let owner = decode(&inspection.payload).ok_or_else(|| {
        lock_error(format!(
            "operation lock `{}` no longer has a recognised owner; inspect it again",
            path.display()
        ))
    })?;
    match owner_state_with_namespace(
        &owner,
        payload_pid_namespace(&inspection.payload).as_deref(),
        process_start_ticks,
    ) {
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
    before_remove(path);
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(lock_error(format!(
            "could not remove operation lock `{}`: {error}",
            path.display()
        ))),
    }
}

struct CoordinationLock(File);

impl Drop for CoordinationLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "could not unlock operation-lock coordination guard");
        }
    }
}

fn coordination_lock(common_dir: &Path) -> std::io::Result<CoordinationLock> {
    let file = coordination_file(common_dir)?;
    file.lock()?;
    Ok(CoordinationLock(file))
}

fn coordination_try_lock(common_dir: &Path) -> std::io::Result<CoordinationLock> {
    let file = coordination_file(common_dir)?;
    file.try_lock()?;
    Ok(CoordinationLock(file))
}

fn coordination_file(common_dir: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(common_dir.join(COORDINATION_FILE))?;
    Ok(file)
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
    use std::io::Read as _;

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
        start_ticks: process_start_ticks(pid).ok().flatten(),
        boot_id: proc_text("/proc/sys/kernel/random/boot_id"),
        host: proc_text("/proc/sys/kernel/hostname"),
    }
}

fn encode(owner: &LockOwner) -> Vec<u8> {
    use std::fmt::Write as _;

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
    if let Some(namespace) = current_pid_namespace() {
        let _ = writeln!(text, "pid_namespace {namespace}");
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

#[cfg(test)]
fn owner_state(owner: &LockOwner) -> OwnerState {
    owner_state_with_namespace(
        owner,
        current_pid_namespace().as_deref(),
        process_start_ticks,
    )
}

#[cfg(test)]
fn owner_state_with(
    owner: &LockOwner,
    process_start: impl FnOnce(u32) -> Result<Option<u64>, ()>,
) -> OwnerState {
    owner_state_with_namespace(owner, current_pid_namespace().as_deref(), process_start)
}

fn owner_state_with_namespace(
    owner: &LockOwner,
    recorded_namespace: Option<&str>,
    process_start: impl FnOnce(u32) -> Result<Option<u64>, ()>,
) -> OwnerState {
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
        return OwnerState::Unknown(
            "the lock records a different boot ID, but shared storage may belong to another host"
                .to_owned(),
        );
    }
    if owner.boot_id.is_none() || owner.host.is_none() {
        return OwnerState::Unknown("the lock records no complete host identity".to_owned());
    }
    if owner.pid == 0 {
        return OwnerState::Unknown("the lock records an invalid process ID".to_owned());
    }
    let Some(current_namespace) = current_pid_namespace() else {
        return OwnerState::Unknown(
            "the current process namespace cannot be identified".to_owned(),
        );
    };
    if recorded_namespace != Some(current_namespace.as_str()) {
        return OwnerState::Unknown("the lock records no matching process namespace".to_owned());
    }
    let Some(recorded) = owner.start_ticks else {
        return OwnerState::Unknown("the lock records no process start time".to_owned());
    };
    match process_start(owner.pid) {
        Ok(None) if proc_mount_hides_missing_pids() => {
            OwnerState::Unknown("the proc mount can hide live process IDs".to_owned())
        }
        Ok(None) => OwnerState::Exited(format!("process {} no longer exists", owner.pid)),
        Err(()) => OwnerState::Unknown(format!(
            "could not read or parse process {} identity",
            owner.pid
        )),
        Ok(Some(ticks)) if ticks != recorded => OwnerState::Exited(format!(
            "process ID {} now belongs to a later process",
            owner.pid
        )),
        Ok(Some(_)) => OwnerState::Running,
    }
}

fn current_pid_namespace() -> Option<String> {
    std::fs::read_link("/proc/self/ns/pid")
        .ok()?
        .to_str()
        .map(str::to_owned)
}

fn payload_pid_namespace(payload: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(payload).ok()?;
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (key == "pid_namespace" && !value.is_empty()).then(|| value.to_owned())
    })
}

fn proc_mount_hides_missing_pids() -> bool {
    use std::io::Read as _;

    let mut bytes = Vec::new();
    let read = match File::open("/proc/mounts") {
        Ok(file) => file
            .take((MAX_GIT_STDERR_BYTES as u64).saturating_add(1))
            .read_to_end(&mut bytes),
        Err(_) => return true,
    };
    if read.is_err() || bytes.len() > MAX_GIT_STDERR_BYTES {
        return true;
    }
    let Ok(mounts) = std::str::from_utf8(&bytes) else {
        return true;
    };
    proc_mount_hides_missing_pids_in(mounts)
}

fn proc_mount_hides_missing_pids_in(mounts: &str) -> bool {
    let Some(options) = mounts.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let _source = fields.next()?;
        let mount_point = fields.next()?;
        let file_system = fields.next()?;
        let options = fields.next()?;
        (mount_point == "/proc" && file_system == "proc").then_some(options)
    }) else {
        return true;
    };
    options.split(',').any(|option| {
        option == "hidepid"
            || option
                .strip_prefix("hidepid=")
                .is_some_and(|value| value != "0")
    })
}

fn proc_text(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty() && !text.contains('\n')).then(|| text.to_owned())
}

/// Field 22 of `/proc/<pid>/stat`, counted after the parenthesised command
/// name, which may itself contain spaces and parentheses.
fn process_start_ticks(pid: u32) -> Result<Option<u64>, ()> {
    process_start_ticks_with(pid, |path| std::fs::read_to_string(path))
}

fn process_start_ticks_with(
    pid: u32,
    mut read: impl FnMut(&str) -> std::io::Result<String>,
) -> Result<Option<u64>, ()> {
    let stat = match read(&format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let (_, fields) = stat.rsplit_once(')').ok_or(())?;
    fields
        .split_whitespace()
        .nth(19)
        .ok_or(())?
        .parse()
        .map(Some)
        .map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;

    use gitmonger_fixtures::GitRepository;

    use super::{
        LockOwner, OwnerState, Writer, decode, encode, inspect_lock, owner_state,
        process_start_ticks, process_start_ticks_with, remove_stale_lock, remove_stale_lock_with,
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
    fn operation_lock_files_absent_is_conservative() {
        let result = (|| -> Result {
            let repository = GitRepository::new()?;
            let writer = Writer::open(repository.path(), Storage::Persistent)?;
            assert!(writer.operation_lock_files_absent());

            let lock_path = writer.operation_lock_path();
            let guard_path = lock_path.with_file_name(super::COORDINATION_FILE);
            std::fs::write(&guard_path, b"")?;
            assert!(!writer.operation_lock_files_absent());
            std::fs::remove_file(&guard_path)?;

            // Older releases can leave an owner lock without the stable guard.
            // An unrecognized payload remains an existing owner entry.
            std::fs::write(&lock_path, b"legacy or malformed lock")?;
            assert!(!writer.operation_lock_files_absent());
            std::fs::remove_file(&lock_path)?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;

                let missing_target = repository.path().join("missing-symlink-target");
                symlink(&missing_target, &lock_path)?;
                assert!(!writer.operation_lock_files_absent());
            }
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn coordination_release_unlocks_a_cloned_file_handle() {
        let result = (|| -> Result {
            let common_dir = tempfile::tempdir()?;
            let held = super::coordination_try_lock(common_dir.path())?;
            let inherited = held.0.try_clone()?;

            assert!(matches!(
                super::coordination_try_lock(common_dir.path()),
                Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock
            ));

            drop(held);
            let replacement = super::coordination_try_lock(common_dir.path())
                .expect("dropping the lock guard must unlock cloned file handles");
            drop(replacement);
            drop(inherited);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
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
        assert!(matches!(owner_state(&rebooted), OwnerState::Unknown(_)));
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
        assert_eq!(
            process_start_ticks(pid),
            Ok(None),
            "reaped child still listed"
        );
        let gone = LockOwner { pid, ..here };
        assert!(matches!(owner_state(&gone), OwnerState::Exited(_)));
    }

    #[test]
    fn proc_read_and_parse_failures_are_unknown() {
        let denied = process_start_ticks_with(42, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert_eq!(denied, Err(()));
        let malformed = process_start_ticks_with(42, |_| Ok("not a stat record".to_owned()));
        assert_eq!(malformed, Err(()));
        let missing = process_start_ticks_with(42, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        });
        assert_eq!(missing, Ok(None));
        assert!(super::proc_mount_hides_missing_pids_in(
            "proc /proc proc rw,relatime,hidepid=2 0 0\n"
        ));
        assert!(super::proc_mount_hides_missing_pids_in(
            "proc /proc proc rw,relatime,hidepid=1 0 0\n"
        ));
        assert!(super::proc_mount_hides_missing_pids_in(
            "proc /proc proc rw,relatime,hidepid=future 0 0\n"
        ));
        assert!(!super::proc_mount_hides_missing_pids_in(
            "proc /proc proc rw 0 0\n"
        ));
        assert!(super::proc_mount_hides_missing_pids_in(""));
        assert!(super::proc_mount_hides_missing_pids_in(&format!(
            "{}x",
            " ".repeat(crate::limits::MAX_GIT_STDERR_BYTES)
        )));

        let current = this_process();
        let Some(_) = current.start_ticks else {
            return;
        };
        let owner = LockOwner { pid: 42, ..current };
        assert!(matches!(
            super::owner_state_with(&owner, |_| Err(())),
            OwnerState::Unknown(_)
        ));
        assert!(matches!(
            super::owner_state_with_namespace(&owner, Some("pid:[different]"), |_| Ok(None)),
            OwnerState::Unknown(_)
        ));
    }

    #[test]
    fn stale_removal_and_reacquisition_are_serialized() {
        let result = (|| -> Result {
            let repository = GitRepository::new()?;
            let writer = Writer::open(repository.path(), Storage::Persistent)?;
            let mut old = writer.acquire_operation_lock()?;
            let path = writer.operation_lock_path();

            let here = this_process();
            let mut child = std::process::Command::new("true").spawn()?;
            let pid = child.id();
            child.wait()?;
            let stale_payload = encode(&LockOwner { pid, ..here });
            std::fs::write(&path, &stale_payload)?;
            old.payload = stale_payload;
            let stale =
                inspect_lock(&repository.path().join(".git"))?.expect("stale lock is visible");
            assert!(matches!(stale.state, OwnerState::Exited(_)));

            let common_dir = path.parent().expect("lock parent").to_owned();
            let (holding_tx, holding_rx) = std::sync::mpsc::channel();
            let (attempted_tx, attempted_rx) = std::sync::mpsc::channel();
            let (released_tx, released_rx) = std::sync::mpsc::channel();
            let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
            let replacement_writer = Writer::open(repository.path(), Storage::Persistent)?;
            let replacer = std::thread::spawn(move || {
                // Attempt only once the removal holds the coordination lock;
                // an earlier attempt would find it free.
                holding_rx.recv().expect("coordination holder");
                let blocked = match super::coordination_try_lock(&common_dir) {
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => true,
                    Ok(lock) => {
                        drop(lock);
                        false
                    }
                    Err(_) => false,
                };
                attempted_tx.send(blocked).expect("attempt receiver");
                drop(old);
                released_tx.send(()).expect("release receiver");
                let replacement = replacement_writer
                    .acquire_operation_lock()
                    .expect("replacement acquisition");
                acquired_tx.send(replacement).expect("acquisition receiver");
            });

            let outcome = remove_stale_lock_with(&stale, |_| {
                holding_tx.send(()).expect("holding receiver");
                assert!(
                    attempted_rx
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .expect("replacer reached the coordination lock"),
                    "replacer was not blocked by the stale-removal coordination lock"
                );
            });
            outcome?;
            released_rx.recv_timeout(std::time::Duration::from_secs(5))?;
            let replacement = acquired_rx.recv_timeout(std::time::Duration::from_secs(5))?;
            replacer.join().map_err(|_| "replacer thread panicked")?;
            assert!(path.is_file(), "replacement lock must remain present");
            drop(replacement);
            assert!(!path.exists());
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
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
