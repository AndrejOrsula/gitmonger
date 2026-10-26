//! Read-only, per-unit diff statistics for a plan.
//!
//! Explanation uses the same repository snapshot and checker as plan
//! validation.  It reads objects through the memory-backed VCS writer and
//! never creates persistent objects, references, or working-copy changes.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use gitmonger_vcs::diff::{self, DiffError, TextEdit};
use gitmonger_vcs::write::{BackendError, Storage, VcsBackend, Writer};
use gitmonger_vcs::{ChangedEntry, TreeEntry};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::check;
use crate::limits::MAX_EXPLAIN_BLOB_BYTES;
use crate::model::{Plan, Unit};
use crate::{Finding, Summary};

/// A read-only explanation of a plan and its file-level diff statistics.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExplainReport {
    /// Findings produced by checking the plan against the repository.
    pub findings: Vec<Finding>,
    /// Coverage counts from the plan checker.
    pub summary: Summary,
    /// Units in authored plan order.
    pub units: Vec<ExplainUnit>,
}

impl ExplainReport {
    /// Return the checker's process exit classification.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        check::report_exit_code(&self.findings)
    }
}

/// One plan unit in an explanation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExplainUnit {
    /// One-based position in the plan.
    pub unit: usize,
    /// Commit subject from the plan.
    pub message: String,
    /// Optional commit body from the plan.
    pub body: Option<String>,
    /// Paths named by this unit, in authored order.
    pub paths: Vec<ExplainPath>,
}

/// One path named by a plan unit.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ExplainPath {
    /// Repository-relative path.
    pub path: String,
    /// Number of inserted text lines, or `None` when line statistics do not
    /// apply (for example, to binary content or a gitlink).
    pub additions: Option<usize>,
    /// Number of removed text lines, or `None` when line statistics do not
    /// apply (for example, to binary content or a gitlink).
    pub deletions: Option<usize>,
}

/// Failure while opening, inspecting, or reading the repository for an
/// explanation.
#[derive(Debug, Error)]
#[error("{message}")]
pub struct ExplainError {
    code: String,
    status: u8,
    message: String,
    #[source]
    source: Option<BackendError>,
}

impl ExplainError {
    /// Return the stable machine-readable failure code.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Return the process exit classification for this failure.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.status
    }

    fn backend(error: BackendError) -> Self {
        Self {
            code: error.code().to_owned(),
            status: 5,
            message: error.to_string(),
            source: Some(error),
        }
    }

    fn stats(message: impl Into<String>) -> Self {
        Self {
            code: String::from("repo.diff"),
            status: 5,
            message: message.into(),
            source: None,
        }
    }
}

/// Explain a plan against its target and base revisions.
///
/// # Errors
///
/// Returns repository lookup, object-read or text-diff errors. Invalid-plan
/// findings remain in the returned report with their path and unit context.
pub fn explain(repository: &Path, plan: &Plan) -> Result<ExplainReport, ExplainError> {
    let backend = Writer::open(repository, Storage::Memory).map_err(ExplainError::backend)?;
    explain_backend(&backend, plan)
}

fn explain_backend<B: VcsBackend>(backend: &B, plan: &Plan) -> Result<ExplainReport, ExplainError> {
    let snapshot = backend
        .inspect(&plan.meta.target, &plan.meta.base)
        .map_err(ExplainError::backend)?;
    let catalog = crate::hunks::Catalog::read_for_plan(backend, &snapshot, plan)
        .map_err(ExplainError::backend)?;
    let checked = check::check_with_catalog(plan, &snapshot, &catalog);
    let changes = snapshot
        .changes
        .iter()
        .map(|change| (change.path.as_str(), change))
        .collect::<BTreeMap<_, _>>();
    let mut stats = BTreeMap::new();
    let mut units = Vec::new();
    let mut whole_paths = HashSet::new();
    units
        .try_reserve(plan.units.len())
        .map_err(|error| ExplainError::stats(error.to_string()))?;

    for (unit_offset, unit) in plan.units.iter().enumerate() {
        whole_paths.clear();
        whole_paths
            .try_reserve(unit.paths.len())
            .map_err(|error| ExplainError::stats(error.to_string()))?;
        whole_paths.extend(unit.paths.iter().map(String::as_str));
        let number = unit_offset
            .checked_add(1)
            .ok_or_else(|| ExplainError::stats("plan unit number overflow"))?;
        let mut paths = Vec::new();
        for path in unit_paths(unit)? {
            let diff = if !whole_paths.contains(path.as_str()) {
                hunk_stats(&catalog, unit, &path)?
            } else if let Some(cached) = stats.get(path.as_str()) {
                *cached
            } else {
                let value = changes
                    .get(path.as_str())
                    .map(|change| path_stats(backend, change))
                    .transpose()?
                    .flatten();
                stats.insert(path.clone(), value);
                value
            };
            let (additions, deletions) = diff.map_or((None, None), |(additions, deletions)| {
                (Some(additions), Some(deletions))
            });
            paths.push(ExplainPath {
                path,
                additions,
                deletions,
            });
        }
        units.push(ExplainUnit {
            unit: number,
            message: unit.message.clone(),
            body: unit.body.clone(),
            paths,
        });
    }

    Ok(ExplainReport {
        findings: checked.findings,
        summary: checked.summary,
        units,
    })
}

