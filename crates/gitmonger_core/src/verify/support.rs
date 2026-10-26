//! Shared predicates and finding construction for verification leaves.

use crate::check::{Finding, Severity};

pub(super) fn is_tree_mode(mode: u32) -> bool {
    mode & 0o170_000 == 0o040_000
}

pub(super) fn is_regular_mode(mode: u32) -> bool {
    mode & 0o170_000 == 0o100_000
}

pub(super) fn finding(
    code: &str,
    severity: Severity,
    path: Option<String>,
    unit: Option<usize>,
    message: String,
) -> Finding {
    Finding {
        code: code.to_owned(),
        severity,
        path,
        unit,
        message,
    }
}

pub(super) fn has_error_code(findings: &[Finding], prefix: &str) -> bool {
    findings
        .iter()
        .any(|finding| finding.severity == Severity::Error && finding.code.starts_with(prefix))
}
