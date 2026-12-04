# Draftmux — State

Updated: 2026-12-02

## Roadmap

Active (children + detail in bd; run `bd show <id>`):

1. `dmx-5ym` — Draftmux 1.0.0-rc.2: `dmx-5ym.2` invio dal draft
   (`--on-send`), then `dmx-qwl` merge of upstream/main, then gate
   `dmx-5ym.1`. Detail: `/pm release view`.

Parked: 1.0.0 final (declared in releases.json; gate = rc gate + no open
bug beads).

## Handoff

Written: 2026-12-02 · agent

Done: `vz-v1.0.0-rc.1` tagged on fb18d77 (local, not pushed); installed in
/Applications (it.vzaccaria.Draftmux, ~/.local/bin/draftmux link); skill
installed for Claude Code/omp/pi. Gate evidence in `dmx-eru.16` notes. Gate
now omp-only for real-agent checks (policy changed 2026-12-02). State: build
and scoped tests green. Next: 1) use rc daily, file bugs as beads labelled
`release:1.0.0` 2) `/pm release plan 1.0.0` when ready 3) push tag/branch
via `/pm sync` when the user asks. Gotchas: pi compaction smoke fails on
v0.8.0 too (pi behaviour); shell-env `missing_shell_falls_back` fails on
this Mac; `just`/`checkle` not installed (run checkle.toml command directly);
prerelease versions bundle as MAJOR.MINOR.PATCH in Info.plist.
Blockers: none.
