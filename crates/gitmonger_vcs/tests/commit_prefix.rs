#![forbid(unsafe_code)]
#![allow(clippy::panic_in_result_fn)]
//! Read-only hexadecimal commit-prefix lookup regressions.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::fs;

use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{BackendError, Storage, VcsBackend, Writer};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError + Send + Sync>>;

fn colliding_commits(repository: &GitRepository) -> Result<(String, String, String)> {
    let initial = repository.head_oid()?;
    let repo = gix::open(repository.path())?;
    let source = repo.find_commit(gix::ObjectId::from_hex(initial.as_bytes())?)?;
    let decoded = source.decode()?;
    let author = decoded.author()?;
    let committer = decoded.committer()?;
    let tree = source.tree_id()?.detach();
    let mut seen = HashMap::<String, String>::new();
    for index in 0..20_000u32 {
        let message = format!("prefix candidate {index}");
        let id = repo
            .new_commit_as(
                committer,
                author,
                &message,
                tree,
                std::iter::empty::<gix::ObjectId>(),
            )?
            .id
            .to_string();
        let prefix = id[..4].to_owned();
        if let Some(previous) = seen.get(&prefix) {
            return Ok((prefix, previous.clone(), id));
        }
        seen.insert(prefix, id);
    }
    Err("could not find a four-hex commit collision in 20,000 objects".into())
}

#[test]
fn prefix_reads_are_unique_object_store_lookups_independent_of_refs() -> Result {
    let fixture = GitRepository::new()?;
    fixture.write_file("source.txt", b"source\n")?;
    fixture.add_all()?;
    fixture.commit_at("initial", 1_700_000_000)?;
    fixture.git(&["config", "core.disambiguate", "commit"])?;
    let (collision, first, second) = colliding_commits(&fixture)?;

    // A hexadecimal ref name must neither choose one side of an ambiguous
    // object prefix nor shadow a unique object prefix.
    fixture.git(&["update-ref", &format!("refs/heads/{collision}"), &second])?;
    let unique = first[..8].to_owned();
    fixture.git(&["update-ref", &format!("refs/heads/{unique}"), &second])?;

    let writer = Writer::open(fixture.path(), Storage::Persistent)?;
    assert_eq!(
        writer.read_commit_prefix(&unique)?.oid,
        first,
        "a unique object prefix must resolve independently of its matching ref"
    );
    assert_eq!(
        writer.read_commit_prefix(&first)?.oid,
        first,
        "a full object ID must resolve to that commit"
    );
    assert_eq!(
        writer.read_commit_prefix(&second)?.oid,
        second,
        "a full object ID must resolve to that commit"
    );
    let ambiguous = writer
        .read_commit_prefix(&collision)
        .expect_err("a colliding object prefix must remain ambiguous despite its ref");
    assert_eq!(ambiguous.code(), "repo.ambiguous_object");
    assert_eq!(
        writer.read_commit(&collision)?.oid,
        second,
        "the compatibility lookup must continue to resolve the hexadecimal ref"
    );
    assert!(
        writer.read_commit_prefix("not-hex").is_err(),
        "malformed hexadecimal input must be rejected"
    );
    assert!(
        writer.read_commit_prefix(&"0".repeat(first.len())).is_err(),
        "a nonexistent full-length object ID must be rejected"
    );

    let tree = fixture.tree_oid(&first)?;
    assert!(
        writer.read_commit_prefix(&tree).is_err(),
        "a tree object ID must not resolve as a commit prefix"
    );
    Ok(())
}

#[test]
fn sha256_prefixes_use_the_repository_hash_format() -> Result {
    let fixture = GitRepository::new()?;
    fs::remove_dir_all(fixture.path().join(".git"))?;
    fixture.git(&["init", "--quiet", "--object-format=sha256"])?;
    fixture.git(&["config", "user.name", "Gitmonger Fixture"])?;
    fixture.git(&["config", "user.email", "fixture@example.invalid"])?;
    fixture.write_file("source.txt", b"source\n")?;
    fixture.add_all()?;
    let commit = fixture.commit_at("sha256 source", 1_700_000_000)?;
    assert_eq!(
        commit.len(),
        64,
        "SHA-256 commit IDs must use the repository's 64-digit hash format"
    );

    let writer = Writer::open(fixture.path(), Storage::Persistent)?;
    assert_eq!(writer.read_commit_prefix(&commit)?.oid, commit);
    assert_eq!(writer.read_commit_prefix(&commit[..12])?.oid, commit);
    assert_eq!(writer.read_commit_prefix(&commit[..13])?.oid, commit);
    assert!(
        writer.read_commit_prefix(&format!("{commit}0")).is_err(),
        "an overlong nonmatching SHA-256 prefix must be rejected"
    );
    Ok(())
}

#[test]
fn overlong_prefix_rejection_has_a_bounded_diagnostic() -> Result {
    let fixture = GitRepository::new()?;
    let writer = Writer::open(fixture.path(), Storage::Persistent)?;
    let prefix = "a".repeat(64 * 1024);

    let error = writer
        .read_commit_prefix(&prefix)
        .expect_err("an overlong hexadecimal prefix must be rejected");
    assert!(matches!(&error, BackendError::InvalidInput { .. }));
    assert_eq!(error.code(), "repo.invalid_input");
    assert!(
        error.message().to_ascii_lowercase().contains("prefix"),
        "diagnostic should explain what input was rejected"
    );
    assert!(
        error.message().len() <= 256,
        "diagnostic length {} should be independent of the {}-byte input",
        error.message().len(),
        prefix.len()
    );
    Ok(())
}
