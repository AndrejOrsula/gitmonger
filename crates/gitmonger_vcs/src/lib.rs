#![forbid(unsafe_code)]
//! Version-control backend boundary and implementations.

pub mod checkout;
pub mod churn;
pub mod date;
pub mod diff;
pub mod gate_lock;
pub mod hash;
pub mod hunks;
pub mod inspect;
pub mod notes;
pub mod write;

pub use checkout::{CheckoutState, Dirty};
pub use diff::{DiffError, TextEdit, line_count, line_edits, spans_overlap};
pub use gate_lock::GateLock;
pub use inspect::{ChangedEntry, Error, GitBackend, RangeInput, RangeSource, Snapshot, TreeEntry};
pub use write::{
    BackendError, CommitRecord, CommitSpec, HunkEdit, Published, RefEdit, RefValue, RepoState,
    SignMode, Signature, Storage, VcsBackend, Writer,
};
