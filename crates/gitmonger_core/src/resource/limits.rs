//! Resource limits of the core library, one definition per bounded surface.
//!
//! Every fixed bound core enforces on plans, replay, saved plan records,
//! verification, checks and analysis is defined here once, or re-exported from
//! [`gitmonger_vcs::limits`] where core enforces the backend's bound on the
//! same surface. The private `resource` module hosts this module, which the
//! crate root re-exports; modules import their limits from here, and
//! [`gate::cache`](crate::gate::cache) and
//! [`gate::process`](crate::gate::process) re-export their public limits at
//! their established paths. `docs/commands.md` quotes some of these numbers;
//! the test below keeps both in step.

use std::time::Duration;

pub use gitmonger_vcs::limits::{MAX_COMMIT_OBJECT_BYTES, MAX_DESCENDANT_COMMITS, MAX_NOTE_BYTES};

/// Units in one plan; each becomes one split commit.
pub const MAX_SPLIT_COMMITS: usize = 100_000;
/// Path and hunk assignments in one plan.
pub const MAX_PLAN_ASSIGNMENTS: usize = 1_000_000;
/// Bytes of assignment path text in one plan.
pub const MAX_PLAN_PATH_BYTES: usize = 64 * 1024 * 1024;
/// Bytes of one timestamp schedule file, checked before parsing.
pub(crate) const MAX_SCHEDULE_FILE_BYTES: usize = MAX_COMMIT_OBJECT_BYTES;

/// Commits walked through one saved plan chain, and refs read under one
/// `refs/gitmonger/` prefix.
pub(crate) const MAX_PROVENANCE_COMMITS: usize = 4096;
/// Bytes of one stored `plan.toml` plan record, written by apply and read
/// by undo, backups and verify.
pub(crate) const MAX_PROVENANCE_PLAN_BYTES: usize = 64 * 1024 * 1024;
/// Bytes of one plan-record tree read by undo and backups.
pub(crate) const MAX_PROVENANCE_TREE_BYTES: usize = 16 * 1024 * 1024;
/// Message bytes of one descendant commit above a target.
pub(crate) const MAX_DESCENDANT_MESSAGE_BYTES: usize = 1024 * 1024;
/// Aggregate message bytes of the descendant suffix above a target.
pub(crate) const MAX_DESCENDANT_MESSAGE_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// Bytes of each author and committer name and email of a replayed descendant.
pub(crate) const MAX_DESCENDANT_IDENTITY_BYTES: usize = 1024 * 1024;
/// Aggregate commit text, identities and headers retained by one verification.
pub(crate) const MAX_RETAINED_COMMIT_BYTES: usize = 64 * 1024 * 1024;

/// Distinct inherited co-author trailers of one range.
pub(crate) const MAX_RANGE_TRAILERS: usize = 1024;
/// Bytes of one inherited range trailer line.
pub(crate) const MAX_RANGE_TRAILER_BYTES: usize = 16 * 1024;
/// Aggregate bytes of unit messages expanded with inherited range trailers.
pub(crate) const MAX_RANGE_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Commits one verification walks: every split unit plus the descendant suffix.
pub(crate) const MAX_OUTPUT_COMMITS: usize = MAX_SPLIT_COMMITS + MAX_DESCENDANT_COMMITS;
/// Uncompressed bytes of one foreign tree object read by verify.
pub(crate) const MAX_TREE_OBJECT_BYTES: usize = 16 * 1024 * 1024;
/// Tree entries visited while comparing one pair of foreign trees.
pub(crate) const MAX_TREE_ENTRY_VISITS: usize = 1_000_000;
/// Estimated bytes for retained evidence or one comparison's temporary tree
/// evidence; the combined peak is checked before materialization.
pub(crate) const MAX_TREE_EVIDENCE_BYTES: usize = 256 * 1024 * 1024;
/// Bytes of one endpoint blob read for a repeated-text proof.
pub(crate) const MAX_REPEATED_TEXT_BLOB_BYTES: usize = 16 * 1024 * 1024;
// A hunk intermediate can hold both endpoints, and verification diffs it.
const _: () =
    assert!(2 * MAX_REPEATED_TEXT_BLOB_BYTES <= gitmonger_vcs::limits::MAX_TEXT_DIFF_SIDE_BYTES);
