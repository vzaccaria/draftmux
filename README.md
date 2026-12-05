# Draftmux

Polish the text your coding agent writes before it goes out.

Your agent knows the context, so it should be the one writing the PR description,
the issue or the Slack update. But refining that message inside an agent
harness sucks.

Draftmux is an editor built for iterating on a message with an agent. Hand the
message off from Claude Code, pi, opencode or Google Antigravity, and it opens
next to a live preview of how it will look on GitHub, in Slack or wherever it's
going. Edit it by hand, rewrite a selection with one click, or ask an agent
forked from your session for changes in chat. When it's ready, tell your
original agent it's done, and it uses the text exactly as you left it.

https://github.com/user-attachments/assets/c01af06e-e89b-432c-b077-e68d4e0b0148

## Features

- **Starts from your conversation.** The first draft is written by a fork of
  your pi, Claude Code or opencode session, so it already knows what you've
  been working on.
- **An agent that edits with you.** Ask for changes in chat, to the whole draft
  or only the passages you've selected. On pi and opencode, your skills come
  along.
- **A preview of the destination.** See the draft as it will look on GitHub, in
  Slack, as rich text, as a Letterbox email or as plain text while you write.
- **Alternatives for any passage.** Select text for rewordings, a shorter or
  tighter version, or your own actions. They load in the background while you
  keep writing, for as many passages as you like.
- **Sentence completion.** The agent finishes the sentence you've started,
  inline, or offers a few ways to go on.
- **Back to your agent in one line.** Say "done, file the issue" and your agent
  uses the text exactly as you left it. Or copy it formatted for the target.
- **Works on files.** Open a README or any Markdown file as a draft, polish it
  the same way and save it back.
- **Or start from scratch.** `⌘N` opens a blank draft with an agent of its own
  for a Slack update or an email that doesn't come from a coding session.

