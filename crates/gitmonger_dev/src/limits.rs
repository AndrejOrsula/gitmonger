//! Resource limits used by development checks.
//!
//! [`crate::links`] re-exports the link-checker limits at their established
//! paths.

/// Largest Markdown file the checker reads.
pub const MAX_MARKDOWN_BYTES: u64 = 1024 * 1024;
/// Most Markdown files one run reads, counting link targets read for anchors.
pub const MAX_MARKDOWN_FILES: usize = 256;
/// Deepest directory level searched below `docs/`.
pub const MAX_DOCS_DEPTH: usize = 8;
