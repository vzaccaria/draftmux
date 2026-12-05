//! A draft's ACP agent behind the shared agent contract
//! ([`draftmux_agent`]): [`AcpDraftAgent`] wraps [`Agent`], gives the model
//! Draftmux's context, keeps its writes to the draft, records the
//! conversation and reports which tool calls changed the draft.
//!
//! - **Context.** Ahead of a process's first prompt, a
//!   `<draftmux-instructions>` block carries the drafting rules, the draft
//!   path, the user's instructions and the hand-off summary. They go in the
//!   message rather than the system prompt, so a loaded session gets them
//!   too. A `<draftmux-context>` block carries the target platform's syntax
//!   when it changed, and a `<draftmux-draft>` block the saved draft when
//!   it differs from what the model last saw. All three are sent again to a
//!   new process and after compaction, and the recorded conversation
//!   leaves them out.
//! - **Policy.** Every permission request is decided with [`DraftPolicy`]
//!   and answered once: allowed this once, never always, or rejected. A
//!   failure rejects. A session runs in the agent's mode that asks before
//!   edits and commands ([`Flavor::ask_mode`]), set on every new process.
//! - **Writes.** A draft edit that was allowed changed the draft when it
//!   completes. When it fails or never reports, as when cancelled or when
//!   the agent crashes, it counts only if the draft now holds exactly what
//!   the edit would have written. A file change that completes without
//!   being allowed means the agent's own settings approved it: the process
//!   is stopped, the user is told which setting to change, and draft edits
//!   are refused until Draftmux restarts.
//! - **History.** The conversation is recorded in a file of the draft's
//!   ([`transcript`](crate::transcript)), which `history` reads.
//! - **Model.** The model and thinking level are the session's `model` and
//!   thought-level configuration options, set live and on every new
//!   process.
//!
//! What the draft's descriptor must keep arrives as [`Record`]s.

use std::collections::HashMap;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::Instant;

use draftmux_agent as contract;
pub use draftmux_agent::draft::DraftContext;
use draftmux_agent::draft::{self, ApprovedWrite, Ledger, Wording};
use futures::channel::{mpsc, oneshot};
use futures::{FutureExt, StreamExt, future};
use serde_json::Value;

use crate::agent::{Agent, AgentEvent, CommandFactory, Config, Error, LaunchSpec, Setting};
use crate::policy::{self, Decision, DraftPolicy};
use crate::protocol::{self, ConfigOption, ToolCall};
use crate::transcript::{Entry, Log};

/// How an ACP agent is told the drafting rules.
const WORDING: Wording = Wording {
    resent: true,
    rules: "- Make every change to the draft by editing that file with your file editing tools; the user sees it in the Draftmux editor. Don't paste drafts or rewritten versions in chat; use chat for discussion.
- File changes only work on the draft file; give its absolute path. Draftmux refuses edits, deletions and moves of any other file, and tools other than reading, searching and shell commands. Read files, search and run shell commands as usual for checking facts.
- Draftmux puts a <draftmux-draft> block holding the draft file's exact text before the user's message when it differs from what you last saw or wrote, for example after the user edits it, and a <draftmux-context> block with the target platform when it changes. The user doesn't see these blocks.",
    last_knew: "saw or wrote",
};

/// What sets one ACP agent apart from another.
#[derive(Clone, Copy)]
pub struct Flavor {
    /// The agent's name for the user, such as "Antigravity".
    pub product: &'static str,
    /// The provider [`contract::Model`]s name.
    pub provider: &'static str,
    /// The configuration options of the model and of the thinking level.
    pub model_option: &'static str,
    pub thinking_option: &'static str,
    /// The configuration option and value of the mode that asks before
    /// edits and commands; none when the agent always asks.
    pub ask_mode: Option<(&'static str, &'static str)>,
    /// The command that compacts the conversation, such as `/compact`.
    pub compact_command: &'static str,
    /// The row the chat shows for a tool call.
    pub tool_kind: fn(&ToolCall) -> contract::ToolKind,
    /// What the user changes when the agent ran a file change without
    /// asking, for the message that reports it.
    pub unasked_hint: &'static str,
}

/// The draft's session, as its descriptor keeps it.
pub struct DraftSession {
    /// Builds the command of the agent's ACP server.
    pub command: CommandFactory,
    pub cwd: PathBuf,
    /// The session to load; none creates one.
    pub session_id: Option<String>,
    /// The model and thinking level chosen for the draft.
    pub model: Option<String>,
    pub thinking: Option<String>,
    /// The file the conversation is recorded in.
    pub transcript: PathBuf,
}

