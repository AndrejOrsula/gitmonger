//! Resource limits of language-aware extraction, one definition per bounded
//! surface.
//!
//! Every fixed bound the extractors enforce on source blobs, syntax trees and
//! emitted items is defined here once; the language modules import their
//! limits from this module.

/// Maximum source blob size accepted by the extractor.
pub(crate) const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of nodes in one source blob's syntax tree.
///
/// Every traversal checks it on its own. The syntax-error pass in
/// `extract_with_tree_sitter` rejects a larger tree before any extractor runs;
/// each extractor then makes a fixed number of passes over the same tree (one,
/// or two for Python, whose first pass collects import aliases), so the total
/// work per blob stays a small constant multiple of this bound rather than one
/// shared budget that would shrink the accepted tree size.
pub(crate) const MAX_NODES: usize = 1_000_000;
/// Children of one syntax node walked by the C, Go and TypeScript extractors.
pub(crate) const MAX_CHILDREN_PER_NODE: u32 = 1024;
/// Maximum number of references or symbols emitted for one source blob.
pub(crate) const MAX_OUTPUT_ITEMS: usize = 100_000;
/// Maximum text retained for one module reference, symbol, or diagnostic.
pub(crate) const MAX_ITEM_TEXT_BYTES: usize = 16 * 1024;
/// Conservative bound on repeated module and symbol text retained per blob.
pub(crate) const MAX_OUTPUT_TEXT_BYTES: usize = 64 * 1024 * 1024;
/// Pending use-tree tasks of the Rust extractor for one blob.
pub(crate) const MAX_USE_TASKS: usize = 100_000;
