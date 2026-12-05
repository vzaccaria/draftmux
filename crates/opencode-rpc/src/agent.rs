//! The opencode server of one session: started on demand, stopped when
//! idle or switched away from, and replaced after a crash. Requests run on
//! threads of their own and fail after the request timeout, so a stuck
//! server still goes idle.

use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak, mpsc as std_mpsc};
use std::thread;
use std::time::{Duration, Instant};

use draftmux_agent::Content;
use futures::FutureExt;
use futures::channel::{mpsc, oneshot};
use futures::future::BoxFuture;
use serde_json::{Value, json};

use crate::http::{self, Client};
use crate::policy::Rule;
use crate::server::{self, Address, Server};
use crate::{Error, ModelRef};

/// Builds the base command for the opencode executable, with the
/// environment and working directory it should run with. The agent adds
/// `serve --stdio --port 0` and the server password.
pub type CommandFactory = Arc<dyn Fn() -> Command + Send + Sync>;

/// Everything needed to serve a session.
pub struct LaunchSpec {
    pub command: CommandFactory,
    /// The session's ID (`ses_...`).
    pub session: String,
    /// Rules set on the session each time a server starts, replacing the
    /// session's own. opencode layers them over its agent's rules and the
    /// last matching rule wins. Empty leaves the session's rules alone.
    pub permissions: Vec<Rule>,
    /// Archives the session at start and after each prompt, which would
    /// restore it, so opencode's session lists leave it out.
    pub archived: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// How long the server may stay idle before it is stopped.
    pub idle_timeout: Duration,
    /// How long a request may take.
    pub request_timeout: Duration,
    /// How long a server may take to print its address and subscribe.
    pub startup_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(10 * 60),
            request_timeout: Duration::from_secs(60),
            startup_timeout: Duration::from_secs(30),
        }
    }
}

/// What the agent reports, in order, across server restarts.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// A new server is serving the session: its model, and whether a run
    /// was already under way, as after a resumed execution.
    Ready {
        model: Option<ModelRef>,
        running: bool,
    },
    /// One of the session's events, as opencode sent it: `type` and `data`.
    Event(Value),
    /// The server exited or its event stream broke without being asked to.
    /// `failed_prompt` is the prompt whose run it interrupted. The next
    /// request starts a new server.
    Crashed {
        error: String,
        failed_prompt: Option<Vec<Content>>,
    },
}

/// One session's opencode server. Contract for the app:
///
/// - Call [`Agent::focus`] when the draft is selected and [`Agent::blur`]
///   when switching away. Requests start the server when it isn't running.
/// - Dropping the agent stops the server.
///
/// Permission requests the session's rules leave to the user are
/// rejected: nobody is there to answer them.
pub struct Agent {
    shared: Arc<Shared>,
}

struct Shared {
    spec: LaunchSpec,
    config: Config,
    events: mpsc::UnboundedSender<AgentEvent>,
    inner: Mutex<Inner>,
    /// Wakes the timer and the requests waiting for a server.
    changed: Condvar,
}

#[derive(Default)]
struct Inner {
    /// Increments per server, so a replaced server's late events are
    /// ignored.
    generation: u64,
    live: Option<Live>,
    /// Why the server of this generation failed to start.
    failed: Option<(u64, String)>,
    /// The model last reported or switched to.
    model: Option<ModelRef>,
}

struct Live {
    generation: u64,
    server: Option<Server>,
    /// Set once the server is ready.
    client: Option<Client>,
    /// Events that arrived before the server was ready.
    early: Vec<Value>,
    /// Between `session.execution.started` and its end.
    running: bool,
    turn: Option<Turn>,
    /// Requests under way.
    pending: usize,
    stop_when_quiescent: bool,
    last_activity: Instant,
}

/// A prompt the app sent. It is in flight until opencode rejects it or the
/// run it started settles.
struct Turn {
    content: Vec<Content>,
    /// The prompt was accepted.
    accepted: bool,
    /// A run started since it was sent. No run is under way when a prompt
    /// is sent, so it is the prompt's.
    started: bool,
}