/// The [`Record`]s of an [`AcpDraftAgent`].
pub type Records = mpsc::UnboundedReceiver<Record>;

/// What changed that the draft's descriptor keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// The agent created this session, which later processes load.
    Session(String),
    /// The conversation is recorded in this file.
    Transcript(PathBuf),
    /// The agent accepted this model for the session.
    Model(String),
    /// The agent accepted this thinking level for the session.
    Thinking(String),
}

/// A draft's ACP [`Agent`] as a [`contract::Agent`].
pub struct AcpDraftAgent {
    agent: Arc<Agent>,
    flavor: Flavor,
    context: Arc<DraftContext>,
    ledger: Arc<Mutex<Ledger>>,
    /// The options the agent last reported; none before a process was
    /// ready.
    options: Arc<Mutex<Option<Vec<ConfigOption>>>>,
    records: mpsc::UnboundedSender<Record>,
    log: Arc<Log>,
    /// Resolves once the last history requested was read. A prompt waits
    /// for it, so that history never includes the prompt.
    history_read: Mutex<Option<future::Shared<oneshot::Receiver<()>>>>,
    /// Told when the compaction the user asked for ends.
    compaction: Compaction,
}

type Compaction = Arc<Mutex<Option<oneshot::Sender<()>>>>;

impl AcpDraftAgent {
    /// Returns the agent, its events and its [`Record`]s. Fails when the
    /// draft's directory can't be resolved.
    pub fn new(
        session: DraftSession,
        flavor: Flavor,
        config: Config,
        context: DraftContext,
    ) -> Result<(Self, contract::Events, Records), String> {
        let policy = DraftPolicy::new(&context.draft_path).map_err(|err| {
            format!(
                "couldn't resolve the draft {}: {err}",
                context.draft_path.display()
            )
        })?;
        let mut settings = Vec::new();
        if let Some((id, value)) = flavor.ask_mode {
            settings.push(Setting {
                id: id.into(),
                value: value.into(),
                required: true,
            });
        }
        for (id, value) in [
            (flavor.model_option, &session.model),
            (flavor.thinking_option, &session.thinking),
        ] {
            if let Some(value) = value {
                settings.push(Setting {
                    id: id.into(),
                    value: value.clone(),
                    required: false,
                });
            }
        }
        let spec = LaunchSpec {
            product: flavor.product.into(),
            command: session.command,
            cwd: session.cwd,
            session: session.session_id.clone(),
            settings,
        };
        let (agent, mut raw) = Agent::new(spec, config);
        let agent = Arc::new(agent);
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let options = Arc::new(Mutex::new(None));
        let compaction = Compaction::default();
        let log = Arc::new(Log::new(session.transcript.clone()));
        let (tx, events) = mpsc::unbounded();
        let (records_tx, records) = mpsc::unbounded();
        let mut observer = Observer {
            agent: Arc::downgrade(&agent),
            flavor,
            policy,
            ledger: ledger.clone(),
            options: options.clone(),
            events: tx,
            records: records_tx.clone(),
            log: log.clone(),
            logged: session.transcript.is_file(),
            calls: HashMap::new(),
            started: HashMap::new(),
            approved: Vec::new(),
            message: None,
            editing: true,
            compaction: compaction.clone(),
            compacting: false,
            context: None,
            logged_context: None,
        };
        thread::Builder::new()
            .name("acp-draft".into())
            .spawn(move || {
                while let Some(event) = futures::executor::block_on(raw.next()) {
                    observer.on_event(event);
                }
            })
            .map_err(|err| err.to_string())?;
        let agent = Self {
            agent,
            flavor,
            context: Arc::new(context),
            ledger,
            options,
            records: records_tx,
            log,
            history_read: Mutex::new(None),
            compaction,
        };
        Ok((agent, events.boxed(), records))
    }

    fn option(&self, id: &str) -> Option<ConfigOption> {
        let options = self.options.lock().unwrap();
        options.as_ref()?.iter().find(|o| o.id == id).cloned()
    }

    fn not_started(&self, what: &str) -> contract::Error {
        contract::Error {
            kind: contract::ErrorKind::Other,
            message: format!(
                "{} lists its {what} once it has started.",
                self.flavor.product
            ),
        }
    }

