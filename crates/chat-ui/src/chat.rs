//! The chat column: one conversation at a time with its agent, drawn on
//! gpui's `list()` with tool calls as compact rows, and the composer.
//!
//! The chat holds a session per conversation id, which the app names with
//! [`Chat::set_session`]. Each session's agent comes from the app's
//! [`ChatHost`], started when the session is first shown, and its
//! transcript stays while the app keeps the session. The chat reports to its
//! owner through [`ChatEvent`]: the owner saves what the agent reads before
//! a prompt and passes it on with [`Chat::prompt`], and follows the files
//! the agent changes.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use draftmux_agent::quote::Quote;
use draftmux_agent::transcript::{self, Item, Retry, Target, Tool, Transcript};
use draftmux_agent::{Agent, Content, Event, Events, History, Prompted, ToolKind};
use editor::{Editor, EditorStyle};
use futures::StreamExt;
use gpui::{
    Anchor, Animation, AnimationExt, AnyElement, App, Context, Entity, EventEmitter, FocusHandle,
    Focusable, FollowMode, FontWeight, HighlightStyle, Hsla, KeyBinding, ListAlignment, ListState,
    MouseButton, SharedString, StyledText, Task, Transformation, Window, actions, anchored,
    deferred, div, ease_out_quint, font, list, percentage, prelude::*, px, relative, svg,
};

use crate::chat_model::ChatModel;
use crate::edit_changes::{self, EditChange, EditHunk};
use crate::host::{AgentInfo, ChatHost, StartedAgent, SwitchTarget};
use draftmux_core::drafts::tilde;
use draftmux_markup_view::{self as markup_view, MarkupStyle, SelectBody};
use draftmux_ui::activity::{WAVE_PERIOD, WAVE_STAGGER, spinner, wave};
use draftmux_ui::assets::{
    CHEVRON_ICON, CLOSE_ICON, QUOTE_ICON, SEND_ICON, STOP_ICON, TOOL_BASH_ICON, TOOL_EDIT_ICON,
    TOOL_OTHER_ICON, TOOL_READ_ICON, TOOL_WRITE_ICON,
};
use draftmux_ui::bounce::{Bounce, ListBounce};
use draftmux_ui::menu::{MenuItem, menu_panel};
use draftmux_ui::scrollbar::{ScrollbarState, Source, scrollbar};
use draftmux_ui::selectable::{self, Scroller, TextSelection};
use draftmux_ui::theme::{self, MONO, Palette, Theme};

actions!(chat, [Send, Stop, CompactSession]);

const KEY_CONTEXT: &str = "Composer";
/// How long a newly arrived item takes to fade in and rise into place.
const ENTRANCE: Duration = Duration::from_millis(200);
/// How far below its place a newly arrived item starts.
const ENTRANCE_RISE: f32 = 6.;
/// How long a tool row takes to settle when its tool finishes or it is
/// expanded or collapsed.
const TOOL_SETTLE: Duration = Duration::from_millis(150);
/// How long the send button takes to change colour.
const SEND_FADE: Duration = Duration::from_millis(150);
/// How long "Jump to latest" takes to fade in and rise into place.
const JUMP_FADE: Duration = Duration::from_millis(150);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        // Later bindings win at the same depth, so this replaces the
        // editor's newline; shift-enter still inserts one.
        KeyBinding::new("enter", Send, Some("Composer > Editor")),
        KeyBinding::new("escape", Stop, Some(KEY_CONTEXT)),
        KeyBinding::new(editor::secondary!("alt-k"), CompactSession, None),
    ]);
}

pub enum ChatEvent {
    /// The user sent `content` from session `id`'s composer, or asked to
    /// send a failed prompt again. Save what the agent reads, then pass it
    /// to [`Chat::prompt`].
    Send { id: String, content: Vec<Content> },
    /// A tool session `id`'s agent ran finished editing or writing files.
    /// `written` is the new text of the file the host follows, when it was
    /// that file ([`ChatHost::written_text`]).
    FilesChanged { id: String, written: Option<String> },
    /// Session `id`'s agent is `running` a turn or not: reported whenever its
    /// transcript changes, and when `id` is shown.
    Running { id: String, running: bool },
    /// Session `id` is shown and its agent is ready and idle. Reported each
    /// time the session is shown once its agent has started.
    Ready { id: String },
    /// Session `id`'s agent accepted a prompt; a rejected or failed one isn't
    /// reported.
    Accepted { id: String },
    /// The user picked the agent `to`, a [`SwitchTarget::key`] of
    /// [`ChatHost::switch_offer`], for session `id`, confirming first when
    /// that leaves a conversation behind. Move it, then pass it to
    /// [`Chat::restart`].
    SwitchAgent { id: String, to: SharedString },
}

impl EventEmitter<ChatEvent> for Chat {}

pub struct Chat {
    sessions: HashMap<String, Session>,
    current: Option<String>,
    /// Selection across the agent's messages.
    text_selection: Entity<TextSelection>,
    composer: Entity<Editor>,
    host: Rc<dyn ChatHost>,
    /// The send button's state and the one it is changing from.
    send_state: Cell<(SendState, SendState)>,
    style: MarkupStyle,
    /// The text zoom `style` was made for.
    style_zoom: f32,
    /// The changes of each finished edit, by tool call id.
    edit_hunks: RefCell<HashMap<String, Rc<Vec<EditHunk>>>>,
    /// The context chip's popover is open.
    context_open: bool,
    /// The agent name's menu of agents to switch to is open.
    switch_open: bool,
    /// When that menu was last dismissed, so the click that dismissed it
    /// on the agent name doesn't open it again.
    switch_closed: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq)]
enum SendState {
    Disabled,
    Ready,
    Busy,
}

impl SendState {
    fn background(self, palette: &Palette) -> Hsla {
        match self {
            Self::Disabled => palette.send_disabled,
            Self::Ready => palette.accent,
            Self::Busy => palette.send_busy,
        }
    }
}

struct Session {
    agent_info: AgentInfo,
    /// `Err` says why the agent can't start.
    agent: Option<Result<Arc<dyn Agent>, String>>,
    transcript: Transcript,
    list: ListState,
    /// The transcript's rubber band at its ends.
    bounce: Rc<RefCell<Bounce>>,
    scrollbar: ScrollbarState,
    /// Shows and switches the model of the running agent.
    model: Option<Entity<ChatModel>>,
    history_loaded: bool,
    /// Whether the requested history arrived, or won't.
    history_ready: bool,
    /// Read-only editors that make the user's messages selectable, by
    /// transcript index, with the text each was made for.
    bubbles: HashMap<usize, (String, Entity<Editor>)>,
    /// When items that arrived while the session was shown started their
    /// entrance, by transcript index. Restored history and items that
    /// arrived unseen appear at once.
    entering: HashMap<usize, Instant>,
    /// When tools finished while the session was shown, by transcript index;
    /// their result icon and stats fade in.
    finished: HashMap<usize, Instant>,
    /// When tool rows were expanded or collapsed, by transcript index; their
    /// chevron turns.
    turned: HashMap<usize, Instant>,
    /// Whether the list ends with a placeholder awaiting a visible reply.
    activity_row: bool,
    /// The composer text left unsent when another draft was selected.
    unsent: String,
    _events: Task<()>,
    /// The host's work for the agent ([`StartedAgent::tasks`]).
    _host_tasks: Vec<Task<()>>,
}

impl Session {
    /// Whether the agent is still starting or the earlier conversation is
    /// still loading. An agent that can't start isn't starting.
    fn starting(&self) -> bool {
        match &self.agent {
            None => true,
            Some(Ok(_)) => !self.history_ready,
            Some(Err(_)) => false,
        }
    }
}

impl Focusable for Chat {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.focus_handle(cx)
    }
}

impl Chat {
    pub fn new(host: Rc<dyn ChatHost>, cx: &mut Context<Self>) -> Self {
        let composer = theme::editor(composer_style, cx);
        cx.observe(&composer, |_, _, cx| cx.notify()).detach();
        cx.observe_global::<Theme>(|this: &mut Self, cx| {
            let zoom = this.style_zoom;
            this.style = message_style(theme::get(cx));
            this.style_zoom = theme::get(cx).zoom;
            // Item heights measured at another text size no longer hold.
            if this.style_zoom != zoom {
                for session in this.sessions.values() {
                    session.list.remeasure();
                }
            }
        })
        .detach();
        let text_selection = cx.new(TextSelection::new);
        cx.observe(&text_selection, |_, _, cx| cx.notify()).detach();
        Self {
            sessions: HashMap::new(),
            current: None,
            text_selection,
            composer,
            host,
            send_state: Cell::new((SendState::Disabled, SendState::Disabled)),
            style: message_style(theme::get(cx)),
            style_zoom: theme::get(cx).zoom,
            edit_hunks: RefCell::default(),
            context_open: false,
            switch_open: false,
            switch_closed: None,
        }
    }

