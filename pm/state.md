# Draftmux — State

Updated: 2026-12-05

## Roadmap

Active: none.

Parked: 1.0.0 final (declared in releases.json; gate = rc gate + no open
bug beads).

## Handoff

Written: 2026-12-05 · agent

Done: `vz-v1.0.0-rc.2` tagged on a4528b9 (local, not pushed); installed in
/Applications. In it: Send / Keep as Draft / Cancel for `--on-send` drafts,
`open --no-session` (used by Letterbox), upstream v0.9.0 merged (procedure in
readme), `cargo fmt` once (pre-commit hook inactive while core.hooksPath is
`.beads/hooks`). Gate evidence in `dmx-5ym.1` notes. Mail flow: letterbox
0.16.0 and localmail 0.20.0 released; letterbox 0.17.0/0.18.0 and localmail
0.21.0 in progress in their repos. Next: 1) use rc daily, file bugs as beads
labelled `release:1.0.0` 2) push tags/branch via `/pm sync` when the user
asks (never upstream `v*` tags). Gotchas: `just`/`checkle` not installed (run
checkle.toml commands directly); prerelease versions bundle as
MAJOR.MINOR.PATCH in Info.plist; chat on a very large source session can fail
with "RPC response exceeded the transport limit" (pre-existing).
Blockers: none.
