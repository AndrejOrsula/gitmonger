//! Regressions for reachability evidence from caller-selected Cargo targets.
#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use gitmonger_core::{ApplyOptions, CacheMode, GateOptions, Hunk, Plan, PlanFormat, model};
use gitmonger_fixtures::RustCrateFixture;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn ensure(condition: bool, message: impl Into<String>) -> TestResult {
    if condition {
        Ok(())
    } else {
        Err(Box::new(io::Error::other(message.into())))
    }
}

fn plan(fixture: &RustCrateFixture) -> TestResult<Plan> {
    let mut plan = model::parse(fixture.reference_plan(), PlanFormat::Toml)?;
    plan.policy.sign = Some(false);
    Ok(plan)
}

fn independently_compiling_plan(fixture: &RustCrateFixture) -> TestResult<Plan> {
    let repository = fixture.fixture().repository();
    let mut plan = plan(fixture)?;
    let report = gitmonger_core::hunks(repository.path(), &plan.meta.target)?;
    let spine = report
        .paths
        .iter()
        .find(|path| path.path == "src/lib.rs")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "module spine"))?;
    for (unit, hunk) in plan.units.iter_mut().zip(&spine.hunks) {
        unit.paths.retain(|path| path != "src/lib.rs");
        unit.hunks.push(Hunk {
            path: "src/lib.rs".into(),
            index: hunk.index,
            fingerprint: hunk.fingerprint.clone(),
            lines: None,
        });
    }
    Ok(plan)
}

fn use_external_build_dir(repository: &Path, build_dir: &Path) -> io::Result<()> {
    use std::io::Write;

    let exclude_path = repository.join(".git/info/exclude");
    fs::create_dir_all(exclude_path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "exclude path has no parent")
    })?)?;
    let mut exclude = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(exclude_path)?;
    exclude.write_all(b"\n/.cargo/\n")?;
    let cargo_config = repository.join(".cargo/config.toml");
    fs::create_dir_all(cargo_config.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cargo config path has no parent",
        )
    })?)?;
    fs::write(
        cargo_config,
        format!("[build]\nbuild-dir = {:?}\n", build_dir.to_string_lossy()),
    )?;
    Ok(())
}

#[test]
fn explicit_shared_target_keeps_rust_evidence_incomplete() -> TestResult {
    let fixtures = [
        gitmonger_fixtures::rust_crate_fixture()?,
        gitmonger_fixtures::rust_crate_fixture()?,
    ];
    let shared_target = tempfile::tempdir()?;
    let artifact_dir = shared_target.path().join("debug/deps");
    fs::create_dir_all(&artifact_dir)?;
    for (index, fixture) in fixtures.iter().enumerate() {
        let repository = fixture.fixture().repository();
        fs::write(
            artifact_dir.join(format!("foreign-ownership-{index}.d")),
            format!(
                "foreign: {}\n",
                repository.path().join("src/alpha.rs").display()
            ),
        )?;
    }

    let explicit_target = shared_target
        .path()
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 target path"))?;
    let config_target = format!("build.target-dir=\"{explicit_target}\"");
    let commands = [
        [
            "cargo",
            "check",
            "--target-dir",
            explicit_target,
            "--locked",
            "--offline",
            "--quiet",
        ]
        .map(String::from),
        [
            "cargo",
            "check",
            "--config",
            &config_target,
            "--locked",
            "--offline",
            "--quiet",
        ]
        .map(String::from),
    ];

    for (fixture, argv) in fixtures.iter().zip(commands) {
        let repository = fixture.fixture().repository();
        let report = gitmonger_core::apply(
            repository.path(),
            &plan(fixture)?,
            &ApplyOptions {
                write: true,
                gate: Some(GateOptions {
                    argv: argv.into(),
                    keep_going: false,
                    cache: CacheMode::Bypass,
                    timeout: None,
                }),
                ..ApplyOptions::default()
            },
        )?;

        let gate = report
            .gate
            .ok_or_else(|| io::Error::other("missing gate report"))?;
        ensure(gate.restored, "gate did not restore repository")?;
        ensure(!gate.runs.is_empty(), "gate had no runs")?;
        ensure(
            gate.runs.iter().all(|run| {
                run.evidence
                    .iter()
                    .find(|evidence| evidence.language == "rust")
                    .is_some_and(|evidence| !evidence.complete)
            }),
            "explicit target produced complete Rust evidence",
        )?;
        ensure(
            gate.findings.iter().any(|finding| {
                finding.code == "gate.unprobed"
                    && finding.path.as_deref().is_some_and(|path| {
                        Path::new(path)
                            .extension()
                            .is_some_and(|extension| extension.eq_ignore_ascii_case("rs"))
                    })
            }),
            "explicit target produced no Rust unprobed finding",
        )?;
        ensure(
            !gate
                .findings
                .iter()
                .any(|finding| finding.code == "gate.vacuous"),
            "explicit target produced a vacuous finding",
        )?;
    }
    Ok(())
}

