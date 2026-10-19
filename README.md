# gitmonger

Turn one committed change into a small series of reviewable commits. Gitmonger
drafts an editable commit recipe called a plan, checks it, and previews the
result. A plan lists proposed commits, messages, and file assignments. Preview
does not run project tests or change branch history. Applying the reviewed
split with `--apply` changes branch history after gitmonger verifies that the
final tree matches the original.

## Install

In a checkout of gitmonger, run:

```console
cargo install --locked --path crates/gitmonger_cli
gitmonger --version
```

Add Cargo's `bin` directory to your `PATH` if the `gitmonger` command is not
found.

Run gitmonger from the repository you want to split. Installation and the
target repository are separate: the install command runs in the gitmonger
checkout; the steps below run in your target repository.

## Split one commit

Start at the target repository root, on a clean branch. The commit to
split must be the latest commit (`HEAD`) and must have one parent; this path
does not cover merge commits.

1. Check the repository: `git status --short` should print nothing, and
   `git branch --show-current` should print the branch name.

2. The examples use `../split.toml`, outside the repository. If you choose a
   different fresh filename, replace `../split.toml` in each command below.
   The `>` in the draft command overwrites an existing file at that path.

3. Draft and edit the plan:

   ```console
   gitmonger plan --strategy dep > ../split.toml
   ```

   Review the proposed commit messages and file assignments.

4. Check the plan: `gitmonger check ../split.toml`. Continue only if the output
   says `check: ok`. If it does not, stop and fix the findings.

5. Preview the split with `gitmonger apply ../split.toml`. Read the proposed
   commits and findings; preview does not run gates or modify the repository.
   When the preview is right, follow
   [Apply the reviewed split](docs/commands.md#apply-the-reviewed-split).

For help with the first preview, see
[Preview your first split](docs/commands.md#preview-your-first-split). If a
check or preview reports a finding, see
[Findings and recovery](docs/commands.md#2--findings).

## Documentation

| If you want to… | Read… |
| --- | --- |
| Split one commit by hand | [User guide and command reference](docs/commands.md#preview-your-first-split) |
| Automate planning and series checks | [Automation guide](docs/automation.md#1--json-output) |
| Integrate JSON output | [Automation guide](docs/automation.md#1--json-output) |
| See what changed and how versions are numbered | [Changelog](CHANGELOG.md) |

## License

MIT or Apache-2.0, at your option.