    /// The changes a finished edit made, worked out once per edit.
    fn edit_hunks(&self, tool: &Tool) -> Option<Rc<Vec<EditHunk>>> {
        if !matches!(tool.kind, ToolKind::Edit { .. }) || tool.running() || tool.is_error() {
            return None;
        }
        let patch = tool.patch.as_deref()?;
        let mut cache = self.edit_hunks.borrow_mut();
        let hunks = cache
            .entry(tool.id.clone())
            .or_insert_with(|| Rc::new(edit_changes::edit_hunks(patch)));
        Some(hunks.clone())
    }

    fn session(&self) -> Option<&Session> {
        self.sessions.get(self.current.as_deref()?)
    }

    /// A run or a compaction is under way: nothing else can be sent.
    fn busy(&self) -> bool {
        self.session()
            .is_some_and(|session| session.transcript.busy || session.transcript.compacting)
    }

    /// Replaces the selected draft's earlier messages with a summary, unless
    /// its agent is busy or isn't running.
    pub fn compact(&mut self, cx: &mut Context<Self>) {
        self.context_open = false;
        if self.busy() {
            cx.notify();
            return;
        }
        let Some(id) = self.current.clone() else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let Some(Ok(agent)) = &session.agent else {
            return;
        };
        let compact = agent.compact(self.host.compact_instructions(&id, cx));
        session.transcript.compact_requested();
        let request = id.clone();
        cx.spawn(async move |this, cx| {
            let id = request;
            let result = compact.await;
            this.update(cx, |this, cx| {
                if let Err(err) = result
                    && let Some(session) = this.sessions.get_mut(&id)
                {
                    session.transcript.compact_failed(err.to_string());
                }
                this.after_change(&id, cx);
            })
            .ok();
        })
        .detach();
        self.after_change(&id, cx);
    }

    /// Drops session `id`'s conversation and agent, and starts its agent
    /// again, such as after it moved to another agent. The composer keeps
    /// its text.
    pub fn restart(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sessions.remove(id);
        if self.current.as_deref() != Some(id) {
            return;
        }
        let unsent = self.composer.read(cx).text().to_owned();
        self.current = None;
        self.set_session(Some(id), cx);
        self.composer.update(cx, |composer, cx| {
            composer.set_text(&unsent, cx);
            composer.select_range(unsent.len()..unsent.len(), cx);
        });
    }

    /// Drops session `id`'s conversation and stops its agent. The shown
    /// session is left alone.
    pub fn forget(&mut self, id: &str) {
        if self.current.as_deref() != Some(id) {
            self.sessions.remove(id);
        }
    }

    /// Opens or closes the agent name's menu of agents to switch to.
    fn toggle_switch_menu(&mut self, cx: &mut Context<Self>) {
        let just_closed = self
            .switch_closed
            .take()
            .is_some_and(|closed| closed.elapsed() < Duration::from_millis(100));
        if just_closed {
            return;
        }
        self.switch_open = !self.switch_open && !self.busy();
        cx.notify();
    }

    fn close_switch_menu(&mut self, cx: &mut Context<Self>) {
        self.switch_open = false;
        self.switch_closed = Some(Instant::now());
        cx.notify();
    }

    /// Asks the owner to move the shown session to the agent `key` of the
    /// host's offer, confirming first when that leaves a conversation
    /// behind.
    fn switch_agent(&mut self, key: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_open = false;
        cx.notify();
        let Some(id) = self.current.clone() else {
            return;
        };
        let Some(session) = self.session() else {
            return;
        };
        if session.transcript.busy {
            return;
        }
        let Some(target) = self
            .host
            .switch_offer(&id, cx)
            .and_then(|offer| offer.targets.into_iter().find(|target| target.key == key))
        else {
            return;
        };
        if session.transcript.items.is_empty() {
            cx.emit(ChatEvent::SwitchAgent { id, to: key });
            return;
        }
        let (question, detail) = target.confirm;
        let answer = window.prompt(
            gpui::PromptLevel::Info,
            &question,
            Some(&detail),
            &["Cancel", "Switch"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await.ok() == Some(1) {
                this.update(cx, |_, cx| cx.emit(ChatEvent::SwitchAgent { id, to: key }))
                    .ok();
            }
        })
        .detach();
    }

    /// The agent name's menu: `current`, the session's agent, checked, and
    /// the agents in `targets` to switch to.
    fn switch_menu(
        &self,
        current: AgentInfo,
        targets: &[SwitchTarget],
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let item = |info: AgentInfo, action: Option<SharedString>| MenuItem {
            label: info.title.into(),
            checked: action.is_none(),
            enabled: true,
            // The session's own agent only closes the menu.
            action: Some(action),
            detail: None,
            heading: false,
            icon: Some((info.icon.into(), info.icon_size)),
        };
        let mut items = vec![
            MenuItem {
                label: "Agent".into(),
                checked: false,
                enabled: false,
                action: None,
                detail: None,
                heading: true,
                icon: None,
            },
            item(current, None),
        ];
        items.extend(
            targets
                .iter()
                .map(|target| item(target.info, Some(target.key.clone()))),
        );
        let pick = cx.entity().downgrade();
        let dismiss = cx.entity().downgrade();
        deferred(
            anchored()
                .anchor(Anchor::TopLeft)
                .snap_to_window_with_margin(px(8.))
                .child(menu_panel(
                    palette,
                    &items,
                    move |key, window, cx| {
                        pick.update(cx, |this, cx| match key {
                            Some(key) => this.switch_agent(key, window, cx),
                            None => this.close_switch_menu(cx),
                        })
                        .ok();
                    },
                    move |_, cx| {
                        dismiss
                            .update(cx, |this, cx| this.close_switch_menu(cx))
                            .ok();
                    },
                )),
        )
    }

    /// Shows session `id`'s conversation, starting its agent the first time;
    /// `None` shows nothing.
    pub fn set_session(&mut self, id: Option<&str>, cx: &mut Context<Self>) {
        let id = id.map(str::to_owned);
        if id == self.current {
            return;
        }
        if let Some(Some(Ok(agent))) = self.session().map(|session| &session.agent) {
            agent.blur();
        }
        let unsent = self.composer.read(cx).text().to_owned();
        if let Some(session) = self
            .current
            .as_deref()
            .and_then(|current| self.sessions.get_mut(current))
        {
            session.unsent = unsent;
        }
        self.current = id.clone();
        self.switch_open = false;
        self.text_selection
            .update(cx, |selection, cx| selection.reset(cx));
        if let Some(id) = id {
            match self.sessions.get_mut(&id) {
                Some(_) => self.focus_agent(&id, cx),
                None => {
                    // Measured up front so the rubber band stretches at the
                    // real ends, not where measuring has got to.
                    let list = ListState::new(0, ListAlignment::Bottom, px(600.)).measure_all();
                    list.set_follow_mode(FollowMode::Tail);
                    let chat = cx.entity().downgrade();
                    list.set_scroll_handler(move |_, _, cx| {
                        chat.update(cx, |_, cx| cx.notify()).ok();
                    });
                    self.sessions.insert(
                        id.clone(),
                        Session {
                            agent_info: self.host.agent_info(Some(&id), cx),
                            agent: None,
                            transcript: Transcript::default(),
                            list,
                            bounce: Rc::default(),
                            scrollbar: ScrollbarState::default(),
                            model: None,
                            history_loaded: false,
                            history_ready: false,
                            bubbles: HashMap::new(),
                            entering: HashMap::new(),
                            finished: HashMap::new(),
                            turned: HashMap::new(),
                            activity_row: false,
                            unsent: String::new(),
                            _events: Task::ready(()),
                            _host_tasks: Vec::new(),
                        },
                    );
                    self.start_agent(&id, cx);
                }
            }
        }
        let unsent = self
            .session()
            .map(|session| session.unsent.clone())
            .unwrap_or_default();
        self.composer.update(cx, |composer, cx| {
            composer.set_text(&unsent, cx);
            composer.select_range(unsent.len()..unsent.len(), cx);
        });
        let scroller = self
            .session()
            .map(|session| Scroller::List(session.list.clone()));
        self.text_selection
            .update(cx, |selection, _| selection.set_scroller(scroller));
        if let Some(id) = self.current.clone() {
            cx.emit(ChatEvent::Running {
                id,
                running: self.busy(),
            });
        }
        cx.notify();
    }

