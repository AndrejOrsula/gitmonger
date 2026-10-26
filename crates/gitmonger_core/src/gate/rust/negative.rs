//! Negative coverage: gate paths proven absent from every fresh target of
//! their uniquely owning Cargo package.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

use super::evidence::FreshnessRecord;
use super::metadata::PackageScope;
use super::paths;
use crate::limits::{MAX_CARGO_MANIFEST_DEPTH, MAX_RUST_NEGATIVE_PATHS, MAX_RUST_SOURCE_PATHS};

pub(super) fn negative_coverage(
    repository: &Path,
    paths: &[String],
    packages: &[PackageScope],
    records: &[FreshnessRecord],
    fresh_sources: &BTreeSet<String>,
) -> Result<BTreeSet<String>, &'static str> {
    if paths.len() > MAX_RUST_NEGATIVE_PATHS {
        return Err("Rust negative-coverage path count exceeded its bound");
    }
    if records.iter().any(|record| record.target_roots.is_none()) {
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
            let remaining = MAX_RUST_SOURCE_PATHS.saturating_sub(fresh_sources.len());
            if covered.len() >= remaining {
                return Err("Rust positive and negative evidence exceeded its path bound");
            }
            covered.insert(path.clone());
        }
    }
    Ok(covered)
}

struct TargetRootFreshness {
    seen: bool,
    proven: bool,
}

fn target_root_freshness(
    packages: &[PackageScope],
    records: &[FreshnessRecord],
) -> BTreeMap<String, TargetRootFreshness> {
    let mut roots: BTreeMap<String, TargetRootFreshness> = BTreeMap::new();
    for package in packages {
        for target_root in &package.target_roots {
            roots
                .entry(target_root.clone())
                .or_insert(TargetRootFreshness {
                    seen: false,
                    proven: true,
                });
        }
    }
    for record in records {
        let FreshnessRecord {
            fresh,
            target_roots: record_roots,
        } = record;
        let Some(record_roots) = record_roots else {
            continue;
        };
        for target_root in record_roots {
            if let Some(root_freshness) = roots.get_mut(target_root) {
                root_freshness.seen = true;
                root_freshness.proven &= *fresh && record_roots.len() == 1;
            }
        }
    }
    roots
}

fn package_freshness(
    packages: &[PackageScope],
    root_owners: &BTreeMap<&str, usize>,
    root_freshness: &BTreeMap<String, TargetRootFreshness>,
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
                    .is_some_and(|freshness| freshness.seen && freshness.proven)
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
    paths::reject_symlink_components(&source_path).ok()?;
    let source_metadata = fs::symlink_metadata(&source_path).ok()?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_file() {
        return None;
    }
    let mut directory = source_path.parent()?.to_owned();
    let mut depth = 0_usize;
    loop {
        depth = depth.saturating_add(1);
        if depth > MAX_CARGO_MANIFEST_DEPTH {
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
                    paths::normalize_source(repository, &directory.to_string_lossy())?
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
