# hc v0.12.2 runtime log fixtures

Captured on Linux x86_64 on 2026-10-07 with `hc log base..target --json`
and its `--files-only` variant. The executable matched the
[v0.12.2 release checksum](https://github.com/deligoez/hc/releases/tag/v0.12.2).

| Item | Value |
| --- | --- |
| Source commit | `3be76e02e058ddccbf575748d686180ef0b9b015` |
| Archive SHA-256 | `7139ed761296365629b8ca5e15e2849a21461e62a3eb4722886579893ff45bd2` |
| Version | `hc version 0.12.2` |
| Recorded target prefix | `aa6986b7ba60` |

Tests recreate two replacements in `ordinary.txt`, CRLF and a missing final
newline in `line-endings.txt`, and a new `added.txt`. They substitute the
local target ID for the recorded prefix. Preserve both JSON captures byte
for byte. Hunk indices, spans, fingerprints, and files-only counts and empty
hunk arrays are compatibility evidence.