    /// Starts the session's agent with the host, then focuses it if the
    /// session is still shown.
    fn start_agent(&mut self, id: &str, cx: &mut Context<Self>) {
        let start = self.host.start_agent(id, cx);
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let id = id.to_owned();
        session._events = cx.spawn(async move |this, cx| {
            let started = start.await;
            let Some(mut events) = this
                .update(cx, |this, cx| this.agent_started(&id, started, cx))
                .ok()
                .flatten()
            else {
                return;
            };
            while let Some(event) = events.next().await {
                if this
                    .update(cx, |this, cx| this.on_event(&id, event, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    /// Keeps the agent the host started for session `id`, or why it
    /// didn't, and returns its events.
    fn agent_started(
        &mut self,
        id: &str,
        started: Result<StartedAgent, String>,
        cx: &mut Context<Self>,
    ) -> Option<Events> {
        let composer = self.composer.focus_handle(cx);
        let session = self.sessions.get_mut(id)?;
        let (agent, events) = match started {
            Ok(StartedAgent {
                agent,
                events,
                model,
                tasks,
            }) => {
                session.model = Some({
                    let agent = agent.clone();
                    cx.new(|_| ChatModel::new(agent, model, composer))
                });
                session._host_tasks = tasks;
                (Ok(agent), Some(events))
            }
            Err(err) => (Err(err), None),
        };
        session.agent = Some(agent);
        if self.current.as_deref() == Some(id) {
            self.focus_agent(id, cx);
        }
        self.sync_list(id, cx);
        events
    }

    /// Starts the shown session's agent and, the first time, loads its
    /// history.
    fn focus_agent(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let Some(Ok(agent)) = &session.agent else {
            return;
        };
        let agent = agent.clone();
        if let Err(err) = agent.focus() {
            session.history_ready = true;
            session.transcript.send_failed(err.to_string());
            self.sync_list(id, cx);
            return;
        }
        if !session.history_loaded {
            session.history_loaded = true;
            // Requested before any prompt can be sent, so the history the agent
            // returns doesn't include it.
            Self::load_history(id, &*agent, cx);
        }
        if self.current.as_deref() == Some(id) && !self.sessions[id].transcript.busy {
            cx.emit(ChatEvent::Ready { id: id.to_owned() });
        }
    }

    fn load_history(id: &str, agent: &dyn Agent, cx: &mut Context<Self>) {
        let history = agent.history();
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let history = history.await;
            this.update(cx, |this, cx| this.history_loaded(&id, history, cx))
                .ok();
        })
        .detach();
    }

    /// Requests the history of the shown session again after it failed to
    /// load. The transcript offers this only before anything else is shown,
    /// so the history still can't include a prompt.
    fn retry_history(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.current.clone() else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let Some(Ok(agent)) = &session.agent else {
            return;
        };
        let agent = agent.clone();
        session.transcript.retrying_history();
        session.history_ready = false;
        Self::load_history(&id, &*agent, cx);
        self.sync_list(&id, cx);
    }

    fn history_loaded(
        &mut self,
        id: &str,
        history: Result<History, draftmux_agent::Error>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        session.history_ready = true;
        let History {
            earlier,
            messages,
            context,
        } = match history {
            Ok(history) => history,
            Err(err) => {
                session.transcript.history_failed(&err.to_string());
                self.sync_list(id, cx);
                return;
            }
        };
        let mut items = self.host.history_preamble(id, earlier, cx);
        items.extend(transcript::history(&messages));
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        session.transcript.prepend(items);
        // A model request reported since is newer.
        if session.transcript.context.is_none() {
            session.transcript.context = context;
        }
        // Prepending moves every item to a new index.
        session.bubbles.clear();
        session.entering.clear();
        session.finished.clear();
        session.turned.clear();
        self.sync_list(id, cx);
    }

    /// Sends `content` to the shown session's agent. `saved` is the text the
    /// agent reads as saved for it, or why saving failed.
    pub fn prompt(
        &mut self,
        content: Vec<Content>,
        saved: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.current.clone() else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let agent = match (&session.agent, saved) {
            (_, Err(err)) => Err(err),
            (Some(Ok(agent)), Ok(saved)) => {
                session.transcript.sent(content.clone(), saved);
                Ok(agent.clone())
            }
            (Some(Err(err)), Ok(_)) => Err(err.clone()),
            (None, Ok(_)) => Err("The agent is still starting.".to_owned()),
        };
        match agent {
            Ok(agent) => {
                let reply = agent.prompt(content);
                let id = id.clone();
                cx.spawn(async move |this, cx| {
                    let reply = reply.await;
                    this.update(cx, |this, cx| {
                        let Some(session) = this.sessions.get_mut(&id) else {
                            return;
                        };
                        if reply.is_ok() {
                            cx.emit(ChatEvent::Accepted { id: id.clone() });
                        }
                        match reply {
                            Ok(Prompted::Handled) => session.transcript.handled(),
                            Ok(_) => return,
                            Err(err) => session.transcript.send_failed(err.to_string()),
                        }
                        this.after_change(&id, cx);
                    })
                    .ok();
                })
                .detach();
            }
            Err(err) => {
                session.transcript.sent(content, String::new());
                session.transcript.send_failed(err);
            }
        }
        self.after_change(&id, cx);
    }

    /// Puts `text` in the composer for the user to send, unless they have
    /// started a message there.
    pub fn offer(&mut self, text: &str, cx: &mut Context<Self>) {
        if !self.composer.read(cx).text().trim().is_empty() {
            return;
        }
        self.composer.update(cx, |composer, cx| {
            composer.set_text(text, cx);
            composer.select_range(text.len()..text.len(), cx);
        });
    }

    /// Whether a message can be sent now: a session is shown and its agent
    /// isn't running or compacting.
    pub fn can_send(&self) -> bool {
        self.session().is_some() && !self.busy()
    }

    /// The shown session's id.
    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).text().trim().to_owned();
        let Some(id) = self.current.clone() else {
            return;
        };
        if text.is_empty() || !self.can_send() {
            return;
        }
        self.composer
            .update(cx, |editor, cx| editor.set_text("", cx));
        let content = self.host.attach(&id, &text, cx);
        cx.emit(ChatEvent::Send { id, content });
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(Some(Ok(agent))) = self.session().map(|session| &session.agent) else {
            return;
        };
        if !self.busy() {
            return;
        }
        let abort = agent.abort();
        cx.background_executor()
            .spawn(async move {
                if let Err(err) = abort.await {
                    eprintln!("draftmux: stopping the agent: {err}");
                }
            })
            .detach();
    }

    fn on_event(&mut self, id: &str, event: Event, cx: &mut Context<Self>) {
        if !self.sessions.contains_key(id) {
            return;
        }
        let written = self.host.written_text(id, &event, cx);
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        if let (Event::Ready(state), Some(model)) = (&event, &session.model) {
            model.update(cx, |model, cx| model.set_state(state.clone(), cx));
        }
        let shown = self.current.as_deref() == Some(id);
        let running: Vec<usize> = if shown {
            running_tools(&session.transcript).collect()
        } else {
            Vec::new()
        };
        let now = Instant::now();
        session.transcript.apply(&event, written.as_deref(), now);
        if !running.is_empty() {
            let still: Vec<usize> = running_tools(&session.transcript).collect();
            session
                .finished
                .retain(|_, start| now.saturating_duration_since(*start) < TOOL_SETTLE);
            for index in running.into_iter().filter(|index| !still.contains(index)) {
                session.finished.insert(index, now);
            }
        }
        let changed_files = match &event {
            Event::ToolFinished {
                id: call,
                draft_write,
                ..
            } => {
                *draft_write
                    || session.transcript.items.iter().any(|item| {
                        matches!(item, Item::Tool(tool) if tool.id == *call
                            && matches!(tool.kind, ToolKind::Edit { .. } | ToolKind::Write { .. }))
                    })
            }
            _ => false,
        };
        if changed_files {
            cx.emit(ChatEvent::FilesChanged {
                id: id.to_owned(),
                written,
            });
        }
        self.after_change(id, cx);
    }

    /// Updates the list and the owner after `id`'s transcript changed.
    fn after_change(&mut self, id: &str, cx: &mut Context<Self>) {
        self.enter_new_items(id);
        self.sync_list(id, cx);
        if let Some(session) = self.sessions.get(id) {
            cx.emit(ChatEvent::Running {
                id: id.to_owned(),
                running: session.transcript.busy,
            });
        }
    }

    /// Starts the entrance of the items appended since the list last
    /// synced, if `id` is the shown session.
    fn enter_new_items(&mut self, id: &str) {
        if self.current.as_deref() != Some(id) {
            return;
        }
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let shown = session.list.item_count() - usize::from(session.activity_row);
        let now = Instant::now();
        session
            .entering
            .retain(|_, start| now.saturating_duration_since(*start) < ENTRANCE);
        for index in shown..session.transcript.items.len() {
            // Streamed replies replace the waiting slot without sliding or
            // fading; their text already supplies the visible activity.
            if !matches!(session.transcript.items[index], Item::Assistant { .. }) {
                session.entering.insert(index, now);
            }
        }
    }

    fn sync_list(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let old_len = session.list.item_count();
        let old_items = old_len - usize::from(session.activity_row);
        let activity_row = needs_activity_row(session.starting(), &session.transcript);
        let items = session.transcript.items.len();
        let from = match session.transcript.take_change(old_items) {
            Some(from) => Some(from),
            None if activity_row != session.activity_row => Some(old_items),
            None => None,
        };
        if let Some(from) = from {
            // The former last item loses its bottom padding when another
            // row follows it. Remeasure it along with the changed tail.
            let from = if items != old_items || activity_row != session.activity_row {
                from.min(old_items.saturating_sub(1))
            } else {
                from
            };
            session
                .list
                .splice(from..old_len, items - from + usize::from(activity_row));
            // Measures the new items; `measure_all` otherwise only runs once.
            session.list.remeasure_items(from..from);
        }
        session.activity_row = activity_row;
        cx.notify();
    }

    fn toggle(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(id) = self.current.clone() else {
            return;
        };
        if let Some(session) = self.sessions.get_mut(&id) {
            session.transcript.toggle(index);
            let now = Instant::now();
            session
                .turned
                .retain(|_, start| now.saturating_duration_since(*start) < TOOL_SETTLE);
            session.turned.insert(index, now);
        }
        self.sync_list(&id, cx);
    }

    fn retry(&mut self, index: usize, cx: &mut Context<Self>) {
        let retry = self
            .session()
            .and_then(|session| session.transcript.retry_at(index))
            .cloned();
        match retry {
            Some(Retry::Prompt(content)) => {
                if let Some(id) = self.current.clone() {
                    cx.emit(ChatEvent::Send { id, content });
                }
            }
            Some(Retry::History) => self.retry_history(cx),
            None => {}
        }
    }

    /// The selectable text of the user message at `index`.
    fn bubble(
        &mut self,
        index: usize,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Editor>> {
        let session = self.sessions.get_mut(self.current.as_deref()?)?;
        if let Some((made_for, editor)) = session.bubbles.get(&index)
            && made_for == text
        {
            return Some(editor.clone());
        }
        let editor = theme::editor(bubble_style, cx);
        editor.update(cx, |editor, cx| {
            editor.set_markdown(false, cx);
            editor.set_text(text, cx);
            editor.set_read_only(true, cx);
        });
        session
            .bubbles
            .insert(index, (text.to_owned(), editor.clone()));
        Some(editor)
    }

    fn render_item(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *theme::palette(cx);
        let zoom = theme::get(cx).zoom;
        if let Some(session) = self.session()
            && index == session.transcript.items.len()
        {
            return activity_row(session, &palette, zoom);
        }
        let bubble = match self.session().and_then(|s| s.transcript.items.get(index)) {
            Some(Item::User { text, .. }) => {
                let text = text.clone();
                self.bubble(index, &text, cx)
            }
            _ => None,
        };
        let Some(session) = self.session() else {
            return div().into_any_element();
        };
        let items = &session.transcript.items;
        let Some(item) = items.get(index) else {
            return div().into_any_element();
        };
        // Consecutive tool rows stack without a gap.
        let stacked =
            matches!(item, Item::Tool(_)) && index > 0 && matches!(items[index - 1], Item::Tool(_));
        let body = match item {
            Item::User { text, quotes, .. } => div()
                .flex()
                .justify_end()
                .child(
                    div()
                        .max_w(relative(0.86))
                        .min_w_0()
                        .px(px(11. * zoom))
                        .py(px(7. * zoom))
                        .rounded_tl(px(12. * zoom))
                        .rounded_tr(px(12. * zoom))
                        .rounded_bl(px(12. * zoom))
                        .rounded_br(px(3. * zoom))
                        .bg(palette.accent)
                        .text_color(palette.on_accent)
                        .text_size(px(13. * zoom))
                        .line_height(px(19.5 * zoom))
                        .when(!quotes.is_empty(), |bubble_div| {
                            bubble_div.child(div().mb(px(3. * zoom)).children(quotes.iter().map(
                                |quote| {
                                    quote_label(
                                        quote,
                                        palette.on_accent_muted,
                                        palette.on_accent,
                                        zoom,
                                    )
                                },
                            )))
                        })
                        // The bubble selects its own text.
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .map(|bubble_div| match bubble {
                            Some(editor) => bubble_div.child(editor),
                            None => bubble_div.child(text.clone()),
                        }),
                )
                .into_any_element(),
            Item::Assistant { doc, .. } => div()
                .px(px(2. * zoom))
                .child(markup_view::render(
                    doc,
                    &self.style,
                    ("message", index),
                    Some(SelectBody {
                        state: self.text_selection.clone(),
                        body: index,
                        color: palette.selection,
                        registry: None,
                    }),
                ))
                .into_any_element(),
            Item::Tool(tool) => self.tool_row(tool, index, session, &palette, window, cx),
            Item::Failure { error, .. } => {
                let retry = session.transcript.retry_at(index).is_some();
                let (message, color) = match error {
                    Some(error) => (error.clone(), palette.danger),
                    None => ("Stopped".to_owned(), palette.muted),
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px(px(2. * zoom))
                    .text_size(px(12. * zoom))
                    .child(div().flex_1().min_w_0().text_color(color).child(message))
                    .when(retry, |row| {
                        row.child(
                            div()
                                .id(("retry", index))
                                .flex_none()
                                .px(px(9. * zoom))
                                .py(px(2. * zoom))
                                .rounded(px(999. * zoom))
                                .border_1()
                                .border_color(palette.line_strong)
                                .bg(palette.control)
                                .text_color(palette.text)
                                .hover(|style| style.bg(palette.control_hover))
                                .active(|style| style.opacity(0.8))
                                .on_click(cx.listener(move |this, _, _, cx| this.retry(index, cx)))
                                .child("Retry"),
                        )
                    })
                    .into_any_element()
            }
            Item::Notice(text) => div()
                .text_size(px(12. * zoom))
                .text_color(palette.faint)
                .text_center()
                .child(text.clone())
                .into_any_element(),
            Item::Summary { text, expanded } => {
                summary_row(text, *expanded, index, &palette, zoom, window, cx)
            }
        };
        let entrance = session
            .entering
            .get(&index)
            .map(|start| start.elapsed().as_secs_f32() / ENTRANCE.as_secs_f32())
            .filter(|progress| *progress < 1.);
        div()
            .px(px(14.))
            .pt(if stacked {
                px(0. * zoom)
            } else {
                px(10. * zoom)
            })
            .when(index + 1 == items.len() && !session.activity_row, |item| {
                item.pb(px(10. * zoom))
            })
            .child(body)
            // Offset, not resized, so the list's measured height holds.
            .when_some(entrance, |item, progress| {
                window.request_animation_frame();
                let delta = ease_out_quint()(progress);
                let rise = if draftmux_ui::system::reduce_motion() {
                    0.
                } else {
                    ENTRANCE_RISE
                };
                item.relative().top(px(rise * (1. - delta))).opacity(delta)
            })
            .into_any_element()
    }

    fn tool_row(
        &self,
        tool: &Tool,
        index: usize,
        session: &Session,
        palette: &Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let zoom = theme::get(cx).zoom;
        let finish = settling(session.finished.get(&index));
        let turn = settling(session.turned.get(&index));
        if finish.is_some() || turn.is_some() {
            window.request_animation_frame();
        }
        let id = self.current.clone().unwrap_or_default();
        let cwd = self.host.working_dir(&id, cx).unwrap_or_default();
        let home = std::env::home_dir();
        // The row shows a short form; hovering it shows the whole target.
        let (target, full) = match tool.target() {
            Target::Path(path) => {
                let absolute = absolute_path(path, &cwd, home.as_deref());
                let label = self.host.path_label(&id, &absolute, cx);
                (
                    label.unwrap_or_else(|| display_path(&absolute, &cwd, home.as_deref())),
                    tilde(&absolute, home.as_deref()),
                )
            }
            Target::Text(text) => (
                text.to_owned(),
                match &tool.kind {
                    ToolKind::Bash { command } => command.clone(),
                    _ => text.to_owned(),
                },
            ),
        };
        let running = tool.running();
        let icon = if running {
            spinner(palette).size(px(11. * zoom)).into_any_element()
        } else {
            svg()
                .path(tool_icon(&tool.kind))
                .size(px(14. * zoom))
                .text_color(if tool.is_error() {
                    palette.tool_error
                } else {
                    palette.faint
                })
                .when_some(finish, |icon, delta| icon.opacity(delta))
                .into_any_element()
        };
        let hunks = self.edit_hunks(tool);
        let stats = tool.stats.filter(|_| !running && hunks.is_none());
        let change_count = hunks
            .as_ref()
            .map(|hunks| hunks.iter().map(|hunk| hunk.changes.len()).sum::<usize>());
        let row = div()
            .id(("tool", index))
            .group("tool-row")
            .flex()
            .items_center()
            .gap(px(7. * zoom))
            .py(px(3. * zoom))
            .pl(px(2. * zoom))
            .pr(px(6. * zoom))
            .mx(px(-2. * zoom))
            .rounded(px(6. * zoom))
            .hover(|style| style.bg(palette.hover))
            .active(|style| style.opacity(0.8))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle(index, cx)))
            .child(
                div()
                    .size(px(16. * zoom))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon),
            )
            .child(
                // Verb and target share a baseline.
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(px(7. * zoom))
                    .line_height(px(18. * zoom))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.5 * zoom))
                            .text_color(if running { palette.text } else { palette.muted })
                            .child(tool.verb()),
                    )
                    .child(
                        div()
                            .id(("tool-target", index))
                            .min_w_0()
                            .truncate()
                            .font_family(MONO)
                            .text_size(px(12. * zoom))
                            .text_color(palette.text)
                            .tooltip(draftmux_ui::tooltip::text(full))
                            .child(target),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6. * zoom))
                    .pl(px(8. * zoom))
                    .when_some(finish, |meta, delta| meta.opacity(delta))
                    .when_some(stats, |meta, (added, removed)| {
                        meta.child(stat(
                            format!("+{added}"),
                            palette.added,
                            palette.added_bg,
                            zoom,
                        ))
                        .when_some(removed, |meta, removed| {
                            meta.child(stat(
                                format!("−{removed}"),
                                palette.removed,
                                palette.removed_bg,
                                zoom,
                            ))
                        })
                    })
                    .when_some(change_count, |meta, count| {
                        meta.child(
                            div()
                                .text_size(px(11. * zoom))
                                .text_color(palette.faint)
                                .child(match count {
                                    0 => "whitespace".to_owned(),
                                    1 => "1 change".to_owned(),
                                    n => format!("{n} changes"),
                                }),
                        )
                    })
                    .when_some(tool.duration(), |meta, duration| {
                        meta.child(
                            div()
                                .text_size(px(11. * zoom))
                                .text_color(palette.faint)
                                .child(format_duration(duration)),
                        )
                    })
                    .child({
                        let chevron = svg()
                            .path(CHEVRON_ICON)
                            .size(px(10. * zoom))
                            .text_color(palette.faint);
                        // Collapsing turns it back while the row is hovered.
                        let turned = match turn.filter(|_| !draftmux_ui::system::reduce_motion()) {
                            Some(delta) if tool.expanded => delta,
                            Some(delta) => 1. - delta,
                            None if tool.expanded => 1.,
                            None => 0.,
                        };
                        if tool.expanded || turned > 0. {
                            chevron.with_transformation(Transformation::rotate(percentage(
                                0.25 * turned,
                            )))
                        } else {
                            chevron
                                .invisible()
                                .group_hover("tool-row", |style| style.visible())
                        }
                    }),
            );
        // Where each hunk's edited text is in what the host shows, if it
        // still is.
        let found: Vec<Option<usize>> = match &hunks {
            Some(hunks) if tool.expanded => hunks
                .iter()
                .map(|hunk| {
                    self.host
                        .locate_edit(&id, hunk.text.trim_end_matches('\n'), cx)
                })
                .collect(),
            _ => Vec::new(),
        };
        let reveal = Reveal {
            host: self.host.clone(),
            id,
        };
        div()
            .flex()
            .flex_col()
            .child(row)
            .child(draftmux_ui::fold::fold(
                ("tool-fold", index),
                tool.expanded,
                false,
                || match hunks {
                    Some(hunks) => changes_body(&hunks, &found, reveal, index, palette, zoom),
                    None => tool_body(tool, index, palette, zoom).into_any_element(),
                },
                window,
                cx,
            ))
            .into_any_element()
    }

    fn header(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let agent = match self.session() {
            Some(session) => session.agent_info,
            None => self.host.agent_info(None, cx),
        };
        let id = self.current.as_deref();
        let switch = id
            .and_then(|id| self.host.switch_offer(id, cx))
            .filter(|offer| !offer.targets.is_empty());
        let busy = self.busy();
        let menu_open = self.switch_open && !busy && switch.is_some();
        let current = agent;
        let detail = id.and_then(|id| self.host.header_detail(id, cx));
        div()
            .h(px(32.))
            .flex_none()
            .flex()
            .items_center()
            .px(px(14.))
            .gap(px(7.))
            .overflow_hidden()
            .border_b_1()
            .border_color(palette.hairline)
            .child(
                div()
                    .id("agent")
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .child(
                        svg()
                            .path(agent.icon)
                            .size(px(agent.icon_size))
                            .flex_none()
                            .text_color(palette.muted),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.muted)
                            .child(agent.title),
                    )
                    .when_some(switch, |agent, switch| {
                        agent
                            // A dropdown's chevron, as the model chip's
                            // thinking control has, says the name opens a menu.
                            .child(
                                svg()
                                    .path(CHEVRON_ICON)
                                    .size(px(8.))
                                    .ml(px(-3.))
                                    .flex_none()
                                    .text_color(palette.muted)
                                    .when(busy, |chevron| chevron.opacity(0.5))
                                    .with_transformation(Transformation::rotate(percentage(0.25))),
                            )
                            .relative()
                            .ml(px(-4.))
                            .mr(px(-4.))
                            .px(px(4.))
                            .h(px(22.))
                            .rounded(px(5.))
                            .when(!menu_open, |agent| {
                                agent.tooltip(draftmux_ui::tooltip::text(if busy {
                                    "Can't switch agents while the agent is working".into()
                                } else {
                                    switch.tooltip
                                }))
                            })
                            .when(!busy, |agent| {
                                agent
                                    .cursor_pointer()
                                    .hover(|style| style.bg(palette.hover))
                                    .when(menu_open, |agent| agent.bg(palette.hover))
                                    .active(|style| style.opacity(0.8))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_switch_menu(cx)
                                        }),
                                    )
                            })
                            .when(menu_open, |agent| {
                                agent.child(
                                    div().absolute().top_full().left_0().mt_1().child(
                                        self.switch_menu(current, &switch.targets, palette, cx),
                                    ),
                                )
                            })
                    }),
            )
            .child(div().flex_1())
            .when_some(detail, |header, (label, path)| {
                header.child(
                    div()
                        .id("agent-detail")
                        .min_w_0()
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(palette.muted)
                        .text_ellipsis()
                        .tooltip(draftmux_ui::tooltip::text(path))
                        .child(label),
                )
            })
            .children(self.context_chip(palette, cx))
    }

    /// The conversation's size, which opens the popover that compacts it;
    /// none until the agent can be asked.
    fn context_chip(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.session()?;
        let Some(Ok(_)) = &session.agent else {
            return None;
        };
        let transcript = &session.transcript;
        let label: SharedString = match transcript.context {
            _ if transcript.compacting => "Compacting…".into(),
            Some(tokens) => short_tokens(tokens).into(),
            None => "Compact".into(),
        };
        let open = self.context_open;
        let chip = div()
            .id("context")
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .h(px(20.))
            .px(px(6.))
            .rounded(px(5.))
            .text_size(px(11.))
            .text_color(palette.muted)
            .cursor_pointer()
            .hover(|style| style.bg(palette.hover))
            .when(open, |chip| chip.bg(palette.hover))
            .active(|style| style.opacity(0.8))
            .when(!open, |chip| {
                chip.tooltip(draftmux_ui::tooltip::text(
                    "Conversation size. Click to compact it.",
                ))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.context_open = !this.context_open;
                    cx.notify();
                }),
            )
            .child(label)
            .when(open, |chip| {
                chip.child(
                    div().absolute().top_full().right_0().mt_1().child(deferred(
                        anchored()
                            .anchor(Anchor::TopRight)
                            .snap_to_window_with_margin(px(8.))
                            .child(self.context_popover(palette, cx)),
                    )),
                )
            });
        Some(chip.into_any_element())
    }

    fn context_popover(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let transcript = self.session().map(|session| &session.transcript);
        let context = transcript.and_then(|transcript| transcript.context);
        let compacting = transcript.is_some_and(|transcript| transcript.compacting);
        let busy = self.busy();
        let size: AnyElement = match context {
            Some(tokens) => div()
                .child(
                    StyledText::new(format!("{} tokens in context", grouped(tokens)))
                        .with_highlights([(
                            0..grouped(tokens).len(),
                            HighlightStyle {
                                font_weight: Some(FontWeight::SEMIBOLD),
                                color: Some(palette.text),
                                ..HighlightStyle::default()
                            },
                        )]),
                )
                .into_any_element(),
            None => div()
                .child("The size shows after the agent's next reply.")
                .into_any_element(),
        };
        let button_label = if compacting {
            "Compacting…"
        } else {
            "Compact"
        };
        div()
            .id("context-popover")
            .occlude()
            .w(px(260.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .bg(palette.menu)
            .rounded(px(8.))
            .border_1()
            .border_color(palette.hairline)
            .shadow_lg()
            .text_size(px(12.))
            .line_height(px(17.))
            .text_color(palette.muted)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.context_open = false;
                cx.notify();
            }))
            .child(size)
            .child(div().text_color(palette.faint).child(
                "Replaces the earlier conversation with a summary of what the message \
                     needs and how you want it written.",
            ))
            .child(
                div().flex().justify_end().child(
                    div()
                        .id("compact")
                        .h(px(24.))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .text_color(palette.on_accent)
                        .bg(palette.accent)
                        .child(button_label)
                        .when(busy, |button| {
                            button.opacity(0.5).when(!compacting, |button| {
                                button.tooltip(draftmux_ui::tooltip::text("Waiting for the reply"))
                            })
                        })
                        .when(!busy, |button| {
                            button
                                .cursor_pointer()
                                .hover(|style| style.opacity(0.9))
                                .active(|style| style.opacity(0.8))
                                .on_click(cx.listener(|this, _, _, cx| this.compact(cx)))
                        }),
                ),
            )
    }

    fn composer(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *theme::palette(cx);
        let busy = self.busy();
        let session = self.session();
        let empty = self.composer.read(cx).text().trim().is_empty();
        let can_send = !busy && !empty && session.is_some();
        let state = if busy {
            SendState::Busy
        } else if can_send {
            SendState::Ready
        } else {
            SendState::Disabled
        };
        let (shown, mut from) = self.send_state.get();
        if state != shown {
            from = shown;
            self.send_state.set((state, from));
        }
        let model = session.and_then(|session| session.model.clone());
        let id = self.current.clone().unwrap_or_default();
        let placeholder = self.host.placeholder(&id, cx);
        // Attachments sit in the footer, so attaching something neither
        // resizes the transcript nor covers it.
        let chip = session
            .is_some()
            .then(|| self.host.attachments(&id, window, cx))
            .flatten();
        // The placeholder sits where the composer's first line would, at its
        // size.
        let zoom = theme::get(cx).zoom;
        let style = theme::zoom_editor(composer_style(&palette), zoom);
        div().flex_none().px(px(12.)).pt(px(8.)).pb(px(12.)).child(
            div()
                .key_context(KEY_CONTEXT)
                .on_action(cx.listener(|this, _: &Send, _, cx| this.send(cx)))
                .on_action(cx.listener(|this, _: &Stop, _, cx| this.stop(cx)))
                .rounded(COMPOSER_RADIUS)
                .border_1()
                .border_color(palette.line_strong)
                .bg(palette.control)
                .child(
                    div()
                        .relative()
                        .child(self.composer.clone())
                        .when(empty, |input| {
                            input.child(
                                div()
                                    .absolute()
                                    .top(style.padding_top)
                                    .left(style.padding_x)
                                    .text_size(style.font_size)
                                    .line_height(style.line_height)
                                    .text_color(palette.faint)
                                    .child(placeholder),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .pl(px(11.))
                        .pr(px(6.))
                        .pb(px(6.))
                        .text_size(px(11.))
                        .text_color(palette.faint)
                        .child(div().flex_1().min_w_0().overflow_hidden().children(model))
                        .children(chip)
                        .child(
                            div()
                                .id("send")
                                .size(px(26.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(7.))
                                .text_color(palette.on_accent)
                                .when(busy || can_send, |button| {
                                    let hovered = state
                                        .background(&palette)
                                        .blend(palette.on_accent.opacity(0.15));
                                    button
                                        .hover(move |style| style.bg(hovered))
                                        .active(|style| style.opacity(0.8))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if busy {
                                                this.stop(cx);
                                            } else {
                                                this.send(cx);
                                            }
                                        }))
                                })
                                .with_animation(
                                    ("send-state", state as usize),
                                    Animation::new(SEND_FADE).with_easing(ease_out_quint()),
                                    move |button, delta| {
                                        let icon = if state == SendState::Busy {
                                            svg().path(STOP_ICON).size(px(10.))
                                        } else {
                                            svg().path(SEND_ICON).size(px(14.))
                                        };
                                        // The icon fades in only when it changes.
                                        let swapped =
                                            (state == SendState::Busy) != (from == SendState::Busy);
                                        button
                                            .bg(from
                                                .background(&palette)
                                                .blend(state.background(&palette).opacity(delta)))
                                            .child(
                                                icon.text_color(palette.on_accent)
                                                    .opacity(if swapped { delta } else { 1. }),
                                            )
                                    },
                                ),
                        ),
                ),
        )
    }
}