impl Live {
    fn quiescent(&self) -> bool {
        self.client.is_some() && !self.running && self.turn.is_none() && self.pending == 0
    }

    /// Follows the run state.
    fn observe(&mut self, event: &Value) {
        match event["type"].as_str().unwrap_or_default() {
            "session.execution.started" => {
                self.running = true;
                if let Some(turn) = &mut self.turn {
                    turn.started = true;
                }
            }
            "session.execution.succeeded"
            | "session.execution.failed"
            | "session.execution.interrupted" => {
                self.running = false;
                self.turn.take_if(|turn| turn.accepted || turn.started);
            }
            _ => {}
        }
        self.last_activity = Instant::now();
    }
}

impl Agent {
    /// Nothing starts until [`Agent::focus`] or a request. Events from every
    /// server the agent starts arrive on the returned receiver.
    pub fn new(spec: LaunchSpec, config: Config) -> (Self, mpsc::UnboundedReceiver<AgentEvent>) {
        let (events, rx) = mpsc::unbounded();
        let shared = Arc::new(Shared {
            spec,
            config,
            events,
            inner: Mutex::new(Inner::default()),
            changed: Condvar::new(),
        });
        (Self { shared }, rx)
    }

    /// The draft was selected: start the server if it isn't running.
    pub fn focus(&self) -> Result<(), Error> {
        let mut inner = self.shared.lock();
        let live = self.shared.ensure_live(&mut inner)?;
        live.stop_when_quiescent = false;
        Ok(())
    }

    /// The app switched to another draft: stop the server now if it is
    /// idle, otherwise once the current run settles.
    pub fn blur(&self) {
        let mut inner = self.shared.lock();
        if let Some(live) = &mut inner.live {
            live.stop_when_quiescent = true;
            if live.quiescent() {
                self.shared.stop(&mut inner);
            }
        }
    }

    /// Stops the server now, abandoning any run under way.
    pub fn stop(&self) {
        self.shared.stop(&mut self.shared.lock());
    }

    /// The session's ID.
    pub fn session(&self) -> &str {
        &self.shared.spec.session
    }

    /// The model last reported or switched to; none before a server was
    /// ready.
    pub fn model(&self) -> Option<ModelRef> {
        self.shared.lock().model.clone()
    }

    /// Sends `method` `path` with a JSON `body` to the session's server,
    /// starting it when needed. Resolves to the JSON answer, `null` when
    /// there is none.
    pub fn request(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, Error>> {
        self.shared
            .clone()
            .run(move |client| client.call(method, &path, body.as_ref(), None))
    }

    /// Sends a user message: its text, and its images as `data:` URLs.
    /// `context` goes first, as synthetic messages that opencode delivers
    /// with the prompt. Resolves once opencode accepted the prompt; the
    /// run's progress arrives as events. Fails with [`Error::Busy`] while a
    /// run is under way.
    pub fn prompt(
        &self,
        content: Vec<Content>,
        context: Vec<(String, Value)>,
    ) -> BoxFuture<'static, Result<(), Error>> {
        let generation = {
            let mut inner = self.shared.lock();
            let live = match self.shared.ensure_live(&mut inner) {
                Ok(live) => live,
                Err(err) => return futures::future::ready(Err(err)).boxed(),
            };
            if live.running || live.turn.is_some() {
                return futures::future::ready(Err(Error::Busy)).boxed();
            }
            live.turn = Some(Turn {
                content: content.clone(),
                accepted: false,
                started: false,
            });
            live.generation
        };
        let session = self.shared.spec.session.clone();
        let archived = self.shared.spec.archived;
        let body = prompt_body(&content);
        let shared = Arc::downgrade(&self.shared);
        self.shared
            .clone()
            .run(move |client| {
                let sent = (|| {
                    for (text, metadata) in &context {
                        client.post(
                            &format!("/api/session/{session}/synthetic"),
                            &json!({"text": text, "metadata": metadata, "resume": false}),
                        )?;
                    }
                    client.post(&format!("/api/session/{session}/prompt"), &body)
                })();
                // Here rather than in the future, which the caller may drop.
                if let Some(shared) = shared.upgrade()
                    && let Some(live) = shared
                        .lock()
                        .live
                        .as_mut()
                        .filter(|live| live.generation == generation)
                {
                    match &sent {
                        Ok(_) => {
                            if let Some(turn) = &mut live.turn {
                                turn.accepted = true;
                            }
                        }
                        Err(_) => live.turn = None,
                    }
                }
                sent?;
                if archived {
                    // A prompt restores an archived session.
                    if let Err(err) = crate::session::archive(client, &session) {
                        eprintln!("opencode-rpc: couldn't archive the session again: {err}");
                    }
                }
                Ok(Value::Null)
            })
            .map(|answer| answer.map(|_| ()))
            .boxed()
    }

