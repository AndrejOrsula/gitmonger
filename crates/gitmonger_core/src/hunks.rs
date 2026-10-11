//! Read-only catalogues of bounded text hunk evidence.
//!
//! The catalogue is deliberately separate from replay.  It keeps the endpoint
//! tree entries and text diff object available to core while exposing only the
//! stable address information needed by plans and command output.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gitmonger_vcs::hunks::{TextHunks, text_hunks};
use gitmonger_vcs::{BackendError, Snapshot, Storage, TreeEntry, VcsBackend, Writer};
use serde::Serialize;
use thiserror::Error;

use crate::check::Finding;
use crate::model::Hunk;

const MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
const MAX_CATALOG_BYTES: usize = 256 * 1024 * 1024;
const MAX_CATALOG_PATHS: usize = 100_000;
const MAX_PLAN_ASSIGNMENTS: usize = 1_000_000;
const MAX_PLAN_PATH_BYTES: usize = 64 * 1024 * 1024;

/// A read-only hunk catalogue for one base/target endpoint pair.
#[derive(Debug)]
pub struct Catalog {
    /// Changed repository paths, ordered by their repository-relative names.
    pub paths: BTreeMap<String, CatalogFile>,
}

/// Endpoint entries and private text evidence for one changed path.
#[derive(Debug)]
pub struct CatalogFile {
    /// The base-tree entry, if the path existed at the base endpoint.
    pub before: Option<TreeEntry>,
    /// The target-tree entry, if the path existed at the target endpoint.
    pub after: Option<TreeEntry>,
    /// Stable, serializable hunk information for this path.
    pub info: HunkPath,
    /// Endpoint text diff retained for replay and further validation.
    pub text: Option<TextHunks>,
}

/// Stable hunk report data for one repository-relative path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct HunkPath {
    /// Repository-relative path.
    pub path: String,
    /// Hunk addresses in one-based diff order.
    pub hunks: Vec<HunkInfo>,
    /// Why this path has no hunk catalogue, when it is unavailable.
    ///
    /// This field intentionally serializes as `null` when there is no reason
    /// to report, so consumers can distinguish an unavailable path from an
    /// omitted field.
    pub unavailable: Option<String>,
}

/// Stable address information for one text hunk.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct HunkInfo {
    /// One-based index within this path's changed hunks.
    pub index: usize,
    /// Eight-character lowercase fingerprint of the rendered hunk body.
    pub fingerprint: String,
    /// Unified-diff header without changing its source bytes.
    pub header: String,
    /// Zero-based, half-open base-side line span.
    pub before_start: usize,
    /// Exclusive end of the base-side line span.
    pub before_end: usize,
    /// Zero-based, half-open target-side line span.
    pub after_start: usize,
    /// Exclusive end of the target-side line span.
    pub after_end: usize,
    /// Enclosing symbol, when a reliable extractor supplies one.
    pub symbol: Option<String>,
}

/// Human- and machine-readable output of the `hunks` command.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct HunksReport {
    /// Findings accumulated while producing the report.
    pub findings: Vec<Finding>,
    /// Resolved target commit id or canonical `base..head` range.
    pub target: String,
    /// Resolved base commit id.
    pub base: String,
    /// Per-path hunk information in deterministic path order.
    pub paths: Vec<HunkPath>,
}

/// Failure to resolve a plan hunk address against a catalogue.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ResolutionError {
    /// The path or address form cannot be represented by the hunk catalogue.
    #[error("hunk reference for `{path}` is unsupported: {message}")]
    Unsupported {
        /// Repository-relative path in the reference.
        path: String,
        /// Human-readable reason for refusing the address.
        message: String,
    },
    /// An indexed address no longer identifies the fingerprint it names.
    #[error("hunk reference for `{path}` is stale: {message}")]
    Stale {
        /// Repository-relative path in the reference.
        path: String,
        /// Human-readable mismatch detail.
        message: String,
    },
}

