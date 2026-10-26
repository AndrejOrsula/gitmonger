#![forbid(unsafe_code)]
//! Review regressions for bounded gate-note reads.

use std::error::Error as StdError;
use std::fs;

use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::{Storage, VcsBackend, Writer};

type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

const MAX_NOTE_BYTES: usize = 8 * 1024 * 1024;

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

fn note_blob_oid(repository: &GitRepository, tree: &str) -> Result<String> {
    let listing = repository.git(&["ls-tree", "-r", "refs/notes/gitmonger/gate"])?;
    listing
        .lines()
        .find_map(|line| {
            let (metadata, path) = line.split_once('\t')?;
            if !path.ends_with(tree) {
                return None;
            }
            metadata.split_whitespace().nth(2).map(ToOwned::to_owned)
        })
        .ok_or_else(|| format!("note blob for tree {tree} is missing").into())
}

fn write_loose_object(repository: &GitRepository, oid: &str, body: &[u8]) -> Result {
    use std::io::Write as _;

    let mut compressed =
        gix::zlib::stream::deflate::Write::new(Vec::new(), gix::zlib::Compression::BEST_SPEED);
    compressed.write_all(body)?;
    compressed.flush()?;
    let object_dir = repository.path().join(".git/objects").join(&oid[..2]);
    fs::create_dir_all(&object_dir)?;
    let object_path = object_dir.join(&oid[2..]);
    fs::remove_file(&object_path)?;
    fs::write(object_path, compressed.into_inner())?;
    Ok(())
}

#[test]
fn oversized_compressed_gate_note_is_rejected_from_header_and_other_notes_survive() {
    let result: Result = (|| {
        let (repository, first_tree, second_tree) = repository_with_two_trees()?;
        let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
        let committer = writer.runner()?;
        writer.write_gate_note(&first_tree, b"valid cache\n", &committer)?;
        drop(writer);

        repository.git(&[
            "notes",
            "--ref",
            "gitmonger/gate",
            "add",
            "-m",
            "placeholder",
            &second_tree,
        ])?;
        let note_oid = note_blob_oid(&repository, &second_tree)?;

        // The loose object is compressed, but its header declares an oversized
        // body. The bounded reader must reject that header before decoding it.
        let header = format!("blob {}\0short", MAX_NOTE_BYTES + 1);
        write_loose_object(&repository, &note_oid, header.as_bytes())?;

        let writer = Writer::open(repository.path(), Storage::Persistent)?;
        assert_eq!(
            writer.gate_note(&first_tree)?,
            Some(b"valid cache\n".to_vec())
        );
        let error = writer
            .gate_note(&second_tree)
            .expect_err("oversized note must be rejected from its header");
        assert_eq!(error.code(), "repo.resources");
        assert!(error.message().contains(&MAX_NOTE_BYTES.to_string()));
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}
