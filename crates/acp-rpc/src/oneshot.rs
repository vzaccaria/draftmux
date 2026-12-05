//! One-off prompts, such as selection actions, each in a new session of
//! its own: the agent starts, creates the session and applies its
//! settings, runs one prompt with every tool call rejected, and then the
//! session is closed, the process stopped and, when a [`OneshotSpec`]
//! says how, the session deleted through the agent's own command.
//!
//! The agent runs the turn on its own setup; only the prompt says what the
//! call is about.
//!
//! A started [`Oneshot`] runs through the [`draftmux_agent::generation`]
//! contract, which its session updates and stop reason are decoded for. A
//! cancelled one returns once the agent has had a moment to end the turn,
//! and is stopped and its session deleted in the background.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use draftmux_agent::generation::{self, Cancelled, Event, Failure, Stop, Usage};
use serde_json::{Value, json};

use crate::agent::Setting;
use crate::connection::{Connection, Message};
use crate::protocol::{self, Kind};

/// How long the agent gets to answer each startup request.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a closed session's process gets to exit before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// How long a cancelled prompt gets to end before the process is killed.
const CANCEL_GRACE: Duration = Duration::from_secs(2);
/// How long the command that deletes the session may run.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Builds the command that deletes session `id`.
pub type Cleanup = Box<dyn FnOnce(&str) -> Command + Send>;

pub struct OneshotSpec {
    /// The agent's name for messages, such as "Antigravity".
    pub product: String,
    /// The agent's ACP server.
    pub command: Command,
    pub cwd: std::path::PathBuf,
    /// The session's configuration, set in order before the prompt. A
    /// required one the agent refuses fails the call.
    pub settings: Vec<Setting>,
    /// Deletes the session afterwards; none leaves it to the agent.
    pub cleanup: Option<Cleanup>,
}

/// How a prompt ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub stop_reason: Option<String>,
    /// The prompt result's `usage`, as the agent reported it.
    pub usage: Value,
}

/// An agent started for one prompt. It gets its session ready in the
/// background while the caller works out the prompt; dropping it stops the
/// agent and deletes the session.
pub struct Oneshot {
    product: String,
    conn: Option<Connection>,
    exited: Arc<AtomicBool>,
    /// The session and the agent's messages once it is ready.
    ready: Option<mpsc::Receiver<Result<Ready, String>>>,
    session: Option<String>,
    rx: Option<mpsc::Receiver<Message>>,
    cleanup: Option<Cleanup>,
    started: Instant,
}

struct Ready {
    session: String,
    rx: mpsc::Receiver<Message>,
}

impl Oneshot {
    pub fn start(spec: OneshotSpec) -> Result<Self, String> {
        let OneshotSpec {
            product,
            mut command,
            cwd,
            settings,
            cleanup,
        } = spec;
        let (tx, rx) = mpsc::channel();
        let exited = Arc::new(AtomicBool::new(false));
        command.current_dir(&cwd);
        let tx = Mutex::new(tx);
        let flag = exited.clone();
        let conn = Connection::spawn("acp-oneshot", command, move |message| {
            if matches!(message, Message::Exited { .. }) {
                flag.store(true, Ordering::Relaxed);
            }
            let _ = tx.lock().unwrap().send(message);
        })
        .map_err(|err| format!("Couldn't start {product}: {err}"))?;
        let writer = Writer::of(&conn);
        let (ready_tx, ready) = mpsc::channel();
        let name = product.clone();
        thread::Builder::new()
            .name("acp-oneshot-start".into())
            .spawn(move || {
                let _ = ready_tx.send(startup(&name, &writer, rx, &cwd, &settings));
            })
            .map_err(|err| err.to_string())?;
        Ok(Self {
            product,
            conn: Some(conn),
            exited,
            ready: Some(ready),
            session: None,
            rx: None,
            cleanup,
            started: Instant::now(),
        })
    }

