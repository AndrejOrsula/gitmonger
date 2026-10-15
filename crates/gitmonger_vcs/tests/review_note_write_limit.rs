#![forbid(unsafe_code)]
//! Review regression for gate-note write limits.

use std::error::Error as StdError;

use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{Storage, VcsBackend, Writer};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

const MAX_NOTE_BYTES: usize = 8 * 1024 * 1024;
const GATE_NOTES_REF: &str = "refs/notes/gitmonger/gate";

fn repository_with_two_trees() -> Result<(GitRepository, String, String)> {
    let repository = GitRepository::new()?;
    repository.write_file("one.txt", b"one\n")?;
    repository.add_all()?;
    let first = repository.commit_at("first", 1_700_000_000)?;
    repository.write_file("two.txt", b"two\n")?;
    repository.add_all()?;
    let second = repository.commit_at("second", 1_700_000_001)?;
    let first_tree = repository.tree_oid(&first)?;
    let second_tree = repository.tree_oid(&second)?;
    Ok((repository, first_tree, second_tree))
}

#[test]
fn gate_note_write_enforces_the_read_limit_before_publishing() {
    let result: Result = (|| {
        let (repository, first_tree, second_tree) = repository_with_two_trees()?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let committer = writer.runner()?;

        let boundary_note = vec![b'x'; MAX_NOTE_BYTES];
        writer.write_gate_note(&first_tree, &boundary_note, &committer)?;
        assert_eq!(writer.gate_note(&first_tree)?, Some(boundary_note));

        let previous_ref = writer.ref_value(GATE_NOTES_REF)?;
        let oversized_note = vec![b'y'; MAX_NOTE_BYTES + 1];
        let error = writer
            .write_gate_note(&second_tree, &oversized_note, &committer)
            .expect_err("oversized note must be rejected before publication");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains(&MAX_NOTE_BYTES.to_string()));
        assert_eq!(writer.ref_value(GATE_NOTES_REF)?, previous_ref);
        assert_eq!(writer.gate_note(&second_tree)?, None);
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}
