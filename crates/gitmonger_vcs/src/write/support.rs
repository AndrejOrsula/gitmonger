//! Shared validation and resource accounting for write operations.

use crate::inspect::TreeEntry;
use crate::limits::MAX_COMMIT_BYTES;
use gix::objs::Commit;

use super::{BackendError, CommitSpec};

pub(super) fn ref_limit_error(prefix: &str, limit: usize) -> BackendError {
    BackendError::new(
        "repo.resources",
        format!("more than {limit} references exist under `{prefix}`; the limit is {limit}"),
    )
}

pub(super) fn serialized_tree_entry_bytes(
    tree: &str,
    name: &str,
    entry: &TreeEntry,
) -> Result<usize, BackendError> {
    let oid_bytes = match entry.oid.len() {
        40 if entry.oid.bytes().all(|byte| byte.is_ascii_hexdigit()) => 20,
        64 if entry.oid.bytes().all(|byte| byte.is_ascii_hexdigit()) => 32,
        length
            if length > 0
                && length % 2 == 0
                && entry.oid.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            length / 2
        }
        _ => {
            return Err(BackendError::new(
                "repo.invalid_object",
                format!(
                    "tree `{tree}` entry `{name}` has an invalid object id `{}`",
                    entry.oid
                ),
            ));
        }
    };
    let mut mode = entry.mode;
    let mut mode_bytes = 1usize;
    while mode >= 8 {
        mode /= 8;
        mode_bytes = mode_bytes
            .checked_add(1)
            .ok_or_else(|| BackendError::new("repo.resources", "tree mode size overflowed"))?;
    }
    mode_bytes
        .checked_add(1)
        .and_then(|bytes| bytes.checked_add(name.len()))
        .and_then(|bytes| bytes.checked_add(1))
        .and_then(|bytes| bytes.checked_add(oid_bytes))
        .ok_or_else(|| {
            BackendError::new(
                "repo.resources",
                format!("tree `{tree}` entry accounting overflowed"),
            )
        })
}

pub(super) fn resource_error(message: impl Into<String>) -> BackendError {
    BackendError::new("repo.resources", message)
}

/// Whether `name` is a commit signature header, `gpgsig` or `gpgsig-sha256`,
/// compared ASCII case-insensitively as core compares it.
///
/// Every write path that drops, admits, counts or compares signature headers
/// uses this one predicate, so a mixed-case name from decoded source headers
/// or [`CommitSpec::extra_headers`] is never kept beside a fresh signature.
pub(super) fn is_signature_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("gpgsig") || name.eq_ignore_ascii_case("gpgsig-sha256")
}

/// Reject a commit whose known text alone exceeds [`MAX_COMMIT_BYTES`], before
/// it is copied into a commit object, serialized or handed to a signer.
pub(super) fn ensure_commit_input(spec: &CommitSpec) -> Result<(), BackendError> {
    let identities = [&spec.author, &spec.committer]
        .into_iter()
        .flat_map(|identity| [identity.name.len(), identity.email.len()]);
    let headers = spec
        .extra_headers
        .iter()
        .filter(|(name, _)| !is_signature_header(name))
        .flat_map(|(name, value)| [name.len(), value.len()]);
    let bytes = std::iter::once(spec.message.len())
        .chain(identities)
        .chain(headers)
        .fold(0_u64, |total, length| {
            total.saturating_add(u64::try_from(length).unwrap_or(u64::MAX))
        });
    if bytes > MAX_COMMIT_BYTES {
        return Err(resource_error(format!(
            "commit message, identities and headers have {bytes} bytes; limit is {MAX_COMMIT_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Reject a serialized commit payload that the read side's
/// [`MAX_COMMIT_BYTES`] header check would refuse.
pub(super) fn ensure_commit_bytes(commit: &Commit, what: &str) -> Result<(), BackendError> {
    let bytes = gix::objs::WriteTo::size(commit);
    if bytes > MAX_COMMIT_BYTES {
        return Err(resource_error(format!(
            "{what} has {bytes} bytes; limit is {MAX_COMMIT_BYTES} bytes"
        )));
    }
    Ok(())
}
