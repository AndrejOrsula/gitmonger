//! Inject reference failures at each publication boundary.

use super::ApplyError;
use super::publish::Publication;
use super::{publish, slot};
use gitmonger_vcs::write::{
    BackendError, CommitRecord, CommitSpec, Published, RefEdit, RefValue, RepoState, Signature,
    VcsBackend,
};
use gitmonger_vcs::{Snapshot, TreeEntry};
use std::collections::BTreeMap;

#[derive(Default)]
struct References {
    values: BTreeMap<String, String>,
    fail_after: Option<usize>,
    concurrent_plan: bool,
    external_before_prepare: Option<(String, String)>,
    dirty_after_publication: bool,
    reject_branch_restore: bool,
}

macro_rules! unused_backend_operation {
    ($name:ident(&self $(, $argument:ident: $kind:ty)*) -> $output:ty) => {
        fn $name(&self, $($argument: $kind),*) -> Result<$output, BackendError> {
            $(let _ = $argument;)*
            Err(BackendError::new("test.unexpected", stringify!($name)))
        }
    };
    ($name:ident(&mut self $(, $argument:ident: $kind:ty)*) -> $output:ty) => {
        fn $name(&mut self, $($argument: $kind),*) -> Result<$output, BackendError> {
            $(let _ = $argument;)*
            Err(BackendError::new("test.unexpected", stringify!($name)))
        }
    };
}

impl VcsBackend for References {
    unused_backend_operation!(inspect(&self, target: &str, base: &str) -> Snapshot);
    unused_backend_operation!(read_commit(&self, revision: &str) -> CommitRecord);
    unused_backend_operation!(tree_of(&self, revision: &str) -> String);
    unused_backend_operation!(
        build_tree(&mut self, base: &str, target: &str, paths: &[String]) -> String
    );
    unused_backend_operation!(commit(&mut self, spec: &CommitSpec) -> String);
    unused_backend_operation!(
        store_plan(&mut self, parent: &str, text: &str, runner: &Signature) -> String
    );
    unused_backend_operation!(runner(&self) -> Signature);
    unused_backend_operation!(signing_default(&self) -> bool);
    unused_backend_operation!(signature_state(&self, oid: &str) -> char);
    unused_backend_operation!(published(&self, target: &str, branch: &str) -> Published);
    unused_backend_operation!(read_blob(&self, oid: &str) -> Vec<u8>);
    unused_backend_operation!(read_tree(&self, tree: &str) -> Vec<(String, TreeEntry)>);

    fn state(&self) -> Result<RepoState, BackendError> {
        Ok(RepoState {
            branch: Some("refs/heads/main".into()),
            head: self.values.get("refs/heads/main").cloned(),
            dirty: self.dirty_after_publication,
        })
    }

    fn ref_value(&self, name: &str) -> Result<Option<String>, BackendError> {
        Ok(self.values.get(name).cloned())
    }

    fn refs(&self, prefix: &str) -> Result<Vec<RefValue>, BackendError> {
        Ok(self
            .values
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(name, oid)| RefValue {
                name: name.clone(),
                oid: oid.clone(),
            })
            .collect())
    }

    fn edit_refs(&mut self, edits: &[RefEdit], _: &Signature) -> Result<(), BackendError> {
        if self.reject_branch_restore
            && matches!(edits, [edit] if edit.name == "refs/heads/main"
                && edit.expected.as_deref() == Some("result"))
        {
            return Err(BackendError::new(
                "repo.ref_commit",
                "injected restore failure",
            ));
        }
        if let Some((name, oid)) = self.external_before_prepare.take() {
            self.values.insert(name, oid);
        }
        for edit in edits {
            if self.values.get(&edit.name) != edit.expected.as_ref() {
                return Err(BackendError::new(
                    "repo.ref_prepare",
                    "expected value differs",
                ));
            }
        }
        let boundary = self.fail_after.take();
        for (position, edit) in edits.iter().enumerate() {
            if boundary == Some(position) {
                if self.concurrent_plan {
                    self.values
                        .insert("refs/gitmonger/plans/source".into(), "concurrent".into());
                }
                return Err(BackendError::new(
                    "repo.ref_commit",
                    "injected publication failure",
                ));
            }
            if let Some(new) = &edit.new {
                self.values.insert(edit.name.clone(), new.clone());
            } else {
                self.values.remove(&edit.name);
            }
        }
        if boundary == Some(edits.len()) {
            return Err(BackendError::new(
                "repo.ref_commit",
                "injected post-write failure",
            ));
        }
        Ok(())
    }
}

