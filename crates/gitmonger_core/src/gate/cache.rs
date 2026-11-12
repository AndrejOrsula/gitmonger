//! Bounded, versioned payloads for repository-local gate notes.
//!
//! The VCS layer owns the note object and its tree key.  This module owns the
//! bytes stored in that note, including the source evidence needed to decide
//! whether a later cache hit still covers the current unit, and the host
//! fingerprint that scopes a note to the toolchain and build environment that
//! produced it.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::process::{ProcessResult, ProcessStatus};
use crate::limits::{
    MAX_BUILD_ENV_BYTES, MAX_CAPTURE_BYTES, MAX_CARGO_CONFIG_BYTES, MAX_CARGO_CONFIG_DIRECTORIES,
    MAX_GATE_EVIDENCE_ENTRIES, MAX_GATE_SOURCES_PER_EVIDENCE, MAX_GATE_TOTAL_SOURCES,
    MAX_RUSTC_PROBE_OUTPUT_BYTES, RUSTC_PROBE_TIMEOUT,
};
pub use crate::limits::{MAX_FINGERPRINT_FIELD_BYTES, MAX_NOTE_BYTES};
use crate::process as supervisor;

/// Version of the gate-note payload understood by this crate.
pub const CACHE_VERSION: u32 = 5;

/// Release, commit hash and host recorded when the compiler is not installed.
const ABSENT_COMPILER: &str = "absent";

/// Name prefixes of the environment variables covered by
/// [`HostFingerprint::build_env_sha256`] in addition to
/// [`BUILD_ENV_VARIABLES`] and the C toolchain variables of
/// [`C_TOOLCHAIN_VARIABLES`]. Cargo reads every configuration key from a
/// `CARGO_*` variable and also takes its home, network, registry and unstable
/// settings from them; `RUSTC*` and `RUSTDOC*` variables select, wrap or
/// configure the compiler and rustdoc.
///
/// No selected variable is excluded. Gitmonger cannot change its own
/// environment: the workspace forbids `unsafe`, which `std::env::set_var`
/// requires. The Cargo target-directory overrides of
/// [`super::process::run_with_target_dir`] are set on the gate child only, so
/// they never reach the environment this module reads.
const BUILD_ENV_PREFIXES: [&str; 3] = ["CARGO_", "RUSTC", "RUSTDOC"];

/// Environment variables covered by [`HostFingerprint::build_env_sha256`] in
/// addition to every variable that starts with one of [`BUILD_ENV_PREFIXES`]
/// and the C toolchain variables of [`C_TOOLCHAIN_VARIABLES`]. `CARGO` and
/// `RUSTUP_TOOLCHAIN` select the Cargo and toolchain a nested gate command
/// runs, and `LD_PRELOAD` loads code into every gate process.
const BUILD_ENV_VARIABLES: [&str; 4] = ["CARGO", "LD_PRELOAD", "RUSTFLAGS", "RUSTUP_TOOLCHAIN"];

/// Base names of the C and C++ toolchain variables covered by
/// [`HostFingerprint::build_env_sha256`]. The `cc` crate, which build scripts
/// use to compile C and C++ code, reads each base as `<base>_<target>`, with
/// the target triple as given or with underscores for its separators, as
/// `HOST_<base>` or `TARGET_<base>`, and as `<base>` itself; it also reads
/// switches such as `CC_ENABLE_DEBUG_OUTPUT`. For each base the digest
/// therefore covers the exact name, every name that starts with `<base>_`,
/// `HOST_<base>` and `TARGET_<base>`, but not other names that merely start
/// with the base, such as `CCACHE_DIR`. Other `cc` variables, such as
/// `RANLIB`, `CXXSTDLIB` and `CRATE_CC_NO_DEFAULTS`, are not covered.
const C_TOOLCHAIN_VARIABLES: [&str; 6] = ["CC", "CFLAGS", "CXX", "CXXFLAGS", "AR", "ARFLAGS"];

/// Domain separator of the build-environment digest encoding. Version one
/// covered only `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `RUSTC_WRAPPER`,
/// `RUSTC_WORKSPACE_WRAPPER` and `CARGO_BUILD_*`. Version two covered
/// `RUSTFLAGS` and every `CARGO_*`, `RUSTC*` and `RUSTDOC*` variable but no C
/// toolchain variable. Version three added the C toolchain variables but not
/// `CARGO`, `LD_PRELOAD` or `RUSTUP_TOOLCHAIN`. Each new separator keeps the
/// notes the previous one fingerprinted from matching a wider environment that
/// happens to select the same variables.
const BUILD_ENV_DOMAIN: &[u8] = b"gitmonger-gate-build-env-v4\0";

/// Separator between the variables and the Cargo configuration files in the
/// build-environment digest encoding.
const CARGO_CONFIG_DOMAIN: &[u8] = b"gitmonger-gate-cargo-config-v1\0";

/// Whether a direct Cargo gate supplies config or a working directory outside
/// the files this module fingerprints. The contents of `--config PATH` can
/// change while the gate argv stays the same, and `-C` changes Cargo's config
/// search root, so these invocations cannot safely use notes.
pub(super) fn has_cargo_config_override(argv: &[String]) -> bool {
    let Some(program) = argv
        .first()
        .and_then(|program| Path::new(program).file_name())
    else {
        return false;
    };
    if !program.to_string_lossy().eq_ignore_ascii_case("cargo")
        && !program.to_string_lossy().eq_ignore_ascii_case("cargo.exe")
    {
        return false;
    }
    for argument in argv.iter().skip(1) {
        if argument == "--" {
            break;
        }
        if argument == "--config"
            || argument.starts_with("--config=")
            || argument == "-C"
            || argument.starts_with("-C")
        {
            return true;
        }
    }
    false
}

/// A versioned gate result stored in a tree-keyed repository note.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CacheEntry {
    /// Wire-format version.
    pub version: u32,
    /// SHA-256 identity of the exact gate argv vector.
    pub argv_hash: String,
    /// Toolchain and build environment under which the result was recorded.
    pub host: HostFingerprint,
    /// Unix timestamp at which the result was recorded.
    pub date: i64,
    /// Raw child result, including bounded output captures.
    #[serde(deserialize_with = "deserialize_process_result")]
    pub result: ProcessResult,
    /// Reachability evidence collected while running the gate.
    pub evidence: Vec<SourceEvidence>,
}

/// Reachability evidence for one language or probe implementation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceEvidence {
    /// Name of the language or probe which produced this evidence.
    pub language: String,
    /// Repository-relative source paths observed by the probe.
    pub sources: BTreeSet<String>,
    /// Repository-relative Rust paths explicitly proven absent within their
    /// fresh, unambiguous Cargo package scope.
    pub negative_paths: BTreeSet<String>,
    /// Whether source collection completed without an evidence gap. This does
    /// not mean every requested path is covered; `sources` and `negative_paths`
    /// express the path evidence.
    pub complete: bool,
    /// Explanation for incomplete or unavailable evidence.
    pub reason: Option<String>,
}

/// Toolchain and build environment under which a gate result was recorded.
///
/// A note is honoured only when its fingerprint equals the current session's,
/// so a verdict produced under one compiler release or commit, host triple,
/// set of Cargo, compiler and C toolchain variables or Cargo configuration is
/// not reused where they differ. A Cargo configuration file with an `include`
/// key yields no fingerprint, because the files it includes are not digested.
/// Locale and other tools are not covered.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostFingerprint {
    /// Value of the `release:` line printed by `rustc -vV`.
    pub rustc_release: String,
    /// Value of the `commit-hash:` line printed by `rustc -vV`, which reads
    /// `unknown` for a compiler built without its Git commit.
    pub rustc_commit_hash: String,
    /// Value of the `host:` line printed by `rustc -vV`.
    pub rustc_host: String,
    /// Lowercase hexadecimal SHA-256 of the names and values of `RUSTFLAGS`,
    /// `CARGO`, `RUSTUP_TOOLCHAIN`, `LD_PRELOAD`, every variable whose name
    /// starts with `CARGO_`, `RUSTC` or `RUSTDOC` and the C toolchain
    /// variables the `cc` crate reads (`CC`, `CFLAGS`, `CXX`, `CXXFLAGS`, `AR`
    /// and `ARFLAGS`, each also followed by `_` and any suffix, such as a
    /// target triple, or preceded by `HOST_` or `TARGET_`), sorted by name and
    /// value, followed by the path and content digest of each Cargo
    /// configuration file in Cargo's search order.
    pub build_env_sha256: String,
}

/// Why the host could not be fingerprinted.
///
/// Without a fingerprint a gate session neither reads nor writes notes; the
/// gates themselves still run.
#[derive(Debug, Error)]
pub enum FingerprintError {
    /// The compiler could not be started or supervised.
    #[error("could not run `{program} -vV`: {source}")]
    Run {
        /// Compiler that was invoked.
        program: String,
        /// Supervision error.
        #[source]
        source: supervisor::Error,
    },
    /// The compiler was still running at the probe deadline.
    #[error("`{program} -vV` was still running after {} s", RUSTC_PROBE_TIMEOUT.as_secs())]
    TimedOut {
        /// Compiler that was invoked.
        program: String,
    },
    /// An interrupt request stopped the probe.
    #[error("`{program} -vV` was interrupted")]
    Interrupted {
        /// Compiler that was invoked.
        program: String,
    },
    /// The compiler exited unsuccessfully.
    #[error("`{program} -vV` exited unsuccessfully")]
    Failed {
        /// Compiler that was invoked.
        program: String,
    },
    /// The compiler printed more than the bounded capture retains.
    #[error("`{program} -vV` printed more than {MAX_RUSTC_PROBE_OUTPUT_BYTES} bytes")]
    Oversized {
        /// Compiler that was invoked.
        program: String,
    },
    /// The compiler printed no single, valid line with the named key.
    #[error(
        "`{program} -vV` printed no single `{key}:` line of 1 to {MAX_FINGERPRINT_FIELD_BYTES} printable ASCII bytes"
    )]
    MissingLine {
        /// Compiler that was invoked.
        program: String,
        /// Key of the absent, repeated or invalid line: `release`,
        /// `commit-hash` or `host`.
        key: &'static str,
    },
    /// The build environment could not be digested or exceeds its bound.
    #[error("could not digest the build environment: {reason}")]
    Environment {
        /// Resource, bound or hashing failure.
        reason: String,
    },
    /// A Cargo configuration file exists but could not be read within its
    /// bound or parsed, or it includes other files.
    #[error("could not fingerprint Cargo configuration `{path}`: {reason}")]
    CargoConfig {
        /// Configuration file path.
        path: String,
        /// Read or parse failure, exceeded bound or `include` key.
        reason: String,
    },
}

