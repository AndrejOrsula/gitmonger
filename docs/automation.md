# Automation guide

Keep plans and run records outside the target worktree.

<a name="1--json-output"></a>

<a name="1--the-json-envelope"></a>

## 1 — JSON output

`--format json` writes one `gitmonger.result.v1` object to stdout. Keep stderr and the process status separately. Help and version output are plain text.

Check `schema`, `command`, `ok`, `findings` and `summary`. Branch on finding `code`. Messages can change. `path` and `unit` may be null or absent.

| Command | Accept |
| --- | --- |
| `plan`, `plan-jj`, `import-todo`, `import-hc` | Exit 0 with `ok: true` includes a plan. Exit 2 with `ok: false` can include a draft to repair. [Save the plan if present](#save-a-json-plan). |
| `check`, `explain` | Exit 0 and `ok: true`. |
| `apply` preview | Exit 0, `ok: true`, `applied: false`, `unsigned_preview: true`, `gate: null`. |
| `apply --apply` | Exit 0, `ok: true`, `applied: true`, `unsigned_preview: false`. Check trees and gates below. |
| `verify` | Exit 0, `ok: true`, `matches: true`. |
| `undo --apply` | Exit 0, `ok: true`, `applied: true`, and `to` equal to the intended commit. |

Reject malformed envelopes and unexpected status/result pairs.

<a name="2--exit-codes"></a>

## 2 — Exit codes

| Exit | Meaning |
| --- | --- |
| 0 | Success, possibly with warnings |
| 1 | Usage error or unreadable input |
| 2 | Invalid plan or malformed/unsupported input |
| 3 | Requested gate failed |
| 4 | Tree, signature or descendant verification failed |
| 5 | Unsuitable repository state, including a failed base or target gate |
| 129, 130, 143 | Interrupted by SIGHUP, SIGINT or SIGTERM |

## Save a JSON plan

Keep stdout, stderr and the exit code in a fresh directory. Save `split.json` only when the response contains a plan.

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
    and run.returncode in (0, 2)
    and result.get("ok") is (run.returncode == 0)
):
    print(f"Rejected plan result. See {out}", file=sys.stderr)
    raise SystemExit(run.returncode or 1)
for finding in result["findings"]:
    print(finding, file=sys.stderr)
if not isinstance(result.get("plan"), dict):
    print(f"Missing plan. See {out}", file=sys.stderr)
    raise SystemExit(run.returncode or 1)
output = out / "split.json"
output.write_text(json.dumps(result["plan"], indent=2) + "\n", encoding="utf-8")
print(output)
PY
```
