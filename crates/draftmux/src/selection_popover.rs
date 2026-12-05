//! The selection actions popover: actions for the editor selection, then the
//! options the draft's agent returns, in a blurred popup window above the selection. A selection made in the preview selects its
//! markdown in the editor, and the popover then sits above the preview's
//! selection instead.
//!
//! Comment swaps the items for a field: what's written there goes to the
//! chat's agent with the selections quoted, as if sent from the chat, and
//! the popover closes. With several selections (see
//! [`Editor::extra_selections`]) the popover shows their count and only
//! Comment: the selection actions are prompts written for one selection, so
//! they don't apply to several.
//!
//! The popover is a separate panel window. On Wayland, where windows can't
//! be placed in screen coordinates, it's a popup anchored to the main window
//! at its edge facing the selection. gpui can't anchor popups on macOS or
//! X11, so there it's a `WindowKind::PopUp` panel placed in screen
//! coordinates. It holds no state of its own: [`SelectionPopover`] owns the
//! state, and the panel is resized, reopened or closed to match it after
//! each frame of the main window. gpui can't move a window, but a resize
//! keeps a `PopUp`'s bottom edge and an anchored popup's anchored edge, so
//! the popover grows in place while that edge stays put.
//!
//! The main window keeps keyboard focus, so the editor keeps its selection
//! highlight; the popover's keys are bound in key contexts around the editor
//! (see [`SelectionPopover::wrap`]). A click makes the panel key only until
//! the mouse button is released. The comment field is the exception: the
//! panel stays key while it's shown, and the main window keeps the editor
//! focused behind it.
//!
//! The panel floats above other apps' windows, so it closes while the app
//! is inactive and opens again once the main window is active. Losing focus
//! never dismisses the popover itself: its actions, running call and options
//! stay until the user picks one or dismisses it.
//!
//! Continuing the sentence at the cursor runs the same agent call about the
//! empty selection there. `ContinueOptions` shows its options in the
//! popover, placed at the caret. `ContinueSentence` streams one
//! continuation into the editor's ghost (see [`Editor::set_ghost`]), which
//! the user accepts or dismisses in the editor; the call ends with the
//! ghost, which goes when focus leaves the editor but stays while the app is
//! inactive. Starting either ends the other.
//!
//! An action's call outlives the popover. Dismissing the popover while the
//! call runs parks it as a request on its passage, which the editor keeps as
//! the text changes (see [`Editor::track`]): edits elsewhere move it, and an
//! edit that touches it discards it with its call, since the options were
//! written for the old wording. Several requests run at once. Each shows as
//! a tint on its passage and a badge in the left margin, a spinner while its
//! call runs and a dot once its options wait; the badge, a click on the
//! passage, or `⌥↓` and `⌥↑` reopen its options in the popover. Finished
//! options are kept only until they're shown: dismissing them then discards
//! the request, as `⌘⌫` does at any time, unless `⇥` keeps them. A new
//! request on text a request covers replaces it. A request's badge and options stay
//! in the pane it was made in, the editor's or the preview's, and move to
//! the other while that one is hidden.

mod badges;
mod calls;
mod panel;
mod state;
mod view;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use draftmux_storage::{Backend, Draft, Store, Target};
use editor::{Editor, EditorEvent, TrackedId};
use gpui::{
    Action, AnyElement, AnyWindowHandle, App, Bounds, Context, Entity, EventEmitter, FocusHandle,
    Focusable, KeyBinding, Pixels, SharedString, Size, Subscription, Task, Window, actions,
    prelude::*, px,
};

use crate::app_settings::AppSettings;
use crate::opencode::ChatServers;
use crate::selection::{Action as SelectionAction, Agent, Warm};
use badges::BadgeTrail;
use calls::Call;
use draftmux_ui::selectable::{SelectionStarted, TextSelection, TrackedClicked};
use draftmux_ui::theme;
use panel::Panel;
use state::{Effect, Mode, RequestId};

type State = state::State<TrackedId>;
type Outcome = state::Outcome<TrackedId>;
actions!(
    selection_popover,
    [
        Dismiss,
        Confirm,
        Next,
        Previous,
        Back,
        ContinueSentence,
        ContinueOptions,
        NextRequest,
        Keep,
        PreviousRequest,
        Discard
    ]
);

/// Applies the option with this index.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = selection_popover, no_json)]
pub struct Pick(pub usize);

/// Key contexts around the editor while the popover is shown.
const POPOVER_CONTEXT: &str = "SelectionPopover";
const RESULTS_CONTEXT: &str = "SelectionResults";
/// Around the comment field, in the panel.
const COMMENT_CONTEXT: &str = "SelectionComment";
/// Around the draft's editor, always: the continue keys are bound there and
/// not in other editors.
const DRAFT_EDITOR_CONTEXT: &str = "DraftEditor";
/// Around the draft's editor while it has requests, for the keys that move
/// between them.
const REQUESTS_CONTEXT: &str = "SelectionRequests";
/// Around the editor while the popover shows a request, which it can
/// discard.
const REQUEST_CONTEXT: &str = "SelectionRequest";

/// How long the selection must stay put before the popover appears, so
/// shift-arrow selections don't flash it on every step.
const SHOW_DELAY: Duration = Duration::from_millis(200);
const PADDING: Pixels = px(5.);
const RESULTS_WIDTH: Pixels = px(380.);

pub fn init(cx: &mut App) {
    let mut bindings = Vec::new();
    // The editor, or the preview when the selection was made there.
    for focused in ["Editor", draftmux_ui::selectable::KEY_CONTEXT] {
        let requests = Some(format!("{REQUESTS_CONTEXT} > {focused}"));
        bindings.extend([
            KeyBinding::new("alt-down", NextRequest, requests.as_deref()),
            KeyBinding::new("alt-up", PreviousRequest, requests.as_deref()),
        ]);
        let popover = Some(format!("{POPOVER_CONTEXT} > {focused}"));
        let results = Some(format!("{RESULTS_CONTEXT} > {focused}"));
        bindings.extend([
            KeyBinding::new("escape", Dismiss, popover.as_deref()),
            KeyBinding::new("up", Previous, popover.as_deref()),
            KeyBinding::new("down", Next, popover.as_deref()),
            KeyBinding::new("enter", Confirm, popover.as_deref()),
            KeyBinding::new("up", Previous, results.as_deref()),
            KeyBinding::new("down", Next, results.as_deref()),
            KeyBinding::new("enter", Confirm, results.as_deref()),
        ]);
        let request = Some(format!("{REQUEST_CONTEXT} > {focused}"));
        bindings.push(KeyBinding::new(
            editor::secondary!("backspace"),
            Discard,
            request.as_deref(),
        ));
        bindings.push(KeyBinding::new("tab", Keep, results.as_deref()));
        for (index, key) in ["1", "2", "3", "4", "5", "6", "7", "8", "9"]
            .into_iter()
            .enumerate()
        {
            bindings.push(KeyBinding::new(key, Pick(index), results.as_deref()));
        }
    }
    // Enter sends the comment; shift-enter still inserts a newline.
    let comment = Some(format!("{COMMENT_CONTEXT} > Editor"));
    bindings.extend([
        KeyBinding::new("enter", Confirm, comment.as_deref()),
        KeyBinding::new("escape", Back, comment.as_deref()),
    ]);
    let draft_editor = Some(format!("{DRAFT_EDITOR_CONTEXT} > Editor"));
    bindings.extend([
        KeyBinding::new(
            editor::secondary!("enter"),
            ContinueSentence,
            draft_editor.as_deref(),
        ),
        KeyBinding::new(
            editor::secondary!("alt-enter"),
            ContinueOptions,
            draft_editor.as_deref(),
        ),
    ]);
    // Bound after the editor's keys, so these win at the same depth.
    cx.bind_keys(bindings);
}

pub enum SelectionPopoverEvent {
    /// The text the user wrote in the comment field about the editor's
    /// selections: send it to the chat's agent with them quoted.
    Comment(String),
    /// The user replaced the selection with an option from the draft's
    /// agent: the draft read `before`, now reads `text`, and the option
    /// came from the action named `prompt`.
    OptionApplied {
        before: String,
        text: String,
        prompt: SharedString,
    },
    /// Continuing the sentence into the ghost failed, for this reason.
    ContinueFailed(String),
}