    /// Stops the current run. Its end arrives as
    /// `session.execution.interrupted`.
    pub fn interrupt(&self) -> BoxFuture<'static, Result<(), Error>> {
        let session = self.shared.spec.session.clone();
        self.shared
            .clone()
            .run(move |client| {
                client.post(&format!("/api/session/{session}/interrupt"), &json!({}))
            })
            .map(|answer| answer.map(|_| ()))
            .boxed()
    }

    /// The models opencode offers. Its catalog loads after the server
    /// starts, so an empty list is asked for again for a few seconds.
    pub fn models(&self) -> BoxFuture<'static, Result<Vec<ModelInfo>, Error>> {
        self.shared
            .clone()
            .run(catalog)
            .map(|answer| answer.map(|answer| models(&answer)))
            .boxed()
    }

    /// Sets the session's model from its next model call on. Resolves to
    /// the model opencode then reports.
    pub fn set_model(&self, model: ModelRef) -> BoxFuture<'static, Result<ModelRef, Error>> {
        let session = self.shared.spec.session.clone();
        let shared = self.shared.clone();
        self.shared
            .clone()
            .run(move |client| switch_model_with(client, &session, &model))
            .map(move |answer| {
                let model = ModelRef::from_json(&answer?["model"])
                    .ok_or_else(|| Error::Protocol("the session reports no model".into()))?;
                shared.lock().model = Some(model.clone());
                Ok(model)
            })
            .boxed()
    }

    /// The session's messages, oldest first.
    pub fn messages(&self) -> BoxFuture<'static, Result<Vec<Value>, Error>> {
        let session = self.shared.spec.session.clone();
        self.shared
            .clone()
            .run(move |client| Ok(Value::Array(messages(client, &session)?)))
            .map(|answer| match answer? {
                Value::Array(messages) => Ok(messages),
                _ => unreachable!(),
            })
            .boxed()
    }

    /// Answers `prompt` from the session's full context without adding to
    /// its history, on the session's model or on `model` (see
    /// [`crate::generate`]). Waits up to `timeout` for the model.
    pub fn generate(
        &self,
        model: Option<ModelRef>,
        prompt: String,
        timeout: Duration,
    ) -> BoxFuture<'static, Result<String, Error>> {
        let session = self.shared.spec.session.clone();
        self.shared
            .clone()
            .run(move |client| {
                crate::session::generate_with(client, &session, model.as_ref(), &prompt, timeout)
            })
            .map(|answer| match answer? {
                Value::String(text) => Ok(text),
                _ => unreachable!(),
            })
            .boxed()
    }

    /// Asks opencode to compact the session. Resolves once it was queued;
    /// `session.compaction.ended` or `.failed` follows.
    pub fn compact(&self) -> BoxFuture<'static, Result<(), Error>> {
        let session = self.shared.spec.session.clone();
        self.shared
            .clone()
            .run(move |client| client.post(&format!("/api/session/{session}/compact"), &json!({})))
            .map(|answer| answer.map(|_| ()))
            .boxed()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How long [`Agent::models`] waits for opencode's model catalog.
const MODEL_CATALOG_WAIT: Duration = Duration::from_secs(10);
/// How long the model catalog must stay unchanged to count as settled.
const MODEL_CATALOG_SETTLE: Duration = Duration::from_millis(1500);
/// How long a broken event stream waits for the server's exit to be
/// reported, which takes up to a second after it exits.
const EXIT_REPORT_GRACE: Duration = Duration::from_secs(2);
/// Messages read per request.
const MESSAGE_PAGE: usize = 200;