impl Render for Chat {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *theme::palette(cx);
        let banner = self
            .current
            .clone()
            .and_then(|id| self.host.banner(&id, cx));
        let log = match self.session() {
            Some(session) => {
                let unavailable = match &session.agent {
                    Some(Err(err)) => Some(err.clone()),
                    _ => None,
                };
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .children(banner)
                    .child(
                        selectable::area(&self.text_selection, cx)
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(ListBounce::new(
                                "transcript-bounce",
                                session.bounce.clone(),
                                session.list.clone(),
                                list(
                                    session.list.clone(),
                                    cx.processor(|this, index, window, cx| {
                                        this.render_item(index, window, cx)
                                    }),
                                )
                                .size_full(),
                            ))
                            .child(scrollbar(
                                Source::List(session.list.clone()),
                                &session.scrollbar,
                            ))
                            .when(
                                !session.list.is_following_tail()
                                    && session.list.max_offset_for_scrollbar().y
                                        + session.list.scroll_px_offset_for_scrollbar().y
                                        > px(1.),
                                |log| {
                                    let list = session.list.clone();
                                    log.child(
                                        div()
                                            .id("jump-to-latest")
                                            .absolute()
                                            .right(px(20.))
                                            .size(px(30.))
                                            .rounded_full()
                                            .bg(palette.card)
                                            .text_color(palette.text)
                                            .border_1()
                                            .border_color(palette.card_ring)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .hover(|style| style.bg(palette.control_hover))
                                            .active(|style| style.opacity(0.8))
                                            .tooltip(draftmux_ui::tooltip::text("Jump to latest"))
                                            .on_click(move |_, window, _| {
                                                list.set_follow_mode(FollowMode::Tail);
                                                window.refresh();
                                            })
                                            .child(
                                                svg()
                                                    .path(SEND_ICON)
                                                    .size(px(16.))
                                                    .text_color(palette.text)
                                                    .with_transformation(Transformation::rotate(
                                                        percentage(0.5),
                                                    )),
                                            )
                                            .with_animation(
                                                "jump-to-latest-in",
                                                Animation::new(JUMP_FADE)
                                                    .with_easing(ease_out_quint()),
                                                |button, delta| {
                                                    let rise =
                                                        if draftmux_ui::system::reduce_motion() {
                                                            0.
                                                        } else {
                                                            4.
                                                        };
                                                    button
                                                        .bottom(px(10. - rise * (1. - delta)))
                                                        .opacity(delta)
                                                },
                                            ),
                                    )
                                },
                            ),
                    )
                    .children(unavailable.map(|err| {
                        div()
                            .px(px(14.))
                            .pb(px(4.))
                            .text_size(px(12.))
                            .text_color(palette.danger)
                            .child(err)
                    }))
            }
            None => div().flex_1(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header(&palette, cx))
            .child(log)
            .when(self.current.is_some(), |chat| {
                chat.child(self.composer(window, cx))
            })
    }
}

