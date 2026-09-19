//! Bounded reachability evidence for direct Cargo gates.
//!
//! Cargo's textual dep-info files are useful only when the gate rewrites them.
//! An old dep-info file can describe a previous compilation and therefore
//! cannot prove that the current unit was reachable. This module records a
//! fingerprint before a direct Cargo gate and accepts only new or rewritten,
//! Makefile-shaped dep-info files afterwards. A rewrite is evidenced by
//! changed bytes or a changed filesystem modification timestamp.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::process;

const MAX_DEP_INFO_BYTES: usize = 8 * 1024 * 1024;
const MAX_DEP_INFO_BYTES_U64: u64 = 8 * 1024 * 1024;
const MAX_TOTAL_DEP_INFO_BYTES: usize = 128 * 1024 * 1024;
const MAX_SCAN_ENTRIES: usize = 100_000;
const MAX_DEP_INFO_FILES: usize = 16_384;
const MAX_SOURCE_PATHS: usize = 100_000;

/// A bounded failure that prevented the probe from producing reliable
/// evidence.
#[derive(Debug, Error)]
pub enum ProbeError {
    /// The repository path does not name an existing directory.
    #[error("repository is not a directory: {path}")]
    Repository {
        /// Path supplied by the caller.
        path: PathBuf,
    },
    /// The repository path could not be canonicalized.
    #[error("could not resolve repository {path}: {source}")]
    RepositoryIo {
        /// Path supplied by the caller.
        path: PathBuf,
        /// Operating-system failure.
        #[source]
        source: io::Error,
    },
}

/// Identity of one dep-info file captured before a gate.
#[derive(Clone, Debug, Eq, PartialEq)]
struct DepFingerprint {
    length: u64,
    digest: String,
    modified: Option<SystemTime>,
}

/// Snapshot used to distinguish gate-produced dep-info from ambient files.
#[derive(Clone, Debug)]
pub struct DepSnapshot {
    repository: PathBuf,
    target_dir: Option<PathBuf>,
    before: BTreeMap<PathBuf, DepFingerprint>,
    reason: Option<String>,
}

/// Rust source reachability evidence from one direct Cargo gate.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RustEvidence {
    /// Repository-relative source paths mentioned by fresh dep-info files.
    pub sources: BTreeSet<String>,
    /// Whether at least one fresh, usable dep-info file was observed and the
    /// complete scan succeeded.
    pub complete: bool,
    /// Explanation when the probe is unavailable or incomplete.
    pub reason: Option<String>,
}

impl RustEvidence {
    fn unprobed(reason: impl Into<String>) -> Self {
        Self {
            sources: BTreeSet::new(),
            complete: false,
            reason: Some(reason.into()),
        }
    }
}

/// Capture the dep-info state before a direct Cargo gate.
///
/// Only `cargo check`, `cargo test`, and `cargo build` are eligible.  Cargo's
/// metadata command is run directly when no explicit target directory or
/// `CARGO_TARGET_DIR` is available, so the probe never guesses a workspace
/// `target` directory.
///
/// Unsupported commands and ordinary discovery failures are represented in
/// the returned snapshot.  They become incomplete evidence in [`DepSnapshot::after`]
/// instead of being mistaken for a successful probe.
///
/// # Errors
///
/// Returns an error when `repository` cannot be resolved to a directory.
pub fn capture_before(repository: &Path, argv: &[String]) -> Result<DepSnapshot, ProbeError> {
    let repository = repository_root(repository)?;
    let Some(invocation) = CargoInvocation::parse(argv) else {
        return Ok(DepSnapshot {
            repository,
            target_dir: None,
            before: BTreeMap::new(),
            reason: Some("gate is not a direct cargo check, test, or build command".to_owned()),
        });
    };

    let (target_dir, resolve_reason) = resolve_target_dir(&repository, argv, &invocation);
    let Some(target_dir) = target_dir else {
        return Ok(DepSnapshot {
            repository,
            target_dir: None,
            before: BTreeMap::new(),
            reason: resolve_reason,
        });
    };

    let mut reason = resolve_reason;
    let before = match collect_dep_info(&target_dir) {
        Ok(scan) => {
            if reason.is_none() {
                reason = scan.reason;
            }
            scan.files
        }
        Err(error) => {
            reason.get_or_insert_with(|| error.to_string());
            BTreeMap::new()
        }
    };

    Ok(DepSnapshot {
        repository,
        target_dir: Some(target_dir),
        before,
        reason,
    })
}

