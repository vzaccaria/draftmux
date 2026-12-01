# Draftmux — State

Updated: 2026-12-01

## Roadmap

Active (children + detail in bd; run `bd show <id>`):

1. `dmx-eru` — Draftmux 1.0.0-rc.1 (omp as third agent backend). Detail:
   `/pm release view`. Open: `.16` gate (user evaluation pending).

Parked: `dmx-qwl` upstream sync procedure · 1.0.0 final (declared in
releases.json, epic created after rc).

## Handoff

Written: 2026-12-01 · agent

Done: all rc.1 children `dmx-eru.1`–`.15` closed (fork identity, omp
storage/launch/protocol/fork/selection, source recognition, claude-convert,
profiles, settings/trust, thinking auto, three-way UI, extension shim,
skill/docs). State: scoped tests green, clippy on touched crates clean, omp
smoke green; pre-gate evidence in `dmx-eru.16` notes. Next: 1) user checks
the GUI (list in OmpUI report: agent switch menu, omp footer/auto thinking,
Settings omp group/profiles/"What omp reads here") 2) fix pi login and run
pi smokes 3) gate: `just clippy`, app build + sha256, rename CHANGELOG
`## Unreleased` → `## vz-v1.0.0-rc.1 (date)`, bump Cargo version, tag.
Gotchas: shell-env `missing_shell_falls_back` fails on this Mac (pi in
/opt/homebrew; pre-existing); `just` not installed; hooks not installed.
Blockers: none.
