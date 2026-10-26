//! Reachability probes for language gates.
//!
//! These probes are deliberately narrower than the gates that motivate them.
//! Python is checked by importing each requested source path in its own direct
//! interpreter invocation.  TypeScript is checked only when the gate itself is
//! a direct `tsc` invocation; the same arguments are used with the compiler's
//! file-list output enabled.

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use super::process;

const PYTHON_PROBE: &str = r#"
import importlib.util
import pathlib
import sys

repository = pathlib.Path.cwd().resolve()
requested = pathlib.Path(sys.argv[1])
source = requested if requested.is_absolute() else repository / requested
source = source.resolve()
try:
    relative = source.relative_to(repository)
except ValueError as error:
    raise RuntimeError("source path is outside the repository") from error
if not source.is_file():
    raise FileNotFoundError(str(source))

parts = relative.parts
if not parts:
    raise RuntimeError("source path is empty")
if parts[-1] == "__init__.py":
    module_parts = parts[:-1]
    package_locations = [str(source.parent)]
else:
    module_parts = parts[:-1] + (pathlib.Path(parts[-1]).stem,)
    package_locations = None

if all(part.isidentifier() for part in module_parts):
    module_name = ".".join(module_parts) or "_gitmonger_probe"
else:
    module_name = "_gitmonger_probe"
    package_locations = None

# The source directory supports ordinary sibling imports in a flat package;
# the repository root gives package-qualified and namespace-package imports a
# normal import path, and an existing `src` directory does the same for a
# src-layout project.  The resulting order is the repository root, `src`, then
# the source directory.  These changes are confined to this child interpreter.
sys.path.insert(0, str(source.parent))
source_root = repository / "src"
if source_root.is_dir():
    sys.path.insert(0, str(source_root))
sys.path.insert(0, str(repository))
spec = importlib.util.spec_from_file_location(
    module_name,
    str(source),
    submodule_search_locations=package_locations,
)
if spec is None or spec.loader is None:
    raise ImportError(f"could not create an import spec for {source}")
module = importlib.util.module_from_spec(spec)
sys.modules[module_name] = module
spec.loader.exec_module(module)
"#;

/// Reachability evidence from a language probe.
#[must_use]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanguageEvidence {
    /// Repository-relative paths accepted by the probe as reachable.
    pub sources: BTreeSet<String>,
    /// Whether the probe ran to completion and produced reliable evidence.
    pub complete: bool,
    /// Explanation when the probe was unavailable or incomplete.
    pub reason: Option<String>,
    /// Per-source or per-command failures observed by the probe.
    pub failures: Vec<ProbeFailure>,
}

impl LanguageEvidence {
    fn unprobed(reason: impl Into<String>) -> Self {
        Self {
            sources: BTreeSet::new(),
            complete: false,
            reason: Some(reason.into()),
            failures: Vec::new(),
        }
    }
}

/// A bounded process failure from a language probe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeFailure {
    /// Source path associated with the failure, when one was identifiable.
    pub path: Option<String>,
    /// Human-readable failure detail.
    pub message: String,
    /// Raw bounded child result, when the child was started.
    pub result: Option<process::ProcessResult>,
}

/// Probe Python source paths by importing each one directly by filesystem path.
///
/// Each requested path gets a separate child process.  A package-qualified
/// module name is derived from the repository-relative path so relative
/// imports work, while successful evidence contains only the requested paths,
/// never the paths imported as dependencies.  The child's import path starts
/// with the repository root, then the repository's `src` directory when it
/// exists as a directory, then the requested file's directory.
pub fn probe_python(repository: &Path, paths: &[String]) -> LanguageEvidence {
    probe_python_with_timeout(repository, paths, process::DEFAULT_PROBE_TIMEOUT)
}