impl DepSnapshot {
    /// Collect fresh dep-info files after the gate and return source evidence.
    ///
    /// Existing files are accepted only when their bytes or modification time
    /// changed. A missing,
    /// stale, unreadable, symlinked, encoded, or otherwise unparseable file
    /// cannot make the result complete.
    ///
    /// # Errors
    ///
    /// Returns an error when `repository` cannot be resolved to a directory.
    pub fn after(self, repository: &Path) -> Result<RustEvidence, ProbeError> {
        let repository = repository_root(repository)?;
        if repository != self.repository {
            return Ok(RustEvidence::unprobed(
                "probe repository changed between gate snapshots",
            ));
        }
        if let Some(reason) = self.reason {
            return Ok(RustEvidence::unprobed(reason));
        }
        let Some(target_dir) = self.target_dir else {
            return Ok(RustEvidence::unprobed(
                "Cargo target directory could not be resolved",
            ));
        };

        let scan = match collect_dep_info(&target_dir) {
            Ok(scan) => scan,
            Err(error) => return Ok(RustEvidence::unprobed(error.to_string())),
        };

        let mut sources = BTreeSet::new();
        let mut fresh_files = 0_usize;
        let mut parseable_files = 0_usize;
        let mut source_limit_reason = None;
        'files: for (path, current) in scan.files {
            let changed = is_fresh(self.before.get(&path), &current);
            if !changed {
                continue;
            }
            fresh_files = fresh_files.saturating_add(1);
            let Ok(bytes) = read_dep_info(&path) else {
                continue;
            };
            let dependencies = match parse_makefile_dependencies(&bytes) {
                Some(dependencies) if !dependencies.is_empty() => dependencies,
                _ => continue,
            };
            parseable_files = parseable_files.saturating_add(1);
            for dependency in dependencies {
                if let Some(source) = normalize_source(&repository, &dependency) {
                    if sources.len() >= MAX_SOURCE_PATHS {
                        source_limit_reason = Some(format!(
                            "fresh dep-info source evidence exceeded {MAX_SOURCE_PATHS} paths"
                        ));
                        break 'files;
                    }
                    sources.insert(source);
                }
            }
        }

        if let Some(reason) = scan.reason {
            return Ok(RustEvidence {
                sources,
                complete: false,
                reason: Some(reason),
            });
        }
        if let Some(reason) = source_limit_reason {
            return Ok(RustEvidence {
                sources,
                complete: false,
                reason: Some(reason),
            });
        }
        if fresh_files == 0 || parseable_files == 0 {
            return Ok(RustEvidence::unprobed(
                "no fresh usable Cargo dep-info files were produced by the gate",
            ));
        }

        Ok(RustEvidence {
            sources,
            complete: true,
            reason: None,
        })
    }
}

#[derive(Clone, Debug)]
struct CargoInvocation {
    command_index: usize,
}

impl CargoInvocation {
    fn parse(argv: &[String]) -> Option<Self> {
        let executable = argv.first()?;
        let basename = Path::new(executable).file_name()?.to_str()?;
        if basename != "cargo" && basename != "cargo.exe" {
            return None;
        }

        let mut index = 1_usize;
        if argv
            .get(index)
            .is_some_and(|argument| argument.starts_with('+') && argument.len() > 1)
        {
            index = index.saturating_add(1);
        }

        while let Some(argument) = argv.get(index) {
            if matches!(argument.as_str(), "check" | "test" | "build") {
                return Some(Self {
                    command_index: index,
                });
            }
            if argument == "--" || !argument.starts_with('-') {
                return None;
            }
            if option_takes_value(argument) && !argument.contains('=') {
                index = index.saturating_add(2);
            } else {
                index = index.saturating_add(1);
            }
        }
        None
    }
}

