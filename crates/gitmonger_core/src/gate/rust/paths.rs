//! Repository-relative path normalization and symlink rejection.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use super::dep_info::ScanError;

pub(super) fn resolve_path(repository: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        repository.join(path)
    }
}

pub(super) fn reject_symlink_components(path: &Path) -> Result<(), ScanError> {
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

pub(super) fn normalize_source(repository: &Path, source: &str) -> Option<String> {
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

pub(super) fn target_source_identity(repository: &Path, source: &Path) -> Option<String> {
    let path = lexical_normalize(&resolve_path(repository, source));
    if let Ok(relative) = path.strip_prefix(repository) {
        if relative.as_os_str().is_empty() {
            return None;
        }
        #[cfg(windows)]
        return Some(relative.to_str()?.replace('\\', "/"));
        #[cfg(not(windows))]
        return Some(relative.to_str()?.to_owned());
    }
    path.to_str().map(str::to_owned)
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