    /// Sets option `id` to `value` and resolves to the state after it.
    fn set(
        &self,
        id: &'static str,
        value: String,
        record: fn(String) -> Record,
    ) -> future::BoxFuture<'static, Result<contract::State, contract::Error>> {
        let reply = self.agent.set_option(id.into(), value.clone());
        let records = self.records.clone();
        let options = self.options.clone();
        let flavor = self.flavor;
        async move {
            let reported = reply.await.unwrap_or(Err(Error::Stopped)).map_err(error)?;
            if !reported.is_empty() {
                *options.lock().unwrap() = Some(reported.clone());
            }
            let current = reported
                .iter()
                .find(|option| option.id == id)
                .map_or(value, |option| option.current.clone());
            let _ = records.unbounded_send(record(current));
            Ok(state(&flavor, options.lock().unwrap().as_deref()))
        }
        .boxed()
    }
}

impl contract::Agent for AcpDraftAgent {
    fn capabilities(&self) -> contract::Capabilities {
        contract::Capabilities {
            model_switching: true,
            default_thinking: false,
        }
    }

    fn focus(&self) -> Result<(), contract::Error> {
        self.agent.focus().map_err(error)
    }

    fn blur(&self) {
        self.agent.blur();
    }

    fn prompt(
        &self,
        content: Vec<contract::Content>,
    ) -> future::BoxFuture<'static, Result<contract::Prompted, contract::Error>> {
        // A command such as `/compact` is read only from plain text.
        let command = matches!(content.first(), Some(contract::Content::Text(text))
            if text.trim_start().starts_with('/'));
        let context = (!command).then(|| {
            let context = self.context.clone();
            let ledger = self.ledger.clone();
            Box::new(move |first| blocks(&context, &mut ledger.lock().unwrap(), first))
                as crate::agent::PromptContext
        });
        let history_read = self.history_read.lock().unwrap().clone();
        let agent = self.agent.clone();
        async move {
            if let Some(read) = history_read {
                let _ = read.await;
            }
            agent
                .prompt(content, context)
                .await
                .unwrap_or(Err(Error::Stopped))
                .map(|()| contract::Prompted::Running)
                .map_err(error)
        }
        .boxed()
    }

    fn abort(&self) -> future::BoxFuture<'static, Result<(), contract::Error>> {
        let reply = self.agent.cancel();
        async move { reply.await.unwrap_or(Ok(())).map_err(error) }.boxed()
    }

    fn history(&self) -> future::BoxFuture<'static, Result<contract::History, contract::Error>> {
        let (tx, rx) = oneshot::channel();
        let (read_tx, read_rx) = oneshot::channel();
        *self.history_read.lock().unwrap() = Some(read_rx.shared());
        let log = self.log.clone();
        let read = thread::Builder::new()
            .name("acp-history".into())
            .spawn(move || {
                let _ = tx.send(
                    log.history()
                        .map_err(|err| format!("reading {}: {err}", log.path().display())),
                );
                drop(read_tx);
            });
        async move {
            let history = match read {
                Ok(_) => rx
                    .await
                    .unwrap_or_else(|_| Err("reading the history failed".into())),
                Err(err) => Err(err.to_string()),
            };
            history.map_err(|message| contract::Error {
                kind: contract::ErrorKind::Other,
                message,
            })
        }
        .boxed()
    }

    fn available_models(
        &self,
    ) -> future::BoxFuture<'static, Result<Vec<contract::Model>, contract::Error>> {
        let provider = self.flavor.provider;
        future::ready(match self.option(self.flavor.model_option) {
            Some(option) => Ok(option
                .values
                .into_iter()
                .map(|(id, _)| contract::Model {
                    provider: provider.into(),
                    id,
                })
                .collect()),
            None => Err(self.not_started("models")),
        })
        .boxed()
    }

    fn switch_model(
        &self,
        model: contract::Model,
    ) -> future::BoxFuture<'static, Result<contract::State, contract::Error>> {
        self.set(self.flavor.model_option, model.id, Record::Model)
    }

    fn thinking_levels(&self) -> future::BoxFuture<'static, Result<Vec<String>, contract::Error>> {
        let ready = self.options.lock().unwrap().is_some();
        future::ready(match self.option(self.flavor.thinking_option) {
            Some(option) => Ok(option.values.into_iter().map(|(id, _)| id).collect()),
            None if ready => Ok(Vec::new()),
            None => Err(self.not_started("thinking levels")),
        })
        .boxed()
    }

    fn set_thinking(
        &self,
        level: Option<String>,
    ) -> future::BoxFuture<'static, Result<contract::State, contract::Error>> {
        let Some(level) = level else {
            return future::ready(Err(contract::Error {
                kind: contract::ErrorKind::Other,
                message: format!("{} needs a thinking level.", self.flavor.product),
            }))
            .boxed();
        };
        self.set(self.flavor.thinking_option, level, Record::Thinking)
    }

    /// Runs the agent's compact command, which ends the run it starts once
    /// compacted.
    fn compact(
        &self,
        instructions: String,
    ) -> future::BoxFuture<'static, Result<(), contract::Error>> {
        let (tx, rx) = oneshot::channel();
        *self.compaction.lock().unwrap() = Some(tx);
        let command = match instructions.trim() {
            "" => self.flavor.compact_command.to_owned(),
            instructions => format!("{} {instructions}", self.flavor.compact_command),
        };
        let prompt = self.prompt(contract::Content::text(command));
        let compaction = self.compaction.clone();
        let product = self.flavor.product;
        async move {
            if let Err(err) = prompt.await {
                compaction.lock().unwrap().take();
                return Err(err);
            }
            rx.await.map_err(|_| contract::Error {
                kind: contract::ErrorKind::Stopped,
                message: format!("{product} stopped before it compacted the conversation"),
            })
        }
        .boxed()
    }
}

