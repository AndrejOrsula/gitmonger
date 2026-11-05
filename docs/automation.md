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
result has `schema`, `command`, `ok`, `findings` and `summary`; `plan`,
`import-todo`, `import-hc` and `plan-jj` also return a `plan` payload when
they produce a draft. Finding `code` is stable; `message` is for people and may
change. Preserve the exit status, stdout and stderr together. `path` and
`unit` may be null or absent.

For automation, require the schema and command to match the request, then
require all of the following:

| Command | Accepted result |
| --- | --- |
| `plan`, `import-todo`, `import-hc`, `plan-jj` | Exit 0 with `ok: true`, or exit 2 with `ok: false` for a repairable draft; require a `plan` object and extract only `.plan` to the `.json` plan file. |
| `check`, `explain` | Exit 0 and `ok: true`. |
| `apply` preview | Exit 0, `ok: true`, `applied: false`, `unsigned_preview: true`, `gate: null`. |
| `apply --apply` | Exit 0, `ok: true`, `applied: true`, `unsigned_preview: false`. |
| `verify` | Exit 0, `ok: true`, `matches: true`. |
| `undo --apply` | Exit 0, `ok: true`, `applied: true`; `to` is the restored commit. |

`ok` does not replace the exit status. Reject malformed JSON, a wrong schema
or command, missing required fields, and every other nonzero result. Apply
must also meet the tree and requested-gate conditions in §3.

This Python example saves stdout, stderr and the original exit code in a fresh
directory outside the worktree. It accepts only a matching `plan` envelope
with exit 0 and `ok: true`, or exit 2 and `ok: false`; the latter is a
repairable draft. It extracts the plan payload into a `.json` plan file, which
`check` can read.

```console
python3 - <<'PY'
import json
import subprocess
import sys
import tempfile
from pathlib import Path

artifacts = Path(tempfile.mkdtemp(prefix="gitmonger-plan-", dir=".."))
result_path = artifacts / "result.json"
result = subprocess.run(
    ["gitmonger", "plan", "HEAD", "--strategy", "dep", "--format", "json"],
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    check=False,
)
result_path.write_bytes(result.stdout)
(artifacts / "stderr").write_bytes(result.stderr)
(artifacts / "exit").write_text(f"{result.returncode}\n", encoding="ascii")
sys.stderr.buffer.write(result.stderr)

try:
    envelope = json.loads(result.stdout)
except (UnicodeDecodeError, json.JSONDecodeError) as error:
    print(f"invalid JSON result; see {result_path}: {error}", file=sys.stderr)
    raise SystemExit(result.returncode or 1)

if not isinstance(envelope, dict):
    print(f"result envelope is not an object; see {result_path}", file=sys.stderr)
    raise SystemExit(result.returncode or 1)
if envelope.get("schema") != "gitmonger.result.v1" or envelope.get("command") != "plan":
    print(f"unexpected result schema or command; see {result_path}", file=sys.stderr)
    raise SystemExit(result.returncode or 1)
required_shapes = {"findings": list, "summary": dict, "plan": dict}
if any(not isinstance(envelope.get(key), shape) for key, shape in required_shapes.items()):
    print(f"missing or malformed required fields; see {result_path}", file=sys.stderr)
    raise SystemExit(result.returncode or 1)
accepted = (result.returncode == 0 and envelope.get("ok") is True) or (
    result.returncode == 2 and envelope.get("ok") is False
)
plan = envelope.get("plan")
if not accepted:
    print(f"rejected plan result; exit={result.returncode}; see {result_path}", file=sys.stderr)
    raise SystemExit(result.returncode or 1)

plan_path = artifacts / "split.json"
plan_path.write_text(
    json.dumps(plan, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
)
print(f"saved plan payload to {plan_path}")
PY
```

Review the saved plan and findings before editing or checking it. Keep the
result, stderr and exit code together when diagnosing a rejected result.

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
| 129, 130, 143 | Interrupted by `SIGHUP`, `SIGINT` or `SIGTERM` |

Parseable but schema-invalid plans exit 2. Malformed or unsupported hc source
JSON also exits 2. Findings map to codes by class: `repo.*` to 5, other
`check` errors to 2, `gate.*` to 3 (or 5 for base and target), and `verify.*`
to 4. Warnings alone exit 0. See [commands](commands.md) for command details
and findings.
