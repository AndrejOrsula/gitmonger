//! Command-line argument types.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::gate::GateArgs;

/// The output format selected for a command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// Human-readable text.
    #[default]
    Human,
    /// One JSON result envelope.
    Json,
}

/// The planner available in the command surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum Strategy {
    /// Group paths by directory.
    #[default]
    Dir,
    /// Group paths by extracted dependencies.
    Dep,
    /// Group paths by commit churn evidence.
    Churn,
}

/// Review provider used by the forge command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ForgeProvider {
    /// Print GitHub `gh pr create` commands.
    Github,
    /// Print GitLab `glab mr create` commands.
    Gitlab,
}

/// The optional trailer policy for applied commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Trailer {
    /// Add a `Split-from` trailer with the source target.
    SplitFrom,
}

/// The commands implemented by the CLI.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Draft a split plan on stdout (TOML by default).
    Plan {
        /// Commit or range (default: HEAD).
        #[arg(value_name = "COMMIT|RANGE")]
        commit: Option<String>,
        /// Planner to use.
        #[arg(long, value_enum, default_value_t = Strategy::Dir)]
        strategy: Strategy,
    },
    /// Import a bounded interactive-rebase todo file as a read-only plan.
    ImportTodo {
        /// Todo-list file to import.
        #[arg(value_name = "TODO")]
        todo: PathBuf,
        /// Linear source range.
        #[arg(long, required = true, value_name = "RANGE")]
        range: String,
    },
    /// Import one hc rewrite entry with matching log evidence.
    ImportHc {
        /// hc rewrite JSON file.
        #[arg(value_name = "REWRITE")]
        rewrite: PathBuf,
        /// Matching `hc log --json` evidence file.
        #[arg(long, required = true, value_name = "PATH")]
        evidence: PathBuf,
    },
    /// Print branch, push and review-request commands.
    Forge {
        /// Linear source range.
        #[arg(value_name = "RANGE")]
        range: String,
        /// Review provider.
        #[arg(long, value_enum, default_value_t = ForgeProvider::Github)]
        provider: ForgeProvider,
        /// Remote for each `git push` command.
        #[arg(long, default_value = "origin")]
        remote: String,
        /// Base branch for the first review request.
        #[arg(long, required = true, value_name = "BRANCH")]
        base: String,
        /// Generated branch prefix.
        #[arg(long, default_value = "gitmonger")]
        branch_prefix: String,
        /// Cherry-pick each unit onto the base for a separate request.
        #[arg(long)]
        independent: bool,
    },
    /// Write shell completions to stdout.
    Completions {
        /// Shell supported by clap-complete.
        shell: String,
    },
    /// Write the root manual page to stdout.
    Man,
    /// Resolve a Jujutsu change ID to a Git commit ID.
    ResolveJj {
        /// Change ID or unambiguous prefix.
        #[arg(value_name = "CHANGE")]
        change: String,
        /// Jujutsu executable.
        #[arg(long, default_value = "jj", value_name = "PATH")]
        jj_command: PathBuf,
    },
    /// Plan a Jujutsu change with the directory planner.
    PlanJj {
        /// Change ID or unambiguous prefix.
        #[arg(value_name = "CHANGE")]
        change: String,
        /// Jujutsu executable.
        #[arg(long, default_value = "jj", value_name = "PATH")]
        jj_command: PathBuf,
    },
    /// Print-only Jujutsu split script for a checked plan.
    ExportJj {
        /// Plan file to export.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
        /// Jujutsu executable.
        #[arg(long, default_value = "jj", value_name = "PATH")]
        jj_command: PathBuf,
    },
    /// List bounded hunks in eligible text files changed by a commit or range.
    Hunks {
        /// Commit or range to inspect.
        #[arg(value_name = "COMMIT|RANGE")]
        commit: String,
    },
    /// Show dependency order for a plan.
    Order {
        /// Plan file.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
    },
    /// Check a plan against the repository.
    Check {
        /// Plan file to read.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
    },
    /// Show per-unit diff statistics for a plan.
    Explain {
        /// Plan file.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
    },
    /// Preview a split. With `--apply`, write commits and move the branch.
    Apply {
        /// Plan file.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
        /// Select and configure the gate.
        #[command(flatten)]
        gate: GateArgs,
        /// Write commits and move the current branch.
        #[arg(long)]
        apply: bool,
        /// Allow applying a published target.
        #[arg(long)]
        published: bool,
        /// Require good signatures on created commits.
        #[arg(long)]
        require_good_signature: bool,
        /// Add a provenance trailer to created commits.
        #[arg(long, value_enum)]
        trailer: Option<Trailer>,
    },
    /// Verify that a history range reproduces a target.
    Verify {
        /// History range.
        #[arg(value_name = "RANGE")]
        range: String,
        /// Select and configure the gate.
        #[command(flatten)]
        gate: GateArgs,
        /// Commit whose tree the range must reproduce.
        #[arg(long, required = true, value_name = "COMMIT")]
        against: String,
        /// Require good signatures on all commits.
        #[arg(long)]
        require_good_signature: bool,
        /// Allow unsigned commits and report warnings.
        #[arg(long, conflicts_with = "require_good_signature")]
        allow_unsigned: bool,
    },
    /// Preview restoring the newest backup; `--apply` restores it.
    Undo {
        /// Restore the backup and move the current branch.
        #[arg(long)]
        apply: bool,
    },
    /// Inspect the operation lock. Use `--apply` to remove an abandoned lock.
    Unlock {
        /// Remove the lock only when its owner provably exited.
        #[arg(long)]
        apply: bool,
    },
    /// List backup and run refs or preview pruning with `--prune`.
    Backups {
        /// Preview pruning old backup and run refs.
        #[arg(long)]
        prune: bool,
        /// Newest slots and completed backup/run pairs to keep per branch.
        #[arg(long, default_value_t = 3)]
        keep: usize,
        /// Remove selected refs.
        #[arg(long, requires = "prune")]
        apply: bool,
    },
}

