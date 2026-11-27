use std::ffi::OsString;
use std::fmt::Display;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use crate::cli::{Cli, Command, ForgeProvider, Format, Strategy, Trailer};
use crate::error::{ErrorCode, ExitCode as CliExitCode};
use crate::gate::GateArgs;
use crate::limits::MAX_PLAN_BYTES;
use crate::{error, findings, generated, interop, interrupt, logging, output};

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
    fn usage(message: &(impl Display + ?Sized)) -> Self {
        Self {
            class: ErrorCode::Usage,
            code: "usage".into(),
            message: message.to_string(),
            findings: Vec::new(),
            details: serde_json::Value::Null,
        }
    }

    fn output(error: impl Display) -> Self {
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

/// Run the CLI and return its process status.
#[must_use = "return the command's exit status to the caller"]
pub fn run() -> ExitCode {
    use clap::Parser;

    let unhandled = interrupt::install();
    logging::install();
    interrupt::report(unhandled);
    let arguments: Vec<OsString> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(&arguments) {
        Ok(cli) => cli,
        Err(error) => {
            let exit = error::clap_exit_for(&error);
            if exit == CliExitCode::Success {
                return if error.print().is_ok() {
                    exit.into()
                } else {
                    CliExitCode::Usage.into()
                };
            }
            let format = requested_format(&arguments);
            return render_failure(format, "usage", &Failure::usage(&error)).into();
        }
    };
    let command = cli.command.as_ref().map_or(
        if cli.explain.is_some() {
            "explain"
        } else {
            "usage"
        },
        command_name,
    );
    match execute(&cli) {
        Ok(code) => interrupt::status().map_or_else(|| ExitCode::from(code), ExitCode::from),
        Err(failure) => {
            let output_command = if command == "plan"
                && failure.class == ErrorCode::Usage
                && failure.code == "usage"
            {
                "usage"
            } else {
                command
            };
            let rendered = render_failure(cli.format, output_command, &failure);
            // A command that failed because it was interrupted exits like the
            // signal that stopped it, after its cleanup and report.
            interrupt::status().map_or_else(|| rendered.into(), ExitCode::from)
        }
    }
}

/// Find the output format after clap rejects the arguments. The last valid
/// `--format` wins. If another option follows `--format`, keep scanning.
fn requested_format(arguments: &[OsString]) -> Format {
    let mut format = Format::Human;
    let mut arguments = arguments.iter().skip(1).peekable();
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            break;
        }
        if argument == "--format=json" {
            format = Format::Json;
        } else if argument == "--format=human" {
            format = Format::Human;
        } else if argument == "--format" {
            let is_option = arguments
                .peek()
                .is_some_and(|value| value.as_encoded_bytes().starts_with(b"-"));
            if is_option {
                continue;
            }
            match arguments.next().and_then(|value| value.to_str()) {
                Some("json") => format = Format::Json,
                Some("human") => format = Format::Human,
                _ => {}
            }
        }
    }
    format
}

type ProposedPlan = (gitmonger::Plan, gitmonger::CheckReport);

fn execute(cli: &Cli) -> Result<u8, Failure> {
    if cli.explain.is_some() && cli.command.is_some() {
        return Err(Failure::usage(
            "--explain CODE cannot be combined with a subcommand",
        ));
    }
    if let Some(code) = cli.explain.as_deref() {
        return execute_explain_code(code, cli.format);
    }
    let command = cli
        .command
        .as_ref()
        .ok_or_else(|| Failure::usage("choose a subcommand"))?;
    let directory = std::env::current_dir().map_err(|error| Failure::usage(&error))?;
    match command {
        Command::Plan { commit, strategy } => execute_plan(
            &directory,
            commit.as_deref().unwrap_or("HEAD"),
            *strategy,
            cli.format,
        ),
        Command::ImportTodo { todo, range } => {
            execute_import_todo(&directory, todo, range, cli.format)
        }
        Command::ImportHc { rewrite, evidence } => {
            execute_import_hc(&directory, rewrite, evidence, cli.format)
        }
        Command::Forge {
            range,
            provider,
            remote,
            base,
            branch_prefix,
            independent,
        } => execute_forge(
            &directory,
            range,
            &forge_options(*provider, remote, base, branch_prefix, *independent),
            cli.format,
        ),
        Command::Completions { shell } => execute_completions(shell, cli.format),
        Command::Man => execute_man(cli.format),
        Command::ResolveJj { change, jj_command } => {
            execute_resolve_jj(&directory, change, jj_command, cli.format)
        }
        Command::PlanJj { change, jj_command } => {
            execute_plan_jj(&directory, change, jj_command, cli.format)
        }
        Command::ExportJj { plan, jj_command } => {
            execute_export_jj(&directory, plan, jj_command, cli.format)
        }
        Command::Hunks { commit } => execute_hunks(&directory, commit, cli.format),
        Command::Order { plan } => execute_order(&directory, plan, cli.format),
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
            allow_unsigned,
        } => execute_verify(
            &directory,
            range,
            against,
            *require_good_signature,
            *allow_unsigned,
            gate,
            cli.format,
        ),
        Command::Undo { apply } => execute_undo(&directory, *apply, cli.format),
        Command::Unlock { apply } => execute_unlock(&directory, *apply, cli.format),
        Command::Backups { prune, keep, apply } => {
            execute_backups(&directory, *prune, *keep, *apply, cli.format)
        }
    }
}