fn option_takes_value(argument: &str) -> bool {
    matches!(
        argument,
        "--manifest-path"
            | "--config"
            | "--target-dir"
            | "--color"
            | "--jobs"
            | "-j"
            | "-Z"
            | "--features"
            | "--package"
            | "-p"
            | "--exclude"
            | "--target"
            | "--profile"
            | "--timings"
            | "--message-format"
            | "--bin"
            | "--example"
            | "--test"
            | "--bench"
            | "--artifact-dir"
            | "--index"
            | "--registry"
            | "--root"
    )
}

fn resolve_target_dir(
    repository: &Path,
    argv: &[String],
    invocation: &CargoInvocation,
) -> (Option<PathBuf>, Option<String>) {
    match explicit_target_dir(argv) {
        Ok(Some(value)) => return (Some(resolve_path(repository, value)), None),
        Ok(None) => {}
        Err(reason) => return (None, Some(reason.to_owned())),
    }
    if let Some(value) = env::var_os("CARGO_TARGET_DIR").filter(|value| !value.is_empty()) {
        return (Some(resolve_path(repository, Path::new(&value))), None);
    }

    let metadata_argv = match metadata_argv(argv, invocation) {
        Ok(metadata_argv) => metadata_argv,
        Err(reason) => return (None, Some(reason.to_owned())),
    };
    let output = match process::run(repository, &metadata_argv) {
        Ok(output) => output,
        Err(error) => {
            return (
                None,
                Some(format!("Cargo target directory probe failed: {error}")),
            );
        }
    };
    if !output.status.success {
        return (
            None,
            Some(format!(
                "Cargo metadata failed with status {}",
                display_status(&output.status)
            )),
        );
    }
    if output.stdout_truncated {
        return (
            None,
            Some("Cargo metadata output exceeded the probe bound".to_owned()),
        );
    }
    let metadata: CargoMetadata = match serde_json::from_slice(&output.stdout) {
        Ok(metadata) => metadata,
        Err(error) => {
            return (
                None,
                Some(format!("Cargo metadata output was not valid JSON: {error}")),
            );
        }
    };
    if metadata.target_directory.as_os_str().is_empty() {
        return (
            None,
            Some("Cargo metadata did not report a target directory".to_owned()),
        );
    }
    (
        Some(resolve_path(repository, &metadata.target_directory)),
        None,
    )
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    target_directory: PathBuf,
}

fn metadata_argv(
    argv: &[String],
    invocation: &CargoInvocation,
) -> Result<Vec<String>, &'static str> {
    let capacity = argv
        .len()
        .checked_add(5)
        .ok_or("Cargo metadata probe argv length overflow")?;
    let mut metadata = Vec::new();
    metadata
        .try_reserve(capacity)
        .map_err(|_| "Cargo metadata probe argv allocation failed")?;
    if let Some(executable) = argv.first() {
        metadata.push(executable.clone());
    }
    if let Some(toolchain) = argv.get(1).filter(|argument| argument.starts_with('+')) {
        metadata.push(toolchain.clone());
    }
    metadata.extend([
        "metadata".to_owned(),
        "--format-version=1".to_owned(),
        "--no-deps".to_owned(),
        "--locked".to_owned(),
        "--offline".to_owned(),
    ]);

    let mut index = 1_usize;
    if argv
        .get(index)
        .is_some_and(|argument| argument.starts_with('+'))
    {
        index = index.saturating_add(1);
    }
    while index < argv.len() {
        let Some(argument) = argv.get(index) else {
            break;
        };
        if argument == "--" {
            break;
        }
        if index == invocation.command_index {
            index = index.saturating_add(1);
            continue;
        }
        if argument == "--manifest-path" || argument == "--config" {
            let Some(value) = argv.get(index.saturating_add(1)) else {
                return Err("Cargo metadata probe option is missing its value");
            };
            metadata.push(argument.clone());
            metadata.push(value.clone());
            index = index.saturating_add(2);
            continue;
        } else if argument.starts_with("--manifest-path=") || argument.starts_with("--config=") {
            metadata.push(argument.clone());
        }
        index = if option_takes_value(argument) && !argument.contains('=') {
            index.saturating_add(2)
        } else {
            index.saturating_add(1)
        };
    }
    Ok(metadata)
}

