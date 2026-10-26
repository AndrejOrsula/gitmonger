//! Language evidence shared by fresh gate executions and cache hits.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use crate::{Finding, Severity};

use super::cache::SourceEvidence;
use super::languages::LanguageEvidence;
use super::process::{self, ProcessResult};
use super::rust::DepSnapshot;
use super::{languages, rust};

/// Evidence captured before an authored gate runs.
#[must_use]
#[derive(Debug)]
pub struct ProbeBefore {
    rust: Result<DepSnapshot, String>,
}

/// Language evidence and diagnostics produced after a successful gate.
#[must_use]
#[derive(Debug)]
pub struct ProbeOutcome {
    /// Raw output of failed auxiliary language probes.
    pub results: Vec<ProcessResult>,
    /// Source lists retained in the tree-keyed cache.
    pub evidence: Vec<SourceEvidence>,
    /// Unit-independent diagnostics; the coordinator attaches the unit.
    pub findings: Vec<Finding>,
}

/// Capture available language metadata before running the exact gate argv.
pub fn capture_before(repository: &Path, argv: &[String]) -> ProbeBefore {
    capture_before_with_target_dir(repository, argv, None, None, process::DEFAULT_PROBE_TIMEOUT)
}

pub(super) fn capture_before_with_target_dir(
    repository: &Path,
    argv: &[String],
    target_dir: Option<&Path>,
    unavailable_reason: Option<&str>,
    timeout: Duration,
) -> ProbeBefore {
    ProbeBefore {
        rust: if let Some(reason) = unavailable_reason {
            Err(reason.to_owned())
        } else {
            rust::capture_before_with_target_dir(repository, argv, target_dir, timeout)
                .map_err(|error| error.to_string())
        },
    }
}

/// Complete probes after a successful authored gate.
pub fn finish(
    before: ProbeBefore,
    repository: &Path,
    argv: &[String],
    paths: &[String],
) -> ProbeOutcome {
    finish_with_timeout(
        before,
        repository,
        argv,
        paths,
        process::DEFAULT_PROBE_TIMEOUT,
    )
}

pub(super) fn finish_with_timeout(
    before: ProbeBefore,
    repository: &Path,
    argv: &[String],
    paths: &[String],
    timeout: Duration,
) -> ProbeOutcome {
    let rust = before.rust.and_then(|snapshot| {
        snapshot
            .after_for_paths(repository, paths)
            .map_err(|error| error.to_string())
    });
    let mut evidence = vec![match rust {
        Ok(rust) => SourceEvidence {
            language: "rust".into(),
            sources: rust.sources,
            negative_paths: rust.negative_paths,
            complete: rust.complete,
            reason: rust.reason,
        },
        Err(reason) => SourceEvidence {
            language: "rust".into(),
            sources: BTreeSet::new(),
            negative_paths: BTreeSet::new(),
            complete: false,
            reason: Some(reason),
        },
    }];
    let mut failures = Vec::new();
    let mut results = Vec::new();
    let python_paths: Vec<_> = paths
        .iter()
        .filter(|path| languages::language_of(path) == Some("python"))
        .cloned()
        .collect();
    if !python_paths.is_empty() {
        append_language(
            "python",
            languages::probe_python_with_timeout(repository, &python_paths, timeout),
            &mut evidence,
            &mut failures,
            &mut results,
        );
    }
    if paths
        .iter()
        .any(|path| languages::language_of(path) == Some("typescript"))
    {
        append_language(
            "typescript",
            languages::probe_typescript_with_timeout(repository, argv, timeout),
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
    result: LanguageEvidence,
    evidence: &mut Vec<SourceEvidence>,
    findings: &mut Vec<Finding>,
    results: &mut Vec<ProcessResult>,
) {
    for failure in result.failures {
        if let Some(result) = failure.result {
            results.push(result);
        }
        if !failure.message.contains("probe timed out") {
            findings.push(Finding {
                code: "gate.failed".into(),
                severity: Severity::Error,
                path: failure.path,
                unit: None,
                message: failure.message,
            });
        }
    }
    evidence.push(SourceEvidence {
        language: language.into(),
        sources: result.sources,
        negative_paths: BTreeSet::new(),
        complete: result.complete,
        reason: result.reason,
    });
}

/// Compare source evidence with the current unit, including on every cache hit.
#[must_use]
pub fn evaluate(evidence: &[SourceEvidence], paths: &[String]) -> Vec<Finding> {
    let mut findings = Vec::new();
    for path in paths {
        let expected = languages::language_of(path);
        let record = expected
            .and_then(|language| evidence.iter().find(|record| record.language == language));
        let (code, severity, message) = match record {
            Some(record) if record.complete && record.sources.contains(path) => continue,
            Some(record)
                if record.complete
                    && (record.language != "rust" || record.negative_paths.contains(path)) =>
            {
                (
                    "gate.vacuous",
                    Severity::Error,
                    format!("{path} was not reached by the {} probe", record.language),
                )
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cache_evidence_is_checked_against_each_current_unit() {
        let evidence = [SourceEvidence {
            language: "rust".into(),
            sources: BTreeSet::from(["src/lib.rs".into()]),
            negative_paths: BTreeSet::from(["src/orphan.rs".into()]),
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

    #[test]
    fn rust_absence_requires_explicit_negative_coverage() {
        let evidence = [SourceEvidence {
            language: "rust".into(),
            sources: BTreeSet::from(["crates/c/src/lib.rs".into()]),
            negative_paths: BTreeSet::new(),
            complete: true,
            reason: None,
        }];
        let findings = evaluate(&evidence, &["crates/a/src/lib.rs".into()]);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "gate.unprobed");
    }

    #[test]
    fn timed_out_language_probe_yields_only_incomplete_reachability_evidence() {
        if gitmonger_fixtures::skip_without_host_tool(
            "timed_out_language_probe_yields_only_incomplete_reachability_evidence",
            &["python3", "python"],
        ) {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        fs::write(repository.path().join("hang.py"), "while True: pass\n")
            .expect("write hanging Python source");
        let started = std::time::Instant::now();
        let outcome = finish_with_timeout(
            ProbeBefore {
                rust: Err("no Rust probe".to_owned()),
            },
            repository.path(),
            &[],
            &["hang.py".to_owned()],
            Duration::from_millis(100),
        );
        assert!(started.elapsed() < Duration::from_secs(3));

        assert_eq!(outcome.results.len(), 1);
        assert!(
            outcome.findings.iter().any(|finding| {
                finding.code == "gate.unprobed"
                    && finding.severity == Severity::Warn
                    && finding.path.as_deref() == Some("hang.py")
            }),
            "{:?}",
            outcome.findings
        );
        assert!(
            outcome
                .findings
                .iter()
                .all(|finding| finding.code != "gate.failed"),
            "{:?}",
            outcome.findings
        );
        assert!(outcome.evidence.iter().any(|record| {
            record.language == "python"
                && !record.complete
                && record
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("timed out"))
        }));
    }
}
