//! index-free writes compared with Git's independent temporary index.

#![forbid(unsafe_code)]

use std::error::Error;
use std::path::Path;
use std::process::Command;

use gitmonger_fixtures::GitRepository;

type Result<T = ()> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

// Test-only seam: no production commit-writing API exists during P0.
trait VcsBackend {
    fn build_tree(&self, base: gix::ObjectId, target: gix::ObjectId) -> Result<gix::ObjectId>;
    fn commit(&self, tree: gix::ObjectId, source: gix::ObjectId) -> Result<gix::ObjectId>;
}

struct Native(gix::Repository);

impl VcsBackend for Native {
    fn build_tree(&self, base: gix::ObjectId, target: gix::ObjectId) -> Result<gix::ObjectId> {
        let base = self.0.find_commit(base)?.tree_id()?.detach();
        let target = self.0.find_commit(target)?.tree()?;
        let mut editor = self.0.edit_tree(base)?;
        for path in ["nested/changed.txt", "executable", "link", "deleted"] {
            match target.lookup_entry_by_path(path)? {
                Some(entry) => {
                    editor.upsert(path, entry.mode().kind(), entry.object_id())?;
                }
                None => {
                    editor.remove(path)?;
                }
            }
        }
        Ok(editor.write()?.detach())
    }

    fn commit(&self, tree: gix::ObjectId, source: gix::ObjectId) -> Result<gix::ObjectId> {
        let source = self.0.find_commit(source)?;
        let decoded = source.decode()?;
        let message = std::str::from_utf8(decoded.message)?;
        Ok(self
            .0
            .new_commit_as(
                decoded.committer()?,
                decoded.author()?,
                message,
                tree,
                decoded.parents(),
            )?
            .id)
    }
}

fn output(command: &mut Command) -> Result<String> {
    let result = command.output()?;
    if !result.status.success() {
        return Err(format!(
            "{command:?}: {}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

fn equal<T: std::fmt::Debug + PartialEq>(actual: &T, expected: &T, label: &str) -> Result {
    if actual != expected {
        return Err(format!("{label}: expected {expected:?}, got {actual:?}").into());
    }
    Ok(())
}

#[test]
fn index_free_tree_and_commit_match_git_oracle() -> Result {
    let fixture = GitRepository::new()?;
    fixture.write_file("nested/changed.txt", b"base\n")?;
    fixture.write_file("executable", b"#!/bin/sh\nexit 0\n")?;
    fixture.write_file("deleted", b"gone in target\n")?;
    fixture.write_file("untouched", b"must survive replay\r\n")?;
    fixture.add_all()?;
    let base = fixture.commit_at("fixture: base", 1_700_000_000)?;
    fixture.write_file("nested/changed.txt", b"target\n")?;
    fixture.remove_file("deleted")?;
    fixture.set_executable("executable")?;
    // Insert the link through Git plumbing, so the oracle test also runs on
    // filesystems which cannot create physical symbolic links.
    fixture.write_file("link", b"nested/changed.txt")?;
    fixture.add_all()?;
    fixture.git(&["update-index", "--chmod=+x", "--", "executable"])?;
    let blob = fixture.git(&["rev-parse", ":link"])?;
    fixture.git(&[
        "update-index",
        "--cacheinfo",
        &format!("120000,{},link", blob.trim()),
    ])?;
    let target = fixture.commit_at("fixture: target", 1_700_000_001)?;
    let original_index = std::fs::read(fixture.path().join(".git/index"))?;
    let original_head = fixture.head_oid()?;
    let repo = gix::open_opts(
        fixture.path(),
        gix::open::Options::default().permissions(gix::open::Permissions::isolated()),
    )?;
    let backend = Native(repo);
    let base_oid = gix::ObjectId::from_hex(base.as_bytes())?;
    let target_oid = gix::ObjectId::from_hex(target.as_bytes())?;
    let tree = backend.build_tree(base_oid, target_oid)?;
    let commit = backend.commit(tree, target_oid)?;

    // Git starts from the base in its own index and stages the target's real
    // files; mode and symlink entries are set explicitly for portability.
    let index_dir = tempfile::tempdir()?;
    let index = index_dir.path().join("oracle-index");
    let git = |args: &[&str]| -> Result<String> {
        output(fixture.command().env("GIT_INDEX_FILE", &index).args(args))
    };
    git(&["read-tree", &base])?;
    git(&["add", "--all", "--", "."])?;
    git(&["update-index", "--chmod=+x", "--", "executable"])?;
    git(&[
        "update-index",
        "--cacheinfo",
        &format!("120000,{},link", blob.trim()),
    ])?;
    let oracle_tree = git(&["write-tree"])?;
    let oracle_commit = output(
        fixture
            .command()
            .args([
                "commit-tree",
                &oracle_tree,
                "-p",
                &base,
                "-m",
                "fixture: target",
            ])
            .env("GIT_AUTHOR_NAME", "gitmonger fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@gitmonger.invalid")
            .env("GIT_AUTHOR_DATE", "@1700000001 +0000")
            .env("GIT_COMMITTER_NAME", "gitmonger fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@gitmonger.invalid")
            .env("GIT_COMMITTER_DATE", "@1700000001 +0000"),
    )?;
    equal(&tree.to_string(), &oracle_tree, "tree identity")?;
    equal(&commit.to_string(), &oracle_commit, "commit identity")?;
    equal(&commit, &target_oid, "source commit identity")?;
    equal(&fixture.head_oid()?, &original_head, "source HEAD")?;
    equal(
        &std::fs::read(fixture.path().join(".git/index"))?,
        &original_index,
        "source index",
    )?;
    equal(
        &std::fs::read(fixture.path().join(Path::new("untouched")))?,
        &b"must survive replay\r\n".to_vec(),
        "untouched file",
    )?;
    println!("unsigned tree={tree}; native=git={commit}; source index and HEAD unchanged");
    Ok(())
}