fn explicit_target_dir(argv: &[String]) -> Result<Option<&Path>, &'static str> {
    let mut index = 0_usize;
    let mut value = None;
    while let Some(argument) = argv.get(index) {
        if argument == "--" {
            break;
        }
        if argument == "--target-dir" {
            let Some(argument) = argv.get(index.saturating_add(1)) else {
                return Err("Cargo --target-dir is missing its path");
            };
            if argument.is_empty() {
                return Err("Cargo --target-dir has an empty path");
            }
            value = Some(Path::new(argument));
            index = index.saturating_add(2);
        } else if let Some(inline) = argument.strip_prefix("--target-dir=") {
            if inline.is_empty() {
                return Err("Cargo --target-dir has an empty path");
            }
            value = Some(Path::new(inline));
            index = index.saturating_add(1);
        } else if option_takes_value(argument) && !argument.contains('=') {
            index = index.saturating_add(2);
        } else {
            index = index.saturating_add(1);
        }
    }
    Ok(value)
}

fn resolve_path(repository: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        repository.join(path)
    }
}

fn display_status(status: &process::ProcessStatus) -> String {
    match (status.code, status.signal) {
        (Some(code), _) => code.to_string(),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "unknown".to_owned(),
    }
}

#[derive(Debug)]
struct Scan {
    files: BTreeMap<PathBuf, DepFingerprint>,
    reason: Option<String>,
}

fn collect_dep_info(target_dir: &Path) -> Result<Scan, ScanError> {
    reject_symlink_components(target_dir)?;
    match fs::symlink_metadata(target_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(ScanError::Symlink(target_dir.to_owned()));
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(ScanError::NotDirectory(target_dir.to_owned()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Scan {
                files: BTreeMap::new(),
                reason: None,
            });
        }
        Err(error) => return Err(ScanError::Io(target_dir.to_owned(), error)),
    }

    let mut directories = vec![target_dir.to_owned()];
    let mut files = BTreeMap::new();
    let mut entries_seen = 0_usize;
    let mut bytes_seen = 0_usize;
    let mut reason = None;
    while let Some(directory) = directories.pop() {
        reason = scan_directory(
            &directory,
            &mut directories,
            &mut files,
            &mut entries_seen,
            &mut bytes_seen,
        );
        if reason.is_some() {
            break;
        }
    }
    Ok(Scan { files, reason })
}

fn scan_directory(
    directory: &Path,
    directories: &mut Vec<PathBuf>,
    files: &mut BTreeMap<PathBuf, DepFingerprint>,
    entries_seen: &mut usize,
    bytes_seen: &mut usize,
) -> Option<String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => return Some(ScanError::Io(directory.to_owned(), error).to_string()),
    };
    for entry in entries {
        *entries_seen = entries_seen.saturating_add(1);
        if *entries_seen > MAX_SCAN_ENTRIES {
            return Some(format!(
                "dep-info scan exceeded {MAX_SCAN_ENTRIES} filesystem entries"
            ));
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                return Some(format!("could not read dep-info directory entry: {error}"));
            }
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => return Some(ScanError::Io(path, error).to_string()),
        };
        if metadata.file_type().is_symlink() {
            return Some(ScanError::Symlink(path).to_string());
        }
        if metadata.is_dir() {
            directories.push(path);
            continue;
        }
        if !metadata.is_file() || path.extension() != Some(OsStr::new("d")) {
            continue;
        }
        if files.len() >= MAX_DEP_INFO_FILES {
            return Some(format!("dep-info scan exceeded {MAX_DEP_INFO_FILES} files"));
        }
        if let Err(error) = record_dep_info(&path, metadata.modified().ok(), files, bytes_seen) {
            return Some(error.to_string());
        }
    }
    None
}

fn record_dep_info(
    path: &Path,
    modified: Option<SystemTime>,
    files: &mut BTreeMap<PathBuf, DepFingerprint>,
    bytes_seen: &mut usize,
) -> Result<(), ScanError> {
    let bytes = read_dep_info(path)?;
    let next_bytes = bytes_seen.saturating_add(bytes.len());
    if next_bytes > MAX_TOTAL_DEP_INFO_BYTES {
        return Err(ScanError::Bound(format!(
            "dep-info scan exceeded {MAX_TOTAL_DEP_INFO_BYTES} bytes"
        )));
    }
    *bytes_seen = next_bytes;
    let digest = gitmonger_vcs::hash::sha256([bytes.as_slice()]).map_err(|error| {
        ScanError::Bound(format!(
            "could not fingerprint dep-info {}: {error}",
            path.display()
        ))
    })?;
    let length = u64::try_from(bytes.len()).map_err(|_| {
        ScanError::Bound(format!(
            "dep-info file is too large to fingerprint: {}",
            path.display()
        ))
    })?;
    files.insert(
        path.to_owned(),
        DepFingerprint {
            length,
            digest,
            modified,
        },
    );
    Ok(())
}

