//! Git-notes storage for the gate cache.

use std::fmt::Display;

use crate::limits::{MAX_COMMIT_BYTES, MAX_NOTE_BYTES};
use crate::write::{BackendError, Signature, Storage, Writer};

/// The notes namespace is intentionally fixed so cache entries are easy to inspect.
const GATE_NOTES_REF: &str = "refs/notes/gitmonger/gate";

/// A snapshot of the notes ref used for compare-and-swap publication.
struct NotesSnapshot {
    root_tree: gix::ObjectId,
    parent: Option<gix::ObjectId>,
    update_ref: gix::refs::FullName,
}

impl Writer {
    /// Read the raw gate-cache note associated with an exact tree object.
    ///
    /// The notes reference is selected explicitly, independent of the
    /// repository's `core.notesRef` and display configuration.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when `tree` is not an existing tree object or
    /// the notes reference cannot be read.
    pub fn gate_note(&self, tree: &str) -> Result<Option<Vec<u8>>, BackendError> {
        let tree = self.exact_tree_id(tree)?;
        let snapshot = self.notes_snapshot()?;
        let Some(note_blob) = gix::note::plumbing::State::new(snapshot.root_tree, &self.repo)
            .and_then(|mut notes| notes.get(tree.as_ref(), &self.repo))
            .map_err(|source| notes_error("could not read gate notes", source))?
        else {
            return Ok(None);
        };
        let note = match self.read_blob_bounded(&note_blob.to_string(), MAX_NOTE_BYTES) {
            Ok(note) => note,
            Err(error) if error.code() == "repo.resources" => return Err(error),
            Err(error) => return Err(notes_error("could not read gate note blob", error)),
        };
        Ok(Some(note))
    }

    /// Replace the raw gate-cache note associated with an exact tree object.
    ///
    /// The note tree is edited with gitoxide's notes plumbing, preserving all
    /// unrelated note entries and Git's existing fanout. The notes ref is
    /// updated with compare-and-swap semantics, so a concurrent update is
    /// reported instead of overwritten.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when memory storage is selected, `tree` is not
    /// an existing tree object, the note cannot be written, or the notes ref
    /// changed concurrently.
    pub fn write_gate_note(
        &mut self,
        tree: &str,
        note: &[u8],
        committer: &Signature,
    ) -> Result<(), BackendError> {
        if self.storage == Storage::Memory {
            return Err(BackendError::Unsupported {
                operation: "gate notes".to_owned(),
                message: "gate notes are unavailable in memory storage".to_owned(),
            });
        }
        if note.len() > MAX_NOTE_BYTES {
            return Err(BackendError::new(
                "repo.resources",
                format!(
                    "gate note has {} bytes; limit is {MAX_NOTE_BYTES} bytes",
                    note.len()
                ),
            ));
        }
        let tree = self.exact_tree_id(tree)?;
        let snapshot = self.notes_snapshot()?;
        self.write_gate_note_at_snapshot(tree, note, committer, &snapshot)
    }

    /// Resolve an exact object id and ensure it names a tree, without peeling
    /// revisions, commits, or tags.
    fn exact_tree_id(&self, value: &str) -> Result<gix::ObjectId, BackendError> {
        let oid = gix::ObjectId::from_hex(value.as_bytes()).map_err(|source| {
            BackendError::InvalidObject {
                oid: value.to_owned(),
                message: format!("invalid tree object id `{value}`: {source}"),
            }
        })?;
        let header = self
            .repo
            .find_header(oid)
            .map_err(|source| BackendError::InvalidObject {
                oid: value.to_owned(),
                message: format!("tree `{value}` could not be read: {source}"),
            })?;
        if header.kind() != gix::objs::Kind::Tree {
            return Err(BackendError::InvalidObject {
                oid: value.to_owned(),
                message: format!("object `{value}` is {}, expected tree", header.kind()),
            });
        }
        Ok(oid)
    }

