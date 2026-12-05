//! The chat column for drafts: [`draftmux_chat_ui::Chat`] on the selected
//! draft's conversation with its agent, which is started from the draft's
//! descriptor (pi, Claude Code, Antigravity or opencode). The chat reports
//! to its owner through [`ChatEvent`]: the owner saves the draft before a
//! prompt, reloads it after the agent writes it, and locks the editor while
//! the agent runs.
//!
//! A non-empty selection in the draft editor is attached to the next
//! message: a chip in the composer's footer counts the quotes and lists
//! them, and sending puts them in the prompt ([`quote`]). It stays attached
//! while the composer has focus, since the editor keeps its selection when
//! it loses focus. Sending or the quote's × detaches it, and selecting
//! something else attaches that.
//!
//! With several selections in the editor (see
//! [`Editor::extra_selections`]), they all attach, one quote each in the
//! same stack. Each quote's × drops that selection and Clear drops them
//! all; sending sends them together and drops them.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use draftmux_acp_rpc::AcpDraftAgent;
use draftmux_agent::draft::DraftContext;
use draftmux_agent::quote::{self, Quote};
use draftmux_agent::transcript::Item;
use draftmux_agent::{Agent, Content, Event, Events, content_text};
use draftmux_chat_ui::{
    AgentInfo, COMPOSER_RADIUS, Chat, ChatHost, StartedAgent, SwitchOffer, SwitchTarget,
    close_button, quote_label,
};
use draftmux_claude_rpc::{ClaudeAgent, DraftSession};
use draftmux_pi_rpc::{DraftExtension, Flavor, LaunchSpec, PiAgent};
use draftmux_storage::{
    AgySession, Backend, ClaudeSession, Draft, OpencodeSession, SourceKind, Store,
};
use draftmux_ui::assets::QUOTE_ICON;

use crate::agent_info;
use crate::app_settings::AppSettings;
use crate::opencode::ChatServers;
use crate::profiles::ProfileCatalog;
use crate::session::AgentKind;
use crate::switch;
use draftmux_ui::shadow;
use draftmux_ui::theme::{self, Palette};
use editor::{Editor, EditorEvent};
use futures::StreamExt;
use gpui::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, HighlightStyle, SharedString, StyledText, Task, WeakEntity, Window,
    anchored, deferred, div, point, prelude::*, px, svg,
};
use shell_env::ShellEnv;

pub use draftmux_chat_ui::{CompactSession, init};

/// What compacting the conversation keeps, beyond each agent's own summary.
/// The draft itself is sent again after compaction, so the summary needn't
/// hold it.
const COMPACT_INSTRUCTIONS: &str = "This conversation is now about writing one message in \
Draftmux. Keep what that message needs: where it goes and who reads it, what it is for, the \
facts and decisions its content relies on, the user's stated preferences on tone and wording, \
and wordings the user rejected. Leave out tool output, file contents and the draft's text, \
which is sent again.";

/// How long an idle agent process is kept.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long pi gets to answer a request. pi answers a prompt only after
/// compacting and running input hooks or an extension command.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// What a Claude draft's agent asks the app to keep in its descriptor.
type ClaudeRecords = futures::channel::mpsc::UnboundedReceiver<draftmux_claude_rpc::Record>;

/// Something a draft's agent asks the app to keep in its descriptor.
#[derive(Debug, Clone)]
pub enum Record {
    Claude(draftmux_claude_rpc::Record),
    Agy(draftmux_acp_rpc::Record),
}

/// How long `claude --version` gets to answer.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);
/// An Antigravity draft's process: how long agy gets to answer a request
/// other than a prompt.
const AGY_CONFIG: draftmux_acp_rpc::Config = draftmux_acp_rpc::Config {
    idle_timeout: IDLE_TIMEOUT,
    request_timeout: REQUEST_TIMEOUT,
};
/// A Claude draft's process: how long claude gets to answer a control
/// request, and the longest line it may print.
const CLAUDE_CONFIG: draftmux_claude_rpc::Config = draftmux_claude_rpc::Config {
    idle_timeout: IDLE_TIMEOUT,
    request_timeout: REQUEST_TIMEOUT,
    max_record: 16 << 20,
};
/// How long the draft's selection must stay put before the composer's
/// quotes show it, so dragging a selection doesn't flicker them.
const QUOTES_SETTLE: Duration = Duration::from_millis(250);

pub enum ChatEvent {
    /// The user sent `text`, the prompt with any attached selection. Save
    /// the draft, then pass both to [`DraftChat::prompt`].
    Send(String),
    /// The agent wrote draft `id`, selected or not; `text` is its new text.
    DraftWritten { id: String, text: String },
    /// Draft `id`'s agent is `running` a turn or not: reported whenever its
    /// transcript changes, and when `id` is selected.
    Running { id: String, running: bool },
    /// Draft `id` is selected, its first draft is pending, and its agent is
    /// ready: send `text` like [`ChatEvent::Send`] unless the draft already
    /// has text. Reported each time the draft is shown until the first draft
    /// is no longer pending.
    FirstDraft { id: String, text: String },
    /// Draft `id`'s agent accepted a prompt; a rejected or failed one isn't
    /// reported.
    Accepted { id: String },
    /// Draft `id`'s agent reported something its descriptor must keep. Record it in the draft's `meta.json`.
    Recorded { id: String, record: Record },
    /// The user asked to move draft `id`, which continues no session, to a
    /// new session on the agent `to`. Record it, then pass the draft to
    /// [`DraftChat::restart`].
    SwitchAgent { id: String, to: AgentKind },
}

impl EventEmitter<ChatEvent> for DraftChat {}

/// The user's own message in a prompt sent with [`ChatEvent::Send`],
/// without the selection attached to it.
pub fn message(prompt: &str) -> &str {
    quote::parse(prompt).1
}

/// The drafts whose conversations the chat holds, by id, as last shown.
type Drafts = Rc<RefCell<HashMap<String, Draft>>>;

/// The agents the app can run for each draft that continues no session, by
/// id, as last checked when the draft was shown.
type Available = Rc<RefCell<HashMap<String, Vec<AgentKind>>>>;

