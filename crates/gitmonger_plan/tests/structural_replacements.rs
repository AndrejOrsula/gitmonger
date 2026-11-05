//! Planner regressions for leaf-to-directory replacements at tree prefixes.

use gitmonger_core::order::Analysis;
use gitmonger_fixtures::GitRepository;
use gitmonger_plan::{Churn, PlanContext};
use gitmonger_vcs::churn;

fn unit_index(units: &[gitmonger_core::Unit], path: &str) -> Option<usize> {
    units.iter().position(|unit| {
        unit.paths.iter().any(|candidate| candidate == path)
            || unit.hunks.iter().any(|hunk| hunk.path == path)
    })
}

fn ensure(condition: bool, message: impl Into<String>) -> Result<(), Box<dyn std::error::Error>> {
    if condition {
        Ok(())
    } else {
        Err(std::io::Error::other(message.into()).into())
    }
}

fn ensure_eq<T: std::fmt::Debug + PartialEq>(
    left: &T,
    right: &T,
    message: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    ensure(
        left == right,
        format!("{message}: left={left:?}, right={right:?}"),
    )
}

fn assert_replacement_grouping(
    repository: &GitRepository,
    target: &str,
    anchor: &str,
    member: &str,
    lookalike: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use gitmonger_plan::PlannerBackend;

    let analysis = Analysis::read(repository.path(), target, "auto")?;
    let dependency = gitmonger_plan::dependency(repository.path(), target)?;
    ensure(
        dependency.report.ok(),
        format!("dependency findings: {:?}", dependency.report.findings),
    )?;
    let directory = gitmonger_plan::directory(&analysis.snapshot)?;
    let evidence = churn::changed_paths(repository.path(), target, "auto")?;
    let churn = Churn::new(&analysis, &evidence).propose(&PlanContext {
        snapshot: &analysis.snapshot,
    })?;

    for units in [&dependency.plan.units, &directory.units] {
        let anchor_unit = unit_index(units, anchor)
            .ok_or_else(|| std::io::Error::other(format!("no unit contains {anchor}")))?;
        let member_unit = unit_index(units, member)
            .ok_or_else(|| std::io::Error::other(format!("no unit contains {member}")))?;
        let lookalike_unit = unit_index(units, lookalike)
            .ok_or_else(|| std::io::Error::other(format!("no unit contains {lookalike}")))?;
        ensure_eq(
            &anchor_unit,
            &member_unit,
            "structural paths must share a unit",
        )?;
        ensure(
            anchor_unit != lookalike_unit,
            format!("component-prefix lookalike {lookalike} joined {anchor}"),
        )?;
    }
    let anchor_unit = unit_index(&churn.units, anchor)
        .ok_or_else(|| std::io::Error::other(format!("no churn unit contains {anchor}")))?;
    let member_unit = unit_index(&churn.units, member)
        .ok_or_else(|| std::io::Error::other(format!("no churn unit contains {member}")))?;
    ensure_eq(
        &anchor_unit,
        &member_unit,
        "churn structural paths must share a unit",
    )
}

#[test]
fn leaf_to_directory_replacement_keeps_all_target_leaves_and_rename_together() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("assets", b"old leaf\n")
        .expect("leaf");
    repository
        .write_file("old/gui/icon.png", b"same image\n")
        .expect("rename source");
    repository
        .write_file("assets-old/icon.png", b"before\n")
        .expect("lookalike");
    repository.add_all().expect("stage base");
    repository
        .commit_at("base", 1_700_000_000)
        .expect("base commit");

    repository.remove_file("assets").expect("remove leaf");
    repository
        .rename("old/gui/icon.png", "assets/gui/icon.png")
        .expect("move image under replacement");
    repository
        .write_file("assets/gui/other.png", b"new image\n")
        .expect("second target leaf");
    repository
        .write_file("assets-old/icon.png", b"after\n")
        .expect("modify lookalike");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("replace leaf with directory", 1_700_000_001)
        .expect("target commit");

    assert_replacement_grouping(
        &repository,
        &target,
        "assets",
        "assets/gui/other.png",
        "assets-old/icon.png",
    )
    .expect("planner structural grouping");
    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");
    let dependency =
        gitmonger_plan::dependency(repository.path(), &target).expect("dependency plan");
    assert_eq!(
        unit_index(&dependency.plan.units, "assets/gui/icon.png").expect("renamed target unit"),
        unit_index(&dependency.plan.units, "old/gui/icon.png").expect("rename source unit"),
        "the structural group must retain the full rename pair"
    );
    assert!(
        analysis.snapshot.renames.contains(&(
            "old/gui/icon.png".to_owned(),
            "assets/gui/icon.png".to_owned()
        )),
        "analysis must preserve the detected rename pair"
    );
}

#[test]
fn directory_to_leaf_replacement_keeps_all_removed_leaves_together() {
    let repository = GitRepository::new().expect("repository");
    repository
        .write_file("assets/gui/icon.png", b"old image\n")
        .expect("old leaf");
    repository
        .write_file("assets/sub/other.png", b"other old image\n")
        .expect("second old leaf");
    repository
        .write_file("assets-old/icon.png", b"before\n")
        .expect("lookalike");
    repository.add_all().expect("stage base");
    repository
        .commit_at("base", 1_700_000_000)
        .expect("base commit");

    repository
        .remove_file("assets/gui/icon.png")
        .expect("remove first leaf");
    repository
        .remove_file("assets/sub/other.png")
        .expect("remove second leaf");
    std::fs::remove_dir_all(repository.path().join("assets")).expect("remove empty directories");
    repository
        .write_file("assets", b"new leaf\n")
        .expect("replacement leaf");
    repository
        .write_file("assets-old/icon.png", b"after\n")
        .expect("modify lookalike");
    repository.add_all().expect("stage target");
    let target = repository
        .commit_at("replace directory with leaf", 1_700_000_001)
        .expect("target commit");

    assert_replacement_grouping(
        &repository,
        &target,
        "assets",
        "assets/sub/other.png",
        "assets-old/icon.png",
    )
    .expect("planner structural grouping");
    let analysis = Analysis::read(repository.path(), &target, "auto").expect("analysis");
    let dependency =
        gitmonger_plan::dependency(repository.path(), &target).expect("dependency plan");
    assert_eq!(
        unit_index(&dependency.plan.units, "assets/gui/icon.png").expect("first removed unit"),
        unit_index(&dependency.plan.units, "assets/sub/other.png").expect("second removed unit"),
        "all removed leaves must share one structural unit"
    );
    assert_eq!(
        analysis.snapshot.renames,
        Vec::<(String, String)>::new(),
        "directory-to-leaf replacement must not be classified as a rename"
    );
}
