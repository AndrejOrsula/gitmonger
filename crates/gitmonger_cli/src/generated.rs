//! Deterministic generated CLI text.

use std::collections::BTreeMap;
use std::io;

use clap::CommandFactory;
use clap_complete::{Generator, Shell};
use clap_mangen::Man;

use crate::cli::Cli;

/// Package version whose release [`RELEASE_DATE`] records.
///
/// The root manual's `.TH` header pairs [`RELEASE_DATE`] with the package
/// version, as in `.TH gitmonger 1 <date> "gitmonger <version>"`. The release
/// process updates both constants together with `workspace.package.version`
/// in the root `Cargo.toml`. A unit test fails while this value differs from
/// the package version, so a version bump cannot leave a stale manual date
/// behind silently.
pub const RELEASE_VERSION: &str = "0.1.0";

/// Release date, as `YYYY-MM-DD`, in the `.TH` header of every generated
/// manual page.
///
/// The date is source data rather than the build clock or environment, so one
/// source tree always renders byte-identical manual pages. Update it only
/// with [`RELEASE_VERSION`], as part of a release.
pub const RELEASE_DATE: &str = "2026-09-20";

const BIN_NAME: &str = "gitmonger";

/// Errors produced while rendering generated CLI text.
#[derive(Debug, thiserror::Error)]
pub enum GeneratedError {
    /// The requested shell is not supported by `clap_complete`.
    #[error("unsupported shell {shell:?}; expected bash, zsh, fish, powershell, or elvish")]
    InvalidShell {
        /// The unsupported shell name supplied by the caller.
        shell: String,
    },
    /// A shell completion generator could not write its output.
    #[error("could not generate {shell} completion: {source}")]
    Completion {
        /// The requested shell name.
        shell: String,
        /// The underlying writer failure.
        #[source]
        source: io::Error,
    },
    /// The manual generator could not write its output.
    #[error("could not render manual: {0}")]
    Manual(#[source] io::Error),
    /// A generator returned bytes that were not UTF-8 text.
    #[error("generated CLI text was not valid UTF-8: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),
}

/// Render a shell completion script for the actual CLI definition.
///
/// # Errors
/// Returns an error for an unsupported shell or a text generation failure.
pub fn completions(shell: &str) -> Result<String, GeneratedError> {
    use std::str::FromStr;

    let parsed = Shell::from_str(shell).map_err(|_| GeneratedError::InvalidShell {
        shell: shell.to_owned(),
    })?;
    let mut command = Cli::command();
    command.set_bin_name(BIN_NAME);
    command.build();

    let mut output = Vec::new();
    parsed
        .try_generate(&command, &mut output)
        .map_err(|source| GeneratedError::Completion {
            shell: shell.to_owned(),
            source,
        })?;
    String::from_utf8(output).map_err(GeneratedError::from)
}

/// Render the root `gitmonger(1)` manual page.
///
/// # Errors
/// Returns an error when manual rendering or UTF-8 conversion fails.
pub fn manual() -> Result<String, GeneratedError> {
    render_manual(Cli::command())
}

/// Render the root manual and every visible subcommand manual in name order.
///
/// # Errors
/// Returns an error when any manual page cannot be rendered as UTF-8.
pub fn manuals() -> Result<BTreeMap<String, String>, GeneratedError> {
    let mut rendered = BTreeMap::new();
    collect_manuals(&Cli::command(), &mut rendered)?;
    Ok(rendered)
}

fn render_manual(command: clap::Command) -> Result<String, GeneratedError> {
    let manual = Man::new(command).date(RELEASE_DATE);
    let mut output = Vec::new();
    manual.render(&mut output).map_err(GeneratedError::Manual)?;
    String::from_utf8(output).map_err(GeneratedError::from)
}

fn collect_manuals(
    command: &clap::Command,
    rendered: &mut BTreeMap<String, String>,
) -> Result<(), GeneratedError> {
    rendered.insert(
        command.get_name().to_owned(),
        render_manual(command.clone())?,
    );
    for subcommand in command
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set())
    {
        collect_manuals(subcommand, rendered)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::Command;

    use tempfile::NamedTempFile;

    use super::{GeneratedError, RELEASE_DATE, RELEASE_VERSION, completions, manual, manuals};

    #[test]
    fn completions_are_deterministic_and_describe_the_cli() {
        for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
            let first = completions(shell);
            assert!(first.is_ok(), "{shell} completion failed: {first:?}");
            let Some(first) = first.ok() else {
                continue;
            };
            let second = completions(shell);
            assert!(second.is_ok(), "{shell} completion failed: {second:?}");
            let Some(second) = second.ok() else {
                continue;
            };
            assert_eq!(first, second, "{shell} completion changed between renders");
            assert!(first.contains("gitmonger"), "{shell} lacks the binary name");
            assert!(first.contains("plan"), "{shell} lacks the plan command");
            let format_marker = if shell == "fish" {
                "format"
            } else {
                "--format"
            };
            assert!(
                first.contains(format_marker),
                "{shell} lacks the format flag"
            );
        }
    }

