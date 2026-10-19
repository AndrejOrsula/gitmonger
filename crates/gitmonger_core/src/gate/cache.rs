//! Bounded, versioned payloads for repository-local gate notes.
//!
//! The VCS layer owns the note object and its tree key.  This module owns the
//! bytes stored in that note, including the source evidence needed to decide
//! whether a later cache hit still covers the current unit, and the host
//! fingerprint that scopes a note to the toolchain and build environment that
//! produced it.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::process::{MAX_CAPTURE_BYTES, ProcessResult, ProcessStatus};
use crate::process as supervisor;

/// Version of the gate-note payload understood by this crate.
pub const CACHE_VERSION: u32 = 3;

/// Maximum length of the `rustc -vV` release and host values in a
/// [`HostFingerprint`].
pub const MAX_FINGERPRINT_FIELD_BYTES: usize = 256;

/// Wall-clock limit for the `rustc -vV` probe behind [`host_fingerprint`].
const RUSTC_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bytes retained from each output stream of the `rustc -vV` probe.
const RUSTC_PROBE_OUTPUT_LIMIT: usize = 4 * 1024;

/// Release and host recorded when the compiler is not installed.
const ABSENT_COMPILER: &str = "absent";

/// Environment variables covered by [`HostFingerprint::build_env_sha256`] in
/// addition to every variable that starts with [`BUILD_ENV_PREFIX`].
const BUILD_ENV_VARIABLES: [&str; 4] = [
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
];

/// Prefix of the Cargo `build.*` configuration environment variables covered
/// by [`HostFingerprint::build_env_sha256`].
const BUILD_ENV_PREFIX: &str = "CARGO_BUILD_";

/// Domain separator of the build-environment digest encoding.
const BUILD_ENV_DOMAIN: &[u8] = b"gitmonger-gate-build-env-v1\0";

/// Maximum serialized size of one gate-note payload.
pub const MAX_NOTE_BYTES: usize = 8 * 1024 * 1024;

const MAX_EVIDENCE_ENTRIES: usize = 100_000;
const MAX_SOURCES_PER_EVIDENCE: usize = 100_000;
const MAX_TOTAL_SOURCES: usize = 100_000;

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
/// so a verdict produced under one compiler release, host triple or set of
/// build-flag variables is not reused where they differ. Cargo configuration
/// files, `LD_PRELOAD`, locale and other tools are not covered.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostFingerprint {
    /// Value of the `release:` line printed by `rustc -vV`.
    pub rustc_release: String,
    /// Value of the `host:` line printed by `rustc -vV`.
    pub rustc_host: String,
    /// Lowercase hexadecimal SHA-256 of the names and values of `RUSTFLAGS`,
    /// `CARGO_ENCODED_RUSTFLAGS`, `RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER`
    /// and every `CARGO_BUILD_*` variable, sorted by name and value.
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
    #[error("`{program} -vV` printed more than {RUSTC_PROBE_OUTPUT_LIMIT} bytes")]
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
        /// Key of the absent, repeated or invalid line.
        key: &'static str,
    },
    /// The build environment could not be digested.
    #[error("could not digest the build environment: {reason}")]
    Environment {
        /// Resource or hashing failure.
        reason: String,
    },
}

/// Fingerprint the toolchain and build environment that a gate started in
/// `work_dir` inherits.
///
/// The compiler is the one Cargo selects from the environment: `RUSTC`, else
/// `CARGO_BUILD_RUSTC`, else `rustc` from `PATH`. It runs once per call as
/// `<compiler> -vV`, directly and under the bounded supervisor: from
/// `work_dir`, so a `rust-toolchain.toml` override applies as it does for the
/// gate, with the inherited environment, a null standard input, a ten-second
/// deadline, 4 KiB output captures and its own process group.
///
/// # Errors
///
/// Returns an error when the compiler cannot run, is interrupted, does not exit
/// successfully within the deadline, prints more than 4 KiB, or does not print
/// exactly one valid `release:` and `host:` line, or when the environment
/// cannot be digested. Callers must then treat every note as a cache miss. A
/// compiler that is not installed is not an error: both fields read `absent`,
/// so notes recorded without a compiler match only while it stays absent.
pub fn host_fingerprint(work_dir: &Path) -> Result<HostFingerprint, FingerprintError> {
    let build_env_sha256 = build_env_digest(std::env::vars_os())?;
    let program = rustc_program(
        std::env::var_os("RUSTC"),
        std::env::var_os("CARGO_BUILD_RUSTC"),
    );
    let (rustc_release, rustc_host) = probe_rustc(work_dir, &program, RUSTC_PROBE_TIMEOUT)?;
    Ok(HostFingerprint {
        rustc_release,
        rustc_host,
        build_env_sha256,
    })
}

