//! Size limits for files read by the CLI.
//!
//! Each file is size-limited before parsing. The planner crate defines the
//! import limits; this module re-exports them. `docs/commands.md` lists the
//! plan file limit, which the test below checks.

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
            "Plans are limited to {} bytes ({}).",
            docs::grouped(MAX_PLAN_BYTES as u64),
            docs::binary_size(MAX_PLAN_BYTES as u64)
        );
        assert!(
            doc_text.contains(&quoted),
            "docs/commands.md no longer states `{quoted}`"
        );
    }
}