fn runner() -> Signature {
    Signature {
        name: "Runner".into(),
        email: "runner@example.test".into(),
        seconds: 1,
        offset: 0,
    }
}

fn publication(previous: Option<String>) -> Publication<'static> {
    Publication {
        allowed_untracked: &[],
        branch: "refs/heads/main",
        source: "source",
        head: "result",
        backup_ref: Some("refs/gitmonger/backup/main/7"),
        run_ref: Some("refs/gitmonger/run/main/7"),
        plan_ref: "refs/gitmonger/plans/source",
        previous,
        provenance: "provenance",
        reparent_ref: None,
        reparent_provenance: None,
    }
}

fn reparent_publication(previous: Option<String>) -> Publication<'static> {
    Publication {
        allowed_untracked: &[],
        branch: "refs/heads/main",
        source: "source",
        head: "result",
        backup_ref: Some("refs/gitmonger/backup/main/7"),
        run_ref: Some("refs/gitmonger/run/main/7"),
        plan_ref: "refs/gitmonger/plans/source",
        previous,
        provenance: "provenance",
        reparent_ref: Some("refs/gitmonger/reparents/main/7"),
        reparent_provenance: Some("receipt"),
    }
}

#[test]
fn publication_failure_restores_its_refs_at_each_boundary() {
    for boundary in 0..=4 {
        for previous in [None, Some("previous".to_owned())] {
            let mut values = BTreeMap::from([
                ("refs/heads/main".into(), "source".into()),
                ("refs/gitmonger/backup/main/7".into(), "source".into()),
                ("refs/gitmonger/run/main/7".into(), "result".into()),
            ]);
            if let Some(previous) = &previous {
                values.insert("refs/gitmonger/plans/source".into(), previous.clone());
            }
            let before = values.clone();
            let mut backend = References {
                values,
                fail_after: Some(boundary),
                concurrent_plan: false,
                ..References::default()
            };
            let error = publish::publish(&mut backend, &publication(previous), &runner())
                .expect_err("injected failure");
            assert_eq!(error.code(), "repo.ref_commit", "publication failure");
            assert_eq!(
                backend.values, before,
                "failure after {boundary} reference writes"
            );
        }
    }
}

#[test]
fn reparent_publication_failure_restores_all_refs_at_each_boundary() {
    for boundary in 0..=5 {
        for previous in [None, Some("previous".to_owned())] {
            let mut values = BTreeMap::from([
                ("refs/heads/main".into(), "source".into()),
                ("refs/gitmonger/backup/main/7".into(), "source".into()),
                ("refs/gitmonger/run/main/7".into(), "result".into()),
            ]);
            if let Some(previous) = &previous {
                values.insert("refs/gitmonger/plans/source".into(), previous.clone());
            }
            let before = values.clone();
            let mut backend = References {
                values,
                fail_after: Some(boundary),
                concurrent_plan: false,
                ..References::default()
            };
            let error = publish::publish(&mut backend, &reparent_publication(previous), &runner())
                .expect_err("injected publication failure");
            assert_eq!(
                error.code(),
                "repo.ref_commit",
                "reparent publication failure"
            );
            assert_eq!(
                backend.values, before,
                "failure after {boundary} reparent reference writes"
            );
        }
    }
}

