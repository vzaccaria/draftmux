# Draftmux pi extension

`draftmux.ts` is the pi extension Draftmux passes with `-e` to every pi or omp
process it starts; omp runs pi extensions. Nothing is installed in the user's
pi or omp. It:

- limits `edit` and `write` (and omp's `ast_edit`) to the draft file, leaving
  `read`, `bash` and other tools available,
- tells the agent the draft path, target platform and drafting instructions
  through a message, never through the system prompt,
- gives a draft started from a summary that summary through a message,
- sends the agent the draft's text before a run when it changed since the agent
  last saw it, so the agent edits without reading the file first,
- blocks every tool call in selection calls, and caches their conversation for
  the next one,
- reports whether pi trusts the project.

It has no runtime dependencies; pi loads the TypeScript file directly. Tests:
`npm test` (Node 22.18 or later).

## Configuration

The app sets these environment variables on the pi process. They are read once
when pi loads the extension, so changing the instructions means respawning the
process. bash commands the agent runs inherit them.

| Variable                | Value                                                         |
| ----------------------- | ------------------------------------------------------------- |
| `DRAFTMUX_MODE`         | `draft` (default when unset) or `selection`                   |
| `DRAFTMUX_DRAFT_PATH`   | Absolute path of the draft's `draft.md`; draft mode only      |
| `DRAFTMUX_INSTRUCTIONS` | The user's drafting instructions, any text; optional          |
| `DRAFTMUX_SUMMARY`      | The summary message of a draft started from one; optional     |

A missing or invalid value makes pi exit with status 1 and an error on stderr
naming the variable, so pi never runs unguarded.

The target platform comes from the `target` field (`github`, `github-file`,
`slack`, `rich`, `letterbox` or `plain`; `email` also means `plain`) of the
`meta.json` beside `DRAFTMUX_DRAFT_PATH`, read before every run, so the app
changes the target by writing `meta.json` without restarting pi.
When the file can't be read or holds no valid target, the run keeps the last
target read; before any successful read, the context message has no target
line. pi may start before `meta.json` exists, as in the handoff fork.

## Invocations

All three run with cwd = the draft's working directory and
`PI_CODING_AGENT_DIR` = the draft's profile. `<ext>` is the bundled
`draftmux.ts`.

```sh
# Handoff: fork the source session (draft mode)
pi --mode rpc --fork <source.jsonl> --session-dir <draft>/session -e <ext>

# Later starts of the draft (draft mode)
pi --mode rpc --session <draft session file> -e <ext>

# Selection call (DRAFTMUX_MODE=selection), stdin closed
pi --mode json -p "<prompt>" --fork <draft session file> --session-dir <temp dir> -e <ext>
```

Never pass `--append-system-prompt`, `--no-tools` or `--tools`: the system
prompt and tool list must stay identical to the source session's for the
prompt cache.

## Behaviour the app relies on

### Selection previews

Selection calls use JSON events to preview complete alternatives while the
remaining options generate. Previews are read-only until the final assistant
message is validated, the run settles successfully, and pi exits successfully.
Retries retract previews; failure discards them. The temporary fork never writes
to the draft's session.

### Draft writes

In draft mode an `edit`, `write` or omp `ast_edit` either targets the draft or
is blocked, so every `tool_execution_end` with one of those `toolName`s and
`isError: false` changed `draft.md`. Reload on that event. Don't compare `tool_execution_start`'s
`args.path` to the draft path: it is the path as the model wrote it (relative,
`~/…`, a symlink or different letter case are all allowed). omp's edit can name
several files in `paths`, and `ast_edit` names its files only there; every one
must be the draft.

A blocked call ends with `isError: true` and this text, which the model also
sees:

```text
Draftmux: write is limited to the draft file /…/draft.md; "notes.txt" (/repo/notes.txt) is outside it. Use read or bash to inspect other files.
```

The guard keeps the agent on the draft; it is not a sandbox. `bash` and tools
from the user's own pi extensions can still change any file.

### Context message

Before a run, the extension adds a custom message with
`customType: "draftmux-context"` and `display: false` after the user's prompt.
It holds the draft path, target platform, drafting instructions and the
instruction to edit the file rather than paste drafts in chat. pi saves it in
the session, and the chat pane should hide it. It is added again only when its
text changes, for example after the target changes, so a long
chat holds one copy. Selection calls add none; their prompt carries the draft
text and selection.

### Summary message

With `DRAFTMUX_SUMMARY` set, the extension adds a custom message with
`customType: "draftmux-summary"` and `display: false` holding its text before a
run whose conversation has none, such as the first run and the first after
compaction. It is separate from the context message, so a target change doesn't
send the summary again.

### Draft message

In draft mode the extension tracks the text of `draft.md` the agent last saw in
full: after its own `read` (without `offset` or `limit`, not truncated, and
under omp without a selector other than `:raw`), `edit` or `write` of the
draft, or a draft message. Before a run, when the file
differs from that text, it adds a custom message with
`customType: "draftmux-draft"` and `display: false` holding the file's text,
after the context message. The agent edits from what it last saw instead of
reading the file at the start of every run, so the user's edits, the app's own
writes and changes made through `bash` all reach it this way. The chat pane
should hide the message.

The tracked text is forgotten when pi starts or switches a session, moves in
the session tree, compacts, or a draft `edit` or `write` fails, so the next run
sends the draft again. A draft over 50 KB isn't sent; the message asks the
agent to read the file instead. A draft that can't be read gets no message.

### Selection calls

Every tool call is blocked with `Draftmux: tools are disabled for this request.
Reply with text only.` The model gets that as the tool result and answers in
text.

On Anthropic models, pi and omp mark the cache breakpoint for the conversation
on the request's last block. In a selection call that is the prompt, or a message
another extension added after it, which no later call repeats. The extension
moves that breakpoint to the last block before the prompt: the end of the
conversation. omp starts the prompt's block with a `<system-reminder>`; the
extension finds the prompt after it. Selection calls on the same conversation
then read one cache
entry, and each read keeps it alive. The app runs selection calls with
`PI_CACHE_RETENTION=long` unless it is set already, so the entry lasts an
hour rather than five minutes. The chat's next turn reads it too. Requests to other APIs, or where the prompt can't be found, are
sent unchanged.

### Project trust

In RPC mode the extension prints this line on stdout as pi starts, before the
app's first command is answered, and again whenever pi starts a new session in
the same process:

```json
{"type":"extension_ui_request","id":"…","method":"setStatus","statusKey":"draftmux.trust","statusText":"trusted"}
```

`statusText` is `trusted` or `untrusted` (`ctx.isProjectTrusted()`). It needs no
reply. When the project is untrusted, pi ignores its `.pi/settings.json` and
other project-local resources.