/// A model opencode offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub provider: String,
    pub id: String,
    pub name: String,
    /// The variants, opencode's thinking settings, in its order.
    pub variants: Vec<String>,
}

/// `GET /api/model` once the catalog has settled: opencode answers with
/// a snapshot that fills in over the first seconds as its plugins add
/// providers, so while the server is younger than [`MODEL_CATALOG_WAIT`]
/// it is asked again until the list is unchanged for
/// [`MODEL_CATALOG_SETTLE`], for up to [`MODEL_CATALOG_WAIT`]. An older
/// server's first list is its catalog.
pub(crate) fn catalog(client: &Client) -> Result<Value, Error> {
    let deadline = Instant::now() + MODEL_CATALOG_WAIT;
    let mut last: Option<(Value, Instant)> = None;
    loop {
        let answer = client.get("/api/model")?;
        let now = Instant::now();
        let listed = answer["data"]
            .as_array()
            .is_some_and(|data| !data.is_empty());
        let since = match &last {
            Some((previous, since)) if listed && previous["data"] == answer["data"] => *since,
            _ => now,
        };
        let settled = listed && client.age() >= MODEL_CATALOG_WAIT;
        if settled || now >= deadline || now.duration_since(since) >= MODEL_CATALOG_SETTLE {
            return Ok(answer);
        }
        last = Some((answer, since));
        thread::sleep(Duration::from_millis(250));
    }
}

/// Switches `session` to `model` and reads the session back.
pub(crate) fn switch_model_with(
    client: &Client,
    session: &str,
    model: &ModelRef,
) -> Result<Value, Error> {
    client.post(
        &format!("/api/session/{session}/model"),
        &json!({"model": model.to_json()}),
    )?;
    Ok(client.get(&format!("/api/session/{session}"))?["data"].take())
}

pub(crate) fn models(answer: &Value) -> Vec<ModelInfo> {
    let Some(data) = answer["data"].as_array() else {
        return Vec::new();
    };
    data.iter()
        .filter(|model| model["enabled"].as_bool() != Some(false))
        .filter_map(|model| {
            Some(ModelInfo {
                provider: model["providerID"].as_str()?.to_owned(),
                id: model["id"].as_str()?.to_owned(),
                name: model["name"].as_str().unwrap_or_default().to_owned(),
                variants: model["variants"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|variant| variant["id"].as_str().map(str::to_owned))
                    .collect(),
            })
        })
        .collect()
}