    /// Whether the agent has exited, so it can't take the prompt.
    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::Relaxed)
    }

    /// When the agent was started.
    pub fn started(&self) -> Instant {
        self.started
    }

    /// Runs `prompt` once the session is ready, passing each
    /// `session/update`'s `update` to `on_update`. Every permission request
    /// is rejected. Fails after `timeout`, or soon after `cancel` is set.
    pub fn run(
        mut self,
        prompt: &str,
        timeout: Duration,
        cancel: &AtomicBool,
        mut on_update: impl FnMut(&Value),
    ) -> Result<Reply, String> {
        let deadline = Instant::now() + timeout;
        let product = self.product.clone();
        let ready = self.ready.take().expect("run once");
        let ready = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            match ready.recv_timeout(Duration::from_millis(50)) {
                Ok(ready) => break ready?,
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!("{product} didn't start in time"));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("{product} stopped while starting"));
                }
            }
        };
        self.session = Some(ready.session.clone());
        let rx = self.rx.insert(ready.rx);
        let conn = self.conn.as_ref().expect("live until dropped");
        const PROMPT: u64 = 100;
        let blocks = [json!({"type": "text", "text": prompt})];
        let params = json!({"sessionId": ready.session, "prompt": blocks});
        conn.send(&protocol::request(PROMPT, "session/prompt", params))
            .map_err(|err| format!("Couldn't talk to {product}: {err}"))?;
        let mut cancelled_at: Option<Instant> = None;
        loop {
            let now = Instant::now();
            if cancel.load(Ordering::Relaxed) && cancelled_at.is_none() {
                cancelled_at = Some(now);
                let _ = conn.send(&protocol::notification(
                    "session/cancel",
                    json!({"sessionId": ready.session}),
                ));
            }
            if cancelled_at.is_some_and(|at| now >= at + CANCEL_GRACE) {
                return Err("Cancelled".into());
            }
            if now >= deadline {
                return Err(format!("{product} didn't answer in time"));
            }
            let message = match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Message::Line(message)) => message,
                Ok(Message::Exited { status, stderr }) => {
                    return Err(exit_error(&product, &status, &stderr));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("{product} stopped before answering"));
                }
            };
            match protocol::kind(&message) {
                Kind::Response(PROMPT, result) => {
                    if cancelled_at.is_some() {
                        return Err("Cancelled".into());
                    }
                    let result = result.map_err(|error| format!("{product}: {error}"))?;
                    return Ok(Reply {
                        stop_reason: result["stopReason"].as_str().map(str::to_owned),
                        usage: result["usage"].clone(),
                    });
                }
                Kind::Request(id, method, params) => answer(conn, id, method, params),
                Kind::Notification("session/update", params) => on_update(&params["update"]),
                _ => {}
            }
        }
    }
}

impl Drop for Oneshot {
    /// Closes the session, stops the agent and deletes the session, in the
    /// background.
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else {
            return;
        };
        let session = self.session.take();
        let rx = self.rx.take();
        let ready = self.ready.take();
        let cleanup = self.cleanup.take();
        let product = self.product.clone();
        let exited = self.exited.clone();
        let finish = move || {
            // A session still starting is known once its startup ends.
            let (session, rx) = match (session, rx, ready) {
                (Some(session), rx, _) => (Some(session), rx),
                (None, _, Some(ready)) => match ready.recv_timeout(STARTUP_TIMEOUT) {
                    Ok(Ok(ready)) => (Some(ready.session), Some(ready.rx)),
                    _ => (None, None),
                },
                (None, rx, None) => (None, rx),
            };
            if let Some(session) = &session {
                let _ = conn.send(&protocol::request(
                    900,
                    "session/close",
                    json!({"sessionId": session}),
                ));
                wait_for(rx.as_ref(), |message| {
                    matches!(protocol::kind(message), Kind::Response(900, _))
                });
            }
            conn.stop();
            let deadline = Instant::now() + EXIT_GRACE * 3;
            while !exited.load(Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if let (Some(session), Some(cleanup)) = (session, cleanup) {
                clean(&product, cleanup(&session), &session);
            }
        };
        if let Err(err) = thread::Builder::new()
            .name("acp-oneshot-stop".into())
            .spawn(finish)
        {
            eprintln!("acp-rpc: couldn't stop the one-off agent: {err}");
        }
    }
}

impl generation::Started for Oneshot {
    fn exited(&mut self) -> bool {
        Oneshot::exited(self)
    }

    /// The first error from `on_event` stops the events; the turn still
    /// runs to its end, and the request fails with that error.
    fn run(
        self: Box<Self>,
        prompt: &str,
        timeout: Duration,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event) -> Result<(), String>,
    ) -> Result<(), Failure> {
        let mut decoder = Decoder::default();
        let mut failed = None;
        let reply = Oneshot::run(*self, prompt, timeout, cancel, |update| {
            if failed.is_none()
                && let Err(err) = decoder.update(update, on_event)
            {
                failed = Some(err);
            }
        });
        let error = match (reply, failed) {
            (_, Some(err)) | (Err(err), None) => err,
            (Ok(reply), None) => return decoder.end(&reply, on_event).map_err(Failure::Failed),
        };
        Err(Failure::of(error, cancel, Cancelled::Stopping))
    }
}

