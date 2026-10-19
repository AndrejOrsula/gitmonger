//! Resource limits of the importers and subprocesses, one definition per bounded
//! surface.
//!
//! Every fixed bound this crate enforces on importer input, `jj` commands,
//! forge and jj output is defined here once;
//! modules import their limits from this module. Plans the importers and
//! planners produce are also held to core's plan bounds in
//! [`gitmonger_core::limits`], which this crate uses directly. The facade
//! re-exports the importer input limits for frontends that read those files.
//! `docs/commands.md` and `docs/automation.md` quote some of these numbers; the
//! tests below keep both in step.

use std::time::Duration;

/// Bytes of one interactive-rebase todo file.
pub const MAX_TODO_BYTES: usize = 8 * 1024 * 1024;
/// Lines of one interactive-rebase todo file.
pub(crate) const MAX_TODO_LINES: usize = 10_000;
/// Changed paths collected from the source commits of one todo.
pub(crate) const MAX_TODO_SOURCE_PATHS: usize = 1_000_000;
/// Bytes of path text collected from the source commits of one todo.
pub(crate) const MAX_TODO_SOURCE_PATH_BYTES: usize = 64 * 1024 * 1024;
/// Bytes of the unit messages projected from one todo.
pub(crate) const MAX_PROJECTED_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// Bytes of each hc JSON input: the rewrite and its log evidence.
pub const MAX_HC_INPUT_BYTES: usize = 8 * 1024 * 1024;

/// Atoms the dependency planner groups.
pub(crate) const MAX_DEP_ATOMS: usize = 100_000;
/// Bytes of one forge option: the remote, base branch or branch prefix.
pub(crate) const MAX_FORGE_OPTION_BYTES: usize = 16 * 1024;
/// Bytes of rendered forge output.
pub(crate) const MAX_FORGE_OUTPUT_BYTES: usize = 128 * 1024 * 1024;
/// Wall-clock limit of one `jj` command.
pub(crate) const JJ_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Bytes of one generated jj script.
pub(crate) const MAX_JJ_SCRIPT_BYTES: usize = 8 * 1024 * 1024;
/// Bytes of one message or path written into a jj script.
pub(crate) const MAX_JJ_FIELD_BYTES: usize = 1024 * 1024;

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use std::path::Path;

    use gitmonger_fixtures::docs;

    use super::MAX_HC_INPUT_BYTES;

    #[test]
    fn commands_doc_quotes_the_hc_import_limit() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs")
            .join("commands.md");
        let content = docs::prose(&path).expect("commands documentation is readable");
        let expected = format!(
            "Inputs are limited to {};",
            docs::binary_size(MAX_HC_INPUT_BYTES as u64)
        );
        assert!(
            content.contains(&expected),
            "commands.md omits `{expected}`"
        );
    }
}