impl ResolutionError {
    /// Return the stable check finding code for this resolution failure.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unsupported { .. } => "hunk.unsupported",
            Self::Stale { .. } => "hunk.stale",
        }
    }
}

impl Catalog {
    /// Read a catalogue from the changed entries in a resolved snapshot.
    ///
    /// Any unchanged-mode regular text file receives hunk content. Every
    /// other changed path remains visible in [`Catalog::paths`] with an
    /// explicit `unavailable` reason.
    ///
    /// # Errors
    ///
    /// Returns the backend error when an eligible endpoint blob cannot be
    /// read.  A binary or otherwise unrepresentable eligible blob is retained
    /// as an unavailable path instead of being silently treated as text.
    pub fn read<B: VcsBackend>(backend: &B, snapshot: &Snapshot) -> Result<Self, BackendError> {
        Self::read_with_budget(backend, snapshot, MAX_CATALOG_BYTES)
    }

    /// Read endpoint metadata for every changed path and text hunks only for
    /// paths referenced by hunk assignments in `plan`.
    ///
    /// Whole-path assignments do not require hunk text, so large unrelated
    /// blobs do not consume the catalogue budget. Hunk addresses for paths
    /// absent from the snapshot remain unresolved by the ordinary checker.
    ///
    /// # Errors
    ///
    /// Returns a resource error when plan assignments exceed the existing
    /// assignment bounds, or the backend error when a selected endpoint blob
    /// cannot be read.
    pub fn read_for_plan<B: VcsBackend>(
        backend: &B,
        snapshot: &Snapshot,
        plan: &crate::Plan,
    ) -> Result<Self, BackendError> {
        let selected = selected_hunk_paths(plan)?;
        Self::read_selected_with_budget(backend, snapshot, MAX_CATALOG_BYTES, Some(&selected))
    }

    fn read_with_budget<B: VcsBackend>(
        backend: &B,
        snapshot: &Snapshot,
        remaining_bytes: usize,
    ) -> Result<Self, BackendError> {
        Self::read_selected_with_budget(backend, snapshot, remaining_bytes, None)
    }

    fn read_selected_with_budget<B: VcsBackend>(
        backend: &B,
        snapshot: &Snapshot,
        mut remaining_bytes: usize,
        selected: Option<&BTreeSet<&str>>,
    ) -> Result<Self, BackendError> {
        if snapshot.changes.len() > MAX_CATALOG_PATHS {
            return Err(BackendError::new(
                "hunk.resources",
                "hunk catalogue exceeds 100,000 paths",
            ));
        }
        let mut paths = BTreeMap::new();
        for change in &snapshot.changes {
            let path = change.path.clone();
            let before = change.before.clone();
            let after = change.after.clone();
            let (info, text): (Vec<HunkInfo>, Result<TextHunks, String>) =
                if selected.is_some_and(|selected| !selected.contains(path.as_str())) {
                    (
                        Vec::new(),
                        Err("hunk text was not requested by this plan".to_owned()),
                    )
                } else {
                    read_path(
                        backend,
                        &path,
                        before.as_ref(),
                        after.as_ref(),
                        &mut remaining_bytes,
                    )?
                };
            paths.insert(
                path.clone(),
                CatalogFile {
                    before,
                    after,
                    info: HunkPath {
                        path,
                        hunks: info,
                        unavailable: text.as_ref().err().cloned(),
                    },
                    text: text.ok(),
                },
            );
        }
        Ok(Self { paths })
    }