/// A turn's `session/update`s and its end as [`Event`]s.
#[derive(Default)]
struct Decoder {
    /// A reply has started.
    replied: bool,
    /// The last update was a thought chunk.
    thinking: bool,
}

impl Decoder {
    /// A tool call starts the reply over: the text before it was
    /// commentary.
    fn update(
        &mut self,
        update: &Value,
        emit: &mut dyn FnMut(Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let kind = update["sessionUpdate"].as_str();
        let thinking = kind == Some("agent_thought_chunk");
        if thinking && !self.thinking {
            emit(Event::Thinking)?;
        }
        self.thinking = thinking;
        match kind {
            Some("agent_message_chunk") => {
                if !self.replied {
                    self.replied = true;
                    emit(Event::Reset)?;
                }
                match update["content"]["text"].as_str() {
                    Some(text) => emit(Event::Text(text.to_owned())),
                    None => Ok(()),
                }
            }
            Some("tool_call") => {
                self.replied = true;
                emit(Event::Reset)
            }
            _ => Ok(()),
        }
    }

    /// How the turn ended; its text is what was streamed.
    fn end(
        &self,
        reply: &Reply,
        emit: &mut dyn FnMut(Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let usage = &reply.usage;
        emit(Event::Usage(usage["inputTokens"].is_u64().then(|| {
            let count = |key: &str| usage[key].as_u64().unwrap_or(0);
            Usage {
                input: count("inputTokens"),
                cache_read: count("cachedReadTokens"),
                cache_write: count("cachedWriteTokens"),
                output: count("outputTokens"),
            }
        })))?;
        emit(Event::Done(match reply.stop_reason.as_deref() {
            Some("end_turn") => Ok(None),
            Some("max_tokens") => Err(Stop::Truncated),
            Some("cancelled") => Err(Stop::Cancelled),
            Some("refusal") => Err(Stop::Refused),
            _ => Err(Stop::Unfinished),
        }))
    }
}

type SendFn = dyn Fn(&Value) -> std::io::Result<()> + Send;

/// Queues lines on a connection from another thread.
struct Writer(Box<SendFn>);

impl Writer {
    fn of(conn: &Connection) -> Self {
        let sender = conn.sender();
        Writer(Box::new(move |message| sender(message)))
    }
}

/// Sends `initialize`, `session/new` and the settings one after another.
/// Permission requests can't come before a prompt; any request is answered.
fn startup(
    product: &str,
    writer: &Writer,
    rx: mpsc::Receiver<Message>,
    cwd: &std::path::Path,
    settings: &[Setting],
) -> Result<Ready, String> {
    let call = |id: u64, method: &str, params: Value| -> Result<Value, String> {
        (writer.0)(&protocol::request(id, method, params))
            .map_err(|err| format!("Couldn't talk to {product}: {err}"))?;
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = match rx.recv_timeout(left) {
                Ok(Message::Line(message)) => message,
                Ok(Message::Exited { status, stderr }) => {
                    return Err(exit_error(product, &status, &stderr));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!("{product} didn't answer {method} in time"));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("{product} stopped while starting"));
                }
            };
            match protocol::kind(&message) {
                Kind::Response(answered, result) if answered == id => {
                    return result
                        .cloned()
                        .map_err(|error| format!("{product}: {error}"));
                }
                Kind::Request(request, method, _) => {
                    let _ = (writer.0)(&protocol::error_response(
                        request,
                        -32601,
                        &format!("draftmux doesn't offer {method}"),
                    ));
                }
                _ => {}
            }
        }
    };
    call(1, "initialize", protocol::initialize_params())?;
    let mcp: Vec<Value> = Vec::new();
    let created = call(2, "session/new", json!({"cwd": cwd, "mcpServers": mcp}))?;
    let session = created["sessionId"]
        .as_str()
        .ok_or_else(|| format!("{product} started no conversation"))?
        .to_owned();
    for (n, setting) in settings.iter().enumerate() {
        let params = json!({"sessionId": session, "configId": setting.id, "value": setting.value});
        match call(3 + n as u64, "session/set_config_option", params) {
            Ok(_) => {}
            Err(error) if setting.required => {
                return Err(format!(
                    "{product} refused its {} setting: {error}",
                    setting.id
                ));
            }
            Err(error) => eprintln!(
                "acp-rpc: {product} refused its {} setting: {error}",
                setting.id
            ),
        }
    }
    Ok(Ready { session, rx })
}

