//! Command-line argument types.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::gate::GateArgs;

/// Command output format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// Human-readable output.
    #[default]
    Human,
    /// JSON output.
    Json,
}

/// How to group changes in a plan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum Strategy {
    /// Group paths by directory.
    #[default]
    Dir,
    /// Group paths by dependencies.
    Dep,
    /// Group files using Git history.
    Churn,
}

/// Where to open reviews.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ForgeProvider {
    /// Print GitHub `gh pr create` commands.
    Github,
    /// Print GitLab `glab mr create` commands.
    Gitlab,
}

/// Trailer added to applied commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Trailer {
    /// Add a `Split-from` trailer with the source target.
    SplitFrom,
}

/// The commands implemented by the CLI.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Create a plan (TOML by default).
    Plan {
        /// Commit or range to plan (default HEAD).
        #[arg(value_name = "COMMIT|RANGE")]
        commit: Option<String>,
        /// Planning strategy.
        #[arg(long, value_enum, default_value_t = Strategy::Dir)]
        strategy: Strategy,
    },
    /// Check a plan against the repository.
    Check {
        /// Plan file to read.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
    },
    /// Preview a split. `--apply` writes commits and moves the branch.
    Apply {
        /// Plan file to apply.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
        /// Choose the check command from the plan or command line.
        #[command(flatten)]
        gate: GateArgs,
        /// Write commits and move the current branch.
        #[arg(long)]
        apply: bool,
        /// Allow changes to a target already pushed to a remote.
        #[arg(long)]
        published: bool,
        /// Require valid signatures on new commits.
        #[arg(long)]
        require_good_signature: bool,
        /// Add a `Split-from` trailer with the source target.
        #[arg(long, value_enum)]
        trailer: Option<Trailer>,
    },
    /// Check that a history range matches a target commit's files.
    Verify {
        /// History range.
        #[arg(value_name = "RANGE")]
        range: String,
        /// Choose a check command on the command line.
        #[command(flatten)]
        gate: GateArgs,
        /// Target commit whose files the range must match.
        #[arg(long, required = true, value_name = "COMMIT")]
        against: String,
        /// Require valid signatures on every commit.
        #[arg(long)]
        require_good_signature: bool,
        /// Allow unsigned commits and report warnings.
        #[arg(long, conflicts_with = "require_good_signature")]
        allow_unsigned: bool,
    },
    /// Preview undo. `--apply` restores the backup.
    Undo {
        /// Restore the backup and move the branch.
        #[arg(long)]
        apply: bool,
    },
    /// Import a rebase todo file as a read-only plan.
    ImportTodo {
        /// Todo-list file to import.
        #[arg(value_name = "TODO")]
        todo: PathBuf,
        /// Linear source range.
        #[arg(long, required = true, value_name = "RANGE")]
        range: String,
    },
    /// Import an hc rewrite entry using matching log output.
    ImportHc {
        /// hc rewrite JSON file.
        #[arg(value_name = "REWRITE")]
        rewrite: PathBuf,
        /// Matching output from `hc log --json`.
        #[arg(long, required = true, value_name = "PATH")]
        evidence: PathBuf,
    },
    /// Print branch, push and review commands.
    Forge {
        /// Linear source range.
        #[arg(value_name = "RANGE")]
        range: String,
        /// Review provider.
        #[arg(long, value_enum, default_value_t = ForgeProvider::Github)]
        provider: ForgeProvider,
        /// Remote for `git push`.
        #[arg(long, default_value = "origin")]
        remote: String,
        /// Base branch for the first review.
        #[arg(long, required = true, value_name = "BRANCH")]
        base: String,
        /// Prefix for generated branch names.
        #[arg(long, default_value = "gitmonger")]
        branch_prefix: String,
        /// Cherry-pick each unit onto the base for its own review.
        #[arg(long)]
        independent: bool,
    },
    /// Write shell completions to stdout.
    Completions {
        /// Shell to complete commands for.
        shell: String,
    },
    /// Write the root manual page to stdout.
    Man,
    /// Resolve a Jujutsu change ID to its Git commit.
    ResolveJj {
        /// Change ID or unique prefix.
        #[arg(value_name = "CHANGE")]
        change: String,
        /// Jujutsu executable.
        #[arg(long, default_value = "jj", value_name = "PATH")]
        jj_command: PathBuf,
    },
    /// Plan a Jujutsu change by directory.
    PlanJj {
        /// Change ID or unique prefix.
        #[arg(value_name = "CHANGE")]
        change: String,
        /// Jujutsu executable.
        #[arg(long, default_value = "jj", value_name = "PATH")]
        jj_command: PathBuf,
    },
    /// Print a Jujutsu split script for a checked plan.
    ExportJj {
        /// Plan file to export.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
        /// Path to the Jujutsu executable.
        #[arg(long, default_value = "jj", value_name = "PATH")]
        jj_command: PathBuf,
    },
    /// List hunks in changed text files the tool can read.
    Hunks {
        /// Commit or range.
        #[arg(value_name = "COMMIT|RANGE")]
        commit: String,
    },
    /// Show the order required by a plan's dependencies.
    Order {
        /// Plan file.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
    },
    /// Show diff stats for each plan unit.
    Explain {
        /// Plan file.
        #[arg(value_name = "PLAN")]
        plan: PathBuf,
    },
    /// Inspect the lock. `--apply` removes an abandoned lock.
    Unlock {
        /// Remove only if the lock owner is known to have exited.
        #[arg(long)]
        apply: bool,
    },
    /// List backup and run refs. `--prune` previews removal.
    Backups {
        /// Preview pruning old refs.
        #[arg(long)]
        prune: bool,
        /// Newest slots and backup/run pairs to keep per branch.
        #[arg(long, default_value_t = 3)]
        keep: usize,
        /// Remove selected refs (requires `--prune`).
        #[arg(long, requires = "prune")]
        apply: bool,
    },
}

/// Parsed command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "gitmonger",
    version,
    about = "Split commits for review. New plans use one-line subjects up to 50 characters, your Git signing key and Signed-off-by (git commit -S -s). Override in [policy]."
)]
pub struct Cli {
    /// Output format.
    #[arg(long, global = true, value_enum, default_value = "human")]
    pub format: Format,
    /// Explain a finding or error code without opening a repository.
    #[arg(long, global = true, value_name = "CODE")]
    pub explain: Option<String>,
    /// Command.
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[cfg(test)]
mod help_tests {
    use clap::CommandFactory;

    use super::Cli;

    #[test]
    fn normal_help_explains_native_plan_policy_defaults() {
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("Git signing key"));
        assert!(help.contains("Signed-off-by"));
        assert!(help.contains("git commit -S -s"));
        assert!(help.contains("one-line subjects up to 50 characters"));
        assert!(help.contains("[policy]"));
    }
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command, Format, Strategy, Trailer};
    use crate::gate::{GateArgs, GatePreset};
    use clap::{CommandFactory, Parser};

    #[test]
    fn root_help_prioritizes_everyday_commands() {
        let help = Cli::command().render_help().to_string();
        let (_, commands) = help.split_once("Commands:\n").expect("command section");
        let listed = commands
            .lines()
            .take(5)
            .filter_map(|line| line.split_whitespace().next())
            .collect::<Vec<_>>();
        assert_eq!(listed, ["plan", "check", "apply", "verify", "undo"]);
        assert!(help.contains("--format") && help.contains("--explain"));
    }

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
