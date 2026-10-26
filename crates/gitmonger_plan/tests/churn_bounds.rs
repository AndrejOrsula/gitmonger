//! Public churn planner checks for constructed evidence resource limits.
#![forbid(unsafe_code)]

use std::error::Error;

use gitmonger_core::order::Analysis;
use gitmonger_fixtures::GitRepository;
use gitmonger_plan::{Churn, PlanContext, PlannerBackend};
use gitmonger_vcs::churn;
use gitmonger_vcs::churn::{
    ChangedPaths, MAX_CHANGED_PATHS, MAX_COCHANGE_PAIRS, MAX_HISTORY_COMMITS, PathEvidence,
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
    for path in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        repository.write_file(path, b"base\n")?;
    }
    repository.add_all()?;
    repository.commit_at("root", 1_700_000_000)?;

    for round in 0..2 {
        for path in ["a.txt", "c.txt", "d.txt"] {
            repository.write_file(path, format!("{path}-{round}\n").as_bytes())?;
        }
        repository.add_all()?;
        let message = format!("chain-{round}");
        repository.commit_at(&message, 1_700_000_001 + i64::from(round))?;
    }
    for round in 0..2 {
        for path in ["b.txt", "e.txt"] {
            repository.write_file(path, format!("{path}-{round}\n").as_bytes())?;
        }
        repository.add_all()?;
        let message = format!("pair-{round}");
        repository.commit_at(&message, 1_700_000_003 + i64::from(round))?;
    }
    for path in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        repository.write_file(path, b"target\n")?;
    }
    repository.add_all()?;
    let target = repository.commit_at("target", 1_700_000_005)?;
    Ok((repository, target))
}

#[test]
fn public_propose_accepts_exact_path_and_origin_bounds() -> TestResult {
    let (repository, target) = path_boundary_repository()?;
    let analysis = Analysis::read(repository.path(), &target, "auto")?;
    let mut evidence = churn::changed_paths(repository.path(), &target, "auto")?;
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
    let evidence = churn::changed_paths(repository.path(), &target, "auto")?;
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
    let mut evidence = churn::changed_paths(repository.path(), &target, "auto")?;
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
    let mut evidence = churn::changed_paths(repository.path(), &target, "auto")?;
    ensure(
        evidence.cochanges.len() > 1,
        "fixture needs multiple co-change records",
    )?;

    // Reversing the chain can change its union-find root relative to the
    // separate component. The serialized plan must retain canonical order.
    evidence.cochanges.retain(|pair| {
        (pair.left == "a.txt" && pair.right == "c.txt")
            || (pair.left == "b.txt" && pair.right == "e.txt")
            || (pair.left == "c.txt" && pair.right == "d.txt")
    });
    let before = propose(&analysis, &evidence)?;
    ensure(
        before.units.len() == 2,
        "fixture did not produce two components",
    )?;
    ensure(
        before
            .units
            .iter()
            .any(|unit| unit.paths == ["a.txt", "c.txt", "d.txt"]),
        "chain component differs",
    )?;
    ensure(
        before
            .units
            .iter()
            .any(|unit| unit.paths == ["b.txt", "e.txt"]),
        "separate component differs",
    )?;
    let before_json = serde_json::to_vec(&before)?;

    evidence.paths.reverse();
    for path in &mut evidence.paths {
        path.base_origins.reverse();
    }
    evidence.cochanges.reverse();
    for pair in &mut evidence.cochanges {
        pair.commits.reverse();
    }

    let proposal = propose(&analysis, &evidence);
    let proposal = proposal?;
    ensure(
        serde_json::to_vec(&proposal)? == before_json,
        "reordered evidence changed serialized plan ordering",
    )?;
    let first_paths = proposal
        .units
        .iter()
        .filter_map(|unit| unit.paths.first())
        .collect::<Vec<_>>();
    ensure(
        first_paths.windows(2).all(|paths| paths[0] < paths[1]),
        "units are not ordered by their canonical first path",
    )?;
    Ok(())
}

