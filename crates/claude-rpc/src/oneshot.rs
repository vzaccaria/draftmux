//! One-off `claude -p` requests about a draft, such as selection actions,
//! that leave the draft's own session as it was.
//!
//! The request continues a copy of the conversation so far as a new session
//! (`--resume <copy> --fork-session`) that Claude Code doesn't save
//! (`--no-session-persistence`), with no tools, settings or MCP servers
//! beyond the user settings that log it in, but with the conversation's
//! instruction files (see [`instructions`]).
//! The prompt goes on stdin as a stream-json user message: Claude Code waits
//! for that as long as it takes, so the process can start before the prompt
//! is known, where a plain-text prompt must arrive within a few seconds.
//! Closing stdin after it ends the session once the reply is done.
//!
//! On Anthropic's own API, Claude Code otherwise opens a server-side thread
//! for the request and marks the prompt cache only at the request's end,
//! after the prompt. No later request repeats that prompt, so every request
//! wrote the whole conversation again and read only the system prompt. With
//! threads off (`CLAUDE_CODE_TETHER_LIVE=0`) it also marks the end of the
//! conversation, which the next request on it reads.
//!
//! Claude Code 2.1.293 was observed to keep the copy byte-identical, write
//! no transcript for either session and still answer from the conversation,
//! including one with tool calls, when run this way.
//!
//! [`Oneshot`] runs through the [`draftmux_agent::generation`] contract,
//! decoding the stream-json frames into its events.
//!
//! [`instructions`]: crate::instructions

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use draftmux_agent::generation::{self, Cancelled, Event, Failure, Stop, Usage};
use draftmux_process::{Lines, Spawned};
use serde_json::Value;

use crate::instructions;
use crate::launch::{apply_login, clean_command, home};
use crate::protocol::{result_aborted, result_error};
use crate::session::{DraftSession, Snapshot};

/// A request on a draft's session. The prompt goes on stdin as a
/// stream-json user message and the reply comes as stream-json on stdout.
pub struct Oneshot {
    /// The `claude` executable, as for [`LaunchSpec::program`](crate::LaunchSpec::program).
    pub program: PathBuf,
    pub cwd: PathBuf,
    /// The environment to take allowlisted variables from.
    pub env: Vec<(OsString, OsString)>,
    pub session: DraftSession,
    /// None continues on the session's own model.
    pub model: Option<String>,
    /// As `--effort` takes it; none leaves the model's default.
    pub effort: Option<String>,
}

impl Oneshot {
    /// What to write to stdin for `prompt`, before closing it.
    fn input(prompt: &str) -> String {
        let message = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": prompt},
        });
        format!("{message}\n")
    }

    /// The command, once the conversation so far is copied into `temp`,
    /// which must outlive the process. A session that hasn't started yet
    /// has no conversation to continue, so the request starts a new one.
    pub fn command(&self, temp: &Path) -> Result<Command, String> {
        let storage = self.session.storage(&home(self.env.iter()));
        let mut copy = None;
        for retry in [false, true] {
            let Some(source) = self.session.conversation(&storage)? else {
                break;
            };
            match Snapshot::take(&source, temp) {
                Ok(snapshot) => {
                    copy = Some(snapshot.path);
                    break;
                }
                // The draft adopts its transcript when its process stops,
                // which can move it between finding and reading it.
                Err(_) if !retry && !source.is_file() => continue,
                Err(err) => return Err(err),
            }
        }

        let mut command = clean_command(&self.program, &self.env);
        command
            .args([
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--strict-mcp-config",
                "--setting-sources",
                "",
                "--tools",
                "",
                "--no-session-persistence",
            ])
            .current_dir(&self.cwd);
        apply_login(&mut command, &storage);
        if let Some(model) = &self.model {
            command.arg("--model").arg(model);
        }
        if let Some(effort) = &self.effort {
            command.arg("--effort").arg(effort);
        }
        if let Some(copy) = copy {
            instructions::add_dirs(&mut command, &copy);
            command.arg("--resume").arg(copy).arg("--fork-session");
        }
        // The conversation's credentials and settings; an inherited one is
        // cleared with the rest.
        if let Some(dir) = &self.session.config_dir {
            command.env("CLAUDE_CONFIG_DIR", dir);
        }
        command.env("CLAUDE_CODE_TETHER_LIVE", "0");
        Ok(command)
    }
}