#[test]
fn publication_cleanup_preserves_a_concurrent_provenance_change() {
    let mut backend = References {
        values: BTreeMap::from([
            ("refs/heads/main".into(), "source".into()),
            ("refs/gitmonger/backup/main/7".into(), "source".into()),
            ("refs/gitmonger/run/main/7".into(), "result".into()),
        ]),
        fail_after: Some(1),
        concurrent_plan: true,
        ..References::default()
    };
    publish::publish(&mut backend, &publication(None), &runner()).expect_err("injected failure");
    assert_eq!(
        backend.values.get("refs/heads/main").map(String::as_str),
        Some("source"),
        "failed publication restores the branch"
    );
    assert_eq!(
        backend
            .values
            .get("refs/gitmonger/plans/source")
            .map(String::as_str),
        Some("concurrent"),
        "cleanup preserves the concurrent provenance value"
    );
}

#[test]
fn post_write_backup_reservation_failure_does_not_leak_slots() {
    let values = BTreeMap::from([("refs/heads/main".into(), "source".into())]);
    let before = values.clone();
    let mut backend = References {
        values,
        fail_after: Some(1),
        concurrent_plan: false,
        ..References::default()
    };
    let error = slot::reserve_slot(&mut backend, "refs/heads/main", "source", &runner(), 7)
        .expect_err("reservation failure must abort instead of retrying its own ref");
    assert_eq!(error.code(), "repo.ref_commit", "reservation failure");
    assert_eq!(backend.values, before);
}

#[test]
fn publication_prepare_failure_preserves_external_new_values() {
    for (name, external) in [
        ("refs/heads/main", "result"),
        ("refs/gitmonger/plans/source", "provenance"),
        ("refs/gitmonger/reparents/main/7", "receipt"),
    ] {
        for previous in [None, Some("previous".to_owned())] {
            let mut values = BTreeMap::from([
                ("refs/heads/main".into(), "source".into()),
                ("refs/gitmonger/backup/main/7".into(), "source".into()),
                ("refs/gitmonger/run/main/7".into(), "result".into()),
            ]);
            if let Some(previous) = &previous {
                values.insert("refs/gitmonger/plans/source".into(), previous.clone());
            }
            let mut expected = values.clone();
            expected.insert(name.into(), external.into());
            let mut backend = References {
                values,
                external_before_prepare: Some((name.into(), external.into())),
                ..References::default()
            };
            let error = publish::publish(&mut backend, &reparent_publication(previous), &runner())
                .expect_err("external selection must fail reference preparation");
            assert_eq!(
                error.code(),
                "repo.ref_prepare",
                "external value changed during prepare"
            );
            assert_eq!(backend.values, expected, "external selection of {name}");
        }
    }
}

#[test]
fn publication_postcondition_failure_restores_completed_writes() {
    let values = BTreeMap::from([
        ("refs/heads/main".into(), "source".into()),
        ("refs/gitmonger/backup/main/7".into(), "source".into()),
        ("refs/gitmonger/run/main/7".into(), "result".into()),
    ]);
    let before = values.clone();
    let mut backend = References {
        values,
        dirty_after_publication: true,
        ..References::default()
    };
    let error = publish::publish(&mut backend, &reparent_publication(None), &runner())
        .expect_err("dirty postcondition must roll back completed publication");
    assert_eq!(
        error.code(),
        "repo.dirty",
        "postcondition rejects dirty state"
    );
    assert_eq!(backend.values, before);
}

#[test]
fn failed_run_cleanup_keeps_the_backup_while_the_branch_is_not_restored() {
    let mut backend = References {
        values: BTreeMap::from([
            ("refs/heads/main".into(), "result".into()),
            ("refs/gitmonger/backup/main/7".into(), "source".into()),
            ("refs/gitmonger/run/main/7".into(), "result".into()),
        ]),
        ..References::default()
    };
    let mut error = ApplyError::new("repo.ref_commit", 5, "rollback could not restore");
    slot::cleanup_failed_run(
        &mut backend,
        "refs/heads/main",
        "source",
        &runner(),
        "refs/gitmonger/backup/main/7".into(),
        "refs/gitmonger/run/main/7".into(),
        &mut error,
    );
    assert_eq!(
        backend
            .values
            .get("refs/gitmonger/backup/main/7")
            .map(String::as_str),
        Some("source"),
        "undo needs the backup while the branch still names the replay"
    );
    assert_eq!(
        error.run_ref.as_deref(),
        Some("refs/gitmonger/run/main/7"),
        "run ref remains available for recovery"
    );
    assert!(
        error.message.contains("refs/gitmonger/backup/main/7"),
        "error identifies the retained backup"
    );
}

