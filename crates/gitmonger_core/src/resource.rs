//! Core's resource limits and the shared accounting that enforces them.
//!
//! [`limits`] defines every core limit and is re-exported as
//! `gitmonger_core::limits`. This module also bounds retained commit metadata,
//! administrative reference inventories and plan assignments.

pub mod limits;

use gitmonger_vcs::{BackendError, CommitRecord, RefValue, Signature, VcsBackend};

use self::limits::{
    MAX_COMMIT_OBJECT_BYTES, MAX_PLAN_ASSIGNMENTS, MAX_PLAN_PATH_BYTES, MAX_PROVENANCE_COMMITS,
    MAX_RETAINED_COMMIT_BYTES,
};

/// Read the refs under one gitmonger prefix, refusing more than
/// [`MAX_PROVENANCE_COMMITS`] with `repo.resources` so a backlog of stale
/// slots cannot make an inventory grow without bound.
pub(crate) fn gitmonger_refs<B: VcsBackend + ?Sized>(
    backend: &B,
    prefix: &str,
) -> Result<Vec<RefValue>, BackendError> {
    backend.refs_bounded(prefix, MAX_PROVENANCE_COMMITS)
}

/// Refuse to add a ref under the gitmonger prefix `prefix` once it already
/// holds [`MAX_PROVENANCE_COMMITS`] refs, so the inventories that `backups`,
/// prune and `undo` read stay within their limit after the write. Symbolic
/// refs count toward the limit, as they do for the inventories.
pub(crate) fn ensure_gitmonger_ref_room<B: VcsBackend + ?Sized>(
    backend: &B,
    prefix: &str,
) -> Result<(), BackendError> {
    const ROOM_LIMIT: usize = MAX_PROVENANCE_COMMITS - 1;
    match backend.refs_bounded(prefix, ROOM_LIMIT) {
        Ok(_) => Ok(()),
        Err(error) if error.code() == "repo.resources" => Err(BackendError::new(
            "repo.resources",
            format!(
                "`{prefix}` already holds {MAX_PROVENANCE_COMMITS} or more references, the limit; prune stale slots with `gitmonger backups --prune --apply` first"
            ),
        )),
        Err(error) => Err(error),
    }
}

/// Create refs `<prefix>1` through `<prefix><count>` at `oid` in one Git
/// transaction.
#[cfg(test)]
pub(crate) fn create_numbered_refs(
    repository: &gitmonger_fixtures::GitRepository,
    prefix: &str,
    count: usize,
    oid: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::fmt::Write as _;
    use std::io::Write as _;

    let mut input = String::new();
    for slot in 1..=count {
        writeln!(input, "create {prefix}{slot} {oid}")?;
    }
    let mut child = repository
        .command()
        .args(["update-ref", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("git update-ref stdin was not piped")?
        .write_all(input.as_bytes())?;
    if !child.wait()?.success() {
        return Err("git update-ref --stdin failed".into());
    }
    Ok(())
}

/// Check the borrowed assignments before a checker clones or indexes them.
pub(crate) fn plan_assignment_error(plan: &crate::Plan) -> Option<&'static str> {
    plan_assignment_error_with_limits(plan, MAX_PLAN_ASSIGNMENTS, MAX_PLAN_PATH_BYTES)
}

fn plan_assignment_error_with_limits(
    plan: &crate::Plan,
    max_assignments: usize,
    max_path_bytes: usize,
) -> Option<&'static str> {
    let mut assignments = 0usize;
    let mut path_bytes = 0usize;
    for unit in &plan.units {
        for path in &unit.paths {
            if let Some(error) = account_plan_assignment(
                &mut assignments,
                &mut path_bytes,
                path.len(),
                max_assignments,
                max_path_bytes,
            ) {
                return Some(error);
            }
        }
        for hunk in &unit.hunks {
            if let Some(error) = account_plan_assignment(
                &mut assignments,
                &mut path_bytes,
                hunk.path.len(),
                max_assignments,
                max_path_bytes,
            ) {
                return Some(error);
            }
        }
    }
    None
}

fn account_plan_assignment(
    assignments: &mut usize,
    path_bytes: &mut usize,
    path_len: usize,
    max_assignments: usize,
    max_path_bytes: usize,
) -> Option<&'static str> {
    let Some(next_assignments) = assignments.checked_add(1) else {
        return Some("plan assignment count overflow");
    };
    *assignments = next_assignments;
    let Some(next_path_bytes) = path_bytes.checked_add(path_len) else {
        return Some("plan assignment path text overflow");
    };
    *path_bytes = next_path_bytes;
    if *assignments > max_assignments || *path_bytes > max_path_bytes {
        const _: () = assert!(
            MAX_PLAN_ASSIGNMENTS == 1_000_000 && MAX_PLAN_PATH_BYTES == 64 * 1024 * 1024,
            "the message below spells the plan assignment limits"
        );
        Some("plan exceeds one million assignments or 64 MiB of assignment path text")
    } else {
        None
    }
}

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

#[cfg(test)]
mod tests {
    use super::plan_assignment_error_with_limits;
    use crate::model::{Hunk, Meta, Plan, Policy, Timestamps, Unit};

    fn plan(paths: &[&str], hunks: &[&str]) -> Plan {
        Plan {
            meta: Meta {
                target: String::from("target"),
                base: String::from("base"),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy::default(),
            units: vec![Unit {
                message: String::from("message"),
                body: None,
                paths: paths.iter().map(|path| String::from(*path)).collect(),
                hunks: hunks
                    .iter()
                    .map(|path| Hunk {
                        path: String::from(*path),
                        index: 1,
                        fingerprint: String::from("12345678"),
                        lines: None,
                    })
                    .collect(),
            }],
        }
    }

    #[test]
    fn assignment_and_path_byte_limits_are_inclusive() {
        let exact = plan(&["ab"], &["c"]);
        assert_eq!(plan_assignment_error_with_limits(&exact, 2, 3), None);
        assert_eq!(
            plan_assignment_error_with_limits(&exact, 1, 3),
            Some("plan exceeds one million assignments or 64 MiB of assignment path text")
        );
        assert_eq!(
            plan_assignment_error_with_limits(&exact, 2, 2),
            Some("plan exceeds one million assignments or 64 MiB of assignment path text")
        );
    }
}
