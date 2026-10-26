//! Verified replay declarations and stable public re-exports.

mod prepare;
mod publish;
mod replay;
mod series;
mod slot;
mod types;

#[cfg(test)]
mod publication_tests;
#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod tests;

pub use replay::apply;
pub(crate) use series::hunk_edits;
pub use types::{
    AppliedCommit, AppliedDescendant, ApplyError, ApplyOptions, ApplyReport, ApplyTrailer,
};