/// All of a session's messages, following the pages.
pub(crate) fn messages(client: &Client, session: &str) -> Result<Vec<Value>, Error> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut path = format!("/api/session/{session}/message?limit={MESSAGE_PAGE}&order=asc");
        if let Some(cursor) = &cursor {
            path.push_str("&cursor=");
            path.push_str(&percent_encode(cursor));
        }
        let mut answer = client.get(&path)?;
        let Value::Array(page) = answer["data"].take() else {
            return Err(Error::Protocol("the messages answer has no data".into()));
        };
        let full = page.len() >= MESSAGE_PAGE;
        all.extend(page);
        match answer["cursor"]["next"].as_str() {
            Some(next) if full && cursor.as_deref() != Some(next) => cursor = Some(next.to_owned()),
            _ => return Ok(all),
        }
    }
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The prompt request: the text parts joined by newlines, the images as
/// `data:` URLs.
fn prompt_body(content: &[Content]) -> Value {
    let files: Vec<Value> = draftmux_agent::content_images(content)
        .map(|image| json!({"uri": format!("data:{};base64,{}", image.media_type, image.data)}))
        .collect();
    let mut body = json!({"text": draftmux_agent::content_text(content)});
    if !files.is_empty() {
        body["files"] = Value::Array(files);
    }
    body
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    fn emit(&self, event: AgentEvent) {
        let _ = self.events.unbounded_send(event);
    }

    fn stop(&self, inner: &mut Inner) {
        if let Some(mut live) = inner.live.take()
            && let Some(server) = live.server.take()
        {
            server.stop();
        }
        self.changed.notify_all();
    }

    /// Stops the server if it was asked to once quiescent.
    fn settle(&self, inner: &mut Inner) {
        if let Some(live) = &mut inner.live {
            live.last_activity = Instant::now();
            if live.stop_when_quiescent && live.quiescent() {
                self.stop(inner);
                return;
            }
        }
        self.changed.notify_all();
    }

    /// The live server, started when there is none.
    fn ensure_live<'a>(self: &Arc<Self>, inner: &'a mut Inner) -> Result<&'a mut Live, Error> {
        if inner.live.is_none() {
            inner.generation += 1;
            let generation = inner.generation;
            let password = http::password()?;
            let weak = Arc::downgrade(self);
            let (server, address) =
                Server::spawn((self.spec.command)(), &password, move |status, stderr| {
                    on_exit(&weak, generation, status, stderr)
                })
                .map_err(|err| Error::Spawn(err.to_string()))?;
            inner.live = Some(Live {
                generation,
                server: Some(server),
                client: None,
                early: Vec::new(),
                running: false,
                turn: None,
                pending: 0,
                stop_when_quiescent: false,
                last_activity: Instant::now(),
            });
            let shared = self.clone();
            let started = thread::Builder::new()
                .name("opencode-start".into())
                .spawn(move || shared.start(generation, address, password));
            if let Err(err) = started {
                self.stop(inner);
                return Err(Error::Spawn(err.to_string()));
            }
            let shared = Arc::downgrade(self);
            if let Err(err) = thread::Builder::new()
                .name("opencode-timer".into())
                .spawn(move || run_timer(&shared, generation))
            {
                eprintln!("opencode-rpc: couldn't start the idle timer: {err}");
            }
        }
        Ok(inner.live.as_mut().expect("started above"))
    }

    /// Readies the server of `generation`: checks its version, subscribes
    /// to its events and sets up the session.
    fn start(self: Arc<Self>, generation: u64, address: Address, password: String) {
        let ready = self.connect(generation, address, &password);
        let mut inner = self.lock();
        if inner.live.as_ref().map(|live| live.generation) != Some(generation) {
            return;
        }
        match ready {
            Ok((client, session)) => {
                let model = ModelRef::from_json(&session["model"]);
                let live = inner.live.as_mut().expect("checked above");
                live.client = Some(client);
                live.running = running(&session);
                live.last_activity = Instant::now();
                let early = std::mem::take(&mut live.early);
                let running = live.running;
                inner.model = model.clone();
                self.emit(AgentEvent::Ready { model, running });
                let live = inner.live.as_mut().expect("checked above");
                for event in early {
                    live.observe(&event);
                    self.emit(AgentEvent::Event(event));
                }
                self.settle(&mut inner);
            }
            Err(error) => {
                inner.failed = Some((generation, error.clone()));
                let failed_prompt = inner
                    .live
                    .as_mut()
                    .and_then(|live| live.turn.take())
                    .map(|turn| turn.content);
                self.stop(&mut inner);
                self.emit(AgentEvent::Crashed {
                    error,
                    failed_prompt,
                });
            }
        }
    }

    fn connect(
        self: &Arc<Self>,
        generation: u64,
        address: Address,
        password: &str,
    ) -> Result<(Client, Value), String> {
        let address = address.wait(self.config.startup_timeout)?;
        let client = Client::new(&address, password, self.config.request_timeout);
        server::check_version(&client)?;
        self.subscribe(generation, &client)?;
        let session = &self.spec.session;
        let mut update = serde_json::Map::new();
        if !self.spec.permissions.is_empty() {
            update.insert(
                "permissions".into(),
                self.spec.permissions.iter().map(Rule::to_json).collect(),
            );
        }
        if self.spec.archived {
            update.insert("archived".into(), json!(true));
        }
        if !update.is_empty() {
            client
                .patch(&format!("/api/session/{session}"), &Value::Object(update))
                .map_err(|err| format!("couldn't set up the opencode session: {err}"))?;
        }
        let mut answer = client
            .get(&format!("/api/session/{session}"))
            .map_err(|err| format!("couldn't read the opencode session: {err}"))?;
        Ok((client, answer["data"].take()))
    }

    /// Follows the server's events on a thread of their own. Returns once
    /// opencode confirmed the subscription.
    fn subscribe(self: &Arc<Self>, generation: u64, client: &Client) -> Result<(), String> {
        let events = client
            .events()
            .map_err(|err| format!("couldn't subscribe to opencode's events: {err}"))?;
        let (connected_tx, connected) = std_mpsc::channel();
        let shared = Arc::downgrade(self);
        let client = client.clone();
        thread::Builder::new()
            .name("opencode-events".into())
            .spawn(move || read_events(&shared, generation, &client, events, connected_tx))
            .map_err(|err| err.to_string())?;
        match connected.recv_timeout(self.config.startup_timeout) {
            Ok(()) => Ok(()),
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                Err("opencode didn't confirm the event subscription".into())
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                Err("opencode's event stream ended at once".into())
            }
        }
    }

    /// Runs `request` against the live server on a thread, once it is ready.
    fn run(
        self: Arc<Self>,
        request: impl FnOnce(&Client) -> Result<Value, Error> + Send + 'static,
    ) -> BoxFuture<'static, Result<Value, Error>> {
        let generation = {
            let mut inner = self.lock();
            match self.ensure_live(&mut inner) {
                Ok(live) => {
                    live.pending += 1;
                    live.generation
                }
                Err(err) => return futures::future::ready(Err(err)).boxed(),
            }
        };
        let (tx, rx) = oneshot::channel();
        let shared = self.clone();
        let spawned = thread::Builder::new()
            .name("opencode-request".into())
            .spawn(move || {
                let answer = shared.call(generation, request);
                let _ = tx.send(answer);
            });
        if let Err(err) = spawned {
            let mut inner = self.lock();
            self.finish(&mut inner, generation);
            return futures::future::ready(Err(Error::Spawn(err.to_string()))).boxed();
        }
        rx.map(|answer| answer.unwrap_or(Err(Error::Stopped)))
            .boxed()
    }

    fn call(
        &self,
        generation: u64,
        request: impl FnOnce(&Client) -> Result<Value, Error>,
    ) -> Result<Value, Error> {
        let client = {
            let mut inner = self.lock();
            loop {
                match inner
                    .live
                    .as_ref()
                    .filter(|live| live.generation == generation)
                {
                    Some(live) => {
                        if let Some(client) = &live.client {
                            break client.clone();
                        }
                    }
                    None => {
                        return Err(match &inner.failed {
                            Some((failed, error)) if *failed == generation => {
                                Error::Startup(error.clone())
                            }
                            _ => Error::Stopped,
                        });
                    }
                }
                inner = self.changed.wait(inner).unwrap();
            }
        };
        let answer = request(&client);
        let mut inner = self.lock();
        let same = self.finish(&mut inner, generation);
        match answer {
            // The server went away meanwhile.
            Err(Error::Connection(_)) if !same => Err(Error::Exited),
            answer => answer,
        }
    }

    /// Ends a request of `generation`. Returns whether that server is still
    /// live.
    fn finish(&self, inner: &mut Inner, generation: u64) -> bool {
        match inner
            .live
            .as_mut()
            .filter(|live| live.generation == generation)
        {
            Some(live) => {
                live.pending -= 1;
                self.settle(inner);
                true
            }
            None => false,
        }
    }

    /// Reports the server of `generation` gone, unless it was stopped.
    fn crash(&self, generation: u64, error: String) {
        let mut inner = self.lock();
        let Some(live) = inner
            .live
            .as_mut()
            .filter(|live| live.generation == generation)
        else {
            return;
        };
        let failed_prompt = live.turn.take().map(|turn| turn.content);
        if live.client.is_none() {
            // Startup reports it.
            inner.failed = Some((generation, error));
            self.changed.notify_all();
            return;
        }
        self.stop(&mut inner);
        self.emit(AgentEvent::Crashed {
            error,
            failed_prompt,
        });
    }
}

