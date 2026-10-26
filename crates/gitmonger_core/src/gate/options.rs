use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Whether an explicitly requested gate may reuse repository-local evidence.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    /// Read and, during apply, update tree-keyed Git notes.
    #[default]
    Use,
    /// Execute every gate without reading or updating notes.
    Bypass,
}

/// Explicit gate request, resolved by the caller from flags or plan policy.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GateOptions {
    /// Executable followed by its literal arguments; never shell input.
    pub argv: Vec<String>,
    /// Continue after unit failures, while still refusing publication.
    pub keep_going: bool,
    /// Repository-local cache behavior.
    pub cache: CacheMode,
    /// Wall-clock limit for each gate invocation. A gate that is still running
    /// when it elapses has its process group killed and fails its stage with
    /// a `gate.timeout` warning. `None` waits for the gate to exit. The limit
    /// is not part of the gate identity, so it does not affect the cache.
    pub timeout: Option<Duration>,
}

/// Position of a gate invocation in the baseline/series sequence.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GateStage {
    /// Original target's parent.
    Base,
    /// Original target commit.
    Target,
    /// One-based output unit.
    Unit {
        /// Position of the output commit in its plan or audited range.
        unit: usize,
    },
    /// One-based rewritten descendant after the split prefix.
    Descendant {
        /// Position of the rewritten descendant in the source suffix.
        descendant: usize,
    },
}

impl GateStage {
    /// Return the one-based plan-unit position; baselines and descendants have
    /// no plan-unit index.
    #[must_use]
    pub const fn unit(&self) -> Option<usize> {
        match self {
            Self::Unit { unit } => Some(*unit),
            Self::Base | Self::Target | Self::Descendant { .. } => None,
        }
    }

    /// Failure code for a nonzero raw subprocess status at this stage.
    #[must_use]
    pub const fn failure_code(&self) -> &'static str {
        match self {
            Self::Base => "gate.base_failed",
            Self::Target => "gate.target_failed",
            Self::Unit { .. } => "gate.failed",
            Self::Descendant { .. } => "gate.descendant_failed",
        }
    }
}
