use super::process;
use crate::{Finding, Severity};
use gitmonger_vcs::BackendError;

/// Compute the versioned identity of an exact gate argument vector.
///
/// NUL separators preserve argument boundaries, including empty arguments.
/// The executable's name and every argument participate in the identity.
///
/// # Errors
///
/// Returns `usage` for an absent executable or an embedded NUL, or a repository
/// hash error if the digest cannot be produced.
pub fn argv_hash(argv: &[String]) -> Result<String, BackendError> {
    process::validate_argv(argv)
        .map_err(|error| BackendError::new(error.code(), error.to_string()))?;
    gitmonger_vcs::hash::sha256(
        // Bump the gate identity when reachability evidence semantics change;
        // old notes may contain dep-info attributed from a shared target dir.
        std::iter::once(b"gitmonger-gate-argv-v2\0".as_slice()).chain(
            argv.iter()
                .flat_map(|argument| [argument.as_bytes(), b"\0".as_slice()]),
        ),
    )
}

/// Classify gate findings according to the documented baseline precedence.
#[must_use]
pub fn exit_code(findings: &[Finding]) -> u8 {
    let mut status = 0;
    for finding in findings {
        if finding.severity != Severity::Error {
            continue;
        }
        if finding.code.starts_with("repo.")
            || matches!(
                finding.code.as_str(),
                "gate.base_failed" | "gate.target_failed"
            )
        {
            return 5;
        }
        status = 3;
    }
    status
}