impl EventEmitter<SelectionPopoverEvent> for SelectionPopover {}

/// The popover for one editor's selection.
pub struct SelectionPopover {
    editor: Entity<Editor>,
    main: AnyWindowHandle,
    draft: Option<Draft>,
    /// What the popover shows, the parked requests and the ghost's progress.
    state: State,
    /// The calls of the requests and the ghost, until they end.
    calls: HashMap<RequestId, Call>,
    /// The comment field, while the popover shows it.
    comment: Option<CommentField>,
    panel: Option<Panel>,
    /// The popover content's size, measured by the panel after layout.
    content_size: Option<Size<Pixels>>,
    /// The staged options' size, measured by a hidden copy in the panel.
    /// It's theirs only while the state has staged options.
    staged_size: Option<Size<Pixels>>,
    /// When what the popover shows started fading in.
    faded: Option<Instant>,
    /// The editor pane in window coordinates, measured by [`Self::wrap`].
    pane: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The preview's selection, which the editor's mirrors while it has one.
    preview: Entity<TextSelection>,
    /// The preview pane in window coordinates, measured by
    /// [`Self::wrap_preview`].
    preview_pane: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Whether the editor's and the preview's panes are shown, for where a
    /// request's badge and options go.
    panes_shown: Cell<(bool, bool)>,
    /// Where badges were drawn, so one can fade out there after its request
    /// is gone.
    trail: Rc<RefCell<BadgeTrail>>,
    /// Remembers whether the user has added a selection, after which the
    /// hint on how to is hidden.
    store: Store,
    show_add_hint: bool,
    pending_show: Option<Task<()>>,
    reconcile_scheduled: bool,
    /// The panel is being opened; it is set once it has.
    opening: bool,
    /// The app lost focus: the panel, which would float above other apps,
    /// stays closed until the main window is active again. The popover keeps
    /// its state meanwhile, so a running call goes on and its options wait.
    hidden: bool,
    main_bounds: Option<Bounds<Pixels>>,
    /// An agent started when the popover opened, for the next call to take.
    warm: Arc<Mutex<Option<Warm>>>,
    /// The chat's opencode agents, whose servers calls on opencode run on.
    opencode: ChatServers,
    _subscriptions: Vec<Subscription>,
}

/// The comment field, which follows its text while it's shown.
struct CommentField {
    field: Entity<Editor>,
    _observer: Subscription,
}

impl SelectionPopover {
    pub fn new(
        editor: Entity<Editor>,
        preview: Entity<TextSelection>,
        store: Store,
        opencode: ChatServers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor_focus = editor.read(cx).focus_handle(cx);
        let preview_focus = preview.read(cx).focus_handle(cx);
        // Focus moving out of both panes, to the chat's composer for one,
        // dismisses the popover; the selection itself stays.
        let focus_out = |handle: &FocusHandle, window: &mut Window, cx: &mut Context<Self>| {
            let panes = [editor_focus.clone(), preview_focus.clone()];
            cx.on_focus_out(handle, window, move |this, _, window, cx| {
                if !panes.iter().any(|pane| pane.contains_focused(window, cx)) {
                    this.dismiss(cx);
                }
            })
        };
        let subscriptions = vec![
            focus_out(&editor_focus, window, cx),
            focus_out(&preview_focus, window, cx),
            // Leaving the app keeps the editor focused: the ghost stays.
            cx.on_focus_out(&editor_focus, window, {
                let editor_focus = editor_focus.clone();
                move |this, _, window, cx| {
                    if !editor_focus.contains_focused(window, cx) {
                        this.end_ghost(cx);
                    }
                }
            }),
            cx.subscribe(&editor, |this, _, event, cx| this.editor_event(event, cx)),
            // A press in the preview leaves reopened options, as a press in
            // the editor does by moving the caret; the selection mirrored
            // into the editor needn't change.
            cx.subscribe(&preview, |this, _, _: &SelectionStarted, cx| {
                if this.state.open().is_some_and(|open| open.reopened) {
                    this.dismiss(cx);
                }
            }),
            // A click on a parked passage in the preview reopens it there.
            cx.subscribe(&preview, |this, _, TrackedClicked(tag), cx| {
                let id = this
                    .state
                    .parked()
                    .iter()
                    .filter_map(|open| open.passage)
                    .find(|id| u64::from(*id) == *tag);
                if let Some(id) = id {
                    this.reopen_clicked(id, true, cx);
                }
            }),
            cx.observe(&editor, |this, _, cx| this.schedule_reconcile(cx)),
            cx.observe(&AppSettings::global(cx), |this, settings, cx| {
                let actions = settings.read(cx).settings.selection_actions();
                let outcome = this.state.set_actions(actions);
                this.carry_out(outcome, cx);
            }),
            // gpui can't move the panel along with the window. Activation
            // changes report bounds too, unchanged.
            cx.observe_window_bounds(window, move |this, window, cx| {
                let bounds = window.bounds();
                if this.main_bounds.replace(bounds) != Some(bounds) {
                    this.dismiss(cx);
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.unhide(cx);
                } else {
                    this.hide_unless_app_active(cx);
                }
            }),
        ];
        Self {
            editor,
            main: window.window_handle(),
            draft: None,
            state: State::default(),
            calls: HashMap::new(),
            comment: None,
            panel: None,
            content_size: None,
            staged_size: None,
            faded: None,
            pane: Rc::new(Cell::new(None)),
            preview,
            preview_pane: Rc::new(Cell::new(None)),
            panes_shown: Cell::new((true, true)),
            trail: Rc::default(),
            show_add_hint: !store.selection_added(),
            store,
            pending_show: None,
            reconcile_scheduled: false,
            opening: false,
            hidden: false,
            main_bounds: Some(window.bounds()),
            warm: Arc::default(),
            opencode,
            _subscriptions: subscriptions,
        }
    }

    pub fn set_draft(&mut self, draft: Option<Draft>, cx: &mut Context<Self>) {
        self.draft = draft;
        self.dismiss(cx);
        let outcome = self.state.discard_parked();
        self.carry_out(outcome, cx);
        self.end_ghost(cx);
        self.drop_warm(cx);
    }

    /// Takes the current draft's newer metadata, such as its agent's model,
    /// for later calls, leaving the popover as it is.
    pub fn refresh_draft(&mut self, draft: Option<Draft>) {
        if self.draft.as_ref().map(|d| &d.id) == draft.as_ref().map(|d| &d.id) {
            self.draft = draft;
        }
    }

    /// Wraps the editor pane: adds the popover's key contexts and actions,
    /// and measures the pane for placing the popover.
    pub fn wrap(this: &Entity<Self>, editor: impl IntoElement, cx: &App) -> AnyElement {
        let pane = this.read(cx).pane.clone();
        Self::wrap_pane(this, editor, pane, false, cx)
    }

    /// Wraps the preview pane like [`Self::wrap`] wraps the editor's. The
    /// preview scrolls without the editor knowing, so while the popover is
    /// over the preview it is placed again after every frame.
    pub fn wrap_preview(this: &Entity<Self>, preview: impl IntoElement, cx: &App) -> AnyElement {
        let pane = this.read(cx).preview_pane.clone();
        Self::wrap_pane(this, preview, pane, true, cx)
    }

    /// Tells whether the editor's and the preview's panes are shown, so a
    /// request shows in the other while its own pane is hidden.
    pub fn set_panes_shown(&self, editor: bool, preview: bool) {
        self.panes_shown.set((editor, preview));
    }

    /// Whether the popover goes over the preview: for a selection made
    /// there, and for a request reopened while the editor is hidden.
    /// Continuing at the cursor is otherwise in the editor.
    fn in_preview(&self, cx: &App) -> bool {
        match self.state.open() {
            Some(open) if open.reopened => open.shows_in_preview(self.panes_shown.get()),
            Some(open) if open.range.is_empty() => false,
            _ => self.preview.read(cx).range().is_some(),
        }
    }

