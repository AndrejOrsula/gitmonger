#![forbid(unsafe_code)]
//! Review regression for bounded historical churn traversal.

use std::error::Error as StdError;

use gitmonger_fixtures::GitRepository;
use gitmonger_vcs::churn::changed_paths;

#[test]
fn historical_churn_prunes_large_irrelevant_tree_changes() {
    let result: Result<(), Box<dyn StdError>> = (|| {
        let repository = GitRepository::new()?;
        repository.write_file("old/name.txt", b"same\n")?;
        repository.write_file("paired.txt", b"pair-0\n")?;
        repository.add_all()?;
        let _root = repository.commit_at("root", 1_700_000_000)?;

        repository.rename("old/name.txt", "new/name.txt")?;
        repository.write_file("paired.txt", b"pair-1\n")?;
        for index in 0..2_048_usize {
            repository.write_file(format!("irrelevant/{index:04}.txt"), b"historical noise\n")?;
        }
        repository.add_all()?;
        let _base = repository.commit_at("base", 1_700_000_001)?;

        repository.rename("new/name.txt", "old/name.txt")?;
        repository.write_file("paired.txt", b"pair-2\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_002)?;

        let first = changed_paths(repository.path(), &target, "auto")?;
        let second = changed_paths(repository.path(), &target, "auto")?;

        assert_eq!(first, second, "repeated churn traversal changed its result");
        assert_eq!(
            first.stats.changed_path_count, 3,
            "changed-path count includes unexpected paths"
        );
        assert_eq!(
            first.stats.historical_commit_count, 1,
            "historical traversal included an unexpected commit"
        );
        assert!(
            first.stats.history_tree_byte_count <= first.bounds.history_tree_total_bytes,
            "historical tree bytes exceeded the configured bound: {:?}",
            first.stats
        );
        assert!(
            first.stats.history_tree_visit_count <= first.bounds.history_tree_visits,
            "historical tree visits exceeded the configured bound: {:?}",
            first.stats
        );
        assert!(
            first.stats.history_tree_visit_count < 2_048,
            "irrelevant historical trees were not pruned: {:?}",
            first.stats
        );
        assert_eq!(
            first.history[0].paths,
            [
                "new/name.txt".to_owned(),
                "old/name.txt".to_owned(),
                "paired.txt".to_owned(),
            ],
            "rename-aware paths changed: {:?}",
            first.history[0].paths
        );
        assert!(
            first
                .history
                .iter()
                .flat_map(|commit| &commit.paths)
                .all(|path| !path.starts_with("irrelevant/")),
            "irrelevant historical paths leaked into churn results"
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn oversized_historical_commit_is_rejected_before_churn_materialization() {
    let result: Result<(), Box<dyn StdError>> = (|| {
        let repository = GitRepository::new()?;
        repository.write_file("tracked.txt", b"base\n")?;
        repository.add_all()?;
        repository.write_repeated("oversized-message.txt", b'x', 17 * 1024 * 1024)?;
        repository.git(&[
            "commit",
            "--quiet",
            "--no-verify",
            "--allow-empty",
            "-F",
            "oversized-message.txt",
        ])?;
        let _root = repository.head_oid()?;
        repository.remove_file("oversized-message.txt")?;

        for index in 0..110_usize {
            repository.write_file("history.txt", format!("history-{index}\n").as_bytes())?;
            repository.add_all()?;
            repository.commit_at("history", 1_700_000_001 + i64::try_from(index)?)?;
        }

        repository.write_file("tracked.txt", b"target\n")?;
        repository.add_all()?;
        let target = repository.commit_at("target", 1_700_000_111)?;

        let error = changed_paths(repository.path(), &target, "auto")
            .expect_err("oversized historical commit was accepted");
        assert_eq!(
            error.code(),
            "churn.resources",
            "unexpected error for oversized historical commit: {error}"
        );
        assert!(
            error.to_string().contains("historical"),
            "unexpected churn error: {error}"
        );
        Ok(())
    })();
    assert!(result.is_ok(), "{result:?}");
}
