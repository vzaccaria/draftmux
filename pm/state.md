# Draftmux — State

Updated: 2026-12-01

## Roadmap

Active (children + detail in bd; run `bd show <id>`):

1. `dmx-eru` — Draftmux 1.0.0-rc.1 (omp as third agent backend). Detail:
   `/pm release view`. Ready first: `.1` fork identity, `.2` storage, `.3`
   shell-env, `.5` protocol, `.11` profiles, `.13` extension shim, `.15` skill.

Parked: upstream sync strategy · 1.0.0 final (declared in releases.json,
epic created after rc).

## Handoff

Written: 2026-12-01 · agent

Done: pm/bd bootstrap; release policy (tags `vz-v*`, rc→final, local gates,
local install only); omp compatibility verified (RPC, fork, selection,
models/profiles, extension) — findings in each `dmx-eru.*` description.
State: debug build OK (`cargo build -p draftmux`, 43 min cold); no code
changes yet. Next: 1) `dmx-eru.1` fork identity (bundle id, update URLs,
release.yml `v*` matches `vz-v*`!) 2) `.2`+`.5` foundations 3) `.13` shim.
Gotchas: no workspace-wide cargo; `just` not installed (`brew install just`);
hooks not installed; bd upgraded to 1.3.4 and schema migrated here (this
clone is the migrator). Blockers: none.
