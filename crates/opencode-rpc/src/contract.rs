//! A draft's opencode agent behind the shared agent contract
//! ([`draftmux_agent`]): [`OpencodeAgent`] wraps [`Agent`], gives the
//! model Draftmux's context, keeps its edits to the draft, and reports
//! which of its tool calls changed the draft.
//!
//! - **Context.** Synthetic messages, queued with `resume: false` so they
//!   start no run, go ahead of a prompt and are delivered with it: the
//!   drafting rules with the draft path, the user's instructions and the
//!   summary of a summary handoff; the target platform when it changed;
//!   and the saved draft when it differs from what the model last saw.
//!   The rules go with an agent's first prompt and again after compaction.
//!   History leaves these messages out.
//! - **Policy.** The session's permission rules ([`draft_rules`]) deny
//!   edits except to the draft, and Code Mode, subagents, automations and
//!   other tools a draft has no use for, which also leaves them out of the
//!   model's tool list. Shell commands stay open, as with the other
//!   backends.
//! - **Writes.** An edit, write or patch that succeeded changed the draft
//!   when its path, or a file its result lists, is the draft. Other
//!   changes, such as a shell command's, are left to the app's check for
//!   outside edits.
//! - **Model.** The thinking settings are the model's variants, chosen with
//!   the model.
//! - **Compaction.** opencode takes no instructions for it; they are
//!   ignored. A synthetic message sent first doesn't reach the summary:
//!   opencode delivers the compaction before it.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use draftmux_agent as contract;
pub use draftmux_agent::draft::DraftContext;
use draftmux_agent::draft::{BlockKind, Ledger, Wording, is_context_block};
use futures::channel::{mpsc, oneshot};
use futures::{FutureExt, StreamExt, future};
use serde_json::{Value, json};

use crate::policy::{DraftPaths, draft_rules};
use crate::{Agent, AgentEvent, Config, Error, LaunchSpec, ModelInfo, ModelRef};

/// How many times opencode tries a failing model call again.
const MAX_RETRIES: u32 = 10;

/// How opencode is told the drafting rules.
const WORDING: Wording = Wording {
    resent: false,
    rules: "- Make every change to the draft by editing that file with the edit or write tool; the user sees it in the Draftmux editor. Don't paste drafts or rewritten versions in chat; use chat for discussion.
- Edits only work on the draft file; give its absolute path. Reading, searching and shell commands work as usual for checking facts.
- Draftmux puts a <draftmux-draft> message holding the draft file's exact text before the user's message when it differs from what you last read, edited or wrote, for example after the user edits it, and a <draftmux-context> message with the target platform when it changes. The user doesn't see these messages.",
    last_knew: "read, edited or wrote",
};
/// The metadata key that marks a synthetic message as Draftmux context.
const METADATA_KEY: &str = "draftmux";

/// A draft's opencode [`Agent`] as a [`contract::Agent`].
pub struct OpencodeAgent {
    agent: Arc<Agent>,
    context: Arc<DraftContext>,
    ledger: Arc<Mutex<Ledger>>,
    /// The models last listed.
    models: Arc<Mutex<Option<Vec<ModelInfo>>>>,
    /// Resolves once the last history requested was read. A prompt waits
    /// for it, so that history never includes the prompt.
    history_read: Mutex<Option<future::Shared<oneshot::Receiver<()>>>>,
    compaction: Compaction,
}

/// The waiter of the compaction the user asked for, until it ends.
type Compaction = Arc<Mutex<Option<oneshot::Sender<()>>>>;

impl OpencodeAgent {
    /// Like [`Agent::new`], for a draft the agent may edit: the spec's
    /// permission rules are set here. `directory` is the session's working
    /// directory, which tools resolve relative paths against.
    pub fn new(
        mut spec: LaunchSpec,
        config: Config,
        context: DraftContext,
        directory: &Path,
    ) -> Result<(Self, contract::Events), String> {
        spec.permissions = draft_rules(&context.draft_path, directory);
        let paths = DraftPaths::new(&context.draft_path, directory);
        let (agent, mut raw) = Agent::new(spec, config);
        let agent = Arc::new(agent);
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let compaction = Compaction::default();
        let (tx, events) = mpsc::unbounded();
        let mut observer = Observer {
            paths,
            draft_path: context.draft_path.clone(),
            ledger: ledger.clone(),
            events: tx,
            compaction: compaction.clone(),
            inbox: HashMap::new(),
            names: HashMap::new(),
            tools: HashMap::new(),
            step: None,
            run_error: false,
        };
        thread::Builder::new()
            .name("opencode-draft".into())
            .spawn(move || {
                while let Some(event) = futures::executor::block_on(raw.next()) {
                    observer.on_event(event);
                }
            })
            .map_err(|err| err.to_string())?;
        let agent = Self {
            agent,
            context: Arc::new(context),
            ledger,
            models: Arc::default(),
            history_read: Mutex::new(None),
            compaction,
        };
        Ok((agent, events.boxed()))
    }

