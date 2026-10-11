# hc v0.12.2 runtime log fixtures

These files preserve the actual stdout from `hc log base..target --json` and
`hc log base..target --files-only --json` using the hc v0.12.2 Linux x86_64
release, captured on 2026-10-07. The executable was verified against the
[v0.12.2 release checksum](https://github.com/deligoez/hc/releases/tag/v0.12.2):

- Source commit: `3be76e02e058ddccbf575748d686180ef0b9b015`
- Archive SHA-256: `7139ed761296365629b8ca5e15e2849a21461e62a3eb4722886579893ff45bd2`
- Runtime version: `hc version 0.12.2`
- Recorded target prefix: `aa6986b7ba60`

The temporary runtime repository had two separated replacements in
`ordinary.txt`, CRLF content and a missing final newline in `line-endings.txt`,
and a new `added.txt`. Acceptance tests recreate those endpoint bytes in a
disposable repository and replace the recorded commit prefix with that local
target ID; they do not claim the local commit ID came from hc.

The files-only output is the captured response, with empty hunk arrays and
per-file counts. Do not rewrite or normalize either JSON body: byte rendering,
indices, spans and fingerprints are compatibility evidence.
