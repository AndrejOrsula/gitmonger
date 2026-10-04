//! Language evidence shared by fresh gate executions and cache hits.

use std::collections::BTreeSet;
use std::path::Path;

use crate::{Finding, Severity};

use super::cache::SourceEvidence;
use super::{languages, rust};

/// Evidence captured before an authored gate runs.
pub struct ProbeBefore {
    rust: Result<rust::DepSnapshot, String>,
}

/// Language evidence and diagnostics produced after a successful gate.
pub struct ProbeOutcome {
    /// Raw output of failed auxiliary language probes.
    pub results: Vec<super::process::ProcessResult>,
    /// Source lists retained in the tree-keyed cache.
    pub evidence: Vec<SourceEvidence>,
    /// Unit-independent diagnostics; the coordinator attaches the unit.
    pub findings: Vec<Finding>,
}

/// Capture available language metadata before running the exact gate argv.
#[must_use]
pub fn capture_before(repository: &Path, argv: &[String]) -> ProbeBefore {
    ProbeBefore {
        rust: rust::capture_before(repository, argv).map_err(|error| error.to_string()),
    }
}

/// Complete probes after a successful authored gate.
#[must_use]
pub fn finish(
    before: ProbeBefore,
    repository: &Path,
    argv: &[String],
    paths: &[String],
) -> ProbeOutcome {
    let rust = before.rust.and_then(|snapshot| {
        snapshot
            .after(repository)
            .map_err(|error| error.to_string())
    });
    let mut evidence = vec![match rust {
        Ok(rust) => SourceEvidence {
            language: "rust".into(),
            sources: rust.sources,
            complete: rust.complete,
            reason: rust.reason,
        },
        Err(reason) => SourceEvidence {
            language: "rust".into(),
            sources: BTreeSet::new(),
            complete: false,
            reason: Some(reason),
        },
    }];
    let mut failures = Vec::new();
    let mut results = Vec::new();
    let python_paths: Vec<_> = paths
        .iter()
        .filter(|path| language(path) == Some("python"))
        .cloned()
        .collect();
    if !python_paths.is_empty() {
        append_language(
            "python",
            languages::probe_python(repository, &python_paths),
            &mut evidence,
            &mut failures,
            &mut results,
        );
    }
    if paths
        .iter()
        .any(|path| language(path) == Some("typescript"))
    {
        append_language(
            "typescript",
            languages::probe_typescript(repository, argv),
            &mut evidence,
            &mut failures,
            &mut results,
        );
    }
    failures.extend(evaluate(&evidence, paths));
    ProbeOutcome {
        evidence,
        findings: failures,
        results,
    }
}

fn append_language(
    language: &str,
    result: languages::LanguageEvidence,
    evidence: &mut Vec<SourceEvidence>,
    findings: &mut Vec<Finding>,
    results: &mut Vec<super::process::ProcessResult>,
) {
    for failure in result.failures {
        if let Some(result) = failure.result {
            results.push(result);
        }
        findings.push(Finding {
            code: "gate.failed".into(),
            severity: Severity::Error,
            path: failure.path,
            unit: None,
            message: failure.message,
        });
    }
    evidence.push(SourceEvidence {
        language: language.into(),
        sources: result.sources,
        complete: result.complete,
        reason: result.reason,
    });
}

/// Compare source evidence with the current unit, including on every cache hit.
#[must_use]
pub fn evaluate(evidence: &[SourceEvidence], paths: &[String]) -> Vec<Finding> {
    let mut findings = Vec::new();
    for path in paths {
        let expected = language(path);
        let record = expected
            .and_then(|language| evidence.iter().find(|record| record.language == language));
        let (code, severity, message) = match record {
            Some(record) if record.complete && record.sources.contains(path) => continue,
            Some(record) if record.complete => (
                "gate.vacuous",
                Severity::Error,
                format!("{path} was not reached by the {} probe", record.language),
            ),
            Some(record) => (
                "gate.unprobed",
                Severity::Warn,
                record
                    .reason
                    .clone()
                    .unwrap_or_else(|| "probe evidence is incomplete".into()),
            ),
            None => (
                "gate.unprobed",
                Severity::Warn,
                "no source reachability evidence for this path".into(),
            ),
        };
        findings.push(Finding {
            code: code.into(),
            severity,
            path: Some(path.clone()),
            unit: None,
            message,
        });
    }
    findings
}

fn language(path: &str) -> Option<&'static str> {
    match Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
    {
        Some("rs") => Some("rust"),
        Some("py") => Some("python"),
        Some("ts" | "tsx" | "mts" | "cts") => Some("typescript"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_evidence_is_checked_against_each_current_unit() {
        let evidence = [SourceEvidence {
            language: "rust".into(),
            sources: BTreeSet::from(["src/lib.rs".into()]),
            complete: true,
            reason: None,
        }];
        assert_eq!(
            evaluate(&evidence, &["src/lib.rs".into()]),
            [] as [Finding; 0]
        );
        let findings = evaluate(&evidence, &["src/orphan.rs".into()]);
        assert!(
            findings
                .iter()
                .any(|finding| finding.code == "gate.vacuous")
        );
        let findings = evaluate(&evidence, &["README.md".into()]);
        assert!(
            findings
                .iter()
                .all(|finding| finding.severity == Severity::Warn)
        );
    }
}
