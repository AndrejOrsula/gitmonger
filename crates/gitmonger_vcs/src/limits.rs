//! Resource limits of the VCS backend, one definition per bounded surface.
//!
//! Every fixed bound the backend enforces on repository objects, Git
//! subprocesses, gate notes, lock files and churn evidence is defined here
//! once; modules import their limits from this module. [`crate::churn`]
//! re-exports the churn evidence limits at their established paths, and core
//! re-exports the public limits it enforces on the same surfaces.
//! `docs/commands.md` quotes some of these numbers; the test below keeps both
//! in step.

use crate::inspect::TreeDiffBounds;

/// Bytes of one commit object, signature included: commit headers read for
/// metadata and every commit the backend creates.
pub const MAX_COMMIT_OBJECT_BYTES: usize = 16 * 1024 * 1024;
/// [`MAX_COMMIT_OBJECT_BYTES`] as a `u64`, compared with object header sizes.
pub(crate) const MAX_COMMIT_BYTES: u64 = MAX_COMMIT_OBJECT_BYTES as u64;
/// Annotated tags peeled while resolving one revision to a commit.
pub(crate) const MAX_TAG_DEPTH: usize = 64;

/// Bytes of one commit, tag or tree object read by read-only inspection.
pub(crate) const MAX_INSPECT_OBJECT_BYTES: u64 = 16 * 1024 * 1024;
/// First-parent commit subjects sampled for a snapshot's message style.
pub(crate) const MAX_SAMPLED_SUBJECTS: usize = 100;
/// Aggregate bytes of the sampled commit subjects.
pub(crate) const MAX_SAMPLED_SUBJECT_BYTES: usize = 64 * 1024 * 1024;
/// Commits in one range target.
pub(crate) const MAX_RANGE_COMMITS: usize = 10_000;
/// Message bytes of one range source commit.
pub(crate) const MAX_RANGE_MESSAGE_BYTES: usize = 1024 * 1024;
/// Aggregate message and author identity bytes retained for one range.
pub(crate) const MAX_RANGE_MESSAGE_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// Author name and email bytes of one range source commit.
pub(crate) const MAX_RANGE_IDENTITY_BYTES: usize = 1024 * 1024;
/// Commits in the single-parent suffix from a target below `HEAD` to `HEAD`.
pub const MAX_DESCENDANT_COMMITS: usize = 4096;
/// Aggregate object bytes of the descendant suffix inspected above a target.
pub(crate) const MAX_DESCENDANT_OBJECT_BYTES: u64 = 64 * 1024 * 1024;
/// Remote-tracking references, direct or symbolic, one publication check
/// lists under `refs/remotes/`. Each listed reference retains a name and an
/// object id and seeds the publication walk; the bound leaves room for remotes
/// that fetch a branch per pull request or contributor.
pub(crate) const MAX_REMOTE_REFS: usize = 65_536;
/// Distinct commits one publication check records, and commits and parent ids
/// its attribution holds. The check walks from the remote tips and the
/// target's parents together, newest commit first, and stops once every commit
/// a tip reaches is expanded or is an ancestor of the target, so it usually
/// ends near the target's merge bases. A tip that diverged from the target's
/// history long ago makes it read that whole span of history, so the bound
/// matches [`TREE_DIFF_BOUNDS`]' entry visits and core's plan assignment cap.
/// A check that reaches it refuses instead of treating the unexplored history
/// as unpublished.
pub(crate) const MAX_PUBLICATION_COMMITS: usize = 1_000_000;
/// Ancestry steps one revision expression may request, summed across its `~N`
/// and `^N` suffixes. Resolution walks history before any later bound applies,
/// so it shares the publication check's limit on commits read.
pub(crate) const MAX_REVISION_ANCESTRY_STEPS: usize = MAX_PUBLICATION_COMMITS;
/// Maximum number of source/destination pairs scored for edited renames in v1 plans.
pub(crate) const MAX_RENAME_COMPARISONS: usize = 1_000;
/// Base-to-target tree comparison, also reused by replay's leaf collection:
/// bytes of one tree, of all trees and similarity blobs, entries decoded and
/// retained path text.
pub(crate) const TREE_DIFF_BOUNDS: TreeDiffBounds = TreeDiffBounds {
    object_bytes: MAX_INSPECT_OBJECT_BYTES,
    total_bytes: 256 * 1024 * 1024,
    visits: 1_000_000,
    path_bytes: 64 * 1024 * 1024,
};

/// Standard output retained from one Git subprocess.
pub(crate) const MAX_GIT_STDOUT_BYTES: usize = 64 * 1024 * 1024;
/// Standard error retained from one Git subprocess.
pub(crate) const MAX_GIT_STDERR_BYTES: usize = 1024 * 1024;
/// Path records one checkout or restoration scan collects across its Git
/// outputs, and dirty paths it retains.
pub(crate) const MAX_GIT_PATH_RECORDS: usize = 100_000;
/// Bytes of one side of a text diff. The line model's working memory grows with
/// its input, so the limit applies before interning. Verification diffs hunk
/// intermediates, which can hold all of both 16 MiB endpoints, so one side may
/// reach twice the endpoint blob limit.
pub const MAX_TEXT_DIFF_SIDE_BYTES: usize = 32 * 1024 * 1024;