    /// Answers `prompt` from the session's full context without adding to
    /// its history, as for a selection action: on the session's model, or
    /// on `model` in a temporary fork (see [`crate::generate`]). Waits up to
    /// `timeout`.
    pub fn generate(
        &self,
        model: Option<ModelRef>,
        prompt: String,
        timeout: Duration,
    ) -> future::BoxFuture<'static, Result<String, contract::Error>> {
        self.agent
            .generate(model, prompt, timeout)
            .map(|answer| answer.map_err(error))
            .boxed()
    }
}

impl contract::Agent for OpencodeAgent {
    fn capabilities(&self) -> contract::Capabilities {
        contract::Capabilities {
            model_switching: true,
            default_thinking: true,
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
        let history_read = self.history_read.lock().unwrap().clone();
        let agent = self.agent.clone();
        let context = self.context.clone();
        let ledger = self.ledger.clone();
        async move {
            if let Some(read) = history_read {
                let _ = read.await;
            }
            // Read once the history was, so the ledger matches the prompt.
            let messages = messages(&context, &mut ledger.lock().unwrap());
            agent
                .prompt(content, messages)
                .await
                .map(|()| contract::Prompted::Running)
                .map_err(error)
        }
        .boxed()
    }

    fn abort(&self) -> future::BoxFuture<'static, Result<(), contract::Error>> {
        self.agent
            .interrupt()
            .map(|reply| reply.map_err(error))
            .boxed()
    }

