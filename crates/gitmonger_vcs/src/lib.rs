#![forbid(unsafe_code)]
//! Version-control backend boundary and implementations.

pub mod checkout;
pub mod churn;
pub mod date;
pub mod diff;
mod git_command;
pub mod hash;
pub mod hunks;
pub mod inspect;
pub mod limits;
pub mod notes;
pub mod operation_lock;
pub mod process;
mod revision;
pub mod write;

pub use checkout::{CheckoutState, Dirty};
pub use diff::{DiffError, TextEdit, line_count, line_edits, spans_overlap};
pub use inspect::{ChangedEntry, Error, GitBackend, RangeInput, RangeSource, Snapshot, TreeEntry};
pub use operation_lock::{
    LockInspection, LockOwner, OperationLock, OwnerState, inspect_lock, remove_stale_lock,
};
pub use write::{
    BackendError, CommitRecord, CommitSpec, HunkEdit, Published, RefEdit, RefValue, RepoState,
    SignMode, Signature, Storage, VcsBackend, Writer,
};