pub struct DraftChat {
    chat: Entity<Chat>,
    drafts: Drafts,
    quotes: Entity<Quotes>,
    opencode: ChatServers,
    available: Available,
    /// Checks which agents the shown draft can switch to.
    check_agents: Task<()>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl DraftChat {
    pub fn new(draft_editor: Entity<Editor>, cx: &mut Context<Self>) -> Self {
        let drafts = Drafts::default();
        let quotes = cx.new(|cx| Quotes::new(draft_editor.clone(), cx));
        let opencode = ChatServers::default();
        let available = Available::default();
        let host = DraftHost {
            drafts: drafts.clone(),
            quotes: quotes.clone(),
            draft_editor,
            owner: cx.weak_entity(),
            opencode: opencode.clone(),
            available: available.clone(),
        };
        let chat = cx.new(|cx| Chat::new(Rc::new(host), cx));
        let subscriptions = vec![
            cx.subscribe(&chat, |this, _, event, cx| this.chat_event(event, cx)),
            // The composer's placeholder and footer show the quotes.
            cx.observe(&quotes, |this, _, cx| {
                this.chat.update(cx, |_, cx| cx.notify());
            }),
        ];
        Self {
            chat,
            drafts,
            quotes,
            opencode,
            available,
            check_agents: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    /// The opencode agents the chat holds, whose servers selection actions
    /// run on.
    pub fn opencode_servers(&self) -> ChatServers {
        self.opencode.clone()
    }

    fn chat_event(&mut self, event: &draftmux_chat_ui::ChatEvent, cx: &mut Context<Self>) {
        use draftmux_chat_ui::ChatEvent as Chat;
        let event = match event {
            Chat::Send { content, .. } => ChatEvent::Send(content_text(content)),
            Chat::FilesChanged { id, written } => match written {
                Some(text) => ChatEvent::DraftWritten {
                    id: id.clone(),
                    text: text.clone(),
                },
                None => return,
            },
            Chat::Running { id, running } => ChatEvent::Running {
                id: id.clone(),
                running: *running,
            },
            Chat::Ready { id } => {
                let drafts = self.drafts.borrow();
                let Some(draft) = drafts
                    .get(id)
                    .filter(|draft| draft.meta.first_draft_pending)
                else {
                    return;
                };
                ChatEvent::FirstDraft {
                    id: id.clone(),
                    text: first_draft_prompt(draft.meta.note.as_deref()),
                }
            }
            Chat::Accepted { id } => ChatEvent::Accepted { id: id.clone() },
            Chat::SwitchAgent { id, to } => match AgentKind::from_key(to) {
                Some(to) => ChatEvent::SwitchAgent { id: id.clone(), to },
                None => return,
            },
        };
        cx.emit(event);
    }

    /// Shows `draft`'s conversation and starts its agent; `None` shows
    /// nothing.
    pub fn set_draft(&mut self, draft: Option<&Draft>, cx: &mut Context<Self>) {
        let id = draft.map(|draft| draft.id.as_str());
        if id == self.chat.read(cx).current() {
            return;
        }
        if let Some(draft) = draft {
            self.drafts
                .borrow_mut()
                .insert(draft.id.clone(), draft.clone());
            self.check_agents(draft, cx);
        }
        self.chat.update(cx, |chat, cx| chat.set_session(id, cx));
    }

    /// Checks, in the background, which agents `draft` can switch to, when
    /// it continues no session; the header offers them once known.
    fn check_agents(&mut self, draft: &Draft, cx: &mut Context<Self>) {
        if draft.meta.source.is_some() {
            return;
        }
        let Some(home) = std::env::home_dir() else {
            return;
        };
        let resolved = AppSettings::global(cx)
            .read(cx)
            .settings
            .resolve(&draft.meta.cwd, &home);
        let (profile, omp_profile) = (resolved.profile.value, resolved.omp_profile.value);
        let ready = ShellEnv::ready(cx);
        let id = draft.id.clone();
        self.check_agents = cx.spawn(async move |this, cx| {
            let env = ready.await;
            // Runs the agents' version checks, so off the UI thread.
            let available = cx
                .background_executor()
                .spawn(async move {
                    switch::available(&env, profile.as_deref(), omp_profile.as_deref(), &home)
                })
                .await;
            this.update(cx, |this, cx| {
                this.available.borrow_mut().insert(id, available);
                this.chat.update(cx, |_, cx| cx.notify());
            })
            .ok();
        });
    }

    /// Drops `draft`'s conversation and agent, and starts its agent again
    /// from its descriptor, such as after it moved to another agent. The
    /// composer keeps its text.
    pub fn restart(&mut self, draft: &Draft, cx: &mut Context<Self>) {
        self.drafts
            .borrow_mut()
            .insert(draft.id.clone(), draft.clone());
        self.chat.update(cx, |chat, cx| chat.restart(&draft.id, cx));
    }

    /// Drops draft `id`'s conversation and stops its agent, as the draft is
    /// deleted. The shown draft is left alone.
    pub fn forget(&mut self, id: &str, cx: &mut Context<Self>) {
        self.chat.update(cx, |chat, _| {
            if chat.current() != Some(id) {
                self.drafts.borrow_mut().remove(id);
                self.available.borrow_mut().remove(id);
            }
            chat.forget(id);
        });
    }

    /// Replaces the selected draft's earlier messages with a summary, unless
    /// its agent is busy or isn't running.
    pub fn compact(&mut self, cx: &mut Context<Self>) {
        self.chat.update(cx, |chat, cx| chat.compact(cx));
    }

    /// Puts `text` in the composer for the user to send, unless they have
    /// started a message there.
    pub fn offer(&mut self, text: &str, cx: &mut Context<Self>) {
        self.chat.update(cx, |chat, cx| chat.offer(text, cx));
    }

    /// Sends `text` to the selected draft's agent. `saved` is the draft
    /// text as saved for the agent, or why saving failed.
    pub fn prompt(&mut self, text: String, saved: Result<String, String>, cx: &mut Context<Self>) {
        let saved = saved.map_err(|err| format!("Couldn't save the draft before sending: {err}"));
        self.chat
            .update(cx, |chat, cx| chat.prompt(Content::text(text), saved, cx));
    }

    /// Sends `text` about the draft editor's selections, all of them even
    /// when the composer has the only one detached: the selection popover's
    /// comment field. Returns whether it was sent.
    pub fn comment(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let text = text.trim();
        if text.is_empty() || !self.chat.read(cx).can_send() {
            return false;
        }
        let prompt = self.quotes.update(cx, |quotes, cx| {
            let editor = quotes.draft_editor.read(cx);
            let all = editor
                .selected_ranges()
                .into_iter()
                .filter_map(|range| Quote::new(editor.text(), range))
                .collect();
            quotes.take(text, all, cx)
        });
        cx.emit(ChatEvent::Send(prompt));
        true
    }
}

impl Focusable for DraftChat {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.chat.focus_handle(cx)
    }
}

impl Render for DraftChat {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.chat.clone()
    }
}

/// The draft editor's selections as the composer attaches them.
struct Quotes {
    /// The draft editor, whose selection is attached to the next message.
    draft_editor: Entity<Editor>,
    /// The selection the user detached; the selection follows text edits,
    /// so this does too.
    detached: Option<Range<usize>>,
    /// The draft selections the composer's quote stack shows, which follow
    /// the editor's once they settle.
    shown: Vec<Range<usize>>,
    settle_shown: Task<()>,
    /// The attached selections' quotes are listed above their chip.
    quotes_listed: Cell<bool>,
}

impl Quotes {
    fn new(draft_editor: Entity<Editor>, cx: &mut Context<Self>) -> Self {
        cx.subscribe(&draft_editor, |this, editor, event, cx| {
            match event {
                EditorEvent::Edited => {
                    let editor = editor.read(cx);
                    if this.detached.is_some() {
                        this.detached = Some(editor.selected_range());
                    }
                    this.shown = editor.selected_ranges();
                    this.settle_shown = Task::ready(());
                }
                EditorEvent::SelectionChanged(_) | EditorEvent::ExtraSelectionsChanged => {
                    if let EditorEvent::SelectionChanged(range) = event
                        && this.detached.as_ref() != Some(range)
                    {
                        this.detached = None;
                    }
                    this.settle_shown = cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(QUOTES_SETTLE).await;
                        this.update(cx, |this, cx| {
                            this.shown = this.draft_editor.read(cx).selected_ranges();
                            cx.notify();
                        })
                        .ok();
                    });
                }
                EditorEvent::GhostAccepted(_)
                | EditorEvent::GhostDismissed
                | EditorEvent::TrackedClicked(_) => return,
            }
            cx.notify();
        })
        .detach();
        Self {
            draft_editor,
            detached: None,
            shown: Vec::new(),
            settle_shown: Task::ready(()),
            quotes_listed: Cell::new(false),
        }
    }

    /// The draft editor's selections, unless the user detached the only one.
    fn attached(&self, cx: &App) -> Vec<Quote> {
        self.quotes(&self.draft_editor.read(cx).selected_ranges(), cx)
    }

    /// `ranges` of the draft, unless the user detached the only one.
    fn quotes(&self, ranges: &[Range<usize>], cx: &App) -> Vec<Quote> {
        if let [range] = ranges
            && self.detached.as_ref() == Some(range)
        {
            return Vec::new();
        }
        let text = self.draft_editor.read(cx).text();
        ranges
            .iter()
            .filter_map(|range| Quote::new(text, range.clone()))
            .collect()
    }

    fn detach(&mut self, cx: &mut Context<Self>) {
        let ranges = self.draft_editor.read(cx).selected_ranges();
        self.detached = ranges.first().cloned();
        self.shown = ranges;
        self.settle_shown = Task::ready(());
        cx.notify();
    }

    /// Drops the selections in `ranges` from the draft editor, which drops
    /// their quotes.
    fn drop_selections(&mut self, ranges: &[Range<usize>], cx: &mut Context<Self>) {
        self.draft_editor.update(cx, |editor, cx| {
            let extra = editor
                .extra_selections()
                .iter()
                .filter(|range| !ranges.contains(range))
                .cloned()
                .collect();
            editor.set_extra_selections(extra, cx);
            let selection = editor.selected_range();
            if ranges.contains(&selection) {
                editor.select_range(selection.end..selection.end, cx);
            }
        });
        self.shown = self.draft_editor.read(cx).selected_ranges();
        self.settle_shown = Task::ready(());
        cx.notify();
    }

    /// The prompt for `text` about `quotes`, which the message takes.
    fn take(&mut self, text: &str, quotes: Vec<Quote>, cx: &mut Context<Self>) -> String {
        if quotes.len() > 1 {
            // The message took the selections; the agent is about to change
            // them.
            let ranges: Vec<_> = quotes.iter().map(|quote| quote.range.clone()).collect();
            self.drop_selections(&ranges, cx);
        } else if !quotes.is_empty() {
            // The message took the selection; the editor keeps it selected.
            self.detach(cx);
        }
        quote::prompt(text, &quotes)
    }

    /// The footer's count of attached selections, which lists their quotes
    /// above it when clicked. `agent` names the agent that edits them.
    fn chip(
        &self,
        quotes: &[Quote],
        agent: &str,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let listed = self.quotes_listed.get();
        let list = listed.then(|| {
            div().absolute().top_0().right_0().child(deferred(
                anchored()
                    .anchor(Anchor::BottomRight)
                    .offset(point(px(6.), px(-8.)))
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        div()
                            .id("quote-list")
                            .occlude()
                            .w(px(360.))
                            .pb(px(4.))
                            .rounded(COMPOSER_RADIUS)
                            .border_1()
                            .border_color(palette.line_strong)
                            .bg(palette.control)
                            .shadow(vec![
                                shadow(theme::hex(0x00000033), 0., 0., 0.5),
                                shadow(theme::hex(0x00000029), 6., 18., 0.),
                            ])
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                this.quotes_listed.set(false);
                                cx.notify();
                            }))
                            .child(self.stack(quotes, agent, palette, cx)),
                    ),
            ))
        });
        div()
            .id("quotes-chip")
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.))
            .h(px(20.))
            .px(px(6.))
            .rounded(px(5.))
            .border_1()
            .border_color(palette.hairline)
            .bg(if listed {
                palette.control_hover
            } else {
                palette.hover
            })
            .text_color(palette.text)
            .hover(|style| style.bg(palette.control_hover))
            .active(|style| style.opacity(0.8))
            .tooltip(draftmux_ui::tooltip::text("Show the attached selections"))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                this.quotes_listed.set(!this.quotes_listed.get());
                cx.notify();
            }))
            .child(
                svg()
                    .path(QUOTE_ICON)
                    .size(px(11.))
                    .flex_none()
                    .text_color(palette.faint),
            )
            .child(match quotes.len() {
                1 => "1 selection".to_string(),
                n => format!("{n} selections"),
            })
            .children(list)
            .into_any_element()
    }

    /// The attached selections' quotes, one row each, so every one stays
    /// visible and removable while writing.
    fn stack(
        &self,
        quotes: &[Quote],
        agent: &str,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let ranges: Vec<_> = quotes.iter().map(|quote| quote.range.clone()).collect();
        // The only selection is the editor's own, which detaching keeps
        // selected; extra ones are dropped from the editor.
        let single = quotes.len() == 1;
        let head = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(18.))
            .pl(px(5.))
            .pr(px(2.))
            .pb(px(2.))
            .text_size(px(11.))
            .text_color(palette.muted)
            .child(match quotes.len() {
                1 => "1 selection".to_string(),
                n => format!("{n} selections"),
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(palette.faint)
                    .when(!single, |hint| {
                        hint.child(format!("{agent} edits each one"))
                    }),
            )
            .child(
                div()
                    .id("clear-selections")
                    .flex_none()
                    .px(px(5.))
                    .rounded(px(4.))
                    .hover(|style| style.bg(palette.control_hover).text_color(palette.text))
                    .active(|style| style.opacity(0.8))
                    .tooltip(draftmux_ui::tooltip::text(if single {
                        "Don't attach the selection"
                    } else {
                        "Don't attach these selections"
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if single {
                            this.detach(cx)
                        } else {
                            this.drop_selections(&ranges, cx)
                        }
                    }))
                    .child("Clear"),
            );
        let rows = quotes.iter().enumerate().map(|(index, quote)| {
            let range = quote.range.clone();
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .h(px(22.))
                .pl(px(7.))
                .pr(px(2.))
                .rounded(px(6.))
                .border_1()
                .border_color(palette.hairline)
                .bg(palette.hover)
                .child(
                    quote_label(quote, palette.faint, palette.text, 1.)
                        .flex_1()
                        .justify_between(),
                )
                .child(
                    close_button(
                        ("detach-quote", index),
                        "Don't attach this selection",
                        palette,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if single {
                            this.detach(cx)
                        } else {
                            this.drop_selections(std::slice::from_ref(&range), cx)
                        }
                    })),
                )
        });
        div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .px(px(6.))
            .pt(px(6.))
            .pb(px(2.))
            .child(head)
            .children(rows)
    }
}