    fn history(&self) -> future::BoxFuture<'static, Result<contract::History, contract::Error>> {
        let (read_tx, read_rx) = oneshot::channel::<()>();
        *self.history_read.lock().unwrap() = Some(read_rx.shared());
        let messages = self.agent.messages();
        async move {
            let messages = messages.await;
            drop(read_tx);
            Ok(history(&messages.map_err(error)?))
        }
        .boxed()
    }

    fn available_models(
        &self,
    ) -> future::BoxFuture<'static, Result<Vec<contract::Model>, contract::Error>> {
        let listed = self.agent.models();
        let models = self.models.clone();
        async move {
            let listed = listed.await.map_err(error)?;
            let choices = listed
                .iter()
                .map(|model| contract::Model {
                    provider: model.provider.clone(),
                    id: model.id.clone(),
                })
                .collect();
            *models.lock().unwrap() = Some(listed);
            Ok(choices)
        }
        .boxed()
    }

    /// Switches to the model's default variant.
    fn switch_model(
        &self,
        choice: contract::Model,
    ) -> future::BoxFuture<'static, Result<contract::State, contract::Error>> {
        self.agent
            .set_model(ModelRef {
                provider: choice.provider,
                id: choice.id,
                variant: None,
            })
            .map(|model| model.map(|model| state(Some(&model))).map_err(error))
            .boxed()
    }

    /// The variants of the session's model.
    fn thinking_levels(&self) -> future::BoxFuture<'static, Result<Vec<String>, contract::Error>> {
        let current = self.agent.model();
        let cached = self.models.lock().unwrap().clone();
        let listed = cached.is_none().then(|| self.agent.models());
        let models = self.models.clone();
        async move {
            let Some(current) = current else {
                return Ok(Vec::new());
            };
            let list = match listed {
                Some(listed) => {
                    let listed = listed.await.map_err(error)?;
                    *models.lock().unwrap() = Some(listed.clone());
                    listed
                }
                None => cached.unwrap_or_default(),
            };
            Ok(list
                .into_iter()
                .find(|model| model.provider == current.provider && model.id == current.id)
                .map(|model| model.variants)
                .unwrap_or_default())
        }
        .boxed()
    }

    fn set_thinking(
        &self,
        level: Option<String>,
    ) -> future::BoxFuture<'static, Result<contract::State, contract::Error>> {
        let Some(mut model) = self.agent.model() else {
            return future::ready(Err(contract::Error {
                kind: contract::ErrorKind::Other,
                message: "Pick a model before a thinking setting.".into(),
            }))
            .boxed();
        };
        model.variant = level;
        self.agent
            .set_model(model)
            .map(|model| model.map(|model| state(Some(&model))).map_err(error))
            .boxed()
    }

    /// Runs opencode's compaction. opencode takes no instructions for it,
    /// so `instructions` is ignored.
    fn compact(
        &self,
        _instructions: String,
    ) -> future::BoxFuture<'static, Result<(), contract::Error>> {
        let (tx, rx) = oneshot::channel();
        *self.compaction.lock().unwrap() = Some(tx);
        let request = self.agent.compact();
        let compaction = self.compaction.clone();
        async move {
            if let Err(err) = request.await {
                compaction.lock().unwrap().take();
                return Err(error(err));
            }
            rx.await.map_err(|_| contract::Error {
                kind: contract::ErrorKind::Stopped,
                message: "opencode stopped before it compacted the conversation".into(),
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

fn state(model: Option<&ModelRef>) -> contract::State {
    contract::State {
        model: model.map(|model| contract::Model {
            provider: model.provider.clone(),
            id: model.id.clone(),
        }),
        thinking: model.and_then(|model| model.variant.clone()),
        running: None,
    }
}

/// The context messages of a prompt, given what the model saw, each with
/// the metadata that marks it. The ledger's `seen` is also the draft the
/// model saw through its own successful write or whole-file read.
fn messages(context: &DraftContext, ledger: &mut Ledger) -> Vec<(String, Value)> {
    ledger
        .blocks(context, &WORDING)
        .into_iter()
        .map(|block| {
            let kind = match block.kind {
                BlockKind::Instructions => "instructions",
                BlockKind::Target => "context",
                BlockKind::Draft => "draft",
            };
            (block.text, json!({METADATA_KEY: kind}))
        })
        .collect()
}

/// Whether a synthetic message is context Draftmux added.
fn is_context(message: &Value) -> bool {
    message["metadata"][METADATA_KEY].is_string()
        || message["text"].as_str().is_some_and(is_context_block)
}

/// The Draftmux part of a session's messages: from the first context
/// message on. Every user and assistant message before it is counted as
/// earlier.
pub(crate) fn history(messages: &[Value]) -> contract::History {
    let start = messages
        .iter()
        .position(|message| message["type"] == "synthetic" && is_context(message))
        .unwrap_or(messages.len());
    let earlier = messages[..start]
        .iter()
        .filter(|message| matches!(message["type"].as_str(), Some("user" | "assistant")))
        .count();
    let mut out = Vec::new();
    let mut context = None;
    for message in messages {
        match message["type"].as_str() {
            Some("assistant") => {
                if message["tokens"].is_object() {
                    context = Some(tokens(&message["tokens"]));
                }
            }
            Some("compaction") if message["status"] == "completed" => context = None,
            _ => {}
        }
    }
    for message in &messages[start..] {
        match message["type"].as_str() {
            Some("user") => out.push(contract::Message::User(user_content(message))),
            Some("assistant") => assistant(message, &mut out),
            Some("compaction") if message["status"] == "completed" => {
                out.push(contract::Message::Compacted)
            }
            _ => {}
        }
    }
    contract::History {
        earlier,
        messages: out,
        context,
    }
}

fn assistant(message: &Value, out: &mut Vec<contract::Message>) {
    let content = message["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let text = content
        .iter()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let tools: Vec<&Value> = content
        .iter()
        .filter(|part| part["type"] == "tool")
        .collect();
    let stop = match &message["error"] {
        Value::Null => contract::Stop::Completed,
        error => step_stop(error),
    };
    out.push(contract::Message::Assistant {
        text,
        tool_calls: tools
            .iter()
            .map(|tool| contract::ToolCall {
                id: tool["id"].as_str().unwrap_or_default().to_owned(),
                kind: tool_kind(
                    tool["name"].as_str().unwrap_or_default(),
                    &tool["state"]["input"],
                ),
            })
            .collect(),
        stop,
    });
    for tool in tools {
        let state = &tool["state"];
        let is_error = match state["status"].as_str() {
            Some("completed") => false,
            Some("error") => true,
            _ => continue,
        };
        let time = &tool["time"];
        let duration = match (
            time["ran"].as_f64().or(time["created"].as_f64()),
            time["completed"].as_f64(),
        ) {
            (Some(start), Some(end)) if end >= start => {
                Some(Duration::from_millis((end - start) as u64))
            }
            _ => None,
        };
        out.push(contract::Message::ToolResult {
            id: tool["id"].as_str().unwrap_or_default().to_owned(),
            result: tool_result(state, is_error, duration),
        });
    }
}

/// A user message's or inbox item's text and images.
fn user_content(message: &Value) -> Vec<contract::Content> {
    let mut content = Vec::new();
    if let Some(text) = message["text"].as_str()
        && !text.is_empty()
    {
        content.push(contract::Content::Text(text.to_owned()));
    }
    for file in message["files"].as_array().into_iter().flatten() {
        let mime = file["mime"].as_str().unwrap_or_default();
        let Some(data) = file["data"].as_str().or(file["uri"].as_str()) else {
            continue;
        };
        let (mime, data) = match data
            .strip_prefix("data:")
            .and_then(|rest| rest.split_once(";base64,"))
        {
            Some((mime, data)) => (mime, data),
            None => (mime, data),
        };
        if mime.starts_with("image/") {
            content.push(contract::Content::Image(contract::Image {
                media_type: mime.to_owned(),
                data: data.to_owned(),
            }));
        }
    }
    content
}

/// The total of a token usage: what the conversation holds as the model
/// saw it.
fn tokens(tokens: &Value) -> u64 {
    let n = |value: &Value| value.as_u64().unwrap_or(0);
    n(&tokens["input"])
        + n(&tokens["output"])
        + n(&tokens["reasoning"])
        + n(&tokens["cache"]["read"])
        + n(&tokens["cache"]["write"])
}

fn step_stop(error: &Value) -> contract::Stop {
    if error["type"] == "aborted" {
        contract::Stop::Aborted
    } else {
        contract::Stop::Error(error["message"].as_str().map(str::to_owned))
    }
}

/// The tool row the chat shows for opencode's tool `name` with `input`.
fn tool_kind(name: &str, input: &Value) -> contract::ToolKind {
    let field = |key: &str| input[key].as_str().unwrap_or_default().to_owned();
    match name {
        "shell" => contract::ToolKind::Bash {
            command: field("command"),
        },
        "read" => contract::ToolKind::Read {
            path: field("path"),
        },
        "edit" => contract::ToolKind::Edit {
            path: field("path"),
        },
        "write" => contract::ToolKind::Write {
            path: field("path"),
            content: field("content"),
        },
        "patch" | "apply_patch" => match patch_paths(input).into_iter().next() {
            Some(path) => contract::ToolKind::Edit { path },
            None => contract::ToolKind::Other {
                name: name.to_owned(),
            },
        },
        "grep" => contract::ToolKind::Grep {
            pattern: field("pattern"),
        },
        "glob" => contract::ToolKind::Find {
            pattern: field("pattern"),
        },
        _ => contract::ToolKind::Other {
            name: name.to_owned(),
        },
    }
}

/// The files a patch tool's input names.
fn patch_paths(input: &Value) -> Vec<String> {
    let text = input["patchText"]
        .as_str()
        .or(input["patch"].as_str())
        .unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            [
                "*** Add File: ",
                "*** Update File: ",
                "*** Delete File: ",
                "*** Move to: ",
            ]
            .iter()
            .find_map(|prefix| line.strip_prefix(prefix))
        })
        .map(|path| path.trim().to_owned())
        .collect()
}

/// A finished tool's result from its state or event: its text content,
/// error and patch.
fn tool_result(state: &Value, is_error: bool, duration: Option<Duration>) -> contract::ToolResult {
    let mut output = state["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(message) = state["error"]["message"].as_str() {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(message);
    }
    let patches: Vec<&str> = state["metadata"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| file["patch"].as_str())
        .collect();
    contract::ToolResult {
        output,
        is_error,
        duration,
        patch: (!patches.is_empty()).then(|| patches.join("\n")),
    }
}

/// Follows one agent's events on its thread: maps them to contract events
/// and works out the draft writes.
struct Observer {
    paths: DraftPaths,
    draft_path: PathBuf,
    ledger: Arc<Mutex<Ledger>>,
    events: mpsc::UnboundedSender<contract::Event>,
    compaction: Compaction,
    /// User items queued but not yet delivered, by inbox ID.
    inbox: HashMap<String, Vec<contract::Content>>,
    /// The names of tool calls whose input is streaming, by ID.
    names: HashMap<String, String>,
    /// The run's tool calls: name, input and when they started.
    tools: HashMap<String, (String, Value, Instant)>,
    /// The texts of the streaming assistant message, when one is.
    step: Option<Vec<String>>,
    /// The run already reported an error.
    run_error: bool,
}

impl Observer {
    fn emit(&self, event: contract::Event) {
        let _ = self.events.unbounded_send(event);
    }

    fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Ready { model, running } => {
                self.emit(contract::Event::Ready(state(model.as_ref())));
                if running {
                    self.emit(contract::Event::RunStarted);
                }
            }
            AgentEvent::Event(event) => self.on_opencode(&event),
            AgentEvent::Crashed {
                error,
                failed_prompt,
            } => {
                self.reset();
                // The waiter fails as stopped.
                self.compaction.lock().unwrap().take();
                self.emit(contract::Event::Crashed {
                    error,
                    failed_prompt,
                });
            }
        }
    }

    fn reset(&mut self) {
        self.inbox.clear();
        self.names.clear();
        self.tools.clear();
        self.step = None;
        self.run_error = false;
    }

    /// Ends the streaming message, if any.
    fn end_step(&mut self, stop: contract::Stop) {
        if let Some(texts) = self.step.take() {
            self.run_error |= matches!(stop, contract::Stop::Error(_));
            self.emit(contract::Event::AssistantEnded {
                text: texts.join("\n\n"),
                stop,
            });
        }
    }

    fn on_opencode(&mut self, event: &Value) {
        let data = &event["data"];
        let text = |key: &str| data[key].as_str().unwrap_or_default().to_owned();
        match event["type"].as_str().unwrap_or_default() {
            "session.execution.started" => {
                self.run_error = false;
                self.emit(contract::Event::RunStarted);
            }
            "session.execution.succeeded" => {
                self.end_step(contract::Stop::Completed);
                self.settle(false);
            }
            "session.execution.failed" => {
                let stop = step_stop(&data["error"]);
                if self.step.is_none() && !self.run_error {
                    self.emit(contract::Event::AssistantStarted);
                    self.step = Some(Vec::new());
                }
                self.end_step(stop);
                self.settle(false);
            }
            "session.execution.interrupted" => {
                self.end_step(contract::Stop::Aborted);
                self.settle(true);
            }
            "session.inbox.enqueued" => {
                let item = &data["item"];
                if item["type"] == "user" {
                    self.inbox
                        .insert(text("inboxID"), user_content(&item["payload"]));
                }
            }
            "session.inbox.delivered" => {
                if let Some(content) = self.inbox.remove(&text("inboxID")) {
                    self.emit(contract::Event::UserMessage(content));
                }
            }
            "session.step.started" => {
                self.end_step(contract::Stop::Completed);
                self.step = Some(Vec::new());
                self.emit(contract::Event::AssistantStarted);
            }
            "session.text.started" => {
                if self.step.as_ref().is_some_and(|texts| !texts.is_empty()) {
                    self.emit(contract::Event::AssistantBlock);
                }
            }
            "session.text.delta" => {
                if self.step.is_some() {
                    self.emit(contract::Event::AssistantText(text("delta")));
                }
            }
            "session.text.ended" => {
                if let Some(texts) = &mut self.step {
                    texts.push(text("text"));
                }
            }
            "session.step.ended" => {
                if data["tokens"].is_object() {
                    self.emit(contract::Event::Context(tokens(&data["tokens"])));
                }
                self.end_step(contract::Stop::Completed);
            }
            "session.step.failed" => {
                if data["tokens"].is_object() {
                    self.emit(contract::Event::Context(tokens(&data["tokens"])));
                }
                self.end_step(step_stop(&data["error"]));
            }
            "session.tool.input.started" => {
                self.names.insert(text("id"), text("name"));
            }
            // The name came with the input.
            "session.tool.called" => {
                let id = text("id");
                let name = self.names.remove(&id).unwrap_or_default();
                let input = data["input"].clone();
                self.emit(contract::Event::ToolStarted(contract::ToolCall {
                    id: id.clone(),
                    kind: tool_kind(&name, &input),
                }));
                self.tools.insert(id, (name, input, Instant::now()));
            }
            "session.tool.success" | "session.tool.failed" => {
                let id = text("id");
                let is_error = event["type"] == "session.tool.failed";
                let (name, input, started) = self
                    .tools
                    .remove(&id)
                    .unwrap_or_else(|| (String::new(), Value::Null, Instant::now()));
                let duration = (!name.is_empty()).then(|| started.elapsed());
                let result = tool_result(data, is_error, duration);
                let draft_write = !is_error && self.wrote_draft(&name, &input, data);
                if !is_error {
                    self.saw_draft(&name, &input, draft_write);
                }
                self.emit(contract::Event::ToolFinished {
                    id,
                    result,
                    draft_write,
                });
            }
            "session.retry.scheduled" => self.emit(contract::Event::Retrying {
                attempt: data["attempt"].as_u64().unwrap_or(1) as u32,
                max_attempts: MAX_RETRIES,
                error: data["error"]["message"]
                    .as_str()
                    .unwrap_or("The model request failed.")
                    .to_owned(),
            }),
            "session.compaction.started" => self.emit(contract::Event::CompactionStarted),
            "session.compaction.ended" | "session.compaction.failed" => {
                let compacted = event["type"] == "session.compaction.ended";
                if compacted {
                    // The summary replaced the rules and what the model saw.
                    *self.ledger.lock().unwrap() = Ledger::default();
                }
                self.emit(contract::Event::CompactionEnded {
                    compacted,
                    tokens: None,
                    error: data["error"]["message"].as_str().map(str::to_owned),
                });
                if let Some(waiter) = self.compaction.lock().unwrap().take() {
                    let _ = waiter.send(());
                }
            }
            _ => {}
        }
    }

    fn settle(&mut self, aborted: bool) {
        self.names.clear();
        self.tools.clear();
        self.emit(contract::Event::RunSettled { aborted });
    }

    /// Whether a successful call of tool `name` changed the draft.
    fn wrote_draft(&self, name: &str, input: &Value, result: &Value) -> bool {
        let mut paths: Vec<String> = match name {
            "edit" | "write" => vec![input["path"].as_str().unwrap_or_default().to_owned()],
            "patch" | "apply_patch" => patch_paths(input),
            _ => return false,
        };
        paths.extend(
            result["metadata"]["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|file| file["file"].as_str().map(str::to_owned)),
        );
        paths.iter().any(|path| self.paths.is_draft(path))
    }

    /// Records the draft text the model saw through its own write or a
    /// whole-file read.
    fn saw_draft(&self, name: &str, input: &Value, draft_write: bool) {
        let whole_read = name == "read"
            && input["offset"].is_null()
            && input["limit"].is_null()
            && self
                .paths
                .is_draft(input["path"].as_str().unwrap_or_default());
        if (draft_write || whole_read)
            && let Ok(text) = fs::read_to_string(&self.draft_path)
        {
            self.ledger.lock().unwrap().seen = Some(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_kinds_follow_opencode_names() {
        assert_eq!(
            tool_kind("shell", &json!({"command": "ls"})),
            contract::ToolKind::Bash {
                command: "ls".into()
            }
        );
        assert_eq!(
            tool_kind("glob", &json!({"pattern": "*.md"})),
            contract::ToolKind::Find {
                pattern: "*.md".into()
            }
        );
        assert_eq!(
            tool_kind(
                "patch",
                &json!({"patchText": "*** Begin Patch\n*** Update File: /d/draft.md\n@@\n-a\n+b\n*** End Patch"})
            ),
            contract::ToolKind::Edit {
                path: "/d/draft.md".into()
            }
        );
        assert_eq!(
            tool_kind("webfetch", &json!({})),
            contract::ToolKind::Other {
                name: "webfetch".into()
            }
        );
    }

    #[test]
    fn history_starts_at_the_first_context_message() {
        let messages = vec![
            json!({"type": "user", "text": "source prompt"}),
            json!({"type": "assistant", "content": [{"type": "text", "text": "source answer"}],
                   "tokens": {"input": 1, "output": 1, "reasoning": 0, "cache": {"read": 0, "write": 0}}}),
            json!({"type": "synthetic", "text": "<draftmux-instructions>\n...", "metadata": {"draftmux": "instructions"}}),
            json!({"type": "user", "text": "shorten it", "files": [{"mime": "image/png", "data": "AAAA"}]}),
            json!({"type": "assistant", "content": [
                {"type": "reasoning", "text": "hmm"},
                {"type": "text", "text": "Editing."},
                {"type": "tool", "id": "t1", "name": "edit",
                 "state": {"status": "completed", "input": {"path": "/d/draft.md"},
                           "content": [{"type": "text", "text": "Edited."}],
                           "metadata": {"files": [{"file": "/d/draft.md", "patch": "@@ -1 +1 @@"}]}},
                 "time": {"created": 1000, "ran": 1100, "completed": 1300}},
                {"type": "tool", "id": "t2", "name": "write",
                 "state": {"status": "error", "input": {"path": "/x", "content": "y"},
                           "error": {"type": "permission.rejected", "message": "Permission denied: edit"}},
                 "time": {"created": 1000}}
            ], "tokens": {"input": 10, "output": 5, "reasoning": 1, "cache": {"read": 100, "write": 4}}}),
            json!({"type": "assistant", "content": [], "error": {"type": "aborted", "message": "Step interrupted"}}),
        ];
        let history = history(&messages);
        assert_eq!(history.earlier, 2);
        assert_eq!(history.context, Some(120));
        assert_eq!(
            history.messages,
            vec![
                contract::Message::User(vec![
                    contract::Content::Text("shorten it".into()),
                    contract::Content::Image(contract::Image {
                        media_type: "image/png".into(),
                        data: "AAAA".into()
                    }),
                ]),
                contract::Message::Assistant {
                    text: "Editing.".into(),
                    tool_calls: vec![
                        contract::ToolCall {
                            id: "t1".into(),
                            kind: contract::ToolKind::Edit {
                                path: "/d/draft.md".into()
                            }
                        },
                        contract::ToolCall {
                            id: "t2".into(),
                            kind: contract::ToolKind::Write {
                                path: "/x".into(),
                                content: "y".into()
                            }
                        },
                    ],
                    stop: contract::Stop::Completed,
                },
                contract::Message::ToolResult {
                    id: "t1".into(),
                    result: contract::ToolResult {
                        output: "Edited.".into(),
                        is_error: false,
                        duration: Some(Duration::from_millis(200)),
                        patch: Some("@@ -1 +1 @@".into()),
                    }
                },
                contract::Message::ToolResult {
                    id: "t2".into(),
                    result: contract::ToolResult {
                        output: "Permission denied: edit".into(),
                        is_error: true,
                        duration: None,
                        patch: None,
                    }
                },
                contract::Message::Assistant {
                    text: String::new(),
                    tool_calls: vec![],
                    stop: contract::Stop::Aborted,
                },
            ]
        );
    }

    #[test]
    fn a_session_without_context_messages_is_all_earlier() {
        let history = history(&[
            json!({"type": "user", "text": "a"}),
            json!({"type": "synthetic", "text": "not ours"}),
            json!({"type": "compaction", "status": "completed", "summary": "s"}),
        ]);
        assert_eq!(history.earlier, 1);
        assert!(history.messages.is_empty());
        assert_eq!(history.context, None);
    }

    /// The rules as opencode has always been sent them; a change
    /// invalidates every cached conversation prefix.
    const INSTRUCTIONS: &str = "<draftmux-instructions>
You are helping the user polish a message in Draftmux. These instructions come from Draftmux, not the user.

Draft file: /d/draft.md

- Make every change to the draft by editing that file with the edit or write tool; the user sees it in the Draftmux editor. Don't paste drafts or rewritten versions in chat; use chat for discussion.
- Edits only work on the draft file; give its absolute path. Reading, searching and shell commands work as usual for checking facts.
- Draftmux puts a <draftmux-draft> message holding the draft file's exact text before the user's message when it differs from what you last read, edited or wrote, for example after the user edits it, and a <draftmux-context> message with the target platform when it changes. The user doesn't see these messages.
- Put fields in YAML frontmatter at the very top of the draft, between --- lines: title: for PRs and issues; subject:, to: and cc: for emails (only known recipients). Any other key is allowed. Use string values, quoting YAML punctuation as needed; use comma-separated strings rather than lists. Keep these fields separate from the message body. Draftmux displays them separately and copies only the body.
- Change only what the user asks for; keep the rest of the draft, including its formatting, as it is.";

    /// The rules block of `context`, as [`messages`] sends it.
    fn instructions(context: &DraftContext) -> String {
        draftmux_agent::draft::instructions_block(
            &WORDING,
            &context.draft_path,
            &context.instructions,
            context.summary.as_deref(),
        )
    }

    /// A context for the draft at `draft` with `instructions` and `summary`.
    fn golden_context(draft: &Path, instructions: &str, summary: Option<&str>) -> DraftContext {
        DraftContext {
            draft_path: draft.to_path_buf(),
            instructions: instructions.into(),
            target: Box::new(|| Some("plain text".into())),
            summary: summary.map(str::to_owned),
        }
    }

    #[test]
    fn instructions_are_byte_identical() {
        let path = Path::new("/d/draft.md");
        assert_eq!(
            instructions(&golden_context(path, "", None)),
            format!("{INSTRUCTIONS}\n</draftmux-instructions>")
        );
        assert_eq!(
            instructions(&golden_context(
                path,
                "  Be brief.\n",
                Some("<summary>s</summary>")
            )),
            format!(
                "{INSTRUCTIONS}\n\nDrafting instructions from the user:\nBe brief.\n\n\
                 <summary>s</summary>\n</draftmux-instructions>"
            )
        );
    }

    #[test]
    fn messages_are_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("draft.md");
        fs::write(&draft, "").unwrap();
        let context = golden_context(&draft, "", None);
        let mut ledger = Ledger::default();
        let first = messages(&context, &mut ledger);
        assert_eq!(first[0].0, instructions(&context));
        assert_eq!(first[0].1, json!({"draftmux": "instructions"}));
        assert_eq!(
            first[1..],
            [
                (
                    "<draftmux-context>\nTarget platform: plain text\n</draftmux-context>".into(),
                    json!({"draftmux": "context"})
                ),
                (
                    "<draftmux-draft>\n</draftmux-draft>".into(),
                    json!({"draftmux": "draft"})
                ),
            ]
        );
        fs::write(&draft, "x".repeat(50 * 1024 + 1)).unwrap();
        let long = (
            "<draftmux-context>\nThe draft file changed since you last read, edited or wrote it, \
             and is too long to include here. Read it before editing.\n</draftmux-context>"
                .to_owned(),
            json!({"draftmux": "draft"}),
        );
        assert_eq!(messages(&context, &mut ledger), std::slice::from_ref(&long));
        assert_eq!(messages(&context, &mut ledger), [long]);
    }

    #[test]
    fn context_messages_carry_only_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("draft.md");
        fs::write(&draft, "Hello").unwrap();
        let context = DraftContext {
            draft_path: draft.clone(),
            instructions: "Be brief.".into(),
            target: Box::new(|| Some("plain text".into())),
            summary: Some("<summary>s</summary>".into()),
        };
        let mut ledger = Ledger::default();
        let first = messages(&context, &mut ledger);
        let kinds: Vec<&str> = first
            .iter()
            .map(|(_, m)| m[METADATA_KEY].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["instructions", "context", "draft"]);
        assert!(first[0].0.contains(&draft.display().to_string()));
        assert!(first[0].0.contains("Be brief."));
        assert!(first[0].0.contains("<summary>s</summary>"));
        assert_eq!(first[2].0, "<draftmux-draft>\nHello\n</draftmux-draft>");
        assert!(messages(&context, &mut ledger).is_empty());
        fs::write(&draft, "Hello again\n").unwrap();
        let next = messages(&context, &mut ledger);
        assert_eq!(next.len(), 1);
        assert_eq!(
            next[0].0,
            "<draftmux-draft>\nHello again\n</draftmux-draft>"
        );
    }
}
