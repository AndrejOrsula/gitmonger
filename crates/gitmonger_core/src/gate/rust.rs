//! Bounded reachability evidence for direct Cargo gates.
//!
//! Cargo's textual dep-info files are useful only when the gate rewrites them.
//! An old dep-info file can describe a previous compilation and therefore
//! cannot prove that the current unit was reachable. This module records a
//! fingerprint before a direct Cargo gate and accepts only new or rewritten,
//! Makefile-shaped dep-info files afterwards. A rewrite is evidenced by
//! changed bytes or a changed filesystem modification timestamp.

mod dep_info;
mod evidence;
mod invocation;
mod makefile;
mod metadata;
mod negative;
mod paths;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use dep_info::{DepFingerprint, collect_dep_info};
use evidence::{collect_fresh_evidence, finish_fresh_evidence};
use invocation::{CargoInvocation, resolve_target_dir};
pub(super) use invocation::{can_isolate_target_dir, is_cargo_gate};
use metadata::{PackageScope, cargo_metadata, cargo_target_roots, package_scopes};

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
    repository: PathBuf,
    target_dir: Option<PathBuf>,
    packages: Vec<PackageScope>,
    target_roots: BTreeSet<String>,
    before: BTreeMap<PathBuf, DepFingerprint>,
    reason: Option<String>,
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
    fn unprobed(reason: impl Into<String>) -> Self {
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
/// the returned snapshot.  They become incomplete evidence in [`DepSnapshot::after`]
/// instead of being mistaken for a successful probe.
///
/// # Errors
///
/// Returns an error when `repository` cannot be resolved to a directory.
pub fn capture_before(repository: &Path, argv: &[String]) -> Result<DepSnapshot, ProbeError> {
    capture_before_with_target_dir(repository, argv, None)
}

/// Capture dep-info while matching the target directory assigned to the gate
/// child. The caller must ensure the child uses this directory.
pub(super) fn capture_before_with_target_dir(
    repository: &Path,
    argv: &[String],
    target_dir_override: Option<&Path>,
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

    let (metadata, metadata_reason) =
        cargo_metadata(&repository, argv, &invocation, Some(target_dir_override));
    let packages = metadata
        .as_ref()
        .map(|metadata| package_scopes(&repository, metadata))
        .unwrap_or_default();
    let (target_roots, roots_reason) = match metadata.as_ref() {
        Some(metadata) => cargo_target_roots(&repository, metadata),
        None => (BTreeSet::new(), metadata_reason.clone()),
    };
    let (target_dir, resolve_reason) = resolve_target_dir(
        &repository,
        argv,
        metadata
            .as_ref()
            .map(|metadata| metadata.target_directory.as_path()),
        metadata_reason.as_deref(),
        Some(target_dir_override),
    );
    let Some(target_dir) = target_dir else {
        return Ok(DepSnapshot {
            repository,
            target_dir: None,
            packages,
            target_roots,
            before: BTreeMap::new(),
            reason: roots_reason.or(resolve_reason),
        });
    };

    let mut reason = resolve_reason.or(roots_reason);
    let before = match collect_dep_info(&repository, &target_dir, &target_roots) {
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
    /// changed. A missing,
    /// stale, unreadable, symlinked, encoded, or otherwise unparseable file
    /// cannot make the result complete.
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

        let scan = match collect_dep_info(&repository, &target_dir, &self.target_roots) {
            Ok(scan) => scan,
            Err(error) => return Ok(RustEvidence::unprobed(error.to_string())),
        };

        let fresh = collect_fresh_evidence(&repository, &self.before, scan);
        Ok(finish_fresh_evidence(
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

#[cfg(test)]
mod tests;
