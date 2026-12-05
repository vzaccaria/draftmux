//! The ACP agent process of one session: started on demand, stopped when
//! idle or switched away from, and replaced after a crash.
//!
//! One worker thread owns the process and every piece of state; requests
//! from [`Agent`]'s methods, the agent's messages and its exit all reach it
//! through one channel, so nothing is shared between threads. Requests the
//! agent doesn't answer in time fail, except a prompt, whose answer comes
//! when its turn ends.
//!
//! Starting a process sends `initialize`, then `session/load` for a known
//! session or `session/new`, then each of the [`LaunchSpec::settings`]. The
//! process is ready once all of them were answered; requests made before
//! then wait for it. `session/load` replays the conversation as
//! `session/update`s, which aren't reported.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use draftmux_agent::Content;
use futures::channel::{mpsc as async_mpsc, oneshot};
use serde_json::{Value, json};

use crate::connection::{Connection, Message};
use crate::protocol::{self, ConfigOption, Kind};

/// Builds the command that starts the agent's ACP server, such as
/// `agy acp`, with its environment. The agent sets the working directory.
pub type CommandFactory = Arc<dyn Fn() -> Command + Send + Sync>;

/// Everything needed to start the agent on a session.
#[derive(Clone)]
pub struct LaunchSpec {
    /// The agent's name in messages for the user, such as "Antigravity".
    pub product: String,
    pub command: CommandFactory,
    /// The session's working directory.
    pub cwd: PathBuf,
    /// The session to load; `None` creates one, which later processes then
    /// load.
    pub session: Option<String>,
    /// The session's configuration, set on every new process in order.
    pub settings: Vec<Setting>,
}

/// A configuration option set when a process starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    pub id: String,
    pub value: String,
    /// The process fails to start when the agent refuses it; otherwise the
    /// refusal is logged and the agent's own value stays.
    pub required: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// How long a process with nothing in flight lives on.
    pub idle_timeout: Duration,
    /// How long the agent gets to answer a request other than a prompt.
    pub request_timeout: Duration,
}