    /// Resolve an indexed or target-side line-range hunk reference.
    ///
    /// Indexed references require an exact one-based index and fingerprint.
    /// Line ranges are one-based and inclusive, and must be wholly contained
    /// in exactly one nonempty target-side hunk span.  A deletion-only hunk has
    /// no target-side lines and therefore cannot be addressed by line sugar.
    ///
    /// # Errors
    ///
    /// Returns [`ResolutionError::Unsupported`] for unavailable paths,
    /// malformed or unrepresentable line ranges, and deletion-only ranges.
    /// Returns [`ResolutionError::Stale`] when an indexed reference does not
    /// match the current hunk at its named index.
    pub fn resolve(&self, reference: &Hunk) -> Result<usize, ResolutionError> {
        let path = &reference.path;
        let file = self
            .paths
            .get(path)
            .ok_or_else(|| unsupported(path, "path is absent from the endpoint hunk catalogue"))?;
        if let Some(reason) = &file.info.unavailable {
            return Err(unsupported(path, reason));
        }
        let text = file
            .text
            .as_ref()
            .ok_or_else(|| unsupported(path, "path has no text hunk representation"))?;

        if let Some(lines) = &reference.lines {
            if reference.index != 0 || !reference.fingerprint.is_empty() {
                return Err(unsupported(
                    path,
                    "line range cannot also carry an index or fingerprint",
                ));
            }
            let (start, end) = parse_line_range(lines).ok_or_else(|| {
                unsupported(path, "line range must contain positive ordered integers")
            })?;
            let mut matched = None;
            for record in &text.records {
                if record.after_start < record.after_end
                    && start >= record.after_start
                    && end <= record.after_end
                {
                    if matched.is_some() {
                        return Err(unsupported(
                            path,
                            "line range is contained by more than one hunk",
                        ));
                    }
                    matched = Some(record.index);
                }
            }
            return matched.ok_or_else(|| {
                unsupported(path, "line range is outside a nonempty target-side hunk")
            });
        }

        if reference.index == 0 {
            return Err(unsupported(path, "hunk index is zero without a line range"));
        }
        let Some(record) = text
            .records
            .iter()
            .find(|record| record.index == reference.index)
        else {
            return Err(stale(
                path,
                format!("hunk index {} is not present", reference.index),
            ));
        };
        if record.fingerprint != reference.fingerprint {
            return Err(stale(
                path,
                format!(
                    "hunk index {} fingerprint is {}, expected {}",
                    reference.index, record.fingerprint, reference.fingerprint
                ),
            ));
        }
        Ok(record.index)
    }
}

/// Produce the read-only `hunks <target>` report.
///
/// The writer uses an in-memory object overlay and only invokes inspection and
/// blob reads.  No refs, objects, index entries, or working-copy files are
/// written.
///
/// # Errors
///
/// Returns [`BackendError`] when the repository or target cannot be inspected.
pub fn hunks(repository: &Path, target: &str) -> Result<HunksReport, BackendError> {
    let backend = Writer::open(repository, Storage::Memory)?;
    let snapshot = backend.inspect(target, "auto")?;
    let catalog = Catalog::read(&backend, &snapshot)?;
    let paths = catalog
        .paths
        .values()
        .map(|file| file.info.clone())
        .collect();
    Ok(HunksReport {
        findings: Vec::new(),
        target: snapshot.plan_target(),
        base: snapshot.base,
        paths,
    })
}

fn read_path<B: VcsBackend>(
    backend: &B,
    path: &str,
    before: Option<&TreeEntry>,
    after: Option<&TreeEntry>,
    remaining_bytes: &mut usize,
) -> Result<(Vec<HunkInfo>, Result<TextHunks, String>), BackendError> {
    let unavailable = |message: &str| Ok((Vec::new(), Err(message.to_owned())));
    let (Some(before), Some(after)) = (before, after) else {
        return unavailable("structural path transition has no hunk catalogue");
    };
    if before.mode != after.mode {
        return unavailable("file mode changed between endpoints");
    }
    if !is_regular_mode(before.mode) || !is_regular_mode(after.mode) {
        return unavailable("path is not a regular file");
    }

    let before_bytes = read_endpoint(backend, &before.oid, remaining_bytes)?;
    let after_bytes = read_endpoint(backend, &after.oid, remaining_bytes)?;
    let before_symbols = symbols(path, &before_bytes);
    let after_symbols = symbols(path, &after_bytes);
    let text = match text_hunks(before_bytes, after_bytes) {
        Ok(text) => text,
        Err(error) => return unavailable(&error.to_string()),
    };
    let mut info = Vec::new();
    info.try_reserve(text.records.len())
        .map_err(|error| BackendError::new("hunk.resources", error.to_string()))?;
    for record in &text.records {
        info.push(HunkInfo {
            index: record.index,
            fingerprint: record.fingerprint.clone(),
            header: record.header.clone(),
            before_start: record.before_start,
            before_end: record.before_end,
            after_start: record.after_start,
            after_end: record.after_end,
            symbol: if record.after_start < record.after_end {
                enclosing(&after_symbols, record.after_start, record.after_end)
            } else {
                enclosing(&before_symbols, record.before_start, record.before_end)
            },
        });
    }
    Ok((info, Ok(text)))
}

