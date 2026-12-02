# Draftmux (vzaccaria fork) — Release policy

## Lines and numbering
- Only `main` releases. Semver; fork numbering is independent of upstream
  (`raine/draftmux` keeps `v0.x` tags). Tags use prefix `vz-v` to avoid
  collisions with upstream tags fetched from `upstream`.
- Major: break in drafts/metadata on disk or CLI; minor: features; patch: fixes.
- `crates/draftmux/Cargo.toml` `version` matches the tag without prefix.

## Stages
| Stage | Guarantees | May still change | Gate before tagging |
| --- | --- | --- | --- |
| rc (`X.Y.Z-rc.N`) | feature-complete for the epic, builds, gates green | fixes, wording | rc gate |
| final (`X.Y.Z`) | rc used daily without blockers | nothing | final gate |

## Gates
All run locally on the user's Mac (macOS only; Linux/Windows out of scope).
- rc gate (blocking):
  1. Scoped tests of every crate touched since the last tag:
     `cargo test -j 2 -p <crate> [--lib | --test <name>]` (never workspace-wide).
  2. `just clippy` (zero warnings).
  3. Real-agent smoke on omp only: chat and fork
     (`cargo test -j 2 -p draftmux-pi-rpc --test smoke omp_ -- --ignored`),
     plus one selection call on an omp draft in the dev app. pi and Claude
     Code smokes and prompt cache checks are not part of the gate.
- final gate: rc gate on the final commit, plus no open bug beads labelled
  for the release.
- Reported only: `just check-fast-readonly` findings already fixed by hooks.

## Evidence
Gate bead notes record: commit sha, commands run with pass/fail counts,
smoke outcome (omp, model used), `shasum -a 256` of the built
`Draftmux.app/Contents/MacOS/draftmux`.

## Artifacts at the tag
- `CHANGELOG.md` section `## vz-vX.Y.Z (YYYY-MM-DD)` dated in the release
  commit.
- Release build installed locally via `scripts/install` (ad-hoc signed); no
  GitHub release, no notarization. CI release workflow must not run for
  `vz-v*` tags.

## History conventions
- Commit messages: imperative, no bead IDs (at most a `Refs:` trailer).
- Tag notes: annotated; changelog section + gate result + "evidence in gate
  bead notes".
- Changelog entries in upstream style (`New:` / `Fix:`), user terms only.
