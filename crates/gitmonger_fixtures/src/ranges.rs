//! range fixtures for endpoint-only path coverage and authorship checks.

use crate::process::{GIT_LIMITS, capture};
use crate::{Error, GitRepository, Result};

const BASE_TIMESTAMP: i64 = 1_700_000_000;
const AUTHOR_ONE_NAME: &str = "Range Author One";
const AUTHOR_ONE_EMAIL: &str = "range-one@gitmonger.invalid";
const AUTHOR_TWO_NAME: &str = "Range Author Two";
const AUTHOR_TWO_EMAIL: &str = "range-two@gitmonger.invalid";
const COMMITTER_NAME: &str = "gitmonger fixture";
const COMMITTER_EMAIL: &str = "fixture@gitmonger.invalid";
const RANGE_MESSAGES: [&str; 5] = [
    "fixture: range transient change\n\nCo-Authored-By: Contributor One <contributor-one@gitmonger.invalid>\nco-authored-by: Contributor One <contributor-one@gitmonger.invalid>\n",
    "fixture: range add net path\n\nCO-AUTHORED-BY: Contributor Two <contributor-two@gitmonger.invalid>\n",
    "fixture: range delete path\n\nCo-authored-by: Contributor One <contributor-one@gitmonger.invalid>\n",
    "fixture: range restore transient change\n\nCo-Authored-By: Contributor Two <contributor-two@gitmonger.invalid>\nco-Authored-by: Contributor Two <contributor-two@gitmonger.invalid>\n",
    "fixture: range re-add path\n\nCo-Authored-By: Contributor One <contributor-one@gitmonger.invalid>\nCO-authored-BY: Contributor Two <contributor-two@gitmonger.invalid>\n",
];

/// A deterministic five-commit range and its endpoint identities.
#[derive(Debug)]
pub struct RangeFixture {
    /// Temporary repository containing the range.
    pub repository: GitRepository,
    /// Commit immediately before the range.
    pub base: String,
    /// Range tip commit.
    pub head: String,
    /// The five commits in oldest-to-newest order.
    pub commits: Vec<String>,
}

/// Build the deterministic P4 range fixture.
///
/// The range changes `stable.txt` and restores it later, adds
/// `net-added.txt`, and deletes then re-adds `delete-readd.txt` with different
/// bytes. The endpoint diff therefore contains only one added path and one
/// modified path. When `multiple_authors` is true, the five source commits
/// alternate between two author identities; otherwise they all use the first
/// identity. Committer identity, timestamps, and trailer text are fixed.
///
/// # Errors
///
/// Returns [`Error`] if the temporary repository or one of its Git commands
/// cannot be created.
pub fn range_fixture(multiple_authors: bool) -> Result<RangeFixture> {
    let repository = GitRepository::new()?;
    repository.write_file("stable.txt", b"stable before\n")?;
    repository.write_file("delete-readd.txt", b"original bytes\n")?;
    repository.add_all()?;
    let base = repository.commit_at("fixture: range base", BASE_TIMESTAMP)?;

    let [
        message_one,
        message_two,
        message_three,
        message_four,
        message_five,
    ] = RANGE_MESSAGES;
    let mut commits = Vec::with_capacity(RANGE_MESSAGES.len());

    repository.write_file("stable.txt", b"stable transient\n")?;
    repository.add_all()?;
    commits.push(commit_with_identity(
        &repository,
        message_one,
        author_for(multiple_authors, 0),
        BASE_TIMESTAMP + 1,
    )?);

    repository.write_file("net-added.txt", b"present only at the range head\n")?;
    repository.add_all()?;
    commits.push(commit_with_identity(
        &repository,
        message_two,
        author_for(multiple_authors, 1),
        BASE_TIMESTAMP + 2,
    )?);

    repository.remove_file("delete-readd.txt")?;
    repository.add_all()?;
    commits.push(commit_with_identity(
        &repository,
        message_three,
        author_for(multiple_authors, 2),
        BASE_TIMESTAMP + 3,
    )?);

    repository.write_file("stable.txt", b"stable before\n")?;
    repository.add_all()?;
    commits.push(commit_with_identity(
        &repository,
        message_four,
        author_for(multiple_authors, 3),
        BASE_TIMESTAMP + 4,
    )?);

    repository.write_file("delete-readd.txt", b"different final bytes\n")?;
    repository.add_all()?;
    commits.push(commit_with_identity(
        &repository,
        message_five,
        author_for(multiple_authors, 4),
        BASE_TIMESTAMP + 5,
    )?);

    let head = repository.head_oid()?;
    Ok(RangeFixture {
        repository,
        base,
        head,
        commits,
    })
}

fn author_for(multiple_authors: bool, index: usize) -> (&'static str, &'static str) {
    if multiple_authors && index % 2 == 1 {
        (AUTHOR_TWO_NAME, AUTHOR_TWO_EMAIL)
    } else {
        (AUTHOR_ONE_NAME, AUTHOR_ONE_EMAIL)
    }
}