fn read_endpoint<B: VcsBackend>(
    backend: &B,
    oid: &str,
    remaining: &mut usize,
) -> Result<Vec<u8>, BackendError> {
    let bytes = backend.read_blob_bounded(oid, MAX_BLOB_BYTES.min(*remaining))?;
    *remaining = remaining.checked_sub(bytes.len()).ok_or_else(|| {
        BackendError::new(
            "hunk.resources",
            "hunk catalogue endpoint bytes exceed budget",
        )
    })?;
    Ok(bytes)
}

fn symbols(path: &str, bytes: &[u8]) -> Vec<gitmonger_lang::Symbol> {
    gitmonger_lang::extract_deps(path, bytes)
        .ok()
        .filter(|extraction| extraction.diagnostics.is_empty())
        .map_or_else(Vec::new, |extraction| extraction.symbols)
}

fn enclosing(symbols: &[gitmonger_lang::Symbol], start: usize, end: usize) -> Option<String> {
    let mut candidates = symbols
        .iter()
        .filter(|symbol| symbol.start_line <= start && end <= symbol.end_line);
    let selected = candidates
        .clone()
        .min_by_key(|symbol| symbol.end_line.saturating_sub(symbol.start_line))?;
    let span = selected.end_line.saturating_sub(selected.start_line);
    if candidates.any(|symbol| {
        symbol.end_line.saturating_sub(symbol.start_line) == span && symbol.name != selected.name
    }) {
        return None;
    }
    Some(selected.name.clone())
}

fn selected_hunk_paths(plan: &crate::Plan) -> Result<BTreeSet<&str>, BackendError> {
    let mut assignments = 0usize;
    let mut path_bytes = 0usize;
    let mut selected = BTreeSet::new();
    for unit in &plan.units {
        for path in &unit.paths {
            account_plan_assignment(&mut assignments, &mut path_bytes, path.len())?;
        }
        for hunk in &unit.hunks {
            account_plan_assignment(&mut assignments, &mut path_bytes, hunk.path.len())?;
            selected.insert(hunk.path.as_str());
        }
    }
    Ok(selected)
}

fn account_plan_assignment(
    assignments: &mut usize,
    path_bytes: &mut usize,
    path_len: usize,
) -> Result<(), BackendError> {
    *assignments = assignments
        .checked_add(1)
        .ok_or_else(|| BackendError::new("plan.resources", "plan assignment count overflow"))?;
    *path_bytes = path_bytes
        .checked_add(path_len)
        .ok_or_else(|| BackendError::new("plan.resources", "plan assignment path text overflow"))?;
    if *assignments > MAX_PLAN_ASSIGNMENTS || *path_bytes > MAX_PLAN_PATH_BYTES {
        return Err(BackendError::new(
            "plan.resources",
            "plan exceeds one million assignments or 64 MiB of assignment path text",
        ));
    }
    Ok(())
}

fn is_regular_mode(mode: u32) -> bool {
    matches!(mode, 0o100_644 | 0o100_755)
}