/// What the agent reports, in order, across process restarts.
#[derive(Debug)]
pub enum AgentEvent {
    /// A new process is ready on `session_id`, which it `created` rather
    /// than loaded, with these configuration options.
    Ready {
        session_id: String,
        created: bool,
        options: Vec<ConfigOption>,
    },
    /// A prompt was sent: `prompt` is the user's message, without the
    /// context the prompt's [`PromptContext`] added.
    RunStarted { prompt: Vec<Content> },
    /// A live `session/update`'s `update`, unchanged.
    Update(Value),
    /// The agent asks whether a tool call may run. An unanswered request is
    /// rejected when dropped.
    Permission(PermissionRequest),
    /// The prompt's turn ended: `stop_reason` as the agent gave it, or the
    /// error it answered the prompt with. `aborted` says whether it was
    /// cancelled.
    RunSettled {
        stop_reason: Option<String>,
        error: Option<String>,
        aborted: bool,
    },
    /// The process exited or failed without being asked to. `failed_prompt`
    /// is the prompt whose run it interrupted. The next request starts a new
    /// process.
    Crashed {
        error: String,
        failed_prompt: Option<Vec<Content>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A run is going.
    Busy,
    /// The process stopped before answering.
    Stopped,
    /// The agent didn't answer in time.
    Timeout(String),
    /// The agent answered with an error, or couldn't be started.
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Busy => f.write_str("The agent is still working on the last message."),
            Error::Stopped => f.write_str("The agent stopped before answering."),
            Error::Timeout(message) | Error::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

/// Adds context to a prompt when it is sent: given whether it is the
/// process's first prompt, the text blocks to put before the user's
/// message.
pub type PromptContext = Box<dyn FnOnce(bool) -> Vec<String> + Send>;

/// One session's agent. Dropping it kills the process.
pub struct Agent {
    tx: mpsc::Sender<Input>,
}

impl Agent {
    pub fn new(
        spec: LaunchSpec,
        config: Config,
    ) -> (Self, async_mpsc::UnboundedReceiver<AgentEvent>) {
        let (tx, rx) = mpsc::channel();
        let (events_tx, events) = async_mpsc::unbounded();
        let worker = Worker {
            spec,
            config,
            tx: tx.clone(),
            events: events_tx,
            live: None,
            generation: 0,
            blurred: false,
        };
        if let Err(err) = thread::Builder::new()
            .name("acp-agent".into())
            .spawn(move || worker.run(rx))
        {
            eprintln!("acp-rpc: couldn't start the agent's thread: {err}");
        }
        (Self { tx }, events)
    }

    /// Starts the process unless it runs. Fails when it can't be spawned.
    pub fn focus(&self) -> Result<(), Error> {
        let (reply, rx) = mpsc::channel();
        self.send(Input::Focus(reply));
        rx.recv().unwrap_or(Err(Error::Stopped))
    }

    /// Stops the process once nothing is in flight.
    pub fn blur(&self) {
        self.send(Input::Blur);
    }

    /// Stops the process now, without reporting it.
    pub fn stop(&self) {
        self.send(Input::Stop);
    }

    /// Sends `content` as a prompt, with the blocks `context` adds, once the
    /// process is ready. Resolves once it was sent; the run's progress
    /// arrives as events.
    pub fn prompt(
        &self,
        content: Vec<Content>,
        context: Option<PromptContext>,
    ) -> oneshot::Receiver<Result<(), Error>> {
        let (reply, rx) = oneshot::channel();
        self.send(Input::Prompt(Prompt {
            content,
            context,
            reply,
        }));
        rx
    }

    /// Cancels the current run, if any. Its end arrives as
    /// [`AgentEvent::RunSettled`].
    pub fn cancel(&self) -> oneshot::Receiver<Result<(), Error>> {
        let (reply, rx) = oneshot::channel();
        self.send(Input::Cancel(reply));
        rx
    }

    /// Sets configuration option `id` to `value` and keeps it for later
    /// processes. Resolves to the options the agent then reports.
    pub fn set_option(
        &self,
        id: String,
        value: String,
    ) -> oneshot::Receiver<Result<Vec<ConfigOption>, Error>> {
        let (reply, rx) = oneshot::channel();
        self.send(Input::SetOption(SetOption { id, value, reply }));
        rx
    }

    fn send(&self, input: Input) {
        // Fails only once the worker is gone, which drops the replies.
        let _ = self.tx.send(input);
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.send(Input::Drop);
    }
}

/// A permission request from the agent, answered once. Dropping it
/// unanswered rejects the call.
pub struct PermissionRequest {
    /// The request's `params`: `sessionId`, `toolCall` and `options`.
    pub params: Value,
    id: Value,
    generation: u64,
    tx: mpsc::Sender<Input>,
    answered: bool,
}

impl fmt::Debug for PermissionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PermissionRequest")
            .field("id", &self.id)
            .field("params", &self.params)
            .finish()
    }
}

impl PermissionRequest {
    /// Allows the call this once. Never picks an "always" option, which
    /// the agent would keep as a rule. Rejects when there's no such option.
    pub fn allow_once(self) {
        self.choose("allow_once");
    }

    /// Rejects the call this once, or cancels the request when the agent
    /// offers no such option.
    pub fn reject(self) {
        self.choose("reject_once");
    }

    fn choose(mut self, kind: &str) {
        let option = self.params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|option| option["kind"] == kind)
            .and_then(|option| option["optionId"].as_str());
        let outcome = match option {
            Some(id) => json!({"outcome": "selected", "optionId": id}),
            None => json!({"outcome": "cancelled"}),
        };
        self.answer(outcome);
    }

    fn answer(&mut self, outcome: Value) {
        if std::mem::replace(&mut self.answered, true) {
            return;
        }
        let _ = self.tx.send(Input::Respond {
            generation: self.generation,
            id: self.id.clone(),
            result: json!({"outcome": outcome}),
        });
    }
}

