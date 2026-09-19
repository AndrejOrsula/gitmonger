#![forbid(unsafe_code)]
//! Command-line interface for gitmonger.

pub mod cli;
pub mod error;
pub mod gate;
pub mod output;

use std::ffi::OsString;
use std::io;
use std::path::Path;

use clap::Parser;
use cli::{Cli, Command, Format, Trailer};
use error::{ErrorCode, ExitCode};
use gate::GateArgs;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct Failure {
    class: ErrorCode,
    code: String,
    message: String,
    findings: Vec<gitmonger::Finding>,
    details: serde_json::Value,
}

#[derive(Clone, Copy)]
struct ApplyCommandOptions<'a> {
    gate: &'a GateArgs,
    write: bool,
    published: bool,
    require_good_signature: bool,
    trailer: Option<Trailer>,
    format: Format,
}

impl Failure {
    fn usage(message: &(impl std::fmt::Display + ?Sized)) -> Self {
        Self {
            class: ErrorCode::Usage,
            code: "usage".into(),
            message: message.to_string(),
            findings: Vec::new(),
            details: serde_json::Value::Null,
        }
    }

    fn output(error: impl std::fmt::Display) -> Self {
        Self::usage(&error)
    }

    fn core(code: &str, status: u8, message: impl Into<String>) -> Self {
        Self {
            class: ErrorCode::from_exit_code(status),
            code: code.to_owned(),
            message: message.into(),
            findings: Vec::new(),
            details: serde_json::Value::Null,
        }
    }
}

/// Run the command-line interface and return its process status.
#[must_use]
pub fn run() -> std::process::ExitCode {
    let arguments: Vec<OsString> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(&arguments) {
        Ok(cli) => cli,
        Err(error) => {
            let exit = error::clap_exit_for(&error);
            if exit == ExitCode::Success {
                return if error.print().is_ok() {
                    exit.into()
                } else {
                    ExitCode::Usage.into()
                };
            }
            let format = requested_format(&arguments);
            return render_failure(format, "usage", &Failure::usage(&error)).into();
        }
    };
    let command = match &cli.command {
        Command::Plan { .. } => "plan",
        Command::Hunks { .. } => "hunks",
        Command::Check { .. } => "check",
        Command::Explain { .. } => "explain",
        Command::Apply { .. } => "apply",
        Command::Verify { .. } => "verify",
        Command::Undo { .. } => "undo",
        Command::Backups { .. } => "backups",
    };
    match execute(&cli) {
        Ok(code) => std::process::ExitCode::from(code),
        Err(failure) => render_failure(cli.format, command, &failure).into(),
    }
}

fn requested_format(arguments: &[OsString]) -> Format {
    let mut format = Format::Human;
    let mut arguments = arguments.iter().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            break;
        }
        if argument == "--format=json" {
            format = Format::Json;
        } else if argument == "--format=human" {
            format = Format::Human;
        } else if argument == "--format" {
            match arguments.next().and_then(|value| value.to_str()) {
                Some("json") => format = Format::Json,
                Some("human") => format = Format::Human,
                _ => {}
            }
        }
    }
    format
}

fn execute(cli: &Cli) -> Result<u8, Failure> {
    let directory = std::env::current_dir().map_err(|error| Failure::usage(&error))?;
    match &cli.command {
        Command::Plan { commit, .. } => {
            execute_plan(&directory, commit.as_deref().unwrap_or("HEAD"), cli.format)
        }
        Command::Hunks { commit } => execute_hunks(&directory, commit, cli.format),
        Command::Check { plan } => execute_check(&directory, plan, cli.format),
        Command::Explain { plan } => execute_explain(&directory, plan, cli.format),
        Command::Apply {
            plan,
            gate,
            apply,
            published,
            require_good_signature,
            trailer,
        } => execute_apply(
            &directory,
            plan,
            ApplyCommandOptions {
                gate,
                write: *apply,
                published: *published,
                require_good_signature: *require_good_signature,
                trailer: *trailer,
                format: cli.format,
            },
        ),
        Command::Verify {
            range,
            against,
            gate,
            require_good_signature,
        } => execute_verify(
            &directory,
            range,
            against,
            *require_good_signature,
            gate,
            cli.format,
        ),
        Command::Undo { apply } => execute_undo(&directory, *apply, cli.format),
        Command::Backups { prune, keep, apply } => {
            execute_backups(&directory, *prune, *keep, *apply, cli.format)
        }
    }
}