/// What the chat asks of drafts: each session is a draft, whose agent works
/// in the draft's directory and may edit only the draft.
struct DraftHost {
    drafts: Drafts,
    quotes: Entity<Quotes>,
    draft_editor: Entity<Editor>,
    owner: WeakEntity<DraftChat>,
    opencode: ChatServers,
    available: Available,
}

impl DraftHost {
    fn draft(&self, id: &str) -> Option<std::cell::Ref<'_, Draft>> {
        std::cell::Ref::filter_map(self.drafts.borrow(), |drafts| drafts.get(id)).ok()
    }
}

impl ChatHost for DraftHost {
    fn start_agent(&self, id: &str, cx: &mut App) -> Task<Result<StartedAgent, String>> {
        let Some(draft) = self.draft(id).map(|draft| draft.clone()) else {
            return Task::ready(Err("The draft is gone.".into()));
        };
        let ready = ShellEnv::ready(cx);
        let owner = self.owner.clone();
        let servers = self.opencode.clone();
        let id = id.to_owned();
        cx.spawn(async move |cx| {
            let env = ready.await;
            let model = cx.update(|cx| {
                agent_info::model_terms(&draft.meta.backend, |dir| {
                    ProfileCatalog::global(cx)
                        .read(cx)
                        .entry(dir)
                        .map(|entry| entry.profile.name.clone())
                        .unwrap_or_else(|| dir.display().to_string())
                        .into()
                })
            });
            let (agent, events, records) = match &draft.meta.backend {
                Backend::Pi(pi) => {
                    let (agent, events) = pi_agent(
                        &draft,
                        &env,
                        env.pi(),
                        pi.session_file.as_ref(),
                        &pi.agent_dir,
                        Flavor::Pi,
                    )?;
                    (agent, events, None)
                }
                Backend::Omp(omp) => {
                    let flavor = Flavor::Omp {
                        profile: omp.profile.clone(),
                    };
                    let (agent, events) = pi_agent(
                        &draft,
                        &env,
                        env.omp(),
                        omp.session_file.as_ref(),
                        &omp.agent_dir,
                        flavor,
                    )?;
                    (agent, events, None)
                }
                Backend::Claude(claude) => {
                    // Runs claude, so off the UI thread.
                    let check = {
                        let env = env.clone();
                        async move { claude_program(&env) }
                    };
                    let program = cx.background_executor().spawn(check).await?;
                    let (agent, events, records) = claude_agent(&draft, claude, &env, program)?;
                    (agent, events, Some(records.map(Record::Claude).boxed()))
                }
                Backend::Agy(agy) => {
                    // Runs agy, so off the UI thread.
                    let check = {
                        let env = env.clone();
                        async move { agy_program(&env) }
                    };
                    let program = cx.background_executor().spawn(check).await?;
                    let (agent, events, records) = agy_agent(&draft, agy, &env, program)?;
                    (agent, events, Some(records.map(Record::Agy).boxed()))
                }
                Backend::Opencode(opencode) => {
                    // Runs opencode to find version 2, so off the UI thread.
                    let find = {
                        let env = env.clone();
                        async move { crate::opencode::program(env.vars()) }
                    };
                    let program = cx.background_executor().spawn(find).await?;
                    let (agent, events) =
                        opencode_agent(&draft, opencode, &env, program, &servers)?;
                    (agent, events, None)
                }
            };
            let tasks = records
                .map(|mut records| {
                    cx.spawn(async move |cx| {
                        while let Some(record) = records.next().await {
                            let id = id.clone();
                            let kept = owner.update(cx, |_, cx| {
                                cx.emit(ChatEvent::Recorded { id, record });
                            });
                            if kept.is_err() {
                                break;
                            }
                        }
                    })
                })
                .into_iter()
                .collect();
            Ok(StartedAgent {
                agent,
                events,
                model,
                tasks,
            })
        })
    }