/// Candidate reconstructions one repeated-text proof keeps.
pub(crate) const MAX_REPEATED_TEXT_CANDIDATES: usize = 4096;
/// Estimated bytes one repeated-text proof retains.
pub(crate) const MAX_REPEATED_TEXT_PROOF_BYTES: usize = 256 * 1024 * 1024;

/// Bytes of one endpoint blob read into the hunk catalogue.
pub(crate) const MAX_HUNK_BLOB_BYTES: usize = 16 * 1024 * 1024;
/// Aggregate endpoint blob bytes read into one hunk catalogue.
pub(crate) const MAX_CATALOG_BYTES: usize = 256 * 1024 * 1024;
/// Changed paths in one hunk catalogue.
pub(crate) const MAX_CATALOG_PATHS: usize = 100_000;
/// Bytes of one endpoint blob read for `explain` line statistics.
pub(crate) const MAX_EXPLAIN_BLOB_BYTES: usize = 16 * 1024 * 1024;

/// Nodes of one unit-ordering graph.
pub(crate) const MAX_ORDER_GRAPH_NODES: usize = 100_000;
/// Edges of one unit-ordering graph, including the unit edges derived from
/// path dependencies.
pub(crate) const MAX_ORDER_GRAPH_EDGES: usize = 1_000_000;
/// Bytes of consumer and prerequisite path text retained with unit edges.
pub(crate) const MAX_ORDER_EDGE_PATH_BYTES: usize = 64 * 1024 * 1024;
/// Changed paths analysed for dependencies, resolution findings, and tree
/// entries visited per endpoint tree.
pub(crate) const MAX_ORDER_PATHS: usize = 100_000;
/// Directory levels walked per endpoint tree in dependency analysis.
pub(crate) const MAX_ORDER_TREE_DEPTH: usize = 256;
/// Bytes of one endpoint path in dependency analysis.
pub(crate) const MAX_ORDER_PATH_BYTES: usize = 16 * 1024;
/// Aggregate source bytes read for one dependency analysis.
pub(crate) const MAX_ORDER_SOURCE_BYTES: usize = 256 * 1024 * 1024;
/// Bytes of one source blob read for dependency analysis.
pub(crate) const MAX_ORDER_BLOB_BYTES: usize = 16 * 1024 * 1024;
/// Path dependencies extracted by one dependency analysis.
pub(crate) const MAX_ORDER_DEPENDENCIES: usize = 1_000_000;
/// Bytes of path text retained with extracted path dependencies.
pub(crate) const MAX_ORDER_DEPENDENCY_PATH_BYTES: usize = 64 * 1024 * 1024;
/// Go module manifests read by one dependency analysis.
pub(crate) const MAX_GO_MODULES: usize = 1000;
/// Bytes of one Go module manifest.
pub(crate) const MAX_GO_MODULE_BYTES: usize = 1024 * 1024;

/// Maximum bytes retained from either check command's output stream.
///
/// Excess bytes are drained and discarded, and the corresponding truncation
/// flag in [`ProcessResult`](crate::gate::process::ProcessResult) is set.
/// Keeping the bound per stream prevents a compiler diagnostic or a
/// misbehaving command from growing memory without limit while both pipes are
/// drained concurrently.
pub const MAX_CAPTURE_BYTES: usize = 1024 * 1024;
/// Maximum length of the `rustc -vV` release, commit-hash and host values in a
/// [`HostFingerprint`](crate::gate::cache::HostFingerprint).
pub const MAX_FINGERPRINT_FIELD_BYTES: usize = 256;
/// Time limit for the `rustc -vV` probe used to record check cache host settings.
pub(crate) const RUSTC_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bytes retained from each output stream of the `rustc -vV` probe.
pub(crate) const MAX_RUSTC_PROBE_OUTPUT_BYTES: usize = 4 * 1024;
/// Bytes of one Cargo configuration file read for check cache host settings.
pub(crate) const MAX_CARGO_CONFIG_BYTES: u64 = 1024 * 1024;
/// `.cargo` directories searched for configuration files for check cache host
/// fingerprint: the working copy, its ancestors and `CARGO_HOME`.
pub(crate) const MAX_CARGO_CONFIG_DIRECTORIES: usize = 256;
/// Aggregate bytes of the names and values of the environment variables the
/// check cache host record digests: every `CARGO_*`, `RUSTC*` and `RUSTDOC*`
/// variable, `RUSTFLAGS`, `CARGO`, `RUSTUP_TOOLCHAIN`, `LD_PRELOAD` and the C
/// toolchain variables. Above it the session reads and writes no notes.
pub(crate) const MAX_BUILD_ENV_BYTES: usize = 1024 * 1024;
/// Evidence entries in one check cache note.
pub(crate) const MAX_GATE_EVIDENCE_ENTRIES: usize = 100_000;
/// Source paths in one check cache evidence entry.
pub(crate) const MAX_GATE_SOURCES_PER_EVIDENCE: usize = 100_000;
/// Source paths across all evidence in one check cache note.
pub(crate) const MAX_GATE_TOTAL_SOURCES: usize = 100_000;

