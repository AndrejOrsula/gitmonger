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
const MAX_NEGATIVE_PATHS: usize = 100_000;
const MAX_MANIFEST_DEPTH: usize = 256;
const MAX_CARGO_TARGET_ROOTS: usize = 100_000;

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
    target_roots: Option<BTreeSet<String>>,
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

#[derive(Clone, Debug)]
struct PackageScope {
    root: String,
    target_roots: BTreeSet<String>,
    representable: bool,
}

struct FreshEvidence {
    sources: BTreeSet<String>,
    records: Vec<(bool, Option<BTreeSet<String>>)>,
    fresh_files: usize,
    parseable_files: usize,
    unusable_files: usize,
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

/// Return whether this Cargo invocation can safely receive an owned target
/// directory without changing its authored command-line behavior.
pub(super) fn can_isolate_target_dir(argv: &[String]) -> bool {
    let Some(invocation) = CargoInvocation::parse(argv) else {
        return false;
    };
    match explicit_target_dir(argv) {
        Ok(None) => {}
        Ok(Some(_)) | Err(_) => return false,
    }
    !has_config_override(argv, &invocation)
}

pub(super) fn is_cargo_gate(argv: &[String]) -> bool {
    CargoInvocation::parse(argv).is_some()
}

fn has_config_override(argv: &[String], invocation: &CargoInvocation) -> bool {
    let mut index = 1_usize;
    while let Some(argument) = argv.get(index) {
        if argument == "--" {
            break;
        }
        if argument == "--config" || argument.starts_with("--config=") {
            return true;
        }
        if index == invocation.command_index {
            index = index.saturating_add(1);
        } else if option_takes_value(argument) && !argument.contains('=') {
            index = index.saturating_add(2);
        } else {
            index = index.saturating_add(1);
        }
    }
    false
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

fn collect_fresh_evidence(
    repository: &Path,
    before: &BTreeMap<PathBuf, DepFingerprint>,
    scan: Scan,
) -> FreshEvidence {
    let file_count = scan.files.len();
    let mut fresh = FreshEvidence {
        sources: BTreeSet::new(),
        records: Vec::new(),
        fresh_files: 0,
        parseable_files: 0,
        unusable_files: 0,
        reason: scan.reason,
    };
    if fresh.records.try_reserve(file_count).is_err() {
        fresh.reason = Some("could not reserve bounded dep-info evidence records".to_owned());
        return fresh;
    }
    for (path, current) in scan.files {
        let changed = is_fresh(before.get(&path), &current);
        let DepFingerprint {
            length,
            digest,
            target_roots,
            ..
        } = current;
        let has_target_attribution = target_roots.is_some();
        fresh.records.push((changed, target_roots));
        if !changed {
            continue;
        }
        fresh.fresh_files = fresh.fresh_files.saturating_add(1);
        if !has_target_attribution {
            fresh.unusable_files = fresh.unusable_files.saturating_add(1);
            continue;
        }
        let Ok(bytes) = read_dep_info(&path) else {
            fresh.unusable_files = fresh.unusable_files.saturating_add(1);
            continue;
        };
        if !matches_dep_fingerprint(length, &digest, &bytes) {
            fresh.unusable_files = fresh.unusable_files.saturating_add(1);
            continue;
        }
        let Some(dependencies) =
            parse_makefile_dependencies(&bytes).filter(|dependencies| !dependencies.is_empty())
        else {
            fresh.unusable_files = fresh.unusable_files.saturating_add(1);
            continue;
        };
        fresh.parseable_files = fresh.parseable_files.saturating_add(1);
        for dependency in dependencies {
            if let Some(source) = normalize_source(repository, &dependency) {
                if fresh.sources.len() >= MAX_SOURCE_PATHS {
                    fresh.reason = Some(format!(
                        "fresh dep-info source evidence exceeded {MAX_SOURCE_PATHS} paths"
                    ));
                    return fresh;
                }
                fresh.sources.insert(source);
            }
        }
    }
    fresh
}

fn matches_dep_fingerprint(length: u64, digest: &str, bytes: &[u8]) -> bool {
    let Ok(actual_length) = u64::try_from(bytes.len()) else {
        return false;
    };
    if actual_length != length {
        return false;
    }
    gitmonger_vcs::hash::sha256([bytes]).is_ok_and(|actual_digest| actual_digest == digest)
}

fn finish_fresh_evidence(
    repository: &Path,
    paths: &[String],
    packages: &[PackageScope],
    fresh: FreshEvidence,
) -> RustEvidence {
    if let Some(reason) = fresh.reason {
        return RustEvidence {
            sources: fresh.sources,
            negative_paths: BTreeSet::new(),
            complete: false,
            reason: Some(reason),
        };
    }
    if fresh.fresh_files == 0 || fresh.parseable_files == 0 {
        return RustEvidence::unprobed(
            "no fresh usable Cargo dep-info files were produced by the gate",
        );
    }
    if fresh.unusable_files != 0 {
        return RustEvidence {
            sources: fresh.sources,
            negative_paths: BTreeSet::new(),
            complete: false,
            reason: Some("one or more fresh Cargo dep-info files were unusable".to_owned()),
        };
    }
    let negative_paths =
        match negative_coverage(repository, paths, packages, &fresh.records, &fresh.sources) {
            Ok(paths) => paths,
            Err(reason) => {
                return RustEvidence {
                    sources: fresh.sources,
                    negative_paths: BTreeSet::new(),
                    complete: false,
                    reason: Some(reason.to_owned()),
                };
            }
        };
    RustEvidence {
        sources: fresh.sources,
        negative_paths,
        complete: true,
        reason: None,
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
            | "-F"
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
    metadata_target_dir: Option<&Path>,
    metadata_reason: Option<&str>,
    target_dir_override: Option<&Path>,
) -> (Option<PathBuf>, Option<String>) {
    if let Some(target_dir) = target_dir_override {
        return (Some(resolve_path(repository, target_dir)), None);
    }
    match explicit_target_dir(argv) {
        Ok(Some(value)) => return (Some(resolve_path(repository, value)), None),
        Ok(None) => {}
        Err(reason) => return (None, Some(reason.to_owned())),
    }
    if let Some(value) = env::var_os("CARGO_TARGET_DIR").filter(|value| !value.is_empty()) {
        return (Some(resolve_path(repository, Path::new(&value))), None);
    }

    let Some(target_dir) = metadata_target_dir else {
        return (
            None,
            Some(
                metadata_reason
                    .unwrap_or("Cargo metadata did not report a target directory")
                    .to_owned(),
            ),
        );
    };
    if target_dir.as_os_str().is_empty() {
        return (
            None,
            Some("Cargo metadata did not report a target directory".to_owned()),
        );
    }
    (Some(resolve_path(repository, target_dir)), None)
}

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    target_directory: PathBuf,
    #[serde(default)]
    workspace_members: Vec<String>,
    #[serde(default)]
    packages: Vec<CargoPackage>,
    #[cfg(test)]
    resolve: Option<CargoResolve>,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
struct CargoResolve {
    nodes: Vec<CargoNode>,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
struct CargoNode {
    id: String,
    #[serde(default)]
    deps: Vec<CargoNodeDependency>,
}

#[cfg(test)]
#[derive(Debug, Deserialize)]
struct CargoNodeDependency {
    pkg: String,
}

#[derive(Debug, Deserialize)]
struct CargoPackage {
    id: String,
    manifest_path: PathBuf,
    #[serde(default)]
    targets: Vec<CargoTarget>,
}

#[derive(Debug, Deserialize)]
struct CargoTarget {
    src_path: PathBuf,
}

fn cargo_metadata(
    repository: &Path,
    argv: &[String],
    invocation: &CargoInvocation,
    target_dir_override: Option<&Path>,
) -> (Option<CargoMetadata>, Option<String>) {
    let metadata_argv = match metadata_argv(argv, invocation) {
        Ok(argv) => argv,
        Err(reason) => return (None, Some(reason.to_owned())),
    };
    let output =
        match process::run_with_target_dir(repository, &metadata_argv, target_dir_override, None) {
            Ok(supervised) => supervised.result,
            Err(error) => return (None, Some(format!("Cargo metadata probe failed: {error}"))),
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
    match serde_json::from_slice(&output.stdout) {
        Ok(metadata) => (Some(metadata), None),
        Err(error) => (
            None,
            Some(format!("Cargo metadata output was not valid JSON: {error}")),
        ),
    }
}

fn package_scopes(repository: &Path, metadata: &CargoMetadata) -> Vec<PackageScope> {
    let workspace_members: BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    metadata
        .packages
        .iter()
        .filter(|package| workspace_members.contains(package.id.as_str()))
        .filter_map(|package| {
            let manifest_root = package.manifest_path.parent()?;
            let root = if manifest_root == repository {
                String::new()
            } else {
                normalize_source(repository, &manifest_root.to_string_lossy())?
            };
            let mut representable = !package.targets.is_empty()
                && reject_symlink_components(&package.manifest_path).is_ok();
            let mut target_roots = BTreeSet::new();
            for target in &package.targets {
                let Some(target_root) =
                    normalize_source(repository, &target.src_path.to_string_lossy())
                else {
                    representable = false;
                    continue;
                };
                if reject_symlink_components(&target.src_path).is_err() {
                    representable = false;
                }
                if !target_roots.insert(target_root) {
                    representable = false;
                }
            }
            Some(PackageScope {
                root,
                target_roots,
                representable,
            })
        })
        .collect()
}

fn cargo_target_roots(
    repository: &Path,
    metadata: &CargoMetadata,
) -> (BTreeSet<String>, Option<String>) {
    let mut roots = BTreeSet::new();
    for package in &metadata.packages {
        for target in &package.targets {
            if reject_symlink_components(&target.src_path).is_err() {
                return (
                    BTreeSet::new(),
                    Some(
                        "Cargo metadata target source path crosses a symlink or is unreadable"
                            .to_owned(),
                    ),
                );
            }
            let Some(root) = target_source_identity(repository, &target.src_path) else {
                return (
                    BTreeSet::new(),
                    Some("Cargo metadata contained an invalid target source path".to_owned()),
                );
            };
            if roots.len() >= MAX_CARGO_TARGET_ROOTS && !roots.contains(&root) {
                return (
                    BTreeSet::new(),
                    Some(format!(
                        "Cargo metadata target roots exceeded {MAX_CARGO_TARGET_ROOTS}"
                    )),
                );
            }
            roots.insert(root);
        }
    }
    (roots, None)
}

fn negative_coverage(
    repository: &Path,
    paths: &[String],
    packages: &[PackageScope],
    records: &[(bool, Option<BTreeSet<String>>)],
    fresh_sources: &BTreeSet<String>,
) -> Result<BTreeSet<String>, &'static str> {
    if paths.len() > MAX_NEGATIVE_PATHS {
        return Err("Rust negative-coverage path count exceeded its bound");
    }
    if records.iter().any(|(_, roots)| roots.is_none()) {
        return Ok(BTreeSet::new());
    }
    let mut scopes: BTreeMap<&str, Vec<&PackageScope>> = BTreeMap::new();
    let mut root_owners: BTreeMap<&str, usize> = BTreeMap::new();
    for package in packages {
        scopes.entry(&package.root).or_default().push(package);
        for target_root in &package.target_roots {
            let count = root_owners.entry(target_root).or_default();
            *count = count.saturating_add(1);
        }
    }
    let root_freshness = target_root_freshness(packages, records);
    let package_freshness = package_freshness(packages, &root_owners, &root_freshness);
    let mut covered = BTreeSet::new();
    for path in paths {
        if fresh_sources.contains(path) {
            continue;
        }
        let Some(package) = owning_scope(repository, path, &scopes) else {
            continue;
        };
        if package_freshness
            .get(package.root.as_str())
            .copied()
            .unwrap_or(false)
        {
            let remaining = MAX_SOURCE_PATHS.saturating_sub(fresh_sources.len());
            if covered.len() >= remaining {
                return Err("Rust positive and negative evidence exceeded its path bound");
            }
            covered.insert(path.clone());
        }
    }
    Ok(covered)
}

fn target_root_freshness(
    packages: &[PackageScope],
    records: &[(bool, Option<BTreeSet<String>>)],
) -> BTreeMap<String, (bool, bool)> {
    let mut roots: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for package in packages {
        for target_root in &package.target_roots {
            roots.entry(target_root.clone()).or_insert((false, true));
        }
    }
    for (fresh, record_roots) in records {
        let Some(record_roots) = record_roots else {
            continue;
        };
        for target_root in record_roots {
            if let Some((seen, proven)) = roots.get_mut(target_root) {
                *seen = true;
                *proven &= *fresh && record_roots.len() == 1;
            }
        }
    }
    roots
}

fn package_freshness(
    packages: &[PackageScope],
    root_owners: &BTreeMap<&str, usize>,
    root_freshness: &BTreeMap<String, (bool, bool)>,
) -> BTreeMap<String, bool> {
    let mut freshness = BTreeMap::new();
    for package in packages {
        let fresh = package.representable
            && !package.target_roots.is_empty()
            && package.target_roots.iter().all(|target_root| {
                if root_owners.get(target_root.as_str()) != Some(&1) {
                    return false;
                }
                root_freshness
                    .get(target_root)
                    .is_some_and(|(seen, proven)| *seen && *proven)
            });
        freshness
            .entry(package.root.clone())
            .and_modify(|known| *known &= fresh)
            .or_insert(fresh);
    }
    freshness
}

fn owning_scope<'a>(
    repository: &Path,
    source: &str,
    scopes: &BTreeMap<&str, Vec<&'a PackageScope>>,
) -> Option<&'a PackageScope> {
    let source_path = repository.join(source);
    reject_symlink_components(&source_path).ok()?;
    let source_metadata = fs::symlink_metadata(&source_path).ok()?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_file() {
        return None;
    }
    let mut directory = source_path.parent()?.to_owned();
    let mut depth = 0_usize;
    loop {
        depth = depth.saturating_add(1);
        if depth > MAX_MANIFEST_DEPTH {
            return None;
        }
        let metadata = fs::symlink_metadata(&directory).ok()?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return None;
        }
        let manifest = directory.join("Cargo.toml");
        match fs::symlink_metadata(&manifest) {
            Ok(metadata) if metadata.file_type().is_symlink() => return None,
            Ok(metadata) if metadata.is_file() => {
                let root = if directory == repository {
                    String::new()
                } else {
                    normalize_source(repository, &directory.to_string_lossy())?
                };
                let packages = scopes.get(root.as_str())?;
                return match packages.as_slice() {
                    [package] => Some(*package),
                    _ => None,
                };
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) | Err(_) => return None,
        }
        if directory == repository {
            return None;
        }
        directory = directory.parent()?.to_owned();
        if !directory.starts_with(repository) {
            return None;
        }
    }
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
        } else if argument == "--features" || argument == "-F" {
            let Some(value) = argv.get(index.saturating_add(1)) else {
                return Err("Cargo feature probe option is missing its value");
            };
            if value.starts_with('-') {
                index = index.saturating_add(2);
                continue;
            }
            metadata.push(argument.clone());
            metadata.push(value.clone());
            index = index.saturating_add(2);
            continue;
        } else if matches!(
            argument.as_str(),
            "--all-features" | "--no-default-features"
        ) || argument.starts_with("--features=")
            || (argument.starts_with("-F") && argument.len() > 2)
            || argument.starts_with("--manifest-path=")
            || argument.starts_with("--config=")
        {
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

fn collect_dep_info(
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

fn record_dep_info(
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

fn target_source_identity(repository: &Path, source: &Path) -> Option<String> {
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
        CargoInvocation, CargoMetadata, CargoPackage, CargoTarget, DepFingerprint, Scan,
        can_isolate_target_dir, collect_fresh_evidence, explicit_target_dir, finish_fresh_evidence,
        is_fresh, metadata_argv, normalize_source, package_scopes, parse_makefile_dependencies,
        record_dep_info,
    };
    use crate::gate::cache;
    use crate::gate::process;
    use crate::gate::process::{ProcessResult, ProcessStatus};
    use std::collections::{BTreeMap, BTreeSet};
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
    fn one_unrepresentable_target_invalidates_package_scope() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let manifest = repository.path().join("Cargo.toml");
            fs::write(&manifest, "[package]\nname=\"scope\"\nversion=\"0.1.0\"\n")?;
            fs::create_dir_all(repository.path().join("src"))?;
            fs::write(repository.path().join("src/lib.rs"), "")?;
            let outside = repository.path().join("../outside.rs");
            let metadata = CargoMetadata {
                target_directory: repository.path().join("target"),
                workspace_members: vec!["scope 0.1.0".to_owned()],
                resolve: None,
                packages: vec![CargoPackage {
                    id: "scope 0.1.0".to_owned(),
                    manifest_path: manifest,
                    targets: vec![
                        CargoTarget {
                            src_path: repository.path().join("src/lib.rs"),
                        },
                        CargoTarget { src_path: outside },
                    ],
                }],
            };
            let scopes = package_scopes(repository.path(), &metadata);
            assert_eq!(scopes.len(), 1);
            assert!(!scopes[0].representable);
            assert_eq!(scopes[0].target_roots.len(), 1);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn duplicate_target_roots_in_one_package_are_unrepresentable() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let manifest = repository.path().join("Cargo.toml");
            let target = repository.path().join("src/lib.rs");
            fs::write(&manifest, "[package]\nname=\"scope\"\nversion=\"0.1.0\"\n")?;
            fs::create_dir_all(repository.path().join("src"))?;
            fs::write(&target, "")?;
            let metadata = CargoMetadata {
                target_directory: repository.path().join("target"),
                workspace_members: vec!["scope 0.1.0".to_owned()],
                resolve: None,
                packages: vec![CargoPackage {
                    id: "scope 0.1.0".to_owned(),
                    manifest_path: manifest,
                    targets: vec![
                        CargoTarget {
                            src_path: target.clone(),
                        },
                        CargoTarget { src_path: target },
                    ],
                }],
            };
            let scopes = package_scopes(repository.path(), &metadata);
            assert_eq!(scopes.len(), 1);
            assert!(!scopes[0].representable);
            assert_eq!(scopes[0].target_roots.len(), 1);
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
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
    fn only_unambiguous_cargo_target_selection_can_be_isolated() {
        assert!(can_isolate_target_dir(&[
            "cargo".into(),
            "check".into(),
            "--locked".into(),
        ]));
        assert!(!can_isolate_target_dir(&[
            "cargo".into(),
            "check".into(),
            "--target-dir".into(),
            "shared".into(),
        ]));
        assert!(!can_isolate_target_dir(&[
            "cargo".into(),
            "check".into(),
            "--config".into(),
            "build.target-dir=shared".into(),
        ]));
        assert!(!can_isolate_target_dir(&[
            "cargo".into(),
            "--config=some-config.toml".into(),
            "check".into(),
        ]));
    }

    #[test]
    fn standalone_cargo_probe_does_not_claim_ambient_target_ownership() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let snapshot = super::capture_before(repository.path(), &["cargo".into(), "check".into()])
            .expect("snapshot");
        let evidence = snapshot.after(repository.path()).expect("evidence");
        assert!(!evidence.complete);
        assert_eq!(
            evidence.reason.as_deref(),
            Some("Rust reachability requires a session-owned Cargo target directory")
        );
    }

    #[test]
    fn cache_entries_from_shared_target_attribution_are_rejected() {
        let argv = ["cargo".to_owned(), "check".to_owned()];
        let old_hash = gitmonger_vcs::hash::sha256(
            std::iter::once(b"gitmonger-gate-argv-v1\0".as_slice()).chain(
                argv.iter()
                    .flat_map(|argument| [argument.as_bytes(), b"\0".as_slice()]),
            ),
        )
        .expect("old gate identity");
        let host = cache::HostFingerprint {
            rustc_release: "1.92.0".to_owned(),
            rustc_host: "x86_64-unknown-linux-gnu".to_owned(),
            build_env_sha256: "0".repeat(64),
        };
        let old_entry = cache::new(
            old_hash,
            host.clone(),
            0,
            ProcessResult {
                status: ProcessStatus {
                    code: Some(0),
                    success: true,
                    signal: None,
                },
                stdout: Vec::new(),
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            },
            Vec::new(),
        );
        let old_note = cache::encode(&old_entry).expect("old cache note");
        let current_hash = crate::gate::argv_hash(&argv).expect("current gate identity");
        assert!(cache::decode(&old_note, &current_hash, &host).is_none());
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

    #[test]
    fn dep_info_mutation_between_attribution_and_sources_is_incomplete() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let dep_info = repository.path().join("target/debug/deps/pkg.d");
            fs::create_dir_all(dep_info.parent().ok_or("dep-info parent missing")?)?;
            let target_root = repository.path().join("src/lib.rs");
            let alternate = repository.path().join("src/alt.rs");
            let first = format!("target: {}\n", target_root.display());
            let second = format!("target: {}\n", alternate.display());
            assert_eq!(first.len(), second.len());
            fs::write(&dep_info, &first)?;
            let metadata = fs::metadata(&dep_info)?;
            let roots = BTreeSet::from(["src/lib.rs".to_owned(), "src/alt.rs".to_owned()]);
            let mut files = BTreeMap::new();
            let mut bytes_seen = 0_usize;
            record_dep_info(
                &dep_info,
                metadata.modified().ok(),
                &mut files,
                &mut bytes_seen,
                repository.path(),
                &roots,
            )?;
            fs::write(&dep_info, &second)?;

            let evidence = collect_fresh_evidence(
                repository.path(),
                &BTreeMap::new(),
                Scan {
                    files,
                    reason: None,
                },
            );
            assert_eq!(evidence.unusable_files, 1);
            let evidence = finish_fresh_evidence(repository.path(), &[], &[], evidence);
            assert!(!evidence.complete, "{evidence:?}");
            assert!(evidence.sources.is_empty(), "{evidence:?}");
            assert!(evidence.negative_paths.is_empty(), "{evidence:?}");
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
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
                String::from("--all-targets"),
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
            let snapshot =
                super::capture_before_with_target_dir(repository.path(), &argv, Some(&target_dir))?;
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
            let evidence = snapshot.after_for_paths(repository.path(), &["src/alpha.rs".into()])?;
            assert!(evidence.complete);
            assert!(evidence.sources.contains("src/lib.rs"));
            assert!(!evidence.sources.contains("src/alpha.rs"));
            assert!(
                evidence.negative_paths.contains("src/alpha.rs"),
                "{evidence:?}"
            );
            let findings = crate::gate::probe::evaluate(
                &[crate::gate::cache::SourceEvidence {
                    language: "rust".to_owned(),
                    sources: evidence.sources,
                    negative_paths: evidence.negative_paths,
                    complete: evidence.complete,
                    reason: evidence.reason,
                }],
                &["src/alpha.rs".to_owned()],
            );
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].code, "gate.vacuous");
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn workspace_absence_is_unknown_when_a_member_target_is_cached() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let root = repository.path();
            fs::write(
                root.join("Cargo.toml"),
                "[workspace]\nmembers = [\"crates/a\", \"crates/b\", \"crates/c\"]\nresolver = \"2\"\n",
            )?;
            for member in ["a", "b", "c"] {
                let package = root.join("crates").join(member);
                fs::create_dir_all(package.join("src"))?;
                fs::write(
                    package.join("Cargo.toml"),
                    format!(
                        "[package]\nname = \"pkg_{member}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"
                    ),
                )?;
                fs::write(package.join("src/lib.rs"), "pub fn value() -> u8 { 1 }\n")?;
            }
            let target_dir = tempfile::tempdir()?;
            let argv = vec![
                "cargo".to_owned(),
                "check".to_owned(),
                "--workspace".to_owned(),
                "--all-targets".to_owned(),
                "--locked".to_owned(),
                "--offline".to_owned(),
                "--target-dir".to_owned(),
                target_dir.path().to_string_lossy().into_owned(),
            ];
            let lock = process::run(
                root,
                &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
            )?;
            assert!(lock.status.success, "{lock:?}");
            let baseline = process::run(root, &argv)?;
            assert!(baseline.status.success, "{baseline:?}");

            let snapshot =
                super::capture_before_with_target_dir(root, &argv, Some(target_dir.path()))?;
            fs::write(
                root.join("crates/c/src/lib.rs"),
                "pub fn value() -> u8 { 2 }\n",
            )?;
            let gate = process::run(root, &argv)?;
            assert!(gate.status.success, "{gate:?}");
            let paths = [
                "crates/a/src/lib.rs".to_owned(),
                "crates/b/src/lib.rs".to_owned(),
                "crates/c/src/lib.rs".to_owned(),
            ];
            let evidence = snapshot.after_for_paths(root, &paths)?;
            assert!(evidence.complete, "{evidence:?}");
            assert_eq!(evidence.sources, BTreeSet::from([paths[2].clone()]));
            assert!(evidence.negative_paths.is_empty(), "{evidence:?}");

            let findings = crate::gate::probe::evaluate(
                &[crate::gate::cache::SourceEvidence {
                    language: "rust".to_owned(),
                    sources: evidence.sources,
                    negative_paths: evidence.negative_paths,
                    complete: evidence.complete,
                    reason: evidence.reason,
                }],
                &paths,
            );
            assert_eq!(findings.len(), 2);
            assert!(
                findings
                    .iter()
                    .all(|finding| finding.code == "gate.unprobed")
            );
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn cross_package_import_does_not_prove_another_target_fresh() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let root = repository.path();
            fs::write(
                root.join("Cargo.toml"),
                "[workspace]\nmembers = [\"crates/a\", \"crates/b\", \"crates/c\"]\nresolver = \"2\"\n",
            )?;
            for member in ["a", "b", "c"] {
                let package = root.join("crates").join(member);
                fs::create_dir_all(package.join("src"))?;
                let features = if member == "a" {
                    "\n[features]\nextra = []\n"
                } else {
                    ""
                };
                fs::write(
                    package.join("Cargo.toml"),
                    format!(
                        "[package]\nname = \"pkg_{member}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{features}"
                    ),
                )?;
                let source = match member {
                    "a" => {
                        "#[cfg(feature = \"extra\")] pub mod alternate;\npub fn value() -> u8 { 1 }\n"
                    }
                    "c" => {
                        "#[path = \"../../a/src/lib.rs\"] mod imported_a;\npub fn value() -> u8 { imported_a::value() }\n"
                    }
                    _ => "pub fn value() -> u8 { 1 }\n",
                };
                fs::write(package.join("src/lib.rs"), source)?;
            }
            fs::write(
                root.join("crates/a/src/alternate.rs"),
                "pub fn alternate() -> u8 { 2 }\n",
            )?;
            let target_dir = tempfile::tempdir()?;
            let argv = vec![
                "cargo".to_owned(),
                "check".to_owned(),
                "--workspace".to_owned(),
                "--all-targets".to_owned(),
                "--features".to_owned(),
                "pkg_a/extra".to_owned(),
                "--locked".to_owned(),
                "--offline".to_owned(),
                "--target-dir".to_owned(),
                target_dir.path().to_string_lossy().into_owned(),
            ];
            let lock = process::run(
                root,
                &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
            )?;
            assert!(lock.status.success, "{lock:?}");
            let baseline = process::run(root, &argv)?;
            assert!(baseline.status.success, "{baseline:?}");
            let snapshot =
                super::capture_before_with_target_dir(root, &argv, Some(target_dir.path()))?;
            fs::write(
                root.join("crates/c/src/lib.rs"),
                "#[path = \"../../a/src/lib.rs\"] mod imported_a;\npub fn value() -> u8 { imported_a::value() + 1 }\n",
            )?;
            let gate = process::run(root, &argv)?;
            assert!(gate.status.success, "{gate:?}");
            let orphan = "crates/a/src/alternate.rs".to_owned();
            let paths = [orphan.clone()];
            let evidence = snapshot.after_for_paths(root, &paths)?;
            assert!(evidence.complete, "{evidence:?}");
            assert!(evidence.sources.contains("crates/a/src/lib.rs"));
            assert!(!evidence.sources.contains(&orphan));
            assert!(!evidence.negative_paths.contains(&orphan), "{evidence:?}");
            let findings = crate::gate::probe::evaluate(
                &[crate::gate::cache::SourceEvidence {
                    language: "rust".to_owned(),
                    sources: evidence.sources,
                    negative_paths: evidence.negative_paths,
                    complete: evidence.complete,
                    reason: evidence.reason,
                }],
                &paths,
            );
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].code, "gate.unprobed");
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn shared_target_root_does_not_prove_package_scope_fresh() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let root = repository.path();
            fs::write(
                root.join("Cargo.toml"),
                "[workspace]\nmembers = [\"crates/a\", \"crates/c\"]\nresolver = \"2\"\n",
            )?;
            fs::create_dir_all(root.join("crates/a/src"))?;
            fs::write(
                root.join("crates/a/Cargo.toml"),
                "[package]\nname = \"pkg_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nextra = []\n",
            )?;
            fs::write(
                root.join("crates/a/src/lib.rs"),
                "#[cfg(feature = \"extra\")] pub mod alternate;\npub fn value() -> u8 { 1 }\n",
            )?;
            fs::write(
                root.join("crates/a/src/alternate.rs"),
                "pub fn alternate() -> u8 { 2 }\n",
            )?;
            fs::create_dir_all(root.join("crates/c"))?;
            fs::write(
                root.join("crates/c/Cargo.toml"),
                "[package]\nname = \"pkg_c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"../a/src/lib.rs\"\n",
            )?;
            let target_dir = tempfile::tempdir()?;
            let argv = vec![
                "cargo".to_owned(),
                "check".to_owned(),
                "-p".to_owned(),
                "pkg_c".to_owned(),
                "--locked".to_owned(),
                "--offline".to_owned(),
                "--target-dir".to_owned(),
                target_dir.path().to_string_lossy().into_owned(),
            ];
            let lock = process::run(
                root,
                &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
            )?;
            assert!(lock.status.success, "{lock:?}");
            let baseline = process::run(root, &argv)?;
            assert!(baseline.status.success, "{baseline:?}");
            let snapshot =
                super::capture_before_with_target_dir(root, &argv, Some(target_dir.path()))?;
            assert_eq!(snapshot.packages.len(), 2);
            assert!(
                snapshot
                    .packages
                    .iter()
                    .all(|package| package.target_roots.contains("crates/a/src/lib.rs"))
            );
            fs::write(
                root.join("crates/a/src/lib.rs"),
                "#[cfg(feature = \"extra\")] pub mod alternate;\npub fn value() -> u8 { 3 }\n",
            )?;
            let gate = process::run(root, &argv)?;
            assert!(gate.status.success, "{gate:?}");
            let orphan = "crates/a/src/alternate.rs".to_owned();
            let evidence = snapshot.after_for_paths(root, std::slice::from_ref(&orphan))?;
            assert!(evidence.complete, "{evidence:?}");
            assert!(evidence.sources.contains("crates/a/src/lib.rs"));
            assert!(!evidence.negative_paths.contains(&orphan), "{evidence:?}");
            let findings = crate::gate::probe::evaluate(
                &[crate::gate::cache::SourceEvidence {
                    language: "rust".to_owned(),
                    sources: evidence.sources,
                    negative_paths: evidence.negative_paths,
                    complete: evidence.complete,
                    reason: evidence.reason,
                }],
                std::slice::from_ref(&orphan),
            );
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].code, "gate.unprobed");
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn unlisted_nested_manifest_is_not_owned_by_root_package() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let root = repository.path();
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"root_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )?;
            fs::create_dir_all(root.join("src"))?;
            fs::write(root.join("src/lib.rs"), "pub fn value() -> u8 { 1 }\n")?;
            fs::create_dir_all(root.join("tools/nested/src"))?;
            fs::write(
                root.join("tools/nested/Cargo.toml"),
                "[package]\nname = \"nested_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )?;
            fs::write(
                root.join("tools/nested/src/lib.rs"),
                "pub fn nested() -> u8 { 1 }\n",
            )?;
            let target_dir = tempfile::tempdir()?;
            let argv = vec![
                "cargo".to_owned(),
                "check".to_owned(),
                "--locked".to_owned(),
                "--offline".to_owned(),
                "--target-dir".to_owned(),
                target_dir.path().to_string_lossy().into_owned(),
            ];
            let lock = process::run(
                root,
                &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
            )?;
            assert!(lock.status.success, "{lock:?}");
            let baseline = process::run(root, &argv)?;
            assert!(baseline.status.success, "{baseline:?}");
            let snapshot =
                super::capture_before_with_target_dir(root, &argv, Some(target_dir.path()))?;
            fs::write(root.join("src/lib.rs"), "pub fn value() -> u8 { 2 }\n")?;
            let gate = process::run(root, &argv)?;
            assert!(gate.status.success, "{gate:?}");
            let nested = "tools/nested/src/lib.rs".to_owned();
            let paths = [nested.clone()];
            let evidence = snapshot.after_for_paths(root, &paths)?;
            assert!(evidence.complete, "{evidence:?}");
            assert!(!evidence.negative_paths.contains(&nested), "{evidence:?}");
            let findings = crate::gate::probe::evaluate(
                &[crate::gate::cache::SourceEvidence {
                    language: "rust".to_owned(),
                    sources: evidence.sources,
                    negative_paths: evidence.negative_paths,
                    complete: evidence.complete,
                    reason: evidence.reason,
                }],
                &paths,
            );
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].code, "gate.unprobed");
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn external_path_dependency_include_does_not_prove_workspace_target_fresh() {
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let repository = tempfile::tempdir()?;
            let root = repository.path();
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"root_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nfoo = []\n[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n",
            )?;
            fs::create_dir_all(root.join("src"))?;
            fs::write(root.join("src/lib.rs"), "pub fn root() {}\n")?;
            fs::create_dir_all(root.join("crates/a/src"))?;
            fs::write(
                root.join("crates/a/Cargo.toml"),
                "[package]\nname = \"pkg_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nextra = []\n",
            )?;
            fs::write(
                root.join("crates/a/src/lib.rs"),
                "#[cfg(feature = \"extra\")] pub mod alternate;\npub fn value() -> u8 { 1 }\n",
            )?;
            fs::write(
                root.join("crates/a/src/alternate.rs"),
                "pub fn alternate() -> u8 { 2 }\n",
            )?;
            let external = tempfile::tempdir()?;
            let external_root = external.path();
            fs::create_dir_all(external_root.join("src"))?;
            fs::write(
                external_root.join("Cargo.toml"),
                "[package]\nname = \"external\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )?;
            let included_root = root.join("crates/a/src/lib.rs");
            let external_source = format!(
                "#[path = {:?}] mod included_a;\npub fn value() -> u8 {{ included_a::value() }}\n",
                included_root.to_string_lossy()
            );
            let external_manifest_path = external_root.to_string_lossy().replace('\\', "/");
            fs::write(external_root.join("src/lib.rs"), &external_source)?;
            fs::create_dir_all(root.join("crates/b/src"))?;
            fs::write(
                root.join("crates/b/Cargo.toml"),
                format!(
                    "[package]\nname = \"pkg_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nexternal = {{ path = {external_manifest_path:?}, optional = true }}\n[features]\nfoo = [\"dep:external\"]\n"
                ),
            )?;
            fs::write(
                root.join("crates/b/src/lib.rs"),
                "pub fn value() -> u8 { external::value() }\n",
            )?;
            let target_dir = tempfile::tempdir()?;
            let argv = vec![
                "cargo".to_owned(),
                "check".to_owned(),
                "--features".to_owned(),
                "foo".to_owned(),
                "-p".to_owned(),
                "pkg_b".to_owned(),
                "--locked".to_owned(),
                "--offline".to_owned(),
                "--target-dir".to_owned(),
                target_dir.path().to_string_lossy().into_owned(),
            ];
            let lock = process::run(
                root,
                &["cargo", "generate-lockfile", "--offline"].map(str::to_owned),
            )?;
            assert!(lock.status.success, "{lock:?}");
            let baseline = process::run(root, &argv)?;
            assert!(baseline.status.success, "{baseline:?}");
            let snapshot =
                super::capture_before_with_target_dir(root, &argv, Some(target_dir.path()))?;
            assert!(
                snapshot
                    .packages
                    .iter()
                    .any(|package| package.target_roots.contains("crates/a/src/lib.rs")),
                "workspace target root missing from metadata scopes"
            );
            let invocation = CargoInvocation::parse(&argv)
                .ok_or("could not parse the fixture's Cargo gate command")?;
            let (metadata, reason) = super::cargo_metadata(root, &argv, &invocation, None);
            let metadata = metadata.ok_or_else(|| {
                format!(
                    "Cargo metadata was unavailable: {}",
                    reason.unwrap_or_default()
                )
            })?;
            assert!(
                metadata
                    .packages
                    .iter()
                    .any(|package| package.manifest_path == external_root.join("Cargo.toml")),
                "resolved dependency target was omitted from bounded Cargo metadata"
            );
            let selected_package = metadata
                .packages
                .iter()
                .find(|package| package.manifest_path == root.join("crates/b/Cargo.toml"))
                .ok_or("selected workspace package was absent from Cargo metadata")?;
            let external_package = metadata
                .packages
                .iter()
                .find(|package| package.manifest_path == external_root.join("Cargo.toml"))
                .ok_or("external path dependency was absent from Cargo metadata")?;
            let dependency_is_resolved = metadata
                .resolve
                .as_ref()
                .and_then(|resolve| {
                    resolve
                        .nodes
                        .iter()
                        .find(|node| node.id == selected_package.id)
                })
                .is_some_and(|node| {
                    node.deps
                        .iter()
                        .any(|dependency| dependency.pkg == external_package.id)
                });
            assert!(
                dependency_is_resolved,
                "feature metadata did not resolve pkg_b/foo's external dependency"
            );
            let external_target =
                super::target_source_identity(root, &external_root.join("src/lib.rs"))
                    .ok_or("external target source path could not be represented")?;
            assert!(
                snapshot
                    .packages
                    .iter()
                    .all(|package| !package.target_roots.contains(&external_target)),
                "external dependency was incorrectly assigned workspace package scope"
            );
            assert!(snapshot.target_roots.contains(&external_target));
            assert_eq!(snapshot.packages.len(), 3);
            fs::write(
                external_root.join("src/lib.rs"),
                format!(
                    "#[path = {:?}] mod included_a;\npub fn value() -> u8 {{ included_a::value() + 1 }}\n",
                    included_root.to_string_lossy()
                ),
            )?;
            let gate = process::run(root, &argv)?;
            assert!(gate.status.success, "{gate:?}");
            let known_roots = &snapshot.target_roots;
            let Some(target_dir) = snapshot.target_dir.as_deref() else {
                return Err("Cargo target directory was not resolved".into());
            };
            let scan = super::collect_dep_info(root, target_dir, known_roots)?;
            let attributed_external_dependency = scan.files.iter().any(|(path, current)| {
                super::is_fresh(snapshot.before.get(path), current)
                    && current.target_roots.as_ref().is_some_and(|roots| {
                        roots
                            == &BTreeSet::from([
                                "crates/a/src/lib.rs".to_owned(),
                                external_target.clone(),
                            ])
                    })
            });
            assert!(
                attributed_external_dependency,
                "fresh dep-info did not isolate the workspace root imported by the external crate"
            );
            let orphan = "crates/a/src/alternate.rs".to_owned();
            let paths = [orphan.clone()];
            let evidence = snapshot.after_for_paths(root, &paths)?;
            assert!(evidence.complete, "{evidence:?}");
            assert!(
                evidence.sources.contains("crates/a/src/lib.rs"),
                "{evidence:?}"
            );
            assert!(!evidence.sources.contains(&orphan), "{evidence:?}");
            assert!(!evidence.negative_paths.contains(&orphan), "{evidence:?}");
            let findings = crate::gate::probe::evaluate(
                &[crate::gate::cache::SourceEvidence {
                    language: "rust".to_owned(),
                    sources: evidence.sources,
                    negative_paths: evidence.negative_paths,
                    complete: evidence.complete,
                    reason: evidence.reason,
                }],
                &paths,
            );
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].code, "gate.unprobed");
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
            let snapshot =
                super::capture_before_with_target_dir(repository.path(), &argv, Some(&target_dir))?;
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