/// Answers the agent's request: a permission request is rejected, anything
/// else isn't offered.
fn answer(conn: &Connection, id: &Value, method: &str, params: &Value) {
    let response = if method == "session/request_permission" {
        let reject = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|option| option["kind"] == "reject_once")
            .and_then(|option| option["optionId"].as_str());
        let outcome = match reject {
            Some(id) => json!({"outcome": "selected", "optionId": id}),
            None => json!({"outcome": "cancelled"}),
        };
        protocol::response(id, json!({"outcome": outcome}))
    } else {
        protocol::error_response(id, -32601, &format!("draftmux doesn't offer {method}"))
    };
    let _ = conn.send(&response);
}

/// Waits up to [`EXIT_GRACE`] for a message `done` accepts.
fn wait_for(rx: Option<&mpsc::Receiver<Message>>, done: impl Fn(&Value) -> bool) {
    let Some(rx) = rx else {
        return;
    };
    let deadline = Instant::now() + EXIT_GRACE;
    while let Ok(message) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        match message {
            Message::Line(message) if done(&message) => return,
            Message::Line(_) => {}
            Message::Exited { .. } => return,
        }
    }
}

/// Runs `command`, which deletes `session`, logging a failure.
fn clean(product: &str, mut command: Command, session: &str) {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let child = match draftmux_process::spawn(&mut command) {
        Ok((child, group)) => (child, group),
        Err(err) => {
            eprintln!("acp-rpc: couldn't delete {product} conversation {session}: {err}");
            return;
        }
    };
    let (mut child, group) = child;
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return,
            Ok(Some(status)) => {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
                }
                eprintln!(
                    "acp-rpc: deleting {product} conversation {session} failed ({status}): {}",
                    stderr.trim()
                );
                return;
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Ok(None) | Err(_) => {
                group.kill();
                eprintln!("acp-rpc: deleting {product} conversation {session} timed out");
                return;
            }
        }
    }
}

fn exit_error(product: &str, status: &str, stderr: &str) -> String {
    let tail: Vec<&str> = stderr.lines().rev().take(10).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    if tail.is_empty() {
        format!("{product} exited ({status})")
    } else {
        format!("{product} exited ({status}): {}", tail.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(updates: &[Value], reply: Option<Reply>) -> Vec<Event> {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        let mut emit = |event| {
            events.push(event);
            Ok(())
        };
        for update in updates {
            decoder.update(update, &mut emit).unwrap();
        }
        if let Some(reply) = reply {
            decoder.end(&reply, &mut emit).unwrap();
        }
        events
    }

    fn chunk(kind: &str, text: &str) -> Value {
        json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
    }

    #[test]
    fn a_tool_call_starts_the_reply_over_and_thoughts_count_once_per_run() {
        let events = decode(
            &[
                chunk("agent_thought_chunk", "hmm"),
                chunk("agent_thought_chunk", "more"),
                chunk("agent_message_chunk", "Let me look."),
                json!({"sessionUpdate": "tool_call", "toolCallId": "1"}),
                chunk("agent_thought_chunk", "again"),
                chunk("agent_message_chunk", "fin"),
                chunk("agent_message_chunk", "al"),
            ],
            Some(Reply {
                stop_reason: Some("end_turn".into()),
                usage: json!({"inputTokens": 4, "cachedReadTokens": 5,
                    "cachedWriteTokens": 6, "outputTokens": 7}),
            }),
        );
        let text = |text: &str| Event::Text(text.into());
        assert_eq!(
            events,
            [
                Event::Thinking,
                Event::Reset,
                text("Let me look."),
                Event::Reset,
                Event::Thinking,
                text("fin"),
                text("al"),
                Event::Usage(Some(Usage {
                    input: 4,
                    cache_read: 5,
                    cache_write: 6,
                    output: 7,
                })),
                Event::Done(Ok(None)),
            ]
        );
    }

    #[test]
    fn stop_reasons_other_than_the_turn_s_end_have_no_text() {
        for (reason, stop) in [
            (Some("max_tokens"), Stop::Truncated),
            (Some("cancelled"), Stop::Cancelled),
            (Some("refusal"), Stop::Refused),
            (Some("max_turn_requests"), Stop::Unfinished),
            (None, Stop::Unfinished),
        ] {
            let reply = Reply {
                stop_reason: reason.map(str::to_owned),
                usage: Value::Null,
            };
            assert_eq!(
                decode(&[], Some(reply)),
                [Event::Usage(None), Event::Done(Err(stop))]
            );
        }
    }
}
