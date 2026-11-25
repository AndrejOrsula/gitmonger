# Automation guide

Keep plans and run records outside the target worktree.

<a name="1--json-output"></a>

<a name="1--the-json-envelope"></a>

## 1 — JSON output

`--format json` writes one `gitmonger.result.v1` object to stdout. Keep stderr and the exit status separately. Help and version output are plain text.

Check `schema`, the requested `command`, boolean `ok`, the `findings` array and the `summary` object. Branch on finding `code`. Messages can change. `path` and `unit` may be null or absent.

| Command | Accept |
| --- | --- |
| `plan`, `plan-jj`, `import-todo`, `import-hc` | A `plan` object. Exit 0 with `ok: true` succeeds. Exit 2 with `ok: false` yields a draft to repair. [Save only the plan payload](#save-a-json-plan). |
| `check`, `explain` | Exit 0 and `ok: true`. |
| `apply` preview | Exit 0, `ok: true`, `applied: false`, `unsigned_preview: true`, `gate: null`. |
| `apply --apply` | Exit 0, `ok: true`, `applied: true`, `unsigned_preview: false`. Check trees and requested gates below. |
| `verify` | Exit 0, `ok: true`, `matches: true`. |
| `undo --apply` | Exit 0, `ok: true`, `applied: true`, and `to` equal to the intended commit. |

Reject missing fields, malformed envelopes and other exit/result combinations.

<a name="2--exit-codes"></a>

## 2 — Exit codes

| Exit | Meaning |
| --- | --- |
| 0 | Success, possibly with warnings |
| 1 | Usage error or unreadable/unparseable plan |
| 2 | Invalid plan or malformed/unsupported hc input |
| 3 | Requested gate failed |
| 4 | Tree, signature or descendant verification failed |
| 5 | Unsuitable repository state, including a failed base or target gate |
| 129, 130, 143 | Interrupted by SIGHUP, SIGINT or SIGTERM, respectively |

## Save a JSON plan

This example keeps raw output and extracts a successful or repairable draft to a fresh directory outside the worktree. Review its findings before applying.

```console
python3 - <<'PY'
import json
import subprocess
import sys
import tempfile
from pathlib import Path

out = Path(tempfile.mkdtemp(prefix="gitmonger-plan-", dir=".."))
run = subprocess.run(
    ["gitmonger", "plan", "HEAD", "--strategy", "dep", "--format", "json"],
    capture_output=True,
)
(out / "result.json").write_bytes(run.stdout)
(out / "stderr").write_bytes(run.stderr)
(out / "exit").write_text(f"{run.returncode}\n")
try:
    result = json.loads(run.stdout)
except ValueError:
    print(f"Invalid JSON. See {out}", file=sys.stderr)
    raise SystemExit(run.returncode or 1)
if not (
    isinstance(result, dict)
    and result.get("schema") == "gitmonger.result.v1"
    and result.get("command") == "plan"
    and isinstance(result.get("findings"), list)
    and isinstance(result.get("summary"), dict)
    and isinstance(result.get("plan"), dict)
    and ((run.returncode == 0 and result.get("ok") is True)
         or (run.returncode == 2 and result.get("ok") is False))
):
    print(f"Rejected plan result. See {out}", file=sys.stderr)
    raise SystemExit(run.returncode or 1)
plan = out / "split.json"
plan.write_text(json.dumps(result["plan"], indent=2) + "\n", encoding="utf-8")
print(plan)
PY
```
