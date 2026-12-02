# Validation

CPU is shared between parallel agents and gpui builds are slow. Unless
explicitly asked:

- Never run workspace-wide `cargo test`, `clippy` or `build`, release builds,
  or the app-building scripts and recipes (`scripts/bundle`, `just app`,
  `install-app`, `dev-app`, `release-macos`).
- After changing scripts, run `just shellcheck` and the affected
  `scripts/test-*` (`just test-scripts` runs them all without cargo).
- Run only tests covering the changed code, scoped to a package and target
  with `-j 2`: `cargo test -j 2 -p markup --test github` (`--lib` for unit
  tests). A bare name filter still builds every test target.
- Skip tests for trivial edits with no logic change.
- Run real pi smoke tests (`-- --ignored`) at most once per change.
- After changing how a draft's chat or selection calls start their agent
  (arguments, environment, session files), run the prompt cache checks once:
  `cargo test -j 2 -p draftmux --bin draftmux cache_ -- --ignored --nocapture`,
  for pi on both an Anthropic and an OpenAI model (see
  `crates/draftmux/src/selection/cache_tests.rs`).
- Don't rerun after commit, rebase or merge unless relevant code changed; read
  the saved log after a failure instead of rerunning.
- Report what ran and what was deferred.

# Workflow

- Don't run `cargo fmt` manually; the pre-commit hook formats staged Rust.
- Install the hooks once per clone with `just install-hooks`.
- The `draftmux` agent skill's instructions are in
  `crates/draftmux/src/skill.md`, printed by `draftmux skill`.
  `skills/draftmux/SKILL.md` is only the stub that loads them; the binary
  embeds it for `draftmux skill install`.

# Project management (fork-local)

- Work is tracked in `bd` (beads, prefix `dmx`); run `bd prime` for usage.
  No markdown TODO lists.
- PM state lives in `pm/` (`readme.md`, `state.md`), managed by the `pm`
  skill. Commit locally; publish (`bd dolt push`, `git push`) only via
  `pm sync` or when asked.
- Fork-local override of Validation above: real-agent smokes and prompt
  cache checks run on omp only; pi and Claude Code ones are optional and
  never block a release (see `pm/release-policy.md`).
- Target platform is macOS only; ignore Linux/Windows scripts and recipes.
- Releases follow `pm/release-policy.md`: tags `vz-v*` only, never `v*`;
  no bead IDs in commit messages (at most a `Refs:` trailer).