    fn agent_info(&self, id: Option<&str>, _cx: &App) -> AgentInfo {
        let draft = id.and_then(|id| self.draft(id));
        agent_info::agent_info(draft.as_ref().map(|draft| &draft.meta.backend))
    }

    fn working_dir(&self, id: &str, _cx: &App) -> Option<PathBuf> {
        self.draft(id).map(|draft| draft.meta.cwd.clone())
    }

    fn path_label(&self, id: &str, path: &Path, _cx: &App) -> Option<String> {
        let draft = self.draft(id)?;
        same_path(path, &draft.draft_path()).then(|| "draft.md".to_owned())
    }

    fn header_detail(&self, id: &str, _cx: &App) -> Option<(String, String)> {
        let draft = self.draft(id)?;
        match &draft.meta.backend {
            Backend::Claude(_) => Some((
                "No project settings".to_owned(),
                "Claude Code runs this draft without project settings, CLAUDE.md, hooks or MCP \
                 servers, and may edit only the draft."
                    .to_owned(),
            )),
            Backend::Agy(_) => Some((
                "Edits the draft only".to_owned(),
                "Antigravity runs this draft with your agy settings, asks Draftmux before every \
                 file change, and may edit only the draft."
                    .to_owned(),
            )),
            Backend::Pi(pi) => {
                let dir = &pi.agent_dir;
                profile_label(dir, std::env::home_dir().as_deref())
                    .map(|label| (label, dir.display().to_string()))
            }
            Backend::Omp(omp) => omp_profile_label(
                &omp.agent_dir,
                omp.profile.as_deref(),
                std::env::home_dir().as_deref(),
            )
            .map(|label| (label, omp.agent_dir.display().to_string())),
            Backend::Opencode(_) => Some((
                "Draft only".to_owned(),
                "OpenCode runs this draft with your opencode setup, and may edit only the draft."
                    .to_owned(),
            )),
        }
    }

