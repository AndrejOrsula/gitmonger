//! read-only command acceptance at the process boundary.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    use gitmonger_fixtures::blob_fixture;
    use gitmonger_fixtures::ranges::range_fixture;
    use serde_json::Value;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn cli(repository: &Path, args: &[&str]) -> std::io::Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_gitmonger"))
            .current_dir(repository)
            .args(args)
            .output()
    }

    fn json(output: &Output) -> Value {
        serde_json::from_slice(&output.stdout).expect("JSON command output")
    }

    fn state(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
        fn visit(
            directory: &Path,
            entries: &mut BTreeMap<PathBuf, Vec<u8>>,
        ) -> std::io::Result<()> {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let path = entry.path();
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    visit(&path, entries)?;
                } else if kind.is_symlink() {
                    let mut bytes = b"link\0".to_vec();
                    bytes.extend_from_slice(fs::read_link(&path)?.as_os_str().as_encoded_bytes());
                    entries.insert(path, bytes);
                } else {
                    let mut bytes = b"file\0".to_vec();
                    bytes.extend_from_slice(&fs::read(&path)?);
                    entries.insert(path, bytes);
                }
            }
            Ok(())
        }

        let mut entries = BTreeMap::new();
        visit(root, &mut entries)?;
        Ok(entries)
    }

    #[cfg(unix)]
    fn fake_jj(output: &str) -> tempfile::TempPath {
        let file = tempfile::NamedTempFile::new().expect("jj adapter");
        let script = format!("#!/bin/sh\nprintf '%b' {output:?}\n");
        fs::write(file.path(), script).expect("jj adapter source");
        let mut permissions = file
            .as_file()
            .metadata()
            .expect("jj adapter metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(file.path(), permissions).expect("jj adapter permissions");
        file.into_temp_path()
    }

    #[test]
    fn churn_strategy_is_read_only_and_emits_the_standard_envelope() {
        let fixture = range_fixture(false).expect("range fixture");
        let root = fixture.repository.path();
        let before = state(root).expect("repository state");
        let target = format!("{}..{}", fixture.base, fixture.head);
        let output = cli(
            root,
            &["plan", &target, "--strategy", "churn", "--format", "json"],
        )
        .expect("churn subprocess");

        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let envelope = json(&output);
        assert_eq!(envelope["schema"], "gitmonger.result.v1");
        assert_eq!(envelope["command"], "plan");
        assert_eq!(envelope["ok"], true);
        assert!(envelope["plan"]["unit"].is_array());
        assert_eq!(state(root).expect("final repository state"), before);
    }

    #[test]
    fn import_todo_projects_each_commit_without_writing_the_repository() {
        let fixture = blob_fixture().expect("blob fixture");
        let root = fixture.fixture().repository().path();
        let before = state(root).expect("repository state");
        let range = format!(
            "{}..{}",
            fixture.fixture().base_oid(),
            fixture.fixture().target_oid()
        );
        let todo = format!("pick {}\n", fixture.fixture().target_oid());
        let todo_file = tempfile::NamedTempFile::new().expect("todo file");
        fs::write(todo_file.path(), todo).expect("todo source");
        let todo_path = todo_file.path().to_str().expect("UTF-8 todo path");
        let output = cli(
            root,
            &[
                "import-todo",
                todo_path,
                "--range",
                &range,
                "--format",
                "json",
            ],
        )
        .expect("todo import subprocess");

        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let envelope = json(&output);
        assert_eq!(envelope["schema"], "gitmonger.result.v1");
        assert_eq!(envelope["command"], "import-todo");
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["plan"]["meta"]["target"], range);
        assert_eq!(envelope["plan"]["unit"].as_array().map(Vec::len), Some(1));
        assert_eq!(envelope["summary"]["assigned"], 86);
        assert_eq!(state(root).expect("final repository state"), before);
    }

    #[test]
    fn forge_prints_stacked_and_independent_commands_without_execution() {
        let fixture = range_fixture(false).expect("range fixture");
        let root = fixture.repository.path();
        fixture
            .repository
            .git(&["branch", "release", &fixture.base])
            .expect("authored forge base branch");
        let before = state(root).expect("repository state");
        let range = format!("{}..{}", fixture.base, fixture.head);

        let stacked = cli(
            root,
            &[
                "forge",
                &range,
                "--provider",
                "github",
                "--remote",
                "origin",
                "--base",
                "main",
                "--branch-prefix",
                "gitmonger",
                "--format",
                "json",
            ],
        )
        .expect("stacked forge subprocess");
        assert_eq!(stacked.status.code(), Some(0), "{stacked:?}");
        let stacked_report = json(&stacked);
        assert_eq!(stacked_report["schema"], "gitmonger.result.v1");
        assert_eq!(stacked_report["command"], "forge");
        assert_eq!(stacked_report["ok"], true);
        assert_eq!(stacked_report["units"], 5);
        assert_eq!(
            stacked_report["commands"].as_array().map(Vec::len),
            Some(15)
        );
        assert_eq!(stacked_report["commands"][2]["argv"][4], "main");
        assert_eq!(stacked_report["commands"][5]["argv"][4], "gitmonger/1");

        let independent = cli(
            root,
            &[
                "forge",
                &range,
                "--provider",
                "gitlab",
                "--base",
                "release",
                "--independent",
                "--format",
                "json",
            ],
        )
        .expect("independent forge subprocess");
        assert_eq!(independent.status.code(), Some(0), "{independent:?}");
        let independent_report = json(&independent);
        assert_eq!(
            independent_report["commands"].as_array().map(Vec::len),
            Some(30)
        );
        assert_eq!(independent_report["commands"][5]["argv"][0], "glab");
        assert_eq!(independent_report["commands"][5]["argv"][4], "release");
        assert_eq!(independent_report["commands"][11]["argv"][4], "release");
        assert_eq!(state(root).expect("final repository state"), before);
    }

    #[test]
    fn generated_completions_and_manual_work_outside_a_repository() {
        let directory = tempfile::tempdir().expect("command directory");

        let completions = cli(
            directory.path(),
            &["completions", "bash", "--format", "json"],
        )
        .expect("completion subprocess");
        assert_eq!(completions.status.code(), Some(0), "{completions:?}");
        let completion_envelope = json(&completions);
        assert_eq!(completion_envelope["schema"], "gitmonger.result.v1");
        assert_eq!(completion_envelope["command"], "completions");
        assert!(
            completion_envelope["text"]
                .as_str()
                .is_some_and(|text| { text.contains("gitmonger") && text.contains("plan") })
        );

        let manual = cli(directory.path(), &["man"]).expect("manual subprocess");
        assert_eq!(manual.status.code(), Some(0), "{manual:?}");
        let manual_text = String::from_utf8(manual.stdout).expect("manual UTF-8");
        assert!(manual_text.contains(".TH gitmonger 1 2026-09-20"));
        assert!(manual_text.contains("gitmonger"));
    }

    #[test]
    fn code_explanation_is_a_repository_free_json_command() {
        let directory = tempfile::tempdir().expect("command directory");
        let known = cli(
            directory.path(),
            &["--explain", "coverage.missing", "--format", "json"],
        )
        .expect("known explanation subprocess");
        assert_eq!(known.status.code(), Some(0), "{known:?}");
        let known = json(&known);
        assert_eq!(known["schema"], "gitmonger.result.v1");
        assert_eq!(known["command"], "explain");
        assert_eq!(known["code"], "coverage.missing");
        assert!(known["meaning"].is_string());
        assert!(known["remedy"].is_string());

        let unknown = cli(
            directory.path(),
            &["--explain", "not.a_real_code", "--format", "json"],
        )
        .expect("unknown explanation subprocess");
        assert_eq!(unknown.status.code(), Some(1), "{unknown:?}");
        let unknown = json(&unknown);
        assert_eq!(unknown["command"], "explain");
        assert_eq!(unknown["findings"][0]["code"], "usage");
    }

    #[cfg(unix)]
    #[test]
    fn jj_resolution_planning_and_export_are_direct_and_read_only() {
        let fixture = blob_fixture().expect("blob fixture");
        let root = fixture.fixture().repository().path();
        let before = state(root).expect("repository state");
        let target = fixture.fixture().target_oid();
        let jj = fake_jj(&format!("jjchange {target}\\n"));
        let jj_path = <tempfile::TempPath as AsRef<Path>>::as_ref(&jj)
            .to_str()
            .expect("UTF-8 jj path");

        let resolved = cli(
            root,
            &[
                "resolve-jj",
                "jjchange",
                "--jj-command",
                jj_path,
                "--format",
                "json",
            ],
        )
        .expect("jj resolution subprocess");
        assert_eq!(resolved.status.code(), Some(0), "{resolved:?}");
        let resolved = json(&resolved);
        assert_eq!(resolved["command"], "resolve-jj");
        assert_eq!(resolved["change_id"], "jjchange");
        assert_eq!(resolved["commit_id"], target);

        let planned = cli(
            root,
            &[
                "plan-jj",
                "jjchange",
                "--jj-command",
                jj_path,
                "--format",
                "json",
            ],
        )
        .expect("jj planning subprocess");
        assert_eq!(planned.status.code(), Some(0), "{planned:?}");
        let planned = json(&planned);
        assert_eq!(planned["command"], "plan-jj");
        assert_eq!(planned["plan"]["meta"]["target"], target);

        let paths = fixture
            .paths()
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let plan = jj_export_plan(target, &paths);
        let plan_file = tempfile::NamedTempFile::with_suffix(".json").expect("jj plan file");
        fs::write(
            plan_file.path(),
            gitmonger::model::to_json(&plan).expect("jj plan JSON"),
        )
        .expect("jj plan source");
        let plan_path = plan_file.path().to_str().expect("UTF-8 plan path");
        let exported = cli(
            root,
            &[
                "export-jj",
                plan_path,
                "--jj-command",
                jj_path,
                "--format",
                "json",
            ],
        )
        .expect("jj export subprocess");
        assert_eq!(exported.status.code(), Some(0), "{exported:?}");
        let exported = json(&exported);
        assert_eq!(exported["command"], "export-jj");
        assert_eq!(exported["commit_id"], target);
        assert!(
            exported["script"].as_str().is_some_and(|script| {
                script.contains("split --revision") && script.contains("gitmonger verify")
            }),
            "{}",
            exported["script"]
        );
        assert_eq!(state(root).expect("final repository state"), before);
    }

    #[cfg(unix)]
    fn jj_export_plan(target: &str, paths: &[String]) -> gitmonger::Plan {
        let (first_path, remaining_paths) = paths.split_first().expect("fixture paths");
        gitmonger::Plan {
            meta: gitmonger::Meta {
                target: target.into(),
                base: "auto".into(),
                timestamps: gitmonger::Timestamps::Preserve,
                schedule: None,
            },
            policy: gitmonger::Policy::default(),
            units: vec![
                gitmonger::Unit {
                    message: "split first fixture path".into(),
                    body: None,
                    paths: vec![first_path.clone()],
                    hunks: Vec::new(),
                },
                gitmonger::Unit {
                    message: "split remaining fixture paths".into(),
                    body: None,
                    paths: remaining_paths.to_vec(),
                    hunks: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn apply_json_reports_rewritten_descendants_and_preserves_endpoint_scope() {
        let fixture = blob_fixture().expect("blob fixture");
        let repository = fixture.fixture().repository();
        repository
            .write_file("descendant.txt", b"descendant\n")
            .expect("descendant source");
        repository.add_all().expect("descendant add");
        let descendant = repository
            .commit_at("fixture: descendant", 1_700_000_002)
            .expect("descendant commit");
        let root = repository.path();
        let before = state(root).expect("repository state");
        let plan = gitmonger::Plan {
            meta: gitmonger::Meta {
                target: fixture.fixture().target_oid().to_owned(),
                base: fixture.fixture().base_oid().to_owned(),
                timestamps: gitmonger::Timestamps::Preserve,
                schedule: None,
            },
            policy: gitmonger::Policy::default(),
            units: vec![gitmonger::Unit {
                message: "fixture: split target".into(),
                body: None,
                paths: fixture
                    .paths()
                    .iter()
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect(),
                hunks: Vec::new(),
            }],
        };
        let plan_file = tempfile::NamedTempFile::with_suffix(".json").expect("apply plan file");
        fs::write(
            plan_file.path(),
            gitmonger::model::to_json(&plan).expect("apply plan JSON"),
        )
        .expect("apply plan source");
        let plan_path = plan_file.path().to_str().expect("UTF-8 apply plan path");

        let output =
            cli(root, &["apply", plan_path, "--format", "json"]).expect("apply preview subprocess");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let envelope = json(&output);
        assert_eq!(envelope["command"], "apply");
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["source"], fixture.fixture().target_oid());
        assert_eq!(envelope["original_head"], descendant);
        assert_ne!(envelope["head"], descendant);
        assert_eq!(envelope["descendants"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            envelope["descendants"][0]["source_oid"],
            descendant.as_str()
        );

        let human = cli(root, &["apply", plan_path]).expect("human apply preview subprocess");
        assert_eq!(human.status.code(), Some(0), "{human:?}");
        let human = String::from_utf8(human.stdout).expect("human apply output");
        assert!(human.contains("descendants_count=1"), "{human}");
        assert!(
            human.contains(&format!("source={}", fixture.fixture().target_oid())),
            "{human}"
        );
        assert!(human.contains(&format!("head={descendant}")), "{human}");
        assert_eq!(state(root).expect("final repository state"), before);
    }

    #[test]
    fn read_only_commands_reject_invalid_flags_and_oversized_todo_input() {
        let fixture = range_fixture(false).expect("range fixture");
        let root = fixture.repository.path();
        let before = state(root).expect("repository state");

        let missing_base = cli(root, &["forge", "HEAD~1..HEAD", "--format", "json"])
            .expect("missing base subprocess");
        assert_eq!(missing_base.status.code(), Some(1), "{missing_base:?}");
        assert_eq!(json(&missing_base)["command"], "usage");

        let missing_range = cli(root, &["import-todo", "todo.txt", "--format", "json"])
            .expect("missing range subprocess");
        assert_eq!(missing_range.status.code(), Some(1), "{missing_range:?}");
        assert_eq!(json(&missing_range)["command"], "usage");

        let invalid_shell = cli(root, &["completions", "ksh", "--format", "json"])
            .expect("invalid shell subprocess");
        assert_eq!(invalid_shell.status.code(), Some(1), "{invalid_shell:?}");
        assert_eq!(json(&invalid_shell)["command"], "completions");

        let oversized = tempfile::NamedTempFile::new().expect("oversized todo file");
        let bytes = vec![b'x'; 8 * 1024 * 1024 + 1];
        fs::write(oversized.path(), bytes).expect("oversized todo source");
        let oversized_path = oversized.path().to_str().expect("UTF-8 todo path");
        let range = format!("{}..{}", fixture.base, fixture.head);
        let oversized_output = cli(
            root,
            &[
                "import-todo",
                oversized_path,
                "--range",
                &range,
                "--format",
                "json",
            ],
        )
        .expect("oversized todo subprocess");
        assert_eq!(
            oversized_output.status.code(),
            Some(2),
            "{oversized_output:?}"
        );
        assert_eq!(
            json(&oversized_output)["findings"][0]["code"],
            "todo.input_limit"
        );
        assert_eq!(state(root).expect("final repository state"), before);
    }
}
