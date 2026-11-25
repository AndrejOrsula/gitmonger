use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::ExitCode;

use crate::{absorb, links};

/// Run development commands, including schema regeneration, drift and link
/// checks.
#[must_use = "return the development command's exit status to the caller"]
pub fn run() -> ExitCode {
    run_with(std::env::args_os().skip(1))
}

/// Run one development command from `args`, which exclude the program name.
///
/// A missing or unknown subcommand prints every usage line and fails, so a CI
/// step with a typo cannot pass.
#[must_use = "check the exit status or return it to the caller"]
pub fn run_with(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    const SCHEMA_USAGE: &str = "Usage: cargo dev schema [--check]";
    const ABSORB_USAGE: &str = "Usage: cargo dev absorb-smoke [EXECUTABLE]";
    const LINKS_USAGE: &str = "Usage: cargo dev links --check";
    let mut args = args.into_iter();
    let first = args.next();
    let second = args.next();
    let extra = args.next();
    match first.as_deref() {
        Some(command) if command == OsStr::new("schema") => {
            let check = second.as_deref() == Some(OsStr::new("--check"));
            if (second.is_some() && !check) || extra.is_some() {
                eprintln!("{SCHEMA_USAGE}");
                return ExitCode::FAILURE;
            }
            match crate::schema::workspace_schemas(check) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(command) if command == OsStr::new("links") => {
            if second.as_deref() != Some(OsStr::new("--check")) || extra.is_some() {
                eprintln!("{LINKS_USAGE}");
                return ExitCode::FAILURE;
            }
            run_links()
        }
        Some(command) if command == OsStr::new("absorb-smoke") => {
            if extra.is_some() {
                eprintln!("{ABSORB_USAGE}");
                return ExitCode::FAILURE;
            }
            let result = second.map_or_else(absorb::run_from_env, |executable| {
                absorb::run(Path::new(&executable))
            });
            match result {
                Ok(report) => match serde_json::to_string_pretty(&report) {
                    Ok(json) => {
                        println!("{json}");
                        ExitCode::SUCCESS
                    }
                    Err(error) => {
                        eprintln!("absorb-smoke output failed: {error}");
                        ExitCode::FAILURE
                    }
                },
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::FAILURE
                }
            }
        }
        None | Some(_) => {
            eprintln!("{SCHEMA_USAGE}\n{LINKS_USAGE}\n{ABSORB_USAGE}");
            ExitCode::FAILURE
        }
    }
}

/// Check local Markdown links, print each broken one as `file:line: target`
/// and fail if any is broken or the check cannot complete.
fn run_links() -> ExitCode {
    match links::check_workspace() {
        Ok(report) if report.broken.is_empty() => {
            println!(
                "links: {} local links in {} Markdown files resolve",
                report.links, report.files
            );
            ExitCode::SUCCESS
        }
        Ok(report) => {
            for broken in &report.broken {
                eprintln!("{broken}");
            }
            eprintln!(
                "links: {} of {} local links in {} Markdown files are broken",
                report.broken.len(),
                report.links,
                report.files
            );
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("links: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::process::ExitCode;

    use super::run_with;

    #[test]
    fn missing_or_unknown_subcommands_fail() {
        assert_eq!(run_with(Vec::<OsString>::new()), ExitCode::FAILURE);
        assert_eq!(run_with([OsString::from("schemas")]), ExitCode::FAILURE);
        assert_eq!(
            run_with([OsString::from("schema"), OsString::from("--chek")]),
            ExitCode::FAILURE
        );
        assert_eq!(run_with([OsString::from("links")]), ExitCode::FAILURE);
        assert_eq!(
            run_with([OsString::from("links"), OsString::from("--chek")]),
            ExitCode::FAILURE
        );
        assert_eq!(
            run_with([
                OsString::from("links"),
                OsString::from("--check"),
                OsString::from("extra"),
            ]),
            ExitCode::FAILURE
        );
    }
}