fn commit_with_identity(
    repository: &GitRepository,
    message: &str,
    (author_name, author_email): (&str, &str),
    timestamp: i64,
) -> Result<String> {
    let date = format!("@{timestamp} +0000");
    let mut command = repository.command();
    command
        .args([
            "commit",
            "--quiet",
            "--no-verify",
            "--no-gpg-sign",
            "-m",
            message,
        ])
        .env("GIT_AUTHOR_NAME", author_name)
        .env("GIT_AUTHOR_EMAIL", author_email)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_NAME", COMMITTER_NAME)
        .env("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL)
        .env("GIT_COMMITTER_DATE", &date);
    let output = capture(&mut command, GIT_LIMITS, b"")?;
    if !output.status.success() {
        return Err(Error::Git {
            command: "git commit --quiet --no-verify --no-gpg-sign -m <fixture message>".to_owned(),
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    repository.head_oid()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn range_fixture_has_exactly_five_single_parent_commits() {
        let result = (|| -> Result<()> {
            let fixture = range_fixture(false)?;
            assert_eq!(fixture.commits.len(), 5);
            assert_eq!(fixture.head, fixture.commits[4]);
            assert_eq!(fixture.repository.rev_parse("HEAD")?, fixture.head);
            assert_eq!(
                fixture
                    .repository
                    .git(&[
                        "rev-list",
                        "--count",
                        &format!("{}..{}", fixture.base, fixture.head)
                    ])?
                    .trim(),
                "5"
            );

            let mut parent = fixture.base.as_str();
            for commit in &fixture.commits {
                let parents =
                    fixture
                        .repository
                        .git(&["rev-list", "--parents", "-n", "1", commit])?;
                let mut fields = parents.split_whitespace();
                assert_eq!(fields.next(), Some(commit.as_str()));
                assert_eq!(fields.next(), Some(parent));
                assert!(fields.next().is_none());
                parent = commit.as_str();
            }
            Ok(())
        })();
        result.expect("range fixture has five single-parent commits");
    }

    #[test]
    fn range_fixture_endpoint_diff_has_only_net_changes() {
        let result = (|| -> Result<()> {
            let fixture = range_fixture(false)?;
            let diff = fixture.repository.git(&[
                "diff",
                "--name-status",
                "--no-renames",
                fixture.base.as_str(),
                fixture.head.as_str(),
            ])?;
            assert_eq!(diff, "M\tdelete-readd.txt\nA\tnet-added.txt\n");

            let base_stable = format!("{}:stable.txt", fixture.base);
            let head_stable = format!("{}:stable.txt", fixture.head);
            assert_eq!(
                fixture.repository.git(&["show", &base_stable])?,
                fixture.repository.git(&["show", &head_stable])?
            );
            let base_readded = format!("{}:delete-readd.txt", fixture.base);
            let head_readded = format!("{}:delete-readd.txt", fixture.head);
            assert_ne!(
                fixture.repository.git(&["show", &base_readded])?,
                fixture.repository.git(&["show", &head_readded])?
            );
            Ok(())
        })();
        result.expect("range fixture endpoint diff has only net changes");
    }

    #[test]
    fn range_fixture_is_reproducible_and_authorship_is_selectable() {
        let result = (|| -> Result<()> {
            let first = range_fixture(false)?;
            let second = range_fixture(false)?;
            assert_eq!(first.base, second.base);
            assert_eq!(first.head, second.head);
            assert_eq!(first.commits, second.commits);
            assert_eq!(
                first.repository.tree_oid(&first.head)?,
                second.repository.tree_oid(&second.head)?
            );

            let single_range = format!("{}..{}", first.base, first.head);
            let single_authors =
                first
                    .repository
                    .git(&["log", "--format=%an <%ae>", &single_range])?;
            let single_authors = single_authors.lines().collect::<BTreeSet<_>>();
            assert_eq!(single_authors.len(), 1);

            let multiple = range_fixture(true)?;
            let multiple_range = format!("{}..{}", multiple.base, multiple.head);
            let multiple_authors =
                multiple
                    .repository
                    .git(&["log", "--format=%an <%ae>", &multiple_range])?;
            let multiple_authors = multiple_authors.lines().collect::<BTreeSet<_>>();
            assert_eq!(multiple_authors.len(), 2);

            let messages =
                multiple
                    .repository
                    .git(&["log", "--format=%B", "--reverse", &multiple_range])?;
            assert!(messages.contains("Co-Authored-By:"));
            assert!(messages.contains("co-authored-by:"));
            assert!(messages.contains("CO-AUTHORED-BY:"));
            assert!(messages.matches("Contributor One <").count() > 1);
            assert!(messages.matches("Contributor Two <").count() > 1);
            Ok(())
        })();
        result.expect("range fixture is reproducible with selectable authorship");
    }
}