    #[test]
    fn invalid_shell_is_typed() {
        let result = completions("ksh");
        assert!(matches!(
            result,
            Err(GeneratedError::InvalidShell { shell }) if shell == "ksh"
        ));
    }

    #[test]
    fn bash_completion_passes_shell_syntax_check() {
        let script = completions("bash");
        assert!(script.is_ok(), "bash completion failed: {script:?}");
        let Some(script) = script.ok() else {
            return;
        };
        if gitmonger_fixtures::skip_without_host_tool(
            "bash_completion_passes_shell_syntax_check",
            &["bash"],
        ) {
            return;
        }

        let check = (|| -> std::io::Result<bool> {
            let mut file = NamedTempFile::new()?;
            file.write_all(script.as_bytes())?;
            Ok(Command::new("bash")
                .arg("-n")
                .arg(file.path())
                .status()?
                .success())
        })();
        assert!(check.is_ok(), "bash syntax check could not run: {check:?}");
        let Some(passed) = check.ok() else {
            return;
        };
        assert!(passed);
    }

    #[test]
    fn manual_has_stable_title_and_actual_names() {
        let rendered = manual();
        assert!(rendered.is_ok(), "manual rendering failed: {rendered:?}");
        let Some(rendered) = rendered.ok() else {
            return;
        };
        assert!(rendered.contains(&format!(".TH gitmonger 1 {RELEASE_DATE}")));
        assert!(rendered.contains("gitmonger"));
        assert!(rendered.contains("plan"));
        assert!(rendered.contains("format"));
    }

    #[test]
    fn release_date_belongs_to_the_package_version() {
        assert_eq!(
            RELEASE_VERSION,
            env!("CARGO_PKG_VERSION"),
            "update RELEASE_VERSION and RELEASE_DATE in generated.rs with the release"
        );
        let fields: Vec<&str> = RELEASE_DATE.split('-').collect();
        assert_eq!(
            fields.iter().map(|field| field.len()).collect::<Vec<_>>(),
            [4, 2, 2],
            "{RELEASE_DATE} is not YYYY-MM-DD"
        );
        assert!(
            fields
                .iter()
                .all(|field| field.bytes().all(|byte| byte.is_ascii_digit())),
            "{RELEASE_DATE} is not YYYY-MM-DD"
        );
        let month: u8 = fields[1].parse().expect("two-digit month");
        let day: u8 = fields[2].parse().expect("two-digit day");
        assert!(
            (1..=12).contains(&month),
            "{RELEASE_DATE} has no such month"
        );
        assert!((1..=31).contains(&day), "{RELEASE_DATE} has no such day");
    }

    #[test]
    fn manuals_include_root_and_visible_subcommands_in_name_order() {
        let rendered = manuals();
        assert!(rendered.is_ok(), "manual rendering failed: {rendered:?}");
        let Some(rendered) = rendered.ok() else {
            return;
        };
        assert!(rendered.contains_key("gitmonger"));
        assert!(rendered.contains_key("plan"));
        assert!(
            rendered
                .keys()
                .zip(rendered.keys().skip(1))
                .all(|(left, right)| left < right)
        );
        assert!(rendered.values().all(|text| text.contains(".TH")));
    }
}