fn forge_options(
    provider: ForgeProvider,
    remote: &str,
    base: &str,
    branch_prefix: &str,
    independent: bool,
) -> gitmonger::ForgeOptions {
    gitmonger::ForgeOptions {
        provider: match provider {
            ForgeProvider::Github => gitmonger::ForgeProvider::Github,
            ForgeProvider::Gitlab => gitmonger::ForgeProvider::Gitlab,
        },
        remote: remote.to_owned(),
        base_branch: base.to_owned(),
        branch_prefix: branch_prefix.to_owned(),
        stack: !independent,
    }
}

fn command_name(command: &Command) -> &'static str {
    match command {
        Command::Plan { .. } => "plan",
        Command::ImportTodo { .. } => "import-todo",
        Command::ImportHc { .. } => "import-hc",
        Command::Forge { .. } => "forge",
        Command::Completions { .. } => "completions",
        Command::Man => "man",
        Command::Hunks { .. } => "hunks",
        Command::Order { .. } => "order",
        Command::Check { .. } => "check",
        Command::Explain { .. } => "explain",
        Command::Apply { .. } => "apply",
        Command::Verify { .. } => "verify",
        Command::Undo { .. } => "undo",
        Command::Unlock { .. } => "unlock",
        Command::Backups { .. } => "backups",
        Command::ResolveJj { .. } => "resolve-jj",
        Command::PlanJj { .. } => "plan-jj",
        Command::ExportJj { .. } => "export-jj",
    }
}

fn execute_plan(
    repository_path: &Path,
    target: &str,
    strategy: Strategy,
    format: Format,
) -> Result<u8, Failure> {
    let (plan, report) = match strategy {
        Strategy::Dir => plan_directory(repository_path, target),
        Strategy::Dep => plan_dependency(repository_path, target),
        Strategy::Churn => plan_churn(repository_path, target),
    }?;
    print_draft("plan", format, &plan, &report)?;
    Ok(report.exit_code())
}

fn print_draft(
    command: &str,
    format: Format,
    plan: &gitmonger::Plan,
    report: &gitmonger::CheckReport,
) -> Result<(), Failure> {
    let mut stdout = io::stdout().lock();
    output::write_named_plan(&mut stdout, format, command, plan, report)
        .map_err(Failure::output)?;
    if format == Format::Human && !report.findings.is_empty() {
        output::write_check(&mut io::stderr().lock(), Format::Human, report)
            .map_err(Failure::output)?;
    }
    Ok(())
}

fn plan_directory(repository_path: &Path, target: &str) -> Result<ProposedPlan, Failure> {
    let repository = open_repository(repository_path)?;
    let snapshot = repository
        .inspect(target, "auto")
        .map_err(|error| repository_failure(error.code(), error.to_string()))?;
    let plan = gitmonger::directory(&snapshot)
        .map_err(|error| repository_failure(error.code(), error.to_string()))?;
    let report = gitmonger::check(&plan, &snapshot);
    Ok((plan, report))
}

fn plan_dependency(repository_path: &Path, target: &str) -> Result<ProposedPlan, Failure> {
    let dependency = gitmonger::dependency(repository_path, target)
        .map_err(|error| repository_failure(error.code(), error.to_string()))?;
    Ok((dependency.plan, dependency.report))
}