fn parse_line_range(value: &str) -> Option<(usize, usize)> {
    let (start, end) = value.split_once('-')?;
    if start.is_empty()
        || end.is_empty()
        || !start.bytes().all(|byte| byte.is_ascii_digit())
        || !end.bytes().all(|byte| byte.is_ascii_digit())
        || start.as_bytes().first() == Some(&b'0')
        || end.as_bytes().first() == Some(&b'0')
    {
        return None;
    }
    let start = start.parse::<usize>().ok()?;
    let end = end.parse::<usize>().ok()?;
    if start > end {
        return None;
    }
    Some((start.checked_sub(1)?, end))
}

fn unsupported(path: &str, message: impl Into<String>) -> ResolutionError {
    ResolutionError::Unsupported {
        path: path.to_owned(),
        message: message.into(),
    }
}

fn stale(path: &str, message: impl Into<String>) -> ResolutionError {
    ResolutionError::Stale {
        path: path.to_owned(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use gitmonger_fixtures::{GitRepository, rust_crate_fixture};

    fn indexed(path: &str, index: usize, fingerprint: &str) -> Hunk {
        Hunk {
            path: path.to_owned(),
            index,
            fingerprint: fingerprint.to_owned(),
            lines: None,
        }
    }

    fn read_rust_catalog() -> (gitmonger_fixtures::RustCrateFixture, Catalog) {
        let fixture = rust_crate_fixture().expect("rust fixture");
        let backend = Writer::open(fixture.fixture().path(), Storage::Memory).expect("backend");
        let snapshot = backend
            .inspect(fixture.fixture().target_oid(), fixture.fixture().base_oid())
            .expect("snapshot");
        let catalog = Catalog::read(&backend, &snapshot).expect("catalog");
        (fixture, catalog)
    }

    #[test]
    fn catalogue_charges_both_endpoints_against_shared_budget() {
        let fixture = rust_crate_fixture().expect("fixture");
        let backend = Writer::open(fixture.fixture().path(), Storage::Memory).expect("backend");
        let snapshot = backend
            .inspect(fixture.fixture().target_oid(), "auto")
            .expect("snapshot");
        let mut bytes = 0;
        for change in &snapshot.changes {
            if !matches!((&change.before, &change.after), (Some(before), Some(after)) if before.mode == after.mode && is_regular_mode(before.mode))
            {
                continue;
            }
            for entry in [&change.before, &change.after].into_iter().flatten() {
                bytes += backend.read_blob(&entry.oid).expect("endpoint").len();
            }
        }
        assert!(bytes > 0);
        Catalog::read_with_budget(&backend, &snapshot, bytes).expect("exact budget");
        let error = Catalog::read_with_budget(&backend, &snapshot, bytes - 1).expect_err("budget");
        assert_eq!(error.code(), "repo.resources");
    }

    #[test]
    fn rust_fixture_reports_four_lib_hunks_and_explicit_unavailable_paths() {
        let (_fixture, catalog) = read_rust_catalog();
        let lib = catalog.paths.get("src/lib.rs").expect("lib path");
        assert_eq!(lib.info.hunks.len(), 4);
        assert!(lib.info.unavailable.is_none());
        assert_eq!(
            lib.info
                .hunks
                .last()
                .and_then(|hunk| hunk.symbol.as_deref()),
            Some("value")
        );
        assert!(
            catalog
                .paths
                .get("src/alpha.rs")
                .expect("alpha path")
                .info
                .unavailable
                .is_some()
        );
    }

    #[test]
    fn indexed_resolution_requires_exact_fingerprint() {
        let (_fixture, catalog) = read_rust_catalog();
        let lib = catalog.paths.get("src/lib.rs").expect("lib path");
        let first = &lib.info.hunks[0];
        assert_eq!(
            catalog.resolve(&indexed("src/lib.rs", first.index, &first.fingerprint)),
            Ok(first.index)
        );
        let stale = catalog.resolve(&indexed("src/lib.rs", first.index, "deadbeef"));
        assert_eq!(stale.expect_err("stale fingerprint").code(), "hunk.stale");
    }

    #[test]
    fn line_ranges_are_inclusive_and_bounded_to_one_new_side_hunk() {
        let (_fixture, catalog) = read_rust_catalog();
        let lib = catalog.paths.get("src/lib.rs").expect("lib path");
        let record = lib
            .text
            .as_ref()
            .expect("text")
            .records
            .iter()
            .find(|record| record.after_start < record.after_end)
            .expect("nonempty target hunk");
        let lines = format!("{}-{}", record.after_start + 1, record.after_end);
        let reference = Hunk {
            path: "src/lib.rs".to_owned(),
            index: 0,
            fingerprint: String::new(),
            lines: Some(lines),
        };
        assert_eq!(catalog.resolve(&reference), Ok(record.index));

        let out_of_bounds = Hunk {
            lines: Some(format!("{}-{}", record.after_end + 1, record.after_end + 2)),
            ..reference
        };
        let error = catalog.resolve(&out_of_bounds).expect_err("range bounds");
        assert_eq!(error.code(), "hunk.unsupported");
    }

    #[test]
    fn binary_spine_file_is_unavailable_without_hunk_content() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("lib.rs", b"fn before() {}\n")
            .expect("base file");
        repository.add_all().expect("base add");
        let base = repository
            .commit_at("base", 1_700_000_000)
            .expect("base commit");
        repository
            .write_file("lib.rs", b"fn before() {}\nfn binary() {\0}\n")
            .expect("target file");
        repository.add_all().expect("target add");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("target commit");
        let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
        let snapshot = backend.inspect(&target, &base).expect("snapshot");
        let catalog = Catalog::read(&backend, &snapshot).expect("catalog");
        let lib = catalog.paths.get("lib.rs").expect("lib path");
        assert!(lib.text.is_none());
        assert_eq!(lib.info.hunks, [] as [HunkInfo; 0]);
        assert!(
            lib.info
                .unavailable
                .as_deref()
                .is_some_and(|reason| reason.contains("NUL"))
        );
    }

    #[test]
    fn report_is_read_only_and_serializes_nullable_fields() {
        let fixture = rust_crate_fixture().expect("rust fixture");
        let before = fixture
            .fixture()
            .repository()
            .git(&["status", "--porcelain"])
            .expect("status before");
        let head = fixture
            .fixture()
            .repository()
            .head_oid()
            .expect("head before");
        let report =
            hunks(fixture.fixture().path(), fixture.fixture().target_oid()).expect("hunks report");
        let after = fixture
            .fixture()
            .repository()
            .git(&["status", "--porcelain"])
            .expect("status after");
        assert_eq!(before, after);
        assert_eq!(
            head,
            fixture
                .fixture()
                .repository()
                .head_oid()
                .expect("head after")
        );
        let value = serde_json::to_value(report).expect("report JSON");
        assert_eq!(value["findings"], serde_json::json!([]));
        let lib = value["paths"]
            .as_array()
            .expect("paths")
            .iter()
            .find(|path| path["path"] == "src/lib.rs")
            .expect("lib report path");
        assert!(lib["unavailable"].is_null());
        assert_eq!(lib["hunks"][0]["symbol"], "alpha");

        let _ = fs::metadata(fixture.fixture().path()).expect("fixture remains");
    }

    #[test]
    fn pure_deletion_cannot_use_line_sugar() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("lib.rs", b"first\nremoved\n")
            .expect("base file");
        repository.add_all().expect("base add");
        let base = repository
            .commit_at("base", 1_700_000_000)
            .expect("base commit");
        repository
            .write_file("lib.rs", b"first\n")
            .expect("target file");
        repository.add_all().expect("target add");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("target commit");
        let backend = Writer::open(repository.path(), Storage::Memory).expect("backend");
        let snapshot = backend.inspect(&target, &base).expect("snapshot");
        let catalog = Catalog::read(&backend, &snapshot).expect("catalog");
        let reference = Hunk {
            path: "lib.rs".to_owned(),
            index: 0,
            fingerprint: String::new(),
            lines: Some("2-2".to_owned()),
        };
        let error = catalog.resolve(&reference).expect_err("deletion range");
        assert_eq!(error.code(), "hunk.unsupported");
    }
}
