use gitmonger_core::{Snapshot, Unit};

/// Read-only input shared by planner backends.
#[derive(Debug, Clone)]
pub struct PlanContext<'a> {
    /// Resolved repository state, changed paths and advisory subject sample.
    pub snapshot: &'a Snapshot,
}

/// A planner's output: grouping, ordering and messages only.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DraftPlan {
    /// Ordered proposed commit units.
    pub units: Vec<Unit>,
}

/// Replaceable planning boundary; policy remains outside the backend output.
pub trait PlannerBackend {
    /// Backend-specific planning failure.
    type Error: std::error::Error;

    /// Propose ordered units for a read-only context.
    ///
    /// # Errors
    ///
    /// Returns the backend's error if it cannot produce a draft.
    fn propose(&self, context: &PlanContext<'_>) -> Result<DraftPlan, Self::Error>;
}