pub(super) fn probe_python_with_timeout(
    repository: &Path,
    paths: &[String],
    timeout: Duration,
) -> LanguageEvidence {
    if paths.is_empty() {
        return LanguageEvidence::unprobed("no Python source paths were supplied");
    }

    let candidates = python_candidates();
    if candidates.is_empty() {
        return LanguageEvidence::unprobed(
            "no Python interpreter candidate was configured or available",
        );
    }

    let mut evidence = LanguageEvidence {
        sources: BTreeSet::new(),
        complete: true,
        reason: None,
        failures: Vec::new(),
    };
    let mut interpreter = None;
    let mut unavailable = true;

    for requested in paths {
        let Some(executable) = interpreter.as_deref() else {
            match run_python_with_candidates(repository, requested, &candidates, timeout) {
                PythonRun::Started { executable, result } => {
                    unavailable = false;
                    interpreter = Some(executable);
                    let timed_out =
                        record_python_result(repository, requested, result, timeout, &mut evidence);
                    if timed_out {
                        break;
                    }
                }
                PythonRun::Unavailable => continue,
                PythonRun::Error { message } => {
                    unavailable = false;
                    evidence.complete = false;
                    evidence.failures.push(ProbeFailure {
                        path: Some(requested.clone()),
                        message,
                        result: None,
                    });
                }
            }
            continue;
        };

        unavailable = false;
        match run_python(repository, requested, executable, timeout) {
            Ok(result) => {
                if record_python_result(repository, requested, result, timeout, &mut evidence) {
                    break;
                }
            }
            Err(error) => {
                evidence.complete = false;
                evidence.failures.push(ProbeFailure {
                    path: Some(requested.clone()),
                    message: format!("could not run Python import probe: {error}"),
                    result: None,
                });
            }
        }
    }

    if unavailable {
        return LanguageEvidence::unprobed(
            "Python interpreter unavailable (tried PYTHON, python3, and python)",
        );
    }
    evidence
}

/// Probe a direct TypeScript compiler gate using `--listFiles` and `--noEmit`.
///
/// Opaque wrappers such as `npm run build` are intentionally left unprobed.
/// The caller's gate argument vector is cloned, so the exact gate invocation is
/// never changed by the probe.
pub fn probe_typescript(repository: &Path, gate_argv: &[String]) -> LanguageEvidence {
    probe_typescript_with_timeout(repository, gate_argv, process::DEFAULT_PROBE_TIMEOUT)
}

pub(super) fn probe_typescript_with_timeout(
    repository: &Path,
    gate_argv: &[String],
    timeout: Duration,
) -> LanguageEvidence {
    let Some(probe_argv) = typescript_probe_argv(gate_argv) else {
        return LanguageEvidence::unprobed(typescript_unprobed_reason(gate_argv));
    };

    let supervised =
        match process::run_with_target_dir(repository, &probe_argv, None, Some(timeout)) {
            Ok(supervised) => supervised,
            Err(error) if process_error_is_not_found(&error) => {
                return LanguageEvidence::unprobed(
                    "TypeScript compiler unavailable for direct tsc probe",
                );
            }
            Err(error) => {
                return LanguageEvidence {
                    sources: BTreeSet::new(),
                    complete: false,
                    reason: None,
                    failures: vec![ProbeFailure {
                        path: None,
                        message: format!("could not run TypeScript list-files probe: {error}"),
                        result: None,
                    }],
                };
            }
        };

    if supervised.timed_out {
        let message = format!(
            "TypeScript list-files probe timed out after {} ms",
            timeout.as_millis()
        );
        return LanguageEvidence {
            sources: BTreeSet::new(),
            complete: false,
            reason: Some(message.clone()),
            failures: vec![ProbeFailure {
                path: None,
                message,
                result: Some(supervised.result),
            }],
        };
    }
    typescript_evidence(repository, supervised.result)
}

fn typescript_evidence(repository: &Path, result: process::ProcessResult) -> LanguageEvidence {
    if !result.status.success {
        return LanguageEvidence {
            sources: BTreeSet::new(),
            complete: false,
            reason: None,
            failures: vec![ProbeFailure {
                path: None,
                message: format!(
                    "TypeScript list-files probe exited with {}",
                    display_status(&result.status)
                ),
                result: Some(result),
            }],
        };
    }
    if result.stdout_truncated {
        return LanguageEvidence {
            sources: BTreeSet::new(),
            complete: false,
            reason: None,
            failures: vec![ProbeFailure {
                path: None,
                message: "TypeScript --listFiles output exceeded the probe bound".to_owned(),
                result: Some(result),
            }],
        };
    }

    let output = match std::str::from_utf8(&result.stdout) {
        Ok(output) => output,
        Err(error) => {
            return LanguageEvidence {
                sources: BTreeSet::new(),
                complete: false,
                reason: None,
                failures: vec![ProbeFailure {
                    path: None,
                    message: format!("TypeScript --listFiles output was not UTF-8: {error}"),
                    result: Some(result),
                }],
            };
        }
    };
    let repository = match repository_root(repository) {
        Ok(repository) => repository,
        Err(error) => {
            return LanguageEvidence {
                sources: BTreeSet::new(),
                complete: false,
                reason: None,
                failures: vec![ProbeFailure {
                    path: None,
                    message: error,
                    result: Some(result),
                }],
            };
        }
    };
    let mut sources = BTreeSet::new();
    for line in output.lines() {
        if let Some(path) = normalize_compiler_path(&repository, line) {
            sources.insert(path);
        }
    }
    if sources.is_empty() {
        return LanguageEvidence {
            sources,
            complete: false,
            reason: Some(
                "TypeScript --listFiles produced no repository source evidence".to_owned(),
            ),
            failures: Vec::new(),
        };
    }

    LanguageEvidence {
        sources,
        complete: true,
        reason: None,
        failures: Vec::new(),
    }
}

