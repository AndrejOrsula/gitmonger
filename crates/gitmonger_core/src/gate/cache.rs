//! Bounded, versioned payloads for repository-local gate notes.
//!
//! The VCS layer owns the note object and its tree key.  This module owns only
//! the bytes stored in that note, including the source evidence needed to
//! decide whether a later cache hit still covers the current unit.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::process::{MAX_CAPTURE_BYTES, ProcessResult, ProcessStatus};

/// Version of the gate-note payload understood by this crate.
pub const CACHE_VERSION: u32 = 2;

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

/// Construct a version-two cache entry.
#[must_use]
pub fn new(
    hash: String,
    date: i64,
    result: ProcessResult,
    evidence: Vec<SourceEvidence>,
) -> CacheEntry {
    CacheEntry {
        version: CACHE_VERSION,
        argv_hash: hash,
        date,
        result,
        evidence,
    }
}

/// Serialize and validate one gate-note payload.
///
/// # Errors
///
/// Returns a descriptive error when the entry is not a version-two payload,
/// contains an invalid gate identity, status, output capture, source path, or
/// evidence bound, or serializes beyond [`MAX_NOTE_BYTES`].
pub fn encode(entry: &CacheEntry) -> Result<Vec<u8>, String> {
    validate_entry(entry)?;
    let bytes = serde_json::to_vec(entry)
        .map_err(|error| format!("could not encode gate cache: {error}"))?;
    if bytes.len() > MAX_NOTE_BYTES {
        return Err(format!("gate cache payload exceeds {MAX_NOTE_BYTES} bytes"));
    }
    Ok(bytes)
}

/// Decode a gate-note payload for the expected gate identity.
///
/// Malformed, unknown-version, oversized, invalid, or differently keyed
/// payloads are cache misses.  The caller must still compare the returned
/// source evidence with the current unit before treating the result as a hit.
#[must_use]
pub fn decode(bytes: &[u8], expected_hash: &str) -> Option<CacheEntry> {
    if bytes.len() > MAX_NOTE_BYTES || !valid_hash(expected_hash) {
        return None;
    }
    let entry = serde_json::from_slice::<CacheEntry>(bytes).ok()?;
    if entry.argv_hash != expected_hash {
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
    validate_process_result(&entry.result)?;
    if entry.evidence.len() > MAX_EVIDENCE_ENTRIES {
        return Err(format!(
            "gate cache contains more than {MAX_EVIDENCE_ENTRIES} evidence entries"
        ));
    }

    let mut total_sources = 0_usize;
    let mut total_text_bytes = entry.argv_hash.len();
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

    use super::{CACHE_VERSION, MAX_NOTE_BYTES, SourceEvidence, decode, encode, new};
    use crate::gate::process::{MAX_CAPTURE_BYTES, ProcessResult, ProcessStatus};

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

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
            1_700_000_000,
            result(success_status()),
            vec![evidence()],
        );
        let bytes = encode(&entry);
        assert!(bytes.is_ok());
        let decoded = bytes.ok().and_then(|bytes| decode(&bytes, HASH));
        assert_eq!(decoded, Some(entry));
    }

    #[test]
    fn rejects_malformed_unknown_and_hash_mismatch() {
        assert!(decode(b"{", HASH).is_none());
        assert!(decode(br#"{"version":1,"argv_hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","date":0,"result":{},"evidence":[],"extra":true}"#, HASH).is_none());

        let entry = new(HASH.to_owned(), 0, result(success_status()), Vec::new());
        let bytes = encode(&entry);
        assert!(bytes.is_ok());
        assert!(
            bytes
                .ok()
                .as_deref()
                .is_some_and(|bytes| decode(bytes, "f".repeat(64).as_str()).is_none())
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
                .is_some_and(|bytes| decode(bytes, HASH).is_none())
        );
    }

    #[test]
    fn version_one_notes_are_cache_misses() {
        let entry = new(
            HASH.to_owned(),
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
                .is_some_and(|bytes| decode(bytes, HASH).is_none())
        );
    }

    #[test]
    fn accepts_raw_nonzero_status_but_rejects_inconsistent_status() {
        let failed = new(
            HASH.to_owned(),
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
        let decoded = bytes.ok().and_then(|bytes| decode(&bytes, HASH));
        assert_eq!(decoded, Some(failed));

        let inconsistent = new(
            HASH.to_owned(),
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
        assert!(decode(&vec![b' '; MAX_NOTE_BYTES + 1], HASH).is_none());

        let oversized = new(
            HASH.to_owned(),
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
        let bad_hash = new("A".repeat(64), 0, result(success_status()), Vec::new());
        assert!(encode(&bad_hash).is_err());
        let bad_hash = new(
            "not-a-hash".to_owned(),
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
            0,
            result(success_status()),
            vec![evidence(), evidence()],
        );
        assert!(encode(&entry).is_err());
    }

    fn success_status() -> ProcessStatus {
        ProcessStatus {
            code: Some(0),
            success: true,
            signal: None,
        }
    }
}