impl Drop for PermissionRequest {
    fn drop(&mut self) {
        if !self.answered {
            let reject = self.params["options"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|option| option["kind"] == "reject_once")
                .and_then(|option| option["optionId"].as_str())
                .map(str::to_owned);
            self.answer(match reject {
                Some(id) => json!({"outcome": "selected", "optionId": id}),
                None => json!({"outcome": "cancelled"}),
            });
        }
    }
}

enum Input {
    Focus(mpsc::Sender<Result<(), Error>>),
    Blur,
    Stop,
    Drop,
    Prompt(Prompt),
    Cancel(oneshot::Sender<Result<(), Error>>),
    SetOption(SetOption),
    Respond {
        generation: u64,
        id: Value,
        result: Value,
    },
    Line {
        generation: u64,
        message: Value,
    },
    Exited {
        generation: u64,
        status: String,
        stderr: String,
    },
}

struct Prompt {
    content: Vec<Content>,
    context: Option<PromptContext>,
    reply: oneshot::Sender<Result<(), Error>>,
}

struct SetOption {
    id: String,
    value: String,
    reply: oneshot::Sender<Result<Vec<ConfigOption>, Error>>,
}

/// A request that waits for the process to be ready.
enum Deferred {
    Prompt(Prompt),
    SetOption(SetOption),
}

/// What an answer to one of our requests is for.
enum Pending {
    Initialize,
    NewSession,
    LoadSession,
    StartupOption { id: String, required: bool },
    SetOption(SetOption),
    Prompt,
}

struct Live {
    conn: Connection,
    generation: u64,
    ready: bool,
    session_id: Option<String>,
    created: bool,
    next_id: u64,
    /// Our requests awaiting an answer, with when they time out; a prompt
    /// never does.
    pending: HashMap<u64, (Pending, Option<Instant>)>,
    /// Startup options not yet answered.
    startup_left: usize,
    options: Vec<ConfigOption>,
    deferred: VecDeque<Deferred>,
    run: Option<Run>,
    /// A prompt was sent on this process.
    prompted: bool,
    /// `session/load` is replaying the conversation.
    loading: bool,
    /// The agent's permission requests not answered yet.
    incoming: HashSet<String>,
    last_activity: Instant,
}

struct Run {
    content: Vec<Content>,
    cancelled: bool,
}

struct Worker {
    spec: LaunchSpec,
    config: Config,
    tx: mpsc::Sender<Input>,
    events: async_mpsc::UnboundedSender<AgentEvent>,
    live: Option<Live>,
    generation: u64,
    blurred: bool,
}

