# Draftmux

Draftmux opens the message in its own window, with this conversation as
context, so the user can polish it there. Later, when the user says the draft
is done, read it back and use it.

The user runs this skill explicitly to hand a message off. To use the finished
draft, they either say so in the same conversation or run the skill again:

- **Hand off** when they ask for a message to be written, or give no
  instructions. Follow "Hand off" below.
- **Read back** when they say the draft is done or ready, or ask to use, post
  or send it, including after the conversation was compacted. Follow "Read it
  back" below.

## Run draftmux

Run every command below outside any shell sandbox: they start the Draftmux
app and reach it through a local socket, which a sandbox can block.

`draftmux open`, `draftmux show` and `draftmux save` find this conversation's
session themselves: a pi, omp (oh-my-pi) or Claude Code session file, an
opencode session or a Google Antigravity conversation. An omp session
continues on omp, in the omp profile that wrote it, and a pi session in its
pi profile. If they report that they can't find the session, report the
error to the user. Don't guess the session and pass it by other means.

## Hand off

```sh
draftmux open --target github --note 'PR description for the retry change'
```

- `--target`: `github` for a GitHub comment, issue or PR, `github-file` for
  a Markdown file in a repository such as README.md, `slack` for Slack
  messages, `rich` for emails and documents with formatting such as bold and
  lists, `letterbox` for an email that will be sent from Letterbox (Markdown,
  rendered with Letterbox's stylesheet), `plain` for plain text. Leave it out
  when the user hasn't said where the message goes; Draftmux then uses its
  default for the directory.
- `--backend`: leave it out unless the user names the agent the draft should
  run on, then pass `--backend claude`, `--backend pi` or `--backend agy`
  (Google Antigravity). An Antigravity draft always starts from a summary:
  with `--backend agy`, follow "Summary hand-off" below. Also pass
  `--backend pi` when `open` reports that Claude Code or Antigravity can't be
  used and the user still wants the draft. In an omp session `open` already
  continues on omp; don't pass `--backend` there. A draft from an opencode
  session always runs on opencode; don't pass `--backend` for one. A draft
  from a Google Antigravity session can also run on opencode with
  `--backend opencode`.
- `--note`: a short phrase naming the message, such as `'reply to Maya about
  the flaky CI job'`. Draftmux's agent already has this conversation's
  context, so don't restate or outline it. Single-quote it; write `'` as
  `'\''`.

{{handoff}}

From a Google Antigravity session, always follow "Summary hand-off" below:
Draftmux can't read an Antigravity conversation, so `open` needs a summary.

When the message is already written in a file, such as a draft the user asked
you to write earlier, pass `--draft-file <path>` instead of `--note`. The
draft starts with the file's text unchanged and Draftmux's agent doesn't write
a first draft. Pass the path as is; don't read, copy or rewrite the file
first.

A `slack` draft file must be Markdown, not Slack mrkdwn: `*text*` is italic.

To polish a Markdown file in the repository, such as README.md, pass
the file itself: Draftmux previews a file that git doesn't ignore as
`github-file` unless `--target` says otherwise. The draft remembers the file,
and the user can save it back from Draftmux.

It prints the draft ID. Tell the user the ID and that Draftmux is writing the
first draft, or with `--draft-file` that the draft is open in Draftmux, then
stop and wait. Don't write the message yourself.

If `open` exits 1 after printing an ID, the draft exists but the app couldn't
focus it: report the error and the ID, and don't run `open` again (that
creates a second draft). `draftmux focus <id>` retries showing it in the app.
If `open` exits 1 without an ID, nothing was created; report the error.

### Summary hand-off

A summary hand-off starts Draftmux's agent fresh, without this conversation's
history, so the user's replies and rewrites come back faster. Write a summary
for that agent and pass it with `--summary` on stdin, with a heredoc. It
combines with `--target`, `--note` and `--draft-file`:

```sh
draftmux open --target github --note 'PR description for the retry change' --summary <<'DRAFTMUX_SUMMARY'
Summary in Markdown.
DRAFTMUX_SUMMARY
```

Keep what the message needs: where it goes and who reads it, what it is for,
the facts and decisions its content relies on (with exact names, numbers,
paths and links), the user's stated preferences on tone and wording, and
wordings the user rejected. Leave out tool output, file contents and draft
text. Draftmux's agent can read files for details the summary leaves out,
and from pi, omp or Claude Code also this conversation's file. From opencode or
Antigravity it can't read this conversation at all, so the summary must hold
everything the message needs from it.

### Send from Draftmux

When the user wants to send the message from Draftmux, or a skill tells you
to hand the sending over, pass `--on-send` with the shell command that takes
the message. The user then picks one of three actions in Draftmux:

- **Send** (⌘⇧↩) runs the command with `DRAFTMUX_ACTION=send`;
- **Keep as Draft** (⌘⇧S) runs it with `DRAFTMUX_ACTION=draft`, for a
  message left unsent at its destination;
- **Cancel** (⌘⇧.) runs nothing and hides Draftmux; the draft stays open
  there.

The command runs with `sh -c` in the draft's directory and the user's
login-shell environment:

- stdin is the body without frontmatter;
- each frontmatter field is in `DRAFTMUX_FIELD_<NAME>` (upper case, `_` for
  anything but letters and digits: `to` is `DRAFTMUX_FIELD_TO`), unset when
  the draft has no such field;
- `DRAFTMUX_DRAFT_ID` is the draft's ID and `DRAFTMUX_ACTION` the action.

Read the fields from the variables rather than writing their values into the
command, so the user's edits to them are used. Single-quote the command: it
runs later, without you. When it exits 0, Draftmux shows the last line it
printed, archives the draft and quits if no other draft is open; otherwise it
shows the error and keeps the draft.

For email sent from Letterbox, the command is `letterbox outbox submit`, and
`letterbox skill` gives the whole rule (fields, replies, attachments); follow
it rather than writing your own command:

```sh
draftmux open --target letterbox --draft-file mail.md --on-send 'letterbox outbox submit'
```

Quote frontmatter values that contain `:`, `#`, `[` or quotes: Draftmux
refuses to run the command when the frontmatter isn't valid YAML.

Then tell the user the draft is open and that Send or Keep as Draft in
Draftmux finishes it, and stop. You don't read it back or send it yourself:
if the user later says the draft is done, `draftmux show --json` has
`sent_at` after Send and `kept_at` after Keep as Draft; with neither, remind
them of the actions, or follow "Read it back" if they ask you to send it.

## Draft fields

In a file for `--draft-file`, put a `title:` field for PRs and issues, or
`subject:`, `to:` and `cc:` for emails, in YAML frontmatter at the top. Only
include known recipients. Use string values, quoting YAML punctuation, and
comma-separated strings rather than lists.

## Read it back

When the user says the draft is done, read the draft from Draftmux. Use the text exactly as it is: the user has already
polished it, so don't rewrite, reformat, shorten or fix it.

Use `--json` to read the ordered `fields` map and the `body` without
frontmatter. The top-level `title` is the stored metadata title, not the
frontmatter title; use `fields.title` for a PR or issue.

```sh
draft=$(draftmux show --json) || exit 1
title=$(printf '%s' "$draft" | jq -er '.fields.title | select(length > 0)') || exit 1
printf '%s' "$draft" | jq -j '.body' | gh pr create --title "$title" --body-file -
```

For email, read `fields.subject`, `fields.to` and `fields.cc` separately
from `body`. Other keys are returned unchanged. A Slack `body` is Markdown in
which every line break shows. Pass it as-is to a Slack tool that takes
Markdown; for one that takes Slack mrkdwn, change only `**bold**` to
`*bold*`, `*italic*` to `_italic_`, `~~strike~~` to `~strike~` and
`[text](url)` to `<url|text>`. Do not send or post until the user asks.

A draft opened with `--draft-file` has a `file` object in `--json`, with
the file's `path`, whether the file is `saved` with the draft's text, and
whether it was `changed_on_disk` outside the draft. When `saved` is true,
the file already holds the draft; don't write it again. Otherwise save it
with `draftmux save`, which prints the file's path. If `save`
refuses because the file changed or was removed, tell the user; pass
`--overwrite` only when they ask to replace it.

A `github-file` draft without a `file` is the file's complete text,
frontmatter included and already wrapped. Write the raw draft to the file
unchanged, for example
`cp "$(draftmux show --path)" README.md`. A `github` draft
keeps each paragraph on one line; when it goes into a Markdown file instead,
wrap paragraphs and list items to the repository's Markdown line length, if
it has one, and change nothing else.

`draftmux show --path` returns the raw file's path, frontmatter included: use
it for editing, not as a `--body-file`.

If several drafts came from this session, `show` uses the most recently active
one and lists the others on stderr; mention them to the user. If it finds no
draft (for example the session was resumed under a new file) and you still
have the ID from `open`, use `draftmux show <id>` or
`draftmux show <id> --path` instead. Without the ID, list the drafts from
this directory, newest first:

```sh
draftmux list --cwd "$PWD"
```

Show the user the drafts that could be this one and ask which to use, then
read it with `draftmux show <id>`. Never run `open` to recover a draft.
`list --all` includes archived drafts, which `show` also reads;
`draftmux restore <id>` brings one back to the app.