fn rustc_program(rustc: Option<OsString>, cargo_build_rustc: Option<OsString>) -> OsString {
    [rustc, cargo_build_rustc]
        .into_iter()
        .flatten()
        .find(|program| !program.is_empty())
        .unwrap_or_else(|| OsString::from("rustc"))
}

fn probe_rustc(
    work_dir: &Path,
    program: &OsStr,
    deadline: Duration,
) -> Result<(String, String), FingerprintError> {
    let name = || program.to_string_lossy().into_owned();
    let mut command = Command::new(program);
    command
        .arg("-vV")
        .current_dir(work_dir)
        .stdin(Stdio::null());
    let options = supervisor::Options {
        deadline: Some(deadline),
        interruptible: true,
        ..supervisor::Options::new(RUSTC_PROBE_OUTPUT_LIMIT, RUSTC_PROBE_OUTPUT_LIMIT)
    };
    let outcome = match supervisor::run(command, &options) {
        Ok(outcome) => outcome,
        // A host without the compiler still fingerprints: its notes match only
        // while the compiler stays absent, so non-Rust gates keep the cache.
        Err(supervisor::Error::Spawn { source }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok((ABSENT_COMPILER.to_owned(), ABSENT_COMPILER.to_owned()));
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

/// Return the `release:` and `host:` values of `rustc -vV` output, or the key
/// of the first line that is absent, repeated or invalid.
fn parse_rustc_version(stdout: &[u8]) -> Result<(String, String), &'static str> {
    let mut release = None;
    let mut host = None;
    for line in stdout.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let (slot, key, value) = if let Some(value) = line.strip_prefix(b"release: ") {
            (&mut release, "release", value)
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
    let host = host.and_then(fingerprint_field).ok_or("host")?;
    Ok((release, host))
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

/// Digest the build-flag variables among `variables`, independent of order.
///
/// Each selected variable contributes its name and value, each prefixed with
/// its length, after sorting by name and then value. Names are compared in
/// upper case on Windows, where environment names are case-insensitive.
fn build_env_digest(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<String, FingerprintError> {
    let resources = || FingerprintError::Environment {
        reason: "could not reserve the build environment".to_owned(),
    };
    let mut selected = Vec::new();
    for (name, value) in variables {
        let name = if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name
        };
        if is_build_env_variable(&name) {
            selected.try_reserve(1).map_err(|_| resources())?;
            selected.push((name, value));
        }
    }
    selected.sort_unstable();

    let mut encoded = Vec::new();
    append_bytes(&mut encoded, BUILD_ENV_DOMAIN).map_err(|()| resources())?;
    for (name, value) in &selected {
        for part in [name.as_encoded_bytes(), value.as_encoded_bytes()] {
            let length = u64::try_from(part.len()).map_err(|_| resources())?;
            append_bytes(&mut encoded, &length.to_le_bytes()).map_err(|()| resources())?;
            append_bytes(&mut encoded, part).map_err(|()| resources())?;
        }
    }
    gitmonger_vcs::hash::sha256([encoded.as_slice()]).map_err(|error| {
        FingerprintError::Environment {
            reason: error.to_string(),
        }
    })
}

fn is_build_env_variable(name: &OsStr) -> bool {
    let name = name.as_encoded_bytes();
    name.starts_with(BUILD_ENV_PREFIX.as_bytes())
        || BUILD_ENV_VARIABLES
            .iter()
            .any(|variable| name == variable.as_bytes())
}

fn append_bytes(output: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ()> {
    output.try_reserve(bytes.len()).map_err(|_| ())?;
    output.extend_from_slice(bytes);
    Ok(())
}

/// Construct a version-three cache entry.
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
/// Returns a descriptive error when the entry is not a version-three payload,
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
/// Malformed, unknown-version (including version-two), oversized, invalid,
/// differently keyed, or other-host payloads are cache misses.  The caller
/// must still compare the returned source evidence with the current unit
/// before treating the result as a hit.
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
    if entry.evidence.len() > MAX_EVIDENCE_ENTRIES {
        return Err(format!(
            "gate cache contains more than {MAX_EVIDENCE_ENTRIES} evidence entries"
        ));
    }

    let mut total_sources = 0_usize;
    let mut total_text_bytes = entry.argv_hash.len();
    for field in [
        &entry.host.rustc_release,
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
        if evidence.sources.len() > MAX_SOURCES_PER_EVIDENCE {
            return Err(format!(
                "one gate cache evidence entry contains more than {MAX_SOURCES_PER_EVIDENCE} sources"
            ));
        }
        if evidence.negative_paths.len() > MAX_SOURCES_PER_EVIDENCE {
            return Err(format!(
                "one gate cache evidence entry contains more than {MAX_SOURCES_PER_EVIDENCE} negative paths"
            ));
        }
        total_sources = total_sources
            .checked_add(evidence.sources.len())
            .ok_or_else(|| "gate cache source count overflow".to_owned())?;
        if total_sources > MAX_TOTAL_SOURCES {
            return Err(format!(
                "gate cache contains more than {MAX_TOTAL_SOURCES} sources"
            ));
        }
        for source in &evidence.sources {
            validate_source_path(source)?;
            add_text_bytes(&mut total_text_bytes, source.len())?;
        }
        total_sources = total_sources
            .checked_add(evidence.negative_paths.len())
            .ok_or_else(|| "gate cache path count overflow".to_owned())?;
        if total_sources > MAX_TOTAL_SOURCES {
            return Err(format!(
                "gate cache contains more than {MAX_TOTAL_SOURCES} paths"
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
        CACHE_VERSION, HostFingerprint, MAX_FINGERPRINT_FIELD_BYTES, MAX_NOTE_BYTES,
        SourceEvidence, build_env_digest, decode, encode, new, parse_rustc_version, rustc_program,
        valid_hash,
    };
    use crate::gate::process::{MAX_CAPTURE_BYTES, ProcessResult, ProcessStatus};

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const ENV_HASH: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn host() -> HostFingerprint {
        HostFingerprint {
            rustc_release: "1.92.0".to_owned(),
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
        assert!(decode(br#"{"version":1,"argv_hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","date":0,"result":{},"evidence":[],"extra":true}"#, HASH, &host()).is_none());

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
            bytes.ok().as_deref().is_some_and(|bytes| decode(
                bytes,
                "f".repeat(64).as_str(),
                &host()
            )
            .is_none())
        );

        let mut unknown_version = serde_json::to_value(&entry).unwrap_or_default();
        if let Some(object) = unknown_version.as_object_mut() {
            object.insert("version".to_owned(), serde_json::json!(CACHE_VERSION + 1));
        }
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
        let mut value = serde_json::to_value(entry).unwrap_or_default();
        if let Some(object) = value.as_object_mut() {
            object.insert("version".to_owned(), serde_json::json!(1));
        }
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
        let bytes = encode(&entry).expect("version-three note");
        assert_eq!(decode(&bytes, HASH, &host()), Some(entry));

        for other in [
            HostFingerprint {
                rustc_release: "1.93.0".to_owned(),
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

        // The version-two wire format is version three without `host`.
        value
            .as_object_mut()
            .expect("entry object")
            .remove("host")
            .expect("host fingerprint field");
        let v2 = serde_json::to_vec(&value).expect("version-two note");
        assert!(decode(&v2, HASH, &host()).is_none());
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

    #[test]
    fn build_env_digest_is_order_independent_and_covers_only_build_variables() {
        let forward = variables(&[
            ("RUSTFLAGS", "-Ctarget-cpu=native"),
            ("CARGO_BUILD_JOBS", "4"),
            ("RUSTC_WRAPPER", "sccache"),
            ("CARGO_BUILD_TARGET", "x86_64-unknown-linux-gnu"),
            ("HOME", "/fixture/home"),
        ]);
        let digest = build_env_digest(forward.clone()).expect("digest");
        assert!(valid_hash(&digest));
        let mut reversed = forward.clone();
        reversed.reverse();
        assert_eq!(build_env_digest(reversed).expect("digest"), digest);
        let mut rotated = forward.clone();
        rotated.rotate_left(2);
        assert_eq!(build_env_digest(rotated).expect("digest"), digest);

        let mut unrelated = forward.clone();
        unrelated.retain(|(name, _)| name != "HOME");
        unrelated.extend(variables(&[
            ("LD_PRELOAD", "/opt/lib.so"),
            ("CARGO_TARGET_DIR", "/tmp/target"),
            ("LC_ALL", "C"),
        ]));
        assert_eq!(build_env_digest(unrelated).expect("digest"), digest);

        for name in [
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_JOBS",
            "CARGO_BUILD_RUSTC",
        ] {
            let mut changed = forward.clone();
            changed.retain(|(existing, _)| existing != name);
            changed.push((OsString::from(name), OsString::from("changed")));
            assert_ne!(build_env_digest(changed).expect("digest"), digest, "{name}");
        }

        assert_ne!(
            build_env_digest(variables(&[("CARGO_BUILD_A", "BC")])).expect("digest"),
            build_env_digest(variables(&[("CARGO_BUILD_AB", "C")])).expect("digest"),
        );
        assert_ne!(
            build_env_digest(Vec::new()).expect("digest"),
            build_env_digest(variables(&[("RUSTFLAGS", "")])).expect("digest"),
        );
    }

    #[test]
    fn rustc_version_needs_one_valid_release_and_host_line() {
        let output = b"rustc 1.92.0 (ded5c06cf 2025-12-08)\nbinary: rustc\n\
            commit-hash: ded5c06cf21d2b93bffd5d884aa6e96934ee4234\n\
            commit-date: 2025-12-08\nhost: x86_64-unknown-linux-gnu\n\
            release: 1.92.0\nLLVM version: 21.1.3\n";
        let expected = Ok(("1.92.0".to_owned(), "x86_64-unknown-linux-gnu".to_owned()));
        assert_eq!(parse_rustc_version(output), expected);
        assert_eq!(
            parse_rustc_version(b"host: x86_64-unknown-linux-gnu\r\nrelease: 1.92.0\r\n"),
            expected
        );

        assert_eq!(parse_rustc_version(b""), Err("release"));
        assert_eq!(parse_rustc_version(b"rustc 1.92.0\n"), Err("release"));
        assert_eq!(parse_rustc_version(b"release: 1.92.0\n"), Err("host"));
        assert_eq!(parse_rustc_version(b"host: h\n"), Err("release"));
        assert_eq!(
            parse_rustc_version(b"release: 1.92.0\nrelease: 1.93.0\nhost: h\n"),
            Err("release")
        );
        assert_eq!(
            parse_rustc_version(b"release: 1.92.0\nhost: h\nhost: h\n"),
            Err("host")
        );
        assert_eq!(parse_rustc_version(b"release: \nhost: h\n"), Err("release"));
        assert_eq!(
            parse_rustc_version(b"release: 1.92 0\nhost: h\n"),
            Err("release")
        );
        assert_eq!(
            parse_rustc_version(b"release: 1.92.0\nhost: \xff\n"),
            Err("host")
        );
        let long = format!(
            "release: {}\nhost: h\n",
            "1".repeat(MAX_FINGERPRINT_FIELD_BYTES + 1)
        );
        assert_eq!(parse_rustc_version(long.as_bytes()), Err("release"));
    }

    #[test]
    fn compiler_follows_cargo_environment_precedence() {
        let rustc = Some(OsString::from("/opt/a/rustc"));
        let build = Some(OsString::from("/opt/b/rustc"));
        assert_eq!(rustc_program(rustc.clone(), build.clone()), "/opt/a/rustc");
        assert_eq!(rustc_program(None, build.clone()), "/opt/b/rustc");
        assert_eq!(rustc_program(Some(OsString::new()), build), "/opt/b/rustc");
        assert_eq!(rustc_program(None, None), "rustc");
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
        assert_eq!(absent, ("absent".to_owned(), "absent".to_owned()));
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
        let no_host = fake("no-host", "printf 'release: 1.92.0\\n'");
        assert!(matches!(
            probe_rustc(directory.path(), no_host.as_os_str(), deadline),
            Err(FingerprintError::MissingLine { key: "host", .. })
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

        let valid = fake("valid", "printf 'host: test-host\\nrelease: 0.0.0-test\\n'");
        assert_eq!(
            probe_rustc(directory.path(), valid.as_os_str(), deadline).expect("fingerprint"),
            ("0.0.0-test".to_owned(), "test-host".to_owned())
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