`⌘/` or the `?` at the bottom of the sidebar opens Help, which lists the
keyboard shortcuts.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/raine/draftmux/main/install.sh | sh
```

This installs the latest release and links the `draftmux` command in
`~/.local/bin`; make sure that directory is on your PATH. On Linux, run it
again to update. On Windows, use PowerShell instead:

```powershell
irm https://raw.githubusercontent.com/raine/draftmux/main/install.ps1 | iex
```

### macOS

Requires an Apple silicon Mac with macOS 11 or later. The script installs
`Draftmux.app` in `/Applications`. With Homebrew, instead:

```sh
brew install --cask raine/draftmux/draftmux
```

Draftmux keeps itself up to date either way.

To install from the disk image instead, download the `.dmg` from the
[latest release](https://github.com/raine/draftmux/releases/latest) and drag
Draftmux into Applications. The disk image doesn't install the `draftmux`
command that the agent skills run: open Draftmux from
Applications and choose **Draftmux › Install Command Line Tool…**, which the
first launch also offers. It links the command into `/usr/local/bin`, which
is on the PATH by default, and asks for an administrator password when that
folder isn't writable.

### Linux

Runs on x86_64 and arm64 with glibc 2.35 or later, such as Ubuntu 22.04 or
Debian 12 and newer. The script installs the app in `~/.local/lib/draftmux`,
and Draftmux keeps itself up to date there.

### Windows

Runs on x64 Windows 10 version 1803 or later. The script installs the app in
`%LOCALAPPDATA%\Programs\Draftmux`, adds `draftmux` to your PATH and creates a
Start Menu shortcut. Draftmux tells you when a new version is out; run the
script again to update.

Run the script in your own PowerShell window, not an agent's shell: an install
from a packaged app such as Claude's desktop app isn't visible outside it.
Then restart your terminal and any apps you run agents in, so they find
`draftmux`.

Claude Code drafts need Claude Code's native installer, not the npm package.
API keys are read from the environment Draftmux starts in, not your PowerShell
profile.

### Agents

Drafts are written by [pi](https://github.com/earendil-works/pi),
[oh-my-pi](https://github.com/can1357/oh-my-pi) (`omp`), Claude Code 2.1.293 or
later, Google Antigravity's `agy` 1.5.0 or later, or
[opencode](https://opencode.ai) 2 or later. opencode 1 isn't supported.

Draftmux looks for opencode 2 as `opencode2` or `opencode` on your login
shell's PATH, then in `~/.opencode/bin` and, on macOS, in the OpenCode app. If
it finds only opencode 1, `draftmux open` says so and creates nothing. Set
`DRAFTMUX_OPENCODE` to the path of opencode 2 to use that one instead.

Editing, previews, copying and Markdown formatting of GitHub and rich-text
drafts work without any of them.

## Quick start

1. Install the agent skill for Claude Code, pi, omp, opencode and Antigravity:

   ```sh
   draftmux skill install
   ```

2. In an agent session, hand the message off: `/draftmux PR description` in
   Claude Code or Antigravity's `agy`, `/skill:draftmux PR description` in pi
   and omp, or `@draftmux PR description` in opencode.

3. Polish the draft in Draftmux.

4. Back in the same session, say what to do with it, for example
   `done, open the PR`. From another session, run `/draftmux done, open the PR`.

## Choosing the agent

A handed-off draft runs on the agent of the session it came from and stays on
the agent it was created with: pi sessions continue on pi, omp sessions on omp
and Claude Code sessions on Claude Code. To draft a Claude Code session on pi
or omp instead (converted from the transcript), a pi session on omp, or to
draft on Antigravity, set Backend in Settings, globally or for one directory.
For a single draft, ask the skill (`/draftmux PR description, on pi`) or pass
`--backend pi`, `--backend omp`, `--backend claude`, `--backend agy` or
`--backend opencode` to `draftmux open`.

Three limits apply: opencode sessions always continue on opencode, omp sessions
continue on pi only from a summary hand-off (pi can't open them), and any draft
from or on Antigravity starts from a summary hand-off (Draftmux doesn't read
agy's conversations). A hand-off from Antigravity can target any agent,
including opencode.

A blank draft or a file opened for editing has no session to continue, so it
can move to another agent: click the agent name above the chat and pick pi,
omp, Claude Code, Antigravity or OpenCode, whichever Draftmux can run. The new
agent starts a new conversation, and the draft's text stays as it is.

## How it works with pi

- Each draft gets its own pi session, forked from your pi session or converted
  from a Claude Code transcript. Your original session is untouched.
- Draftmux drives pi through its RPC mode (`pi --mode rpc`), one process per
  draft, with your own config (`~/.pi/agent` or another profile), so your
  logins, models and skills apply.
- A bundled extension, passed with `-e`, limits edits to the draft file and
  tells the agent the target. Nothing is installed into your pi.
- Selection actions run in a throwaway fork of the draft's session with tools
  blocked.
- The original agent reads the finished draft with `draftmux show`.

## How it works with omp

- omp speaks pi's RPC mode, so an omp draft works like a pi draft: its own omp
  session, forked from yours, with the bundled extension limiting edits to the
  draft.
- omp keeps its own sessions, which pi can't open, so an omp session always
  continues on omp, in the profile that wrote it: `~/.omp/agent`, or
  `~/.omp/profiles/<name>/agent` for `omp --profile <name>`. The skill passes
  `--backend omp --omp-profile <name>` to `draftmux open` for you.
- `draftmux skill install` doesn't write into `~/.omp`: omp loads skills from
  `~/.claude/skills` and `~/.agents/skills` in every profile, so it uses
  Claude Code's skill, or without Claude Code installs one in
  `~/.agents/skills`, which pi reads too.

## How it works with Claude Code

- The draft continues your conversation in its own Claude Code session. Your
  original session is untouched.
- Claude Code may read files but edit only the draft. It runs without your
  Claude Code hooks, MCP servers or other settings, except the `env` and
  `apiKeyHelper` in your user `settings.json`, so a gateway or API key you log
  in with keeps working. It keeps the `CLAUDE.md` files and `.claude/rules`
  your session loaded, read fresh each time the draft's agent starts.
  `CLAUDE.local.md` isn't loaded.
- New drafts use the session's model unless Settings sets a Claude Code
  drafting model such as `sonnet`. The model chip changes a draft's model, and
  the draft keeps the choice.
- Selection actions run in a throwaway copy of the conversation with no tools.
  They use the draft's model unless Settings sets a Claude Code selection
  model.
- If Draftmux can't run Claude Code, `open` reports an error instead of
  switching to pi.

## How it works with Antigravity

- The draft starts a new Antigravity session from the hand-off summary and,
  for a pi or Claude Code session, the path of the session it came from,
  which the agent can read for details. Draftmux drives `agy acp`, one process
  per draft, with your own login and settings.
- Draftmux approves each file change through agy's permission requests and
  refuses changes to anything but the draft. Reading files and running shell
  commands are allowed. If agy's own settings approve a file change without
  asking, the draft's agent stops and Draftmux names the setting to change:
  `permissions.allow` or `toolPermission` in
  `~/.gemini/antigravity-cli/settings.json`.
- The model chip picks the draft's model and thinking level, and the draft
  keeps the choice.
- Selection actions run in a new Antigravity session given the draft's
  summary. Draftmux deletes that session afterwards with
  `agy conversations clean`. The draft's own session stays in agy's
  conversation list.
- A hand-off from an agy session works in the directory agy's shell is in, and
  its agent gets only the hand-off summary, not the conversation. `draftmux
  skill install` puts the skill in `~/.gemini/config/skills` unless agy already
  reads it from `~/.agents/skills`.

## How it works with opencode

- Each draft continues your conversation in an archived fork of your opencode
  session, so it stays out of opencode's session list. Your original session is
  untouched.
- Draftmux starts an opencode 2 server for each draft (`opencode serve
  --stdio`) in the session's directory, with your own opencode config, so your
  logins, models and skills apply.
- opencode may read files and run shell commands but edit only the draft. Its
  permissions are stored with the draft's session, so your opencode config is
  left alone.
- New drafts use the session's model unless Settings sets an OpenCode drafting
  model, with its variant. The model chip changes a draft's model and variant.
- Selection actions ask the draft's session for a one-off answer without adding
  to its history. With an OpenCode selection model set in Settings, the answer
  comes from a temporary copy of the session on that model, deleted afterwards.
- Compacting uses opencode's own summary, so Draftmux's compaction instructions
  don't apply.
- A summary hand-off, or a draft switched to opencode, starts a new archived
  session using the OpenCode drafting model, or the source session's or
  opencode's default. A summary hand-off's agent can read files but not the
  original conversation.

## Configuration

Settings opens with `⌘,` and saves plain JSON to `~/.config/draftmux`, which you
can also edit by hand. Changes apply without a restart. To add your own
selection actions:

```json
"selection_actions": [
  { "name": "More formal", "prompt": "Rewrite in a more formal tone." }
]
```

A draft can start with YAML frontmatter for fields kept apart from the body,
such as `title` for PRs and issues or `subject`, `to` and `cc` for emails.

## Troubleshooting

Errors and crash reports go to `draftmux.log` in
`~/Library/Application Support/Draftmux` on macOS, `~/.local/share/Draftmux`
on Linux and `~\.local\share\Draftmux` on Windows. Once the log passes 1 MB,
the app moves it to `draftmux.log.1` on its next start.

`draftmux` commands start the app and reach it through a local socket, so
they need to run outside an agent's shell sandbox. If a command reports that
it can't connect to `draftmux.sock`, quit Draftmux and run the command again
from a shell without a sandbox.

## Development

Needs the Rust toolchain in `rust-toolchain.toml`, plus full Xcode on macOS.

```sh
cargo run -- app
```

This uses your real drafts. On macOS, `just dev-app` builds and opens a separate
`Draftmux Dev.app` with its own data directory.

## License

MIT. See [LICENSE](LICENSE).