fn execute_plan(repository_path: &Path, target: &str, format: Format) -> Result<u8, Failure> {
    let repository = open_repository(repository_path)?;
    let snapshot = repository
        .inspect(target, "auto")
        .map_err(|error| repository_failure(error.code(), error.to_string()))?;
    let plan = gitmonger::directory(&snapshot);
    let report = gitmonger::check(&plan, &snapshot);
    let mut stdout = io::stdout().lock();
    output::write_plan(&mut stdout, format, &plan, &report).map_err(Failure::output)?;
    if format == Format::Human && !report.findings.is_empty() {
        output::write_check(&mut io::stderr().lock(), Format::Human, &report)
            .map_err(Failure::output)?;
    }
    Ok(report.exit_code())
}

fn execute_hunks(repository_path: &Path, target: &str, format: Format) -> Result<u8, Failure> {
    let report = gitmonger::hunks(repository_path, target)
        .map_err(|error| repository_failure(error.code(), error.to_string()))?;
    output::write_report(&mut io::stdout().lock(), format, "hunks", &report, 0)
        .map_err(Failure::output)
}

fn execute_check(repository_path: &Path, plan_path: &Path, format: Format) -> Result<u8, Failure> {
    let plan = load_plan(plan_path)?;
    let report = gitmonger::check_repository(repository_path, &plan)
        .map_err(|error| repository_failure(error.code(), error.to_string()))?;
    output::write_check(&mut io::stdout().lock(), format, &report).map_err(Failure::output)?;
    Ok(report.exit_code())
}

fn execute_explain(
    repository_path: &Path,
    plan_path: &Path,
    format: Format,
) -> Result<u8, Failure> {
    let plan = load_plan(plan_path)?;
    let report = gitmonger::explain(repository_path, &plan)
        .map_err(|error| Failure::core(error.code(), error.exit_code(), error.to_string()))?;
    output::write_report(
        &mut io::stdout().lock(),
        format,
        "explain",
        &report,
        report.exit_code(),
    )
    .map_err(Failure::output)
}

fn execute_apply(
    repository_path: &Path,
    plan_path: &Path,
    command: ApplyCommandOptions<'_>,
) -> Result<u8, Failure> {
    let plan = load_plan(plan_path)?;
    let gate = command
        .gate
        .resolve(&plan.policy.gate)
        .map_err(|error| Failure::usage(&error))?;
    let options = gitmonger::ApplyOptions {
        gate,
        write: command.write,
        published: command.published,
        require_good_signature: command.require_good_signature,
        trailer: command.trailer.map(|trailer| match trailer {
            Trailer::SplitFrom => gitmonger::ApplyTrailer::SplitFrom,
        }),
        plan_directory: plan_path.parent().map(Path::to_path_buf),
    };
    let report = gitmonger::apply(repository_path, &plan, &options).map_err(|error| {
        let mut failure = Failure::core(error.code(), error.exit_code(), error.to_string());
        failure.findings = error.findings;
        failure.details = operation_details(error.run_ref.as_deref(), error.gate.as_deref());
        failure
    })?;
    output::write_report(
        &mut io::stdout().lock(),
        command.format,
        "apply",
        &report,
        0,
    )
    .map_err(Failure::output)
}