impl Worker {
    fn run(mut self, rx: mpsc::Receiver<Input>) {
        loop {
            let input = match self.deadline() {
                Some(deadline) => {
                    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(input) => Some(input),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match rx.recv() {
                    Ok(input) => Some(input),
                    Err(_) => break,
                },
            };
            match input {
                Some(Input::Drop) => break,
                Some(input) => self.handle(input),
                None => self.expire(),
            }
            self.settle_idle();
        }
        if let Some(live) = self.live.take() {
            live.conn.kill();
        }
    }

    fn emit(&self, event: AgentEvent) {
        let _ = self.events.unbounded_send(event);
    }

    /// When the worker must next wake without input: a request's timeout or
    /// the idle timeout.
    fn deadline(&self) -> Option<Instant> {
        let live = self.live.as_ref()?;
        let requests = live.pending.values().filter_map(|(_, deadline)| *deadline);
        let idle = quiescent(live).then(|| live.last_activity + self.config.idle_timeout);
        requests.chain(idle).min()
    }

    fn handle(&mut self, input: Input) {
        if let Some(live) = &mut self.live {
            live.last_activity = Instant::now();
        }
        match input {
            Input::Focus(reply) => {
                self.blurred = false;
                let _ = reply.send(self.ensure_live());
            }
            Input::Blur => self.blurred = true,
            Input::Stop => self.stop(),
            Input::Drop => {}
            Input::Prompt(prompt) => self.prompt(prompt),
            Input::Cancel(reply) => {
                self.cancel();
                let _ = reply.send(Ok(()));
            }
            Input::SetOption(set) => self.set_option(set),
            Input::Respond {
                generation,
                id,
                result,
            } => {
                let Some(live) = self.live.as_mut().filter(|l| l.generation == generation) else {
                    return;
                };
                if live.incoming.remove(&id.to_string()) {
                    let _ = live.conn.send(&protocol::response(&id, result));
                }
            }
            Input::Line {
                generation,
                message,
            } => {
                if self
                    .live
                    .as_ref()
                    .is_some_and(|l| l.generation == generation)
                {
                    self.on_message(message, generation);
                }
            }
            Input::Exited {
                generation,
                status,
                stderr,
            } => {
                if self
                    .live
                    .as_ref()
                    .is_some_and(|l| l.generation == generation)
                {
                    let mut error = format!("{} exited ({status})", self.spec.product);
                    if !stderr.is_empty() {
                        error.push_str(": ");
                        error.push_str(last_lines(&stderr, 10));
                    }
                    self.fail(error, false);
                }
            }
        }
    }

    fn ensure_live(&mut self) -> Result<(), Error> {
        if self.live.is_some() {
            return Ok(());
        }
        self.generation += 1;
        let generation = self.generation;
        let tx = self.tx.clone();
        let mut command = (self.spec.command)();
        command.current_dir(&self.spec.cwd);
        let conn = Connection::spawn("acp", command, move |message| {
            let _ = tx.send(match message {
                Message::Line(message) => Input::Line {
                    generation,
                    message,
                },
                Message::Exited { status, stderr } => Input::Exited {
                    generation,
                    status,
                    stderr,
                },
            });
        })
        .map_err(|err| Error::Failed(format!("Couldn't start {}: {err}", self.spec.product)))?;
        let mut live = Live {
            conn,
            generation,
            ready: false,
            session_id: None,
            created: false,
            next_id: 0,
            pending: HashMap::new(),
            startup_left: 0,
            options: Vec::new(),
            deferred: VecDeque::new(),
            run: None,
            prompted: false,
            loading: false,
            incoming: HashSet::new(),
            last_activity: Instant::now(),
        };
        let timeout = self.config.request_timeout;
        request(
            &mut live,
            "initialize",
            protocol::initialize_params(),
            Pending::Initialize,
            Some(timeout),
        );
        self.live = Some(live);
        Ok(())
    }

    fn prompt(&mut self, prompt: Prompt) {
        if let Err(err) = self.ensure_live() {
            let _ = prompt.reply.send(Err(err));
            return;
        }
        let live = self.live.as_mut().expect("live");
        if !live.ready {
            live.deferred.push_back(Deferred::Prompt(prompt));
            return;
        }
        if live.run.is_some() {
            let _ = prompt.reply.send(Err(Error::Busy));
            return;
        }
        let Prompt {
            content,
            context,
            reply,
        } = prompt;
        let first = !std::mem::replace(&mut live.prompted, true);
        let mut blocks: Vec<Value> = context
            .map(|context| context(first))
            .unwrap_or_default()
            .into_iter()
            .map(|text| json!({"type": "text", "text": text}))
            .collect();
        blocks.extend(protocol::content_blocks(&content));
        let params = json!({"sessionId": live.session_id, "prompt": blocks});
        if !request(live, "session/prompt", params, Pending::Prompt, None) {
            let _ = reply.send(Err(Error::Stopped));
            return;
        }
        live.run = Some(Run {
            content: content.clone(),
            cancelled: false,
        });
        let _ = reply.send(Ok(()));
        self.emit(AgentEvent::RunStarted { prompt: content });
    }

    fn cancel(&mut self) {
        let Some(live) = &mut self.live else {
            return;
        };
        let Some(run) = &mut live.run else {
            return;
        };
        run.cancelled = true;
        let _ = live.conn.send(&protocol::notification(
            "session/cancel",
            json!({"sessionId": live.session_id}),
        ));
        // The protocol asks the client to answer pending permission
        // requests as cancelled.
        for id in live.incoming.drain() {
            if let Ok(id) = serde_json::from_str::<Value>(&id) {
                let _ = live.conn.send(&protocol::response(
                    &id,
                    json!({"outcome": {"outcome": "cancelled"}}),
                ));
            }
        }
    }

    fn set_option(&mut self, set: SetOption) {
        if let Err(err) = self.ensure_live() {
            let _ = set.reply.send(Err(err));
            return;
        }
        let live = self.live.as_mut().expect("live");
        if !live.ready {
            live.deferred.push_back(Deferred::SetOption(set));
            return;
        }
        let params = json!({"sessionId": live.session_id, "configId": set.id, "value": set.value});
        let timeout = Some(self.config.request_timeout);
        request(
            live,
            "session/set_config_option",
            params,
            Pending::SetOption(set),
            timeout,
        );
    }

    fn on_message(&mut self, message: Value, generation: u64) {
        match protocol::kind(&message) {
            Kind::Response(id, result) => {
                let live = self.live.as_mut().expect("live");
                let Some((pending, _)) = live.pending.remove(&id) else {
                    return;
                };
                let result = result.cloned();
                self.on_response(pending, result);
            }
            Kind::Request(id, method, params) => {
                let live = self.live.as_mut().expect("live");
                if method == "session/request_permission" {
                    live.incoming.insert(id.to_string());
                    let request = PermissionRequest {
                        params: params.clone(),
                        id: id.clone(),
                        generation,
                        tx: self.tx.clone(),
                        answered: false,
                    };
                    self.emit(AgentEvent::Permission(request));
                } else {
                    let _ = live.conn.send(&protocol::error_response(
                        id,
                        -32601,
                        &format!("draftmux doesn't offer {method}"),
                    ));
                }
            }
            Kind::Notification("session/update", params) => {
                let live = self.live.as_ref().expect("live");
                if live.loading {
                    return;
                }
                self.emit(AgentEvent::Update(params["update"].clone()));
            }
            Kind::Notification(..) | Kind::Invalid => {}
        }
    }

    fn on_response(&mut self, pending: Pending, result: Result<Value, String>) {
        let product = self.spec.product.clone();
        let timeout = Some(self.config.request_timeout);
        let live = self.live.as_mut().expect("live");
        match pending {
            Pending::Initialize => {
                if let Err(error) = result {
                    return self.fail(format!("{product} didn't start: {error}"), true);
                }
                let mcp: Vec<Value> = Vec::new();
                match &self.spec.session {
                    Some(id) => {
                        live.loading = true;
                        let params =
                            json!({"sessionId": id, "cwd": self.spec.cwd, "mcpServers": mcp});
                        request(live, "session/load", params, Pending::LoadSession, timeout);
                    }
                    None => {
                        let params = json!({"cwd": self.spec.cwd, "mcpServers": mcp});
                        request(live, "session/new", params, Pending::NewSession, timeout);
                    }
                }
            }
            Pending::NewSession | Pending::LoadSession => {
                live.loading = false;
                let loaded = matches!(pending, Pending::LoadSession);
                let result = match result {
                    Ok(result) => result,
                    Err(error) if loaded => {
                        let id = self.spec.session.clone().unwrap_or_default();
                        return self.fail(
                            format!("Couldn't load the {product} conversation {id}: {error}"),
                            true,
                        );
                    }
                    Err(error) => {
                        return self.fail(
                            format!("Couldn't start a {product} conversation: {error}"),
                            true,
                        );
                    }
                };
                let session_id = if loaded {
                    self.spec.session.clone()
                } else {
                    result["sessionId"].as_str().map(str::to_owned)
                };
                let Some(session_id) = session_id else {
                    return self.fail(format!("{product} started no conversation"), true);
                };
                live.session_id = Some(session_id.clone());
                live.created = !loaded;
                live.options = protocol::config_options(&result).unwrap_or_default();
                // Later processes load the session this one created.
                self.spec.session = Some(session_id.clone());
                for setting in &self.spec.settings {
                    let params = json!({
                        "sessionId": session_id,
                        "configId": setting.id,
                        "value": setting.value,
                    });
                    let pending = Pending::StartupOption {
                        id: setting.id.clone(),
                        required: setting.required,
                    };
                    if request(live, "session/set_config_option", params, pending, timeout) {
                        live.startup_left += 1;
                    }
                }
                self.ready_if_started();
            }
            Pending::StartupOption { id, required } => {
                live.startup_left = live.startup_left.saturating_sub(1);
                match result {
                    Ok(result) => {
                        if let Some(options) = protocol::config_options(&result) {
                            live.options = options;
                        }
                    }
                    Err(error) if required => {
                        return self
                            .fail(format!("{product} refused its {id} setting: {error}"), true);
                    }
                    Err(error) => {
                        eprintln!("acp-rpc: {product} refused its {id} setting: {error}");
                    }
                }
                self.ready_if_started();
            }
            Pending::SetOption(set) => match result {
                Ok(result) => {
                    let options = protocol::config_options(&result).unwrap_or_default();
                    if !options.is_empty() {
                        live.options = options.clone();
                    }
                    let settings = &mut self.spec.settings;
                    match settings.iter_mut().find(|s| s.id == set.id) {
                        Some(setting) => setting.value = set.value.clone(),
                        None => settings.push(Setting {
                            id: set.id.clone(),
                            value: set.value.clone(),
                            required: false,
                        }),
                    }
                    let _ = set.reply.send(Ok(options));
                }
                Err(error) => {
                    let _ = set.reply.send(Err(Error::Failed(error)));
                }
            },
            Pending::Prompt => {
                let Some(run) = live.run.take() else {
                    return;
                };
                let (stop_reason, error) = match result {
                    Ok(result) => (result["stopReason"].as_str().map(str::to_owned), None),
                    Err(error) => (None, Some(error)),
                };
                let aborted = run.cancelled || stop_reason.as_deref() == Some("cancelled");
                // Requests the turn left open no longer matter.
                live.incoming.clear();
                self.emit(AgentEvent::RunSettled {
                    stop_reason,
                    error,
                    aborted,
                });
            }
        }
    }

    /// Marks the process ready once its startup requests were answered, and
    /// sends what waited for it.
    fn ready_if_started(&mut self) {
        let live = self.live.as_mut().expect("live");
        if live.ready || live.startup_left > 0 || live.session_id.is_none() {
            return;
        }
        live.ready = true;
        let event = AgentEvent::Ready {
            session_id: live.session_id.clone().unwrap_or_default(),
            created: live.created,
            options: live.options.clone(),
        };
        let deferred = std::mem::take(&mut live.deferred);
        self.emit(event);
        for request in deferred {
            match request {
                Deferred::Prompt(prompt) => self.prompt(prompt),
                Deferred::SetOption(set) => self.set_option(set),
            }
        }
    }

    /// A request timed out: a failed startup stops the process; any other
    /// request fails.
    fn expire(&mut self) {
        let product = self.spec.product.clone();
        let Some(live) = &mut self.live else {
            return;
        };
        let now = Instant::now();
        let expired: Vec<u64> = live
            .pending
            .iter()
            .filter(|(_, (_, deadline))| deadline.is_some_and(|deadline| deadline <= now))
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            let Some(live) = &mut self.live else {
                return;
            };
            let Some((pending, _)) = live.pending.remove(&id) else {
                continue;
            };
            match pending {
                Pending::SetOption(set) => {
                    let _ = set.reply.send(Err(Error::Timeout(format!(
                        "{product} didn't answer in time"
                    ))));
                }
                Pending::Prompt => {}
                Pending::StartupOption { .. }
                | Pending::Initialize
                | Pending::NewSession
                | Pending::LoadSession => {
                    return self.fail(
                        format!("{product} didn't answer in time while starting"),
                        true,
                    );
                }
            }
        }
    }