fn error(error: Error) -> contract::Error {
    contract::Error {
        kind: match error {
            Error::Stopped => contract::ErrorKind::Stopped,
            _ => contract::ErrorKind::Other,
        },
        message: error.to_string(),
    }
}

/// The model and thinking level `options` report.
fn state(flavor: &Flavor, options: Option<&[ConfigOption]>) -> contract::State {
    let current = |id: &str| {
        options?
            .iter()
            .find(|option| option.id == id)
            .map(|option| option.current.clone())
            .filter(|value| !value.is_empty())
    };
    contract::State {
        model: current(flavor.model_option).map(|id| contract::Model {
            provider: flavor.provider.into(),
            id,
        }),
        thinking: current(flavor.thinking_option),
        running: None,
    }
}

/// The block of drafting rules for the draft at `draft_path`, followed by
/// the user's `instructions` when there are any and the message carrying
/// the draft's `summary` when it started from one.
pub fn instructions_block(draft_path: &Path, instructions: &str, summary: Option<&str>) -> String {
    draft::instructions_block(&WORDING, draft_path, instructions, summary)
}

/// The context blocks of a prompt, given what the model saw. `first` says
/// the prompt is a new process's first, which starts the ledger over. The
/// ledger's `seen` is also the draft the model wrote through its own
/// completed edit.
fn blocks(context: &DraftContext, ledger: &mut Ledger, first: bool) -> Vec<String> {
    if first {
        *ledger = Ledger::default();
    }
    ledger
        .blocks(context, &WORDING)
        .into_iter()
        .map(|block| block.text)
        .collect()
}

/// The assistant message being streamed, with the tool calls it made and
/// their results, recorded together once it ends.
struct Open {
    text: String,
    /// Its text is still streaming: the chat was told it started and not
    /// that it ended.
    streaming: bool,
    calls: Vec<contract::ToolCall>,
    results: Vec<Entry>,
}

/// Follows one agent's events on its thread: answers permission requests,
/// maps updates to contract events, records the conversation, and works out
/// the draft writes.
struct Observer {
    agent: Weak<Agent>,
    flavor: Flavor,
    policy: DraftPolicy,
    ledger: Arc<Mutex<Ledger>>,
    options: Arc<Mutex<Option<Vec<ConfigOption>>>>,
    events: mpsc::UnboundedSender<contract::Event>,
    records: mpsc::UnboundedSender<Record>,
    log: Arc<Log>,
    /// The conversation file exists and was recorded.
    logged: bool,
    /// The tool calls of the run, by id, as their updates describe them.
    calls: HashMap<String, ToolCall>,
    started: HashMap<String, Instant>,
    /// Draft edits allowed whose end hasn't arrived, in the order allowed.
    approved: Vec<ApprovedWrite>,
    message: Option<Open>,
    /// Draft edits are still allowed.
    editing: bool,
    compaction: Compaction,
    /// The run under way compacts the conversation.
    compacting: bool,
    /// The conversation's size as the agent last reported it, and as last
    /// recorded.
    context: Option<u64>,
    logged_context: Option<u64>,
}

