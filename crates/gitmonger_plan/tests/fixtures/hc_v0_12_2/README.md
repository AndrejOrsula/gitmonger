<a name="hc-v0122-runtime-log-fixtures"></a>

# hc v0.12.2 log captures

Captured on Linux x86_64 on 2026-10-07 with `hc log base..target --json`
and `--files-only`. Its checksum matched the
[v0.12.2 release checksum](https://github.com/deligoez/hc/releases/tag/v0.12.2).

| Item | Value |
| --- | --- |
| Source commit | `3be76e02e058ddccbf575748d686180ef0b9b015` |
| Archive SHA-256 | `7139ed761296365629b8ca5e15e2849a21461e62a3eb4722886579893ff45bd2` |
| Version | `hc version 0.12.2` |
| Recorded target prefix | `aa6986b7ba60` |

The tests recreate two replacements in `ordinary.txt`, CRLF and a missing
final newline in `line-endings.txt`, and a new `added.txt`. They replace the
recorded target prefix with the local target ID. Keep the JSON captures
byte-for-byte unchanged: tests check hunk indices, spans, fingerprints,
files-only counts, and empty hunk arrays.