fn is_fresh(previous: Option<&DepFingerprint>, current: &DepFingerprint) -> bool {
    let Some(previous) = previous else {
        return true;
    };
    if previous.length != current.length || previous.digest != current.digest {
        return true;
    }
    matches!(
        (previous.modified.as_ref(), current.modified.as_ref()),
        (Some(before), Some(after)) if before != after
    )
}

#[derive(Debug)]
enum ScanError {
    Io(PathBuf, io::Error),
    NotDirectory(PathBuf),
    Symlink(PathBuf),
    Bound(String),
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(path, source) => {
                write!(formatter, "could not inspect {}: {source}", path.display())
            }
            Self::NotDirectory(path) => write!(
                formatter,
                "Cargo target path is not a directory: {}",
                path.display()
            ),
            Self::Symlink(path) => write!(
                formatter,
                "refusing symlink traversal at {}",
                path.display()
            ),
            Self::Bound(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for ScanError {}

fn reject_symlink_components(path: &Path) -> Result<(), ScanError> {
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir | Component::ParentDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(name) => current.push(name),
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ScanError::Symlink(current));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(ScanError::Io(current, error)),
        }
    }
    Ok(())
}

fn read_dep_info(path: &Path) -> Result<Vec<u8>, ScanError> {
    let file = File::open(path).map_err(|error| ScanError::Io(path.to_owned(), error))?;
    let mut reader = file.take(MAX_DEP_INFO_BYTES_U64.saturating_add(1));
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| ScanError::Io(path.to_owned(), error))?;
        if read == 0 {
            break;
        }
        let next_len = bytes.len().checked_add(read).ok_or_else(|| {
            ScanError::Io(
                path.to_owned(),
                io::Error::new(io::ErrorKind::InvalidData, "dep-info length overflow"),
            )
        })?;
        if next_len > MAX_DEP_INFO_BYTES {
            return Err(ScanError::Io(
                path.to_owned(),
                io::Error::new(io::ErrorKind::InvalidData, "dep-info exceeds probe bound"),
            ));
        }
        bytes.try_reserve_exact(read).map_err(|_| {
            ScanError::Io(
                path.to_owned(),
                io::Error::other("dep-info allocation failed"),
            )
        })?;
        let Some(chunk) = buffer.get(..read) else {
            return Err(ScanError::Io(
                path.to_owned(),
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "dep-info reader returned an invalid length",
                ),
            ));
        };
        bytes.extend_from_slice(chunk);
    }
    Ok(bytes)
}

fn parse_makefile_dependencies(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut logical_line = String::new();
    let mut dependencies = Vec::new();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' {
            match characters.peek().copied() {
                Some('\n') => {
                    let _ = characters.next();
                    logical_line.push(' ');
                    continue;
                }
                Some('\r') => {
                    let _ = characters.next();
                    if characters.peek() == Some(&'\n') {
                        let _ = characters.next();
                    }
                    logical_line.push(' ');
                    continue;
                }
                _ => {}
            }
            logical_line.push('\\');
        } else if character == '\n' {
            parse_makefile_line(&logical_line, &mut dependencies)?;
            logical_line.clear();
        } else {
            logical_line.push(character);
        }
    }
    if !logical_line.trim().is_empty() {
        parse_makefile_line(&logical_line, &mut dependencies)?;
    }
    if dependencies.len() > MAX_SOURCE_PATHS {
        return None;
    }
    Some(dependencies)
}

