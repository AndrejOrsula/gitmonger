//! Object and reference writing for replay.

mod backend;
mod objects;
mod refs;
mod support;
mod trees;
mod types;
mod vcs_backend;
mod writer;

pub use types::{
    BackendError, CommitRecord, CommitSpec, HunkEdit, Published, RefEdit, RefValue, RepoState,
    SignMode, Signature, Storage,
};
pub use vcs_backend::VcsBackend;
pub use writer::Writer;

#[cfg(test)]
mod tests {
    use super::{CommitSpec, RefValue, SignMode, Storage, VcsBackend, Writer};
    use super::{backend, support};
    use crate::inspect::{TreeDiffBounds, TreeEntry};
    use gitmonger_fixtures::GitRepository;
    use std::collections::BTreeSet;
    use std::error::Error;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    #[test]
    fn indexed_overlap_matches_the_pairwise_definition() {
        let universe = [
            "a", "a/b", "a/b/c", "a/bc", "a-b", "a.b", "a0", "ab", "ab/c", "b", "b/a", "a/b-c",
        ];
        let mut members = BTreeSet::new();
        for mask in 0u32..(1 << 6) {
            members.clear();
            for (bit, path) in universe.iter().enumerate().take(6) {
                if mask & (1 << bit) != 0 {
                    members.insert((*path).to_owned());
                }
            }
            for probe in universe {
                let expected = members
                    .iter()
                    .any(|member| Writer::paths_overlap(member, probe));
                assert_eq!(
                    Writer::overlaps_any(&members, probe),
                    expected,
                    "{probe} against {members:?}"
                );
            }
        }
    }

    #[test]
    fn indexed_overlap_handles_the_plan_assignment_cap() {
        // Core caps one plan at 1,000,000 path and hunk assignments.
        let limit = 1_000_000;
        let members = (0..limit)
            .map(|index| format!("dir{}/file{index}", index % 997))
            .collect::<BTreeSet<_>>();
        let mut overlapping = 0usize;
        for index in 0..limit {
            let probe = format!("dir{}/file{index}/inner", index % 997);
            overlapping += usize::from(Writer::overlaps_any(&members, &probe));
        }
        assert_eq!(overlapping, limit);
        assert!(Writer::overlaps_any(&members, "dir5"));
        assert!(!Writer::overlaps_any(&members, "dir5/file"));
        assert!(!Writer::overlaps_any(&members, "dir997"));
    }

    #[test]
    fn gix_and_git_subprocesses_read_the_same_config_sources() {
        if std::env::var_os("GITMONGER_SIGNING_CHILD").is_some() {
            let result = signing_config_child();
            assert!(result.is_ok(), "{result:?}");
            return;
        }
        if gitmonger_fixtures::skip_without_host_tool(
            "gix_and_git_subprocesses_read_the_same_config_sources",
            &["ssh-keygen"],
        ) {
            return;
        }

        let result = (|| -> Result<(), Box<dyn Error>> {
            let repository = GitRepository::new()?;
            repository.write_file("file.txt", b"base\n")?;
            repository.add_all()?;
            let source = repository.commit_at("source", 1_700_000_000)?;

            let home = tempfile::tempdir()?;
            let key = home.path().join("signing-key");
            let generated = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(&key)
                .output()?;
            if !generated.status.success() {
                return Err(format!(
                    "ssh-keygen failed: {}",
                    String::from_utf8_lossy(&generated.stderr)
                )
                .into());
            }
            let public_key = fs::read_to_string(key.with_extension("pub"))?;
            let allowed = home.path().join("allowed-signers");
            fs::write(
                &allowed,
                format!("fixture@gitmonger.invalid namespaces=\"git\" {public_key}"),
            )?;
            let global_config = home.path().join("global.gitconfig");
            for (key_name, value) in [
                ("gitmonger.probe", "global"),
                ("commit.gpgSign", "true"),
                ("gpg.format", "ssh"),
                (
                    "user.signingKey",
                    key.to_str().ok_or("key path is not UTF-8")?,
                ),
                (
                    "gpg.ssh.allowedSignersFile",
                    allowed
                        .to_str()
                        .ok_or("allowed-signers path is not UTF-8")?,
                ),
            ] {
                let configured = Command::new("git")
                    .args(["config", "--file"])
                    .arg(&global_config)
                    .arg(key_name)
                    .arg(value)
                    .output()?;
                if !configured.status.success() {
                    return Err(format!(
                        "git config failed: {}",
                        String::from_utf8_lossy(&configured.stderr)
                    )
                    .into());
                }
            }
            let repository_path = repository
                .path()
                .to_str()
                .ok_or("repository path is not UTF-8")?;
            let source = source.as_str();
            run_signing_config_child(repository_path, source, home.path(), &key, &allowed, None)?;
            run_signing_config_child(
                repository_path,
                source,
                home.path(),
                &key,
                &allowed,
                Some(&global_config),
            )?;
            Ok(())
        })();
        assert!(result.is_ok(), "{result:?}");
    }

