use gitmonger_vcs::{BackendError, RefValue, VcsBackend};
#[cfg(test)]
use std::error::Error;
#[cfg(test)]
use std::process::Stdio;

#[cfg(test)]
use gitmonger_fixtures::GitRepository;

use super::limits::MAX_PROVENANCE_COMMITS;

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
    repository: &GitRepository,
    prefix: &str,
    count: usize,
    oid: &str,
) -> Result<(), Box<dyn Error>> {
    use std::fmt::Write as _;
    use std::io::Write as _;

    let mut input = String::new();
    for slot in 1..=count {
        writeln!(input, "create {prefix}{slot} {oid}")?;
    }
    let mut child = repository
        .command()
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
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