fn python_candidates() -> Vec<String> {
    let mut candidates = Vec::with_capacity(3);
    if let Some(value) = env::var_os("PYTHON")
        && let Some(value) = value.to_str()
        && !value.is_empty()
    {
        candidates.push(value.to_owned());
    }
    for fallback in ["python3", "python"] {
        if !candidates.iter().any(|candidate| candidate == fallback) {
            candidates.push(fallback.to_owned());
        }
    }
    candidates
}

enum PythonRun {
    Started {
        executable: String,
        result: process::Supervised,
    },
    Unavailable,
    Error {
        message: String,
    },
}

fn run_python_with_candidates(
    repository: &Path,
    requested: &str,
    candidates: &[String],
    timeout: Duration,
) -> PythonRun {
    for executable in candidates {
        match run_python(repository, requested, executable, timeout) {
            Ok(result) => {
                return PythonRun::Started {
                    executable: executable.clone(),
                    result,
                };
            }
            Err(error) if process_error_is_not_found(&error) => {}
            Err(error) => {
                return PythonRun::Error {
                    message: format!("could not run Python import probe: {error}"),
                };
            }
        }
    }
    PythonRun::Unavailable
}

fn run_python(
    repository: &Path,
    requested: &str,
    executable: &str,
    timeout: Duration,
) -> Result<process::Supervised, process::ProcessError> {
    process::run_with_target_dir(
        repository,
        &[
            executable.to_owned(),
            "-c".to_owned(),
            PYTHON_PROBE.to_owned(),
            requested.to_owned(),
        ],
        None,
        Some(timeout),
    )
}

fn record_python_result(
    repository: &Path,
    requested: &str,
    supervised: process::Supervised,
    timeout: Duration,
    evidence: &mut LanguageEvidence,
) -> bool {
    let timed_out = supervised.timed_out;
    let result = supervised.result;
    if result.status.success && !timed_out {
        if let Some(path) = normalize_requested_path(repository, requested) {
            evidence.sources.insert(path);
        } else {
            evidence.complete = false;
            evidence.failures.push(ProbeFailure {
                path: Some(requested.to_owned()),
                message: "Python import succeeded but the source path is not inside the repository"
                    .to_owned(),
                result: Some(result),
            });
        }
    } else {
        evidence.complete = false;
        let message = if timed_out {
            format!(
                "Python import probe timed out after {} ms",
                timeout.as_millis()
            )
        } else {
            format!(
                "Python import probe exited with {}{}",
                display_status(&result.status),
                output_suffix(&result.stderr)
            )
        };
        if timed_out {
            evidence.reason = Some(message.clone());
        }
        evidence.failures.push(ProbeFailure {
            path: Some(requested.to_owned()),
            message,
            result: Some(result),
        });
    }
    timed_out
}

fn process_error_is_not_found(error: &process::ProcessError) -> bool {
    matches!(
        error,
        process::ProcessError::Spawn { source }
            if source.kind() == io::ErrorKind::NotFound
    )
}

