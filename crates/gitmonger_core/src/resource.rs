//! Shared retained commit metadata limits.

use gitmonger_vcs::{CommitRecord, Signature};

pub(crate) const MAX_COMMIT_OBJECT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_RETAINED_COMMIT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_SPLIT_COMMITS: usize = 100_000;
pub(crate) const MAX_PROVENANCE_COMMITS: usize = 4096;

pub(crate) fn copy_text(text: &str) -> Result<String, String> {
    let mut copied = String::new();
    copied
        .try_reserve_exact(text.len())
        .map_err(|error| format!("could not allocate commit text: {error}"))?;
    copied.push_str(text);
    Ok(copied)
}

pub(crate) fn copy_signature(identity: &Signature) -> Result<Signature, String> {
    Ok(Signature {
        name: copy_text(&identity.name)?,
        email: copy_text(&identity.email)?,
        seconds: identity.seconds,
        offset: identity.offset,
    })
}

pub(crate) fn record_bytes(record: &CommitRecord) -> Result<usize, String> {
    metadata_bytes(
        &record.message,
        &record.author,
        &record.committer,
        &record.extra_headers,
        &format!("commit {}", record.oid),
    )
}

pub(crate) fn add_retained(total: &mut usize, bytes: usize) -> Result<(), String> {
    *total = total
        .checked_add(bytes)
        .filter(|total| *total <= MAX_RETAINED_COMMIT_BYTES)
        .ok_or_else(|| {
            format!(
                "verification commit text, identities, and headers exceed {MAX_RETAINED_COMMIT_BYTES} bytes"
            )
        })?;
    Ok(())
}

pub(crate) fn ensure_retained(total: usize, bytes: usize) -> Result<(), String> {
    total
        .checked_add(bytes)
        .filter(|total| *total <= MAX_RETAINED_COMMIT_BYTES)
        .map(|_| ())
        .ok_or_else(|| {
            format!(
                "verification commit text, identities, and headers exceed {MAX_RETAINED_COMMIT_BYTES} bytes"
            )
        })
}

fn metadata_bytes(
    message: &str,
    author: &Signature,
    committer: &Signature,
    extra_headers: &[(String, Vec<u8>)],
    label: &str,
) -> Result<usize, String> {
    let mut bytes = 0usize;
    for length in [
        message.len(),
        author.name.len(),
        author.email.len(),
        committer.name.len(),
        committer.email.len(),
    ] {
        bytes = bytes
            .checked_add(length)
            .filter(|bytes| *bytes <= MAX_COMMIT_OBJECT_BYTES)
            .ok_or_else(|| {
                format!(
                    "{label} retained text and identities exceed {MAX_COMMIT_OBJECT_BYTES} bytes"
                )
            })?;
    }
    for (name, value) in extra_headers {
        bytes = bytes
            .checked_add(name.len())
            .and_then(|bytes| bytes.checked_add(value.len()))
            .filter(|bytes| *bytes <= MAX_COMMIT_OBJECT_BYTES)
            .ok_or_else(|| {
                format!("{label} retained headers exceed {MAX_COMMIT_OBJECT_BYTES} bytes")
            })?;
    }
    Ok(bytes)
}