fn hunk_stats(
    catalog: &crate::hunks::Catalog,
    unit: &Unit,
    path: &str,
) -> Result<Option<(usize, usize)>, ExplainError> {
    let Some(file) = catalog.paths.get(path) else {
        return Ok(None);
    };
    let mut selected = std::collections::BTreeSet::new();
    let mut additions = 0usize;
    let mut deletions = 0usize;
    for reference in unit.hunks.iter().filter(|reference| reference.path == path) {
        let Ok(index) = catalog.resolve(reference) else {
            return Ok(None);
        };
        if !selected.insert(index) {
            continue;
        }
        let Some(hunk) = index
            .checked_sub(1)
            .and_then(|offset| file.info.hunks.get(offset))
            .filter(|hunk| hunk.index == index)
        else {
            return Ok(None);
        };
        additions = hunk
            .after_end
            .checked_sub(hunk.after_start)
            .and_then(|count| additions.checked_add(count))
            .ok_or_else(|| ExplainError::stats("hunk addition count overflow"))?;
        deletions = hunk
            .before_end
            .checked_sub(hunk.before_start)
            .and_then(|count| deletions.checked_add(count))
            .ok_or_else(|| ExplainError::stats("hunk deletion count overflow"))?;
    }
    Ok(Some((additions, deletions)))
}

/// Assigned paths in first-mention order without repeats; explanation output
/// keeps plan order, unlike the sorted path sets compared by verification.
fn unit_paths(unit: &Unit) -> Result<Vec<String>, ExplainError> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let capacity = unit
        .paths
        .len()
        .checked_add(unit.hunks.len())
        .ok_or_else(|| ExplainError::stats("too many unit paths"))?;
    paths
        .try_reserve(capacity)
        .map_err(|error| ExplainError::stats(error.to_string()))?;
    seen.try_reserve(capacity)
        .map_err(|error| ExplainError::stats(error.to_string()))?;
    for path in unit.assigned_paths() {
        if seen.insert(path) {
            paths.push(path.to_owned());
        }
    }
    Ok(paths)
}

fn path_stats<B: VcsBackend>(
    backend: &B,
    change: &ChangedEntry,
) -> Result<Option<(usize, usize)>, ExplainError> {
    if change
        .before
        .as_ref()
        .is_some_and(|entry| !line_diff_mode(entry))
        || change
            .after
            .as_ref()
            .is_some_and(|entry| !line_diff_mode(entry))
    {
        return Ok(None);
    }

    let before = read_entry(backend, change.before.as_ref())?;
    let after = read_entry(backend, change.after.as_ref())?;
    match diff::line_edits(
        before.as_deref().unwrap_or_default(),
        after.as_deref().unwrap_or_default(),
    ) {
        Ok(edits) => count_edits(&edits).map(Some),
        Err(DiffError::Binary) => Ok(None),
        Err(error @ DiffError::Resources { .. }) => Err(ExplainError::stats(error.to_string())),
    }
}

fn line_diff_mode(entry: &TreeEntry) -> bool {
    matches!(entry.mode & 0o170_000, 0o100_000 | 0o120_000)
}

fn read_entry<B: VcsBackend>(
    backend: &B,
    entry: Option<&TreeEntry>,
) -> Result<Option<Vec<u8>>, ExplainError> {
    entry
        .map(|entry| {
            backend
                .read_blob_bounded(&entry.oid, MAX_EXPLAIN_BLOB_BYTES)
                .map_err(ExplainError::backend)
        })
        .transpose()
}