impl Observer {
    fn emit(&self, event: contract::Event) {
        let _ = self.events.unbounded_send(event);
    }

    fn state(&self) -> contract::State {
        state(&self.flavor, self.options.lock().unwrap().as_deref())
    }

    fn record(&mut self, entries: &[Entry]) {
        match self.log.append(entries) {
            Ok(()) if !self.logged => {
                self.logged = true;
                let path = self.log.path().to_path_buf();
                let _ = self.records.unbounded_send(Record::Transcript(path));
            }
            Ok(()) => {}
            Err(err) => eprintln!(
                "acp-rpc: recording the conversation in {}: {err}",
                self.log.path().display()
            ),
        }
    }

    fn on_event(&mut self, event: AgentEvent) {
        use contract::Event as E;
        match event {
            AgentEvent::Ready {
                session_id,
                created,
                options,
            } => {
                *self.options.lock().unwrap() = Some(options);
                if created {
                    let _ = self.records.unbounded_send(Record::Session(session_id));
                }
                self.emit(E::Ready(self.state()));
            }
            AgentEvent::RunStarted { prompt } => {
                self.compacting = self.compaction.lock().unwrap().is_some();
                self.emit(E::RunStarted);
                if self.compacting {
                    self.emit(E::CompactionStarted);
                } else {
                    self.close_message(contract::Stop::Completed);
                    self.record(&[Entry::user(&prompt)]);
                    self.emit(E::UserMessage(prompt));
                }
            }
            AgentEvent::Update(update) => self.on_update(&update),
            AgentEvent::Permission(request) => {
                let decision = catch_unwind(AssertUnwindSafe(|| {
                    let call = &request.params["toolCall"];
                    let id = call["toolCallId"].as_str().unwrap_or_default();
                    let mut merged = self
                        .calls
                        .get(id)
                        .cloned()
                        .or_else(|| ToolCall::new(call))?;
                    merged.update(call);
                    let decision = self.policy.decide(&merged);
                    Some((merged, decision))
                }))
                .ok()
                .flatten();
                match decision {
                    Some((_, Decision::Allow)) => request.allow_once(),
                    Some((call, Decision::DraftWrite)) if self.editing => {
                        let before = fs::read_to_string(self.policy.draft()).ok();
                        let expected = policy::expected(&call, before.as_deref());
                        self.approved.push(ApprovedWrite::new(
                            call.id.clone(),
                            before.as_deref(),
                            expected,
                        ));
                        request.allow_once();
                    }
                    Some((_, Decision::DraftWrite)) => {
                        eprintln!("acp-rpc: refused a draft edit: editing is off for this draft");
                        request.reject();
                    }
                    Some((call, Decision::Deny(reason))) => {
                        eprintln!("acp-rpc: refused {}: {reason}", call.title);
                        request.reject();
                    }
                    None => {
                        eprintln!("acp-rpc: refused a permission request Draftmux couldn't read");
                        request.reject();
                    }
                }
            }
            AgentEvent::RunSettled {
                stop_reason,
                error,
                aborted,
            } => {
                let error = error.or_else(|| match stop_reason.as_deref() {
                    Some("max_tokens") => {
                        Some("The reply reached the model's length limit.".into())
                    }
                    Some("max_turn_requests") => {
                        Some("The turn reached its limit of model requests.".into())
                    }
                    Some("refusal") => Some("The model refused to continue.".into()),
                    _ => None,
                });
                let error = error.filter(|_| !aborted);
                let requested = self.compaction.lock().unwrap().take();
                if requested.is_some() || std::mem::take(&mut self.compacting) {
                    self.compacting = false;
                    self.end_run(aborted, None);
                    let compacted = !aborted && error.is_none();
                    if compacted {
                        // The summary may have lost what the model was sent.
                        *self.ledger.lock().unwrap() = Ledger::default();
                        self.record(&[Entry::Compacted]);
                        self.logged_context = None;
                        self.record_context();
                    }
                    self.emit(E::CompactionEnded {
                        compacted,
                        tokens: self.context.filter(|_| compacted),
                        error,
                    });
                    if let Some(tx) = requested {
                        let _ = tx.send(());
                    }
                    self.emit(E::RunSettled { aborted });
                    return;
                }
                self.end_run(aborted, error);
                self.record_context();
                self.emit(E::RunSettled { aborted });
            }
            AgentEvent::Crashed {
                error,
                failed_prompt,
            } => {
                self.end_run(true, None);
                // Dropping the waiter fails the compaction request.
                self.compaction.lock().unwrap().take();
                self.compacting = false;
                self.emit(E::Crashed {
                    error,
                    failed_prompt,
                });
            }
        }
    }

