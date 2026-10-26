//! Assembly of fresh dep-info records into Rust reachability evidence.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::RustEvidence;
use super::dep_info;
use super::dep_info::{DepFingerprint, Scan};
use super::makefile;
use super::metadata::PackageScope;
use super::negative;
use super::paths;
use crate::limits::MAX_RUST_SOURCE_PATHS;

pub(super) struct FreshnessRecord {
    pub(super) fresh: bool,
    pub(super) target_roots: Option<BTreeSet<String>>,
}

pub(super) struct FreshEvidence {
    sources: BTreeSet<String>,
    records: Vec<FreshnessRecord>,
    fresh_files: usize,
    parseable_files: usize,
    unusable_files: usize,
    reason: Option<String>,
}

pub(super) fn collect_fresh_evidence(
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
        let changed = dep_info::is_fresh(before.get(&path), &current);
        let DepFingerprint {
            length,
            digest,
            target_roots,
            ..
        } = current;
        let has_target_attribution = target_roots.is_some();
        fresh.records.push(FreshnessRecord {
            fresh: changed,
            target_roots,
        });
        if !changed {
            continue;
        }
        fresh.fresh_files = fresh.fresh_files.saturating_add(1);
        if !has_target_attribution {
            fresh.unusable_files = fresh.unusable_files.saturating_add(1);
            continue;
        }
        let Ok(bytes) = dep_info::read_dep_info(&path) else {
            fresh.unusable_files = fresh.unusable_files.saturating_add(1);
            continue;
        };
        if !matches_dep_fingerprint(length, &digest, &bytes) {
            fresh.unusable_files = fresh.unusable_files.saturating_add(1);
            continue;
        }
        let Some(dependencies) = makefile::parse_makefile_dependencies(&bytes)
            .filter(|dependencies| !dependencies.is_empty())
        else {
            fresh.unusable_files = fresh.unusable_files.saturating_add(1);
            continue;
        };
        fresh.parseable_files = fresh.parseable_files.saturating_add(1);
        for dependency in dependencies {
            if let Some(source) = paths::normalize_source(repository, &dependency) {
                if fresh.sources.len() >= MAX_RUST_SOURCE_PATHS {
                    fresh.reason = Some(format!(
                        "fresh dep-info source evidence exceeded {MAX_RUST_SOURCE_PATHS} paths"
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

pub(super) fn finish_fresh_evidence(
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
    let negative_paths = match negative::negative_coverage(
        repository,
        paths,
        packages,
        &fresh.records,
        &fresh.sources,
    ) {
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

#[cfg(test)]
mod tests {
    use super::super::dep_info as dep_info_module;
    use super::super::dep_info::Scan;
    use super::{collect_fresh_evidence, finish_fresh_evidence};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;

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
            dep_info_module::record_dep_info(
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
}