/// What a stdout frame of a request means for its reply.
#[derive(Debug, PartialEq, Eq)]
enum Reply<'a> {
    /// A new assistant message, which replaces any text so far, such as the
    /// one claude asks for after a reply with nothing but thinking.
    Message,
    /// A text block starts in the current message.
    TextBlock,
    Text(&'a str),
    /// The request is over: the final reply's text, or why there is none.
    /// Later frames don't change it.
    Done(Result<&'a str, String>),
    Other,
}

impl<'a> Reply<'a> {
    fn of(frame: &'a Value) -> Reply<'a> {
        match frame["type"].as_str() {
            Some("stream_event") => {
                let event = &frame["event"];
                match event["type"].as_str() {
                    Some("message_start") => Reply::Message,
                    Some("content_block_start") if event["content_block"]["type"] == "text" => {
                        Reply::TextBlock
                    }
                    Some("content_block_delta") if event["delta"]["type"] == "text_delta" => event
                        ["delta"]["text"]
                        .as_str()
                        .map_or(Reply::Other, Reply::Text),
                    _ => Reply::Other,
                }
            }
            // Precedes the `result`, which says less.
            Some("assistant") if frame["error"] == "authentication_failed" => Reply::Done(Err(
                "Claude Code isn't logged in. Run `claude` in a terminal \
                                 and log in, then try again."
                    .into(),
            )),
            Some("result") => Reply::Done(if result_aborted(frame) {
                Err("Claude Code's request was cancelled".into())
            } else if let Some(error) = result_error(frame) {
                Err(error)
            } else if frame["stop_reason"] == "max_tokens" {
                Err("Claude Code's reply was cut off".into())
            } else {
                Ok(frame["result"].as_str().unwrap_or_default())
            }),
            _ => Reply::Other,
        }
    }
}

/// The most a line of Claude Code's output may hold.
const MAX_BYTES: usize = 1024 * 1024;

impl generation::Oneshot for Oneshot {
    /// The file holding the conversation the request continues; `None`
    /// before the session has started.
    fn conversation(&self) -> Result<Option<PathBuf>, String> {
        let storage = self.session.storage(&home(self.env.iter()));
        self.session.conversation(&storage)
    }

    fn start(self: Box<Self>, temp_parent: &Path) -> Result<Box<dyn generation::Started>, String> {
        let temp = tempfile::Builder::new()
            .prefix("draftmux-selection-")
            .tempdir_in(temp_parent)
            .map_err(|err| format!("Couldn't create a temporary session directory: {err}"))?;
        let command = self.command(temp.path())?;
        Ok(Box::new(Started {
            process: Spawned::spawn("Claude Code", command, true)?,
            _temp: temp,
        }))
    }
}

/// Claude Code started on its conversation copy, waiting for the prompt on
/// stdin.
struct Started {
    // Dropped before the directory, so claude has exited when it goes.
    process: Spawned,
    _temp: tempfile::TempDir,
}

impl generation::Started for Started {
    fn exited(&mut self) -> bool {
        self.process.exited()
    }

    fn run(
        self: Box<Self>,
        prompt: &str,
        timeout: Duration,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event) -> Result<(), String>,
    ) -> Result<(), Failure> {
        let Started { process, _temp } = *self;
        let input = Oneshot::input(prompt);
        let mut lines = Lines::new(MAX_BYTES);
        let mut decoder = Decoder::default();
        let finished = process.finish(Some(&input), timeout, Some(cancel), |chunk| {
            lines.feed(
                chunk,
                || "Claude Code's selection event was too large".to_owned(),
                |line| decoder.line(line, on_event),
            )
        });
        finished.map_err(|err| Failure::of(err, cancel, Cancelled::Terminated))?;
        if lines.incomplete() {
            return Err(Failure::Failed(
                "Claude Code's selection event was incomplete".into(),
            ));
        }
        Ok(())
    }
}

/// A request's stream-json frames as [`Event`]s. Nothing after the request
/// is done counts.
#[derive(Default)]
struct Decoder {
    /// The current message has text.
    wrote: bool,
    done: bool,
}

impl Decoder {
    fn line(
        &mut self,
        line: &[u8],
        emit: &mut dyn FnMut(Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let frame: Value = serde_json::from_slice(line)
            .map_err(|_| "Claude Code printed an invalid selection event".to_owned())?;
        self.frame(&frame, emit)
    }

    fn frame(
        &mut self,
        frame: &Value,
        emit: &mut dyn FnMut(Event) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.done {
            return Ok(());
        }
        let event = &frame["event"];
        if frame["type"] == "stream_event"
            && event["type"] == "content_block_start"
            && event["content_block"]["type"] == "thinking"
        {
            emit(Event::Thinking)?;
        }
        if frame["type"] == "result" {
            let usage = &frame["usage"];
            emit(Event::Usage(usage["input_tokens"].is_u64().then(|| {
                let count = |key: &str| usage[key].as_u64().unwrap_or(0);
                Usage {
                    input: count("input_tokens"),
                    cache_read: count("cache_read_input_tokens"),
                    cache_write: count("cache_creation_input_tokens"),
                    output: count("output_tokens"),
                }
            })))?;
        }
        match Reply::of(frame) {
            Reply::Message => {
                self.wrote = false;
                emit(Event::Reset)
            }
            Reply::TextBlock if self.wrote => emit(Event::Text("\n\n".into())),
            Reply::Text(text) => {
                self.wrote |= !text.is_empty();
                emit(Event::Text(text.to_owned()))
            }
            Reply::Done(reply) => {
                self.done = true;
                emit(Event::Done(
                    reply
                        .map(|text| Some(text.to_owned()))
                        .map_err(Stop::Reported),
                ))
            }
            Reply::TextBlock | Reply::Other => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;

    const SOURCE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/transcripts/fork-source.jsonl"
    );
    const ID: &str = "11111111-1111-4111-8111-111111111111";

    fn oneshot(dir: &Path, home: &Path) -> Oneshot {
        Oneshot {
            program: "/opt/claude".into(),
            cwd: "/repo".into(),
            env: [
                ("HOME", home.to_str().unwrap()),
                ("PATH", "/usr/bin"),
                ("CLAUDECODE", "1"),
                ("CLAUDE_CONFIG_DIR", "/inherited"),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
            session: DraftSession {
                id: ID.into(),
                dir: dir.to_path_buf(),
                config_dir: None,
                fork_boundary: None,
                transcript: None,
            },
            model: None,
            effort: None,
        }
    }

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    const BASE: [&str; 15] = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--strict-mcp-config",
        "--setting-sources",
        "",
        "--tools",
        "",
        "--no-session-persistence",
        "--model",
        "haiku",
    ];

    #[test]
    fn a_session_not_started_yet_starts_a_new_unsaved_one() {
        let tmp = tempfile::tempdir().unwrap();
        let temp = tmp.path().join("temp");
        fs::create_dir(&temp).unwrap();
        let mut request = oneshot(&tmp.path().join("draft"), tmp.path());
        request.model = Some("haiku".into());
        let command = request.command(&temp).unwrap();
        assert_eq!(args(&command), BASE);
        assert_eq!(command.get_current_dir(), Some(Path::new("/repo")));
        let envs: Vec<_> = command.get_envs().collect();
        assert!(envs.contains(&("PATH".as_ref(), Some("/usr/bin".as_ref()))));
        for dropped in ["CLAUDECODE", "CLAUDE_CONFIG_DIR"] {
            assert!(!envs.iter().any(|(key, _)| *key == dropped), "{dropped}");
        }
        assert!(envs.contains(&("CLAUDE_CODE_TETHER_LIVE".as_ref(), Some("0".as_ref()))));
        assert_eq!(fs::read_dir(&temp).unwrap().count(), 0);
    }

    #[test]
    fn the_user_settings_log_it_in_and_draftmux_variables_win() {
        let tmp = tempfile::tempdir().unwrap();
        let temp = tmp.path().join("temp");
        fs::create_dir(&temp).unwrap();
        fs::create_dir(tmp.path().join(".claude")).unwrap();
        fs::write(
            tmp.path().join(".claude/settings.json"),
            r#"{
                "env": {"ANTHROPIC_BASE_URL": "https://gateway", "CLAUDE_CODE_MAX_RETRIES": 5,
                        "CLAUDE_CODE_TETHER_LIVE": "1", "NESTED": {"a": 1}},
                "apiKeyHelper": "/bin/key",
                "hooks": {"PreToolUse": []},
                "permissions": {"allow": ["Bash"]}
            }"#,
        )
        .unwrap();
        let request = oneshot(&tmp.path().join("draft"), tmp.path());
        let command = request.command(&temp).unwrap();
        let args = args(&command);
        let at = args.iter().position(|arg| arg == "--settings").unwrap();
        assert_eq!(args[at + 1], r#"{"apiKeyHelper":"/bin/key"}"#);
        let env = |key: &str| {
            command
                .get_envs()
                .filter(|(name, _)| *name == key)
                .last()
                .and_then(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()))
        };
        assert_eq!(
            env("ANTHROPIC_BASE_URL").as_deref(),
            Some("https://gateway")
        );
        assert_eq!(env("CLAUDE_CODE_MAX_RETRIES").as_deref(), Some("5"));
        assert_eq!(env("CLAUDE_CODE_TETHER_LIVE").as_deref(), Some("0"));
        assert_eq!(env("NESTED"), None);
    }

    #[test]
    fn the_effort_is_passed_on() {
        let tmp = tempfile::tempdir().unwrap();
        let temp = tmp.path().join("temp");
        fs::create_dir(&temp).unwrap();
        let mut request = oneshot(&tmp.path().join("draft"), tmp.path());
        request.effort = Some("low".into());
        let args = args(&request.command(&temp).unwrap());
        assert!(
            args.ends_with(&["--effort".into(), "low".into()]),
            "{args:?}"
        );
    }

    #[test]
    fn the_conversation_is_continued_from_a_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let (draft, temp) = (tmp.path().join("draft"), tmp.path().join("temp"));
        fs::create_dir(&draft).unwrap();
        fs::create_dir(&temp).unwrap();
        let mut request = oneshot(&draft, tmp.path());
        request.session.config_dir = Some(tmp.path().join("config"));

        // Still in Claude Code's storage, as after the first run.
        let native = tmp.path().join(format!("config/projects/-repo/{ID}.jsonl"));
        fs::create_dir_all(native.parent().unwrap()).unwrap();
        fs::copy(SOURCE, &native).unwrap();
        let command = request.command(&temp).unwrap();
        let copy = temp.join("source.jsonl");
        assert_eq!(
            args(&command)[13..],
            ["--resume", copy.to_str().unwrap(), "--fork-session"]
        );
        assert_eq!(fs::read(&copy).unwrap(), fs::read(SOURCE).unwrap());
        assert!(native.is_file(), "left where it is");
        let envs: Vec<_> = command.get_envs().collect();
        assert!(envs.contains(&(
            "CLAUDE_CONFIG_DIR".as_ref(),
            Some(tmp.path().join("config").as_os_str())
        )));

        // Adopted into the draft.
        fs::rename(&native, request.session.owned()).unwrap();
        let again = tmp.path().join("again");
        fs::create_dir(&again).unwrap();
        let command = request.command(&again).unwrap();
        assert_eq!(
            args(&command)[14],
            again.join("source.jsonl").to_str().unwrap()
        );
        assert_eq!(
            fs::read(request.session.owned()).unwrap(),
            fs::read(SOURCE).unwrap()
        );
    }

    #[test]
    fn a_fork_not_started_yet_continues_its_snapshot_and_a_lost_transcript_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let (draft, temp) = (tmp.path().join("draft"), tmp.path().join("temp"));
        fs::create_dir(&draft).unwrap();
        fs::create_dir(&temp).unwrap();
        let mut request = oneshot(&draft, tmp.path());
        request.session.fork_boundary = Some("b".into());
        let missing = request.command(&temp).unwrap_err();
        assert!(missing.contains("text is unaffected"), "{missing}");

        Snapshot::take(Path::new(SOURCE), &draft).unwrap();
        let command = request.command(&temp).unwrap();
        assert_eq!(args(&command)[13], "--resume");
        assert_eq!(
            fs::read(temp.join("source.jsonl")).unwrap(),
            fs::read(SOURCE).unwrap()
        );

        // Recorded, then lost: never a new conversation.
        request.session.transcript = Some(tmp.path().join(format!("gone/{ID}.jsonl")));
        let missing = request.command(&tmp.path().join("unused")).unwrap_err();
        assert!(missing.contains("transcript"), "{missing}");
    }

    #[test]
    fn replies_read_from_frames() {
        // Shapes recorded from 2.1.293.
        let delta = json!({"type": "stream_event", "event": {"type": "content_block_delta",
            "index": 0, "delta": {"type": "text_delta", "text": "{\"alt"}}});
        assert_eq!(Reply::of(&delta), Reply::Text("{\"alt"));
        let thinking = json!({"type": "stream_event", "event": {"type": "content_block_delta",
            "delta": {"type": "thinking_delta", "thinking": "hm"}}});
        assert_eq!(Reply::of(&thinking), Reply::Other);
        let start = json!({"type": "stream_event", "event": {"type": "message_start",
            "message": {"role": "assistant"}}});
        assert_eq!(Reply::of(&start), Reply::Message);
        let block = json!({"type": "stream_event", "event": {"type": "content_block_start",
            "content_block": {"type": "text", "text": ""}}});
        assert_eq!(Reply::of(&block), Reply::TextBlock);
        let synthetic = json!({"type": "user", "isSynthetic": true, "message": {"content":
            [{"type": "text", "text": "[Your previous response had no visible output.]"}]}});
        assert_eq!(Reply::of(&synthetic), Reply::Other);

        let done = json!({"type": "result", "subtype": "success", "is_error": false,
            "result": "{\"alternatives\": [\"a\"]}", "stop_reason": "end_turn",
            "terminal_reason": "completed"});
        assert_eq!(
            Reply::of(&done),
            Reply::Done(Ok("{\"alternatives\": [\"a\"]}"))
        );
        let auth = json!({"type": "assistant", "error": "authentication_failed",
            "message": {"content": [{"type": "text", "text": "Not logged in · Please run /login"}]}});
        assert!(matches!(Reply::of(&auth), Reply::Done(Err(e)) if e.contains("log in")));
        let failed = json!({"type": "result", "subtype": "success", "is_error": true,
            "result": "Not logged in · Please run /login", "terminal_reason": "api_error"});
        assert_eq!(
            Reply::of(&failed),
            Reply::Done(Err("Not logged in · Please run /login".into()))
        );
        let aborted = json!({"type": "result", "subtype": "error_during_execution",
            "is_error": true, "terminal_reason": "aborted_streaming"});
        assert!(matches!(Reply::of(&aborted), Reply::Done(Err(e)) if e.contains("cancelled")));
        let cut = json!({"type": "result", "subtype": "success", "is_error": false,
            "result": "{\"alternatives\": [\"a", "stop_reason": "max_tokens"});
        assert!(matches!(Reply::of(&cut), Reply::Done(Err(e)) if e.contains("cut off")));
    }

    fn decode(frames: &[Value]) -> Vec<Event> {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        for frame in frames {
            let mut line = serde_json::to_vec(frame).unwrap();
            line.push(b'\n');
            decoder
                .line(&line, &mut |event| {
                    events.push(event);
                    Ok(())
                })
                .unwrap();
        }
        events
    }

    fn delta(text: &str) -> Value {
        json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":text}}})
    }

    fn result(text: &str) -> Value {
        json!({"type":"result","subtype":"success","is_error":false,"result":text,"stop_reason":"end_turn"})
    }

    #[test]
    fn messages_reset_and_the_result_decides() {
        let start = json!({"type":"stream_event","event":{"type":"message_start","message":{}}});
        let text_block = json!({"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"text","text":""}}});
        let mut done = result("final");
        done["usage"] = json!({"input_tokens": 4, "cache_read_input_tokens": 193973,
            "cache_creation_input_tokens": 391, "output_tokens": 96});
        let events = decode(&[
            start.clone(),
            text_block.clone(),
            delta("old"),
            text_block.clone(),
            // A message claude asks for after a reply it couldn't use.
            start,
            text_block,
            delta("new"),
            done,
            // Nothing after the result counts.
            result("late"),
        ]);
        assert_eq!(
            events,
            [
                Event::Reset,
                Event::Text("old".into()),
                Event::Text("\n\n".into()),
                Event::Reset,
                Event::Text("new".into()),
                Event::Usage(Some(Usage {
                    input: 4,
                    cache_read: 193973,
                    cache_write: 391,
                    output: 96,
                })),
                Event::Done(Ok(Some("final".into()))),
            ]
        );
    }

    #[test]
    fn errors_are_reported_in_claude_s_words() {
        let cut = json!({"type":"result","subtype":"success","is_error":false,"result":"{","stop_reason":"max_tokens"});
        assert_eq!(
            decode(&[cut]),
            [
                Event::Usage(None),
                Event::Done(Err(Stop::Reported(
                    "Claude Code's reply was cut off".into()
                ))),
            ]
        );
        let login = json!({"type":"assistant","error":"authentication_failed","message":{}});
        let events = decode(&[login, result("ignored")]);
        assert!(
            matches!(&events[..], [Event::Done(Err(Stop::Reported(error)))] if error.contains("logged in")),
            "{events:?}"
        );
        assert_eq!(
            Decoder::default()
                .line(b"nope\n", &mut |_| Ok(()))
                .unwrap_err(),
            "Claude Code printed an invalid selection event"
        );
    }

    #[test]
    fn thinking_starts_are_reported() {
        let thinking = json!({"type": "stream_event", "event": {"type": "content_block_start",
            "content_block": {"type": "thinking", "thinking": ""}}});
        let delta = json!({"type": "stream_event", "event": {"type": "content_block_delta",
            "delta": {"type": "thinking_delta", "thinking": ""}}});
        assert_eq!(decode(&[thinking, delta]), [Event::Thinking]);
    }
}
