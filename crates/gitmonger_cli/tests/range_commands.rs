//! command parsing and process-boundary acceptance.
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    use clap::{CommandFactory, Parser};
    use gitmonger_cli::cli::{Cli, Command as CliCommand, Format, Strategy};
    use gitmonger_fixtures::ranges::range_fixture;
    use gitmonger_fixtures::{import_dag_fixture, rust_crate_fixture};
    use serde_json::Value;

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
                    let target = fs::read_link(&path)?;
                    let mut bytes = b"link\0".to_vec();
                    bytes.extend_from_slice(target.as_os_str().as_encoded_bytes());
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

    fn unit(path: &str) -> gitmonger::Unit {
        gitmonger::Unit {
            message: format!("Update {path}"),
            body: None,
            paths: vec![path.into()],
            hunks: Vec::new(),
        }
    }

    #[test]
    fn plan_dependency_strategy_emits_parseable_complete_rust_plan() {
        let fixture = rust_crate_fixture().expect("Rust fixture");
        let repository = fixture.fixture().repository();
        let target = fixture.fixture().target_oid();
        let output = cli(
            repository.path(),
            &["plan", target, "--strategy", "dep", "--format", "json"],
        )
        .expect("dependency plan subprocess");

        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let envelope = json(&output);
        assert_eq!(envelope["schema"], "gitmonger.result.v1");
        assert_eq!(envelope["command"], "plan");
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["summary"]["paths"], 4);
        assert_eq!(envelope["summary"]["assigned"], 4);

        let plan: gitmonger::Plan =
            serde_json::from_value(envelope["plan"].clone()).expect("parseable dependency plan");
        assert_eq!(plan.meta.target, target);
        assert_eq!(plan.units.len(), 4);
        assert!(
            plan.units
                .iter()
                .all(|unit| !unit.paths.is_empty() || !unit.hunks.is_empty())
        );
    }

    #[test]
    fn order_reports_reversed_python_dependencies_in_both_formats_without_writes() {
        let fixture = import_dag_fixture().expect("import DAG fixture");
        let repository = fixture.fixture().repository();
        let root = repository.path();
        let before = state(root).expect("initial repository state");
        let target = fixture.fixture().target_oid();
        let plan = gitmonger::Plan {
            meta: gitmonger::Meta {
                target: target.to_owned(),
                base: "auto".into(),
                timestamps: gitmonger::Timestamps::Preserve,
                schedule: None,
            },
            policy: gitmonger::Policy::default(),
            units: [
                "python/api.py",
                "python/storage.py",
                "python/model.py",
                "src/model.rs",
                "src/storage.rs",
                "src/api.rs",
                "src/lib.rs",
                "Cargo.toml",
            ]
            .into_iter()
            .map(unit)
            .collect(),
        };
        let plan_file = tempfile::NamedTempFile::with_suffix(".json").expect("plan file");
        fs::write(
            plan_file.path(),
            gitmonger::model::to_json(&plan).expect("encode order plan"),
        )
        .expect("write order plan");
        let plan_path = plan_file.path().to_str().expect("UTF-8 plan path");

        let json_output =
            cli(root, &["order", plan_path, "--format", "json"]).expect("JSON order subprocess");
        assert_eq!(json_output.status.code(), Some(2), "{json_output:?}");
        let report = json(&json_output);
        assert_eq!(report["schema"], "gitmonger.result.v1");
        assert_eq!(report["command"], "order");
        assert_eq!(report["ok"], false);
        assert!(
            report["edges"]
                .as_array()
                .is_some_and(|edges| !edges.is_empty())
        );
        let actual_edges = report["edges"]
            .as_array()
            .expect("dependency edges")
            .iter()
            .map(|edge| {
                (
                    edge["consumer"].as_str().expect("edge consumer").to_owned(),
                    edge["prerequisite"]
                        .as_str()
                        .expect("edge prerequisite")
                        .to_owned(),
                )
            })
            .collect::<BTreeSet<_>>();
        let expected_edges = fixture
            .dag()
            .edges
            .iter()
            .map(|edge| {
                (
                    edge.importer.to_str().expect("fixture importer").to_owned(),
                    edge.imported.to_str().expect("fixture imported").to_owned(),
                )
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(actual_edges, expected_edges);
        assert!(
            report["suggested_order"]
                .as_array()
                .is_some_and(|order| order.len() == 8)
        );
        assert!(report["findings"].as_array().is_some_and(|findings| {
            findings.iter().any(|finding| {
                finding["code"] == "order.forward_reference" && finding["path"] == "python/api.py"
            })
        }));

        let human_output = cli(root, &["order", plan_path]).expect("human order subprocess");
        assert_eq!(human_output.status.code(), Some(2), "{human_output:?}");
        let human = String::from_utf8(human_output.stdout).expect("human order output");
        assert!(human.contains("order: failed"), "{human}");
        assert!(human.contains("order.forward_reference"), "{human}");
        let suggested = report["suggested_order"]
            .as_array()
            .expect("suggested order")
            .iter()
            .map(|unit| unit.as_u64().expect("unit number").to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            human.contains(&format!("suggested_order {suggested}")),
            "{human}"
        );
        assert!(human.contains("edge before="), "{human}");
        assert_eq!(state(root).expect("final repository state"), before);
    }

    #[test]
    fn range_plan_and_hunks_keep_canonical_endpoints_and_drop_reverted_paths() {
        let fixture = range_fixture(false).expect("range fixture");
        let repository = &fixture.repository;
        let root = repository.path();
        let range = format!("{}..{}", fixture.base, fixture.head);

        let planned =
            cli(root, &["plan", &range, "--format", "json"]).expect("range plan subprocess");
        assert_eq!(planned.status.code(), Some(0), "{planned:?}");
        let plan_report = json(&planned);
        assert_eq!(plan_report["ok"], true);
        assert_eq!(plan_report["summary"]["paths"], 2);
        assert_eq!(plan_report["summary"]["assigned"], 2);
        let plan: gitmonger::Plan =
            serde_json::from_value(plan_report["plan"].clone()).expect("range plan");
        assert_eq!(plan.meta.target, range);
        assert_eq!(plan.meta.base, fixture.base);
        assert!(
            plan.units
                .iter()
                .flat_map(|unit| unit.paths.iter())
                .all(|path| path != "stable.txt")
        );

        let hunks =
            cli(root, &["hunks", &range, "--format", "json"]).expect("range hunks subprocess");
        assert_eq!(hunks.status.code(), Some(0), "{hunks:?}");
        let hunk_report = json(&hunks);
        assert_eq!(hunk_report["target"], range);
        assert_eq!(hunk_report["base"], fixture.base);
        let paths = hunk_report["paths"].as_array().expect("range hunk paths");
        assert!(paths.iter().all(|path| path["path"] != "stable.txt"));
        assert!(paths.iter().any(|path| path["path"] == "net-added.txt"));
        assert!(paths.iter().any(|path| path["path"] == "delete-readd.txt"));
    }

    #[test]
    fn parser_accepts_dependency_strategy_and_a_range() {
        let cli = Cli::try_parse_from([
            "gitmonger",
            "plan",
            "base..head",
            "--strategy",
            "dep",
            "--format",
            "json",
        ])
        .expect("dependency range plan arguments");

        assert_eq!(cli.format, Format::Json);
        assert_eq!(
            cli.command,
            Some(CliCommand::Plan {
                commit: Some("base..head".into()),
                strategy: Strategy::Dep,
            })
        );
    }

    #[test]
    fn parser_accepts_an_order_plan_path() {
        let cli =
            Cli::try_parse_from(["gitmonger", "order", "plan.toml"]).expect("order arguments");

        assert_eq!(
            cli.command,
            Some(CliCommand::Order {
                plan: "plan.toml".into(),
            })
        );
    }

    #[test]
    fn parser_help_advertises_ranges() {
        let mut command = Cli::command();
        let plan_help = command
            .find_subcommand_mut("plan")
            .expect("plan subcommand")
            .render_help()
            .to_string();
        let hunks_help = command
            .find_subcommand_mut("hunks")
            .expect("hunks subcommand")
            .render_help()
            .to_string();
        assert!(plan_help.contains("COMMIT|RANGE"), "{plan_help}");
        assert!(hunks_help.contains("COMMIT|RANGE"), "{hunks_help}");
        assert!(hunks_help.contains("Commit or range"), "{hunks_help}");
    }
}