fn typescript_probe_argv(gate_argv: &[String]) -> Option<Vec<String>> {
    let executable = gate_argv.first()?;
    let basename = Path::new(executable).file_name()?.to_str()?;
    if !matches!(basename, "tsc" | "tsc.exe" | "tsc.cmd") {
        return None;
    }

    let mut index = 1_usize;
    while let Some(argument) = gate_argv.get(index) {
        if matches!(argument.as_str(), "--build" | "-b" | "--watch" | "-w") {
            return None;
        }
        if argument == "--project" || argument == "-p" {
            gate_argv.get(index.saturating_add(1))?;
            index = index.saturating_add(2);
            continue;
        }
        if (argument.starts_with("--project=") || argument.starts_with("-p="))
            && argument.ends_with('=')
        {
            return None;
        }
        index = index.saturating_add(1);
    }

    let mut probe = gate_argv.to_vec();
    probe.push("--listFiles".to_owned());
    probe.push("--noEmit".to_owned());
    Some(probe)
}

fn typescript_unprobed_reason(gate_argv: &[String]) -> String {
    match gate_argv.first().map(|value| Path::new(value).file_name()) {
        Some(Some(name))
            if name == OsStr::new("tsc")
                || name == OsStr::new("tsc.exe")
                || name == OsStr::new("tsc.cmd") =>
        {
            "TypeScript gate uses an unsupported compiler configuration".to_owned()
        }
        _ => "TypeScript gate is not a direct tsc invocation".to_owned(),
    }
}

fn repository_root(repository: &Path) -> Result<PathBuf, String> {
    repository.canonicalize().map_err(|error| {
        format!(
            "could not resolve repository {}: {error}",
            repository.display()
        )
    })
}

fn normalize_requested_path(repository: &Path, requested: &str) -> Option<String> {
    let root = repository_root(repository).ok()?;
    let candidate = Path::new(requested);
    let candidate = if candidate.is_absolute() {
        candidate.to_owned()
    } else {
        root.join(candidate)
    };
    let resolved = candidate.canonicalize().ok()?;
    let relative = resolved.strip_prefix(&root).ok()?;
    normalize_relative(relative)
}

fn normalize_compiler_path(repository: &Path, listed: &str) -> Option<String> {
    let listed = listed.trim();
    if listed.is_empty() {
        return None;
    }
    let path = Path::new(listed);
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        repository.join(path)
    };
    let resolved = path.canonicalize().ok()?;
    let relative = resolved.strip_prefix(repository).ok()?;
    normalize_relative(relative)
}

fn normalize_relative(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(component) = component else {
            return None;
        };
        parts.push(component.to_str()?);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn display_status(status: &process::ProcessStatus) -> String {
    match (status.code, status.signal) {
        (Some(code), _) => code.to_string(),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "unknown".to_owned(),
    }
}

fn output_suffix(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes).trim().to_owned();
    if text.is_empty() {
        String::new()
    } else {
        format!(": {text}")
    }
}