/// Assistant messages: GitHub's markdown at chat size.
fn message_style(theme: &Theme) -> MarkupStyle {
    let mut style = MarkupStyle::github(theme.dark);
    style.text_size = px(13.);
    style.block_gap = px(8.);
    style.heading_gap = px(12.);
    style.code_padding = (px(10.), px(10.));
    style.zoomed(theme.zoom)
}

/// The corner radius of the composer, and of popovers listing what is
/// attached to it.
pub const COMPOSER_RADIUS: gpui::Pixels = px(10.);

/// The composer's input: the UI font at chat size.
fn composer_style(palette: &Palette) -> EditorStyle {
    EditorStyle {
        font: font(editor::platform::ui_font()),
        font_size: px(13.),
        line_height: px(13. * 1.45),
        padding_x: px(11.),
        padding_top: px(9.),
        padding_bottom: px(11.),
        text: palette.text,
        heading: palette.text,
        grow_rows: Some((2, 8)),
        ..palette.editor_style()
    }
}

/// A user message: the UI font in the bubble's colours, selectable but not
/// editable.
fn bubble_style(palette: &Palette) -> EditorStyle {
    EditorStyle {
        font: font(editor::platform::ui_font()),
        font_size: px(13.),
        line_height: px(19.5),
        padding_x: px(0.),
        padding_top: px(0.),
        padding_bottom: px(0.),
        text: palette.on_accent,
        read_only_text: Some(palette.on_accent),
        heading: palette.on_accent,
        selection: theme::hex(0xffffff59),
        inactive_selection: theme::hex(0xffffff33),
        fit_content: true,
        ..palette.editor_style()
    }
}

