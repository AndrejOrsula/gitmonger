//! Command-line selection for check commands.

use std::time::Duration;

use clap::{ArgGroup, Args, ValueEnum};
use gitmonger::{CacheMode, GateOptions};

/// Built-in command for `--gate-from`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum GatePreset {
    /// Run locked `cargo check`.
    #[value(name = "cargo-check")]
    CargoCheck,
    /// Run locked `cargo test`.
    #[value(name = "cargo-test")]
    CargoTest,
    /// Run pytest and stop at the first failure.
    #[value(name = "pytest")]
    Pytest,
    /// Run `npm run build`.
    #[value(name = "npm-build")]
    NpmBuild,
}

impl GatePreset {
    fn argv(self) -> Vec<String> {
        match self {
            Self::CargoCheck => ["cargo", "check", "--locked"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            Self::CargoTest => ["cargo", "test", "--locked"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            Self::Pytest => ["pytest", "-x"].into_iter().map(str::to_owned).collect(),
            Self::NpmBuild => ["npm", "run", "build"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    }
}

/// Check commands for `apply` and `verify`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
#[command(
    group(
        ArgGroup::new("gate-source")
            .args(["gate", "gate_from"])
            .multiple(false)
    ),
    group(
        ArgGroup::new("gate-modifiers")
            .args(["keep_going", "no_gate_cache", "gate_timeout"])
            .multiple(true)
            .requires("gate-source")
    )
)]
pub struct GateArgs {
    /// Run COMMAND directly; quote words with shell-style syntax.
    /// On apply, omit COMMAND to use the command saved in the plan.
    #[arg(long, value_name = "COMMAND", num_args = 0..=1)]
    #[allow(clippy::option_option)]
    pub gate: Option<Option<String>>,
    /// Choose a built-in check command.
    #[arg(long, value_enum)]
    pub gate_from: Option<GatePreset>,
    /// Continue after a unit's check command fails.
    #[arg(long)]
    pub keep_going: bool,
    /// Run the check even when a cached result is available.
    #[arg(long)]
    pub no_gate_cache: bool,
    /// Stop the check command after this many seconds.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    pub gate_timeout: Option<u64>,
}

impl GateArgs {
    /// Choose the requested command, using the plan's saved command when needed.
    ///
    /// # Errors
    ///
    /// Returns an error if command choices conflict, the command is empty or
    /// malformed, or an argument contains a NUL byte.
    pub fn resolve(&self, policy: &[String]) -> Result<Option<GateOptions>, String> {
        let argv = match (&self.gate, self.gate_from) {
            (Some(_), Some(_)) => {
                return Err("use either --gate or --gate-from, not both".to_owned());
            }
            (Some(Some(command)), None) => shell_words::split(command)
                .map_err(|error| format!("cannot read --gate command: {error}"))?,
            (Some(None), None) => policy.to_vec(),
            (None, Some(preset)) => preset.argv(),
            (None, None) => {
                if self.keep_going || self.no_gate_cache || self.gate_timeout.is_some() {
                    return Err(
                        "--keep-going, --no-gate-cache and --gate-timeout require --gate or \
                         --gate-from"
                            .to_owned(),
                    );
                }
                return Ok(None);
            }
        };

        let Some((executable, arguments)) = argv.split_first() else {
            return Err("check command is empty".to_owned());
        };
        if executable.is_empty() {
            return Err("check command has no program name".to_owned());
        }
        if executable.contains('\0') || arguments.iter().any(|argument| argument.contains('\0')) {
            return Err("check command contains a NUL byte".to_owned());
        }

        Ok(Some(GateOptions {
            argv,
            keep_going: self.keep_going,
            cache: if self.no_gate_cache {
                CacheMode::Bypass
            } else {
                CacheMode::Use
            },
            timeout: self.gate_timeout.map(Duration::from_secs),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use clap::Parser;
    use clap::error::ErrorKind;

    use super::{CacheMode, GateArgs, GatePreset};

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(flatten)]
        gate: GateArgs,
    }

    fn parse(arguments: impl IntoIterator<Item = &'static str>) -> GateArgs {
        TestCli::try_parse_from(arguments)
            .expect("gate arguments should parse")
            .gate
    }

    #[test]
    fn bare_gate_is_distinct_from_an_absent_gate() {
        assert_eq!(parse(["test"]).gate, None);
        assert_eq!(parse(["test", "--gate"]).gate, Some(None));
    }

    #[test]
    fn explicit_gate_preserves_quoted_shell_words_and_metacharacters() {
        let args = parse([
            "test",
            "--gate",
            "printf 'literal ; $(echo untouched)' \"two words\"",
        ]);
        let options = args
            .resolve(&[])
            .expect("command should resolve")
            .expect("selected gate should be present");
        assert_eq!(
            options.argv,
            ["printf", "literal ; $(echo untouched)", "two words"]
        );
    }

    #[test]
    fn bare_gate_requires_a_nonempty_plan_policy() {
        let args = parse(["test", "--gate"]);
        let error = args.resolve(&[]).expect_err("bare gate needs policy");
        assert_eq!(error, "check command is empty");
    }

    #[test]
    fn empty_explicit_gate_is_rejected() {
        let args = parse(["test", "--gate", ""]);
        assert_eq!(
            args.resolve(&[])
                .expect_err("an empty command should be rejected"),
            "check command is empty"
        );
    }

    #[test]
    fn explicit_gate_overrides_policy() {
        let args = parse(["test", "--gate", "cargo test --locked"]);
        let options = args
            .resolve(&["policy-gate".to_owned()])
            .expect("command should resolve")
            .expect("selected gate should be present");
        assert_eq!(options.argv, ["cargo", "test", "--locked"]);
    }

    #[test]
    fn absent_gate_does_not_implicitly_use_policy() {
        let args = parse(["test"]);
        assert_eq!(
            args.resolve(&["cargo".to_owned()])
                .expect("an absent gate should resolve successfully"),
            None
        );
    }

    #[test]
    fn preset_commands_are_exact() {
        for (preset, expected) in [
            (
                GatePreset::CargoCheck,
                ["cargo", "check", "--locked"].as_slice(),
            ),
            (
                GatePreset::CargoTest,
                ["cargo", "test", "--locked"].as_slice(),
            ),
            (GatePreset::Pytest, ["pytest", "-x"].as_slice()),
            (GatePreset::NpmBuild, ["npm", "run", "build"].as_slice()),
        ] {
            let args = GateArgs {
                gate: None,
                gate_from: Some(preset),
                keep_going: false,
                no_gate_cache: false,
                gate_timeout: None,
            };
            let options = args
                .resolve(&[])
                .expect("preset should resolve")
                .expect("selected preset should produce a gate");
            assert_eq!(options.argv, expected);
        }
    }

    #[test]
    fn cache_and_keep_going_modifiers_are_forwarded() {
        let args = parse([
            "test",
            "--gate-from",
            "cargo-check",
            "--keep-going",
            "--no-gate-cache",
        ]);
        let options = args
            .resolve(&[])
            .expect("preset should resolve")
            .expect("selected preset should produce a gate");
        assert!(options.keep_going);
        assert_eq!(options.cache, CacheMode::Bypass);
        assert_eq!(options.timeout, None);
    }

    #[test]
    fn gate_timeout_is_forwarded_in_whole_seconds() {
        let args = parse(["test", "--gate-from", "cargo-test", "--gate-timeout", "90"]);
        let options = args
            .resolve(&[])
            .expect("preset should resolve")
            .expect("selected preset should produce a gate");
        assert_eq!(options.timeout, Some(Duration::from_secs(90)));
    }

    #[test]
    fn gate_timeout_must_be_a_positive_whole_number() {
        for value in ["0", "-1", "1.5", "soon"] {
            let error = TestCli::try_parse_from([
                "test",
                "--gate-from",
                "cargo-test",
                "--gate-timeout",
                value,
            ])
            .expect_err("an invalid timeout must fail");
            assert!(
                matches!(
                    error.kind(),
                    ErrorKind::ValueValidation
                        | ErrorKind::InvalidValue
                        | ErrorKind::UnknownArgument
                ),
                "{value}: {:?}",
                error.kind()
            );
        }
    }

    #[test]
    fn gate_sources_are_mutually_exclusive() {
        let error = TestCli::try_parse_from([
            "test",
            "--gate",
            "cargo check",
            "--gate-from",
            "cargo-check",
        ])
        .expect_err("two gate sources must fail");
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn modifiers_require_a_gate_source() {
        for flag in [
            &["--keep-going"][..],
            &["--no-gate-cache"],
            &["--gate-timeout", "5"],
        ] {
            let error =
                TestCli::try_parse_from(std::iter::once("test").chain(flag.iter().copied()))
                    .expect_err("a modifier without a source must fail");
            assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        }
    }

    #[test]
    fn malformed_shell_words_are_rejected() {
        let args = parse(["test", "--gate", "printf 'unterminated"]);
        let error = args.resolve(&[]).expect_err("unterminated quote must fail");
        assert!(error.contains("cannot read --gate command"));
    }

    #[test]
    fn nul_bytes_in_policy_arguments_are_rejected() {
        let args = parse(["test", "--gate"]);
        let error = args
            .resolve(&["printf".to_owned(), "bad\0argument".to_owned()])
            .expect_err("NUL bytes cannot reach a subprocess");
        assert_eq!(error, "check command contains a NUL byte");
    }
}