#[test]
fn public_propose_rejects_duplicate_cochange_commit_observations() -> TestResult {
    let (repository, target) = cochange_repository()?;
    let analysis = Analysis::read(repository.path(), &target, "auto")?;
    let mut evidence = churn::changed_paths(repository.path(), &target, "auto")?;
    let valid_evidence = evidence.clone();
    let expected = propose(&analysis, &valid_evidence)?;
    let mut case_variant_evidence = valid_evidence.clone();
    for commit in &mut case_variant_evidence.history {
        commit.oid = commit.oid.to_ascii_uppercase();
    }
    for pair in &mut case_variant_evidence.cochanges {
        for oid in &mut pair.commits {
            *oid = oid
                .bytes()
                .enumerate()
                .map(|(index, byte)| {
                    let byte = if index % 2 == 0 {
                        byte.to_ascii_uppercase()
                    } else {
                        byte.to_ascii_lowercase()
                    };
                    char::from(byte)
                })
                .collect();
        }
    }
    ensure(
        propose(&analysis, &case_variant_evidence)? == expected,
        "hex case-equivalent commit evidence changed the proposal",
    )?;
    let Some(pair) = evidence
        .cochanges
        .iter_mut()
        .find(|pair| pair.left == "a.txt" && pair.right == "c.txt")
    else {
        return Err("co-change fixture did not retain the a/c pair".into());
    };
    let observed_oid = pair.commits[0].clone();
    pair.commits = vec![observed_oid.clone(), observed_oid];

    let Err(error) = propose(&analysis, &evidence) else {
        return Err("duplicate observations must not satisfy the repetition threshold".into());
    };
    ensure(
        error.code() == "churn.coverage",
        "duplicate observation error code differs",
    )?;

    let mut duplicate_history = valid_evidence;
    let mut duplicate_commit = duplicate_history.history[0].clone();
    let equivalent_history_oid = duplicate_commit.oid.to_ascii_uppercase();
    ensure(
        equivalent_history_oid != duplicate_commit.oid,
        "fixture history id has no alphabetic hexadecimal digits",
    )?;
    duplicate_commit.oid = equivalent_history_oid;
    duplicate_history.history.push(duplicate_commit);
    let Err(error) = propose(&analysis, &duplicate_history) else {
        return Err("case-variant duplicate history records must be rejected".into());
    };
    ensure(
        error.code() == "churn.coverage",
        "duplicate history error code differs",
    )?;
    Ok(())
}

#[test]
fn public_propose_groups_hex_case_equivalent_origins() -> TestResult {
    let (repository, target) = cochange_repository()?;
    let analysis = Analysis::read(repository.path(), &target, "auto")?;
    let mut evidence = churn::changed_paths(repository.path(), &target, "auto")?;
    evidence.cochanges.clear();
    for path in &mut evidence.paths {
        path.base_origins.clear();
    }

    let origin_spellings = [
        ("a.txt", "0123456789abcdef0123456789abcdef01234567"),
        ("b.txt", "0123456789ABCDEF0123456789ABCDEF01234567"),
        ("c.txt", "0123456789aBcDeF0123456789aBcDeF01234567"),
    ];
    for (name, oid) in origin_spellings {
        let Some(path) = evidence.paths.iter_mut().find(|path| path.path == name) else {
            return Err(format!("missing fixture path {name}").into());
        };
        path.base_origins.push(oid.to_owned());
    }

    let proposal = propose(&analysis, &evidence)?;
    ensure(
        proposal
            .units
            .iter()
            .any(|unit| unit.paths == ["a.txt", "b.txt", "c.txt"]),
        "hex case variants of one origin were not grouped",
    )?;
    ensure(
        proposal.units.iter().any(|unit| unit.paths == ["d.txt"])
            && proposal.units.iter().any(|unit| unit.paths == ["e.txt"]),
        "unrelated paths were coupled by origin normalization",
    )?;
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
    let evidence = churn::changed_paths(repository.path(), &target, "auto")?;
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
