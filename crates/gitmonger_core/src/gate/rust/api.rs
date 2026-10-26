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

/// Snapshot used to distinguish gate-produced dep-info from ambient files.
#[derive(Clone, Debug)]
pub struct DepSnapshot {
    pub(super) repository: PathBuf,
    pub(super) target_dir: Option<PathBuf>,
    pub(super) packages: Vec<PackageScope>,
    pub(super) target_roots: BTreeSet<String>,
    pub(super) before: BTreeMap<PathBuf, DepFingerprint>,
    pub(super) reason: Option<String>,
}

/// Rust source reachability evidence from one direct Cargo gate.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RustEvidence {
    /// Repository-relative source paths mentioned by fresh dep-info files.
    pub sources: BTreeSet<String>,
    /// Current gate input paths proven absent from every fresh target in their
    /// uniquely owning Cargo package.
    pub negative_paths: BTreeSet<String>,
    /// Whether at least one fresh, usable dep-info file was observed and the
    /// complete scan succeeded.
    pub complete: bool,
    /// Explanation when the probe is unavailable or incomplete.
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

/// Capture the dep-info state before a direct Cargo gate.
///
/// This standalone entry point cannot establish ownership of an ambient Cargo
/// target directory, so direct Cargo commands produce incomplete evidence.
/// Gate sessions use a private target directory through the internal capture
/// seam. Only `cargo check`, `cargo test`, and `cargo build` are eligible.
///
/// Unsupported commands and ordinary discovery failures are represented in
/// the returned snapshot. They become incomplete evidence in
/// [`DepSnapshot::after`] instead of being mistaken for a successful probe.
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

/// Capture dep-info while matching the target directory assigned to the gate
/// child. The caller must ensure the child uses this directory.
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
            reason: Some("gate is not a direct cargo check, test, or build command".to_owned()),
        });
    };
    let Some(target_dir_override) = target_dir_override else {
        return Ok(DepSnapshot {
            repository,
            target_dir: None,
            packages: Vec::new(),
            target_roots: BTreeSet::new(),
            before: BTreeMap::new(),
            reason: Some(
                "Rust reachability requires a session-owned Cargo target directory".to_owned(),
            ),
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
    /// Collect fresh dep-info files after the gate and return source evidence.
    ///
    /// Existing files are accepted only when their bytes or modification time
    /// changed. A missing, stale, unreadable, symlinked, encoded, or otherwise
    /// unparseable file cannot make the result complete.
    ///
    /// # Errors
    ///
    /// Returns an error when `repository` cannot be resolved to a directory.
    pub fn after(self, repository: &Path) -> Result<RustEvidence, ProbeError> {
        self.after_for_paths(repository, &[])
    }

    /// Collect fresh dep-info and prove absence only for the current gate paths
    /// whose Cargo target scope is unambiguous and fully fresh.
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
