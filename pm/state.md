# Draftmux — State

Updated: 2026-12-01

## Roadmap

Active: none yet (create epics in bd; run `bd ready`).

Parked: fork release policy (`/pm release define-policy`) · upstream sync
strategy.

## Handoff

Written: 2026-12-01 · agent

Done: bootstrapped `pm/` (bare) and `bd` (prefix `dmx`, Dolt remote
`origin`). Previously installed Draftmux.app removed from the machine.
State: clean clone of upstream v0.8.0 plus PM files; nothing built.
Next: 1) `just install-hooks` (needs `git-format-staged`) 2) define first
epic in bd 3) decide fork release policy before any tag. Gotchas: macOS only;
no workspace-wide cargo runs; no `v*` tags. Blockers: none.