    fn switch_offer(&self, id: &str, _cx: &App) -> Option<SwitchOffer> {
        let draft = self.draft(id)?;
        let targets = switch::targets(&draft.meta, self.available.borrow().get(id)?);
        if targets.is_empty() {
            return None;
        }
        let from = AgentKind::of(&draft.meta.backend);
        Some(SwitchOffer {
            tooltip: "Switch agent".into(),
            targets: targets
                .into_iter()
                .map(|to| SwitchTarget {
                    key: to.key().into(),
                    info: agent_info::kind_info(to),
                    confirm: switch::confirm(from, to),
                })
                .collect(),
        })
    }

    fn banner(&self, id: &str, cx: &mut App) -> Option<AnyElement> {
        let sample = self.draft(id)?.meta.is_sample();
        sample.then(|| sample_card(theme::palette(cx)).into_any_element())
    }

    fn history_preamble(&self, id: &str, earlier: usize, _cx: &App) -> Vec<Item> {
        let Some(draft) = self.draft(id) else {
            return Vec::new();
        };
        let mut items = Vec::new();
        if let Some(summary) = &draft.meta.summary {
            items.push(Item::Summary {
                text: summary.clone(),
                expanded: false,
            });
        }
        if earlier > 0
            && let Some(source) = &draft.meta.source
        {
            let source = match source.kind {
                SourceKind::Pi => "pi",
                SourceKind::Omp => "omp",
                SourceKind::Claude => "Claude Code",
                SourceKind::Opencode => "OpenCode",
                SourceKind::Agy => "Antigravity",
            };
            let plural = if earlier == 1 { "" } else { "s" };
            items.push(Item::Notice(format!(
                "Continues the {source} session ({earlier} earlier message{plural})"
            )));
        }
        items
    }

    fn written_text(&self, id: &str, event: &Event, _cx: &App) -> Option<String> {
        let Event::ToolFinished {
            draft_write: true, ..
        } = event
        else {
            return None;
        };
        let path = self.draft(id)?.draft_path();
        match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(err) => {
                eprintln!("draftmux: reading the agent's edit: {err}");
                None
            }
        }
    }

    fn compact_instructions(&self, _id: &str, _cx: &App) -> String {
        COMPACT_INSTRUCTIONS.to_owned()
    }

    fn placeholder(&self, id: &str, cx: &App) -> SharedString {
        let quotes = self.quotes.read(cx);
        let count = quotes.quotes(&quotes.shown, cx).len();
        let agent = self.agent_info(Some(id), cx).short_name;
        match count {
            0 => format!("Ask {agent} to change the draft, or ask about the session…").into(),
            1 => format!("Ask {agent} to change the selection, or ask about it…").into(),
            n => format!("Tell {agent} what to do with these {n} selections…").into(),
        }
    }

    fn attachments(&self, id: &str, _window: &mut Window, cx: &mut App) -> Option<AnyElement> {
        let agent = self.agent_info(Some(id), cx).short_name;
        let palette = *theme::palette(cx);
        self.quotes.update(cx, |quotes, cx| {
            let shown = quotes.quotes(&quotes.shown, cx);
            if shown.is_empty() {
                quotes.quotes_listed.set(false);
                return None;
            }
            Some(quotes.chip(&shown, agent, &palette, cx))
        })
    }

    fn attach(&self, _id: &str, message: &str, cx: &mut App) -> Vec<Content> {
        let prompt = self.quotes.update(cx, |quotes, cx| {
            let attached = quotes.attached(cx);
            quotes.take(message, attached, cx)
        });
        Content::text(prompt)
    }

    fn locate_edit(&self, _id: &str, text: &str, cx: &App) -> Option<usize> {
        self.draft_editor.read(cx).text().find(text)
    }

    fn reveal_edit(&self, _id: &str, range: Range<usize>, cx: &mut App) {
        self.draft_editor.update(cx, |editor, cx| {
            editor.reveal(range.clone(), cx);
            editor.flash(vec![range], cx);
        });
    }

    fn reveal_edit_label(&self) -> SharedString {
        "Show in draft".into()
    }
}

