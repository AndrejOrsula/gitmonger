# Automation guide

Use this guide to split a committed change or automate gitmonger through its
JSON interface. Start from the source repository root. Keep plans and run
evidence outside the worktree. The TOML plan is the reviewable source of truth;
JSON automation is optional.

<a name="1--json-output"></a>

<a name="1--the-json-envelope"></a>

## 1 — JSON output

With `--format json`, stdout contains one `gitmonger.result.v1` envelope and
diagnostics go to stderr. Clap help and version output remain plain text. A
result has `schema`, `command`, `ok`, `findings` and `summary`; `plan` also has
a `plan` payload. Finding `code` is stable; `message` is for people and may
change. Preserve the exit status, stdout and stderr together. `path` and
`unit` may be null or absent.

For automation, require the schema and command to match the request, then
require all of the following:

| Command | Accepted result |
| --- | --- |
| `plan` | Exit 0 with `ok: true`, or exit 2 with `ok: false` for a repairable draft; require a `plan` object and extract only `.plan` to the `.json` plan file. |
| `check`, `explain` | Exit 0 and `ok: true`. |
| `apply` preview | Exit 0, `ok: true`, `applied: false`, `unsigned_preview: true`, `gate: null`. |
| `apply --apply` | Exit 0, `ok: true`, `applied: true`, `unsigned_preview: false`. |
| `verify` | Exit 0, `ok: true`, `matches: true`. |
| `undo --apply` | Exit 0, `ok: true`, `applied: true`; `to` is the restored commit. |

`ok` does not replace the exit status. Reject malformed JSON, a wrong schema
or command, missing required fields, and every other nonzero result. Apply
must also meet the tree and requested-gate conditions in §3.

<a name="2--exit-codes"></a>

## 2 — Exit codes

Exit codes classify gitmonger, not the payload.

| Code | Meaning |
| --- | --- |
| 0 | Success |
| 1 | Usage error, including unreadable or unparseable plan |
| 2 | Plan invalid; `check` found errors |
| 3 | A requested gate failed |
| 4 | Verification failed: tree, signature or descendant check |
| 5 | Repository state unsuitable |

Parseable but schema-invalid plans exit 2. Malformed or unsupported hc source
JSON also exits 2. Findings map to codes by class: `repo.*` to 5, other
`check` errors to 2, `gate.*` to 3 (or 5 for base and target), and `verify.*`
to 4. Warnings alone exit 0. See [commands](commands.md) for command details
and findings.
