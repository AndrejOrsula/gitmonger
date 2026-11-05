#![forbid(unsafe_code)]
//! Regressions for refusing revision expressions that walk unbounded history.

use std::error::Error as StdError;
use std::path::PathBuf;

use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{BackendError, Error, GitBackend, Storage, VcsBackend, Writer};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

const HISTORY: usize = 8;
const REFUSED: [&str; 5] = [
    "HEAD~1000001",
    "HEAD~1000000~1",
    "HEAD~1000000^",
    ":/first",
    "HEAD^{/first}",
];

/// A linear history and its commits, oldest first.
fn history() -> Result<(GitRepository, Vec<String>)> {
    let repository = GitRepository::new()?;
    let mut commits = Vec::new();
    for index in 0..HISTORY {
        repository.write_file("file.txt", format!("{index}\n").as_bytes())?;
        repository.add_all()?;
        let seconds = 1_700_000_000 + i64::try_from(index)?;
        let subject = if index == 0 { "first" } else { "next" };
        commits.push(repository.commit_at(subject, seconds)?);
    }
    repository.git(&["tag", "v1", &commits[1]])?;
    Ok((repository, commits))
}

/// Require a refusal with `repo.resources`.
fn require_resources(result: std::result::Result<(), BackendError>, revision: &str) -> Result {
    match result {
        Err(error) if error.code() == "repo.resources" => Ok(()),
        other => Err(format!("{revision} returned {other:?}").into()),
    }
}

/// Require a failure that is not a resource refusal.
fn require_ordinary_failure(writer: &Writer, revision: &str) -> Result {
    match writer.read_commit(revision) {
        Err(error) if error.code() != "repo.resources" => Ok(()),
        other => Err(format!("{revision} returned {other:?}").into()),
    }
}

#[test]
fn inspection_refuses_expensive_revisions_with_a_resource_error() -> Result {
    let (repository, _) = history()?;
    let backend = GitBackend::open(repository.path())?;
    for revision in REFUSED {
        match backend.inspect(revision, "auto") {
            Err(Error::Resources { .. }) => {}
            other => return Err(format!("{revision} returned {other:?}").into()),
        }
    }
    Ok(())
}

#[test]
fn writer_refuses_expensive_revisions_at_every_resolver() -> Result {
    let (repository, _) = history()?;
    let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
    let paths = [PathBuf::from("file.txt")];
    for revision in REFUSED {
        require_resources(writer.read_commit(revision).map(drop), revision)?;
        require_resources(writer.restore_tracked(revision, &paths), revision)?;
        require_resources(writer.checkout_tree(revision, "HEAD"), revision)?;
    }
    Ok(())
}

#[test]
fn ordinary_revisions_keep_resolving() -> Result {
    let (repository, commits) = history()?;
    let writer = Writer::open(repository.path(), Storage::Memory)?;
    let head = &commits[HISTORY - 1];
    let parent = &commits[HISTORY - 2];
    for (revision, expected) in [
        ("HEAD", head),
        ("HEAD^0", head),
        ("HEAD^{commit}", head),
        ("HEAD@{0}", head),
        ("HEAD^", parent),
        ("HEAD^1", parent),
        ("HEAD~", parent),
        ("HEAD~1", parent),
        ("HEAD~3~4", &commits[0]),
        ("HEAD^^^^^^^", &commits[0]),
        ("v1", &commits[1]),
        (head[..12].as_ref(), head),
    ] {
        let resolved = writer.read_commit(revision)?.oid;
        if &resolved != expected {
            return Err(format!("{revision} resolved to {resolved}").into());
        }
    }
    Ok(())
}

#[test]
fn a_revision_naming_a_tree_or_blob_is_not_a_commit() -> Result {
    let (repository, _) = history()?;
    let backend = GitBackend::open(repository.path())?;
    let writer = Writer::open(repository.path(), Storage::Memory)?;
    for revision in ["HEAD^{tree}", "HEAD:file.txt"] {
        match backend.inspect(revision, "auto") {
            Err(Error::InvalidRevision { message, .. })
                if message == format!("revision `{revision}` does not identify a commit") => {}
            other => return Err(format!("{revision} returned {other:?}").into()),
        }
        match writer.read_commit(revision) {
            Err(error) if error.to_string().contains("expected commit or tag") => {}
            other => return Err(format!("{revision} returned {other:?}").into()),
        }
    }
    Ok(())
}

#[test]
fn the_step_limit_itself_is_resolved_rather_than_refused() -> Result {
    let (repository, _) = history()?;
    let writer = Writer::open(repository.path(), Storage::Memory)?;
    require_ordinary_failure(&writer, "HEAD~1000000")
}

#[test]
fn a_tree_path_is_not_counted_as_ancestry() -> Result {
    let (repository, _) = history()?;
    let writer = Writer::open(repository.path(), Storage::Memory)?;
    require_ordinary_failure(&writer, "HEAD:file~1000001")
}