    /// Stops a quiescent process that was blurred or idled out.
    fn settle_idle(&mut self) {
        let Some(live) = &self.live else {
            return;
        };
        if quiescent(live)
            && (self.blurred || live.last_activity.elapsed() >= self.config.idle_timeout)
        {
            self.stop();
        }
    }

    /// Stops the process without reporting it; whatever waited on it fails.
    fn stop(&mut self) {
        let Some(mut live) = self.live.take() else {
            return;
        };
        fail_requests(&mut live, || Error::Stopped);
        if let Some(session_id) = live.session_id.clone()
            && live.ready
        {
            // Ends the session's work in the agent before stdin closes.
            let id = live.next_id + 1;
            let _ = live.conn.send(&protocol::request(
                id,
                "session/close",
                json!({"sessionId": session_id}),
            ));
        }
        live.conn.stop();
    }

    /// The process failed with `error`: it is killed, a waiting prompt
    /// fails with the error, and otherwise the failure is reported as a
    /// crash. `starting` says it failed to start rather than exited.
    fn fail(&mut self, error: String, starting: bool) {
        let Some(mut live) = self.live.take() else {
            return;
        };
        let mut reported = false;
        for request in std::mem::take(&mut live.deferred) {
            match request {
                Deferred::Prompt(prompt) => {
                    reported = true;
                    let _ = prompt.reply.send(Err(Error::Failed(error.clone())));
                }
                Deferred::SetOption(set) => {
                    let _ = set.reply.send(Err(Error::Stopped));
                }
            }
        }
        fail_requests(&mut live, || Error::Stopped);
        let run = live.run.take();
        if starting {
            live.conn.kill();
        } else {
            drop(live);
        }
        if run.is_some() || !reported {
            self.emit(AgentEvent::Crashed {
                error,
                failed_prompt: run.map(|run| run.content),
            });
        }
    }
}