fn plan_churn(repository_path: &Path, target: &str) -> Result<ProposedPlan, Failure> {
    let churn = gitmonger::churn(repository_path, target).map_err(|error| {
        let code = error.code();
        Failure::core(&code, error.exit_code(), error.to_string())
    })?;
    Ok((churn.plan, churn.report))
}

fn execute_import_todo(
    repository_path: &Path,
    todo_path: &Path,
    range: &str,
    format: Format,
) -> Result<u8, Failure> {
    let todo = interop::read_todo(todo_path)
        .map_err(|error| Failure::core(error.code(), error.exit_code(), error.to_string()))?;
    let imported = gitmonger::import_todo(repository_path, range, &todo)
        .map_err(|error| Failure::core(error.code(), error.exit_code(), error.to_string()))?;
    print_draft("import-todo", format, &imported.plan, &imported.report)?;
    Ok(imported.report.exit_code())
}

fn execute_import_hc(
    repository_path: &Path,
    rewrite_path: &Path,
    evidence_path: &Path,
    format: Format,
) -> Result<u8, Failure> {
    let rewrite = interop::read_hc_input(rewrite_path, interop::HcInputKind::Rewrite)
        .map_err(|error| Failure::core(error.code(), error.exit_code(), error.to_string()))?;
    let evidence = interop::read_hc_input(evidence_path, interop::HcInputKind::Evidence)
        .map_err(|error| Failure::core(error.code(), error.exit_code(), error.to_string()))?;
    let imported = gitmonger::import_hc(repository_path, &rewrite, &evidence)
        .map_err(|error| Failure::core(error.code(), error.exit_code(), error.to_string()))?;
    print_draft("import-hc", format, &imported.plan, &imported.report)?;
    Ok(imported.report.exit_code())
}

fn execute_forge(
    repository_path: &Path,
    range: &str,
    options: &gitmonger::ForgeOptions,
    format: Format,
) -> Result<u8, Failure> {
    let report =
        gitmonger::forge(repository_path, range, options).map_err(|error| forge_failure(&error))?;
    output::write_report(&mut io::stdout().lock(), format, "forge", &report, 0)
        .map_err(Failure::output)
}

fn forge_failure(error: &gitmonger::ForgeError) -> Failure {
    let status = match error {
        gitmonger::ForgeError::Repository(_) | gitmonger::ForgeError::RangeRequired { .. } => 5,
        gitmonger::ForgeError::Resources { .. } | gitmonger::ForgeError::BaseMismatch { .. } => 2,
        gitmonger::ForgeError::InvalidBranch { .. }
        | gitmonger::ForgeError::InvalidRemote { .. }
        | gitmonger::ForgeError::InvalidMessage { .. } => 1,
    };
    Failure::core(error.code(), status, error.to_string())
}

fn execute_completions(shell: &str, format: Format) -> Result<u8, Failure> {
    let rendered = generated::completions(shell).map_err(|error| Failure::usage(&error))?;
    if format == Format::Human {
        io::stdout()
            .lock()
            .write_all(rendered.as_bytes())
            .map_err(Failure::output)?;
        return Ok(0);
    }
    output::write_report(
        &mut io::stdout().lock(),
        format,
        "completions",
        &serde_json::json!({"text": rendered}),
        0,
    )
    .map_err(Failure::output)
}

fn execute_man(format: Format) -> Result<u8, Failure> {
    let rendered = generated::manual().map_err(|error| Failure::usage(&error))?;
    if format == Format::Human {
        io::stdout()
            .lock()
            .write_all(rendered.as_bytes())
            .map_err(Failure::output)?;
        return Ok(0);
    }
    output::write_report(
        &mut io::stdout().lock(),
        format,
        "man",
        &serde_json::json!({"text": rendered}),
        0,
    )
    .map_err(Failure::output)
}

fn execute_explain_code(code: &str, format: Format) -> Result<u8, Failure> {
    let explanation = findings::explanation(code).ok_or_else(|| {
        let message = format!("unknown finding or error code `{code}`");
        Failure::usage(&message)
    })?;
    output::write_report(&mut io::stdout().lock(), format, "explain", &explanation, 0)
        .map_err(Failure::output)
}

fn execute_resolve_jj(
    repository_path: &Path,
    change: &str,
    jj_command: &Path,
    format: Format,
) -> Result<u8, Failure> {
    let revision = gitmonger::resolve_change(repository_path, change, jj_command)
        .map_err(|error| jj_failure(&error))?;
    output::write_report(&mut io::stdout().lock(), format, "resolve-jj", &revision, 0)
        .map_err(Failure::output)
}