/// Bytes of one serialized gate-cache note read from or written to the notes
/// ref.
pub const MAX_NOTE_BYTES: usize = 8 * 1024 * 1024;
/// Bytes of one gate-notes tree object, the root or a fanout subtree, checked
/// from its header before the notes plumbing loads and indexes it. Git and
/// gix-note move notes into two-hex-digit fanout subtrees as a tree fills, so
/// a tree they maintain holds at most 256 subtrees (about 11 KiB with SHA-256
/// ids) plus a few hundred flat notes before the next fanout level begins.
pub(crate) const MAX_NOTES_TREE_BYTES: u64 = 1024 * 1024;
/// Bytes of gate-notes tree objects one read or write may load in total. A
/// fanout change can load every subtree of one level; 256 of them stay far
/// below this when Git or gix-note maintains them.
pub(crate) const MAX_NOTES_LOADED_TREE_BYTES: u64 = 64 * 1024 * 1024;
/// Bytes of the owner record read from one operation lock file.
pub(crate) const MAX_LOCK_PAYLOAD_BYTES: u64 = 4096;

/// Maximum number of historical first-parent commits inspected.
pub const MAX_HISTORY_COMMITS: usize = 128;
/// Maximum number of net endpoint changed paths retained in evidence.
pub const MAX_CHANGED_PATHS: usize = 1_000;
/// Maximum number of distinct historical co-change pairs retained.
pub const MAX_COCHANGE_PAIRS: usize = 1_000_000;
/// Maximum number of historical path-pair observations retained.
pub const MAX_COCHANGE_OBSERVATIONS: usize = 1_000_000;
/// Maximum bytes of historical commit-id text retained for co-change evidence.
pub const MAX_COCHANGE_OID_TEXT_BYTES: usize = 64 * 1024 * 1024;
/// Maximum bytes of source blobs read for base-side blame.
pub const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum aggregate bytes of historical blobs preflight for base-side blame.
pub const MAX_BLAME_HISTORY_BYTES: usize = 256 * 1024 * 1024;
/// Maximum bytes of one historical tree object examined for churn.
pub const MAX_HISTORY_TREE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum aggregate bytes of distinct historical tree objects examined for churn.
pub const MAX_HISTORY_TREE_TOTAL_BYTES: usize = 256 * 1024 * 1024;
/// Maximum historical tree entries decoded while probing selected paths.
pub const MAX_HISTORY_TREE_VISITS: usize = 1_000_000;
/// Maximum bytes of retained repository-relative path text.
pub const MAX_PATH_TEXT_BYTES: usize = 16 * 1024 * 1024;
/// Base-side origin commits retained for one churn path.
pub(crate) const MAX_ORIGINS_PER_PATH: usize = MAX_HISTORY_COMMITS;

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use super::{
        MAX_COMMIT_OBJECT_BYTES, MAX_GIT_PATH_RECORDS, MAX_GIT_STDERR_BYTES, MAX_GIT_STDOUT_BYTES,
        MAX_REVISION_ANCESTRY_STEPS,
    };
    use crate::process::DRAIN_GRACE;

    #[test]
    fn commands_doc_quotes_the_vcs_limits() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/commands.md");
        let docs = gitmonger_fixtures::docs::prose(&path).expect("docs/commands.md is readable");
        assert_eq!(
            DRAIN_GRACE,
            Duration::from_secs(2),
            "docs/commands.md spells the orphaned-output grace as two seconds"
        );
        let records = gitmonger_fixtures::docs::grouped(MAX_GIT_PATH_RECORDS as u64);
        for quoted in [
            "processes that still hold its output get two seconds to finish".to_owned(),
            format!(
                "A revision may request at most {} ancestry steps,",
                gitmonger_fixtures::docs::grouped(MAX_REVISION_ANCESTRY_STEPS as u64)
            ),
            format!(
                "Each created commit object, signature included, is limited to {} bytes;",
                gitmonger_fixtures::docs::grouped(MAX_COMMIT_OBJECT_BYTES as u64)
            ),
            format!(
                "Their stdout is capped at {} and stderr at {}.",
                gitmonger_fixtures::docs::binary_size(MAX_GIT_STDOUT_BYTES as u64),
                gitmonger_fixtures::docs::binary_size(MAX_GIT_STDERR_BYTES as u64)
            ),
            format!(
                "collects at most {records} path records in total across its Git outputs and \
                 retains at most {records} dirty paths."
            ),
        ] {
            assert!(
                docs.contains(&quoted),
                "docs/commands.md no longer states `{quoted}`"
            );
        }
    }
}