fn parse_makefile_line(line: &str, dependencies: &mut Vec<String>) -> Option<()> {
    let line = line.trim_end_matches('\r');
    if line.trim().is_empty() {
        return Some(());
    }
    let colon = makefile_colon(line)?;
    let mut current = String::new();
    let mut escaped = false;
    let dependency_text = line.get(colon..)?;
    for character in dependency_text.chars() {
        if escaped {
            current.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character.is_ascii_whitespace() {
            if !current.is_empty() {
                dependencies.push(std::mem::take(&mut current));
            }
        } else {
            current.push(character);
        }
        if dependencies.len() > MAX_SOURCE_PATHS {
            return None;
        }
    }
    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        dependencies.push(current);
    }
    Some(())
}

fn makefile_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == ':' {
            let drive_prefix = index == 1
                && bytes.first().is_some_and(u8::is_ascii_alphabetic)
                && bytes
                    .get(2)
                    .is_some_and(|next| matches!(next, b'/' | b'\\'));
            if !drive_prefix {
                return Some(index.saturating_add(1));
            }
        }
    }
    None
}

fn normalize_source(repository: &Path, source: &str) -> Option<String> {
    if source.is_empty() {
        return None;
    }
    let path = resolve_path(repository, Path::new(source));
    let path = lexical_normalize(&path);
    let relative = path.strip_prefix(repository).ok()?;
    if relative.as_os_str().is_empty()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return None;
    }
    #[cfg(windows)]
    let relative = relative.to_str()?.replace('\\', "/");
    #[cfg(not(windows))]
    let relative = relative.to_str()?.to_owned();
    Some(relative)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn repository_root(repository: &Path) -> Result<PathBuf, ProbeError> {
    let metadata = fs::symlink_metadata(repository).map_err(|source| ProbeError::RepositoryIo {
        path: repository.to_owned(),
        source,
    })?;
    if !metadata.is_dir() {
        return Err(ProbeError::Repository {
            path: repository.to_owned(),
        });
    }
    fs::canonicalize(repository).map_err(|source| ProbeError::RepositoryIo {
        path: repository.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        CargoInvocation, DepFingerprint, explicit_target_dir, is_fresh, metadata_argv,
        normalize_source, parse_makefile_dependencies,
    };
    use crate::gate::process;
    use std::fs;
    use std::time::{Duration, SystemTime};

    #[test]
    fn recognizes_only_direct_cargo_build_commands() {
        assert!(CargoInvocation::parse(&["cargo".into(), "check".into()]).is_some());
        assert!(
            CargoInvocation::parse(&[
                "/opt/rust/bin/cargo".into(),
                "+nightly".into(),
                "test".into(),
            ])
            .is_some()
        );
        assert!(CargoInvocation::parse(&["cargo".into(), "build".into()]).is_some());
        assert!(CargoInvocation::parse(&["cargo".into(), "run".into()]).is_none());
        assert!(CargoInvocation::parse(&["cargo-wrapper".into(), "check".into()]).is_none());
    }

    #[test]
    fn option_values_and_separator_are_not_reinterpreted_as_probe_options() {
        let argv = vec![
            "cargo".to_owned(),
            "check".to_owned(),
            "--features".to_owned(),
            "--target-dir".to_owned(),
            "--".to_owned(),
            "--target-dir".to_owned(),
            "ignored".to_owned(),
        ];
        let target = explicit_target_dir(&argv);
        assert!(target.is_ok());
        assert!(target.ok().flatten().is_none());
        let invocation = CargoInvocation::parse(&argv);
        assert!(invocation.is_some());
        let invocation = invocation.unwrap_or(CargoInvocation {
            command_index: usize::MAX,
        });
        let metadata = metadata_argv(&argv, &invocation);
        assert!(metadata.is_ok());
        let metadata = metadata.unwrap_or_default();
        assert!(!metadata.iter().any(|argument| argument == "--target-dir"));
    }

    #[test]
    fn parses_makefile_escaping_and_continuations() {
        let bytes = br"target: src/one\ file.rs src/two\\name.rs \
 src/three.rs
second: ./src/four.rs
";
        let dependencies = parse_makefile_dependencies(bytes);
        assert!(dependencies.is_some());
        let dependencies = dependencies.unwrap_or_default();
        assert_eq!(
            dependencies,
            vec![
                "src/one file.rs".to_owned(),
                "src/two\\name.rs".to_owned(),
                "src/three.rs".to_owned(),
                "./src/four.rs".to_owned(),
            ]
        );
    }

    #[test]
    fn rejects_encoded_dep_info_and_normalizes_repo_paths() {
        assert!(parse_makefile_dependencies(b"target:\0encoded").is_none());
        let root = std::path::Path::new("/tmp/repository");
        assert_eq!(
            normalize_source(root, "/tmp/repository/src/./lib.rs"),
            Some("src/lib.rs".to_owned())
        );
        assert_eq!(normalize_source(root, "/tmp/other.rs"), None);
        assert_eq!(normalize_source(root, "../other.rs"), None);
    }

    #[test]
    fn unchanged_bytes_need_two_distinct_available_mtimes() {
        let unavailable = DepFingerprint {
            length: 3,
            digest: "abc".to_owned(),
            modified: None,
        };
        assert!(!is_fresh(Some(&unavailable), &unavailable));

        let before = DepFingerprint {
            modified: Some(SystemTime::UNIX_EPOCH),
            ..unavailable.clone()
        };
        let after = DepFingerprint {
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            ..unavailable
        };
        assert!(is_fresh(Some(&before), &after));
        assert!(!is_fresh(
            Some(&before),
            &DepFingerprint {
                modified: None,
                ..after
            }
        ));
    }

    #[test]
    fn cargo_probe_accepts_only_fresh_sources_from_the_fixture() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let fixture = gitmonger_fixtures::rust_crate_fixture()?;
            let repository = fixture.fixture().repository();
            repository.git(&[
                "checkout",
                "--quiet",
                "--detach",
                fixture.fixture().base_oid(),
            ])?;
            let target_dir = tempfile::tempdir()?;
            let target_dir = target_dir.path().to_owned();
            let argv = vec![
                String::from("cargo"),
                String::from("check"),
                String::from("--locked"),
                String::from("--offline"),
                String::from("--target-dir"),
                target_dir.to_string_lossy().into_owned(),
            ];

            let base = process::run(repository.path(), &argv)?;
            assert!(base.status.success);
            repository.git(&[
                "checkout",
                "--quiet",
                "--detach",
                fixture.fixture().target_oid(),
            ])?;
            let target = process::run(repository.path(), &argv)?;
            assert!(target.status.success);
            let snapshot = super::capture_before(repository.path(), &argv)?;
            let stale = snapshot.clone().after(repository.path())?;
            assert!(!stale.complete);
            assert!(stale.sources.is_empty());

            repository.git(&[
                "checkout",
                "--quiet",
                "--detach",
                fixture.fixture().base_oid(),
            ])?;
            repository.write_file(
                "src/alpha.rs",
                b"pub fn alpha() -> &'static str { \"unreachable\" }\n",
            )?;
            let gate = process::run(repository.path(), &argv)?;
            assert!(gate.status.success);
            let evidence = snapshot.after(repository.path())?;
            assert!(evidence.complete);
            assert!(evidence.sources.contains("src/lib.rs"));
            assert!(!evidence.sources.contains("src/alpha.rs"));
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn cargo_probe_accepts_body_only_recompilation_with_unchanged_dependencies() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let fixture = gitmonger_fixtures::rust_crate_fixture()?;
            let repository = fixture.fixture().repository();
            repository.git(&[
                "checkout",
                "--quiet",
                "--detach",
                fixture.fixture().target_oid(),
            ])?;
            let target_dir = tempfile::tempdir()?;
            let target_dir = target_dir.path().to_owned();
            let argv = vec![
                String::from("cargo"),
                String::from("check"),
                String::from("--locked"),
                String::from("--offline"),
                String::from("--target-dir"),
                target_dir.to_string_lossy().into_owned(),
            ];

            let baseline = process::run(repository.path(), &argv)?;
            assert!(baseline.status.success);
            let snapshot = super::capture_before(repository.path(), &argv)?;
            let source = fs::read_to_string(fixture.lib_path())?;
            let changed = source.replace("gamma::gamma()", "format!(\"{}\", gamma::gamma())");
            if source == changed {
                return Err("fixture root body did not contain the expected call".into());
            }
            repository.write_file("src/lib.rs", changed.as_bytes())?;
            let gate = process::run(repository.path(), &argv)?;
            assert!(gate.status.success);
            let evidence = snapshot.after(repository.path())?;
            assert!(evidence.complete);
            assert!(evidence.sources.contains("src/lib.rs"));
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }
}