fn execute_plan_jj(
    repository_path: &Path,
    change: &str,
    jj_command: &Path,
    format: Format,
) -> Result<u8, Failure> {
    let revision = gitmonger::resolve_change(repository_path, change, jj_command)
        .map_err(|error| jj_failure(&error))?;
    let (plan, report) = plan_directory(repository_path, &revision.commit_id)?;
    print_draft("plan-jj", format, &plan, &report)?;
    Ok(report.exit_code())
}

fn execute_export_jj(
    repository_path: &Path,
    plan_path: &Path,
    jj_command: &Path,
    format: Format,
) -> Result<u8, Failure> {
    let plan = load_plan(plan_path)?;
    let report = gitmonger::jj_script(repository_path, &plan, jj_command)
        .map_err(|error| jj_failure(&error))?;
    if format == Format::Human {
        io::stdout()
            .lock()
            .write_all(report.script.as_bytes())
            .map_err(Failure::output)?;
        return Ok(0);
    }
    output::write_report(&mut io::stdout().lock(), format, "export-jj", &report, 0)
        .map_err(Failure::output)
}

fn jj_failure(error: &gitmonger::JjError) -> Failure {
    let status = match error {
        gitmonger::JjError::InvalidChangeId { .. }
        | gitmonger::JjError::InvalidExecutable { .. }
        | gitmonger::JjError::Unsupported { .. }
        | gitmonger::JjError::InvalidPlan { .. }
        | gitmonger::JjError::InvalidData { .. } => 2,
        gitmonger::JjError::Resources { .. }
        | gitmonger::JjError::Process { .. }
        | gitmonger::JjError::ResolutionOutput { .. }
        | gitmonger::JjError::DivergentChange { .. }
        | gitmonger::JjError::NonGitCommit { .. }
        | gitmonger::JjError::Repository(_) => 5,
    };
    Failure::core(error.code(), status, error.to_string())
}

fn execute_hunks(repository_path: &Path, target: &str, format: Format) -> Result<u8, Failure> {
    let report = gitmonger::hunks(repository_path, target)
        .map_err(|error| repository_failure(error.code(), error.to_string()))?;
    output::write_report(&mut io::stdout().lock(), format, "hunks", &report, 0)
        .map_err(Failure::output)
}