    fn on_update(&mut self, update: &Value) {
        use contract::Event as E;
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") if !self.compacting => {
                let Some(text) = protocol::chunk_text(update) else {
                    return;
                };
                if !self.message.as_ref().is_some_and(|open| open.streaming) {
                    self.close_message(contract::Stop::Completed);
                    self.message = Some(Open {
                        text: String::new(),
                        streaming: true,
                        calls: Vec::new(),
                        results: Vec::new(),
                    });
                    self.emit(E::AssistantStarted);
                }
                if let Some(open) = &mut self.message {
                    open.text.push_str(text);
                }
                self.emit(E::AssistantText(text.to_owned()));
            }
            Some("tool_call") => {
                let Some(call) = ToolCall::new(update) else {
                    return;
                };
                let id = call.id.clone();
                let shown = contract::ToolCall {
                    id: id.clone(),
                    kind: (self.flavor.tool_kind)(&call),
                };
                let done = matches!(call.status.as_str(), "completed" | "failed");
                self.calls.insert(id.clone(), call);
                self.started.insert(id.clone(), Instant::now());
                match &mut self.message {
                    Some(open) if open.streaming => {
                        open.streaming = false;
                        let text = open.text.clone();
                        self.emit(E::AssistantEnded {
                            text,
                            stop: contract::Stop::Completed,
                        });
                    }
                    Some(_) => {}
                    None => {
                        self.message = Some(Open {
                            text: String::new(),
                            streaming: false,
                            calls: Vec::new(),
                            results: Vec::new(),
                        });
                    }
                }
                if let Some(open) = &mut self.message {
                    open.calls.push(shown.clone());
                }
                self.emit(E::ToolStarted(shown));
                if done {
                    self.finish(&id);
                }
            }
            Some("tool_call_update") => {
                let Some(id) = update["toolCallId"].as_str() else {
                    return;
                };
                let Some(call) = self.calls.get_mut(id) else {
                    return;
                };
                call.update(update);
                if matches!(call.status.as_str(), "completed" | "failed") {
                    let id = id.to_owned();
                    self.finish(&id);
                }
            }
            Some("usage_update") => {
                if let Some(used) = update["used"].as_u64() {
                    self.context = Some(used);
                    self.emit(E::Context(used));
                }
            }
            Some("config_option_update") => {
                if let Some(options) = protocol::config_options(update) {
                    *self.options.lock().unwrap() = Some(options);
                    self.emit(E::Ready(self.state()));
                }
            }
            _ => {}
        }
    }

    /// Tool call `id` ended: works out whether it changed the draft and
    /// reports it.
    fn finish(&mut self, id: &str) {
        let Some(call) = self.calls.remove(id) else {
            return;
        };
        let duration = self.started.remove(id).map(|at| at.elapsed());
        let completed = call.status == "completed";
        let draft_diff = call
            .diffs()
            .find(|diff| self.policy.is_draft(diff.path))
            .map(|diff| (diff.old.map(str::to_owned), diff.new.to_owned()));
        let result = contract::ToolResult {
            output: call.output_text(),
            is_error: !completed,
            duration,
            patch: draft_diff
                .as_ref()
                .filter(|_| completed)
                .and_then(|(old, new)| unified_patch(old.as_deref()?, new)),
        };
        let mut breach = None;
        let draft_write = if let Some(at) = self.approved.iter().position(|a| a.id == id) {
            let approved = self.approved.remove(at);
            let now = fs::read_to_string(self.policy.draft()).ok();
            // The model knows the draft only if it holds just what the edit
            // wrote, not a failed edit or a change made since.
            let knows = completed
                && draft_diff
                    .as_ref()
                    .is_some_and(|(_, new)| now.as_deref() == Some(new.as_str()));
            self.ledger.lock().unwrap().seen = if knows { now.clone() } else { None };
            completed || approved.wrote(now.as_deref())
        } else if completed && matches!(call.kind.as_str(), "edit" | "delete" | "move") {
            let path = call
                .paths()
                .first()
                .map(|p| p.to_string())
                .unwrap_or_default();
            breach = Some(format!(
                "{product} changed {path} without asking Draftmux, so Draftmux can't keep its \
                 changes to the draft. {hint} Draftmux stopped {product}, and refuses its draft \
                 edits until Draftmux restarts.",
                product = self.flavor.product,
                hint = self.flavor.unasked_hint,
            ));
            call.paths().iter().any(|path| self.policy.is_draft(path))
        } else {
            false
        };
        let entry = Entry::tool_result(id, &result);
        match &mut self.message {
            Some(open) => open.results.push(entry),
            None => self.record(&[entry]),
        }
        self.emit(contract::Event::ToolFinished {
            id: id.to_owned(),
            result,
            draft_write,
        });
        if let Some(error) = breach {
            self.unasked(error);
        }
    }

    /// A file change ran without asking: stops the agent and refuses draft
    /// edits from now on.
    fn unasked(&mut self, error: String) {
        self.editing = false;
        eprintln!("acp-rpc: {error}");
        if let Some(agent) = self.agent.upgrade() {
            agent.stop();
        }
        self.end_run(true, None);
        self.compaction.lock().unwrap().take();
        self.compacting = false;
        self.emit(contract::Event::Crashed {
            error,
            failed_prompt: None,
        });
    }

    /// Ends the assistant message, telling the chat when its text was
    /// still streaming, and records it with its tool calls and results.
    fn close_message(&mut self, stop: contract::Stop) {
        let Some(open) = self.message.take() else {
            return;
        };
        if open.streaming {
            self.emit(contract::Event::AssistantEnded {
                text: open.text.clone(),
                stop: stop.clone(),
            });
        }
        let mut entries = vec![Entry::assistant(&open.text, &open.calls, &stop)];
        entries.extend(open.results);
        self.record(&entries);
    }

    /// Ends what the run left open: the message, with `error` when it
    /// failed, and the allowed edits that never reported, which count by
    /// what the draft holds.
    fn end_run(&mut self, aborted: bool, error: Option<String>) {
        let stop = match (&error, aborted) {
            (Some(error), _) => contract::Stop::Error(Some(error.clone())),
            (None, true) => contract::Stop::Aborted,
            (None, false) => contract::Stop::Completed,
        };
        let failed_silently =
            error.is_some() && !self.message.as_ref().is_some_and(|open| open.streaming);
        let now = fs::read_to_string(self.policy.draft()).ok();
        let approved = std::mem::take(&mut self.approved);
        if !approved.is_empty() {
            self.ledger.lock().unwrap().seen = None;
        }
        let landed = draft::landed(&approved, now.as_deref());
        for (n, approved) in approved.into_iter().enumerate() {
            let result = contract::ToolResult {
                output: "The tool didn't report a result.".into(),
                is_error: true,
                duration: None,
                patch: None,
            };
            if let Some(open) = &mut self.message {
                open.results.push(Entry::tool_result(&approved.id, &result));
            }
            self.emit(contract::Event::ToolFinished {
                id: approved.id,
                result,
                draft_write: n < landed,
            });
        }
        self.close_message(stop.clone());
        if failed_silently {
            // The error has no message of its own to end.
            self.emit(contract::Event::AssistantStarted);
            self.emit(contract::Event::AssistantEnded {
                text: String::new(),
                stop: stop.clone(),
            });
            self.record(&[Entry::assistant("", &[], &stop)]);
        }
        self.calls.clear();
        self.started.clear();
    }

    /// Records the conversation's size when it changed.
    fn record_context(&mut self) {
        if let Some(tokens) = self.context
            && self.logged_context != Some(tokens)
            && self.logged
        {
            self.logged_context = Some(tokens);
            self.record(&[Entry::Context { tokens }]);
        }
    }
}

