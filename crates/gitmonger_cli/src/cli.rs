//! Command-line argument types.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::gate::GateArgs;

/// The output format selected for a command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// Human-readable output.
    #[default]
    Human,
    /// One JSON result envelope.
    Json,
}

/// The planner available in the P1 command surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum Strategy {
    /// Group changed paths by directory.
    #[default]
    Dir,
}

/// The optional trailer policy for applied commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Trailer {
    /// Add a `Split-from` trailer naming the source target.
    SplitFrom,
}

/// The commands implemented by the CLI.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Propose a read-only plan for a commit.
    Plan {
        /// Commit to plan, or the current branch head when omitted.
        #[arg(value_name = "COMMIT")]
        commit: Option<String>,
        /// Planning strategy.
        #[arg(long, value_enum, default_value_t = Strategy::Dir)]
        strategy: Strategy,
    },
    /// List bounded spine-file hunks for a commit.
    Hunks {
        /// Commit whose changed paths should be catalogued.
        #[arg(value_name = "COMMIT")]
        commit: String,
    },
    /// Check a plan against the repository.
    Check {
        /// Plan file to read.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
    },
    /// Explain a plan with per-unit diff statistics.
    Explain {
        /// Plan file to explain.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
    },
    /// Apply a plan. This is a dry run unless `--apply` is supplied.
    Apply {
        /// Plan file to apply.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
        /// Select and configure the gate command.
        #[command(flatten)]
        gate: GateArgs,
        /// Write the replayed commits and move the current branch.
        #[arg(long)]
        apply: bool,
        /// Permit applying a target that is published.
        #[arg(long)]
        published: bool,
        /// Require a good signature for every created commit.
        #[arg(long)]
        require_good_signature: bool,
        /// Add the selected provenance trailer to created commits.
        #[arg(long, value_enum)]
        trailer: Option<Trailer>,
    },
    /// Verify a history range against a target commit.
    Verify {
        /// History range to verify.
        #[arg(value_name = "RANGE")]
        range: String,
        /// Select and configure the gate command.
        #[command(flatten)]
        gate: GateArgs,
        /// Commit whose tree the range must reproduce.
        #[arg(long, required = true, value_name = "COMMIT")]
        against: String,
        /// Require a good signature for every commit in the range.
        #[arg(long)]
        require_good_signature: bool,
    },
    /// Restore the newest backup. This is a dry run unless `--apply` is supplied.
    Undo {
        /// Restore the selected backup and move the current branch.
        #[arg(long)]
        apply: bool,
    },
    /// List or prune backup and run refs. Pruning is a dry run unless `--apply` is supplied.
    Backups {
        /// Preview or remove old backup and run refs.
        #[arg(long)]
        prune: bool,
        /// Number of newest slots to keep per branch.
        #[arg(long, default_value_t = 3)]
        keep: usize,
        /// Remove the selected refs.
        #[arg(long, requires = "prune")]
        apply: bool,
    },
}

/// Parsed command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(name = "gitmonger", version, about = "Split one commit into many")]
pub struct Cli {
    /// Output format.
    #[arg(long, global = true, value_enum, default_value = "human")]
    pub format: Format,
    /// Requested operation.
    #[command(subcommand)]
    pub command: Command,
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command, Format, Strategy, Trailer};
    use crate::gate::{GateArgs, GatePreset};
    use clap::Parser;

    #[test]
    fn defaults_to_human_directory_planning() {
        let cli = Cli::parse_from(["gitmonger", "plan"]);
        assert_eq!(cli.format, Format::Human);
        assert_eq!(
            cli.command,
            Command::Plan {
                commit: None,
                strategy: Strategy::Dir,
            }
        );
    }

    #[test]
    fn parses_hunks_target() {
        let cli = Cli::parse_from(["gitmonger", "hunks", "HEAD"]);
        assert_eq!(
            cli.command,
            Command::Hunks {
                commit: "HEAD".into(),
            }
        );
    }

    #[test]
    fn parses_global_json_after_a_subcommand() {
        let cli = Cli::parse_from(["gitmonger", "check", "plan.toml", "--format", "json"]);
        assert_eq!(cli.format, Format::Json);
        assert_eq!(
            cli.command,
            Command::Check {
                plan: "plan.toml".into(),
            }
        );
    }

    #[test]
    fn clap_keeps_unwired_strategies_out_of_the_surface() {
        let error = Cli::try_parse_from(["gitmonger", "plan", "--strategy", "dep"])
            .expect_err("dep is a later phase");
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn apply_defaults_to_a_dry_run() {
        let cli = Cli::parse_from(["gitmonger", "apply", "plan.toml"]);
        assert_eq!(
            cli.command,
            Command::Apply {
                plan: "plan.toml".into(),
                gate: GateArgs::default(),
                apply: false,
                published: false,
                require_good_signature: false,
                trailer: None,
            }
        );
    }

    #[test]
    fn apply_accepts_write_and_policy_flags() {
        let cli = Cli::parse_from([
            "gitmonger",
            "apply",
            "plan.toml",
            "--apply",
            "--published",
            "--require-good-signature",
            "--trailer",
            "split-from",
            "--gate-from",
            "cargo-check",
        ]);
        assert_eq!(
            cli.command,
            Command::Apply {
                plan: "plan.toml".into(),
                gate: GateArgs {
                    gate: None,
                    gate_from: Some(GatePreset::CargoCheck),
                    keep_going: false,
                    no_gate_cache: false,
                },
                apply: true,
                published: true,
                require_good_signature: true,
                trailer: Some(Trailer::SplitFrom),
            }
        );
    }

    #[test]
    fn verify_accepts_gate_selection() {
        let cli = Cli::parse_from([
            "gitmonger",
            "verify",
            "base..head",
            "--against",
            "head",
            "--gate-from",
            "cargo-test",
        ]);
        assert_eq!(
            cli.command,
            Command::Verify {
                range: "base..head".into(),
                gate: GateArgs {
                    gate: None,
                    gate_from: Some(GatePreset::CargoTest),
                    keep_going: false,
                    no_gate_cache: false,
                },
                against: "head".into(),
                require_good_signature: false,
            }
        );
    }

    #[test]
    fn verify_requires_against() {
        let error = Cli::try_parse_from(["gitmonger", "verify", "base..head"])
            .expect_err("verify requires --against");
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn undo_defaults_to_a_dry_run() {
        let cli = Cli::parse_from(["gitmonger", "undo"]);
        assert_eq!(cli.command, Command::Undo { apply: false });

        let cli = Cli::parse_from(["gitmonger", "undo", "--apply"]);
        assert_eq!(cli.command, Command::Undo { apply: true });
    }

    #[test]
    fn backups_default_to_listing_and_keep_three_slots() {
        let cli = Cli::parse_from(["gitmonger", "backups"]);
        assert_eq!(
            cli.command,
            Command::Backups {
                prune: false,
                keep: 3,
                apply: false,
            }
        );
    }

    #[test]
    fn backups_require_prune_for_apply_and_allow_zero_keep() {
        let error = Cli::try_parse_from(["gitmonger", "backups", "--apply"])
            .expect_err("backups --apply requires --prune");
        assert_eq!(error.exit_code(), 2);

        let cli = Cli::parse_from(["gitmonger", "backups", "--prune", "--keep", "0"]);
        assert_eq!(
            cli.command,
            Command::Backups {
                prune: true,
                keep: 0,
                apply: false,
            }
        );
    }
}