#[test]
fn failed_run_cleanup_removes_the_backup_once_the_branch_is_at_its_source() {
    let mut backend = References {
        values: BTreeMap::from([
            ("refs/heads/main".into(), "source".into()),
            ("refs/gitmonger/backup/main/7".into(), "source".into()),
        ]),
        ..References::default()
    };
    let mut error = ApplyError::new("gate.failed", 3, "gate failed");
    slot::cleanup_failed_run(
        &mut backend,
        "refs/heads/main",
        "source",
        &runner(),
        "refs/gitmonger/backup/main/7".into(),
        "refs/gitmonger/run/main/7".into(),
        &mut error,
    );
    assert_eq!(
        backend.values,
        BTreeMap::from([("refs/heads/main".into(), "source".into())])
    );
    assert_eq!(error.run_ref, None, "removed run ref is not reported");
}

#[test]
fn unrestorable_publication_keeps_the_backup_for_undo() {
    let mut backend = References {
        values: BTreeMap::from([
            ("refs/heads/main".into(), "source".into()),
            ("refs/gitmonger/backup/main/7".into(), "source".into()),
            ("refs/gitmonger/run/main/7".into(), "result".into()),
        ]),
        dirty_after_publication: true,
        reject_branch_restore: true,
        ..References::default()
    };
    let mut error = publish::publish(&mut backend, &publication(None), &runner())
        .expect_err("dirty postcondition with a failed rollback");
    assert!(
        error.message.contains("cannot restore refs/heads/main"),
        "rollback failure identifies the branch"
    );
    assert_eq!(
        backend
            .values
            .get("refs/gitmonger/plans/source")
            .map(String::as_str),
        Some("provenance"),
        "undo needs the provenance of a branch left on the replay"
    );
    slot::cleanup_failed_run(
        &mut backend,
        "refs/heads/main",
        "source",
        &runner(),
        "refs/gitmonger/backup/main/7".into(),
        "refs/gitmonger/run/main/7".into(),
        &mut error,
    );
    assert_eq!(
        backend.values.get("refs/heads/main").map(String::as_str),
        Some("result"),
        "failed rollback leaves the replay on the branch"
    );
    assert_eq!(
        backend
            .values
            .get("refs/gitmonger/backup/main/7")
            .map(String::as_str),
        Some("source"),
        "failed rollback retains the backup for undo"
    );
}

#[test]
fn reservation_collision_moves_to_the_next_slot_and_leaves_the_colliding_ref() {
    // Another run creates backup slot 7 between the slot scan and the
    // reservation, once with this run's source OID and once with another OID.
    // Either way the reservation must retry on slot 8 and never touch slot 7.
    for colliding in ["source", "other"] {
        let mut backend = References {
            values: BTreeMap::from([("refs/heads/main".into(), "source".into())]),
            external_before_prepare: Some((
                "refs/gitmonger/backup/main/7".into(),
                colliding.into(),
            )),
            ..References::default()
        };
        let reserved = slot::reserve_slot(&mut backend, "refs/heads/main", "source", &runner(), 7)
            .expect("a collision is retried on the next slot");
        assert_eq!(
            reserved.backup, "refs/gitmonger/backup/main/8",
            "backup reservation after collision with {colliding}"
        );
        assert_eq!(
            reserved.run, "refs/gitmonger/run/main/8",
            "collision with {colliding}"
        );
        assert_eq!(
            backend.values,
            BTreeMap::from([
                ("refs/heads/main".into(), "source".into()),
                ("refs/gitmonger/backup/main/7".into(), colliding.into()),
                ("refs/gitmonger/backup/main/8".into(), "source".into()),
            ]),
            "collision with {colliding}"
        );
    }
}