/// Parsed command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(name = "gitmonger", version, about = "Split commits for review")]
pub struct Cli {
    /// Output format: human text or JSON.
    #[arg(long, global = true, value_enum, default_value = "human")]
    pub format: Format,
    /// Explain a stable finding or error code without opening a repository.
    #[arg(long, global = true, value_name = "CODE")]
    pub explain: Option<String>,
    /// Command to run.
    #[command(subcommand)]
    pub command: Option<Command>,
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
            Some(Command::Plan {
                commit: None,
                strategy: Strategy::Dir,
            })
        );
    }

    #[test]
    fn parses_hunks_target() {
        let cli = Cli::parse_from(["gitmonger", "hunks", "HEAD"]);
        assert_eq!(
            cli.command,
            Some(Command::Hunks {
                commit: "HEAD".into(),
            })
        );
    }

    #[test]
    fn import_hc_requires_matching_log_evidence() {
        let cli = Cli::parse_from([
            "gitmonger",
            "import-hc",
            "rewrite.json",
            "--evidence",
            "log.json",
        ]);
        assert_eq!(
            cli.command,
            Some(Command::ImportHc {
                rewrite: "rewrite.json".into(),
                evidence: "log.json".into(),
            })
        );

        let error = Cli::try_parse_from(["gitmonger", "import-hc", "rewrite.json"])
            .expect_err("import-hc requires --evidence");
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn parses_global_json_after_a_subcommand() {
        let cli = Cli::parse_from(["gitmonger", "check", "plan.toml", "--format", "json"]);
        assert_eq!(cli.format, Format::Json);
        assert_eq!(
            cli.command,
            Some(Command::Check {
                plan: "plan.toml".into(),
            })
        );
    }

    #[test]
    fn parses_code_explanation_without_a_subcommand() {
        let cli = Cli::parse_from(["gitmonger", "--explain", "coverage.missing"]);
        assert_eq!(cli.explain.as_deref(), Some("coverage.missing"));
        assert!(cli.command.is_none());
    }

    #[test]
    fn apply_defaults_to_a_dry_run() {
        let cli = Cli::parse_from(["gitmonger", "apply", "plan.toml"]);
        assert_eq!(
            cli.command,
            Some(Command::Apply {
                plan: "plan.toml".into(),
                gate: GateArgs::default(),
                apply: false,
                published: false,
                require_good_signature: false,
                trailer: None,
            })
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
            Some(Command::Apply {
                plan: "plan.toml".into(),
                gate: GateArgs {
                    gate: None,
                    gate_from: Some(GatePreset::CargoCheck),
                    keep_going: false,
                    no_gate_cache: false,
                    gate_timeout: None,
                },
                apply: true,
                published: true,
                require_good_signature: true,
                trailer: Some(Trailer::SplitFrom),
            })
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
            Some(Command::Verify {
                range: "base..head".into(),
                gate: GateArgs {
                    gate: None,
                    gate_from: Some(GatePreset::CargoTest),
                    keep_going: false,
                    no_gate_cache: false,
                    gate_timeout: None,
                },
                against: "head".into(),
                require_good_signature: false,
                allow_unsigned: false,
            })
        );
    }

    #[test]
    fn verify_requires_against() {
        let error = Cli::try_parse_from(["gitmonger", "verify", "base..head"])
            .expect_err("verify requires --against");
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn verify_unsigned_mode_conflicts_with_strict_signatures() {
        let error = Cli::try_parse_from([
            "gitmonger",
            "verify",
            "base..head",
            "--against",
            "head",
            "--allow-unsigned",
            "--require-good-signature",
        ])
        .expect_err("signature policies conflict");
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn unlock_defaults_to_a_dry_run() {
        let cli = Cli::parse_from(["gitmonger", "unlock"]);
        assert_eq!(cli.command, Some(Command::Unlock { apply: false }));
        let cli = Cli::parse_from(["gitmonger", "unlock", "--apply"]);
        assert_eq!(cli.command, Some(Command::Unlock { apply: true }));
    }

    #[test]
    fn undo_defaults_to_a_dry_run() {
        let cli = Cli::parse_from(["gitmonger", "undo"]);
        assert_eq!(cli.command, Some(Command::Undo { apply: false }));

        let cli = Cli::parse_from(["gitmonger", "undo", "--apply"]);
        assert_eq!(cli.command, Some(Command::Undo { apply: true }));
    }

    #[test]
    fn backups_default_to_listing_and_keep_three_slots() {
        let cli = Cli::parse_from(["gitmonger", "backups"]);
        assert_eq!(
            cli.command,
            Some(Command::Backups {
                prune: false,
                keep: 3,
                apply: false,
            })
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
            Some(Command::Backups {
                prune: true,
                keep: 0,
                apply: false,
            })
        );
    }
}