fn execute_verify(
    repository_path: &Path,
    range: &str,
    against: &str,
    require_good_signature: bool,
    gate: &GateArgs,
    format: Format,
) -> Result<u8, Failure> {
    let gate = gate.resolve(&[]).map_err(|error| Failure::usage(&error))?;
    let options = gitmonger::VerifyOptions {
        gate,
        require_good_signature,
    };
    let report = gitmonger::verify(repository_path, range, against, &options)
        .map_err(|error| Failure::core(error.code(), error.exit_code(), error.to_string()))?;
    output::write_report(
        &mut io::stdout().lock(),
        format,
        "verify",
        &report,
        report.exit_code(),
    )
    .map_err(Failure::output)
}

fn execute_undo(repository_path: &Path, write: bool, format: Format) -> Result<u8, Failure> {
    let report = gitmonger::undo(repository_path, write).map_err(|error| {
        let mut failure = Failure::core(error.code(), error.exit_code(), error.to_string());
        failure.findings = error.findings;
        if let Some(partial) = error.partial {
            failure.details = serde_json::json!({"partial": partial});
        }
        failure
    })?;
    output::write_report(&mut io::stdout().lock(), format, "undo", &report, 0)
        .map_err(Failure::output)
}

fn execute_backups(
    repository_path: &Path,
    prune: bool,
    keep: usize,
    write: bool,
    format: Format,
) -> Result<u8, Failure> {
    let report = gitmonger::backups(repository_path, prune, keep, write).map_err(|error| {
        let mut failure = Failure::core(error.code(), error.exit_code(), error.to_string());
        failure.findings = error.findings;
        if let Some(partial) = error.partial {
            failure.details = serde_json::json!({"partial": partial});
        }
        failure
    })?;
    output::write_report(&mut io::stdout().lock(), format, "backups", &report, 0)
        .map_err(Failure::output)
}

fn load_plan(path: &Path) -> Result<gitmonger::Plan, Failure> {
    let format = gitmonger::PlanFormat::from_path(path)
        .ok_or_else(|| Failure::usage("plan extension must be .toml or .json"))?;
    let text = std::fs::read_to_string(path).map_err(|error| Failure::usage(&error))?;
    gitmonger::model::parse(&text, format).map_err(|error| Failure {
        class: if error.is_schema() {
            ErrorCode::Invalid
        } else {
            ErrorCode::Usage
        },
        code: if error.is_schema() {
            "plan.schema".into()
        } else {
            "usage".into()
        },
        message: error.to_string(),
        findings: Vec::new(),
        details: serde_json::Value::Null,
    })
}

fn open_repository(path: &Path) -> Result<gitmonger::GitBackend, Failure> {
    gitmonger::GitBackend::open(path)
        .map_err(|error| repository_failure(error.code(), error.to_string()))
}

fn repository_failure(code: &str, message: String) -> Failure {
    Failure {
        class: ErrorCode::Repo,
        code: code.into(),
        message,
        findings: Vec::new(),
        details: serde_json::Value::Null,
    }
}

fn operation_details<T: serde::Serialize>(
    run_ref: Option<&str>,
    gate: Option<&T>,
) -> serde_json::Value {
    let mut details = serde_json::Map::new();
    if let Some(run_ref) = run_ref {
        details.insert("run_ref".into(), serde_json::Value::String(run_ref.into()));
    }
    if let Some(gate) = gate
        && let Ok(value) = serde_json::to_value(gate)
    {
        details.insert("gate".into(), value);
    }
    if details.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::Object(details)
    }
}

fn render_failure(format: Format, command: &str, failure: &Failure) -> ExitCode {
    let result = match format {
        Format::Human => output::write_failure_with_findings(
            &mut io::stderr().lock(),
            format,
            command,
            &failure.code,
            &failure.message,
            &failure.findings,
            (!failure.details.is_null()).then_some(&failure.details),
        ),
        Format::Json => output::write_failure_with_findings(
            &mut io::stdout().lock(),
            format,
            command,
            &failure.code,
            &failure.message,
            &failure.findings,
            (!failure.details.is_null()).then_some(&failure.details),
        ),
    };
    if result.is_err() {
        ExitCode::Usage
    } else {
        error::exit_for(failure.class)
    }
}
