#![forbid(unsafe_code)]
//! Regressions for bounding inputs of public entry points that callers can
//! reach without passing through the repository readers' budgets.

use std::error::Error as StdError;
use std::fs;
use std::path::PathBuf;

use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{DiffError, Storage, Writer, line_edits};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

const MAX_PATHS: usize = 100_000;
const MAX_PATH_TEXT: usize = 16 * 1024 * 1024;
const MAX_DIFF_SIDE: usize = 32 * 1024 * 1024;

/// A committed file carrying an uncommitted edit, and a writer for it.
fn dirty_repository() -> Result<(GitRepository, Writer)> {
    let repository = GitRepository::new()?;
    repository.write_file("file.txt", b"committed\n")?;
    repository.add_all()?;
    repository.commit_at("first", 1_700_000_000)?;
    repository.write_file("file.txt", b"edited\n")?;
    let writer = Writer::open(repository.path(), Storage::Persistent)?;
    Ok((repository, writer))
}

fn require_refused_restore(paths: &[PathBuf], detail: &str) -> Result {
    let (repository, mut writer) = dirty_repository()?;
    let Err(error) = writer.restore_tracked("HEAD", paths) else {
        return Err("oversized restore was accepted".into());
    };
    if error.code() != "repo.resources" || !error.to_string().contains(detail) {
        return Err(format!("unexpected refusal: {} {error}", error.code()).into());
    }
    if fs::read(repository.path().join("file.txt"))? != b"edited\n" {
        return Err("a refused restore changed the working copy".into());
    }
    Ok(())
}

#[test]
fn restore_refuses_too_many_paths_before_touching_the_working_copy() -> Result {
    let paths = vec![PathBuf::from("file.txt"); MAX_PATHS + 1];
    require_refused_restore(&paths, "100001 paths")
}

#[test]
fn restore_refuses_too_much_path_text_before_touching_the_working_copy() -> Result {
    let paths = [PathBuf::from("p".repeat(MAX_PATH_TEXT + 1))];
    require_refused_restore(&paths, "path text")
}

#[test]
fn restore_accepts_the_path_count_limit() -> Result {
    let (repository, mut writer) = dirty_repository()?;
    let paths = vec![PathBuf::from("file.txt"); MAX_PATHS];
    writer.restore_tracked("HEAD", &paths)?;
    if fs::read(repository.path().join("file.txt"))? != b"committed\n" {
        return Err("restore did not run".into());
    }
    Ok(())
}

#[test]
fn restore_accepts_the_path_text_limit() -> Result {
    let (_repository, mut writer) = dirty_repository()?;
    let paths = [PathBuf::from("p".repeat(MAX_PATH_TEXT))];
    match writer.restore_tracked("HEAD", &paths) {
        Err(error) if error.to_string().contains("path text") => {
            Err(format!("limit was refused: {error}").into())
        }
        _ => Ok(()),
    }
}

#[test]
fn text_diff_refuses_an_oversized_side_before_interning() -> Result {
    let oversized = vec![b'\n'; MAX_DIFF_SIDE + 1];
    for (before, after) in [(&oversized[..], &b""[..]), (&b""[..], &oversized[..])] {
        match line_edits(before, after) {
            Err(DiffError::Resources { message }) if message.contains("33554432 bytes") => {}
            other => return Err(format!("unexpected result: {other:?}").into()),
        }
    }
    Ok(())
}

#[test]
fn text_diff_accepts_a_side_at_the_limit() -> Result {
    let at_limit = vec![b'x'; MAX_DIFF_SIDE];
    let edits = line_edits(&at_limit, &at_limit)?;
    if !edits.is_empty() {
        return Err("identical sides produced edits".into());
    }
    Ok(())
}