/// Sends request `method` with `params`, remembering what its answer is
/// for. Returns whether it was queued.
fn request(
    live: &mut Live,
    method: &str,
    params: Value,
    pending: Pending,
    timeout: Option<Duration>,
) -> bool {
    live.next_id += 1;
    let id = live.next_id;
    if live
        .conn
        .send(&protocol::request(id, method, params))
        .is_err()
    {
        return false;
    }
    live.pending.insert(
        id,
        (pending, timeout.map(|timeout| Instant::now() + timeout)),
    );
    true
}

/// Fails every reply `live` holds with `error()`.
fn fail_requests(live: &mut Live, error: impl Fn() -> Error) {
    for (pending, _) in live.pending.drain().map(|(_, pending)| pending) {
        if let Pending::SetOption(set) = pending {
            let _ = set.reply.send(Err(error()));
        }
    }
    for request in live.deferred.drain(..) {
        match request {
            Deferred::Prompt(prompt) => {
                let _ = prompt.reply.send(Err(error()));
            }
            Deferred::SetOption(set) => {
                let _ = set.reply.send(Err(error()));
            }
        }
    }
}

/// Whether nothing is in flight on the process.
fn quiescent(live: &Live) -> bool {
    live.ready
        && live.run.is_none()
        && live.deferred.is_empty()
        && live.incoming.is_empty()
        && live.pending.is_empty()
}

/// The last `n` lines of `text`.
fn last_lines(text: &str, n: usize) -> &str {
    let mut start = text.len();
    for _ in 0..n {
        match text[..start].rfind('\n') {
            Some(at) => start = at,
            None => return text,
        }
    }
    text[start..].trim_start_matches('\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_lines_keeps_the_tail() {
        assert_eq!(last_lines("a\nb\nc", 2), "b\nc");
        assert_eq!(last_lines("a\nb", 5), "a\nb");
        assert_eq!(last_lines("", 1), "");
    }
}
