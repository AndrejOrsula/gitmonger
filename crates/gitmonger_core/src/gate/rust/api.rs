use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::dep_info::{self, DepFingerprint};
use super::evidence;
use super::invocation::{self, CargoInvocation};
use super::metadata::{self, PackageScope};

/// A failure that kept the source check from completing.
#[derive(Debug, Error)]
pub enum ProbeError {
    /// The repository path does not name an existing directory.
    #[error("repository is not a directory: {path}")]
    Repository {
        /// Path supplied by the caller.
        path: PathBuf,
    },
    /// The repository path could not be resolved.
    #[error("could not resolve repository {path}: {source}")]
    RepositoryIo {
        /// Path supplied by the caller.
        path: PathBuf,
        /// Operating-system failure.
        #[source]
        source: io::Error,
    },
}

/// Dep-info files present before the command ran.
#[derive(Clone, Debug)]
pub struct DepSnapshot {
    pub(super) repository: PathBuf,
    pub(super) target_dir: Option<PathBuf>,
    pub(super) packages: Vec<PackageScope>,
    pub(super) target_roots: BTreeSet<String>,
    pub(super) before: BTreeMap<PathBuf, DepFingerprint>,
    pub(super) reason: Option<String>,
}

/// Rust sources used by a direct Cargo command.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RustEvidence {
    /// Repository-relative source paths listed in new or changed dep-info.
    pub sources: BTreeSet<String>,
    /// Requested files missing from every new target in their Cargo package.
    pub negative_paths: BTreeSet<String>,
    /// Whether a usable new dep-info file was found and the full scan passed.
    pub complete: bool,
    /// Why the source check was unavailable or incomplete.
    pub reason: Option<String>,
}

impl RustEvidence {
    pub(super) fn unprobed(reason: impl Into<String>) -> Self {
        Self {
            sources: BTreeSet::new(),
            negative_paths: BTreeSet::new(),
            complete: false,
            reason: Some(reason.into()),
        }
    }
}

/// Record dep-info files before running Cargo.
///
/// This entry point cannot verify who owns the target directory. A complete
/// result requires a private target directory and a direct `cargo check`,
/// `cargo test` or `cargo build`.
///
/// [`DepSnapshot::after`] reports unsupported commands and discovery failures.
///
/// # Errors
///
/// Returns an error when `repository` cannot be resolved to a directory.
pub fn capture_before(repository: &Path, argv: &[String]) -> Result<DepSnapshot, ProbeError> {
    capture_before_with_target_dir(
        repository,
        argv,
        None,
        crate::gate::process::DEFAULT_PROBE_TIMEOUT,
    )
}

/// Record dep-info in the target directory the caller assigned to the child.
pub(in crate::gate) fn capture_before_with_target_dir(
    repository: &Path,
    argv: &[String],
    target_dir_override: Option<&Path>,
    timeout: Duration,
) -> Result<DepSnapshot, ProbeError> {
    let repository = repository_root(repository)?;
    let Some(invocation) = CargoInvocation::parse(argv) else {
        return Ok(DepSnapshot {
            repository,
            target_dir: None,
            packages: Vec::new(),
            target_roots: BTreeSet::new(),
            before: BTreeMap::new(),
            reason: Some(
                "only direct cargo check, test, or build commands list Rust sources".to_owned(),
            ),
        });
    };
    let Some(target_dir_override) = target_dir_override else {
        return Ok(DepSnapshot {
            repository,
            target_dir: None,
            packages: Vec::new(),
            target_roots: BTreeSet::new(),
            before: BTreeMap::new(),
            reason: Some("Rust source check requires a private Cargo target directory".to_owned()),
        });
    };

    let metadata = metadata::cargo_metadata(
        &repository,
        argv,
        &invocation,
        Some(target_dir_override),
        timeout,
    );
    let packages = metadata
        .as_ref()
        .ok()
        .map(|metadata| metadata::package_scopes(&repository, metadata))
        .unwrap_or_default();
    let roots = match metadata.as_ref() {
        Ok(metadata) => metadata::cargo_target_roots(&repository, metadata),
        Err(reason) => Err(reason.clone()),
    };
    let target_roots = roots.as_ref().cloned().unwrap_or_default();
    let (target_dir, resolve_reason) = invocation::resolve_target_dir(
        &repository,
        argv,
        metadata
            .as_ref()
            .ok()
            .map(|metadata| metadata.target_directory.as_path()),
        metadata.as_ref().err().map(String::as_str),
        Some(target_dir_override),
    );
    let Some(target_dir) = target_dir else {
        return Ok(DepSnapshot {
            repository,
            target_dir: None,
            packages,
            target_roots,
            before: BTreeMap::new(),
            reason: roots.as_ref().err().cloned().or(resolve_reason),
        });
    };

    let mut reason = resolve_reason.or_else(|| roots.as_ref().err().cloned());
    let before = match dep_info::collect_dep_info(&repository, &target_dir, &target_roots) {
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
        packages,
        target_roots,
        before,
        reason,
    })
}

impl DepSnapshot {
    /// Collect new or changed dep-info files after the command.
    ///
    /// An existing file counts only if its contents or modification time
    /// changed. Missing, old, unreadable, linked, encoded or unparseable files
    /// leave the check incomplete.
    ///
    /// # Errors
    ///
    /// Returns an error when `repository` cannot be resolved to a directory.
    pub fn after(self, repository: &Path) -> Result<RustEvidence, ProbeError> {
        self.after_for_paths(repository, &[])
    }

    /// Use new dep-info to check changed files with a known Cargo package and target.
    ///
    /// # Errors
    ///
    /// Returns an error when `repository` cannot be resolved to a directory.
    pub fn after_for_paths(
        self,
        repository: &Path,
        paths: &[String],
    ) -> Result<RustEvidence, ProbeError> {
        let repository = repository_root(repository)?;
        if repository != self.repository {
            return Ok(RustEvidence::unprobed(
                "the repository changed between source checks",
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

        let scan = match dep_info::collect_dep_info(&repository, &target_dir, &self.target_roots) {
            Ok(scan) => scan,
            Err(error) => return Ok(RustEvidence::unprobed(error.to_string())),
        };

        let fresh = evidence::collect_fresh_evidence(&repository, &self.before, scan);
        Ok(evidence::finish_fresh_evidence(
            &repository,
            paths,
            &self.packages,
            fresh,
        ))
    }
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
