//! Resource limits of the command-line frontend, one definition per bounded
//! surface.
//!
//! The frontend bounds each file it reads before parsing. The importer input
//! limits are the planner crate's, re-exported through the facade and again
//! at their established [`crate::interop`] paths. `docs/commands.md` quotes
//! the plan file limit; the test below keeps both in step.

pub use gitmonger::limits::{MAX_HC_INPUT_BYTES, MAX_TODO_BYTES};

/// Bytes of one plan file read by a command.
pub(crate) const MAX_PLAN_BYTES: usize = 8 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gitmonger_fixtures::docs;

    use super::MAX_PLAN_BYTES;

    #[test]
    fn commands_doc_quotes_the_plan_file_limit() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/commands.md");
        let doc_text = docs::prose(&path).expect("docs/commands.md is readable");
        let quoted = format!(
            "Plan files are limited to {} bytes ({}).",
            docs::grouped(MAX_PLAN_BYTES as u64),
            docs::binary_size(MAX_PLAN_BYTES as u64)
        );
        assert!(
            doc_text.contains(&quoted),
            "docs/commands.md no longer states `{quoted}`"
        );
    }
}