    /// Whether a draft is focused that selection calls can run on: any
    /// Claude Code, Antigravity or opencode draft, and a pi or omp draft
    /// with a session.
    fn available(&self, cx: &App) -> bool {
        !self.editor.read(cx).is_read_only()
            && self
                .draft
                .as_ref()
                .is_some_and(|draft| match &draft.meta.backend {
                    Backend::Pi(pi) => pi.session_file.is_some(),
                    Backend::Omp(omp) => omp.session_file.is_some(),
                    Backend::Claude(_) | Backend::Agy(_) | Backend::Opencode(_) => true,
                })
    }

    /// The name of the agent the draft runs on, which comments go to.
    fn agent(&self) -> &'static str {
        self.draft
            .as_ref()
            .map_or(Agent::Pi, |draft| Agent::of(&draft.meta.backend))
            .name()
    }

    /// The format of the current draft, which its options are shown in.
    fn target(&self) -> Target {
        self.draft
            .as_ref()
            .map_or(Target::Github, |draft| draft.meta.target)
    }

    fn editor_event(&mut self, event: &EditorEvent, cx: &mut Context<Self>) {
        match event {
            EditorEvent::GhostAccepted(text) => {
                let remaining = self
                    .editor
                    .read(cx)
                    .ghost()
                    .map(|ghost| ghost.text.is_empty());
                let outcome = self.state.ghost_accepted(text, remaining);
                self.carry_out(outcome, cx);
            }
            EditorEvent::GhostDismissed => {
                let outcome = self.state.drop_ghost();
                self.carry_out(outcome, cx);
            }
            EditorEvent::TrackedClicked(id) => self.reopen_clicked(*id, false, cx),
            EditorEvent::Edited => {
                let editor = self.editor.read(cx);
                let outcome = self.state.drop_touched(|id| editor.tracked(id));
                self.carry_out(outcome, cx);
                self.dismiss(cx);
            }
            EditorEvent::SelectionChanged(range) => {
                if self
                    .state
                    .open()
                    .is_some_and(|open| open.reopened || open.range != *range)
                {
                    self.dismiss(cx);
                }
                self.pending_show = None;
                if !range.is_empty() && self.state.open().is_none() {
                    self.schedule_show(range.clone(), cx);
                }
            }
            // Adding or dropping a selection changes what the popover offers.
            EditorEvent::ExtraSelectionsChanged => {
                if self.show_add_hint && !self.editor.read(cx).extra_selections().is_empty() {
                    self.show_add_hint = false;
                    if let Err(err) = self.store.mark_selection_added() {
                        eprintln!("draftmux: remembering the added selection: {err:#}");
                    }
                }
                self.dismiss(cx);
                let range = self.editor.read(cx).selected_range();
                if !range.is_empty() {
                    self.schedule_show(range, cx);
                }
            }
        }
    }

    /// Shows the actions once the selection has settled, the mouse button
    /// is up and the editor's context menu is closed.
    fn schedule_show(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        self.pending_show = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SHOW_DELAY).await;
                let Ok(selecting) = this.update(cx, |this, cx| {
                    let editor = this.editor.read(cx);
                    editor.is_selecting()
                        || editor.is_context_menu_open()
                        || this.preview.read(cx).is_dragging()
                }) else {
                    return;
                };
                if !selecting {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                this.pending_show = None;
                let editor = this.editor.read(cx);
                if this.state.open().is_some()
                    || editor.selected_range() != range
                    || !this.available(cx)
                {
                    return;
                }
                let (text, mode) = (editor.text().to_string(), this.items_mode(cx));
                let outcome = this.state.show(range, text, mode);
                this.carry_out(outcome, cx);
                this.prestart(cx);
            })
            .ok();
        }));
    }

    /// The items for the editor's selections: the actions for one, Comment
    /// for several.
    fn items_mode(&self, cx: &App) -> Mode {
        match self.editor.read(cx).selected_ranges().len() {
            1 => Mode::Actions(
                AppSettings::global(cx)
                    .read(cx)
                    .settings
                    .selection_actions(),
            ),
            count => Mode::Several(count),
        }
    }

    /// Closes the popover. A request it shows is parked, with its call
    /// and options.
    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        let outcome = self.state.dismiss(persistent_bubbles(cx));
        self.carry_out(outcome, cx);
    }

    /// Closes the popover, parking the request it shows with its options
    /// even once they've been seen.
    fn keep(&mut self, cx: &mut Context<Self>) {
        let outcome = self.state.keep(persistent_bubbles(cx));
        self.carry_out(outcome, cx);
    }

    /// Discards the request the popover shows, ending its call.
    fn discard(&mut self, cx: &mut Context<Self>) {
        let outcome = self.state.discard();
        self.carry_out(outcome, cx);
    }

    /// Shows the parked request on the passage `id` in the popover, parking
    /// what it showed.
    fn engage(&mut self, id: TrackedId, cx: &mut Context<Self>) {
        let outcome = self.state.engage(id, persistent_bubbles(cx));
        self.carry_out(outcome, cx);
    }

    /// Reopens the parked request `id` whose passage was clicked, in the
    /// pane clicked, the preview's or the editor's, which it then belongs
    /// to.
    fn reopen_clicked(&mut self, id: TrackedId, in_preview: bool, cx: &mut Context<Self>) {
        let outcome = self
            .state
            .reopen_clicked(id, in_preview, persistent_bubbles(cx));
        self.carry_out(outcome, cx);
    }

    /// Shows the next request in the text after the one shown, or after the
    /// caret; with `forward` false, the previous one.
    fn cycle(&mut self, forward: bool, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let caret = editor.selected_range().start;
        let outcome = self.state.cycle(
            forward,
            caret,
            |id| editor.tracked(id),
            persistent_bubbles(cx),
        );
        self.carry_out(outcome, cx);
    }

    fn set_highlight(&mut self, index: usize, cx: &mut Context<Self>) {
        let outcome = self.state.set_highlight(index);
        self.carry_out(outcome, cx);
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let outcome = self.state.move_highlight(delta);
        self.carry_out(outcome, cx);
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        match self.state.confirm() {
            Some(state::Confirm::Apply(index)) => self.apply(index, cx),
            Some(state::Confirm::Pick(index)) => self.pick_action(index, cx),
            Some(state::Confirm::StartComment) => self.start_comment(cx),
            Some(state::Confirm::SendComment) => self.send_comment(cx),
            None => {}
        }
    }

    fn pick_action(&mut self, index: usize, cx: &mut Context<Self>) {
        match self.state.pick(index) {
            Some(state::Pick::StartComment) => self.start_comment(cx),
            Some(state::Pick::Run {
                action,
                label,
                name,
            }) => self.run(action, label, name, cx),
            None => {}
        }
    }

    /// Swaps the items for the comment field and gives it the keyboard.
    fn start_comment(&mut self, cx: &mut Context<Self>) {
        let field = theme::editor(view::comment_style, cx);
        // Typing grows the field, and the panel with it.
        let observer = cx.subscribe(&field, |this, _, event, cx| {
            if matches!(event, EditorEvent::Edited) {
                this.changed(cx);
            }
        });
        let outcome = self.state.start_comment();
        self.carry_out(outcome, cx);
        self.comment = Some(CommentField {
            field,
            _observer: observer,
        });
        self.focus_comment(cx);
    }

    /// The comment field, while the popover shows it.
    fn comment_field(&self) -> Option<&Entity<Editor>> {
        self.comment
            .as_ref()
            .filter(|_| self.state.commenting())
            .map(|comment| &comment.field)
    }

    /// Leaves the comment field for the items it replaced, with Comment
    /// highlighted.
    fn back(&mut self, cx: &mut Context<Self>) {
        let items = self.items_mode(cx);
        if let Some(outcome) = self.state.back(items) {
            self.carry_out(outcome, cx);
            self.focus_main(cx);
        }
    }

    /// Hands the comment to the chat and closes the popover.
    fn send_comment(&mut self, cx: &mut Context<Self>) {
        let Some(field) = self.comment_field() else {
            return;
        };
        let text = field.read(cx).text().trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.dismiss(cx);
        self.focus_main(cx);
        cx.emit(SelectionPopoverEvent::Comment(text));
    }

    /// Runs `action` about the shown popover's selection, as a request with
    /// `label` beside its spinner and `name` in the edit history.
    fn run(
        &mut self,
        action: SelectionAction,
        label: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = self.state.open() else {
            return;
        };
        let (text, range) = (open.text.clone(), open.range.clone());
        let id = self.state.next_id();
        let outcome = match self.call(id, text, range.clone(), action, cx) {
            Ok(()) => {
                let from_preview = self.in_preview(cx);
                let passage = self.editor.update(cx, |editor, cx| editor.track(range, cx));
                let editor = self.editor.read(cx);
                self.state.started(
                    id,
                    label,
                    passage,
                    |id| editor.tracked(id),
                    name,
                    from_preview,
                )
            }
            Err(err) => self.state.failed(err),
        };
        self.carry_out(outcome, cx);
    }

    /// Collapses the editor's selections to the end of the selection, where
    /// a continuation goes, and returns the caret; `None` when the draft
    /// can't be continued now.
    fn continue_at(&mut self, cx: &mut Context<Self>) -> Option<usize> {
        if self.draft.is_none() || self.editor.read(cx).is_read_only() {
            return None;
        }
        Some(self.editor.update(cx, |editor, cx| {
            let end = editor.selected_range().end;
            editor.set_extra_selections(Vec::new(), cx);
            editor.select_range(end..end, cx);
            end
        }))
    }

    /// Shows options for continuing the sentence at the cursor.
    fn continue_options(&mut self, cx: &mut Context<Self>) {
        self.end_ghost(cx);
        self.dismiss(cx);
        let Some(at) = self.continue_at(cx) else {
            return;
        };
        // After the collapse's events, which would dismiss the popover.
        let this = cx.entity();
        cx.defer(move |cx| {
            this.update(cx, |this, cx| {
                let editor = this.editor.read(cx);
                if editor.selected_range() != (at..at) {
                    return;
                }
                let text = editor.text().to_string();
                let outcome = this.state.show(at..at, text, Mode::Error(String::new()));
                this.carry_out(outcome, cx);
                this.run(
                    SelectionAction::Continue { text: false },
                    "Continuing…".into(),
                    "Continue".into(),
                    cx,
                );
            })
        });
    }

    /// Streams a continuation of the sentence at the cursor into the
    /// editor's ghost; a ghost already showing is accepted first.
    fn continue_sentence(&mut self, cx: &mut Context<Self>) {
        let outcome = self.state.drop_ghost();
        self.carry_out(outcome, cx);
        self.editor.update(cx, |editor, cx| editor.accept_ghost(cx));
        self.dismiss(cx);
        let Some(at) = self.continue_at(cx) else {
            return;
        };
        let text = self.editor.read(cx).text().to_string();
        let id = self.state.next_id();
        match self.call(
            id,
            text,
            at..at,
            SelectionAction::Continue { text: true },
            cx,
        ) {
            Ok(()) => {
                self.editor
                    .update(cx, |editor, cx| editor.set_ghost(at, "", cx));
                let outcome = self.state.ghost_started(id);
                self.carry_out(outcome, cx);
            }
            Err(err) => cx.emit(SelectionPopoverEvent::ContinueFailed(err)),
        }
    }

    /// Ends the ghost's call and removes the ghost.
    fn end_ghost(&mut self, cx: &mut Context<Self>) {
        let outcome = self.state.end_ghost();
        self.carry_out(outcome, cx);
    }

    /// Replaces the request's passage with option `index` as one undo step,
    /// if it still reads as when the options were asked for. A preview
    /// applies as well, ending the call.
    fn apply(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(outcome) = self.state.apply(index) {
            self.carry_out(outcome, cx);
            self.focus_main(cx);
        }
    }

    /// Replaces `passage` with `option` as one undo step if it still reads
    /// `expected`. The caret goes after the option from within the passage,
    /// and stays where it is from elsewhere.
    fn apply_option(
        &mut self,
        passage: TrackedId,
        expected: Option<String>,
        option: String,
        action: String,
        cx: &mut Context<Self>,
    ) {
        let applied = self.editor.update(cx, |editor, cx| {
            let range = editor.tracked(passage)?;
            editor.untrack(passage, cx);
            if editor.text().get(range.clone()) != expected.as_deref() {
                return None;
            }
            let before = editor.text().to_string();
            let selected = editor.selected_range();
            if selected.start >= range.start && selected.end <= range.end {
                editor.replace_range(range.clone(), &option, cx);
            } else {
                editor.replace_range_in_place(range.clone(), &option, cx);
            }
            let inserted = range.start..range.start + option.len();
            editor.flash(vec![inserted], cx);
            Some((before, editor.text().to_string()))
        });
        if let Some((before, text)) = applied {
            cx.emit(SelectionPopoverEvent::OptionApplied {
                before,
                text,
                prompt: action.into(),
            });
        }
    }

    /// Carries out the effects of a transition of [`Self::state`], in order.
    fn carry_out(&mut self, outcome: Outcome, cx: &mut Context<Self>) {
        for effect in outcome.effects {
            match effect {
                Effect::Untrack(id) => self.editor.update(cx, |editor, cx| editor.untrack(id, cx)),
                Effect::End(id) => drop(self.calls.remove(&id)),
                Effect::Reveal(id) => {
                    if let Some(range) = self.editor.read(cx).tracked(id) {
                        self.editor
                            .update(cx, |editor, cx| editor.reveal(range, cx));
                    }
                }
                Effect::Apply {
                    passage,
                    expected,
                    option,
                    action,
                } => self.apply_option(passage, expected, option, action, cx),
                Effect::Ghost(rest) => self.editor.update(cx, |editor, cx| {
                    if let Some(at) = editor.ghost().map(|ghost| ghost.offset) {
                        editor.set_ghost(at, &rest, cx);
                    }
                }),
                Effect::ClearGhost => self.editor.update(cx, |editor, cx| editor.clear_ghost(cx)),
                Effect::ContinueFailed(err) => cx.emit(SelectionPopoverEvent::ContinueFailed(err)),
                Effect::Dismissed => {
                    self.pending_show = None;
                    self.comment = None;
                    self.hidden = false;
                }
                // Closed now rather than after the main window's next draw:
                // a window covered by another app may not draw until it's
                // shown again, which would leave the empty panel on screen
                // meanwhile.
                Effect::Closed => {
                    self.close_panel(cx);
                    self.changed(cx);
                }
                Effect::Changed => self.changed(cx),
                Effect::Redraw => self.redraw(cx),
                Effect::Notify => cx.notify(),
                Effect::Fade(fades) => self.faded = fades.then(Instant::now),
                Effect::Staged { done } => self.staged(done, cx),
            }
        }
        if !self.state.commenting() {
            self.comment = None;
        }
    }
}