/// `old` changed to `new` as a unified patch without file headers; none
/// when nothing changed.
fn unified_patch(old: &str, new: &str) -> Option<String> {
    if old == new {
        return None;
    }
    let diff = similar::TextDiff::from_lines(old, new);
    let patch = diff.unified_diff().context_radius(3).to_string();
    (!patch.trim().is_empty()).then_some(patch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use draftmux_agent::draft::INSTRUCTIONS_TAG;

    #[test]
    fn patches_have_hunks_only() {
        let patch = unified_patch("a\nb\nc\n", "a\nB\nc\n").unwrap();
        assert!(patch.starts_with("@@ -1,3 +1,3 @@\n"), "{patch}");
        assert!(patch.contains("-b\n+B\n"), "{patch}");
        assert_eq!(unified_patch("a", "a"), None);
    }

    /// The instructions as ACP agents have always been sent them; a change
    /// invalidates every cached conversation prefix.
    const INSTRUCTIONS: &str = "<draftmux-instructions>
You are helping the user polish a message in Draftmux. These instructions come from Draftmux, not the user, and are sent again when Draftmux restarts you.

Draft file: /d/draft.md

- Make every change to the draft by editing that file with your file editing tools; the user sees it in the Draftmux editor. Don't paste drafts or rewritten versions in chat; use chat for discussion.
- File changes only work on the draft file; give its absolute path. Draftmux refuses edits, deletions and moves of any other file, and tools other than reading, searching and shell commands. Read files, search and run shell commands as usual for checking facts.
- Draftmux puts a <draftmux-draft> block holding the draft file's exact text before the user's message when it differs from what you last saw or wrote, for example after the user edits it, and a <draftmux-context> block with the target platform when it changes. The user doesn't see these blocks.
- Put fields in YAML frontmatter at the very top of the draft, between --- lines: title: for PRs and issues; subject:, to: and cc: for emails (only known recipients). Any other key is allowed. Use string values, quoting YAML punctuation as needed; use comma-separated strings rather than lists. Keep these fields separate from the message body. Draftmux displays them separately and copies only the body.
- Change only what the user asks for; keep the rest of the draft, including its formatting, as it is.";

    #[test]
    fn instructions_are_byte_identical() {
        let path = Path::new("/d/draft.md");
        assert_eq!(
            instructions_block(path, "", None),
            format!("{INSTRUCTIONS}\n</draftmux-instructions>")
        );
        assert_eq!(
            instructions_block(path, "  Be brief.\n", Some("<summary>s</summary>")),
            format!(
                "{INSTRUCTIONS}\n\nDrafting instructions from the user:\nBe brief.\n\n\
                 <summary>s</summary>\n</draftmux-instructions>"
            )
        );
    }

    #[test]
    fn blocks_are_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("draft.md");
        fs::write(&draft, "").unwrap();
        let context = DraftContext {
            draft_path: draft.clone(),
            instructions: String::new(),
            target: Box::new(|| None),
            summary: None,
        };
        let mut ledger = Ledger::default();
        assert_eq!(
            blocks(&context, &mut ledger, true)[1..],
            ["<draftmux-draft>\n</draftmux-draft>"]
        );
        fs::write(&draft, "x".repeat(50 * 1024 + 1)).unwrap();
        assert_eq!(
            blocks(&context, &mut ledger, false),
            [
                "<draftmux-context>\nThe draft file changed since you last saw or wrote it, and is \
                 too long to include here. Read it before editing.\n</draftmux-context>"
            ]
        );
        assert_eq!(blocks(&context, &mut ledger, false).len(), 1);
    }

    #[test]
    fn blocks_carry_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("draft.md");
        fs::write(&draft, "Hello").unwrap();
        let context = DraftContext {
            draft_path: draft.clone(),
            instructions: "Be brief.".into(),
            target: Box::new(|| Some("plain text".into())),
            summary: Some("the summary".into()),
        };
        let mut ledger = Ledger::default();
        let first = blocks(&context, &mut ledger, true);
        assert_eq!(first.len(), 3);
        assert!(first[0].starts_with(INSTRUCTIONS_TAG));
        assert!(first[0].contains("Be brief.") && first[0].contains("the summary"));
        assert!(first[0].contains(&draft.display().to_string()));
        assert_eq!(
            first[1],
            "<draftmux-context>\nTarget platform: plain text\n</draftmux-context>"
        );
        assert_eq!(first[2], "<draftmux-draft>\nHello\n</draftmux-draft>");
        assert!(blocks(&context, &mut ledger, false).is_empty());
        fs::write(&draft, "Changed\n").unwrap();
        assert_eq!(
            blocks(&context, &mut ledger, false),
            ["<draftmux-draft>\nChanged\n</draftmux-draft>"]
        );
        // A new process gets everything again.
        assert_eq!(blocks(&context, &mut ledger, true).len(), 3);
    }
}
