//! Finds dep-info files, records their contents and checks for changes.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::makefile::parse_makefile_dependencies;
use super::paths::{reject_symlink_components, target_source_identity};
use crate::limits::{
    MAX_DEP_INFO_BYTES, MAX_DEP_INFO_BYTES_U64, MAX_DEP_INFO_FILES, MAX_DEP_INFO_SCAN_ENTRIES,
    MAX_TOTAL_DEP_INFO_BYTES,
};

/// State of one dep-info file recorded before a gate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DepFingerprint {
    pub(super) length: u64,
    pub(super) digest: String,
    modified: Option<SystemTime>,
    pub(super) target_roots: Option<BTreeSet<String>>,
}

#[derive(Debug)]
pub(super) struct Scan {
    pub(super) files: BTreeMap<PathBuf, DepFingerprint>,
    pub(super) reason: Option<String>,
}

pub(super) fn collect_dep_info(
    repository: &Path,
    target_dir: &Path,
    target_roots: &BTreeSet<String>,
) -> Result<Scan, ScanError> {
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
            repository,
            target_roots,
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
    repository: &Path,
    target_roots: &BTreeSet<String>,
) -> Option<String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => return Some(ScanError::Io(directory.to_owned(), error).to_string()),
    };
    for entry in entries {
        *entries_seen = entries_seen.saturating_add(1);
        if *entries_seen > MAX_DEP_INFO_SCAN_ENTRIES {
            return Some(format!(
                "dep-info scan exceeded {MAX_DEP_INFO_SCAN_ENTRIES} filesystem entries"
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
        if let Err(error) = record_dep_info(
            &path,
            metadata.modified().ok(),
            files,
            bytes_seen,
            repository,
            target_roots,
        ) {
            return Some(error.to_string());
        }
    }
    None
}

pub(super) fn record_dep_info(
    path: &Path,
    modified: Option<SystemTime>,
    files: &mut BTreeMap<PathBuf, DepFingerprint>,
    bytes_seen: &mut usize,
    repository: &Path,
    target_roots: &BTreeSet<String>,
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
            "could not read dep-info details for {}: {error}",
            path.display()
        ))
    })?;
    let length = u64::try_from(bytes.len()).map_err(|_| {
        ScanError::Bound(format!(
            "dep-info file is too large to check: {}",
            path.display()
        ))
    })?;
    let dep_targets = parse_makefile_dependencies(&bytes).map(|dependencies| {
        let mut roots = BTreeSet::new();
        for dependency in dependencies {
            if let Some(source) = target_source_identity(repository, Path::new(&dependency))
                && target_roots.contains(&source)
            {
                roots.insert(source);
            }
        }
        roots
    });
    files.insert(
        path.to_owned(),
        DepFingerprint {
            length,
            digest,
            modified,
            target_roots: dep_targets,
        },
    );
    Ok(())
}

#[must_use]
pub(super) fn is_fresh(previous: Option<&DepFingerprint>, current: &DepFingerprint) -> bool {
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

#[derive(Debug, thiserror::Error)]
pub(super) enum ScanError {
    #[error("could not inspect {0}: {1}")]
    Io(PathBuf, io::Error),
    #[error("Cargo target path is not a directory: {0}")]
    NotDirectory(PathBuf),
    #[error("refusing symlink traversal at {0}")]
    Symlink(PathBuf),
    #[error("{0}")]
    Bound(String),
}

pub(super) fn read_dep_info(path: &Path) -> Result<Vec<u8>, ScanError> {
    use std::io::Read;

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
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "dep-info exceeds its size limit",
                ),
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

#[cfg(test)]
mod tests {
    use super::{DepFingerprint, ScanError, is_fresh};
    use std::io;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    #[test]
    fn scan_error_display_and_source_are_unchanged() {
        let errors = [
            (
                ScanError::Io(
                    PathBuf::from("target"),
                    io::Error::other("permission denied"),
                ),
                "could not inspect target: permission denied",
            ),
            (
                ScanError::NotDirectory(PathBuf::from("target")),
                "Cargo target path is not a directory: target",
            ),
            (
                ScanError::Symlink(PathBuf::from("target")),
                "refusing symlink traversal at target",
            ),
            (
                ScanError::Bound("scan exceeded bound".to_owned()),
                "scan exceeded bound",
            ),
        ];

        for (error, expected) in errors {
            assert_eq!(error.to_string(), expected);
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn unchanged_bytes_need_two_distinct_available_mtimes() {
        let unavailable = DepFingerprint {
            length: 3,
            digest: "abc".to_owned(),
            modified: None,
            target_roots: None,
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
}