/// A small × button, such as one that detaches an attachment.
pub fn close_button(
    id: impl Into<gpui::ElementId>,
    tooltip: &'static str,
    palette: &Palette,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .size(px(18.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .hover(|style| style.bg(palette.control_hover))
        .active(|style| style.opacity(0.8))
        .tooltip(draftmux_ui::tooltip::text(tooltip))
        .child(
            svg()
                .path(CLOSE_ICON)
                .size(px(10.))
                .text_color(palette.muted),
        )
}

/// The quote icon, the start of the selected text and its lines, on one
/// line: `faint` for the icon and lines, `text` for the excerpt.
pub fn quote_label(quote: &Quote, faint: Hsla, text: Hsla, zoom: f32) -> gpui::Div {
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(5. * zoom))
        .text_size(px(11.5 * zoom))
        .line_height(px(16. * zoom))
        .child(
            svg()
                .path(QUOTE_ICON)
                .size(px(12. * zoom))
                .flex_none()
                .text_color(faint),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(text)
                .child(quote.excerpt()),
        )
        .child(
            div()
                .flex_none()
                .text_color(faint)
                .child(quote.lines_label()),
        )
}

fn tool_icon(kind: &ToolKind) -> &'static str {
    match kind {
        ToolKind::Bash { .. } => TOOL_BASH_ICON,
        ToolKind::Read { .. } => TOOL_READ_ICON,
        ToolKind::Edit { .. } => TOOL_EDIT_ICON,
        ToolKind::Write { .. } => TOOL_WRITE_ICON,
        _ => TOOL_OTHER_ICON,
    }
}

