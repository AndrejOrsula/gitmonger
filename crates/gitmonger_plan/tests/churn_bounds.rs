//! Public churn planner checks for constructed evidence resource limits.
#![forbid(unsafe_code)]

use std::error::Error;

use gitmonger_core::order::Analysis;
use gitmonger_fixtures::GitRepository;
use gitmonger_plan::{Churn, PlanContext, PlannerBackend};
use gitmonger_vcs::churn::{
    ChangedPaths, MAX_CHANGED_PATHS, MAX_COCHANGE_PAIRS, MAX_HISTORY_COMMITS, PathEvidence,
    changed_paths,
};

type TestResult = Result<(), Box<dyn Error>>;

fn ensure(condition: bool, message: &str) -> TestResult {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn propose<'a>(
    analysis: &'a Analysis,
    evidence: &'a ChangedPaths,
) -> Result<gitmonger_plan::DraftPlan, gitmonger_plan::ChurnError> {
    Churn::new(analysis, evidence).propose(&PlanContext {
        snapshot: &analysis.snapshot,
    })
}

fn path_boundary_repository() -> Result<(GitRepository, String), Box<dyn Error>> {
    let repository = GitRepository::new()?;
    for index in 0..MAX_CHANGED_PATHS {
        repository.write_file(format!("files/{index:04}.txt"), b"base\n")?;
    }
    repository.add_all()?;
    repository.commit_at("base", 1_700_000_000)?;
    for index in 0..MAX_CHANGED_PATHS {
        repository.write_file(format!("files/{index:04}.txt"), b"target\n")?;
    }
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;
    Ok((repository, target))
}

fn cochange_repository() -> Result<(GitRepository, String), Box<dyn Error>> {
    let repository = GitRepository::new()?;
    repository.write_file("a.txt", b"base\n")?;
    repository.write_file("b.txt", b"base\n")?;
    repository.write_file("c.txt", b"base\n")?;
    repository.add_all()?;
    repository.commit_at("root", 1_700_000_000)?;
    for (message, contents, timestamp) in [
        ("first", b"first\n".as_slice(), 1_700_000_001),
        ("second", b"second\n".as_slice(), 1_700_000_002),
    ] {
        repository.write_file("a.txt", contents)?;
        repository.write_file("b.txt", contents)?;
        repository.write_file("c.txt", contents)?;
        repository.add_all()?;
        repository.commit_at(message, timestamp)?;
    }
    repository.write_file("a.txt", b"target\n")?;
    repository.write_file("b.txt", b"target\n")?;
    repository.write_file("c.txt", b"target\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_003)?;
    Ok((repository, target))
}

#[test]
fn public_propose_accepts_exact_path_and_origin_bounds() -> TestResult {
    let (repository, target) = path_boundary_repository()?;
    let analysis = Analysis::read(repository.path(), &target, "auto")?;
    let mut evidence = changed_paths(repository.path(), &target, "auto")?;
    ensure(
        evidence.paths.len() == MAX_CHANGED_PATHS,
        "collector path count differs from exact bound",
    )?;
    evidence.paths[0].base_origins = (0..MAX_HISTORY_COMMITS)
        .map(|index| format!("{index:040x}"))
        .collect();
    let proposal = propose(&analysis, &evidence);
    ensure(proposal.is_ok(), "exact evidence bounds were rejected")?;

    evidence.paths[0]
        .base_origins
        .push(format!("{MAX_HISTORY_COMMITS:040x}"));
    let Err(error) = propose(&analysis, &evidence) else {
        return Err("over-limit origins must fail before planner work".into());
    };
    ensure(
        error.code() == "churn.resources",
        "origin error code differs",
    )?;
    Ok(())
}

#[test]
fn public_propose_rejects_over_limit_path_and_pair_vectors() -> TestResult {
    let (repository, target) = path_boundary_repository()?;
    let analysis = Analysis::read(repository.path(), &target, "auto")?;
    let evidence = changed_paths(repository.path(), &target, "auto")?;
    let mut too_many_paths = evidence.clone();
    too_many_paths.paths.push(PathEvidence {
        path: "zzzz-extra.txt".to_owned(),
        base_origins: Vec::new(),
    });
    let Err(error) = propose(&analysis, &too_many_paths) else {
        return Err("over-limit path inventory must be rejected".into());
    };
    ensure(error.code() == "churn.resources", "path error code differs")?;

    let (repository, target) = cochange_repository()?;
    let analysis = Analysis::read(repository.path(), &target, "auto")?;
    let mut evidence = changed_paths(repository.path(), &target, "auto")?;
    let proposal = propose(&analysis, &evidence);
    ensure(proposal.is_ok(), "collector evidence was rejected")?;
    let Some(pair) = evidence.cochanges.first().cloned() else {
        return Err("co-change fixture did not retain a repeated pair".into());
    };
    evidence.cochanges.resize(MAX_COCHANGE_PAIRS + 1, pair);
    let Err(error) = propose(&analysis, &evidence) else {
        return Err("over-limit pair records must be rejected".into());
    };
    ensure(error.code() == "churn.resources", "pair error code differs")?;
    Ok(())
}

#[test]
fn public_propose_accepts_equivalent_reordered_evidence() -> TestResult {
    let (repository, target) = cochange_repository()?;
    let analysis = Analysis::read(repository.path(), &target, "auto")?;
    let mut evidence = changed_paths(repository.path(), &target, "auto")?;
    ensure(
        evidence.cochanges.len() > 1,
        "fixture needs multiple co-change records",
    )?;

    evidence.paths.reverse();
    for path in &mut evidence.paths {
        path.base_origins.reverse();
    }
    evidence.cochanges.reverse();
    for pair in &mut evidence.cochanges {
        pair.commits.reverse();
    }

    let proposal = propose(&analysis, &evidence);
    ensure(proposal.is_ok(), "reordered evidence was rejected")?;
    Ok(())
}

#[test]
fn churn_units_keep_leaf_directory_replacements_together() -> TestResult {
    let repository = GitRepository::new()?;
    repository.write_file("assets-old/icon.png", b"lookalike base\n")?;
    repository.add_all()?;
    repository.commit_at("lookalike base", 1_699_999_999)?;

    repository.write_file("assets", b"old leaf\n")?;
    repository.write_file("old/gui/icon.png", b"icon\n")?;
    repository.add_all()?;
    repository.commit_at("base", 1_700_000_000)?;

    repository.remove_file("assets")?;
    repository.remove_file("old/gui/icon.png")?;
    repository.write_file("assets/gui/icon.png", b"icon\n")?;
    repository.write_file("assets/gui/other.png", b"other\n")?;
    repository.write_file("assets-old/icon.png", b"lookalike target\n")?;
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_001)?;

    let analysis = Analysis::read(repository.path(), &target, "auto")?;
    let evidence = changed_paths(repository.path(), &target, "auto")?;
    let plan = propose(&analysis, &evidence)?;
    ensure(
        plan.units.iter().any(|unit| {
            unit.paths.iter().any(|path| path == "assets")
                && unit.paths.iter().any(|path| path == "assets/gui/icon.png")
                && unit.paths.iter().any(|path| path == "assets/gui/other.png")
                && unit.paths.iter().any(|path| path == "old/gui/icon.png")
        }),
        "leaf-directory replacement paths were split",
    )?;
    ensure(
        plan.units
            .iter()
            .any(|unit| unit.paths == ["assets-old/icon.png"]),
        "lookalike path was coupled",
    )?;
    Ok(())
}