/// Fingerprint the toolchain and build environment that a gate started in
/// `work_dir` inherits.
///
/// The compiler follows Cargo's precedence: `RUSTC`, `CARGO_BUILD_RUSTC`, the
/// effective supported `build.rustc` config value, then `rustc` from `PATH`.
/// It runs once per call as
/// `<compiler> -vV`, directly and under the bounded supervisor: from
/// `work_dir`, so a `rust-toolchain.toml` override applies as it does for the
/// gate, with the inherited environment, a null standard input, a ten-second
/// deadline, 4 KiB output captures and its own process group.
///
/// # Errors
///
/// Returns an error when the compiler cannot run, is interrupted, does not exit
/// successfully within the deadline, prints more than 4 KiB, or does not print
/// exactly one valid `release:`, `commit-hash:` and `host:` line, when the
/// environment cannot be digested or the names and values of its `CARGO_*`,
/// `RUSTC*`, `RUSTDOC*`, `RUSTFLAGS`, `CARGO`, `RUSTUP_TOOLCHAIN`,
/// `LD_PRELOAD` and C toolchain variables (see
/// [`HostFingerprint::build_env_sha256`]) exceed 1 MiB together, or when a
/// Cargo configuration file exists but cannot be read, exceeds 1 MiB, is not
/// valid UTF-8 TOML or has a top-level `include` key, or a configured compiler
/// cannot be resolved accurately. Callers must then treat
/// every note as a cache miss. A compiler that is not installed is not an
/// error: all three compiler fields read `absent`, so notes recorded without
/// a compiler match only while it stays absent.
pub fn host_fingerprint(work_dir: &Path) -> Result<HostFingerprint, FingerprintError> {
    fingerprint_host(work_dir, std::env::vars_os(), std::env::home_dir())
}

/// Fingerprint the host as [`host_fingerprint`] does, with `variables` as the
/// environment and `home_dir` as the user's home directory.
///
/// The Cargo home and the compiler are read from the same selected variables
/// the digest covers.
pub(crate) fn fingerprint_host(
    work_dir: &Path,
    variables: impl IntoIterator<Item = (OsString, OsString)>,
    home_dir: Option<PathBuf>,
) -> Result<HostFingerprint, FingerprintError> {
    let environment = |error: io::Error| FingerprintError::Environment {
        reason: error.to_string(),
    };
    let selected = build_env_variables(variables)?;
    let canonical_work_dir = work_dir.canonicalize().map_err(environment)?;
    let cargo_home = build_env_value(&selected, "CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir.map(|home| home.join(".cargo")))
        .map(|home| {
            if home.is_absolute() {
                home
            } else {
                canonical_work_dir.join(home)
            }
        });
    // Cargo searches from its physical working directory, so resolve
    // symbolic links in `work_dir` the way `getcwd` does.
    let configs = cargo_config_digests(&canonical_work_dir, cargo_home.as_deref())?;
    let configured_rustc = cargo_config_rustc(&configs)?;
    let build_env_sha256 = build_env_digest(&selected, &configs)?;
    let program = rustc_program(
        build_env_value(&selected, "RUSTC"),
        build_env_value(&selected, "CARGO_BUILD_RUSTC"),
        configured_rustc,
    );
    let (rustc_release, rustc_commit_hash, rustc_host) =
        probe_rustc(work_dir, &program, RUSTC_PROBE_TIMEOUT)?;
    Ok(HostFingerprint {
        rustc_release,
        rustc_commit_hash,
        rustc_host,
        build_env_sha256,
    })
}

fn rustc_program(
    rustc: Option<OsString>,
    cargo_build_rustc: Option<OsString>,
    configured_rustc: Option<OsString>,
) -> OsString {
    [rustc, cargo_build_rustc, configured_rustc]
        .into_iter()
        .flatten()
        .find(|program| !program.is_empty())
        .unwrap_or_else(|| OsString::from("rustc"))
}

/// Return Cargo's effective `build.rustc` setting from the supported config
/// files. `config` overrides `config.toml` in one directory; the nearest
/// directory overrides its parents, and Cargo home is last. Invalid setting
/// shapes or relative paths with directory components cannot be resolved
/// reliably here, so disable caching rather than probe a different compiler.
fn cargo_config_rustc(configs: &[(PathBuf, String)]) -> Result<Option<OsString>, FingerprintError> {
    let failure = |path: &Path, reason: String| FingerprintError::CargoConfig {
        path: path.display().to_string(),
        reason,
    };
    let mut directories = Vec::<PathBuf>::new();
    for (path, _) in configs {
        let Some(directory) = path.parent() else {
            return Err(failure(path, "has no parent directory".to_owned()));
        };
        if !directories.iter().any(|known| known == directory) {
            directories
                .try_reserve(1)
                .map_err(|_| FingerprintError::Environment {
                    reason: "could not reserve the Cargo configuration list".to_owned(),
                })?;
            directories.push(directory.to_path_buf());
        }
    }
    for directory in directories {
        let selected = ["config", "config.toml"]
            .into_iter()
            .map(|name| directory.join(name))
            .find_map(|path| {
                configs
                    .iter()
                    .find(|(known, _)| known == &path)
                    .map(|(_, digest)| (path, digest))
            });
        let Some((path, expected_digest)) = selected else {
            continue;
        };
        let contents = read_cargo_config(&path)?;
        let actual_digest = gitmonger_vcs::hash::sha256([contents.as_bytes()])
            .map_err(|error| failure(&path, format!("could not verify its contents: {error}")))?;
        if actual_digest != *expected_digest {
            return Err(failure(
                &path,
                "changed while the compiler fingerprint was being built".to_owned(),
            ));
        }
        let value = toml::from_str::<toml::Value>(&contents)
            .map_err(|error| failure(&path, format!("is not valid TOML: {}", error.message())))?;
        let Some(build) = value.get("build") else {
            continue;
        };
        let Some(build) = build.as_table() else {
            return Err(failure(&path, "`build` is not a table".to_owned()));
        };
        let Some(rustc) = build.get("rustc") else {
            continue;
        };
        let Some(rustc) = rustc.as_str() else {
            return Err(failure(&path, "`build.rustc` is not a string".to_owned()));
        };
        if rustc.is_empty() || rustc.contains('\0') {
            return Err(failure(
                &path,
                "`build.rustc` is empty or invalid".to_owned(),
            ));
        }
        let executable = Path::new(rustc);
        if !executable.is_absolute() && executable.components().count() > 1 {
            return Err(failure(
                &path,
                "relative `build.rustc` paths with directory components are not resolved"
                    .to_owned(),
            ));
        }
        return Ok(Some(OsString::from(rustc)));
    }
    Ok(None)
}

fn read_cargo_config(path: &Path) -> Result<String, FingerprintError> {
    let failure = |reason: String| FingerprintError::CargoConfig {
        path: path.display().to_string(),
        reason,
    };
    let file = std::fs::File::open(path).map_err(|error| failure(error.to_string()))?;
    let metadata = file
        .metadata()
        .map_err(|error| failure(error.to_string()))?;
    if metadata.len() > MAX_CARGO_CONFIG_BYTES {
        return Err(failure(format!(
            "larger than {MAX_CARGO_CONFIG_BYTES} bytes"
        )));
    }
    let mut contents = Vec::new();
    contents
        .try_reserve_exact(
            usize::try_from(metadata.len())
                .map_err(|_| failure(format!("larger than {MAX_CARGO_CONFIG_BYTES} bytes")))?,
        )
        .map_err(|error| failure(error.to_string()))?;
    file.take(MAX_CARGO_CONFIG_BYTES.saturating_add(1))
        .read_to_end(&mut contents)
        .map_err(|error| failure(error.to_string()))?;
    if u64::try_from(contents.len()).map_or(true, |length| length > MAX_CARGO_CONFIG_BYTES) {
        return Err(failure(format!(
            "larger than {MAX_CARGO_CONFIG_BYTES} bytes"
        )));
    }
    String::from_utf8(contents).map_err(|error| failure(format!("is not UTF-8: {error}")))
}

/// Run `<program> -vV` from `work_dir` and return the values of its
/// `release:`, `commit-hash:` and `host:` lines, or `absent` for each when the
/// program is not installed.
fn probe_rustc(
    work_dir: &Path,
    program: &OsStr,
    deadline: Duration,
) -> Result<(String, String, String), FingerprintError> {
    let name = || program.to_string_lossy().into_owned();
    let mut command = Command::new(program);
    command
        .arg("-vV")
        .current_dir(work_dir)
        .stdin(Stdio::null());
    let options = supervisor::Options {
        deadline: Some(deadline),
        interruptible: true,
        ..supervisor::Options::new(MAX_RUSTC_PROBE_OUTPUT_BYTES, MAX_RUSTC_PROBE_OUTPUT_BYTES)
    };
    let outcome = match supervisor::run(command, &options) {
        Ok(outcome) => outcome,
        // A host without the compiler still fingerprints: its notes match only
        // while the compiler stays absent, so non-Rust gates keep the cache.
        Err(supervisor::Error::Spawn { source }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok((
                ABSENT_COMPILER.to_owned(),
                ABSENT_COMPILER.to_owned(),
                ABSENT_COMPILER.to_owned(),
            ));
        }
        Err(source) => {
            return Err(FingerprintError::Run {
                program: name(),
                source,
            });
        }
    };
    if outcome.interrupted {
        return Err(FingerprintError::Interrupted { program: name() });
    }
    if outcome.timed_out {
        return Err(FingerprintError::TimedOut { program: name() });
    }
    if !outcome.status.success() {
        return Err(FingerprintError::Failed { program: name() });
    }
    if outcome.stdout.truncated {
        return Err(FingerprintError::Oversized { program: name() });
    }
    parse_rustc_version(&outcome.stdout.bytes).map_err(|key| FingerprintError::MissingLine {
        program: name(),
        key,
    })
}

/// Return the `release:`, `commit-hash:` and `host:` values of `rustc -vV`
/// output, or the key of the first line that is absent, repeated or invalid.
fn parse_rustc_version(stdout: &[u8]) -> Result<(String, String, String), &'static str> {
    let mut release = None;
    let mut commit_hash = None;
    let mut host = None;
    for line in stdout.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let (slot, key, value) = if let Some(value) = line.strip_prefix(b"release: ") {
            (&mut release, "release", value)
        } else if let Some(value) = line.strip_prefix(b"commit-hash: ") {
            (&mut commit_hash, "commit-hash", value)
        } else if let Some(value) = line.strip_prefix(b"host: ") {
            (&mut host, "host", value)
        } else {
            continue;
        };
        if slot.replace(value).is_some() {
            return Err(key);
        }
    }
    let release = release.and_then(fingerprint_field).ok_or("release")?;
    let commit_hash = commit_hash
        .and_then(fingerprint_field)
        .ok_or("commit-hash")?;
    let host = host.and_then(fingerprint_field).ok_or("host")?;
    Ok((release, commit_hash, host))
}

fn fingerprint_field(value: &[u8]) -> Option<String> {
    if !valid_fingerprint_field(value) {
        return None;
    }
    std::str::from_utf8(value).ok().map(str::to_owned)
}

fn valid_fingerprint_field(value: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= MAX_FINGERPRINT_FIELD_BYTES
        && value.iter().all(u8::is_ascii_graphic)
}