/// Whether the session info says a run is under way.
fn running(session: &Value) -> bool {
    let time = &session["time"];
    match (time["busy"].as_f64(), time["idle"].as_f64()) {
        (Some(busy), Some(idle)) => busy > idle,
        (Some(_), None) => true,
        _ => false,
    }
}

fn on_exit(shared: &Weak<Shared>, generation: u64, status: String, stderr: String) {
    let Some(shared) = shared.upgrade() else {
        return;
    };
    let error = if stderr.is_empty() {
        format!("opencode exited unexpectedly ({status})")
    } else {
        format!("opencode exited unexpectedly ({status}): {stderr}")
    };
    shared.crash(generation, error);
}

fn read_events(
    shared: &Weak<Shared>,
    generation: u64,
    client: &Client,
    events: http::Events,
    connected: std_mpsc::Sender<()>,
) {
    let mut connected = Some(connected);
    let mut ended = "opencode's event stream ended".to_owned();
    for event in events {
        let event = match event {
            Ok(event) => event,
            Err(err) => {
                ended = format!("opencode's event stream broke: {err}");
                break;
            }
        };
        let Some(shared) = shared.upgrade() else {
            return;
        };
        if event["type"] == "server.connected" {
            if let Some(connected) = connected.take() {
                let _ = connected.send(());
            }
            continue;
        }
        if event["data"]["sessionID"].as_str() != Some(shared.spec.session.as_str()) {
            continue;
        }
        if event["type"] == "permission.asked"
            && let Some(id) = event["data"]["id"].as_str()
        {
            reject(client.clone(), shared.spec.session.clone(), id.to_owned());
        }
        let mut inner = shared.lock();
        let Some(live) = inner
            .live
            .as_mut()
            .filter(|live| live.generation == generation)
        else {
            return;
        };
        if live.client.is_none() {
            live.early.push(event);
            continue;
        }
        live.observe(&event);
        shared.emit(AgentEvent::Event(event));
        shared.settle(&mut inner);
    }
    let Some(shared) = shared.upgrade() else {
        return;
    };
    // An exiting server closes the stream first; its exit status and stderr
    // say more.
    let deadline = Instant::now() + EXIT_REPORT_GRACE;
    let mut inner = shared.lock();
    while inner
        .live
        .as_ref()
        .is_some_and(|live| live.generation == generation)
    {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        inner = shared
            .changed
            .wait_timeout(inner, deadline - now)
            .unwrap()
            .0;
    }
    drop(inner);
    shared.crash(generation, ended);
}