/// `absolute` shown relative to `cwd` when it is inside it, else with `~`
/// for the home directory.
fn display_path(absolute: &Path, cwd: &Path, home: Option<&Path>) -> String {
    match absolute.strip_prefix(cwd) {
        Ok(rest) if !rest.as_os_str().is_empty() => rest.display().to_string(),
        _ => tilde(absolute, home),
    }
}

/// `path` as the model wrote it, made absolute against `cwd` or `~`.
fn absolute_path(path: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    match (path.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => cwd.join(path),
    }
}

/// A streamed reply occupies the waiting slot itself. Tools have their own
/// spinner; after a tool finishes, show that the agent is thinking again.
fn needs_activity_row(starting: bool, transcript: &Transcript) -> bool {
    starting
        || transcript.compacting
        || (transcript.busy
            && match transcript.items.last() {
                Some(Item::Assistant { .. }) => false,
                Some(Item::Tool(tool)) => !tool.running(),
                _ => true,
            })
}

/// The waiting slot before a visible reply replaces it.
fn activity_row(session: &Session, palette: &Palette, zoom: f32) -> AnyElement {
    let text: SharedString = if session.starting() {
        format!("Starting {}…", session.agent_info.short_name).into()
    } else if session.transcript.compacting {
        "Compacting the conversation…".into()
    } else {
        "Thinking…".into()
    };
    // Inset like the messages: the item padding plus their own 2px.
    let row = div()
        .pt(px(10. * zoom))
        .pb(px(10. * zoom))
        .px(px(16.))
        .text_size(px(13. * zoom))
        .line_height(px(19.5 * zoom))
        // Highlight blending preserves the base alpha. Resolve the muted
        // colour onto the chat background so the wave can reach full contrast.
        .text_color(palette.chat.blend(palette.muted));
    // GPUI freezes repeating animations at phase zero for Reduce Motion.
    let palette = *palette;
    // Animate inside the element: list rows may be reused without calling
    // their renderer. No chat-model or preview invalidation is needed.
    row.with_animation(
        "activity-shimmer",
        Animation::new(Duration::from_secs_f32(WAVE_PERIOD))
            .repeat_synced()
            .with_max_fps(30.),
        move |row, phase| {
            // One shaped run preserves kerning and a fixed label width.
            let highlights = text.char_indices().enumerate().map(|(ix, (at, c))| {
                let lit = wave(phase * WAVE_PERIOD - ix as f32 * WAVE_STAGGER);
                let style = HighlightStyle {
                    color: Some(palette.text.opacity(lit)),
                    ..HighlightStyle::default()
                };
                (at..at + c.len_utf8(), style)
            });
            row.child(StyledText::new(text.clone()).with_highlights(highlights))
        },
    )
    .into_any_element()
}

fn stat(text: String, color: Hsla, background: Hsla, zoom: f32) -> impl IntoElement {
    div()
        .px(px(4. * zoom))
        .rounded(px(4. * zoom))
        .font_family(MONO)
        .text_size(px(11. * zoom))
        .line_height(px(16. * zoom))
        .text_color(color)
        .bg(background)
        .child(text)
}

/// How far along a tool row's settle is, eased, if it started at `start`
/// and hasn't finished.
fn settling(start: Option<&Instant>) -> Option<f32> {
    let progress = start?.elapsed().as_secs_f32() / TOOL_SETTLE.as_secs_f32();
    (progress < 1.).then(|| ease_out_quint()(progress))
}

/// The transcript indices of the tools still running.
fn running_tools(transcript: &Transcript) -> impl Iterator<Item = usize> + '_ {
    transcript
        .items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            Item::Tool(tool) if tool.running() => Some(index),
            _ => None,
        })
}

/// A token count as the context chip shows it, such as `84k`.
fn short_tokens(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..999_500 => format!("{}k", (tokens + 500) / 1_000),
        _ => format!("{:.1}M", tokens as f64 / 1_000_000.),
    }
}

/// A token count with thousands separated, such as `84,212`.
fn grouped(tokens: u64) -> String {
    let digits = tokens.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn format_duration(duration: Duration) -> String {
    let ms = duration.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", duration.as_secs_f64())
    }
}

/// The summary a draft started from: a notice that expands to show it.
fn summary_row(
    text: &str,
    expanded: bool,
    index: usize,
    palette: &Palette,
    zoom: f32,
    window: &mut Window,
    cx: &mut Context<Chat>,
) -> AnyElement {
    let chevron = svg()
        .path(CHEVRON_ICON)
        .size(px(10. * zoom))
        .text_color(palette.faint);
    let label = div()
        .id(("summary", index))
        .flex()
        .items_center()
        .justify_center()
        .gap_1()
        .text_size(px(12. * zoom))
        .text_color(palette.faint)
        .cursor_pointer()
        .hover(|style| style.text_color(palette.muted))
        .on_click(cx.listener(move |this, _, _, cx| this.toggle(index, cx)))
        .child("Started from a summary")
        .child(if expanded {
            chevron.with_transformation(Transformation::rotate(percentage(0.25)))
        } else {
            chevron
        });
    let text = text.to_owned();
    let line = palette.hairline;
    let muted = palette.muted;
    div()
        .flex()
        .flex_col()
        .child(label)
        .child(draftmux_ui::fold::fold(
            ("summary-fold", index),
            expanded,
            false,
            move || {
                div()
                    .mt_2()
                    .px(px(10. * zoom))
                    .py(px(8. * zoom))
                    .rounded(px(6. * zoom))
                    .border_1()
                    .border_color(line)
                    .text_size(px(12. * zoom))
                    .line_height(px(18. * zoom))
                    .text_color(muted)
                    .whitespace_normal()
                    .child(text)
                    .into_any_element()
            },
            window,
            cx,
        ))
        .into_any_element()
}