/// List the Cargo configuration files a build started in `work_dir` reads,
/// each with the SHA-256 of its contents, in Cargo's search order:
/// `.cargo/config.toml` and `.cargo/config` in `work_dir` and each ancestor,
/// then the same pair in `cargo_home`.
fn cargo_config_digests(
    work_dir: &Path,
    cargo_home: Option<&Path>,
) -> Result<Vec<(PathBuf, String)>, FingerprintError> {
    let resources = || FingerprintError::Environment {
        reason: "could not reserve the Cargo configuration list".to_owned(),
    };
    let directories = work_dir
        .ancestors()
        .map(|ancestor| ancestor.join(".cargo"))
        .chain(cargo_home.map(Path::to_path_buf));
    let mut digests = Vec::new();
    for (index, directory) in directories.enumerate() {
        if index >= MAX_CARGO_CONFIG_DIRECTORIES {
            return Err(FingerprintError::Environment {
                reason: format!(
                    "more than {MAX_CARGO_CONFIG_DIRECTORIES} Cargo configuration directories"
                ),
            });
        }
        for name in ["config.toml", "config"] {
            let path = directory.join(name);
            if let Some(digest) = cargo_config_digest(&path)? {
                digests.try_reserve(1).map_err(|_| resources())?;
                digests.push((path, digest));
            }
        }
    }
    Ok(digests)
}

/// Digest one Cargo configuration file, or return `None` when no regular file
/// exists at `path`. A file that has, or may have, an `include` key is an
/// error; see [`reject_include`].
fn cargo_config_digest(path: &Path) -> Result<Option<String>, FingerprintError> {
    let failure = |reason: String| FingerprintError::CargoConfig {
        path: path.display().to_string(),
        reason,
    };
    let absent = |error: &io::Error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    };
    // Decide from the file type before opening: opening a FIFO for reading
    // blocks until a writer appears.
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if absent(&error) => return Ok(None),
        Err(error) => return Err(failure(error.to_string())),
    }
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if absent(&error) => return Ok(None),
        Err(error) => return Err(failure(error.to_string())),
    };
    // The path may have been replaced between the check and the open. A
    // FIFO put there in that window would still block the open above.
    let metadata = file
        .metadata()
        .map_err(|error| failure(error.to_string()))?;
    if !metadata.is_file() {
        return Ok(None);
    }
    let oversized = || failure(format!("larger than {MAX_CARGO_CONFIG_BYTES} bytes"));
    if metadata.len() > MAX_CARGO_CONFIG_BYTES {
        return Err(oversized());
    }
    let mut contents = Vec::new();
    contents
        .try_reserve_exact(usize::try_from(metadata.len()).map_err(|_| oversized())?)
        .map_err(|error| failure(error.to_string()))?;
    file.take(MAX_CARGO_CONFIG_BYTES.saturating_add(1))
        .read_to_end(&mut contents)
        .map_err(|error| failure(error.to_string()))?;
    if u64::try_from(contents.len()).map_or(true, |length| length > MAX_CARGO_CONFIG_BYTES) {
        return Err(oversized());
    }
    reject_include(&contents).map_err(failure)?;
    gitmonger_vcs::hash::sha256([contents.as_slice()])
        .map(Some)
        .map_err(|error| failure(error.to_string()))
}

/// The top-level `include` key of a Cargo configuration file, if present.
#[derive(Deserialize)]
struct CargoConfigInclude {
    include: Option<serde::de::IgnoredAny>,
}

/// Refuse a Cargo configuration file that has a top-level `include` key, or
/// that cannot be parsed and so might have one.
///
/// Cargo loads the files an `include` key names before the including file
/// (behind `-Zconfig-include` until Cargo 1.93, stable since), relative to
/// the including file and recursively. Their contents are not digested:
/// mirroring every Cargo release's include forms, optional entries and nesting
/// would let a release whose rules differ reuse a stale note, so an include
/// disables the fingerprint instead. The parser is bounded by the file size
/// and the TOML parser's recursion limit.
fn reject_include(contents: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(contents).map_err(|error| {
        format!("is not UTF-8, so an `include` key cannot be ruled out: {error}")
    })?;
    let keys = toml::from_str::<CargoConfigInclude>(text).map_err(|error| {
        format!(
            "is not valid TOML, so an `include` key cannot be ruled out: {}",
            error.message()
        )
    })?;
    if keys.include.is_some() {
        return Err("has an `include` key; included files are not fingerprinted".to_owned());
    }
    Ok(())
}

/// Select the build-environment variables among `variables`, sorted by name
/// and then value.
///
/// Names are compared in upper case on Windows, where environment names are
/// case-insensitive.
///
/// # Errors
///
/// Fails when the selected names and values exceed [`MAX_BUILD_ENV_BYTES`]
/// together, so the caller keeps no fingerprint, or cannot be reserved.
fn build_env_variables(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<Vec<(OsString, OsString)>, FingerprintError> {
    let resources = || FingerprintError::Environment {
        reason: "could not reserve the build environment".to_owned(),
    };
    let oversized = || FingerprintError::Environment {
        reason: format!(
            "the names and values of the `CARGO_*`, `RUSTC*`, `RUSTDOC*`, `CARGO`, \
             `LD_PRELOAD`, `RUSTFLAGS`, `RUSTUP_TOOLCHAIN` and C toolchain variables \
             exceed {MAX_BUILD_ENV_BYTES} bytes"
        ),
    };
    let mut selected = Vec::new();
    let mut bytes = 0_usize;
    for (name, value) in variables {
        let name = if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name
        };
        if !is_build_env_variable(&name) {
            continue;
        }
        bytes = bytes
            .checked_add(name.len())
            .and_then(|total| total.checked_add(value.len()))
            .filter(|total| *total <= MAX_BUILD_ENV_BYTES)
            .ok_or_else(oversized)?;
        selected.try_reserve(1).map_err(|_| resources())?;
        selected.push((name, value));
    }
    selected.sort_unstable();
    Ok(selected)
}

/// Return the value of the first variable named `name` in `selected`.
fn build_env_value(selected: &[(OsString, OsString)], name: &str) -> Option<OsString> {
    selected
        .iter()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, value)| value.clone())
}

/// Digest the `selected` build-environment variables, in the order
/// [`build_env_variables`] sorts them, and the Cargo configuration files in
/// `configs`, in their search order.
///
/// Each variable contributes its name and value, each prefixed with its
/// length. Each configuration file then contributes its path and content
/// digest, each prefixed with its length.
fn build_env_digest(
    selected: &[(OsString, OsString)],
    configs: &[(PathBuf, String)],
) -> Result<String, FingerprintError> {
    let resources = || FingerprintError::Environment {
        reason: "could not reserve the build environment".to_owned(),
    };
    let mut encoded = Vec::new();
    append_bytes(&mut encoded, BUILD_ENV_DOMAIN).map_err(|()| resources())?;
    let pairs = selected
        .iter()
        .map(|(name, value)| [name.as_encoded_bytes(), value.as_encoded_bytes()]);
    for part in pairs.flatten() {
        append_length_prefixed(&mut encoded, part).map_err(|()| resources())?;
    }
    append_bytes(&mut encoded, CARGO_CONFIG_DOMAIN).map_err(|()| resources())?;
    let files = configs
        .iter()
        .map(|(path, digest)| [path.as_os_str().as_encoded_bytes(), digest.as_bytes()]);
    for part in files.flatten() {
        append_length_prefixed(&mut encoded, part).map_err(|()| resources())?;
    }
    gitmonger_vcs::hash::sha256([encoded.as_slice()]).map_err(|error| {
        FingerprintError::Environment {
            reason: error.to_string(),
        }
    })
}

fn is_build_env_variable(name: &OsStr) -> bool {
    let name = name.as_encoded_bytes();
    BUILD_ENV_VARIABLES
        .iter()
        .any(|variable| name == variable.as_bytes())
        || BUILD_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix.as_bytes()))
        || C_TOOLCHAIN_VARIABLES
            .iter()
            .any(|base| is_c_toolchain_variable(name, base.as_bytes()))
}

/// Whether `name` is `base`, starts with `<base>_`, or is `HOST_<base>` or
/// `TARGET_<base>`; see [`C_TOOLCHAIN_VARIABLES`].
fn is_c_toolchain_variable(name: &[u8], base: &[u8]) -> bool {
    name.strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"_"))
        || [b"HOST_".as_slice(), b"TARGET_".as_slice()]
            .iter()
            .any(|kind| name.strip_prefix(*kind) == Some(base))
}