/// Bytes of one Cargo dep-info file read by the Rust check.
pub(crate) const MAX_DEP_INFO_BYTES: usize = 8 * 1024 * 1024;
/// [`MAX_DEP_INFO_BYTES`] as a `u64`, for bounded file reads.
pub(crate) const MAX_DEP_INFO_BYTES_U64: u64 = MAX_DEP_INFO_BYTES as u64;
/// Aggregate dep-info bytes read by one Rust check scan.
pub(crate) const MAX_TOTAL_DEP_INFO_BYTES: usize = 128 * 1024 * 1024;
/// Filesystem entries visited by one Rust dep-info scan.
pub(crate) const MAX_DEP_INFO_SCAN_ENTRIES: usize = 100_000;
/// Dep-info files read by one Rust scan.
pub(crate) const MAX_DEP_INFO_FILES: usize = 16_384;
/// Source paths found by the Rust check, per dep-info file and in total.
pub(crate) const MAX_RUST_SOURCE_PATHS: usize = 100_000;
/// Paths checked for missing-source coverage by the Rust check.
pub(crate) const MAX_RUST_NEGATIVE_PATHS: usize = 100_000;
/// Ancestor directories searched for a path's Cargo manifest.
pub(crate) const MAX_CARGO_MANIFEST_DEPTH: usize = 256;
/// Distinct Cargo target source roots read from Cargo metadata.
pub(crate) const MAX_CARGO_TARGET_ROOTS: usize = 100_000;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gitmonger_fixtures::docs::{binary_size, grouped, prose};

    use super::{
        MAX_BUILD_ENV_BYTES, MAX_CARGO_CONFIG_BYTES, MAX_PROVENANCE_COMMITS,
        MAX_RUSTC_PROBE_OUTPUT_BYTES, MAX_SCHEDULE_FILE_BYTES, RUSTC_PROBE_TIMEOUT,
    };

    #[test]
    fn commands_doc_quotes_the_core_limits() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/commands.md");
        let docs = prose(&path).expect("docs/commands.md is readable");
        assert_eq!(
            RUSTC_PROBE_TIMEOUT.subsec_nanos(),
            0,
            "the docs quote whole seconds"
        );
        for quoted in [
            format!(
                "Schedules over {} bytes fail with `plan.schedule` before parsing.",
                grouped(MAX_SCHEDULE_FILE_BYTES as u64)
            ),
            format!(
                "{}-second limit, {} per output stream)",
                RUSTC_PROBE_TIMEOUT.as_secs(),
                binary_size(MAX_RUSTC_PROBE_OUTPUT_BYTES as u64)
            ),
            format!(
                "present config file that is unreadable, over {} or unparsable",
                binary_size(MAX_CARGO_CONFIG_BYTES)
            ),
            format!(
                "If the combined size of selected variable names and values exceeds {}, caching is disabled too.",
                binary_size(MAX_BUILD_ENV_BYTES as u64)
            ),
            format!(
                "At most {} administrative refs per prefix are read, including symbolic refs.",
                grouped(MAX_PROVENANCE_COMMITS as u64)
            ),
            format!(
                "At {} refs for any prefix, apply refuses new slots;",
                grouped(MAX_PROVENANCE_COMMITS as u64)
            ),
        ] {
            assert!(
                docs.contains(&quoted),
                "docs/commands.md no longer states `{quoted}`"
            );
        }
    }
}