    /// Read the current notes root and the reference value that must remain
    /// unchanged until the replacement is committed.
    fn notes_snapshot(&self) -> Result<NotesSnapshot, BackendError> {
        let fixed_name: gix::refs::FullName = GATE_NOTES_REF
            .to_owned()
            .try_into()
            .map_err(|source| notes_error("invalid gate notes reference", source))?;
        let Some(reference) = self
            .repo
            .try_find_reference(GATE_NOTES_REF)
            .map_err(|source| notes_error("could not find gate notes reference", source))?
        else {
            return Ok(NotesSnapshot {
                root_tree: gix::ObjectId::empty_tree(self.repo.object_hash()),
                parent: None,
                update_ref: fixed_name,
            });
        };

        let parent = match reference.target() {
            gix::refs::TargetRef::Object(parent) => parent.to_owned(),
            gix::refs::TargetRef::Symbolic(target) => {
                return Err(notes_error(
                    "gate notes reference must be direct",
                    format!("{GATE_NOTES_REF} points symbolically to `{target}`"),
                ));
            }
        };
        let header = self
            .repo
            .find_header(parent)
            .map_err(|source| notes_error("gate notes reference does not name a commit", source))?;
        if header.size() > MAX_COMMIT_BYTES {
            return Err(BackendError::new(
                "repo.resources",
                format!(
                    "gate notes commit `{parent}` has {} bytes; limit is {MAX_COMMIT_BYTES} bytes",
                    header.size()
                ),
            ));
        }
        if header.kind() != gix::objs::Kind::Commit {
            return Err(notes_error(
                "gate notes reference does not name a commit",
                format!("object `{parent}` is {}, expected commit", header.kind()),
            ));
        }
        let root_tree = self
            .repo
            .find_commit(parent)
            .map_err(|source| notes_error("could not read gate notes tree", source))?
            .tree_id()
            .map_err(|source| notes_error("could not read gate notes tree", source))?
            .detach();
        Ok(NotesSnapshot {
            root_tree,
            parent: Some(parent),
            update_ref: fixed_name,
        })
    }

    /// Write one note against an already-observed notes root. Keeping this
    /// step separate makes the CAS boundary explicit and lets the unit tests
    /// deterministically exercise a stale snapshot.
    fn write_gate_note_at_snapshot(
        &self,
        tree: gix::ObjectId,
        note: &[u8],
        committer: &Signature,
        snapshot: &NotesSnapshot,
    ) -> Result<(), BackendError> {
        let actor = actor(committer)?;
        let note_blob = self
            .repo
            .write_blob(note)
            .map_err(|source| notes_error("could not write gate note blob", source))?
            .detach();
        let edit = gix::note::plumbing::State::new(snapshot.root_tree, &self.repo)
            .and_then(|mut notes| notes.replace(tree, note_blob, &self.repo))
            .map_err(|source| notes_error("could not edit gate notes tree", source))?;

        let commit_id = {
            let mut author_time = gix::date::parse::TimeBuf::default();
            let mut committer_time = gix::date::parse::TimeBuf::default();
            let author = actor.to_ref(&mut author_time);
            let committer = actor.to_ref(&mut committer_time);
            self.repo
                .new_commit_as(
                    committer,
                    author,
                    "gitmonger: update gate note",
                    edit.tree,
                    snapshot.parent,
                )
                .map_err(|source| notes_error("could not write gate notes commit", source))?
                .id
        };

        let expected = snapshot.parent.map_or(
            gix::refs::transaction::PreviousValue::MustNotExist,
            |parent| {
                gix::refs::transaction::PreviousValue::MustExistAndMatch(gix::refs::Target::Object(
                    parent,
                ))
            },
        );
        let edit = gix::refs::transaction::RefEdit {
            change: gix::refs::transaction::Change::Update {
                log: gix::refs::transaction::LogChange {
                    mode: gix::refs::transaction::RefLog::AndReference,
                    force_create_reflog: false,
                    message: "gitmonger gate note".into(),
                },
                expected,
                new: gix::refs::Target::Object(commit_id),
            },
            name: snapshot.update_ref.clone(),
            deref: false,
        };
        let mut reflog_time = gix::date::parse::TimeBuf::default();
        let reflog_actor = actor.to_ref(&mut reflog_time);
        self.repo
            .refs
            .transaction()
            .prepare(
                [edit],
                gix::lock::acquire::Fail::Immediately,
                gix::lock::acquire::Fail::Immediately,
            )
            .map_err(|source| BackendError::Repository {
                code: "repo.ref_prepare".to_owned(),
                message: format!("could not prepare gate notes reference update: {source}"),
            })?
            .commit(Some(reflog_actor))
            .map(|_| ())
            .map_err(|source| BackendError::Repository {
                code: "repo.ref_commit".to_owned(),
                message: format!(
                    "gate notes reference update was only partially applied: {source}"
                ),
            })
    }
}

fn actor(signature: &Signature) -> Result<gix::actor::Signature, BackendError> {
    if signature.name.contains(['<', '>', '\n', '\r'])
        || signature.email.contains(['<', '>', '\n', '\r'])
    {
        return Err(BackendError::InvalidInput {
            message: "signature name and email may not contain angle brackets or newlines"
                .to_owned(),
        });
    }
    Ok(gix::actor::Signature {
        name: signature.name.clone().into(),
        email: signature.email.clone().into(),
        time: gix::date::Time {
            seconds: signature.seconds,
            offset: signature.offset,
        },
    })
}