fn append_length_prefixed(output: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ()> {
    let length = u64::try_from(bytes.len()).map_err(|_| ())?;
    append_bytes(output, &length.to_le_bytes())?;
    append_bytes(output, bytes)
}

fn append_bytes(output: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ()> {
    output.try_reserve(bytes.len()).map_err(|_| ())?;
    output.extend_from_slice(bytes);
    Ok(())
}

/// Construct a version-five cache entry.
#[must_use]
pub fn new(
    hash: String,
    host: HostFingerprint,
    date: i64,
    result: ProcessResult,
    evidence: Vec<SourceEvidence>,
) -> CacheEntry {
    CacheEntry {
        version: CACHE_VERSION,
        argv_hash: hash,
        host,
        date,
        result,
        evidence,
    }
}

/// Serialize and validate one gate-note payload.
///
/// # Errors
///
/// Returns a descriptive error when the entry is not a version-five payload,
/// contains an invalid gate identity, host fingerprint, status, output capture,
/// source path, or evidence bound, or serializes beyond [`MAX_NOTE_BYTES`].
pub fn encode(entry: &CacheEntry) -> Result<Vec<u8>, String> {
    validate_entry(entry)?;
    let bytes = serde_json::to_vec(entry)
        .map_err(|error| format!("could not encode gate cache: {error}"))?;
    if bytes.len() > MAX_NOTE_BYTES {
        return Err(format!("gate cache payload exceeds {MAX_NOTE_BYTES} bytes"));
    }
    Ok(bytes)
}

/// Decode a gate-note payload for the expected gate identity and host.
///
/// Malformed, unknown-version (including version-four and earlier, which do
/// not digest `CARGO`, `LD_PRELOAD` or `RUSTUP_TOOLCHAIN`),
/// oversized, invalid, differently keyed, or other-host payloads are cache
/// misses.  The caller must still compare the returned source evidence with
/// the current unit before treating the result as a hit.
#[must_use]
pub fn decode(
    bytes: &[u8],
    expected_hash: &str,
    expected_host: &HostFingerprint,
) -> Option<CacheEntry> {
    if bytes.len() > MAX_NOTE_BYTES || !valid_hash(expected_hash) {
        return None;
    }
    let entry = serde_json::from_slice::<CacheEntry>(bytes).ok()?;
    if entry.argv_hash != expected_hash || entry.host != *expected_host {
        return None;
    }
    validate_entry(&entry).ok()?;
    Some(entry)
}

fn validate_entry(entry: &CacheEntry) -> Result<(), String> {
    if entry.version != CACHE_VERSION {
        return Err(format!("unsupported gate cache version {}", entry.version));
    }
    if !valid_hash(&entry.argv_hash) {
        return Err("gate cache argv hash must be 64 lowercase hexadecimal characters".to_owned());
    }
    validate_host_fingerprint(&entry.host)?;
    validate_process_result(&entry.result)?;
    if entry.evidence.len() > MAX_GATE_EVIDENCE_ENTRIES {
        return Err(format!(
            "gate cache contains more than {MAX_GATE_EVIDENCE_ENTRIES} evidence entries"
        ));
    }

    let mut total_sources = 0_usize;
    let mut total_text_bytes = entry.argv_hash.len();
    for field in [
        &entry.host.rustc_release,
        &entry.host.rustc_commit_hash,
        &entry.host.rustc_host,
        &entry.host.build_env_sha256,
    ] {
        add_text_bytes(&mut total_text_bytes, field.len())?;
    }
    let mut languages = BTreeSet::new();
    for evidence in &entry.evidence {
        if evidence.language.is_empty() {
            return Err("gate cache evidence language is empty".to_owned());
        }
        if !languages.insert(&evidence.language) {
            return Err(format!(
                "gate cache contains duplicate {} evidence",
                evidence.language
            ));
        }
        add_text_bytes(&mut total_text_bytes, evidence.language.len())?;
        if evidence.sources.len() > MAX_GATE_SOURCES_PER_EVIDENCE {
            return Err(format!(
                "one gate cache evidence entry contains more than {MAX_GATE_SOURCES_PER_EVIDENCE} sources"
            ));
        }
        if evidence.negative_paths.len() > MAX_GATE_SOURCES_PER_EVIDENCE {
            return Err(format!(
                "one gate cache evidence entry contains more than {MAX_GATE_SOURCES_PER_EVIDENCE} negative paths"
            ));
        }
        total_sources = total_sources
            .checked_add(evidence.sources.len())
            .ok_or_else(|| "gate cache source count overflow".to_owned())?;
        if total_sources > MAX_GATE_TOTAL_SOURCES {
            return Err(format!(
                "gate cache contains more than {MAX_GATE_TOTAL_SOURCES} sources"
            ));
        }
        for source in &evidence.sources {
            validate_source_path(source)?;
            add_text_bytes(&mut total_text_bytes, source.len())?;
        }
        total_sources = total_sources
            .checked_add(evidence.negative_paths.len())
            .ok_or_else(|| "gate cache path count overflow".to_owned())?;
        if total_sources > MAX_GATE_TOTAL_SOURCES {
            return Err(format!(
                "gate cache contains more than {MAX_GATE_TOTAL_SOURCES} paths"
            ));
        }
        for path in &evidence.negative_paths {
            validate_source_path(path)?;
            add_text_bytes(&mut total_text_bytes, path.len())?;
        }
        if let Some(reason) = evidence.reason.as_deref() {
            add_text_bytes(&mut total_text_bytes, reason.len())?;
        }
    }
    if total_text_bytes > MAX_NOTE_BYTES {
        return Err(format!(
            "gate cache evidence exceeds {MAX_NOTE_BYTES} aggregate bytes"
        ));
    }
    Ok(())
}

fn add_text_bytes(total: &mut usize, additional: usize) -> Result<(), String> {
    *total = total
        .checked_add(additional)
        .ok_or_else(|| "gate cache evidence byte count overflow".to_owned())?;
    if *total > MAX_NOTE_BYTES {
        return Err(format!(
            "gate cache evidence exceeds {MAX_NOTE_BYTES} aggregate bytes"
        ));
    }
    Ok(())
}

fn validate_host_fingerprint(host: &HostFingerprint) -> Result<(), String> {
    if !valid_fingerprint_field(host.rustc_release.as_bytes()) {
        return Err(format!(
            "gate cache rustc release must be 1 to {MAX_FINGERPRINT_FIELD_BYTES} printable ASCII bytes"
        ));
    }
    if !valid_fingerprint_field(host.rustc_commit_hash.as_bytes()) {
        return Err(format!(
            "gate cache rustc commit hash must be 1 to {MAX_FINGERPRINT_FIELD_BYTES} printable ASCII bytes"
        ));
    }
    if !valid_fingerprint_field(host.rustc_host.as_bytes()) {
        return Err(format!(
            "gate cache rustc host must be 1 to {MAX_FINGERPRINT_FIELD_BYTES} printable ASCII bytes"
        ));
    }
    if !valid_hash(&host.build_env_sha256) {
        return Err(
            "gate cache build environment digest must be 64 lowercase hexadecimal characters"
                .to_owned(),
        );
    }
    Ok(())
}

fn validate_process_result(result: &ProcessResult) -> Result<(), String> {
    validate_process_status(&result.status)?;
    validate_output("stdout", &result.stdout, result.stdout_truncated)?;
    validate_output("stderr", &result.stderr, result.stderr_truncated)?;
    Ok(())
}

fn validate_process_status(status: &ProcessStatus) -> Result<(), String> {
    match (status.code, status.success, status.signal) {
        (Some(0), true, None) => Ok(()),
        (Some(code), false, None) if code != 0 => Ok(()),
        (None, false, Some(signal)) if signal > 0 => Ok(()),
        _ => Err("gate cache contains an inconsistent raw process status".to_owned()),
    }
}

fn validate_output(stream: &str, bytes: &[u8], truncated: bool) -> Result<(), String> {
    if bytes.len() > MAX_CAPTURE_BYTES {
        return Err(format!(
            "gate cache {stream} output exceeds {MAX_CAPTURE_BYTES} bytes"
        ));
    }
    if truncated && bytes.len() != MAX_CAPTURE_BYTES {
        return Err(format!(
            "gate cache {stream} is marked truncated without a full bounded capture"
        ));
    }
    Ok(())
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .as_bytes()
            .iter()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn validate_source_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("gate cache source path is empty".to_owned());
    }
    if path.as_bytes().contains(&0) {
        return Err("gate cache source path contains a NUL byte".to_owned());
    }
    if path.contains('\\') {
        return Err("gate cache source path contains a backslash".to_owned());
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(format!(
            "gate cache source path is not repository-relative: {path}"
        ));
    }
    let mut components = path.split('/');
    let Some(first) = components.next() else {
        return Err("gate cache source path is empty".to_owned());
    };
    if first.is_empty() || matches!(first.as_bytes(), [drive, b':'] if drive.is_ascii_alphabetic())
    {
        return Err(format!(
            "gate cache source path is not repository-relative: {path}"
        ));
    }
    if path
        .split('/')
        .any(|component| component.is_empty() || component == "." || component == "..")
    {
        return Err(format!("gate cache source path is not normalized: {path}"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireProcessResult {
    status: WireProcessStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireProcessStatus {
    code: Option<i32>,
    success: bool,
    signal: Option<i32>,
}

fn deserialize_process_result<'de, D>(deserializer: D) -> Result<ProcessResult, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let wire = WireProcessResult::deserialize(deserializer)?;
    Ok(ProcessResult {
        status: ProcessStatus {
            code: wire.status.code,
            success: wire.status.success,
            signal: wire.status.signal,
        },
        stdout: wire.stdout,
        stderr: wire.stderr,
        stdout_truncated: wire.stdout_truncated,
        stderr_truncated: wire.stderr_truncated,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ffi::OsString;

    use super::{
        CACHE_VERSION, FingerprintError, HostFingerprint, MAX_BUILD_ENV_BYTES,
        MAX_CARGO_CONFIG_BYTES, MAX_FINGERPRINT_FIELD_BYTES, MAX_NOTE_BYTES, SourceEvidence,
        build_env_digest, build_env_variables, cargo_config_digests, cargo_config_rustc, decode,
        encode, fingerprint_host, new, parse_rustc_version, rustc_program, valid_hash,
    };
    use crate::gate::process::{MAX_CAPTURE_BYTES, ProcessResult, ProcessStatus};

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const ENV_HASH: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const COMMIT_HASH: &str = "ded5c06cf21d2b93bffd5d884aa6e96934ee4234";

    fn host() -> HostFingerprint {
        HostFingerprint {
            rustc_release: "1.92.0".to_owned(),
            rustc_commit_hash: COMMIT_HASH.to_owned(),
            rustc_host: "x86_64-unknown-linux-gnu".to_owned(),
            build_env_sha256: ENV_HASH.to_owned(),
        }
    }

    fn result(status: ProcessStatus) -> ProcessResult {
        ProcessResult {
            status,
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    fn evidence() -> SourceEvidence {
        SourceEvidence {
            language: "rust".to_owned(),
            sources: BTreeSet::from(["src/lib.rs".to_owned()]),
            negative_paths: BTreeSet::from(["src/orphan.rs".to_owned()]),
            complete: true,
            reason: None,
        }
    }

    #[test]
    fn round_trip_preserves_entry() {
        let entry = new(
            HASH.to_owned(),
            host(),
            1_700_000_000,
            result(success_status()),
            vec![evidence()],
        );
        let bytes = encode(&entry);
        assert!(bytes.is_ok());
        let decoded = bytes.ok().and_then(|bytes| decode(&bytes, HASH, &host()));
        assert_eq!(decoded, Some(entry));
    }

    #[test]
    fn rejects_malformed_unknown_and_hash_mismatch() {
        assert!(decode(b"{", HASH, &host()).is_none());

        let entry = new(
            HASH.to_owned(),
            host(),
            0,
            result(success_status()),
            Vec::new(),
        );
        let bytes = encode(&entry);
        assert!(bytes.is_ok());
        assert!(
            bytes
                .as_deref()
                .is_ok_and(|bytes| decode(bytes, HASH, &host()).is_some()),
            "the unmodified entry is the control and must decode"
        );

        // One unknown field on an otherwise valid entry: only
        // `deny_unknown_fields` can refuse it.
        let mut unknown_field = serde_json::to_value(&entry).expect("entry serializes");
        unknown_field
            .as_object_mut()
            .expect("serialized entry is a JSON object")
            .insert("extra".to_owned(), serde_json::json!(true));
        let unknown_field = serde_json::to_vec(&unknown_field).expect("entry with extra field");
        assert!(decode(&unknown_field, HASH, &host()).is_none());
        assert!(
            bytes.ok().as_deref().is_some_and(|bytes| decode(
                bytes,
                "f".repeat(64).as_str(),
                &host()
            )
            .is_none())
        );

        let mut unknown_version = serde_json::to_value(&entry).expect("entry serializes");
        let object = unknown_version
            .as_object_mut()
            .expect("serialized entry is a JSON object");
        object.insert("version".to_owned(), serde_json::json!(CACHE_VERSION + 1));
        let bytes = serde_json::to_vec(&unknown_version);
        assert!(bytes.is_ok());
        assert!(
            bytes
                .ok()
                .as_deref()
                .is_some_and(|bytes| decode(bytes, HASH, &host()).is_none())
        );
    }

    #[test]
    fn version_one_notes_are_cache_misses() {
        let entry = new(
            HASH.to_owned(),
            host(),
            0,
            result(success_status()),
            vec![evidence()],
        );
        let mut value = serde_json::to_value(entry).expect("entry serializes");
        let object = value
            .as_object_mut()
            .expect("serialized entry is a JSON object");
        object.insert("version".to_owned(), serde_json::json!(1));
        let bytes = serde_json::to_vec(&value);
        assert!(bytes.is_ok());
        assert!(
            bytes
                .ok()
                .as_deref()
                .is_some_and(|bytes| decode(bytes, HASH, &host()).is_none())
        );
    }

    #[test]
    fn accepts_raw_nonzero_status_but_rejects_inconsistent_status() {
        let failed = new(
            HASH.to_owned(),
            host(),
            0,
            result(ProcessStatus {
                code: Some(7),
                success: false,
                signal: None,
            }),
            Vec::new(),
        );
        let bytes = encode(&failed);
        assert!(bytes.is_ok());
        let decoded = bytes.ok().and_then(|bytes| decode(&bytes, HASH, &host()));
        assert_eq!(decoded, Some(failed));

        let inconsistent = new(
            HASH.to_owned(),
            host(),
            0,
            result(ProcessStatus {
                code: Some(7),
                success: true,
                signal: None,
            }),
            Vec::new(),
        );
        assert!(encode(&inconsistent).is_err());
    }

    #[test]
    fn rejects_oversized_and_invalid_output() {
        assert!(decode(&vec![b' '; MAX_NOTE_BYTES + 1], HASH, &host()).is_none());

        let oversized = new(
            HASH.to_owned(),
            host(),
            0,
            ProcessResult {
                status: success_status(),
                stdout: vec![0; MAX_CAPTURE_BYTES + 1],
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            },
            Vec::new(),
        );
        assert!(encode(&oversized).is_err());

        let invalid_truncation = new(
            HASH.to_owned(),
            host(),
            0,
            ProcessResult {
                status: success_status(),
                stdout: Vec::new(),
                stderr: Vec::new(),
                stdout_truncated: true,
                stderr_truncated: false,
            },
            Vec::new(),
        );
        assert!(encode(&invalid_truncation).is_err());
    }

    #[test]
    fn rejects_bad_hash_and_source_paths() {
        let bad_hash = new(
            "A".repeat(64),
            host(),
            0,
            result(success_status()),
            Vec::new(),
        );
        assert!(encode(&bad_hash).is_err());
        let bad_hash = new(
            "not-a-hash".to_owned(),
            host(),
            0,
            result(success_status()),
            Vec::new(),
        );
        assert!(encode(&bad_hash).is_err());

        for path in [
            "../src/lib.rs",
            "src\\lib.rs",
            "/src/lib.rs",
            "./src/lib.rs",
            "src//lib.rs",
        ] {
            let bad_evidence = SourceEvidence {
                language: "rust".to_owned(),
                sources: BTreeSet::from([path.to_owned()]),
                negative_paths: BTreeSet::new(),
                complete: true,
                reason: None,
            };
            let entry = new(
                HASH.to_owned(),
                host(),
                0,
                result(success_status()),
                vec![bad_evidence],
            );
            assert!(encode(&entry).is_err(), "path should be rejected: {path}");
        }

        let bad_negative = SourceEvidence {
            language: "rust".to_owned(),
            sources: BTreeSet::new(),
            negative_paths: BTreeSet::from(["../src/orphan.rs".to_owned()]),
            complete: true,
            reason: None,
        };
        let entry = new(
            HASH.to_owned(),
            host(),
            0,
            result(success_status()),
            vec![bad_negative],
        );
        assert!(encode(&entry).is_err());

        let nul_evidence = SourceEvidence {
            language: "rust".to_owned(),
            sources: BTreeSet::from(["src/\0lib.rs".to_owned()]),
            negative_paths: BTreeSet::new(),
            complete: true,
            reason: None,
        };
        let entry = new(
            HASH.to_owned(),
            host(),
            0,
            result(success_status()),
            vec![nul_evidence],
        );
        assert!(encode(&entry).is_err());
    }

    #[test]
    fn rejects_duplicate_evidence_languages() {
        let entry = new(
            HASH.to_owned(),
            host(),
            0,
            result(success_status()),
            vec![evidence(), evidence()],
        );
        assert!(encode(&entry).is_err());
    }

    #[test]
    fn entry_written_under_one_host_is_not_honoured_under_another() {
        let entry = new(
            HASH.to_owned(),
            host(),
            0,
            result(success_status()),
            vec![evidence()],
        );
        let bytes = encode(&entry).expect("version-four note");
        assert_eq!(decode(&bytes, HASH, &host()), Some(entry));

        for other in [
            HostFingerprint {
                rustc_release: "1.93.0".to_owned(),
                ..host()
            },
            HostFingerprint {
                rustc_commit_hash: "unknown".to_owned(),
                ..host()
            },
            HostFingerprint {
                rustc_host: "aarch64-unknown-linux-gnu".to_owned(),
                ..host()
            },
            HostFingerprint {
                build_env_sha256: "f".repeat(64),
                ..host()
            },
        ] {
            assert!(decode(&bytes, HASH, &other).is_none(), "{other:?}");
        }
    }

    #[test]
    fn notes_differing_only_in_the_compiler_commit_hash_do_not_decode_each_other() {
        let nightly = |commit_hash: &str| HostFingerprint {
            rustc_release: "1.95.0-nightly".to_owned(),
            rustc_commit_hash: commit_hash.to_owned(),
            ..host()
        };
        let first = nightly("0123456789abcdef0123456789abcdef01234567");
        let second = nightly("89abcdef0123456789abcdef0123456789abcdef");
        let note = |host: &HostFingerprint| {
            let entry = new(
                HASH.to_owned(),
                host.clone(),
                0,
                result(success_status()),
                vec![evidence()],
            );
            let bytes = encode(&entry).expect("version-four note");
            (entry, bytes)
        };
        let (first_entry, first_note) = note(&first);
        let (second_entry, second_note) = note(&second);
        assert_eq!(decode(&first_note, HASH, &first), Some(first_entry));
        assert_eq!(decode(&second_note, HASH, &second), Some(second_entry));
        assert!(decode(&first_note, HASH, &second).is_none());
        assert!(decode(&second_note, HASH, &first).is_none());
    }

    #[test]
    fn version_two_notes_are_cache_misses() {
        let entry = new(
            HASH.to_owned(),
            host(),
            0,
            result(success_status()),
            vec![evidence()],
        );
        let mut value = serde_json::to_value(entry).expect("entry value");
        let object = value.as_object_mut().expect("entry object");
        object.insert("version".to_owned(), serde_json::json!(2));
        let labelled_v2 = serde_json::to_vec(&value).expect("labelled version-two note");
        assert!(decode(&labelled_v2, HASH, &host()).is_none());

        // The version-two wire format is version four without `host`.
        value
            .as_object_mut()
            .expect("entry object")
            .remove("host")
            .expect("host fingerprint field");
        let v2 = serde_json::to_vec(&value).expect("version-two note");
        assert!(decode(&v2, HASH, &host()).is_none());
    }

    #[test]
    fn version_three_notes_are_cache_misses() {
        let entry = new(
            HASH.to_owned(),
            host(),
            0,
            result(success_status()),
            vec![evidence()],
        );
        let mut value = serde_json::to_value(entry).expect("entry value");
        let object = value.as_object_mut().expect("entry object");
        object.insert("version".to_owned(), serde_json::json!(3));
        let labelled_v3 = serde_json::to_vec(&value).expect("labelled version-three note");
        assert!(decode(&labelled_v3, HASH, &host()).is_none());

        // The version-three wire format is version four without the compiler
        // commit hash in `host`.
        value
            .get_mut("host")
            .and_then(serde_json::Value::as_object_mut)
            .expect("host fingerprint object")
            .remove("rustc_commit_hash")
            .expect("compiler commit hash field");
        let v3 = serde_json::to_vec(&value).expect("version-three note");
        assert!(decode(&v3, HASH, &host()).is_none());
    }

    #[test]
    fn version_four_notes_are_cache_misses() {
        // The version-four wire format is the current one; only the label and
        // the variables behind `build_env_sha256` differ.
        let entry = new(
            HASH.to_owned(),
            host(),
            0,
            result(success_status()),
            vec![evidence()],
        );
        let mut value = serde_json::to_value(entry).expect("entry value");
        let object = value.as_object_mut().expect("entry object");
        object.insert("version".to_owned(), serde_json::json!(4));
        let v4 = serde_json::to_vec(&value).expect("version-four note");
        assert!(decode(&v4, HASH, &host()).is_none());
    }

    #[test]
    fn rejects_invalid_host_fingerprints() {
        for invalid in [
            HostFingerprint {
                rustc_release: String::new(),
                ..host()
            },
            HostFingerprint {
                rustc_host: "x86_64 linux".to_owned(),
                ..host()
            },
            HostFingerprint {
                rustc_release: "1".repeat(MAX_FINGERPRINT_FIELD_BYTES + 1),
                ..host()
            },
            HostFingerprint {
                rustc_commit_hash: String::new(),
                ..host()
            },
            HostFingerprint {
                rustc_commit_hash: "ded5c06 cf21d".to_owned(),
                ..host()
            },
            HostFingerprint {
                rustc_commit_hash: "f".repeat(MAX_FINGERPRINT_FIELD_BYTES + 1),
                ..host()
            },
            HostFingerprint {
                build_env_sha256: "F".repeat(64),
                ..host()
            },
        ] {
            let entry = new(
                HASH.to_owned(),
                invalid.clone(),
                0,
                result(success_status()),
                Vec::new(),
            );
            assert!(encode(&entry).is_err(), "{invalid:?}");
            let bytes = serde_json::to_vec(&entry).expect("raw invalid note");
            assert!(decode(&bytes, HASH, &invalid).is_none(), "{invalid:?}");
        }
    }

    fn variables(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    fn env_digest(variables: Vec<(OsString, OsString)>) -> Result<String, FingerprintError> {
        build_env_digest(&build_env_variables(variables)?, &[])
    }

    /// The configuration files `work_dir` and `cargo_home` yield below
    /// `root`, ignoring any the host keeps above the temporary directory.
    fn configs_below(
        root: &std::path::Path,
        work_dir: &std::path::Path,
        cargo_home: Option<&std::path::Path>,
    ) -> Vec<(std::path::PathBuf, String)> {
        let mut configs = cargo_config_digests(work_dir, cargo_home).expect("configs");
        configs.retain(|(path, _)| path.starts_with(root));
        configs
    }

    #[test]
    fn cargo_config_files_from_the_work_dir_up_and_cargo_home_change_the_digest() {
        let root = tempfile::tempdir().expect("temporary directory");
        let work_dir = root.path().join("project").join("crate");
        let cargo_home = root.path().join("cargo-home");
        std::fs::create_dir_all(&work_dir).expect("work directory");
        assert_eq!(
            configs_below(root.path(), &work_dir, Some(&cargo_home)),
            [] as [(std::path::PathBuf, String); 0]
        );

        let mut seen = BTreeSet::from([env_digest(Vec::new()).expect("digest")]);
        for (directory, name, contents) in [
            (
                root.path().join("project/.cargo"),
                "config.toml",
                "[build]\nrustc = \"a\"\n",
            ),
            (
                root.path().join("project/.cargo"),
                "config.toml",
                "[build]\nrustc = \"b\"\n",
            ),
            (work_dir.join(".cargo"), "config", "[build]\njobs = 1\n"),
            (
                cargo_home.clone(),
                "config.toml",
                "[build]\nrustflags = [\"-g\"]\n",
            ),
        ] {
            std::fs::create_dir_all(&directory).expect("config directory");
            std::fs::write(directory.join(name), contents).expect("config file");
            let configs = configs_below(root.path(), &work_dir, Some(&cargo_home));
            let digest = build_env_digest(&[], &configs).expect("digest");
            assert!(valid_hash(&digest));
            assert!(
                seen.insert(digest),
                "{} did not change the digest",
                directory.display()
            );
        }
        let paths = configs_below(root.path(), &work_dir, Some(&cargo_home))
            .into_iter()
            .map(|(path, _)| path)
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            [
                work_dir.join(".cargo/config"),
                root.path().join("project/.cargo/config.toml"),
                cargo_home.join("config.toml"),
            ]
        );
        assert_eq!(
            configs_below(root.path(), &work_dir, None).len(),
            2,
            "without a Cargo home only the ancestors count"
        );
    }

    #[test]
    fn relative_cargo_home_is_resolved_from_the_gate_work_dir() {
        let root = tempfile::tempdir().expect("temporary directory");
        let work_dir = root.path().join("repository");
        let cargo_home = work_dir.join("relative-cargo-home");
        std::fs::create_dir_all(&work_dir).expect("work directory");
        let variables = variables(&[("CARGO_HOME", "relative-cargo-home")]);
        let before = fingerprint_host(&work_dir, variables.clone(), None)
            .expect("fingerprint without relative Cargo home config");

        std::fs::create_dir_all(&cargo_home).expect("relative Cargo home");
        std::fs::write(cargo_home.join("config.toml"), "[build]\njobs = 2\n")
            .expect("Cargo home config");
        let after = fingerprint_host(&work_dir, variables, None)
            .expect("fingerprint with relative Cargo home config");
        assert_ne!(before.build_env_sha256, after.build_env_sha256);
    }

    #[test]
    fn unreadable_or_oversized_cargo_config_disables_the_fingerprint() {
        let root = tempfile::tempdir().expect("temporary directory");
        let config_dir = root.path().join(".cargo");
        std::fs::create_dir_all(&config_dir).expect("config directory");
        let config = config_dir.join("config.toml");
        let limit = usize::try_from(MAX_CARGO_CONFIG_BYTES).expect("limit fits");
        std::fs::write(&config, vec![b'#'; limit]).expect("config at the limit");
        assert_eq!(configs_below(root.path(), root.path(), None).len(), 1);
        std::fs::write(&config, vec![b'#'; limit + 1]).expect("oversized config");
        let error = cargo_config_digests(root.path(), None).expect_err("oversized config");
        assert!(
            matches!(&error, FingerprintError::CargoConfig { path, reason }
                if path.ends_with("config.toml") && reason.contains("larger than")),
            "{error:?}"
        );

        std::fs::remove_file(&config).expect("remove config");
        std::fs::create_dir(&config).expect("directory in place of a config");
        assert_eq!(
            configs_below(root.path(), root.path(), None),
            [] as [(std::path::PathBuf, String); 0]
        );
        std::fs::write(config_dir.join("config"), "").expect("legacy config");
        std::fs::remove_dir(&config).expect("remove directory");
        std::fs::write(root.path().join("file"), "").expect("plain file");
        let below_file = root.path().join("file").join("nested");
        assert_eq!(configs_below(root.path(), &below_file, None).len(), 1);
    }

    /// A FIFO at a configuration path is not a configuration file. Opening
    /// one for reading blocks until a writer appears, so the digest must
    /// decide from the file type before it opens anything.
    #[cfg(unix)]
    #[test]
    fn a_fifo_in_place_of_a_cargo_config_is_skipped_without_blocking() {
        use std::sync::mpsc;
        use std::time::Duration;

        if gitmonger_fixtures::skip_without_host_tool(
            "a_fifo_in_place_of_a_cargo_config_is_skipped_without_blocking",
            &["mkfifo"],
        ) {
            return;
        }
        let root = tempfile::tempdir().expect("temporary directory");
        let config_dir = root.path().join(".cargo");
        std::fs::create_dir_all(&config_dir).expect("config directory");
        let fifo = config_dir.join("config.toml");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo runs");
        assert!(status.success(), "mkfifo failed: {status}");

        let (sender, receiver) = mpsc::channel();
        let path = fifo.clone();
        let reader = std::thread::spawn(move || {
            let _ = sender.send(super::cargo_config_digest(&path));
        });
        let outcome = receiver.recv_timeout(Duration::from_secs(10));
        if outcome.is_err() {
            // Release a reader blocked in `open` so the thread can end.
            // Opening a FIFO for reading and writing never blocks, whether
            // or not a reader is waiting.
            drop(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&fifo),
            );
        }
        reader.join().expect("digest thread");
        let digest = outcome.expect("digest of a FIFO path blocked for ten seconds");
        assert!(matches!(digest, Ok(None)), "{digest:?}");
    }

    #[test]
    fn build_env_digest_is_order_independent_and_covers_only_build_variables() {
        let forward = variables(&[
            ("RUSTFLAGS", "-Ctarget-cpu=native"),
            ("CARGO_BUILD_JOBS", "4"),
            ("RUSTC_WRAPPER", "sccache"),
            ("CARGO_BUILD_TARGET", "x86_64-unknown-linux-gnu"),
            ("HOME", "/fixture/home"),
        ]);
        let digest = env_digest(forward.clone()).expect("digest");
        assert!(valid_hash(&digest));
        let mut reversed = forward.clone();
        reversed.reverse();
        assert_eq!(env_digest(reversed).expect("digest"), digest);
        let mut rotated = forward.clone();
        rotated.rotate_left(2);
        assert_eq!(env_digest(rotated).expect("digest"), digest);

        let mut unrelated = forward.clone();
        unrelated.retain(|(name, _)| name != "HOME");
        unrelated.extend(variables(&[
            ("LD_LIBRARY_PATH", "/opt/lib"),
            ("LC_ALL", "C"),
            ("CARGOX", "/usr/bin/cargo"),
            ("MY_RUSTFLAGS", "-g"),
            ("XCARGO_HOME", "/tmp"),
            ("RUSTFLAGS_EXTRA", "-g"),
        ]));
        assert_eq!(env_digest(unrelated).expect("digest"), digest);

        for name in [
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_JOBS",
            "CARGO_BUILD_RUSTC",
            "CARGO_TARGET_DIR",
        ] {
            let mut changed = forward.clone();
            changed.retain(|(existing, _)| existing != name);
            changed.push((OsString::from(name), OsString::from("changed")));
            assert_ne!(env_digest(changed).expect("digest"), digest, "{name}");
        }

        assert_ne!(
            env_digest(variables(&[("CARGO_BUILD_A", "BC")])).expect("digest"),
            env_digest(variables(&[("CARGO_BUILD_AB", "C")])).expect("digest"),
        );
        assert_ne!(
            env_digest(Vec::new()).expect("digest"),
            env_digest(variables(&[("RUSTFLAGS", "")])).expect("digest"),
        );
    }

    #[test]
    fn every_cargo_rustc_and_rustdoc_variable_changes_the_digest() {
        let base = variables(&[("RUSTFLAGS", "-g"), ("HOME", "/fixture/home")]);
        let digest = env_digest(base.clone()).expect("digest");
        let mut seen = BTreeSet::from([digest.clone()]);
        for name in [
            "CARGO_PROFILE_DEV_OPT_LEVEL",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            "RUSTDOCFLAGS",
            "CARGO_ENCODED_RUSTDOCFLAGS",
            "CARGO_INCREMENTAL",
            "CARGO_UNSTABLE_CONFIG_INCLUDE",
            "CARGO_REGISTRIES_CRATES_IO_PROTOCOL",
            "CARGO_NET_OFFLINE",
            "CARGO_HOME",
            "RUSTC",
            "RUSTDOC",
            "RUSTC_BOOTSTRAP",
        ] {
            for value in ["1", "2"] {
                let mut changed = base.clone();
                changed.push((OsString::from(name), OsString::from(value)));
                let changed = env_digest(changed).expect("digest");
                assert!(valid_hash(&changed));
                assert!(
                    seen.insert(changed),
                    "{name}={value} did not change the digest"
                );
            }
        }
        assert_eq!(env_digest(base).expect("digest"), digest);
    }

    #[test]
    fn c_toolchain_variables_change_the_digest_but_lookalikes_do_not() {
        let base = variables(&[("RUSTFLAGS", "-g"), ("HOME", "/fixture/home")]);
        let digest = env_digest(base.clone()).expect("digest");
        let mut seen = BTreeSet::from([digest.clone()]);
        for name in [
            "CC",
            "CFLAGS_x86_64-unknown-linux-gnu",
            "TARGET_CXX",
            "CFLAGS",
            "CXX",
            "CXXFLAGS",
            "AR",
            "ARFLAGS",
            "CC_x86_64_unknown_linux_gnu",
            "CC_ENABLE_DEBUG_OUTPUT",
            "CXX_aarch64-unknown-linux-gnu",
            "CXXFLAGS_x86_64-unknown-linux-gnu",
            "AR_x86_64-unknown-linux-gnu",
            "ARFLAGS_x86_64-unknown-linux-gnu",
            "HOST_CC",
            "HOST_CFLAGS",
            "HOST_CXXFLAGS",
            "TARGET_CC",
            "TARGET_AR",
            "TARGET_ARFLAGS",
        ] {
            for value in ["1", "2"] {
                let mut changed = base.clone();
                changed.push((OsString::from(name), OsString::from(value)));
                let changed = env_digest(changed).expect("digest");
                assert!(valid_hash(&changed));
                assert!(
                    seen.insert(changed),
                    "{name}={value} did not change the digest"
                );
            }
        }

        let mut lookalikes = base.clone();
        lookalikes.extend(variables(&[
            ("CCACHE_DIR", "/tmp/ccache"),
            ("CCACHE_BASEDIR", "/fixture/home"),
            ("ARCH", "x86_64"),
            ("CFLAGSX", "-O2"),
            ("MY_CC", "clang"),
            ("HOST_CCACHE_DIR", "/tmp/ccache"),
            ("TARGET_CCACHE", "1"),
        ]));
        assert_eq!(env_digest(lookalikes).expect("digest"), digest);

        // The C toolchain variables count toward the environment bound.
        let over = vec![
            (
                OsString::from("RUSTFLAGS"),
                OsString::from("x".repeat(MAX_BUILD_ENV_BYTES - "RUSTFLAGS".len())),
            ),
            (OsString::from("CFLAGS"), OsString::from("-g")),
        ];
        let error = build_env_variables(over).expect_err("one C variable over the bound");
        assert!(
            matches!(error, FingerprintError::Environment { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn cargo_rustup_toolchain_and_ld_preload_change_the_fingerprint() {
        let base = variables(&[("RUSTFLAGS", "-g"), ("HOME", "/fixture/home")]);
        let digest = env_digest(base.clone()).expect("digest");
        let mut seen = BTreeSet::from([digest.clone()]);
        for name in ["CARGO", "RUSTUP_TOOLCHAIN", "LD_PRELOAD"] {
            for value in ["1", "2"] {
                let mut changed = base.clone();
                changed.push((OsString::from(name), OsString::from(value)));
                assert!(
                    seen.insert(env_digest(changed).expect("digest")),
                    "{name}={value} did not change the digest"
                );
            }
        }
        let mut lookalikes = base.clone();
        lookalikes.extend(variables(&[
            ("CARGOX", "1"),
            ("MY_LD_PRELOAD", "/opt/lib.so"),
            ("RUSTUP_TOOLCHAIN_X", "1"),
        ]));
        assert_eq!(env_digest(lookalikes).expect("digest"), digest);

        // A note recorded under one preload is honoured only under the same.
        let directory = tempfile::tempdir().expect("temporary directory");
        let preload = |library: &str| {
            fingerprint_host(
                directory.path(),
                variables(&[("LD_PRELOAD", library)]),
                None,
            )
            .expect("fingerprint")
        };
        let recorded = preload("/opt/a.so");
        let bytes = encode(&new(
            HASH.to_owned(),
            recorded.clone(),
            0,
            result(success_status()),
            vec![evidence()],
        ))
        .expect("note");
        assert!(decode(&bytes, HASH, &preload("/opt/a.so")).is_some());
        assert!(decode(&bytes, HASH, &preload("/opt/b.so")).is_none());
        assert_ne!(preload("/opt/b.so"), recorded);
    }

    #[test]
    fn version_one_build_env_digests_are_not_reproduced() {
        // Digests the version-one encoding produced for these environments,
        // which notes recorded before the wider variable set still carry.
        for (environment, version_one) in [
            (
                Vec::new(),
                "df5a3acb871fda01c247619798fd7c6fda14ad7c92402668a63ff1ca36141929",
            ),
            (
                variables(&[("RUSTFLAGS", "-g")]),
                "e23497ae2ed1a1cef19b02544a0b9ea351f68758d0e570a3048479edf76385ea",
            ),
        ] {
            assert_ne!(env_digest(environment).expect("digest"), version_one);
        }
    }

    #[test]
    fn version_two_build_env_digests_are_not_reproduced() {
        // Digests the version-two encoding produced for environments whose
        // variables the wider selection still covers unchanged.
        for (environment, version_two) in [
            (
                Vec::new(),
                "c8e2d3509a7c97c7230258487284f473e377c8951c86a1e4cd493476f3feb032",
            ),
            (
                variables(&[("RUSTFLAGS", "-g")]),
                "285fb9ad56ad54bb972fed865a651d8384bed6dd4908fb56e5e92ae8cbb0cc11",
            ),
        ] {
            assert_ne!(env_digest(environment).expect("digest"), version_two);
        }
    }

    #[test]
    fn version_three_build_env_digests_are_not_reproduced() {
        // Digests the version-three encoding produced for environments whose
        // variables the wider selection still covers unchanged.
        for (environment, version_three) in [
            (
                Vec::new(),
                "6e17102eeb349fd9eba06fec8f4a1e25398d93aeb2fdaf0ba36914132d516680",
            ),
            (
                variables(&[("RUSTFLAGS", "-g")]),
                "0602042c5f4d07a86e439ec9d1a3a1ef0c2eadb4484b63991b9771cc69190185",
            ),
        ] {
            assert_ne!(env_digest(environment).expect("digest"), version_three);
        }
    }

    #[test]
    fn an_environment_over_its_bound_yields_no_fingerprint() {
        let value = |length: usize| OsString::from("x".repeat(length));
        let name = "RUSTFLAGS".len();
        let at_bound = vec![(
            OsString::from("RUSTFLAGS"),
            value(MAX_BUILD_ENV_BYTES - name),
        )];
        assert_eq!(
            build_env_variables(at_bound).expect("at the bound").len(),
            1
        );
        let over = |length: usize| {
            vec![
                (OsString::from("RUSTFLAGS"), value(length)),
                (OsString::from("CARGO_PROFILE_DEV_OPT_LEVEL"), value(1)),
            ]
        };
        let fits = MAX_BUILD_ENV_BYTES - name - "CARGO_PROFILE_DEV_OPT_LEVEL".len() - 1;
        assert_eq!(
            build_env_variables(over(fits)).expect("at the bound").len(),
            2
        );
        let error = build_env_variables(over(fits + 1)).expect_err("one byte over the bound");
        assert!(
            matches!(&error, FingerprintError::Environment { reason }
                if reason.contains(&MAX_BUILD_ENV_BYTES.to_string())),
            "{error:?}"
        );
        let unrelated = vec![
            (OsString::from("HOME"), value(MAX_BUILD_ENV_BYTES + 1)),
            (OsString::from("RUSTFLAGS"), value(1)),
        ];
        assert_eq!(build_env_variables(unrelated).expect("unrelated").len(), 1);

        // The bound fails the whole fingerprint before any compiler runs.
        let directory = tempfile::tempdir().expect("temporary directory");
        let error = fingerprint_host(directory.path(), over(fits + 1), None)
            .expect_err("over-bound environment");
        assert!(
            matches!(error, FingerprintError::Environment { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn a_cargo_config_that_may_include_files_yields_no_fingerprint() {
        let root = tempfile::tempdir().expect("temporary directory");
        let work_dir = root.path().join("project");
        let config_dir = work_dir.join(".cargo");
        std::fs::create_dir_all(&config_dir).expect("config directory");
        std::fs::write(config_dir.join("shared.toml"), "[build]\njobs = 1\n")
            .expect("included file");
        for (name, contents, reason) in [
            (
                "config.toml",
                "include = [\"shared.toml\"]\n",
                "`include` key",
            ),
            (
                "config.toml",
                "include = \"shared.toml\"\n",
                "`include` key",
            ),
            (
                "config.toml",
                "include = [{ path = \"shared.toml\", optional = true }]\n[build]\njobs = 2\n",
                "`include` key",
            ),
            ("config.toml", "\"\\u0069nclude\" = []\n", "`include` key"),
            ("config.toml", "'include' = []\n", "`include` key"),
            ("config", "include = [\"shared.toml\"]\n", "`include` key"),
            ("config.toml", "[build\n", "not valid TOML"),
        ] {
            let path = config_dir.join(name);
            std::fs::write(&path, contents).expect("config file");
            let outcome = cargo_config_digests(&work_dir, None);
            std::fs::remove_file(&path).expect("remove config");
            let error = outcome.expect_err(contents);
            assert!(
                matches!(&error, FingerprintError::CargoConfig { path: reported, reason: why }
                    if reported.ends_with(name) && why.contains(reason)),
                "{contents}: {error:?}"
            );
        }

        let path = config_dir.join("config.toml");
        std::fs::write(&path, b"a = \"\xff\"\n").expect("non-UTF-8 config");
        let error = cargo_config_digests(&work_dir, None).expect_err("non-UTF-8 config");
        assert!(
            matches!(&error, FingerprintError::CargoConfig { reason, .. }
                if reason.contains("not UTF-8")),
            "{error:?}"
        );
        std::fs::write(&path, "[alias]\ninclude = \"build\"\n[build]\njobs = 1\n")
            .expect("nested include key");
        assert_eq!(configs_below(root.path(), &work_dir, None).len(), 1);
        std::fs::remove_file(&path).expect("remove config");

        // The Cargo home comes from the environment the fingerprint digests.
        let cargo_home = root.path().join("cargo-home");
        std::fs::create_dir_all(&cargo_home).expect("Cargo home");
        std::fs::write(
            cargo_home.join("config.toml"),
            "include = [\"other.toml\"]\n",
        )
        .expect("Cargo home config");
        let error = fingerprint_host(
            &work_dir,
            vec![(
                OsString::from("CARGO_HOME"),
                cargo_home.clone().into_os_string(),
            )],
            None,
        )
        .expect_err("included Cargo home config");
        assert!(
            matches!(&error, FingerprintError::CargoConfig { path, reason }
                if path.starts_with(&cargo_home.display().to_string())
                    && reason.contains("`include` key")),
            "{error:?}"
        );
    }

    #[test]
    fn rustc_version_needs_one_valid_release_and_host_line() {
        let output = b"rustc 1.92.0 (ded5c06cf 2025-12-08)\nbinary: rustc\n\
            commit-hash: ded5c06cf21d2b93bffd5d884aa6e96934ee4234\n\
            commit-date: 2025-12-08\nhost: x86_64-unknown-linux-gnu\n\
            release: 1.92.0\nLLVM version: 21.1.3\n";
        let expected = Ok((
            "1.92.0".to_owned(),
            COMMIT_HASH.to_owned(),
            "x86_64-unknown-linux-gnu".to_owned(),
        ));
        assert_eq!(parse_rustc_version(output), expected);
        assert_eq!(
            parse_rustc_version(
                b"host: x86_64-unknown-linux-gnu\r\n\
                  commit-hash: ded5c06cf21d2b93bffd5d884aa6e96934ee4234\r\n\
                  release: 1.92.0\r\n"
            ),
            expected
        );

        assert_eq!(parse_rustc_version(b""), Err("release"));
        assert_eq!(parse_rustc_version(b"rustc 1.92.0\n"), Err("release"));
        assert_eq!(
            parse_rustc_version(b"release: 1.92.0\ncommit-hash: c\n"),
            Err("host")
        );
        assert_eq!(
            parse_rustc_version(b"commit-hash: c\nhost: h\n"),
            Err("release")
        );
        assert_eq!(
            parse_rustc_version(b"release: 1.92.0\nrelease: 1.93.0\ncommit-hash: c\nhost: h\n"),
            Err("release")
        );
        assert_eq!(
            parse_rustc_version(b"release: 1.92.0\ncommit-hash: c\nhost: h\nhost: h\n"),
            Err("host")
        );
        assert_eq!(
            parse_rustc_version(b"release: \ncommit-hash: c\nhost: h\n"),
            Err("release")
        );
        assert_eq!(
            parse_rustc_version(b"release: 1.92 0\ncommit-hash: c\nhost: h\n"),
            Err("release")
        );
        assert_eq!(
            parse_rustc_version(b"release: 1.92.0\ncommit-hash: c\nhost: \xff\n"),
            Err("host")
        );
        let long = format!(
            "release: {}\ncommit-hash: c\nhost: h\n",
            "1".repeat(MAX_FINGERPRINT_FIELD_BYTES + 1)
        );
        assert_eq!(parse_rustc_version(long.as_bytes()), Err("release"));
    }

    #[test]
    fn rustc_version_needs_one_valid_commit_hash_line() {
        let parsed =
            |commit_hash: &str| Ok(("1.92.0".to_owned(), commit_hash.to_owned(), "h".to_owned()));
        assert_eq!(
            parse_rustc_version(
                b"release: 1.92.0\n\
                  commit-hash: ded5c06cf21d2b93bffd5d884aa6e96934ee4234\n\
                  host: h\n"
            ),
            parsed(COMMIT_HASH)
        );
        assert_eq!(
            parse_rustc_version(
                b"host: h\r\n\
                  commit-hash: ded5c06cf21d2b93bffd5d884aa6e96934ee4234\r\n\
                  commit-date: 2025-12-08\r\n\
                  release: 1.92.0\r\n"
            ),
            parsed(COMMIT_HASH)
        );
        // A compiler built without its Git commit reports `unknown`.
        assert_eq!(
            parse_rustc_version(b"release: 1.92.0\ncommit-hash: unknown\nhost: h\n"),
            parsed("unknown")
        );

        for output in [
            b"release: 1.92.0\nhost: h\n".as_slice(),
            b"release: 1.92.0\ncommit-date: 2025-12-08\nhost: h\n",
            b"release: 1.92.0\ncommit-hash:abc\nhost: h\n",
            b"release: 1.92.0\ncommit-hash: abc\ncommit-hash: abc\nhost: h\n",
            b"release: 1.92.0\ncommit-hash: abc\ncommit-hash: def\nhost: h\n",
            b"release: 1.92.0\ncommit-hash: \nhost: h\n",
            b"release: 1.92.0\ncommit-hash: abc def\nhost: h\n",
            b"release: 1.92.0\ncommit-hash: \xff\nhost: h\n",
        ] {
            assert_eq!(
                parse_rustc_version(output),
                Err("commit-hash"),
                "{}",
                String::from_utf8_lossy(output)
            );
        }
        let long = format!(
            "release: 1.92.0\ncommit-hash: {}\nhost: h\n",
            "a".repeat(MAX_FINGERPRINT_FIELD_BYTES + 1)
        );
        assert_eq!(parse_rustc_version(long.as_bytes()), Err("commit-hash"));
    }

    #[test]
    fn compiler_follows_cargo_environment_precedence() {
        let rustc = Some(OsString::from("/opt/a/rustc"));
        let build = Some(OsString::from("/opt/b/rustc"));
        let configured = Some(OsString::from("/opt/c/rustc"));
        assert_eq!(
            rustc_program(rustc.clone(), build.clone(), configured.clone()),
            "/opt/a/rustc"
        );
        assert_eq!(
            rustc_program(None, build.clone(), configured.clone()),
            "/opt/b/rustc"
        );
        assert_eq!(
            rustc_program(Some(OsString::new()), build, configured.clone()),
            "/opt/b/rustc"
        );
        assert_eq!(rustc_program(None, None, configured), "/opt/c/rustc");
        assert_eq!(rustc_program(None, None, None), "rustc");
    }

    #[test]
    fn cargo_config_compiler_uses_nearest_directory_and_legacy_file_precedence() {
        let root = tempfile::tempdir().expect("temporary directory");
        let work_dir = root.path().join("project/crate");
        let nearest = work_dir.join(".cargo");
        let parent = root.path().join("project/.cargo");
        std::fs::create_dir_all(&nearest).expect("nearest config directory");
        std::fs::create_dir_all(&parent).expect("parent config directory");
        std::fs::write(
            parent.join("config.toml"),
            "[build]\nrustc = \"parent-rustc\"\n",
        )
        .expect("parent config");
        std::fs::write(
            nearest.join("config.toml"),
            "[build]\nrustc = \"toml-rustc\"\n",
        )
        .expect("nearest TOML config");
        std::fs::write(
            nearest.join("config"),
            "[build]\nrustc = \"legacy-rustc\"\n",
        )
        .expect("nearest legacy config");
        let configs = cargo_config_digests(&work_dir, None).expect("config digests");
        assert_eq!(
            cargo_config_rustc(&configs).expect("configured compiler"),
            Some(OsString::from("legacy-rustc"))
        );
    }

    #[test]
    fn legacy_config_without_rustc_hides_same_directory_toml_config() {
        let root = tempfile::tempdir().expect("temporary directory");
        let work_dir = root.path().join("project/crate");
        let nearest = work_dir.join(".cargo");
        let parent = root.path().join("project/.cargo");
        std::fs::create_dir_all(&nearest).expect("nearest config directory");
        std::fs::create_dir_all(&parent).expect("parent config directory");
        std::fs::write(nearest.join("config"), "[net]\noffline = true\n")
            .expect("nearest legacy config");
        std::fs::write(
            nearest.join("config.toml"),
            "[build]\nrustc = \"ignored-rustc\"\n",
        )
        .expect("ignored TOML config");
        std::fs::write(
            parent.join("config.toml"),
            "[build]\nrustc = \"parent-rustc\"\n",
        )
        .expect("parent config");
        let configs = cargo_config_digests(&work_dir, None).expect("config digests");
        assert_eq!(
            cargo_config_rustc(&configs).expect("configured compiler"),
            Some(OsString::from("parent-rustc"))
        );
    }

    #[test]
    fn cargo_config_compiler_with_unresolved_relative_path_disables_fingerprint() {
        let root = tempfile::tempdir().expect("temporary directory");
        let config_dir = root.path().join(".cargo");
        std::fs::create_dir_all(&config_dir).expect("config directory");
        std::fs::write(
            config_dir.join("config.toml"),
            "[build]\nrustc = \"tools/rustc\"\n",
        )
        .expect("config");
        let configs = cargo_config_digests(root.path(), None).expect("config digests");
        assert!(matches!(
            cargo_config_rustc(&configs),
            Err(FingerprintError::CargoConfig { reason, .. })
                if reason.contains("relative `build.rustc` paths")
        ));
    }

    #[test]
    fn cargo_config_override_detection_stops_at_argument_separator() {
        assert!(super::has_cargo_config_override(&[
            "cargo".to_owned(),
            "check".to_owned(),
            "--config".to_owned(),
            "settings.toml".to_owned(),
        ]));
        assert!(super::has_cargo_config_override(&[
            "/usr/bin/cargo".to_owned(),
            "--config=build.rustc=rustc".to_owned(),
        ]));
        assert!(!super::has_cargo_config_override(&[
            "python3".to_owned(),
            "--config".to_owned(),
            "settings.toml".to_owned(),
        ]));
        assert!(!super::has_cargo_config_override(&[
            "cargo".to_owned(),
            "run".to_owned(),
            "--".to_owned(),
            "--config".to_owned(),
        ]));
        assert!(super::has_cargo_config_override(&[
            "cargo".to_owned(),
            "+nightly".to_owned(),
            "--quiet".to_owned(),
            "-C".to_owned(),
            "nested".to_owned(),
            "check".to_owned(),
        ]));
        assert!(super::has_cargo_config_override(&[
            "cargo".to_owned(),
            "+nightly".to_owned(),
            "--locked".to_owned(),
            "-Cnested".to_owned(),
            "check".to_owned(),
        ]));
        assert!(!super::has_cargo_config_override(&[
            "cargo".to_owned(),
            "check".to_owned(),
            "--".to_owned(),
            "-Cnested".to_owned(),
        ]));
        assert!(!super::has_cargo_config_override(&[
            "rustup".to_owned(),
            "run".to_owned(),
            "nightly".to_owned(),
            "cargo".to_owned(),
            "-C".to_owned(),
            "nested".to_owned(),
        ]));
    }

    #[cfg(unix)]
    #[test]
    fn a_compiler_that_cannot_report_its_host_yields_no_fingerprint_unless_absent() {
        use std::time::{Duration, Instant};

        use super::{FingerprintError, probe_rustc};

        let directory = tempfile::tempdir().expect("temporary directory");
        let deadline = Duration::from_secs(10);
        let missing = directory.path().join("missing-rustc");
        let absent = probe_rustc(directory.path(), missing.as_os_str(), deadline)
            .expect("a missing compiler fingerprints as absent");
        assert_eq!(
            absent,
            (
                "absent".to_owned(),
                "absent".to_owned(),
                "absent".to_owned()
            )
        );
        let not_executable = directory.path().join("not-executable");
        std::fs::write(&not_executable, "release: 1.92.0\n").expect("plain file");
        assert!(matches!(
            probe_rustc(directory.path(), not_executable.as_os_str(), deadline),
            Err(FingerprintError::Run { .. })
        ));

        let fake = |name: &str, body: &str| {
            let path = directory.path().join(name);
            gitmonger_fixtures::write_executable(&path, format!("#!/bin/sh\n{body}\n").as_bytes())
                .expect("fake compiler");
            path
        };
        let no_host = fake("no-host", "printf 'release: 1.92.0\\ncommit-hash: c\\n'");
        assert!(matches!(
            probe_rustc(directory.path(), no_host.as_os_str(), deadline),
            Err(FingerprintError::MissingLine { key: "host", .. })
        ));
        let no_commit_hash = fake("no-commit-hash", "printf 'host: h\\nrelease: 1.92.0\\n'");
        assert!(matches!(
            probe_rustc(directory.path(), no_commit_hash.as_os_str(), deadline),
            Err(FingerprintError::MissingLine {
                key: "commit-hash",
                ..
            })
        ));
        let failing = fake("failing", "printf 'host: h\\nrelease: 1.92.0\\n'; exit 1");
        assert!(matches!(
            probe_rustc(directory.path(), failing.as_os_str(), deadline),
            Err(FingerprintError::Failed { .. })
        ));
        let verbose = fake(
            "verbose",
            "printf 'host: h\\nrelease: 1.92.0\\n'; head -c 5000 /dev/zero",
        );
        assert!(matches!(
            probe_rustc(directory.path(), verbose.as_os_str(), deadline),
            Err(FingerprintError::Oversized { .. })
        ));
        let slow = fake("slow", "sleep 30");
        let started = Instant::now();
        assert!(matches!(
            probe_rustc(
                directory.path(),
                slow.as_os_str(),
                Duration::from_millis(300)
            ),
            Err(FingerprintError::TimedOut { .. })
        ));
        assert!(started.elapsed() < Duration::from_secs(10));

        let valid = fake(
            "valid",
            "printf 'host: test-host\\ncommit-hash: unknown\\nrelease: 0.0.0-test\\n'",
        );
        assert_eq!(
            probe_rustc(directory.path(), valid.as_os_str(), deadline).expect("fingerprint"),
            (
                "0.0.0-test".to_owned(),
                "unknown".to_owned(),
                "test-host".to_owned()
            )
        );
    }

    fn success_status() -> ProcessStatus {
        ProcessStatus {
            code: Some(0),
            success: true,
            signal: None,
        }
    }
}