fn execute_order(repository_path: &Path, plan_path: &Path, format: Format) -> Result<u8, Failure> {
    let plan = load_plan(plan_path)?;
    let report = gitmonger::order(repository_path, &plan)
        .map_err(|error| repository_failure(error.code(), error.to_string()))?;
    output::write_report(
        &mut io::stdout().lock(),
        format,
        "order",
        &report,
        report.exit_code(),
    )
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
    allow_unsigned: bool,
    gate: &GateArgs,
    format: Format,
) -> Result<u8, Failure> {
    let gate = gate.resolve(&[]).map_err(|error| Failure::usage(&error))?;
    let options = gitmonger::VerifyOptions {
        gate,
        require_good_signature,
        allow_unsigned,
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

fn execute_unlock(repository_path: &Path, write: bool, format: Format) -> Result<u8, Failure> {
    let report = gitmonger::unlock(repository_path, write).map_err(|error| {
        let mut failure = Failure::core(error.code(), error.exit_code(), error.to_string());
        failure.findings = error.findings;
        failure
    })?;
    output::write_report(&mut io::stdout().lock(), format, "unlock", &report, 0)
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
    use std::io::Read;

    let format = gitmonger::PlanFormat::from_path(path)
        .ok_or_else(|| Failure::usage("plan extension must be .toml or .json"))?;
    let file = File::open(path).map_err(|error| Failure::usage(&error))?;
    let mut bytes = Vec::new();
    file.take((MAX_PLAN_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| Failure::usage(&error))?;
    if bytes.len() > MAX_PLAN_BYTES {
        return Err(Failure::core(
            "plan.resources",
            2,
            format!("plan input exceeds the {MAX_PLAN_BYTES}-byte limit"),
        ));
    }
    let text = String::from_utf8(bytes).map_err(|error| Failure::usage(&error))?;
    gitmonger::model::parse_for_cli(&text, format).map_err(|error| Failure {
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
    let status = if code == "usage" {
        1
    } else if code.starts_with("repo.") {
        5
    } else {
        2
    };
    Failure::core(code, status, message)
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

fn render_failure(format: Format, command: &str, failure: &Failure) -> CliExitCode {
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
        CliExitCode::Usage
    } else {
        error::exit_for(failure.class)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::Write;

    use super::{ErrorCode, Format, load_plan, repository_failure, requested_format};

    fn format_of(arguments: &[&str]) -> Format {
        let arguments = std::iter::once("gitmonger")
            .chain(arguments.iter().copied())
            .map(OsString::from)
            .collect::<Vec<_>>();
        requested_format(&arguments)
    }

    #[test]
    fn format_prescan_never_takes_an_option_as_its_value() {
        assert_eq!(
            format_of(&["--format", "--format", "json", "bogus"]),
            Format::Json
        );
        assert_eq!(format_of(&["--format", "--explain", "json"]), Format::Human);
        assert_eq!(format_of(&["--format", "json", "--format"]), Format::Json);
        assert_eq!(
            format_of(&["--format=json", "--format", "human"]),
            Format::Human
        );
        assert_eq!(format_of(&["--", "--format", "json"]), Format::Human);
        assert_eq!(format_of(&["--format", "-x"]), Format::Human);
    }

    #[test]
    fn backend_failure_classes_follow_finding_prefixes() {
        assert_eq!(
            repository_failure("repo.resources", "repo".into()).class,
            ErrorCode::Repo
        );
        assert_eq!(
            repository_failure("order.resources", "plan".into()).class,
            ErrorCode::Invalid
        );
        assert_eq!(
            repository_failure("hunk.resources", "plan".into()).class,
            ErrorCode::Invalid
        );
        assert_eq!(
            repository_failure("usage", "usage".into()).class,
            ErrorCode::Usage
        );
    }

    #[test]
    fn cli_loader_defaults_skinny_plan_to_signed_policy() {
        let text = "[meta]\ntarget = \"target\"\n\n[[unit]]\nmessage = \"feat: add behavior\"\n";
        let mut file = tempfile::Builder::new()
            .suffix(".toml")
            .tempfile()
            .expect("temporary plan file");
        file.write_all(text.as_bytes()).expect("write plan");

        let parsed = load_plan(file.path()).expect("native plan parses");
        let defaults = gitmonger::model::Policy::brief_signed();
        assert_eq!(parsed.policy.sign, defaults.sign);
        assert_eq!(parsed.policy.signoff, defaults.signoff);
        assert_eq!(parsed.policy.subject_max, defaults.subject_max);
        assert_eq!(parsed.policy.subject_only, defaults.subject_only);
    }

    #[test]
    fn cli_loader_preserves_explicit_legacy_policy_overrides() {
        let text = "[meta]\ntarget = \"target\"\n\n[policy]\nsign = false\nsignoff = false\nsubject_max = 0\nsubject_only = false\n\n[[unit]]\nmessage = \"feat: add behavior\"\n";
        let mut file = tempfile::Builder::new()
            .suffix(".toml")
            .tempfile()
            .expect("temporary plan file");
        file.write_all(text.as_bytes()).expect("write plan");
        let parsed = load_plan(file.path()).expect("explicit policy parses");

        assert_eq!(parsed.policy.sign, Some(false));
        assert!(!parsed.policy.signoff);
        assert_eq!(parsed.policy.subject_max, 0);
        assert!(!parsed.policy.subject_only);
    }

    #[test]
    fn cli_loader_preserves_canonical_v1_unsigned_policy() {
        let plan = gitmonger::Plan {
            meta: gitmonger::model::Meta {
                target: "target".into(),
                base: "auto".into(),
                timestamps: gitmonger::model::Timestamps::Preserve,
                schedule: None,
            },
            policy: gitmonger::model::Policy::default(),
            units: vec![gitmonger::model::Unit {
                message: "feat: add behavior".into(),
                body: None,
                paths: vec!["src/lib.rs".into()],
                hunks: Vec::new(),
            }],
        };
        let text = gitmonger::model::to_toml(&plan).expect("canonical v1 plan");
        let mut file = tempfile::Builder::new()
            .suffix(".toml")
            .tempfile()
            .expect("temporary plan file");
        file.write_all(text.as_bytes()).expect("write plan");

        let parsed = load_plan(file.path()).expect("canonical v1 plan parses");
        assert_eq!(parsed, plan);
    }
}