/// Rejects a permission request, on a thread so events keep flowing.
fn reject(client: Client, session: String, request: String) {
    let spawned = thread::Builder::new()
        .name("opencode-permission".into())
        .spawn(move || {
            let reply = client.post(
                &format!("/api/session/{session}/permission/{request}/reply"),
                &json!({
                    "decision": "reject",
                    "message": "Draftmux allows only edits to the draft file.",
                }),
            );
            if let Err(err) = reply {
                eprintln!("opencode-rpc: couldn't reject permission request {request}: {err}");
            }
        });
    if let Err(err) = spawned {
        eprintln!("opencode-rpc: couldn't answer a permission request: {err}");
    }
}

/// Stops the server of `generation` once it has been quiescent for the idle
/// timeout.
fn run_timer(shared: &Weak<Shared>, generation: u64) {
    loop {
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let mut inner = shared.lock();
        let Some(live) = inner
            .live
            .as_ref()
            .filter(|live| live.generation == generation)
        else {
            return;
        };
        let wait = if live.quiescent() {
            let due = live.last_activity + shared.config.idle_timeout;
            let now = Instant::now();
            if due <= now || live.stop_when_quiescent {
                shared.stop(&mut inner);
                return;
            }
            due - now
        } else {
            shared.config.idle_timeout
        };
        // Stopping the server wakes the timer, which then returns.
        let _ = shared.changed.wait_timeout(inner, wait).unwrap();
    }
}