fn notes_error(operation: &str, source: impl Display) -> BackendError {
    BackendError::Repository {
        code: "repo.notes".to_owned(),
        message: format!("{operation}: {source}"),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;

    use gitmonger_fixtures::GitRepository;

    use super::{GATE_NOTES_REF, Storage, Writer};
    use crate::write::VcsBackend;

    type Result<T = ()> = std::result::Result<T, Box<dyn StdError>>;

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
    fn git_can_read_and_preserve_gix_gate_notes() {
        (|| -> Result {
            let (repository, first_tree, second_tree) = repository_with_two_trees()?;
            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let committer = writer.runner()?;

            writer.write_gate_note(&first_tree, b"first\n", &committer)?;
            assert_eq!(
                repository.git(&["notes", "--ref", "gitmonger/gate", "show", &first_tree])?,
                "first\n"
            );

            repository.git(&[
                "notes",
                "--ref",
                "gitmonger/gate",
                "add",
                "-f",
                "-m",
                "second from git",
                &second_tree,
            ])?;
            assert_eq!(
                writer.gate_note(&second_tree)?,
                Some(b"second from git\n".to_vec())
            );

            writer.write_gate_note(&first_tree, b"updated\n", &committer)?;
            assert_eq!(
                repository.git(&["notes", "--ref", "gitmonger/gate", "show", &first_tree])?,
                "updated\n"
            );
            assert_eq!(
                repository.git(&["notes", "--ref", "gitmonger/gate", "show", &second_tree])?,
                "second from git\n"
            );

            let reference = writer
                .repo
                .try_find_reference(GATE_NOTES_REF)?
                .ok_or("gate notes reference was not created")?;
            assert_eq!(reference.name().as_bstr(), GATE_NOTES_REF);
            Ok(())
        })()
        .expect("gate notes fixture");
    }

    #[test]
    fn memory_writer_refuses_gate_note_writes() {
        (|| -> Result {
            let (repository, first_tree, _) = repository_with_two_trees()?;
            let mut writer = Writer::open(repository.path(), Storage::Memory)?;
            let committer = writer.runner()?;
            let error = writer
                .write_gate_note(&first_tree, b"memory\n", &committer)
                .expect_err("memory storage must refuse note writes");
            assert_eq!(error.code(), "repo.unsupported");
            assert_eq!(writer.gate_note(&first_tree)?, None);
            Ok(())
        })()
        .expect("gate notes fixture");
    }

    #[test]
    fn gate_notes_require_an_exact_tree_object() {
        (|| -> Result {
            let (repository, first_tree, _) = repository_with_two_trees()?;
            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let committer = writer.runner()?;
            let head = repository.head_oid()?;
            let error = writer
                .write_gate_note(&head, b"wrong object\n", &committer)
                .expect_err("a commit id is not an exact tree object");
            assert_eq!(error.code(), "repo.invalid_object");
            assert_eq!(writer.gate_note(&first_tree)?, None);
            Ok(())
        })()
        .expect("gate notes fixture");
    }

    #[test]
    fn symbolic_gate_notes_ref_cannot_redirect_into_a_branch() {
        (|| -> Result {
            let (repository, first_tree, _) = repository_with_two_trees()?;
            let original_head = repository.head_oid()?;
            repository.git(&["symbolic-ref", GATE_NOTES_REF, "refs/heads/main"])?;

            let mut writer = Writer::open(repository.path(), Storage::Persistent)?;
            let committer = writer.runner()?;
            let error = writer
                .write_gate_note(&first_tree, b"redirected\n", &committer)
                .expect_err("symbolic gate notes refs must be rejected");
            assert_eq!(error.code(), "repo.notes");
            let read_error = writer
                .gate_note(&first_tree)
                .expect_err("symbolic gate notes refs must be rejected for reads");
            assert_eq!(read_error.code(), "repo.notes");
            assert_eq!(repository.head_oid()?, original_head);
            assert_eq!(
                repository.git(&["symbolic-ref", GATE_NOTES_REF])?,
                "refs/heads/main\n"
            );
            Ok(())
        })()
        .expect("gate notes fixture");
    }

    #[test]
    fn stale_gate_note_snapshot_fails_compare_and_swap() {
        (|| -> Result {
            let (repository, first_tree, _) = repository_with_two_trees()?;
            let writer = Writer::open(repository.path(), Storage::Persistent)?;
            let committer = writer.runner()?;
            let snapshot = writer.notes_snapshot()?;
            let tree = writer.exact_tree_id(&first_tree)?;

            let mut other = Writer::open(repository.path(), Storage::Persistent)?;
            other.write_gate_note(&first_tree, b"newer\n", &committer)?;

            let error = writer
                .write_gate_note_at_snapshot(tree, b"stale\n", &committer, &snapshot)
                .expect_err("stale notes snapshot must fail CAS");
            assert_eq!(error.code(), "repo.ref_prepare");
            assert_eq!(writer.gate_note(&first_tree)?, Some(b"newer\n".to_vec()));
            Ok(())
        })()
        .expect("gate notes fixture");
    }
}