/// Whether seen options stay parked until discarded, as `⇥` keeps them.
fn persistent_bubbles(cx: &App) -> bool {
    AppSettings::global(cx).read(cx).settings.persistent_bubbles
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use gpui::point;

    use super::badges::{BADGE_INSET, BADGE_SIZE};
    use super::*;
    use crate::selection::SelectionConfig;

    /// A popover for `editor` in `window`.
    fn popover_for(
        editor: &Entity<Editor>,
        config: &std::path::Path,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<SelectionPopover> {
        let preview = cx.new(TextSelection::new);
        let store = Store::new(config.join("drafts"));
        cx.new(|cx| {
            SelectionPopover::new(
                editor.clone(),
                preview,
                store,
                ChatServers::default(),
                window,
                cx,
            )
        })
    }

    /// Shows the popover for `range` of the editor's text with `mode`.
    fn show(
        popover: &mut SelectionPopover,
        range: Range<usize>,
        mode: Mode,
        cx: &mut Context<SelectionPopover>,
    ) {
        let text = popover.editor.read(cx).text().to_string();
        let outcome = popover.state.show(range, text, mode);
        popover.carry_out(outcome, cx);
    }

    /// A call standing for one on the agent, whose cancel flag is `call`.
    fn fake_call(popover: &mut SelectionPopover, call: &Arc<AtomicBool>) -> RequestId {
        let id = popover.state.next_id();
        popover
            .calls
            .insert(id, Call::new(call.clone(), Task::ready(())));
        id
    }

    /// Starts a request for the shown popover's selection, as the call
    /// whose cancel flag is `call`.
    fn start(
        popover: &mut SelectionPopover,
        call: &Arc<AtomicBool>,
        cx: &mut Context<SelectionPopover>,
    ) -> RequestId {
        let id = fake_call(popover, call);
        let range = popover.state.open().unwrap().range.clone();
        let passage = popover
            .editor
            .update(cx, |editor, cx| editor.track(range, cx));
        let editor = popover.editor.read(cx);
        let outcome = popover.state.started(
            id,
            "Generating alternatives…".into(),
            passage,
            |id| editor.tracked(id),
            "Alternatives".into(),
            false,
        );
        popover.carry_out(outcome, cx);
        id
    }

    /// A popover showing a call running on `range` of the editor's text.
    fn running(
        popover: &mut SelectionPopover,
        range: Range<usize>,
        call: &Arc<AtomicBool>,
        cx: &mut Context<SelectionPopover>,
    ) -> RequestId {
        show(popover, range, Mode::Actions(Vec::new()), cx);
        start(popover, call, cx)
    }

    /// A ghost streaming from the call whose cancel flag is `call`.
    fn ghost(
        popover: &mut SelectionPopover,
        call: &Arc<AtomicBool>,
        cx: &mut Context<SelectionPopover>,
    ) -> RequestId {
        let id = fake_call(popover, call);
        let outcome = popover.state.ghost_started(id);
        popover.carry_out(outcome, cx);
        id
    }

    fn options(options: &[&str]) -> Vec<String> {
        options.iter().map(|option| option.to_string()).collect()
    }

    #[gpui::test]
    fn a_preview_applies_as_one_undo_and_ends_the_call(cx: &mut gpui::TestAppContext) {
        let config = tempfile::tempdir().unwrap();
        cx.update(|cx| crate::app_settings::init(config.path().to_owned(), cx));
        let window = cx.add_window(|_, _| gpui::EmptyView);
        let (editor, popover) = window
            .update(cx, |_, window, cx| {
                let editor = cx.new(|cx| Editor::new("Hi there\n", cx));
                let popover = popover_for(&editor, config.path(), window, cx);
                (editor, popover)
            })
            .unwrap();
        let applied = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let applied = applied.clone();
            cx.subscribe(&popover, move |_, event, _| {
                if let SelectionPopoverEvent::OptionApplied {
                    before,
                    text,
                    prompt,
                } = event
                {
                    applied
                        .borrow_mut()
                        .push((before.clone(), text.clone(), prompt.to_string()));
                }
            })
            .detach();
        });
        let call = Arc::new(AtomicBool::new(false));
        cx.update(|cx| {
            editor.update(cx, |editor, cx| editor.select_range(3..9, cx));
            popover.update(cx, |popover, cx| {
                let id = running(popover, 3..9, &call, cx);
                // Nothing to apply until a preview is complete.
                assert_eq!(popover.state.item_count(), 0);
                popover.move_highlight(1, cx);
                popover.confirm(cx);
                popover.apply(0, cx);
                assert_eq!(popover.editor.read(cx).text(), "Hi there\n");

                popover.delivered(id, calls::Delivery::Preview(options(&["friend\n"])), cx);
                assert_eq!(popover.state.item_count(), 1);
                popover.move_highlight(1, cx);
                popover.confirm(cx);
                assert_eq!(popover.editor.read(cx).text(), "Hi friend\n");
                assert!(call.load(Ordering::Relaxed), "applying ends the call");
                // What the call sends after that is ignored.
                popover.delivered(id, calls::Delivery::Done(Ok(options(&["pal\n"]))), cx);
                assert!(popover.state.open().is_none());
                assert_eq!(popover.editor.read(cx).text(), "Hi friend\n");
            });
            editor.update(cx, |editor, cx| {
                assert!(editor.undo(cx));
                assert_eq!(editor.text(), "Hi there\n");
                assert!(!editor.undo(cx));
            });
        });
        // Only the applied option is reported, for the edit history.
        assert_eq!(
            *applied.borrow(),
            [(
                "Hi there\n".to_owned(),
                "Hi friend\n".to_owned(),
                "Alternatives".to_owned()
            )]
        );
    }

    #[gpui::test]
    fn a_parked_request_follows_the_text_and_applies_where_its_passage_is(
        cx: &mut gpui::TestAppContext,
    ) {
        let config = tempfile::tempdir().unwrap();
        cx.update(|cx| crate::app_settings::init(config.path().to_owned(), cx));
        let window = cx.add_window(|_, _| gpui::EmptyView);
        let (editor, popover) = window
            .update(cx, |_, window, cx| {
                let editor = cx.new(|cx| Editor::new("Hi there. Bye now.\n", cx));
                let popover = popover_for(&editor, config.path(), window, cx);
                (editor, popover)
            })
            .unwrap();
        let (there, bye) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let there_id = cx.update(|cx| {
            popover.update(cx, |popover, cx| {
                let id = running(popover, 3..8, &there, cx);
                // Escape parks it; the call goes on.
                popover.dismiss(cx);
                assert!(popover.state.open().is_none());
                assert_eq!(popover.state.parked().len(), 1);
                running(popover, 10..13, &bye, cx);
                popover.dismiss(cx);
                assert_eq!(popover.state.parked().len(), 2);
                id
            })
        });
        assert!(!there.load(Ordering::Relaxed));
        // Typing before a passage moves it; typing in one discards it.
        cx.update(|cx| {
            editor.update(cx, |editor, cx| {
                editor.select_range(0..0, cx);
                editor.replace_range(0..0, "Oh. ", cx);
            })
        });
        cx.update(|cx| editor.update(cx, |editor, cx| editor.replace_range(15..16, "Y", cx)));
        assert!(bye.load(Ordering::Relaxed), "its call ends with it");
        assert!(!there.load(Ordering::Relaxed));
        cx.update(|cx| {
            popover.update(cx, |popover, cx| {
                assert_eq!(popover.state.parked().len(), 1);
                // Its options come in while it's parked, and wait.
                popover.delivered(there_id, calls::Delivery::Preview(options(&["you"])), cx);
                popover.delivered(
                    there_id,
                    calls::Delivery::Done(Ok(options(&["you", "all"]))),
                    cx,
                );
                assert!(matches!(
                    &popover.state.parked()[0].mode,
                    Mode::Results(options) if options.len() == 2
                ));
                // ⌥↓ reopens it, with the first option highlighted.
                popover.cycle(true, cx);
                let open = popover.state.open().expect("reopened");
                assert!(open.reopened);
                assert_eq!(open.highlighted, Some(0));
                assert!(popover.state.parked().is_empty());
                // It reopens in the pane it was made in, the editor, or in
                // the preview while the editor is hidden.
                assert!(!popover.in_preview(cx));
                popover.set_panes_shown(false, true);
                assert!(popover.in_preview(cx));
                // One made in the preview stays there beside the editor.
                popover.set_panes_shown(true, true);
                popover.state.open_mut().unwrap().from_preview = true;
                assert!(popover.in_preview(cx));
                popover.set_panes_shown(true, false);
                assert!(!popover.in_preview(cx));
                popover.set_panes_shown(true, true);
                popover.confirm(cx);
                assert_eq!(popover.editor.read(cx).text(), "Oh. Hi you. BYe now.\n");
                // The caret stays where the user was writing, after the Y.
                assert_eq!(popover.editor.read(cx).selected_range(), 14..14);
                assert!(!popover.state.has_requests());
            });
        });
        // ⌘⌫ discards the request shown, ending its call.
        let again = Arc::new(AtomicBool::new(false));
        cx.update(|cx| {
            popover.update(cx, |popover, cx| {
                running(popover, 4..6, &again, cx);
                popover.discard(cx);
                assert!(!popover.state.has_requests());
            })
        });
        assert!(again.load(Ordering::Relaxed));
        // A new request on the same text replaces the parked one.
        let (first, second) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        cx.update(|cx| {
            popover.update(cx, |popover, cx| {
                running(popover, 4..6, &first, cx);
                popover.dismiss(cx);
                running(popover, 5..9, &second, cx);
                assert!(popover.state.parked().is_empty());
            })
        });
        assert!(first.load(Ordering::Relaxed));
        assert!(!second.load(Ordering::Relaxed));
    }

    #[gpui::test]
    fn comment_sends_its_text_and_esc_goes_back_to_the_items(cx: &mut gpui::TestAppContext) {
        let config = tempfile::tempdir().unwrap();
        cx.update(|cx| crate::app_settings::init(config.path().to_owned(), cx));
        let window = cx.add_window(|_, _| gpui::EmptyView);
        let (editor, popover) = window
            .update(cx, |_, window, cx| {
                let editor = cx.new(|cx| Editor::new("Hi there\n", cx));
                let popover = popover_for(&editor, config.path(), window, cx);
                (editor, popover)
            })
            .unwrap();
        let sent = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let sent = sent.clone();
            cx.subscribe(&popover, move |_, event, _| {
                if let SelectionPopoverEvent::Comment(text) = event {
                    sent.borrow_mut().push(text.clone())
                }
            })
            .detach();
            editor.update(cx, |editor, cx| editor.select_range(3..8, cx));
            let field = cx.new(|cx| Editor::new("", cx));
            popover.update(cx, |popover, cx| {
                let Mode::Actions(actions) = popover.items_mode(cx) else {
                    panic!("one selection has the actions");
                };
                // After Alternatives and the actions.
                let comment = Some(actions.len() + 1);
                let commenting =
                    |popover: &mut SelectionPopover, cx: &mut Context<SelectionPopover>| {
                        let outcome = popover.state.start_comment();
                        popover.carry_out(outcome, cx);
                        popover.comment = Some(CommentField {
                            field: field.clone(),
                            _observer: cx.observe(&field, |_, _, _| {}),
                        });
                    };
                show(popover, 3..8, Mode::Actions(actions), cx);
                commenting(popover, cx);
                assert_eq!(popover.state.item_count(), 0);
                // Nothing written, nothing sent.
                popover.confirm(cx);
                assert!(popover.state.commenting());
                popover.back(cx);
                let open = popover.state.open().unwrap();
                assert!(matches!(open.mode, Mode::Actions(_)));
                assert_eq!(open.highlighted, comment);
                assert!(popover.comment.is_none());
                commenting(popover, cx);
            });
            field.update(cx, |field, cx| field.set_text("  Make it formal\n", cx));
            popover.update(cx, |popover, cx| popover.confirm(cx));
            assert!(popover.read(cx).state.open().is_none());
        });
        assert_eq!(*sent.borrow(), ["Make it formal"]);
    }

    #[gpui::test]
    fn newer_metadata_keeps_a_running_call_and_another_draft_ends_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let config = tempfile::tempdir().unwrap();
        cx.update(|cx| crate::app_settings::init(config.path().to_owned(), cx));
        let window = cx.add_window(|_, _| gpui::EmptyView);
        let popover = window
            .update(cx, |_, window, cx| {
                let editor = cx.new(|cx| Editor::new("Hi there\n", cx));
                popover_for(&editor, config.path(), window, cx)
            })
            .unwrap();
        let draft = |id: &str, model: Option<&str>| {
            let mut draft = claude_draft();
            draft.id = id.into();
            if let Backend::Claude(claude) = &mut draft.meta.backend {
                claude.model = model.map(str::to_owned);
            }
            draft
        };
        let cancel = Arc::new(AtomicBool::new(false));
        cx.update(|cx| {
            popover.update(cx, |popover, cx| {
                popover.set_draft(Some(draft("a", None)), cx);
                assert_eq!(popover.agent(), "Claude Code");
                // A call that hasn't tracked its passage yet.
                show(popover, 3..9, Mode::Actions(Vec::new()), cx);
                let id = fake_call(popover, &cancel);
                popover.state.open_mut().unwrap().mode = Mode::Running {
                    id,
                    label: "Generating alternatives…".into(),
                    previews: Vec::new(),
                };
                popover.refresh_draft(Some(draft("a", Some("opus"))));
                assert!(popover.state.open().is_some());
                let meta = &popover.draft.as_ref().unwrap().meta;
                assert_eq!(
                    SelectionConfig::for_draft(meta).model.as_deref(),
                    Some("opus")
                );
                // Not the draft the popover is for.
                popover.refresh_draft(Some(draft("b", Some("haiku"))));
                assert_eq!(popover.draft.as_ref().unwrap().id, "a");
                assert!(!cancel.load(Ordering::Relaxed));

                popover.set_draft(Some(draft("b", None)), cx);
                assert!(popover.state.open().is_none());
            });
        });
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[gpui::test]
    fn leaving_the_app_hides_the_options_until_it_is_back(cx: &mut gpui::TestAppContext) {
        let config = tempfile::tempdir().unwrap();
        cx.update(|cx| crate::app_settings::init(config.path().to_owned(), cx));
        let window = cx.add_window(|_, _| gpui::EmptyView);
        let popover = window
            .update(cx, |_, window, cx| {
                let editor = cx.new(|cx| Editor::new("Hi there\n", cx));
                popover_for(&editor, config.path(), window, cx)
            })
            .unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| {
            window.activate_window();
            popover.update(cx, |popover, cx| {
                show(popover, 3..8, Mode::Results(options(&["a", "b"])), cx);
                popover.state.open_mut().unwrap().highlighted = Some(1);
            });
        });
        cx.run_until_parked();
        let options_shown = |cx: &mut gpui::VisualTestContext| {
            popover.read_with(cx, |popover, _| {
                popover.state.open().is_some_and(|open| {
                    open.mode == Mode::Results(options(&["a", "b"])) && open.highlighted == Some(1)
                })
            })
        };

        cx.deactivate_window();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert!(options_shown(cx));
        assert!(popover.read_with(cx, |popover, _| popover.hidden));

        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(options_shown(cx));
        assert!(popover.read_with(cx, |popover, _| !popover.hidden));

        // Esc still closes it.
        popover.update(cx, |popover, cx| popover.dismiss(cx));
        assert!(popover.read_with(cx, |popover, _| popover.state.open().is_none()));
    }

    fn claude_draft() -> Draft {
        Draft {
            id: "a".into(),
            dir: "/drafts/x".into(),
            meta: draftmux_storage::Meta {
                target: draftmux_storage::Target::Github,
                syntax: None,
                status: draftmux_storage::Status::Active,
                title: String::new(),
                source: None,
                cwd: "/repo".into(),
                backend: Backend::Claude(draftmux_storage::ClaudeSession {
                    session_id: "0196f1d2-7c1e-7a40-9b8e-3d1c2b4a5f60".parse().unwrap(),
                    transcript: None,
                    config_dir: None,
                    fork: None,
                    model: None,
                    selection_model: None,
                    effort: None,
                }),
                note: None,
                summary: None,
                first_draft_pending: false,
                settings: Default::default(),
                file: None,
                on_send: None,
                sent_at: None,
                kept_at: None,
                blank: false,
                created_at: Default::default(),
                updated_at: Default::default(),
            },
        }
    }

    /// A focused editor as the window's root, with a popover for it.
    fn continue_setup<'a>(
        text: &str,
        config: &std::path::Path,
        cx: &'a mut gpui::TestAppContext,
    ) -> (
        Entity<Editor>,
        Entity<SelectionPopover>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::app_settings::init(config.to_owned(), cx);
            editor::init(cx);
            init(cx);
        });
        let (editor, cx) = cx.add_window_view(|_, cx| Editor::new(text, cx));
        let popover = cx.update(|window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            popover_for(&editor, config, window, cx)
        });
        cx.run_until_parked();
        (editor, popover, cx)
    }

    #[gpui::test]
    fn the_ghost_shows_what_is_not_yet_accepted_and_ends_when_replies_diverge(
        cx: &mut gpui::TestAppContext,
    ) {
        let config = tempfile::tempdir().unwrap();
        let (editor, popover, cx) = continue_setup("The fox", config.path(), cx);
        let call = Arc::new(AtomicBool::new(false));
        let id = cx.update(|_, cx| {
            editor.update(cx, |editor, cx| {
                editor.select_range(7..7, cx);
                editor.set_ghost(7, "", cx);
            });
            popover.update(cx, |popover, cx| {
                let id = ghost(popover, &call, cx);
                let stale = popover.state.next_id();
                popover.delivered(id, calls::Delivery::Preview(options(&[" jumps"])), cx);
                popover.delivered(stale, calls::Delivery::Preview(options(&[" nope"])), cx);
                id
            })
        });
        let ghost_text = |cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| editor.ghost().map(|g| g.text.clone()))
        };
        let preview = |text: &str, cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| {
                popover.update(cx, |popover, cx| {
                    popover.delivered(id, calls::Delivery::Preview(options(&[text])), cx)
                })
            })
        };
        assert_eq!(ghost_text(cx).as_deref(), Some(" jumps"));

        // Accepting a word edits the draft but keeps the call.
        cx.simulate_keystrokes(editor::by_platform!("alt-right", "ctrl-right"));
        let accepted = popover.read_with(cx, |p, _| p.state.ghost().unwrap().accepted.clone());
        assert_eq!(accepted, " jumps");
        preview(" jumps over.", cx);
        assert_eq!(ghost_text(cx).as_deref(), Some(" over."));
        assert_eq!(
            editor.read_with(cx, |e, _| e.text().to_owned()),
            "The fox jumps"
        );
        // A retry starts over: the ghost waits; then it says something else.
        preview("", cx);
        assert_eq!(ghost_text(cx).as_deref(), Some(""));
        preview(" leaps.", cx);
        assert_eq!(ghost_text(cx), None);
        assert!(call.load(Ordering::Relaxed), "the call was cancelled");
        assert_eq!(
            editor.read_with(cx, |e, _| e.text().to_owned()),
            "The fox jumps"
        );
    }

    #[gpui::test]
    fn a_finished_ghost_ends_once_accepted_and_failures_are_reported(
        cx: &mut gpui::TestAppContext,
    ) {
        let config = tempfile::tempdir().unwrap();
        let (editor, popover, cx) = continue_setup("Done.", config.path(), cx);
        let failures = Rc::new(RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            let failures = failures.clone();
            cx.subscribe(&popover, move |_, event, _| {
                if let SelectionPopoverEvent::ContinueFailed(reason) = event {
                    failures.borrow_mut().push(reason.clone());
                }
            })
            .detach();
        });
        let call = Arc::new(AtomicBool::new(false));
        cx.update(|_, cx| {
            editor.update(cx, |editor, cx| {
                editor.select_range(5..5, cx);
                editor.set_ghost(5, "", cx);
            });
            popover.update(cx, |popover, cx| {
                let id = ghost(popover, &call, cx);
                popover.delivered(id, calls::Delivery::Done(Ok(options(&[" Next."]))), cx);
            });
        });
        cx.simulate_keystrokes("tab");
        assert_eq!(
            editor.read_with(cx, |e, _| e.text().to_owned()),
            "Done. Next."
        );
        assert!(popover.read_with(cx, |p, _| p.state.ghost().is_none()));
        assert!(call.load(Ordering::Relaxed));

        // A failure removes the ghost and says why; a superseded call's
        // failure doesn't.
        let call = Arc::new(AtomicBool::new(false));
        cx.update(|_, cx| {
            editor.update(cx, |editor, cx| editor.set_ghost(11, "", cx));
            popover.update(cx, |popover, cx| {
                let old = popover.state.next_id();
                let id = ghost(popover, &call, cx);
                popover.delivered(old, calls::Delivery::Done(Err("old".into())), cx);
                popover.delivered(id, calls::Delivery::Done(Err("pi exited".into())), cx);
            })
        });
        cx.run_until_parked();
        assert_eq!(*failures.borrow(), ["pi exited"]);
        assert_eq!(editor.read_with(cx, |e, _| e.ghost().cloned()), None);
        assert!(call.load(Ordering::Relaxed));
    }

    #[gpui::test]
    fn continue_options_collapse_the_selections_and_insert_at_the_caret(
        cx: &mut gpui::TestAppContext,
    ) {
        let config = tempfile::tempdir().unwrap();
        let (editor, popover, cx) = continue_setup("One two three", config.path(), cx);
        cx.update(|_, cx| {
            editor.update(cx, |editor, cx| {
                editor.select_range(0..3, cx);
                editor.add_selection(cx);
                editor.select_range(4..7, cx);
            });
            popover.update(cx, |popover, cx| {
                popover.set_draft(Some(claude_draft()), cx)
            });
        });
        cx.run_until_parked();
        // A ghost streaming elsewhere ends.
        let ghost_call = Arc::new(AtomicBool::new(false));
        cx.update(|_, cx| {
            editor.update(cx, |editor, cx| editor.set_ghost(7, " later", cx));
            popover.update(cx, |popover, cx| {
                ghost(popover, &ghost_call, cx);
                popover.continue_options(cx);
            });
        });
        cx.run_until_parked();
        assert!(ghost_call.load(Ordering::Relaxed));
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.ghost(), None);
            assert_eq!(editor.selected_range(), 7..7);
            assert!(editor.extra_selections().is_empty());
        });
        // The popover opened at the caret; the call can't start before the
        // shell environment is read, which shows in the popover.
        popover.read_with(cx, |popover, _| {
            let open = popover.state.open().unwrap();
            assert_eq!(open.range, 7..7);
            assert!(matches!(&open.mode, Mode::Error(reason) if reason.contains("shell")));
        });
        let call = Arc::new(AtomicBool::new(false));
        cx.update(|_, cx| {
            popover.update(cx, |popover, cx| {
                let id = start(popover, &call, cx);
                popover.delivered(id, calls::Delivery::Done(Ok(options(&[" and a half"]))), cx);
                popover.confirm(cx);
            });
            editor.update(cx, |editor, cx| {
                assert_eq!(editor.text(), "One two and a half three");
                assert!(editor.flashing().is_some());
                assert!(editor.undo(cx));
                assert_eq!(editor.text(), "One two three");
            });
        });
    }

    struct Wrapped {
        editor: Entity<Editor>,
        popover: Option<Entity<SelectionPopover>>,
    }

    impl Render for Wrapped {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let editor = self.editor.clone();
            match &self.popover {
                Some(popover) => SelectionPopover::wrap(popover, editor, cx),
                None => gpui::div().child(editor).into_any_element(),
            }
        }
    }

    /// A window whose root wraps an editor of `text` in its popover.
    fn wrapped_setup<'a>(
        text: &str,
        config: &std::path::Path,
        cx: &'a mut gpui::TestAppContext,
    ) -> (
        Entity<Editor>,
        Entity<SelectionPopover>,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            crate::app_settings::init(config.to_owned(), cx);
            draftmux_ui::theme::init(cx);
            editor::init(cx);
            init(cx);
        });
        let text = text.to_owned();
        let (root, cx) = cx.add_window_view(|_, cx| Wrapped {
            editor: cx.new(|cx| Editor::new(&text, cx)),
            popover: None,
        });
        let editor = root.read_with(cx, |root, _| root.editor.clone());
        let popover = cx.update(|window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            let popover = popover_for(&editor, config, window, cx);
            root.update(cx, |root, _| root.popover = Some(popover.clone()));
            popover
        });
        (editor, popover, cx)
    }

    #[gpui::test]
    fn a_badge_click_and_the_request_keys_reopen_parked_options(cx: &mut gpui::TestAppContext) {
        let config = tempfile::tempdir().unwrap();
        let (editor, popover, cx) = wrapped_setup("One two three\nfour five\n", config.path(), cx);
        let call = Arc::new(AtomicBool::new(false));
        let first = cx.update(|_, cx| {
            editor.update(cx, |editor, cx| editor.select_range(4..7, cx));
            popover.update(cx, |popover, cx| running(popover, 4..7, &call, cx))
        });
        cx.run_until_parked();
        // Escape parks it while it runs, and the caret goes on to the next
        // line; its options come in meanwhile.
        cx.simulate_keystrokes("escape");
        cx.update(|_, cx| {
            editor.update(cx, |editor, cx| editor.select_range(16..16, cx));
            popover.update(cx, |popover, cx| {
                popover.delivered(first, calls::Delivery::Done(Ok(options(&["2"]))), cx)
            });
        });
        cx.run_until_parked();
        let id = popover.read_with(cx, |popover, _| {
            assert!(popover.state.open().is_none());
            popover.state.parked()[0].passage.unwrap()
        });
        // Its badge sits in the margin beside the passage's row.
        let at = editor.read_with(cx, |editor, _| {
            let bounds = editor.bounds().expect("laid out");
            let row = editor.tracked_bounds(id)[0];
            point(
                bounds.left() + BADGE_INSET + BADGE_SIZE / 2.,
                row.center().y,
            )
        });
        // Focus elsewhere, as in the chat, moves to the editor with it.
        cx.update(|window, cx| window.blur(cx));
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        popover.read_with(cx, |popover, _| {
            let open = popover.state.open().expect("reopened");
            assert!(open.reopened && open.passage == Some(id));
        });
        assert!(cx.update(|window, cx| editor.focus_handle(cx).is_focused(window)));
        // Its badge fades out where it was.
        popover.read_with(cx, |popover, _| {
            let trail = popover.trail.borrow();
            assert!(trail.placed.is_empty());
            assert_eq!(trail.leaving.len(), 1);
            let (origin, ..) = trail.leaving[0];
            assert!((origin.y - at.y).abs() < BADGE_SIZE);
        });
        // The click went to the badge, not the editor's caret.
        assert_eq!(editor.read_with(cx, |e, _| e.selected_range()), 16..16);
        // A press in the preview leaves them, though the editor's selection
        // stays as it was, and options seen and left behind are discarded.
        let preview = popover.read_with(cx, |popover, _| popover.preview.clone());
        cx.update(|_, cx| preview.update(cx, |_, cx| cx.emit(SelectionStarted { adding: false })));
        cx.run_until_parked();
        assert!(popover.read_with(cx, |p, _| p.state.open().is_none()));
        assert!(!popover.read_with(cx, |p, _| p.state.has_requests()));
        // Two more, parked while running, wait once done.
        let (again, four) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let mut calls = Vec::new();
        for (range, call) in [(4..7, &again), (12..16, &four)] {
            calls.push(cx.update(|_, cx| {
                popover.update(cx, |popover, cx| running(popover, range, call, cx))
            }));
            cx.simulate_keystrokes("escape");
        }
        cx.update(|_, cx| {
            popover.update(cx, |popover, cx| {
                popover.delivered(calls[0], calls::Delivery::Done(Ok(options(&["2"]))), cx);
                popover.delivered(calls[1], calls::Delivery::Done(Ok(options(&["4"]))), cx);
            })
        });
        cx.run_until_parked();
        let ids = popover.read_with(cx, |popover, _| {
            let ids: Vec<_> = popover
                .state
                .parked()
                .iter()
                .map(|open| open.passage.unwrap())
                .collect();
            ids
        });
        // ⌥↑ brings back the one before the caret, at 16.
        cx.simulate_keystrokes("alt-up");
        cx.run_until_parked();
        popover.read_with(cx, |popover, _| {
            assert_eq!(popover.state.open().unwrap().passage, Some(ids[1]));
        });
        // ⇥ keeps it though it was seen; closed after another look, it goes.
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        popover.read_with(cx, |popover, _| {
            assert!(popover.state.open().is_none());
            assert_eq!(popover.state.parked().len(), 2);
        });
        // With persistent bubbles on, esc keeps seen options too.
        cx.update(|_, cx| {
            AppSettings::global(cx).update(cx, |settings, cx| {
                settings.update(|settings| settings.persistent_bubbles = true, cx)
            })
        });
        for _ in 0..2 {
            cx.simulate_keystrokes("alt-up");
            cx.run_until_parked();
            assert!(popover.read_with(cx, |p, _| p.state.open().is_some()));
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            assert_eq!(popover.read_with(cx, |p, _| p.state.parked().len()), 2);
        }
        cx.update(|_, cx| {
            AppSettings::global(cx).update(cx, |settings, cx| {
                settings.update(|settings| settings.persistent_bubbles = false, cx)
            })
        });
        cx.simulate_keystrokes("alt-up");
        cx.run_until_parked();
        assert!(popover.read_with(cx, |p, _| p.state.open().is_some()));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(popover.read_with(cx, |p, _| p.state.parked().len()), 1);
        // A drag across the other's passage in the editor just selects; a
        // plain click on it reopens its options, the caret where it landed.
        let row = editor.read_with(cx, |editor, _| editor.tracked_bounds(ids[0])[0]);
        let below = point(row.center().x, row.bottom() + row.size.height);
        cx.simulate_mouse_down(
            row.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_move(below, gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(below, gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(popover.read_with(cx, |p, _| p.state.open().is_none()));
        assert!(!editor.read_with(cx, |e, _| e.selected_range().is_empty()));
        cx.simulate_click(row.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        popover.read_with(cx, |popover, _| {
            let open = popover.state.open().expect("reopened");
            assert!(open.reopened && open.passage == Some(ids[0]));
        });
        let caret = editor.read_with(cx, |e, _| e.selected_range());
        assert!(caret.is_empty() && (4..=7).contains(&caret.start));
        cx.simulate_keystrokes("1");
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |e, _| e.text().to_owned()),
            "One 2 three\nfour five\n"
        );
        assert!(!popover.read_with(cx, |p, _| p.state.has_requests()));
    }

    #[gpui::test]
    fn the_continue_keys_go_to_the_draft_editor_over_shown_options(cx: &mut gpui::TestAppContext) {
        let config = tempfile::tempdir().unwrap();
        let (editor, popover, cx) = wrapped_setup("One two", config.path(), cx);
        cx.update(|_, cx| {
            editor.update(cx, |editor, cx| editor.select_range(7..7, cx));
            popover.update(cx, |popover, cx| {
                show(popover, 7..7, Mode::Results(options(&[" three"])), cx);
                popover.state.open_mut().unwrap().highlighted = Some(0);
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes(editor::secondary!("enter"));
        cx.run_until_parked();
        assert_eq!(editor.read_with(cx, |e, _| e.text().to_owned()), "One two");
        assert!(popover.read_with(cx, |p, _| p.state.open().is_none()));
    }

    #[gpui::test]
    fn the_ghost_outlasts_leaving_the_app_but_not_focus_leaving_the_editor(
        cx: &mut gpui::TestAppContext,
    ) {
        let config = tempfile::tempdir().unwrap();
        let (editor, popover, cx) = continue_setup("The fox", config.path(), cx);
        let call = Arc::new(AtomicBool::new(false));
        cx.update(|window, cx| {
            window.activate_window();
            editor.update(cx, |editor, cx| {
                editor.select_range(7..7, cx);
                editor.set_ghost(7, " jumps", cx);
            });
            popover.update(cx, |popover, cx| {
                ghost(popover, &call, cx);
            });
        });
        cx.run_until_parked();
        cx.deactivate_window();
        cx.run_until_parked();
        assert!(popover.read_with(cx, |p, _| p.state.ghost().is_some()));
        assert!(!call.load(Ordering::Relaxed));

        cx.update(|window, _| {
            window.activate_window();
        });
        cx.run_until_parked();
        assert!(popover.read_with(cx, |p, _| p.state.ghost().is_some()));
        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        assert!(popover.read_with(cx, |p, _| p.state.ghost().is_none()));
        assert_eq!(editor.read_with(cx, |e, _| e.ghost().cloned()), None);
        assert!(call.load(Ordering::Relaxed));
    }
}