#[test]
fn config_selected_external_build_dir_is_overridden_for_valid_and_vacuous_evidence() -> TestResult {
    let external_build = tempfile::tempdir()?;
    let valid_fixture = gitmonger_fixtures::rust_crate_fixture()?;
    let valid_repository = valid_fixture.fixture().repository();
    use_external_build_dir(valid_repository.path(), external_build.path())?;
    let valid = gitmonger_core::apply(
        valid_repository.path(),
        &independently_compiling_plan(&valid_fixture)?,
        &ApplyOptions {
            write: true,
            gate: Some(GateOptions {
                argv: ["cargo", "check", "--locked", "--offline", "--quiet"]
                    .map(String::from)
                    .into(),
                keep_going: false,
                cache: CacheMode::Bypass,
                timeout: None,
            }),
            ..ApplyOptions::default()
        },
    )?;
    let valid_gate = valid
        .gate
        .ok_or_else(|| io::Error::other("missing valid gate report"))?;
    ensure(
        valid_gate.runs.iter().all(|run| {
            run.evidence
                .iter()
                .find(|evidence| evidence.language == "rust")
                .is_some_and(|evidence| evidence.complete)
        }),
        "config build-dir produced incomplete Rust evidence",
    )?;
    ensure(
        !valid_gate
            .findings
            .iter()
            .any(|finding| matches!(finding.code.as_str(), "gate.unprobed" | "gate.vacuous")),
        "valid config build-dir produced unprobed or vacuous finding",
    )?;

    let vacuous_fixture = gitmonger_fixtures::rust_crate_fixture()?;
    let vacuous_repository = vacuous_fixture.fixture().repository();
    use_external_build_dir(vacuous_repository.path(), external_build.path())?;
    let result = gitmonger_core::apply(
        vacuous_repository.path(),
        &plan(&vacuous_fixture)?,
        &ApplyOptions {
            write: true,
            gate: Some(GateOptions {
                argv: ["cargo", "check", "--locked", "--offline", "--quiet"]
                    .map(String::from)
                    .into(),
                keep_going: false,
                cache: CacheMode::Bypass,
                timeout: None,
            }),
            ..ApplyOptions::default()
        },
    );
    let Err(error) = result else {
        return Err(Box::new(io::Error::other(
            "root-last source was not vacuous",
        )));
    };
    ensure(
        error.findings.iter().any(|finding| {
            finding.code == "gate.vacuous" && finding.path.as_deref() == Some("src/alpha.rs")
        }),
        "root-last source produced no expected vacuous finding",
    )?;
    ensure(
        external_build.path().read_dir()?.next().is_none(),
        "Cargo wrote to the config-selected external build dir",
    )?;
    Ok(())
}

#[test]
fn inherited_external_build_dir_is_overridden_for_reachability() -> TestResult {
    const EXTERNAL_BUILD_ENV: &str = "GITMONGER_TEST_EXTERNAL_BUILD_DIR";
    if let Some(path) = std::env::var_os(EXTERNAL_BUILD_ENV) {
        let external_build = PathBuf::from(path);
        let fixture = gitmonger_fixtures::rust_crate_fixture()?;
        let repository = fixture.fixture().repository();
        let report = gitmonger_core::apply(
            repository.path(),
            &independently_compiling_plan(&fixture)?,
            &ApplyOptions {
                write: true,
                gate: Some(GateOptions {
                    argv: ["cargo", "check", "--locked", "--offline", "--quiet"]
                        .map(String::from)
                        .into(),
                    keep_going: false,
                    cache: CacheMode::Bypass,
                    timeout: None,
                }),
                ..ApplyOptions::default()
            },
        )?;
        let gate = report
            .gate
            .ok_or_else(|| io::Error::other("missing private build-dir gate report"))?;
        ensure(
            gate.runs.iter().all(|run| {
                run.evidence
                    .iter()
                    .find(|evidence| evidence.language == "rust")
                    .is_some_and(|evidence| evidence.complete)
            }),
            "inherited build-dir produced incomplete Rust evidence",
        )?;
        ensure(
            !gate
                .findings
                .iter()
                .any(|finding| matches!(finding.code.as_str(), "gate.unprobed" | "gate.vacuous")),
            "inherited build-dir produced unprobed or vacuous finding",
        )?;
        ensure(
            external_build.read_dir()?.next().is_none(),
            "Cargo wrote to the inherited external build dir",
        )?;
    } else {
        let external_build = tempfile::tempdir()?;
        let output = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "inherited_external_build_dir_is_overridden_for_reachability",
                "--nocapture",
            ])
            .env(EXTERNAL_BUILD_ENV, external_build.path())
            .env("CARGO_BUILD_BUILD_DIR", external_build.path())
            .output()?;
        ensure(
            output.status.success(),
            format!(
                "nested test failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )?;
        ensure(
            external_build.path().read_dir()?.next().is_none(),
            "nested test wrote to the inherited external build dir",
        )?;
    }
    Ok(())
}