/// The gate language whose reachability evidence covers `path`, chosen by its
/// case-sensitive file extension: `rust`, `python` or `typescript`.
pub(crate) fn language_of(path: &str) -> Option<&'static str> {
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
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Duration;

    use gitmonger_fixtures;
    use tempfile;

    use super::{language_of, probe_python, probe_typescript};

    /// Skip a Python probe test on a host without an interpreter the probe
    /// falls back to.
    fn python_missing(test: &str) -> bool {
        gitmonger_fixtures::skip_without_host_tool(test, &["python3", "python"])
    }

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("test directory");
        }
        fs::write(path, contents).expect("test source");
    }

    #[test]
    fn language_of_maps_gate_extensions_case_sensitively() {
        assert_eq!(language_of("src/lib.rs"), Some("rust"));
        assert_eq!(language_of("pkg/module.py"), Some("python"));
        for path in ["a.ts", "web/b.tsx", "c.mts", "d.cts", "types.d.ts"] {
            assert_eq!(language_of(path), Some("typescript"), "{path}");
        }
        for path in [
            "",
            "README.md",
            "Makefile",
            "src/LIB.RS",
            "x.PY",
            ".rs",
            "dir.rs/file",
        ] {
            assert_eq!(language_of(path), None, "{path}");
        }
    }

    #[test]
    fn python_package_relative_imports_are_reachable() {
        if python_missing("python_package_relative_imports_are_reachable") {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        write(
            &repository.path().join("package/__init__.py"),
            "from .helper import VALUE\n",
        );
        write(&repository.path().join("package/helper.py"), "VALUE = 7\n");
        write(
            &repository.path().join("package/module.py"),
            "from .helper import VALUE\nassert VALUE == 7\n",
        );

        let evidence = probe_python(
            repository.path(),
            &[
                "package/module.py".to_owned(),
                "package/__init__.py".to_owned(),
            ],
        );
        assert!(evidence.complete, "{evidence:?}");
        assert!(evidence.failures.is_empty(), "{evidence:?}");
        assert_eq!(evidence.sources.len(), 2);
        assert!(evidence.sources.contains("package/module.py"));
        assert!(evidence.sources.contains("package/__init__.py"));
    }

    #[test]
    fn python_src_layout_absolute_imports_are_reachable() {
        if python_missing("python_src_layout_absolute_imports_are_reachable") {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        write(&repository.path().join("src/pkg/__init__.py"), "");
        write(&repository.path().join("src/pkg/helper.py"), "VALUE = 7\n");
        write(
            &repository.path().join("src/pkg/module.py"),
            "import pkg.helper\nfrom pkg import helper\nassert helper.VALUE == pkg.helper.VALUE == 7\n",
        );

        let evidence = probe_python(
            repository.path(),
            &[
                "src/pkg/module.py".to_owned(),
                "src/pkg/__init__.py".to_owned(),
            ],
        );
        assert!(evidence.complete, "{evidence:?}");
        assert!(evidence.failures.is_empty(), "{evidence:?}");
        assert_eq!(evidence.sources.len(), 2);
        assert!(evidence.sources.contains("src/pkg/module.py"));
        assert!(evidence.sources.contains("src/pkg/__init__.py"));
    }

    #[test]
    fn python_src_layout_missing_import_is_reported() {
        if python_missing("python_src_layout_missing_import_is_reported") {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        write(&repository.path().join("src/pkg/__init__.py"), "");
        write(
            &repository.path().join("src/pkg/module.py"),
            "import pkg.missing\n",
        );

        let evidence = probe_python(repository.path(), &["src/pkg/module.py".to_owned()]);
        assert!(!evidence.complete);
        assert!(evidence.sources.is_empty(), "{evidence:?}");
        let [failure] = evidence.failures.as_slice() else {
            panic!("expected one failure: {evidence:?}");
        };
        assert_eq!(failure.path.as_deref(), Some("src/pkg/module.py"));
        assert!(failure.result.is_some());
        // The package itself resolves through `src`; only the absent
        // submodule is unresolved.
        assert!(
            failure.message.contains("No module named 'pkg.missing'"),
            "{failure:?}"
        );
    }

    #[test]
    fn python_import_failure_is_reported_for_the_requested_path() {
        if python_missing("python_import_failure_is_reported_for_the_requested_path") {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        write(
            &repository.path().join("package/module.py"),
            "from .missing import VALUE\n",
        );

        let evidence = probe_python(repository.path(), &["package/module.py".to_owned()]);
        assert!(!evidence.complete);
        assert_eq!(evidence.sources.len(), 0);
        assert_eq!(evidence.failures.len(), 1);
        assert_eq!(
            evidence.failures[0].path.as_deref(),
            Some("package/module.py")
        );
        assert!(evidence.failures[0].result.is_some());
    }

    #[test]
    fn python_syntax_failure_is_reported_for_the_requested_path() {
        if python_missing("python_syntax_failure_is_reported_for_the_requested_path") {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        write(&repository.path().join("syntax.py"), "def broken(:\n");

        let evidence = probe_python(repository.path(), &["syntax.py".to_owned()]);
        assert!(!evidence.complete);
        assert_eq!(evidence.sources.len(), 0);
        assert_eq!(evidence.failures.len(), 1);
        assert!(
            evidence.failures[0]
                .message
                .to_ascii_lowercase()
                .contains("python import probe")
        );
    }

    #[test]
    fn timed_out_python_probe_is_incomplete() {
        if python_missing("timed_out_python_probe_is_incomplete") {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        write(
            &repository.path().join("hang.py"),
            "import time\nwhile True: time.sleep(1)\n",
        );

        let started = std::time::Instant::now();
        let evidence = super::probe_python_with_timeout(
            repository.path(),
            &["hang.py".to_owned()],
            Duration::from_millis(100),
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!evidence.complete, "{evidence:?}");
        assert!(evidence.sources.is_empty(), "{evidence:?}");
        assert!(
            evidence.failures[0].message.contains("timed out"),
            "{evidence:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timed_out_python_probe_is_incomplete_and_kills_descendants() {
        if python_missing("timed_out_python_probe_is_incomplete_and_kills_descendants") {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        write(
            &repository.path().join("hang.py"),
            "import subprocess, sys, time\nsubprocess.Popen([sys.executable, '-c', \"import pathlib, time; time.sleep(0.4); pathlib.Path('child-finished').write_text('alive')\"])\nwhile True: time.sleep(1)\n",
        );

        let started = std::time::Instant::now();
        let evidence = super::probe_python_with_timeout(
            repository.path(),
            &["hang.py".to_owned()],
            Duration::from_millis(100),
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!evidence.complete, "{evidence:?}");
        assert!(evidence.sources.is_empty(), "{evidence:?}");
        assert!(
            evidence.failures[0].message.contains("timed out"),
            "{evidence:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !repository.path().join("child-finished").exists(),
            "timed-out Python probe left a descendant running"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timed_out_typescript_probe_is_incomplete_and_kills_descendants() {
        if gitmonger_fixtures::skip_without_host_tool(
            "timed_out_typescript_probe_is_incomplete_and_kills_descendants",
            &["python3"],
        ) {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        let compiler = repository.path().join("tsc");
        write(
            &compiler,
            "#!/bin/sh\npython3 -c 'import subprocess,sys,time; subprocess.Popen([sys.executable, \"-c\", \"import pathlib,time; time.sleep(0.4); pathlib.Path(\\\"child-finished\\\").write_text(\\\"alive\\\")\"]); time.sleep(30)'\n",
        );
        fs::set_permissions(&compiler, fs::Permissions::from_mode(0o755))
            .expect("make fake compiler executable");

        let started = std::time::Instant::now();
        let evidence = super::probe_typescript_with_timeout(
            repository.path(),
            &[compiler.to_string_lossy().into_owned()],
            Duration::from_millis(100),
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!evidence.complete, "{evidence:?}");
        assert!(evidence.sources.is_empty(), "{evidence:?}");
        assert!(
            evidence.failures[0].message.contains("timed out"),
            "{evidence:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !repository.path().join("child-finished").exists(),
            "timed-out TypeScript probe left a descendant running"
        );
    }

    #[test]
    fn opaque_typescript_gate_is_unprobed() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let evidence = probe_typescript(
            repository.path(),
            &["npm".to_owned(), "run".to_owned(), "build".to_owned()],
        );
        assert!(!evidence.complete);
        assert!(evidence.sources.is_empty());
        assert_eq!(evidence.failures, [] as [super::ProbeFailure; 0]);
        assert!(
            evidence
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("direct tsc"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn direct_typescript_list_files_are_normalized_to_repository_paths() {
        use std::os::unix::fs::symlink;
        use std::process::Command;

        if gitmonger_fixtures::skip_without_host_tool(
            "direct_typescript_list_files_are_normalized_to_repository_paths",
            &["python3"],
        ) {
            return;
        }
        let repository = tempfile::tempdir().expect("temporary repository");
        write(&repository.path().join("src/main.ts"), "export {}\n");
        let compiler = repository.path().join("tsc");
        let python = Command::new("python3")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("python3 interpreter");
        assert!(python.status.success(), "{python:?}");
        let python = String::from_utf8(python.stdout)
            .expect("python executable path")
            .trim()
            .to_owned();
        symlink(python, &compiler).expect("tsc test symlink");

        let gate_argv = vec![
            compiler.to_string_lossy().into_owned(),
            "-c".to_owned(),
            "import pathlib; print(pathlib.Path.cwd() / 'src/main.ts'); print('/outside/lib.d.ts')"
                .to_owned(),
            "--project".to_owned(),
            "tsconfig.json".to_owned(),
        ];
        let evidence = probe_typescript(repository.path(), &gate_argv);
        assert!(evidence.complete, "{evidence:?}");
        assert_eq!(
            evidence.sources.iter().cloned().collect::<Vec<_>>(),
            ["src/main.ts"]
        );
        assert!(evidence.failures.is_empty(), "{evidence:?}");
        assert_eq!(
            gate_argv,
            [
                compiler.to_string_lossy().as_ref(),
                "-c",
                "import pathlib; print(pathlib.Path.cwd() / 'src/main.ts'); print('/outside/lib.d.ts')",
                "--project",
                "tsconfig.json"
            ]
        );
    }
}
