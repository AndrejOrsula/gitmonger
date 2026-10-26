//! Multi-unit blob replay fixture.

use std::path::PathBuf;

use super::git_repository::{INITIAL_TIMESTAMP, TARGET_TIMESTAMP};
use super::{FixtureRepository, GitRepository, PlanUnit, ReferencePlan, Result};

/// The 68-unit, 86-path fixture used by replay tests.
#[derive(Debug)]
pub struct BlobFixture {
    fixture: FixtureRepository,
    plan: ReferencePlan,
    plan_toml: String,
    paths: Vec<PathBuf>,
}

impl BlobFixture {
    /// Access the fixture repository and its commit ids.
    #[must_use]
    pub fn fixture(&self) -> &FixtureRepository {
        &self.fixture
    }

    /// Access the structured 68-unit reference plan.
    #[must_use]
    pub fn plan(&self) -> &ReferencePlan {
        &self.plan
    }

    /// Return the reference plan as TOML.
    #[must_use]
    pub fn reference_plan(&self) -> &str {
        &self.plan_toml
    }

    /// Return the 86 changed paths in plan order.
    #[must_use]
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }
}

/// Build the 68-unit, 86-path replay fixture.
///
/// # Errors
///
/// Returns [`crate::Error`] if the temporary repository or its Git commits cannot be
/// created.
pub fn blob_fixture() -> Result<BlobFixture> {
    let repository = GitRepository::new()?;
    repository.add_all()?;
    let base = repository.commit_at("fixture: 68-unit base", INITIAL_TIMESTAMP)?;

    let mut units = Vec::with_capacity(68);
    let mut paths = Vec::with_capacity(86);
    for unit_number in 1..=68 {
        let mut unit_paths = Vec::with_capacity(if unit_number <= 18 { 2 } else { 1 });
        let first = if unit_number <= 18 {
            PathBuf::from(format!("changes/unit-{unit_number:02}-a.txt"))
        } else {
            PathBuf::from(format!("changes/unit-{unit_number:02}.txt"))
        };
        let first_contents = format!("fixture unit {unit_number:02}, path a\n");
        repository.write_file(&first, first_contents.as_bytes())?;
        paths.push(first.clone());
        unit_paths.push(first);
        if unit_number <= 18 {
            let second = PathBuf::from(format!("changes/unit-{unit_number:02}-b.txt"));
            let second_contents = format!("fixture unit {unit_number:02}, path b\n");
            repository.write_file(&second, second_contents.as_bytes())?;
            paths.push(second.clone());
            unit_paths.push(second);
        }
        units.push(PlanUnit {
            message: format!("feat(fixture): add unit {unit_number:02}"),
            paths: unit_paths,
        });
    }
    repository.add_all()?;
    let target = repository.commit_at("fixture: 68-unit target", TARGET_TIMESTAMP)?;
    let plan = ReferencePlan {
        base_oid: base.clone(),
        target_oid: target.clone(),
        units,
    };
    let plan_toml = plan.to_toml()?;
    Ok(BlobFixture {
        fixture: FixtureRepository::new(repository, base, target),
        plan,
        plan_toml,
        paths,
    })
}