fn count_edits(edits: &[TextEdit]) -> Result<(usize, usize), ExplainError> {
    let mut additions = 0usize;
    let mut deletions = 0usize;
    for edit in edits {
        let added = edit
            .after_end
            .checked_sub(edit.after_start)
            .ok_or_else(|| ExplainError::stats("diff returned an invalid after range"))?;
        let deleted = edit
            .before_end
            .checked_sub(edit.before_start)
            .ok_or_else(|| ExplainError::stats("diff returned an invalid before range"))?;
        additions = additions
            .checked_add(added)
            .ok_or_else(|| ExplainError::stats("diff additions overflowed usize"))?;
        deletions = deletions
            .checked_add(deleted)
            .ok_or_else(|| ExplainError::stats("diff deletions overflowed usize"))?;
    }
    Ok((additions, deletions))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use gitmonger_fixtures::GitRepository;
    use gitmonger_vcs::VcsBackend;

    use super::{ExplainPath, explain, hunk_stats, unit_paths};
    use crate::limits::MAX_CATALOG_PATHS;
    use crate::model::{Hunk, Meta, Plan, Policy, Timestamps, Unit};

    fn plan(base: &str, target: &str, paths: &[&str]) -> Plan {
        Plan {
            meta: Meta {
                target: target.to_owned(),
                base: base.to_owned(),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy::default(),
            units: vec![Unit {
                message: String::from("explain changes"),
                body: Some(String::from("with details")),
                paths: paths.iter().map(|path| (*path).to_owned()).collect(),
                hunks: Vec::new(),
            }],
        }
    }

    fn paths_by_name(report: &super::ExplainReport) -> BTreeMap<String, ExplainPath> {
        report.units[0]
            .paths
            .iter()
            .cloned()
            .map(|path| (path.path.clone(), path))
            .collect()
    }

    #[test]
    fn unit_paths_keep_first_mention_order_without_repeats() {
        let hunk = |path: &str, index| Hunk {
            path: path.to_owned(),
            index,
            fingerprint: "0123abcd".to_owned(),
            lines: None,
        };
        let unit = Unit {
            message: String::from("subject"),
            body: None,
            paths: vec!["b".to_owned(), "a".to_owned(), "b".to_owned()],
            hunks: vec![hunk("c", 1), hunk("a", 1), hunk("c", 2)],
        };
        assert_eq!(unit_paths(&unit).expect("paths"), ["b", "a", "c"]);
    }

    #[test]
    fn unit_paths_deduplicate_catalog_path_cap_in_order() {
        let unit = Unit {
            message: String::from("subject"),
            body: None,
            paths: (0..MAX_CATALOG_PATHS)
                .map(|index| format!("path-{index}"))
                .collect(),
            hunks: Vec::new(),
        };

        let paths = unit_paths(&unit).expect("bounded path collection");
        assert_eq!(paths.len(), MAX_CATALOG_PATHS);
        assert_eq!(paths.first().map(String::as_str), Some("path-0"));
        let last_path = format!("path-{}", MAX_CATALOG_PATHS - 1);
        assert_eq!(paths.last().map(String::as_str), Some(last_path.as_str()));
    }

    #[test]
    fn duplicate_indexed_hunks_contribute_to_explanation_once() {
        let fixture = gitmonger_fixtures::rust_crate_fixture().expect("fixture");
        let backend =
            super::Writer::open(fixture.fixture().path(), super::Storage::Memory).expect("backend");
        let snapshot = backend
            .inspect(fixture.fixture().target_oid(), fixture.fixture().base_oid())
            .expect("snapshot");
        let catalog = crate::hunks::Catalog::read(&backend, &snapshot).expect("catalog");
        let file = catalog.paths.get("src/lib.rs").expect("lib path");
        let hunk = file.info.hunks.first().expect("first hunk");
        let reference = Hunk {
            path: String::from("src/lib.rs"),
            index: hunk.index,
            fingerprint: hunk.fingerprint.clone(),
            lines: None,
        };
        let unit = Unit {
            message: String::from("hunk stats"),
            body: None,
            paths: Vec::new(),
            hunks: vec![reference.clone(), reference],
        };
        let expected = (
            hunk.after_end - hunk.after_start,
            hunk.before_end - hunk.before_start,
        );

        let stats = hunk_stats(&catalog, &unit, "src/lib.rs").expect("stats");
        assert_eq!(stats, Some(expected));
    }

    #[test]
    fn reports_text_binary_gitlink_mode_and_rename_endpoints() {
        let repository = GitRepository::new().expect("fixture operation");
        repository
            .write_file("renamed-before.txt", b"same\n")
            .expect("fixture operation");
        repository
            .write_file("mode.sh", b"#!/bin/sh\necho mode\n")
            .expect("fixture operation");
        repository.add_all().expect("fixture operation");
        let base = repository
            .commit_at("base", 1_700_000_000)
            .expect("fixture operation");

        repository
            .rename("renamed-before.txt", "renamed-after.txt")
            .expect("fixture operation");
        repository
            .set_executable("mode.sh")
            .expect("fixture operation");
        repository
            .write_file("binary.dat", b"before\0after")
            .expect("fixture operation");
        repository.add_all().expect("fixture operation");
        let nested = GitRepository::new().expect("fixture operation");
        nested
            .write_file("README", b"nested\n")
            .expect("fixture operation");
        nested.add_all().expect("fixture operation");
        let nested_commit = nested
            .commit_at("nested", 1_700_000_000)
            .expect("fixture operation");
        repository
            .stage_gitlink("vendor/nested", &nested_commit)
            .expect("fixture operation");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("fixture operation");

        let before = repository
            .git(&["status", "--porcelain"])
            .expect("fixture operation");
        let report = explain(
            repository.path(),
            &plan(
                &base,
                &target,
                &[
                    "renamed-before.txt",
                    "renamed-after.txt",
                    "mode.sh",
                    "binary.dat",
                    "vendor/nested",
                ],
            ),
        )
        .expect("fixture operation");
        let after = repository
            .git(&["status", "--porcelain"])
            .expect("fixture operation");
        assert_eq!(before, after);
        assert_eq!(
            report
                .findings
                .iter()
                .map(|finding| finding.code.as_str())
                .collect::<Vec<_>>(),
            ["repo.dirty"]
        );

        let paths = paths_by_name(&report);
        assert_eq!(paths["renamed-before.txt"].deletions, Some(1));
        assert_eq!(paths["renamed-before.txt"].additions, Some(0));
        assert_eq!(paths["renamed-after.txt"].additions, Some(1));
        assert_eq!(paths["renamed-after.txt"].deletions, Some(0));
        assert_eq!(paths["mode.sh"].additions, Some(0));
        assert_eq!(paths["mode.sh"].deletions, Some(0));
        assert_eq!(paths["binary.dat"].additions, None);
        assert_eq!(paths["binary.dat"].deletions, None);
        assert_eq!(paths["vendor/nested"].additions, None);
        assert_eq!(paths["vendor/nested"].deletions, None);
    }

    #[test]
    fn invalid_plan_keeps_unknown_and_hunk_paths_in_explanation() {
        let repository = GitRepository::new().expect("fixture operation");
        repository
            .write_file("known.txt", b"known\n")
            .expect("fixture operation");
        repository.add_all().expect("fixture operation");
        let base = repository
            .commit_at("base", 1_700_000_000)
            .expect("fixture operation");
        repository
            .write_file("known.txt", b"known changed\n")
            .expect("fixture operation");
        repository.add_all().expect("fixture operation");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("fixture operation");
        let mut invalid = plan(&base, &target, &["known.txt", "missing.txt"]);
        invalid.units[0].hunks.push(Hunk {
            path: String::from("reserved.txt"),
            index: 1,
            fingerprint: String::from("deadbeef"),
            lines: None,
        });

        let report = explain(repository.path(), &invalid).expect("fixture operation");
        let names = report.units[0]
            .paths
            .iter()
            .map(|path| path.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["known.txt", "missing.txt", "reserved.txt"]);
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "coverage.unknown"
                    && finding.path.as_deref() == Some("missing.txt"))
        );
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "hunk.unsupported"
                    && finding.path.as_deref() == Some("reserved.txt"))
        );
        assert_eq!(report.summary.paths, 1);
    }

    #[test]
    fn repository_failures_have_stable_codes_and_exit_status() {
        let error = explain(
            Path::new("/definitely/not/a/repository"),
            &Plan {
                meta: Meta {
                    target: String::from("HEAD"),
                    base: String::from("auto"),
                    timestamps: Timestamps::Preserve,
                    schedule: None,
                },
                policy: Policy::default(),
                units: Vec::new(),
            },
        )
        .expect_err("missing repository must fail");
        assert_eq!(error.code(), "repo.no_repository");
        assert_eq!(error.exit_code(), 5);
    }
}
