# Draftmux (vzaccaria fork)

## Purpose

macOS editor for polishing text written by a coding agent (PR descriptions,
issues, messages) with a live destination preview and a forked agent chat.
Fork of `raine/draftmux` (`upstream`); this fork's `main` diverges on purpose
and carries `pm/`. Target: macOS only.

## Architecture

Cargo workspace, `crates/*`, default member `draftmux`:

- `draftmux` — app binary (gpui UI, sidebar, chat, selection actions, skill
  text in `src/skill.md`).
- `editor` — text editor component; `markup` — Markdown → GitHub/Slack/rich/
  plain rendering (fixture tests in `crates/markup/tests`).
- `agent`, `pi-rpc`, `claude-rpc`, `claude-convert`, `pi-profiles` — agent
  backends and session forking.
- `core`, `settings`, `storage`, `process`, `shell-env` — shared model,
  config, persistence, subprocess and environment helpers.

gpui is pinned to a Zed commit (see `Cargo.toml` for the bump procedure);
toolchain pinned in `rust-toolchain.toml`.

## Build & test

- Scoped tests only: `cargo test -j 2 -p <crate> --test <name>` / `--lib`.
- Checks: `just check-fast-readonly` (fmt + machete), `just clippy`.
- App: `just app` / `just install-app` (slow; only when asked).
- Scripts: `just shellcheck`, `just test-scripts`.

## Conventions

- Follow `AGENTS.md` validation rules: no workspace-wide builds/tests.
- Hooks: `just install-hooks`; pre-commit needs `git-format-staged` and
  formats staged Rust (never run `cargo fmt` by hand). While
  `core.hooksPath` points to `.beads/hooks` that hook doesn't run: format
  once with `cargo fmt --all` in a commit of its own, when the user agrees.
- Releases: `pm/release-policy.md` (tags `vz-v*`, local install only). Until
  `dmx-eru.1` lands, `release.yml` (`v*`) would also fire on `vz-v*` tags.
- `bd` DB syncs to `origin` via Dolt remote; `.beads/` is git-excluded.
- Upstream sync (`raine/draftmux`): at every upstream release and before
  every fork rc. `git merge --no-ff upstream/main` on a `merge/upstream-*`
  branch in a separate worktree, never a rebase; size it first with
  `git merge-tree --name-only HEAD upstream/main`. Keep the fork's identity
  files and omp code, moved into upstream's structure; drafts on disk must
  still load (storage round-trip test). Then scoped tests, one omp smoke,
  the omp prompt cache check, and fast-forward `main`. Never push upstream's
  `v*` tags.