    fn run_signing_config_child(
        repository: &str,
        source: &str,
        home: &Path,
        key: &Path,
        allowed: &Path,
        global_config: Option<&Path>,
    ) -> Result<(), Box<dyn Error>> {
        let key_path = key.to_str().ok_or("key path is not UTF-8")?;
        let allowed_path = allowed
            .to_str()
            .ok_or("allowed-signers path is not UTF-8")?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "write::tests::gix_and_git_subprocesses_read_the_same_config_sources",
                "--nocapture",
            ])
            .env("GITMONGER_SIGNING_CHILD", "1")
            .env("GITMONGER_SIGNING_REPOSITORY", repository)
            .env("GITMONGER_SIGNING_SOURCE", source)
            .env(
                "GITMONGER_SIGNING_SOURCE_KIND",
                if global_config.is_some() {
                    "global"
                } else {
                    "indexed"
                },
            )
            // No user configuration file: HOME and XDG hold none.
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env_remove("GIT_CONFIG_PARAMETERS");
        if let Some(global_config) = global_config {
            command
                .env("GIT_CONFIG_GLOBAL", global_config)
                .env("GIT_CONFIG_COUNT", "0");
            for index in 0..5 {
                command
                    .env_remove(format!("GIT_CONFIG_KEY_{index}"))
                    .env_remove(format!("GIT_CONFIG_VALUE_{index}"));
            }
        } else {
            command
                .env_remove("GIT_CONFIG_GLOBAL")
                .env("GIT_CONFIG_COUNT", "5")
                .env("GIT_CONFIG_KEY_0", "commit.gpgSign")
                .env("GIT_CONFIG_VALUE_0", "true")
                .env("GIT_CONFIG_KEY_1", "gpg.format")
                .env("GIT_CONFIG_VALUE_1", "ssh")
                .env("GIT_CONFIG_KEY_2", "user.signingKey")
                .env("GIT_CONFIG_VALUE_2", key_path)
                .env("GIT_CONFIG_KEY_3", "gpg.ssh.allowedSignersFile")
                .env("GIT_CONFIG_VALUE_3", allowed_path)
                .env("GIT_CONFIG_KEY_4", "gitmonger.probe")
                .env("GIT_CONFIG_VALUE_4", "indexed");
        }
        let child = command.output()?;
        if !child.status.success() || !child.stdout.windows(8).any(|line| line == b"1 passed") {
            return Err(format!(
                "signing child did not run exactly one passing test: {}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            )
            .into());
        }
        Ok(())
    }

    fn signing_config_child() -> Result<(), Box<dyn Error>> {
        let path = std::env::var("GITMONGER_SIGNING_REPOSITORY")?;
        let source_oid = std::env::var("GITMONGER_SIGNING_SOURCE")?;
        let mut writer = Writer::open(Path::new(&path), Storage::Persistent)?;
        let source_kind = std::env::var("GITMONGER_SIGNING_SOURCE_KIND")?;
        // `gitmonger.probe` is set only by the configuration source under test,
        // so it shows which sources each reader honored.
        let library_view = writer
            .repo
            .config_snapshot()
            .string("gitmonger.probe")
            .map(|value| value.to_string());
        let subprocess_view = writer
            .git_command()
            .args(["config", "--get", "gitmonger.probe"])
            .output()?;
        let subprocess_view = subprocess_view.status.success().then(|| {
            String::from_utf8_lossy(&subprocess_view.stdout)
                .trim_end()
                .to_owned()
        });
        if library_view != subprocess_view {
            return Err(
                format!("gix read {library_view:?} but Git read {subprocess_view:?}").into(),
            );
        }
        let signing_default = writer.signing_default()?;
        if source_kind == "global" {
            // gix ignores GIT_CONFIG_GLOBAL under the redirect isolation, and
            // Git subprocesses no longer see it either.
            if library_view.is_some() || signing_default {
                return Err("GIT_CONFIG_GLOBAL was honored".into());
            }
            return Ok(());
        }
        if library_view.as_deref() != Some("indexed") || !signing_default {
            return Err("indexed commit.gpgSign config was ignored".into());
        }
        let source = writer.read_commit(&source_oid)?;
        for mode in [SignMode::Native, SignMode::GitBinary] {
            let oid = writer.commit(&CommitSpec {
                tree: source.tree.clone(),
                parents: vec![source.oid.clone()],
                author: source.author.clone(),
                committer: source.committer.clone(),
                message: "custom config source signing test\n".to_owned(),
                extra_headers: Vec::new(),
                sign: mode,
            })?;
            let status = writer.signature_state(&oid)?;
            if status != 'G' {
                return Err(format!("signed commit verification returned {status:?}").into());
            }
        }
        Ok(())
    }

    #[test]
    fn signature_status_accepts_only_one_documented_code_with_a_line_terminator() {
        for status in b"GBUXYREN" {
            assert_eq!(
                backend::parse_signature_status(&[*status, b'\n']),
                Some(char::from(*status))
            );
            assert_eq!(
                backend::parse_signature_status(&[*status, b'\r', b'\n']),
                Some(char::from(*status))
            );
        }
    }

    #[test]
    fn signature_status_rejects_display_text_unknown_codes_and_extra_records() {
        for output in [
            b"".as_slice(),
            b"G",
            b" G\n",
            b"G \n",
            b"G\n\n",
            b"G\nU\n",
            b"?\n",
            b"g\n",
            b"\xff\n",
            b"Good \"git\" signature\nNo principal matched.\nU\n",
            b"gpg: Good signature\nG\n",
            b"\x1b[32mG\x1b[0m\n",
        ] {
            assert_eq!(backend::parse_signature_status(output), None, "{output:?}");
        }
    }

    #[test]
    fn leaf_collection_bounds_tree_bytes_entries_and_path_text() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("dir/a.txt", b"a\n")
            .expect("first leaf");
        repository
            .write_file("dir/sub/b.txt", b"b\n")
            .expect("nested leaf");
        repository.add_all().expect("stage");
        let head = repository.commit_at("tree", 1_700_000_000).expect("commit");
        let dir = repository.rev_parse(&format!("{head}:dir")).expect("dir");
        let sub = repository
            .rev_parse(&format!("{head}:dir/sub"))
            .expect("sub");
        let size = |tree: &str| -> u64 {
            repository
                .git(&["cat-file", "-s", tree])
                .expect("tree size")
                .trim()
                .parse()
                .expect("decimal size")
        };
        let (dir_bytes, sub_bytes) = (size(&dir), size(&sub));
        let writer = Writer::open(repository.path(), Storage::Memory).expect("writer");
        let dir = Writer::object_id(&dir).expect("dir id");
        // Two trees; entries `a.txt`, `sub` and `sub/b.txt`; path text for the
        // root prefix, `dir/sub`, `dir/a.txt` and `dir/sub/b.txt`.
        let exact = TreeDiffBounds {
            object_bytes: dir_bytes.max(sub_bytes),
            total_bytes: dir_bytes + sub_bytes,
            visits: 3,
            path_bytes: 3 + 7 + 9 + 13,
        };
        let mut leaves = Vec::new();
        writer
            .collect_leaves_bounded(dir, "dir", &mut leaves, exact)
            .expect("bounds are inclusive");
        assert_eq!(leaves, ["dir/a.txt", "dir/sub/b.txt"]);
        for (bounds, expected) in [
            (
                TreeDiffBounds {
                    object_bytes: exact.object_bytes - 1,
                    ..exact
                },
                format!(
                    "with {} bytes; limit is {} bytes",
                    exact.object_bytes,
                    exact.object_bytes - 1
                ),
            ),
            (
                TreeDiffBounds {
                    total_bytes: exact.total_bytes - 1,
                    ..exact
                },
                format!("exceed {} bytes of tree objects", exact.total_bytes - 1),
            ),
            (
                TreeDiffBounds { visits: 2, ..exact },
                "exceed 2 tree entries".to_owned(),
            ),
            (
                TreeDiffBounds {
                    path_bytes: exact.path_bytes - 1,
                    ..exact
                },
                format!("exceed {} bytes of path text", exact.path_bytes - 1),
            ),
            (
                TreeDiffBounds {
                    path_bytes: 2,
                    ..exact
                },
                "exceed 2 bytes of path text".to_owned(),
            ),
        ] {
            let mut leaves = Vec::new();
            let error = writer
                .collect_leaves_bounded(dir, "dir", &mut leaves, bounds)
                .expect_err(&expected);
            assert_eq!(error.code(), "repo.resources", "{error}");
            assert!(
                error.message().starts_with("leaves below `dir` "),
                "{error}"
            );
            assert!(error.message().ends_with(&expected), "{error}");
        }
    }

    #[test]
    fn written_tree_check_bounds_only_the_trees_an_edit_wrote() {
        let repository = GitRepository::new().expect("repository");
        repository
            .write_file("dir/a.txt", b"a\n")
            .expect("base leaf");
        for index in 0..10 {
            repository
                .write_file(format!("big/f{index}.txt"), b"f\n")
                .expect("untouched leaf");
        }
        repository.add_all().expect("stage base");
        let base = repository.commit_at("base", 1_700_000_000).expect("base");
        repository
            .write_file("dir/b.txt", b"b\n")
            .expect("added leaf");
        repository
            .write_file("dir/sub/c.txt", b"c\n")
            .expect("nested leaf");
        repository.add_all().expect("stage target");
        let target = repository
            .commit_at("target", 1_700_000_001)
            .expect("target");
        let tree_of = |commit: &str| {
            repository
                .rev_parse(&format!("{commit}^{{tree}}"))
                .expect("tree")
        };
        let mut writer = Writer::open(repository.path(), Storage::Memory).expect("writer");
        let paths = ["dir/b.txt".to_owned(), "dir/sub/c.txt".to_owned()];
        let written = writer
            .build_tree(&tree_of(&base), &tree_of(&target), &paths)
            .expect("replay tree");
        assert_eq!(written, tree_of(&target));
        let size = |tree: &str| -> u64 {
            repository
                .git(&["cat-file", "-s", tree])
                .expect("tree size")
                .trim()
                .parse()
                .expect("decimal size")
        };
        let root_bytes = size(&written);
        let dir_bytes = size(&format!("{written}:dir"));
        let sub_bytes = size(&format!("{written}:dir/sub"));
        let big_bytes = size(&format!("{written}:big"));
        // The edit wrote the root, `dir` and `dir/sub`, with entries `big` and
        // `dir`, `a.txt`, `b.txt` and `sub`, and `c.txt`; `big` is larger than
        // any of them and stays unread.
        let exact = TreeDiffBounds {
            object_bytes: root_bytes.max(dir_bytes).max(sub_bytes),
            total_bytes: root_bytes + dir_bytes + sub_bytes,
            visits: 6,
            path_bytes: 0,
        };
        assert!(big_bytes > exact.object_bytes);
        let root = Writer::object_id(&written).expect("root id");
        let paths = paths.iter().map(String::as_str);
        writer
            .ensure_written_trees_bounded(root, paths.clone(), exact)
            .expect("bounds are inclusive");
        assert_eq!(dir_bytes, exact.object_bytes);
        for (bounds, expected) in [
            (
                TreeDiffBounds {
                    object_bytes: root_bytes - 1,
                    ..exact
                },
                format!(
                    "written root tree has {root_bytes} bytes; limit is {} bytes",
                    root_bytes - 1
                ),
            ),
            (
                TreeDiffBounds {
                    object_bytes: dir_bytes - 1,
                    ..exact
                },
                format!(
                    "written tree `dir` has {dir_bytes} bytes; limit is {} bytes",
                    dir_bytes - 1
                ),
            ),
            (
                TreeDiffBounds {
                    total_bytes: exact.total_bytes - 1,
                    ..exact
                },
                format!(
                    "written trees exceed {} bytes of tree objects",
                    exact.total_bytes - 1
                ),
            ),
            (
                TreeDiffBounds { visits: 5, ..exact },
                "written trees exceed 5 tree entries".to_owned(),
            ),
        ] {
            let error = writer
                .ensure_written_trees_bounded(root, paths.clone(), bounds)
                .expect_err(&expected);
            assert_eq!(error.code(), "repo.resources", "{error}");
            assert_eq!(error.message(), expected);
        }
    }

    #[test]
    fn serialized_tree_entry_size_supports_sha1_sha256_and_custom_hex() {
        let sha1 = TreeEntry {
            oid: "a".repeat(40),
            mode: 0o100_644,
        };
        let sha256 = TreeEntry {
            oid: "b".repeat(64),
            mode: 0o100_644,
        };
        let custom = TreeEntry {
            oid: "c".repeat(48),
            mode: 0o100_644,
        };
        assert_eq!(
            support::serialized_tree_entry_bytes("tree", "a", &sha1).expect("SHA-1 size"),
            29
        );
        assert_eq!(
            support::serialized_tree_entry_bytes("tree", "a", &sha256).expect("SHA-256 size"),
            41
        );
        assert_eq!(
            support::serialized_tree_entry_bytes("tree", "a", &custom).expect("custom size"),
            33
        );
    }

    #[test]
    fn signature_headers_match_ascii_case_insensitively() {
        for name in [
            "gpgsig",
            "GPGSIG",
            "GpgSig",
            "gpgsig-sha256",
            "GpgSig-SHA256",
        ] {
            assert!(support::is_signature_header(name), "{name}");
        }
        for name in [
            "",
            "gpgsi",
            "gpgsig-sha1",
            "gpgsig ",
            "mergetag",
            "encoding",
        ] {
            assert!(!support::is_signature_header(name), "{name}");
        }
    }

    /// Write a commit with `parents` whose committer time is `seconds`.
    fn dated_commit(writer: &Writer, parents: &[gix::ObjectId], seconds: i64) -> gix::ObjectId {
        let signature = gix::actor::Signature {
            name: "Fixture".into(),
            email: "fixture@example.invalid".into(),
            time: gix::date::Time { seconds, offset: 0 },
        };
        writer
            .repo
            .write_object(gix::objs::Commit {
                tree: gix::ObjectId::empty_tree(writer.repo.object_hash()),
                parents: parents.iter().copied().collect(),
                author: signature.clone(),
                committer: signature,
                encoding: None,
                message: format!("commit at {seconds}\n").into(),
                extra_headers: Vec::new(),
            })
            .expect("commit")
            .detach()
    }

    fn remote_refs(tips: &[gix::ObjectId]) -> Vec<RefValue> {
        tips.iter()
            .enumerate()
            .map(|(index, tip)| RefValue {
                name: format!("refs/remotes/origin/r{index:02}"),
                oid: tip.to_string(),
            })
            .collect()
    }

    #[test]
    fn publication_search_matches_reachability_under_clock_skew() {
        let repository = GitRepository::new().expect("repository");
        let writer = Writer::open(repository.path(), Storage::Memory).expect("writer");
        // A deterministic DAG of 80 commits with up to three parents each and
        // committer times that often run backwards along an edge.
        let mut state = 0x9e37_79b9_u64;
        let mut next = |bound: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).expect("31-bit value") % bound
        };
        let mut commits = Vec::new();
        let mut ancestors: Vec<BTreeSet<usize>> = Vec::new();
        for index in 0..80 {
            let mut parents = BTreeSet::new();
            if index > 0 {
                for _ in 0..=next(3) {
                    parents.insert(index - 1 - next(index.min(12)));
                }
            }
            let mut history = BTreeSet::new();
            for parent in &parents {
                history.insert(*parent);
                history.extend(ancestors[*parent].iter().copied());
            }
            let parent_ids = parents
                .iter()
                .map(|parent| commits[*parent])
                .collect::<Vec<_>>();
            let seconds = 1_700_000_000 + i64::try_from(next(1_000)).expect("small time");
            commits.push(dated_commit(&writer, &parent_ids, seconds));
            ancestors.push(history);
        }
        let tip_indices = [79, 77, 70, 64, 50, 41, 33, 20, 9, 0];
        let tips = tip_indices.map(|index| commits[index]);
        for (target, id) in commits.iter().enumerate() {
            let expected = tip_indices
                .iter()
                .enumerate()
                .filter(|(_, tip)| **tip == target || ancestors[**tip].contains(&target))
                .map(|(order, _)| format!("refs/remotes/origin/r{order:02}"))
                .collect::<Vec<_>>();
            let actual = writer
                .remote_refs_containing(*id, remote_refs(&tips), 10_000)
                .expect("publication search");
            assert_eq!(actual, expected, "target c{target}");
        }
    }

    #[test]
    fn publication_walk_stops_near_the_target_and_fails_closed() {
        let repository = GitRepository::new().expect("repository");
        let writer = Writer::open(repository.path(), Storage::Memory).expect("writer");
        let mut chain = vec![dated_commit(&writer, &[], 1_700_000_000)];
        for index in 1..300 {
            let parent = chain[index - 1];
            chain.push(dated_commit(
                &writer,
                &[parent],
                1_700_000_000 + i64::try_from(index).expect("small index"),
            ));
        }
        let local = dated_commit(&writer, &[chain[299]], 1_700_001_000);
        let main = remote_refs(&[chain[299]]);

        // The remote tip is the target's parent: one commit decides it.
        assert_eq!(
            writer
                .remote_refs_containing(local, main.clone(), 1)
                .expect("one commit fits"),
            [] as [String; 0]
        );
        // A published target is found by walking down to it, not to the root.
        assert_eq!(
            writer
                .remote_refs_containing(chain[250], main.clone(), 60)
                .expect("the walk to the target fits"),
            ["refs/remotes/origin/r00"]
        );
        // A tip that left the main line at its root commit leaves the
        // target's whole ancestry to mark; a bound below it refuses instead
        // of reporting the target unpublished.
        let fork = dated_commit(&writer, &[chain[0]], 1_700_002_000);
        let both = remote_refs(&[chain[299], fork]);
        assert_eq!(
            writer
                .remote_refs_containing(local, both.clone(), 400)
                .expect("the whole history fits"),
            [] as [String; 0]
        );
        let error = writer
            .remote_refs_containing(local, both, 100)
            .expect_err("an incomplete walk must not report unpublished");
        assert_eq!(error.code(), "repo.resources");
        assert_eq!(
            error.message(),
            "the publication check exceeds 100 commits of history under `refs/remotes/`; it \
             cannot prove the target unpublished"
        );
        assert_eq!(
            writer
                .remote_refs_containing(chain[299], main, 1)
                .expect("a tip equal to the target marks only its parent"),
            ["refs/remotes/origin/r00"]
        );
    }

    #[test]
    fn serialized_tree_entry_size_rejects_unknown_object_id_encoding() {
        let entry = TreeEntry {
            oid: "odd".to_owned(),
            mode: 0o100_644,
        };
        let error =
            support::serialized_tree_entry_bytes("tree", "a", &entry).expect_err("invalid OID");
        assert_eq!(error.code(), "repo.invalid_object");
    }
}