/// Stands in for the session recap of a handed-off draft.
fn sample_card(palette: &Palette) -> impl IntoElement {
    const LEAD: &str = "Sample draft";
    let text = format!(
        "{LEAD} · no session attached. Handed-off drafts show the conversation they came from here."
    );
    let lead = HighlightStyle {
        color: Some(palette.text),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    div().px(px(12.)).pt(px(12.)).child(
        div()
            .px(px(12.))
            .py(px(10.))
            .rounded(px(10.))
            .bg(palette.card)
            .shadow(vec![
                shadow(palette.card_ring, 0., 0., 0.5),
                shadow(palette.card_drop, 1., 2., 0.),
            ])
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(palette.muted)
            .child(StyledText::new(text).with_highlights([(0..LEAD.len(), lead)])),
    )
}

/// Whether `a` and `b` name the same file. macOS volumes ignore case by
/// default, so an agent can reach the draft as `…/draftmux/…` as well as
/// `…/Draftmux/…`.
fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(target_os = "macos") {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// The request that starts a handed-off draft, with the note the handing-off
/// agent left about what to write.
fn first_draft_prompt(note: Option<&str>) -> String {
    let mut text = "Write the first draft of the message from our conversation.".to_owned();
    if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
        text.push_str("\n\nWhat to write: ");
        text.push_str(note);
    }
    text
}

/// Keeps `record` in the draft's `backend`, when it is the backend the
/// record is for.
pub fn record(backend: &mut Backend, record: &Record) {
    use draftmux_acp_rpc::Record as A;
    use draftmux_claude_rpc::Record as C;
    match (backend, record) {
        (Backend::Claude(claude), Record::Claude(record)) => match record {
            C::Transcript(path) => claude.transcript = Some(path.clone()),
            C::Model(model) => claude.model = Some(model.clone()),
            C::Effort(effort) => claude.effort = effort.clone(),
        },
        (Backend::Agy(agy), Record::Agy(record)) => match record {
            A::Session(id) => agy.session_id = Some(id.clone()),
            A::Transcript(path) => agy.transcript = Some(path.clone()),
            A::Model(model) => agy.model = Some(model.clone()),
            A::Thinking(level) => agy.thought_level = Some(level.clone()),
        },
        _ => {}
    }
}

/// The draft's agent on pi or, with [`Flavor::Omp`], on omp: `program` is
/// the executable found for it, `session_file` the draft's session.
fn pi_agent(
    draft: &Draft,
    env: &Arc<ShellEnv>,
    program: Result<&Path, shell_env::Missing>,
    session_file: Option<&PathBuf>,
    agent_dir: &Path,
    flavor: Flavor,
) -> Result<(Arc<dyn Agent>, Events), String> {
    let program = program.map_err(|err| err.to_string())?.to_path_buf();
    let session_file = session_file
        .cloned()
        .ok_or_else(|| format!("This draft has no {} session yet.", flavor.name()))?;
    let extension = crate::resources::pi_extension().map_err(|err| format!("{err:#}"))?;
    let env = env.clone();
    let spec = LaunchSpec {
        command: Arc::new(move || env.command(&program)),
        flavor,
        session_file,
        cwd: draft.meta.cwd.clone(),
        agent_dir: agent_dir.to_path_buf(),
        context_files: draft.meta.settings.context_files,
        draft: Some(DraftExtension {
            extension,
            draft_path: draft.draft_path(),
            instructions: draft.meta.settings.instructions.clone(),
            summary: summary_message(draft),
        }),
    };
    let (agent, events) = PiAgent::new(spec, IDLE_TIMEOUT, REQUEST_TIMEOUT);
    Ok((Arc::new(agent), events))
}

/// The `claude` on the login shell's PATH, once its version is supported.
/// Blocks while it runs claude.
pub(crate) fn claude_program(env: &ShellEnv) -> Result<PathBuf, String> {
    let program = env.claude().map_err(|err| err.to_string())?.to_path_buf();
    check_claude(&program, env.vars())?;
    Ok(program)
}

/// Fails unless `program`'s Claude Code version is supported. Blocks while
/// it runs claude with `env`'s allowlisted variables.
pub(crate) fn check_claude(program: &Path, env: &[(OsString, OsString)]) -> Result<(), String> {
    static SUPPORTED: SupportedVersions = SupportedVersions::new();
    SUPPORTED.check(program, || {
        let version = claude_version(program, env)?;
        eprintln!("draftmux: Claude Code {version} at {}", program.display());
        Ok(())
    })
}

/// The programs whose version a check found supported. Only a supported
/// version is remembered, so a failed check is tried again next time.
struct SupportedVersions(Mutex<Vec<PathBuf>>);

impl SupportedVersions {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    /// Runs `check` on `program` unless it passed before. The lock isn't
    /// held while `check` runs.
    fn check(
        &self,
        program: &Path,
        check: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if self.0.lock().unwrap().iter().any(|known| known == program) {
            return Ok(());
        }
        check()?;
        self.0.lock().unwrap().push(program.to_owned());
        Ok(())
    }
}

/// `program`'s Claude Code version when it is supported, else a message for
/// the user. Blocks while it runs claude with `env`'s allowlisted variables.
pub(crate) fn claude_version(
    program: &Path,
    env: &[(OsString, OsString)],
) -> Result<String, String> {
    let command = draftmux_claude_rpc::version_command(program, env);
    let output = draftmux_process::run("Claude Code", command, None, VERSION_TIMEOUT, None)?;
    draftmux_claude_rpc::check_version(program, &output)
}

/// The `agy` on the login shell's PATH, once its version is supported.
/// Blocks while it runs agy.
pub(crate) fn agy_program(env: &ShellEnv) -> Result<PathBuf, String> {
    let program = find_agy(env)?;
    check_agy(&program, env.vars())?;
    Ok(program)
}

/// The `agy` on the login shell's PATH, without running it.
pub(crate) fn find_agy(env: &ShellEnv) -> Result<PathBuf, String> {
    env.find(draftmux_acp_rpc::agy::PROGRAM).ok_or_else(|| {
        let mut message = "Antigravity's agy wasn't found on your login shell's PATH. Install \
                           agy or add its directory to PATH in your shell profile, then restart \
                           Draftmux."
            .to_owned();
        if let Some(err) = env.capture_error() {
            message.push_str(&format!(
                " (Couldn't read the login shell environment: {err}.)"
            ));
        }
        message
    })
}

/// Fails unless `program`'s agy version is supported. Blocks while it runs
/// agy with `env`.
pub(crate) fn check_agy(program: &Path, env: &[(OsString, OsString)]) -> Result<(), String> {
    static SUPPORTED: SupportedVersions = SupportedVersions::new();
    SUPPORTED.check(program, || {
        let mut command = std::process::Command::new(program);
        command.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
        draftmux_acp_rpc::agy::version_args(&mut command);
        let output = draftmux_process::run("Antigravity", command, None, VERSION_TIMEOUT, None)?;
        let version = draftmux_acp_rpc::agy::check_version(&output)?;
        eprintln!("draftmux: Antigravity {version} at {}", program.display());
        Ok(())
    })
}

/// The file an Antigravity draft's conversation is recorded in.
pub(crate) fn agy_transcript(draft: &Draft, agy: &AgySession) -> PathBuf {
    agy.transcript
        .clone()
        .unwrap_or_else(|| draft.session_dir().join("conversation.jsonl"))
}

fn agy_agent(
    draft: &Draft,
    agy: &AgySession,
    env: &Arc<ShellEnv>,
    program: PathBuf,
) -> Result<(Arc<dyn Agent>, Events, draftmux_acp_rpc::Records), String> {
    let env = env.clone();
    let session = draftmux_acp_rpc::DraftSession {
        command: Arc::new(move || {
            let mut command = env.command(&program);
            command.args(draftmux_acp_rpc::agy::acp_args());
            command
        }),
        cwd: draft.meta.cwd.clone(),
        session_id: agy.session_id.clone(),
        model: agy.model.clone(),
        thinking: agy.thought_level.clone(),
        transcript: agy_transcript(draft, agy),
    };
    let context = draft_context(draft);
    let (agent, events, records) =
        AcpDraftAgent::new(session, draftmux_acp_rpc::agy::FLAVOR, AGY_CONFIG, context)?;
    Ok((Arc::new(agent), events, records))
}

/// `draft`'s Claude Code session, from its descriptor.
pub(crate) fn draft_session(draft: &Draft, claude: &ClaudeSession) -> DraftSession {
    DraftSession {
        id: claude.session_id.to_string(),
        dir: draft.session_dir(),
        config_dir: claude.config_dir.clone(),
        fork_boundary: claude.fork.as_ref().map(|fork| fork.boundary.to_string()),
        transcript: claude.transcript.clone(),
    }
}

fn claude_agent(
    draft: &Draft,
    claude: &ClaudeSession,
    env: &ShellEnv,
    program: PathBuf,
) -> Result<(Arc<dyn Agent>, Events, ClaudeRecords), String> {
    let spec = draftmux_claude_rpc::LaunchSpec {
        program,
        cwd: draft.meta.cwd.clone(),
        env: env.vars().to_vec(),
        extra_env: Vec::new(),
        model: claude.model.clone(),
        effort: claude.effort.clone(),
        tools: Vec::new(),
        setting_sources: Vec::new(),
        session: Some(draftmux_claude_rpc::Session::Draft(draft_session(
            draft, claude,
        ))),
        hooks: Vec::new(),
        mcp_servers: Vec::new(),
        permission_prompt: false,
        system_prompt: None,
    };
    let context = draft_context(draft);
    let (agent, events, records) = ClaudeAgent::new(spec, CLAUDE_CONFIG, context)?;
    Ok((Arc::new(agent), events, records))
}

/// What `draft`'s agent is told about it.
fn draft_context(draft: &Draft) -> DraftContext {
    DraftContext {
        draft_path: draft.draft_path(),
        instructions: draft.meta.settings.instructions.clone().unwrap_or_default(),
        target: Box::new(target_syntax(draft)),
        summary: summary_message(draft),
    }
}

/// For a draft started from a summary, the message that tells its agent so.
fn summary_message(draft: &Draft) -> Option<String> {
    let summary = draft.meta.summary.as_deref()?;
    // An opencode session or Antigravity conversation is no file the agent
    // could read, and a draft opened with `--no-session` has no source.
    let transcript = draft
        .meta
        .source
        .as_ref()
        .filter(|source| {
            matches!(
                source.kind,
                SourceKind::Pi | SourceKind::Omp | SourceKind::Claude
            )
        })
        .map(|source| source.path.as_path());
    Some(draftmux_agent::summary_message(summary, transcript))
}

fn opencode_agent(
    draft: &Draft,
    session: &OpencodeSession,
    env: &ShellEnv,
    program: PathBuf,
    servers: &ChatServers,
) -> Result<(Arc<dyn Agent>, Events), String> {
    let cwd = draft.meta.cwd.clone();
    let spec = draftmux_opencode_rpc::LaunchSpec {
        command: crate::opencode::command_factory(program, env.vars().to_vec(), cwd.clone()),
        session: session.session_id.clone(),
        // Set by `OpencodeAgent::new`.
        permissions: Vec::new(),
        archived: true,
    };
    let config = draftmux_opencode_rpc::Config {
        idle_timeout: IDLE_TIMEOUT,
        request_timeout: REQUEST_TIMEOUT,
        ..Default::default()
    };
    let context = draft_context(draft);
    let (agent, events) = draftmux_opencode_rpc::OpencodeAgent::new(spec, config, context, &cwd)?;
    let agent = Arc::new(agent);
    servers.register(&draft.id, &agent);
    Ok((agent, events))
}

/// Reads `draft`'s target from its `meta.json`, which the app keeps
/// current, as the pi extension does; the last one read if that fails.
fn target_syntax(draft: &Draft) -> impl Fn() -> Option<String> + std::marker::Send + Sync + use<> {
    let store = draft.dir.parent().map(Store::new);
    let id = draft.id.clone();
    let last = Mutex::new(draft.meta.target);
    move || {
        let mut last = last.lock().unwrap();
        if let Some(Ok(loaded)) = store.as_ref().map(|store| store.load(&id)) {
            *last = loaded.meta.target;
        }
        Some(crate::selection::syntax(*last).to_owned())
    }
}

/// What the header says about an omp draft's profile: a named profile's
/// name, a folder outside omp's profiles as a path, nothing for omp's
/// default profile.
fn omp_profile_label(
    dir: &std::path::Path,
    name: Option<&str>,
    home: Option<&std::path::Path>,
) -> Option<String> {
    if let Some(name) = name {
        return Some(format!("{name} profile"));
    }
    if home.is_some_and(|home| dir == home.join(".omp/agent")) {
        return None;
    }
    Some(crate::drafts::tilde(dir, home))
}

/// Show custom agent directories; the standard Pi directory needs no label.
fn profile_label(dir: &std::path::Path, home: Option<&std::path::Path>) -> Option<String> {
    if dir.as_os_str().is_empty() || home.is_some_and(|home| dir == home.join(".pi/agent")) {
        return None;
    }
    Some(crate::drafts::tilde(dir, home))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_profile_uses_only_the_drafts_directory() {
        use std::path::Path;
        let home = Some(Path::new("/home/user"));
        assert_eq!(
            profile_label(Path::new("/home/user/.pi-work/agent"), home),
            Some("~/.pi-work/agent".into())
        );
        assert_eq!(profile_label(Path::new("/home/user/.pi/agent"), home), None);
        assert_eq!(
            profile_label(Path::new("/other/.pi/agent"), home),
            Some("/other/.pi/agent".into())
        );
        assert_eq!(
            profile_label(Path::new("/custom/work/agent"), home),
            Some("/custom/work/agent".into())
        );
        assert_eq!(
            profile_label(Path::new("/home/user/.pi/agent"), None),
            Some("/home/user/.pi/agent".into())
        );
        assert_eq!(profile_label(Path::new(""), home), None);
    }

    #[test]
    fn header_names_omp_profiles_but_not_the_default() {
        use std::path::Path;
        let home = Some(Path::new("/home/user"));
        let work = Path::new("/home/user/.omp/profiles/work/agent");
        assert_eq!(
            omp_profile_label(work, Some("work"), home),
            Some("work profile".into())
        );
        assert_eq!(
            omp_profile_label(Path::new("/home/user/.omp/agent"), None, home),
            None
        );
        assert_eq!(
            omp_profile_label(Path::new("/other/agent"), None, home),
            Some("/other/agent".into())
        );
    }

    #[test]
    fn a_summary_names_the_source_transcript_only_for_a_session_file() {
        use draftmux_storage::{NewDraft, Source, Store, Target};
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let draft = |source: Source| {
            store
                .create(
                    NewDraft {
                        target: Target::Github,
                        title: String::new(),
                        source: Some(source),
                        cwd: "/tmp/repo".into(),
                        note: None,
                        summary: Some("The reviewer is Odile.".into()),
                        settings: Default::default(),
                        text: String::new(),
                        file: None,
                        on_send: None,
                    },
                    Backend::Agy(Default::default()),
                )
                .unwrap()
        };
        let transcript = std::path::absolute("/s/a.jsonl").unwrap();
        let file = summary_message(&draft(Source::file(SourceKind::Claude, &transcript))).unwrap();
        assert!(file.contains(&transcript.display().to_string()), "{file}");
        let agy = summary_message(&draft(Source::agy("conv-1"))).unwrap();
        assert!(agy.contains("The reviewer is Odile."), "{agy}");
        assert!(!agy.contains("transcript"), "{agy}");
    }

    /// A version check passes once per program; a failed one runs again.
    #[test]
    fn only_a_supported_version_is_remembered() {
        let supported = SupportedVersions::new();
        let runs = std::cell::Cell::new(0);
        let check = |result: Result<(), String>| {
            || {
                runs.set(runs.get() + 1);
                result
            }
        };
        let (a, b) = (Path::new("/bin/a"), Path::new("/bin/b"));
        assert!(supported.check(a, check(Err("old".into()))).is_err());
        assert!(supported.check(a, check(Ok(()))).is_ok());
        assert!(supported.check(a, check(Err("unseen".into()))).is_ok());
        assert!(supported.check(b, check(Err("old".into()))).is_err());
        assert_eq!(runs.get(), 3);
    }

    #[test]
    fn the_draft_is_shown_by_name() {
        let draft = Path::new("/Users/me/Library/Application Support/Draftmux/drafts/d1/draft.md");
        assert!(same_path(draft, draft));
        assert!(!same_path(Path::new("/repo/draft.md"), draft));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_draft_is_recognized_in_any_case_on_macos() {
        let draft = Path::new("/Users/me/Library/Application Support/Draftmux/drafts/d1/draft.md");
        assert!(same_path(
            Path::new("/Users/me/Library/Application Support/draftmux/drafts/d1/draft.md"),
            draft,
        ));
    }
}