/// The expanded row: output keeps its whitespace and scrolls sideways.
fn tool_body(tool: &Tool, index: usize, palette: &Palette, zoom: f32) -> impl IntoElement {
    let lines: Vec<AnyElement> = tool
        .body()
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let command = matches!(tool.kind, ToolKind::Bash { .. }) && i == 0;
            div()
                .px(px(10. * zoom))
                .whitespace_nowrap()
                .when(command, |line| {
                    line.text_color(palette.faint).mb(px(4. * zoom))
                })
                .child(blank_as_space(line))
                .into_any_element()
        })
        .collect();
    div()
        .id(("tool-body", index))
        .ml(px(24. * zoom))
        .my(px(4. * zoom))
        .py(px(8. * zoom))
        .max_h(px(200. * zoom))
        .overflow_scroll()
        .rounded(px(7. * zoom))
        .bg(palette.tool_body)
        .font_family(MONO)
        .text_size(px(11.5 * zoom))
        .line_height(px(17. * zoom))
        .text_color(palette.tool_text)
        .child(div().flex().flex_col().min_w_full().children(lines))
}

/// Reveals an edit's changes through the host.
struct Reveal {
    host: Rc<dyn ChatHost>,
    id: String,
}

/// An expanded edit row: each change with a few words around it. Clicking
/// one reveals it where the host found the edited text.
fn changes_body(
    hunks: &[EditHunk],
    found: &[Option<usize>],
    reveal: Reveal,
    index: usize,
    palette: &Palette,
    zoom: f32,
) -> AnyElement {
    let reveal = Rc::new(reveal);
    let label = reveal.host.reveal_edit_label();
    let mut rows: Vec<AnyElement> = Vec::new();
    for (h, hunk) in hunks.iter().enumerate() {
        let at = found.get(h).copied().flatten();
        for change in &hunk.changes {
            let number = rows.len() + 1;
            let row = div()
                .id(("tool-change", rows.len()))
                .flex()
                .gap(px(8. * zoom))
                .py(px(6. * zoom))
                .pl(px(10. * zoom))
                .pr(px(12. * zoom))
                .when(number > 1, |row| {
                    row.border_t_1().border_color(palette.hairline)
                })
                .child(
                    div()
                        .w(px(14. * zoom))
                        .flex_none()
                        .text_size(px(11. * zoom))
                        .text_color(palette.faint)
                        .child(number.to_string()),
                )
                .child(div().min_w_0().child(change_text(change, palette)));
            let row = match at {
                Some(at) => {
                    let target = at + change.target.start..at + change.target.end;
                    let reveal = reveal.clone();
                    row.hover(|style| style.bg(palette.hover))
                        .active(|style| style.opacity(0.8))
                        .tooltip(draftmux_ui::tooltip::text(label.clone()))
                        .on_click(move |_, _, cx| {
                            reveal.host.reveal_edit(&reveal.id, target.clone(), cx);
                        })
                        .into_any_element()
                }
                None => row.into_any_element(),
            };
            rows.push(row);
        }
    }
    if rows.is_empty() {
        rows.push(
            div()
                .px(px(10. * zoom))
                .py(px(6. * zoom))
                .text_color(palette.faint)
                .child("Only whitespace changed")
                .into_any_element(),
        );
    }
    div()
        .id(("tool-body", index))
        .ml(px(24. * zoom))
        .my(px(4. * zoom))
        .py(px(2. * zoom))
        .max_h(px(200. * zoom))
        .overflow_y_scroll()
        .rounded(px(7. * zoom))
        .bg(palette.tool_body)
        .text_size(px(12.5 * zoom))
        .line_height(px(19. * zoom))
        .text_color(palette.muted)
        .children(rows)
        .into_any_element()
}

/// A change with its context: removed text struck through, added text
/// tinted, and an arrow between them when there are both.
fn change_text(change: &EditChange, palette: &Palette) -> StyledText {
    let mut text = change.before.clone();
    let mut highlights = Vec::new();
    let mut push = |text: &mut String, part: &str, style: HighlightStyle| {
        let start = text.len();
        text.push_str(part);
        highlights.push((start..text.len(), style));
    };
    if !change.removed.is_empty() {
        push(
            &mut text,
            &change.removed,
            HighlightStyle {
                color: Some(palette.diff_removed),
                strikethrough: Some(gpui::StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(palette.removed.opacity(0.55)),
                }),
                ..Default::default()
            },
        );
    }
    if !change.removed.is_empty() && !change.added.is_empty() {
        push(
            &mut text,
            " → ",
            HighlightStyle {
                color: Some(palette.faint),
                ..Default::default()
            },
        );
    }
    if !change.added.is_empty() {
        push(
            &mut text,
            &change.added,
            HighlightStyle {
                color: Some(palette.diff_added),
                background_color: Some(palette.added_bg),
                ..Default::default()
            },
        );
    }
    text.push_str(&change.after);
    StyledText::new(text).with_highlights(highlights)
}

/// Empty lines would collapse to no height.
fn blank_as_space(text: String) -> String {
    if text.is_empty() { " ".into() } else { text }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_counts_are_short_in_the_chip_and_grouped_in_the_popover() {
        assert_eq!(short_tokens(812), "812");
        assert_eq!(short_tokens(84_212), "84k");
        assert_eq!(short_tokens(999_499), "999k");
        assert_eq!(short_tokens(1_260_000), "1.3M");
        assert_eq!(grouped(84_212), "84,212");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(grouped(999), "999");
    }

    #[test]
    fn streamed_reply_replaces_waiting_slot_and_completion_keeps_it() {
        let mut transcript = Transcript::default();
        let apply = |transcript: &mut Transcript, event| {
            transcript.apply(&event, None, Instant::now());
        };
        let rows = |transcript: &Transcript| {
            transcript.items.len() + usize::from(needs_activity_row(false, transcript))
        };
        assert!(needs_activity_row(true, &transcript));
        assert!(!needs_activity_row(false, &transcript));
        transcript.sent(Content::text("hello"), String::new());
        assert!(needs_activity_row(false, &transcript));
        assert_eq!(rows(&transcript), 2);
        apply(&mut transcript, Event::AssistantStarted);
        for delta in ["Hello", " there", "."] {
            apply(&mut transcript, Event::AssistantText(delta.into()));
            assert!(!needs_activity_row(false, &transcript));
            assert_eq!(rows(&transcript), 2);
        }
        apply(
            &mut transcript,
            Event::AssistantEnded {
                text: "Hello there.".into(),
                stop: draftmux_agent::Stop::Completed,
            },
        );
        assert_eq!(rows(&transcript), 2);
        apply(&mut transcript, Event::RunSettled { aborted: false });
        assert_eq!(rows(&transcript), 2);
        assert!(!needs_activity_row(false, &transcript));
        transcript.sent(Content::text("again"), String::new());
        assert!(needs_activity_row(false, &transcript));
        assert_eq!(rows(&transcript), 4);
    }

    #[test]
    fn running_tools_own_the_activity_indicator() {
        let mut transcript = Transcript::default();
        transcript.sent(Content::text("hello"), String::new());
        transcript.apply(
            &Event::ToolStarted(draftmux_agent::ToolCall {
                id: "read-1".into(),
                kind: ToolKind::Read {
                    path: "draft.md".into(),
                },
            }),
            None,
            Instant::now(),
        );
        assert!(!needs_activity_row(false, &transcript));
        let Some(Item::Tool(tool)) = transcript.items.last_mut() else {
            panic!("expected a tool row");
        };
        tool.status = transcript::ToolStatus::Done {
            is_error: false,
            duration: None,
        };
        assert!(needs_activity_row(false, &transcript));
        transcript.busy = false;
        assert!(!needs_activity_row(false, &transcript));
    }

    #[test]
    fn paths_are_shown_relative_to_the_cwd() {
        let cwd = Path::new("/repo");
        let home = Some(Path::new("/Users/me"));
        let shown = |path| display_path(&absolute_path(path, cwd, home), cwd, home);
        assert_eq!(shown("src/a.rs"), "src/a.rs");
        assert_eq!(shown("/repo/src/a.rs"), "src/a.rs");
        assert_eq!(shown("~/notes.md"), "~/notes.md");
        assert_eq!(shown("/etc/hosts"), "/etc/hosts");
    }
}
