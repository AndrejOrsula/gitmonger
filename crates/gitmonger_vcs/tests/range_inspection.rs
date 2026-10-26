#![forbid(unsafe_code)]
//! range inspection acceptance tests.

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::error::Error as StdError;
    use std::fs;
    use std::path::{Path, PathBuf};

    use gitmonger_fixtures::GitRepository;
    use gitmonger_fixtures::ranges::range_fixture;
    use gitmonger_vcs::{Error, GitBackend};

    type FileState = Vec<(PathBuf, Vec<u8>)>;

    fn file_state(root: &Path) -> Result<FileState, Box<dyn StdError>> {
        fn visit(
            root: &Path,
            path: &Path,
            files: &mut Vec<(PathBuf, Vec<u8>)>,
        ) -> Result<(), Box<dyn StdError>> {
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    visit(root, &path, files)?;
                } else if entry.file_type()?.is_file() {
                    files.push((path.strip_prefix(root)?.to_owned(), fs::read(path)?));
                }
            }
            Ok(())
        }

        let mut files = Vec::new();
        visit(root, root, &mut files)?;
        files.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        Ok(files)
    }

    #[test]
    fn range_uses_endpoint_net_changes_and_source_order() {
        (|| -> Result<(), Box<dyn StdError>> {
            let fixture = range_fixture(false)?;
            let backend = GitBackend::open(fixture.repository.path())?;
            let expression = format!("{}..{}", fixture.base, fixture.head);
            let before = file_state(fixture.repository.path())?;

            let snapshot = backend.inspect(&expression, "auto")?;

            let after = file_state(fixture.repository.path())?;
            assert_eq!(before, after);
            assert_eq!(snapshot.base, fixture.base);
            assert_eq!(snapshot.target, fixture.head);
            assert_eq!(snapshot.plan_target(), expression);
            assert_eq!(
                snapshot
                    .changes
                    .iter()
                    .map(|change| change.path.as_str())
                    .collect::<Vec<_>>(),
                ["delete-readd.txt", "net-added.txt"],
            );
            let range = snapshot.range.as_ref().ok_or("missing range input")?;
            assert_eq!(
                range
                    .commits
                    .iter()
                    .map(|commit| commit.oid.as_str())
                    .collect::<Vec<_>>(),
                fixture.commits,
            );
            assert_eq!(range.commits.len(), 5);
            assert!(
                range
                    .commits
                    .iter()
                    .all(|commit| !commit.message.is_empty())
            );
            Ok(())
        })()
        .expect("range net changes");
    }

    #[test]
    fn range_parser_is_strict_and_explicit_base_must_match() {
        (|| -> Result<(), Box<dyn StdError>> {
            let fixture = range_fixture(false)?;
            let backend = GitBackend::open(fixture.repository.path())?;
            let malformed = [
                "..HEAD".to_owned(),
                "HEAD..".to_owned(),
                "HEAD...HEAD".to_owned(),
                "HEAD..HEAD..HEAD".to_owned(),
                "HEAD..HEAD".to_owned(),
            ];
            for expression in malformed {
                let error = backend
                    .inspect(&expression, "auto")
                    .expect_err("malformed or empty range");
                assert_eq!(error.code(), "repo.invalid_range", "{expression}");
            }

            let mismatch = backend
                .inspect(
                    &format!("{}..{}", fixture.base, fixture.head),
                    &fixture.commits[0],
                )
                .expect_err("mismatched explicit base");
            assert_eq!(mismatch.code(), "repo.invalid_range");

            let explicit = backend.inspect(
                &format!("{}..{}", fixture.base, fixture.head),
                &fixture.base,
            )?;
            assert_eq!(explicit.base, fixture.base);
            Ok(())
        })()
        .expect("strict range parser");
    }

    #[test]
    fn range_rejects_merges_and_unreachable_bases() {
        (|| -> Result<(), Box<dyn StdError>> {
            let repository = GitRepository::new()?;
            repository.write_file("base.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("main.txt", b"main\n")?;
            repository.add_all()?;
            repository.commit_at("main", 1_700_000_001)?;
            repository.git(&["checkout", "--quiet", "-b", "side", &base])?;
            repository.write_file("side.txt", b"side\n")?;
            repository.add_all()?;
            repository.commit_at("side", 1_700_000_002)?;
            repository.git(&["checkout", "--quiet", "main"])?;
            repository.git(&["merge", "--quiet", "--no-ff", "--no-edit", "side"])?;
            let merge_head = repository.head_oid()?;

            let backend = GitBackend::open(repository.path())?;
            let merge = backend
                .inspect(&format!("{base}..{merge_head}"), "auto")
                .expect_err("merge range");
            assert_eq!(merge.code(), "repo.non_linear_range");

            repository.git(&["checkout", "--quiet", "--orphan", "unrelated"])?;
            repository.git(&["rm", "--quiet", "-r", "--cached", "."])?;
            repository.write_file("unrelated.txt", b"unrelated\n")?;
            repository.add_all()?;
            let unrelated = repository.commit_at("unrelated", 1_700_000_003)?;
            repository.git(&["checkout", "--quiet", "main"])?;
            let unreachable = backend
                .inspect(&format!("{unrelated}..{merge_head}"), "auto")
                .expect_err("unreachable base");
            assert_eq!(unreachable.code(), "repo.non_linear_range");
            Ok(())
        })()
        .expect("linear range validation");
    }

    #[test]
    fn non_range_snapshot_has_no_range_and_keeps_plan_target() {
        (|| -> Result<(), Box<dyn StdError>> {
            let repository = GitRepository::new()?;
            repository.write_file("file.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("file.txt", b"target\n")?;
            repository.add_all()?;
            let target = repository.commit_at("target", 1_700_000_001)?;
            let snapshot = GitBackend::open(repository.path())?.inspect(&target, "auto")?;

            assert!(snapshot.range.is_none());
            assert_eq!(snapshot.base, base);
            assert_eq!(snapshot.target, target);
            assert_eq!(snapshot.plan_target(), target);
            Ok(())
        })()
        .expect("single commit snapshot");
    }

    #[test]
    fn range_changes_do_not_include_reverted_paths() {
        (|| -> Result<(), Box<dyn StdError>> {
            let fixture = range_fixture(false)?;
            let backend = GitBackend::open(fixture.repository.path())?;
            let snapshot =
                backend.inspect(&format!("{}..{}", fixture.base, fixture.head), "auto")?;
            let paths = snapshot
                .changes
                .iter()
                .map(|change| change.path.as_str())
                .collect::<BTreeSet<_>>();
            assert!(!paths.contains("stable.txt"));
            assert_eq!(paths, BTreeSet::from(["delete-readd.txt", "net-added.txt"]));
            Ok(())
        })()
        .expect("net range paths");
    }

    #[test]
    fn range_source_preserves_author_timezone_offset() {
        (|| -> Result<(), Box<dyn StdError>> {
            let repository = GitRepository::new()?;
            repository.write_file("file.txt", b"base\n")?;
            repository.add_all()?;
            let base = repository.commit_at("base", 1_700_000_000)?;
            repository.write_file("file.txt", b"target\n")?;
            repository.add_all()?;
            let mut command = repository.command();
            let output = command
                .args([
                    "commit",
                    "--quiet",
                    "--no-verify",
                    "--no-gpg-sign",
                    "-m",
                    "offset source",
                ])
                .env("GIT_AUTHOR_NAME", "Offset Author")
                .env("GIT_AUTHOR_EMAIL", "offset@gitmonger.invalid")
                .env("GIT_AUTHOR_DATE", "@1700000001 +0530")
                .env("GIT_COMMITTER_NAME", "Fixture Committer")
                .env("GIT_COMMITTER_EMAIL", "committer@gitmonger.invalid")
                .env("GIT_COMMITTER_DATE", "@1700000001 +0000")
                .output()?;
            assert!(
                output.status.success(),
                "fixture commit failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let head = repository.head_oid()?;

            let backend = GitBackend::open(repository.path())?;
            let snapshot = backend.inspect(&format!("{base}..{head}"), "auto")?;
            let source = snapshot
                .range
                .as_ref()
                .and_then(|range| range.commits.first())
                .ok_or("missing source commit")?;
            assert_eq!(source.author.name, "Offset Author");
            assert_eq!(source.author.email, "offset@gitmonger.invalid");
            assert_eq!(source.author.seconds, 1_700_000_001);
            assert_eq!(source.author.offset, 5 * 60 * 60 + 30 * 60);
            Ok(())
        })()
        .expect("range author offset");
    }

    #[test]
    fn range_error_types_keep_stable_codes() {
        let invalid = Error::InvalidRange {
            range: "bad".into(),
            message: "bad".into(),
        };
        let nonlinear = Error::NonLinearRange {
            range: "bad".into(),
            message: "bad".into(),
        };
        assert_eq!(invalid.code(), "repo.invalid_range");
        assert_eq!(nonlinear.code(), "repo.non_linear_range");
    }
}
