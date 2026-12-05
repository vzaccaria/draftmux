//! What the selection popover shows and the requests it keeps, as plain
//! data: no windows, entities or tasks.
//!
//! [`SelectionPopover`](super::SelectionPopover) reports what happens (a
//! key, a click, an edit, a call's options) and carries out the returned
//! [`Outcome`]'s effects in order, as the app does for
//! [`draftmux_core::session::Session`]. The calls themselves, the editor's
//! tracked passages and its ghost stay with the popover: the state names a
//! call by its [`RequestId`] and a passage by `P`, the editor's
//! `TrackedId`, and asks for a passage's current range through a lookup.
//!
//! A request's options belong to it from the moment they arrive. While the
//! panel is open they wait in [`Open::staged`] until the panel has their
//! size, which only decides when they show, and so whether they count as
//! seen: finished options are kept only until they're shown.

use std::ops::Range;

use draftmux_settings::SelectionAction;

use crate::selection::Action;

/// How many requests run or wait at once; a new one past this discards
/// the one parked longest.
pub const MAX_REQUESTS: usize = 4;

/// Names one call, a request's or the ghost's, for as long as the popover
/// lives: its options and result are told apart from a call that has since
/// ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RequestId(u64);

/// What the popover does after a transition, in order.
#[derive(Debug, PartialEq)]
pub enum Effect<P> {
    /// Stop tracking the passage.
    Untrack(P),
    /// End the call: drop its task and set its cancel flag.
    End(RequestId),
    /// Scroll the passage into view.
    Reveal(P),
    /// Replace the passage with `option` as one undo step if it still reads
    /// `expected`, the text the options were asked for, then report it as
    /// applied from the action named `action`. The passage is untracked
    /// either way.
    Apply {
        passage: P,
        expected: Option<String>,
        option: String,
        action: String,
    },
    /// Show `rest` in the editor's ghost, where it is.
    Ghost(String),
    /// Remove the editor's ghost.
    ClearGhost,
    /// Continuing into the ghost failed, for this reason.
    ContinueFailed(String),
    /// The popover was dismissed: a pending show, the comment field and
    /// the hidden state go.
    Dismissed,
    /// The popover closed: take its panel down now rather than after the
    /// main window's next draw.
    Closed,
    /// What the popover shows changed: measure it again and place the
    /// panel to match.
    Changed,
    /// Repaint the panel without changing its size.
    Redraw,
    /// The parked requests changed: repaint their badges.
    Notify,
    /// What the popover shows starts fading in (`true`), or shows at once.
    Fade(bool),
    /// Options for the shown request were staged until the panel has their
    /// size: measure them, and show them after a while if it never does.
    Staged { done: bool },
}

#[derive(Debug)]
pub struct Outcome<P> {
    pub effects: Vec<Effect<P>>,
}

impl<P> Default for Outcome<P> {
    fn default() -> Self {
        Self {
            effects: Vec::new(),
        }
    }
}

impl<P> Outcome<P> {
    fn push(&mut self, effect: Effect<P>) {
        self.effects.push(effect);
    }
}

/// The popover is shown for `range` of `text`. Once an action runs, it is a
/// request: its passage is tracked in the editor, and it lasts until an
/// option is applied, it is discarded or an edit touches its passage.
#[derive(Debug)]
pub struct Open<P> {
    pub range: Range<usize>,
    pub text: String,
    pub mode: Mode,
    /// The one highlighted item; the mouse and the arrow keys both move it.
    pub highlighted: Option<usize>,
    /// The passage, where the text has it now; set once an action runs.
    pub passage: Option<P>,
    /// Reopened from the park: placed at its passage in the editor, which
    /// the selection no longer is.
    pub reopened: bool,
    /// The name of the action, for the edit history.
    pub action: String,
    /// Set aside with its options shown, to be parked rather than
    /// discarded when the popover closes.
    pub kept: bool,
    /// Made from a selection in the preview, where it then shows.
    pub from_preview: bool,
    /// Options for the running request, held back until the panel is their
    /// size: drawn at once they would show clipped at the old size for a
    /// frame, since the panel resizes only after they are measured.
    pub staged: Option<Staged>,
}

impl<P> Open<P> {
    pub fn new(range: Range<usize>, text: String, mode: Mode) -> Self {
        Self {
            range,
            text,
            mode,
            highlighted: None,
            passage: None,
            reopened: false,
            action: String::new(),
            kept: false,
            from_preview: false,
            staged: None,
        }
    }

    /// Whether its badge and reopened options go in the preview, given
    /// whether the editor's and the preview's panes are shown: the pane it
    /// was made in, unless that's hidden and the other isn't.
    pub fn shows_in_preview(&self, (editor, preview): (bool, bool)) -> bool {
        if self.from_preview {
            preview || !editor
        } else {
            !editor && preview
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Staged {
    pub options: Vec<String>,
    /// The request finished and these are its results.
    pub done: bool,
}

#[derive(Debug, PartialEq)]
pub enum Mode {
    Actions(Vec<SelectionAction>),
    /// This many ranges are selected; the only item is Comment.
    Several(usize),
    /// A message to the draft's agent about the selections, being written.
    Comment,
    /// The call `id` runs; it ends when the request leaves this mode.
    Running {
        id: RequestId,
        /// What is being done, shown beside the spinner.
        label: String,
        /// Complete replacements that are not yet safe to apply.
        previews: Vec<String>,
    },
    Results(Vec<String>),
    Error(String),
}

impl Mode {
    /// The index of the Comment item among the items.
    pub fn comment_item(&self) -> Option<usize> {
        match self {
            Self::Actions(actions) => Some(actions.len() + 1),
            Self::Several(_) => Some(0),
            _ => None,
        }
    }

    /// The options that can be applied: the results, or the complete
    /// previews of a call still running.
    pub fn options(&self) -> Option<&[String]> {
        match self {
            Self::Results(options) => Some(options),
            Self::Running { previews, .. } if !previews.is_empty() => Some(previews),
            _ => None,
        }
    }

    fn request(&self) -> Option<RequestId> {
        match self {
            Self::Running { id, .. } => Some(*id),
            _ => None,
        }
    }

    fn is_request(&self, request: RequestId) -> bool {
        self.request() == Some(request)
    }

    /// The states that fade in when they replace another, by what they
    /// show: the actions show with the panel, and previews and then the
    /// options replace the spinner in place without fading in again.
    fn fade_key(&self) -> Option<&'static str> {
        match self {
            Self::Actions(_) | Self::Several(_) => None,
            Self::Comment => Some("comment"),
            Self::Running { .. } | Self::Results(_) => Some("options"),
            Self::Error(_) => Some("error"),
        }
    }
}

/// A continuation streaming into the editor's ghost, which shows what of it
/// the user hasn't accepted yet.
#[derive(Debug, PartialEq)]
pub struct Ghost {
    pub id: RequestId,
    /// The continuation's start the user has accepted.
    pub accepted: String,
    /// The agent has finished.
    pub done: bool,
}

/// What confirming the highlighted item does.
#[derive(Debug, PartialEq)]
pub enum Confirm {
    Apply(usize),
    Pick(usize),
    StartComment,
    SendComment,
}

/// What picking one of the actions' items does.
#[derive(Debug, PartialEq)]
pub enum Pick {
    StartComment,
    Run {
        action: Action,
        /// Shown beside the spinner.
        label: String,
        /// For the edit history.
        name: String,
    },
}

#[derive(Debug)]
pub struct State<P> {
    open: Option<Open<P>>,
    /// Requests whose call runs or whose options wait while the popover
    /// shows something else, in the order they were parked.
    parked: Vec<Open<P>>,
    ghost: Option<Ghost>,
    next_id: u64,
}

impl<P> Default for State<P> {
    fn default() -> Self {
        Self {
            open: None,
            parked: Vec::new(),
            ghost: None,
            next_id: 0,
        }
    }
}

impl<P: Copy + PartialEq> State<P> {
    pub fn open(&self) -> Option<&Open<P>> {
        self.open.as_ref()
    }

    #[cfg(test)]
    pub fn open_mut(&mut self) -> Option<&mut Open<P>> {
        self.open.as_mut()
    }

    pub fn parked(&self) -> &[Open<P>] {
        &self.parked
    }

    #[cfg(test)]
    pub fn ghost(&self) -> Option<&Ghost> {
        self.ghost.as_ref()
    }

    /// The options the shown request holds back for the panel.
    pub fn staged(&self) -> Option<&Staged> {
        self.open.as_ref()?.staged.as_ref()
    }

    /// A name for a new call.
    pub fn next_id(&mut self) -> RequestId {
        self.next_id += 1;
        RequestId(self.next_id)
    }

    pub fn commenting(&self) -> bool {
        matches!(
            self.open,
            Some(Open {
                mode: Mode::Comment,
                ..
            })
        )
    }

    /// Whether the popover shows the request on `passage`.
    pub fn shows(&self, passage: P) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| open.passage == Some(passage))
    }

    /// Whether a request runs or waits, shown or parked.
    pub fn has_requests(&self) -> bool {
        !self.parked.is_empty()
            || self
                .open
                .as_ref()
                .is_some_and(|open| open.passage.is_some())
    }

    pub fn is_ghost(&self, id: RequestId) -> bool {
        self.ghost.as_ref().is_some_and(|ghost| ghost.id == id)
    }

    /// The calls that run: the requests' and the ghost's.
    fn running(&self) -> Vec<RequestId> {
        self.open
            .iter()
            .chain(&self.parked)
            .filter_map(|open| open.mode.request())
            .chain(self.ghost.as_ref().map(|ghost| ghost.id))
            .collect()
    }

    /// Runs `change` and ends the calls it left without a request or ghost,
    /// after its own effects.
    fn transition(&mut self, change: impl FnOnce(&mut Self, &mut Outcome<P>)) -> Outcome<P> {
        let before = self.running();
        let mut out = Outcome::default();
        change(self, &mut out);
        let after = self.running();
        for id in before {
            if !after.contains(&id) {
                out.push(Effect::End(id));
            }
        }
        out
    }

    /// Shows the popover for `range` of `text`, with `mode`'s items.
    pub fn show(&mut self, range: Range<usize>, text: String, mode: Mode) -> Outcome<P> {
        self.transition(|this, out| {
            this.open = Some(Open::new(range, text, mode));
            out.push(Effect::Changed);
        })
    }

    /// Drops what the popover shows without parking it, its call with it;
    /// the passage stays tracked.
    pub fn close(&mut self) -> Outcome<P> {
        self.transition(|this, _| this.open = None)
    }

    /// The user's actions changed: show them in place of the old ones.
    pub fn set_actions(&mut self, actions: Vec<SelectionAction>) -> Outcome<P> {
        self.transition(|this, out| {
            if let Some(Open {
                mode: Mode::Actions(current),
                highlighted,
                ..
            }) = &mut this.open
                && *current != actions
            {
                *current = actions;
                *highlighted = None;
                out.push(Effect::Changed);
            }
        })
    }

    /// Closes the popover. A request it shows is parked, with its call and
    /// options; `persistent` keeps seen options too.
    pub fn dismiss(&mut self, persistent: bool) -> Outcome<P> {
        self.transition(|this, out| this.dismiss_in(persistent, out))
    }

    fn dismiss_in(&mut self, persistent: bool, out: &mut Outcome<P>) {
        out.push(Effect::Dismissed);
        if let Some(open) = self.open.take() {
            self.park(open, persistent, out);
            out.push(Effect::Closed);
        }
    }

    /// Keeps `open` on its passage if it's a request whose call still runs,
    /// or whose options came in but weren't shown; anything else goes,
    /// options and failures that were seen included, unless kept with `⇥`
    /// or `persistent`.
    fn park(&mut self, mut open: Open<P>, persistent: bool, out: &mut Outcome<P>) {
        let Some(passage) = open.passage else { return };
        // Options held back for the panel's size weren't seen yet.
        let mut unseen = false;
        if let Some(staged) = open.staged.take() {
            match &mut open.mode {
                _ if staged.done => {
                    open.mode = Mode::Results(staged.options);
                    unseen = true;
                }
                Mode::Running { previews, .. } => *previews = staged.options,
                _ => {}
            }
        }
        // Finished options that were shown were passed over, unless kept.
        let keep = matches!(open.mode, Mode::Running { .. })
            || (unseen || open.kept || persistent)
                && open
                    .mode
                    .options()
                    .is_some_and(|options| !options.is_empty());
        if !keep {
            out.push(Effect::Untrack(passage));
            return;
        }
        open.reopened = true;
        open.highlighted = None;
        open.kept = false;
        self.parked.push(open);
    }

    /// Closes the popover, parking the request it shows with its options
    /// even once they've been seen.
    pub fn keep(&mut self, persistent: bool) -> Outcome<P> {
        self.transition(|this, out| {
            let Some(open) = this.open.as_mut().filter(|open| open.passage.is_some()) else {
                return;
            };
            open.kept = true;
            this.dismiss_in(persistent, out);
        })
    }

    /// Discards the request the popover shows, ending its call.
    pub fn discard(&mut self) -> Outcome<P> {
        self.transition(|this, out| {
            let Some(passage) = this.open.as_ref().and_then(|open| open.passage) else {
                return;
            };
            this.open = None;
            out.push(Effect::Untrack(passage));
            out.push(Effect::Closed);
        })
    }

    /// Discards every parked request.
    pub fn discard_parked(&mut self) -> Outcome<P> {
        self.transition(|this, out| {
            let parked = std::mem::take(&mut this.parked);
            if parked.is_empty() {
                return;
            }
            for passage in parked.iter().filter_map(|open| open.passage) {
                out.push(Effect::Untrack(passage));
            }
            out.push(Effect::Notify);
        })
    }

    /// Drops the requests whose passage an edit touched, which `lookup`
    /// no longer finds, with their calls.
    pub fn drop_touched(&mut self, lookup: impl Fn(P) -> Option<Range<usize>>) -> Outcome<P> {
        self.transition(|this, out| {
            let gone = |open: &Open<P>| open.passage.is_some_and(|id| lookup(id).is_none());
            let shown_gone = this.open.as_ref().is_some_and(gone);
            let count = this.parked.len();
            this.parked.retain(|open| !gone(open));
            let parked_gone = this.parked.len() != count;
            if shown_gone {
                this.open = None;
                out.push(Effect::Closed);
            } else if parked_gone {
                out.push(Effect::Notify);
            }
        })
    }

    /// Shows the parked request on `passage`, parking what the popover
    /// showed.
    pub fn engage(&mut self, passage: P, persistent: bool) -> Outcome<P> {
        self.transition(|this, out| this.engage_in(passage, persistent, out))
    }

    fn engage_in(&mut self, passage: P, persistent: bool, out: &mut Outcome<P>) {
        if self.shows(passage) {
            return;
        }
        self.dismiss_in(persistent, out);
        let Some(index) = self
            .parked
            .iter()
            .position(|open| open.passage == Some(passage))
        else {
            return;
        };
        let mut open = self.parked.remove(index);
        open.highlighted = open
            .mode
            .options()
            .is_some_and(|options| !options.is_empty())
            .then_some(0);
        out.push(Effect::Reveal(passage));
        self.open = Some(open);
        out.push(Effect::Changed);
    }

    /// Reopens the parked request on `passage`, which was clicked in the
    /// preview's pane (`in_preview`) or the editor's, which it then belongs
    /// to.
    pub fn reopen_clicked(&mut self, passage: P, in_preview: bool, persistent: bool) -> Outcome<P> {
        self.transition(|this, out| {
            let Some(open) = this
                .parked
                .iter_mut()
                .find(|open| open.passage == Some(passage))
            else {
                return;
            };
            open.from_preview = in_preview;
            this.engage_in(passage, persistent, out);
        })
    }

    /// Shows the next request in the text after the one shown, or after
    /// `caret`; with `forward` false, the previous one. Both wrap around.
    pub fn cycle(
        &mut self,
        forward: bool,
        caret: usize,
        lookup: impl Fn(P) -> Option<Range<usize>>,
        persistent: bool,
    ) -> Outcome<P> {
        let mut requests: Vec<(usize, P)> = self
            .open
            .iter()
            .chain(&self.parked)
            .filter_map(|open| {
                let id = open.passage?;
                Some((lookup(id)?.start, id))
            })
            .collect();
        requests.sort_by_key(|(start, _)| *start);
        let shown = self.open.as_ref().and_then(|open| open.passage);
        let next = match requests.iter().position(|(_, id)| Some(*id) == shown) {
            Some(at) if forward => requests.get(at + 1).or(requests.first()),
            Some(at) => at
                .checked_sub(1)
                .and_then(|at| requests.get(at))
                .or(requests.last()),
            None if forward => requests
                .iter()
                .find(|(start, _)| *start > caret)
                .or(requests.first()),
            None => requests
                .iter()
                .rev()
                .find(|(start, _)| *start < caret)
                .or(requests.last()),
        };
        match next {
            Some(&(_, id)) => self.engage(id, persistent),
            None => Outcome::default(),
        }
    }

    /// The call `id` for the shown popover's action started, as the
    /// action named `action`, with its passage tracked as `passage`. It
    /// replaces the parked requests on the same text that `lookup` finds
    /// and, past [`MAX_REQUESTS`], the one parked longest.
    pub fn started(
        &mut self,
        id: RequestId,
        label: String,
        passage: P,
        lookup: impl Fn(P) -> Option<Range<usize>>,
        action: String,
        from_preview: bool,
    ) -> Outcome<P> {
        self.transition(|this, out| {
            let Some(range) = this.open.as_ref().map(|open| open.range.clone()) else {
                return;
            };
            let mut gone = Vec::new();
            for open in std::mem::take(&mut this.parked) {
                let current = open.passage.and_then(&lookup);
                if current.is_none_or(|current| overlaps(&current, &range)) {
                    gone.push(open);
                } else {
                    this.parked.push(open);
                }
            }
            while this.parked.len() >= MAX_REQUESTS {
                gone.push(this.parked.remove(0));
            }
            for passage in gone.iter().filter_map(|open| open.passage) {
                out.push(Effect::Untrack(passage));
            }
            if let Some(open) = &mut this.open {
                if let Some(old) = open.passage.replace(passage) {
                    out.push(Effect::Untrack(old));
                }
                open.action = action;
                open.from_preview = from_preview;
            }
            let running = Mode::Running {
                id,
                label,
                previews: Vec::new(),
            };
            this.set_mode(running, None, out);
        })
    }

    /// The shown popover's action couldn't start, for this reason.
    pub fn failed(&mut self, err: String) -> Outcome<P> {
        self.transition(|this, out| this.set_mode(Mode::Error(err), None, out))
    }

    /// Swaps the items for the comment field.
    pub fn start_comment(&mut self) -> Outcome<P> {
        self.transition(|this, out| this.set_mode(Mode::Comment, None, out))
    }

    /// Leaves the comment field for `items`, the items it replaced, with
    /// Comment highlighted; `None` when not commenting.
    pub fn back(&mut self, items: Mode) -> Option<Outcome<P>> {
        if !self.commenting() {
            return None;
        }
        let highlighted = items.comment_item();
        Some(self.transition(|this, out| this.set_mode(items, highlighted, out)))
    }

    fn set_mode(&mut self, mode: Mode, highlighted: Option<usize>, out: &mut Outcome<P>) {
        if let Some(open) = &mut self.open {
            let key = mode.fade_key();
            if key != open.mode.fade_key() {
                out.push(Effect::Fade(key.is_some()));
            }
            open.mode = mode;
            open.highlighted = highlighted;
            out.push(Effect::Changed);
        }
    }

    /// The call `id` has `options`, its results when `done`. The shown
    /// request's are staged while `panel_open`, else shown; a parked one's
    /// previews wait for it to be reopened.
    pub fn options_arrived(
        &mut self,
        id: RequestId,
        options: Vec<String>,
        done: bool,
        panel_open: bool,
    ) -> Outcome<P> {
        self.transition(|this, out| this.options_in(id, options, done, panel_open, out))
    }

    fn options_in(
        &mut self,
        id: RequestId,
        options: Vec<String>,
        done: bool,
        panel_open: bool,
        out: &mut Outcome<P>,
    ) {
        let Some(open) = self.open.as_mut().filter(|open| open.mode.is_request(id)) else {
            if let Some(Open {
                mode: Mode::Running { previews, .. },
                ..
            }) = self.parked.iter_mut().find(|open| open.mode.is_request(id))
            {
                *previews = options;
                out.push(Effect::Notify);
            }
            return;
        };
        if !panel_open {
            open.staged = None;
            return self.show_options(options, done, out);
        }
        open.staged = Some(Staged { options, done });
        out.push(Effect::Staged { done });
    }

    /// The call `id` ended with `result`: shown, or kept with the parked
    /// request for when it's reopened.
    pub fn request_done(
        &mut self,
        id: RequestId,
        result: Result<Vec<String>, String>,
        panel_open: bool,
    ) -> Outcome<P> {
        self.transition(|this, out| {
            if this
                .open
                .as_ref()
                .is_some_and(|open| open.mode.is_request(id))
            {
                match result {
                    Ok(options) => this.options_in(id, options, true, panel_open, out),
                    Err(err) => this.set_mode(Mode::Error(err), None, out),
                }
            } else if let Some(index) = this.parked.iter().position(|open| open.mode.is_request(id))
            {
                match result {
                    // Nothing came of it: nothing to come back to.
                    Ok(options) if options.is_empty() => {
                        let open = this.parked.remove(index);
                        if let Some(passage) = open.passage {
                            out.push(Effect::Untrack(passage));
                        }
                    }
                    Ok(options) => this.parked[index].mode = Mode::Results(options),
                    Err(err) => this.parked[index].mode = Mode::Error(err),
                }
                out.push(Effect::Notify);
            }
        })
    }

    /// Shows `options`: the results when `done`, else previews. A
    /// highlighted preview stays highlighted while it is still there.
    fn show_options(&mut self, options: Vec<String>, done: bool, out: &mut Outcome<P>) {
        let highlighted = self
            .open
            .as_ref()
            .and_then(|open| open.highlighted)
            .filter(|&index| index < options.len());
        if done {
            let highlighted = highlighted.or(Some(0));
            return self.set_mode(Mode::Results(options), highlighted, out);
        }
        if let Some(Open {
            mode: Mode::Running { previews, .. },
            highlighted: shown,
            ..
        }) = &mut self.open
            && *previews != options
        {
            *previews = options;
            *shown = highlighted;
            out.push(Effect::Changed);
        }
    }

    /// Shows the staged options; the panel has their size, or stopped
    /// waiting for it. `None` when none are staged.
    pub fn unstage(&mut self) -> Option<Outcome<P>> {
        let staged = self.open.as_mut()?.staged.take()?;
        Some(self.transition(|this, out| this.show_options(staged.options, staged.done, out)))
    }

    pub fn item_count(&self) -> usize {
        match self.open.as_ref().map(|open| &open.mode) {
            Some(Mode::Actions(actions)) => actions.len() + 2,
            Some(Mode::Several(_)) => 1,
            Some(mode) => mode.options().map_or(0, <[String]>::len),
            None => 0,
        }
    }

    pub fn set_highlight(&mut self, index: usize) -> Outcome<P> {
        let mut out = Outcome::default();
        if let Some(open) = &mut self.open
            && open.highlighted != Some(index)
        {
            open.highlighted = Some(index);
            out.push(Effect::Redraw);
        }
        out
    }

    /// Moves the highlight `delta` items, wrapping around.
    pub fn move_highlight(&mut self, delta: isize) -> Outcome<P> {
        let mut out = Outcome::default();
        let count = self.item_count() as isize;
        if let Some(open) = &mut self.open
            && count > 0
        {
            let current = open
                .highlighted
                .map_or(if delta > 0 { -1 } else { 0 }, |i| i as isize);
            open.highlighted = Some((current + delta).rem_euclid(count) as usize);
            out.push(Effect::Redraw);
        }
        out
    }

    /// What confirming the highlighted item does, if anything.
    pub fn confirm(&self) -> Option<Confirm> {
        let open = self.open.as_ref()?;
        match &open.mode {
            Mode::Results(_) | Mode::Running { .. } => open.highlighted.map(Confirm::Apply),
            Mode::Actions(_) => open.highlighted.map(Confirm::Pick),
            Mode::Several(_) if open.highlighted.is_some() => Some(Confirm::StartComment),
            Mode::Comment => Some(Confirm::SendComment),
            _ => None,
        }
    }

    /// What the actions' item `index` does: Alternatives first, then the
    /// user's actions, then Comment after a divider.
    pub fn pick(&self, index: usize) -> Option<Pick> {
        let Some(Open {
            mode: Mode::Actions(actions),
            ..
        }) = &self.open
        else {
            return None;
        };
        if index == actions.len() + 1 {
            Some(Pick::StartComment)
        } else if index == 0 {
            Some(Pick::Run {
                action: Action::Alternatives,
                label: "Generating alternatives…".into(),
                name: "Alternatives".into(),
            })
        } else {
            let action = actions.get(index - 1)?;
            Some(Pick::Run {
                action: Action::Instruction(action.prompt.clone()),
                label: format!("{}…", action.name),
                name: action.name.clone(),
            })
        }
    }

    /// Applies option `index` of the shown request to its passage, which
    /// ends its call: a preview applies as well, since it is complete, and
    /// nothing the agent sends later reaches the text. `None` when there is
    /// no such option.
    pub fn apply(&mut self, index: usize) -> Option<Outcome<P>> {
        let open = self.open.as_ref()?;
        let option = open.mode.options()?.get(index)?.clone();
        Some(self.transition(|this, out| {
            let open = this.open.take().expect("checked above");
            out.push(Effect::Changed);
            if let Some(passage) = open.passage {
                out.push(Effect::Apply {
                    passage,
                    expected: open.text.get(open.range.clone()).map(str::to_owned),
                    option,
                    action: open.action,
                });
            }
        }))
    }

    /// The call `id` streams a continuation into the editor's ghost,
    /// ending the ghost's call before it.
    pub fn ghost_started(&mut self, id: RequestId) -> Outcome<P> {
        self.transition(|this, _| {
            this.ghost = Some(Ghost {
                id,
                accepted: String::new(),
                done: false,
            })
        })
    }

    /// Ends the ghost's call, leaving the editor's ghost to the editor.
    pub fn drop_ghost(&mut self) -> Outcome<P> {
        self.transition(|this, _| this.ghost = None)
    }

    /// Ends the ghost's call and removes the ghost.
    pub fn end_ghost(&mut self) -> Outcome<P> {
        self.transition(|this, out| this.end_ghost_in(out))
    }

    fn end_ghost_in(&mut self, out: &mut Outcome<P>) {
        if self.ghost.take().is_some() {
            out.push(Effect::ClearGhost);
        }
    }

    /// The ghost's call `id` has the continuation as far as `text`, all of
    /// it when `done`: the ghost shows what the user hasn't accepted of it.
    /// A retry starting over shows the waiting ghost; text that no longer
    /// starts with what was accepted ends it.
    pub fn ghost_arrived(&mut self, id: RequestId, text: &str, done: bool) -> Outcome<P> {
        self.transition(|this, out| {
            let Some(ghost) = this.ghost.as_mut().filter(|ghost| ghost.id == id) else {
                return;
            };
            ghost.done = done;
            let rest = match text.strip_prefix(ghost.accepted.as_str()) {
                Some(rest) => rest,
                None if ghost.accepted.starts_with(text) && !done => "",
                None => return this.end_ghost_in(out),
            };
            if done && rest.is_empty() {
                return this.end_ghost_in(out);
            }
            out.push(Effect::Ghost(rest.to_owned()));
        })
    }

    /// The ghost's call `id` failed: the ghost goes, and the popover says
    /// why.
    pub fn ghost_failed(&mut self, id: RequestId, err: String) -> Outcome<P> {
        self.transition(|this, out| {
            if this.is_ghost(id) {
                this.end_ghost_in(out);
                out.push(Effect::ContinueFailed(err));
            }
        })
    }

    /// The user accepted `text` from the ghost, after which the editor's
    /// ghost is `remaining`: whether its text is empty, or `None` when it is
    /// gone. Once all of a finished continuation is in, or the ghost is
    /// gone, its call ends.
    pub fn ghost_accepted(&mut self, text: &str, remaining: Option<bool>) -> Outcome<P> {
        self.transition(|this, out| {
            let Some(ghost) = &mut this.ghost else { return };
            ghost.accepted.push_str(text);
            if remaining.is_none() || (ghost.done && remaining == Some(true)) {
                this.end_ghost_in(out);
            }
        })
    }
}

/// Whether two ranges share text, or are the same empty range.
pub fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a == b || (a.start < b.end && b.start < a.end)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    type Passages = HashMap<u32, Range<usize>>;

    fn lookup(passages: &Passages) -> impl Fn(u32) -> Option<Range<usize>> + '_ {
        |id| passages.get(&id).cloned()
    }

    /// Starts a request on `range` of the shown popover, as the passage
    /// `passage`, and returns its call.
    fn start(
        state: &mut State<u32>,
        passages: &mut Passages,
        passage: u32,
        range: Range<usize>,
    ) -> RequestId {
        state.show(
            range.clone(),
            "Hi there. Bye now.\n".into(),
            Mode::Actions(Vec::new()),
        );
        passages.insert(passage, range);
        let id = state.next_id();
        state.started(
            id,
            "Generating…".into(),
            passage,
            lookup(passages),
            "Alternatives".into(),
            false,
        );
        id
    }

    fn ended(out: &Outcome<u32>) -> Vec<RequestId> {
        out.effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::End(id) => Some(*id),
                _ => None,
            })
            .collect()
    }

    fn untracked(out: &Outcome<u32>) -> Vec<u32> {
        out.effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Untrack(id) => Some(*id),
                _ => None,
            })
            .collect()
    }

    fn shown_options(state: &State<u32>) -> Option<Vec<String>> {
        Some(state.open()?.mode.options()?.to_vec())
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn options_from_the_running_request_show_and_stale_ones_dont() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        let id = start(&mut state, &mut passages, 1, 3..8);
        let stale = state.next_id();
        state.options_arrived(stale, strings(&["stale"]), false, false);
        assert_eq!(shown_options(&state), None);
        let out = state.options_arrived(id, strings(&["first"]), false, false);
        assert_eq!(shown_options(&state), Some(strings(&["first"])));
        assert!(ended(&out).is_empty());

        let out = state.options_arrived(id, strings(&["a", "b"]), true, false);
        let open = state.open().unwrap();
        assert_eq!(open.mode, Mode::Results(strings(&["a", "b"])));
        assert_eq!(open.highlighted, Some(0));
        // The request is over: its call ends, and late options are ignored.
        assert_eq!(ended(&out), [id]);
        state.options_arrived(id, strings(&["late"]), true, false);
        assert_eq!(
            state.open().unwrap().mode,
            Mode::Results(strings(&["a", "b"]))
        );
    }

    #[test]
    fn a_highlighted_preview_stays_while_it_is_there() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        let id = start(&mut state, &mut passages, 1, 3..8);
        state.options_arrived(id, strings(&["a", "b"]), false, false);
        state.set_highlight(1);
        state.options_arrived(id, strings(&["a", "b", "c"]), false, false);
        assert_eq!(state.open().unwrap().highlighted, Some(1));
        state.options_arrived(id, strings(&["a"]), false, false);
        assert_eq!(state.open().unwrap().highlighted, None);
        state.options_arrived(id, strings(&["x", "y"]), true, false);
        assert_eq!(state.open().unwrap().highlighted, Some(0));
    }

    #[test]
    fn options_wait_for_an_open_panel_and_stay_with_their_request() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        let id = start(&mut state, &mut passages, 1, 3..8);
        state.options_arrived(id, strings(&["a"]), false, false);
        let out = state.options_arrived(id, strings(&["a", "b"]), false, true);
        assert_eq!(out.effects, [Effect::Staged { done: false }]);
        // The previews shown apply until the staged ones show.
        assert_eq!(shown_options(&state), Some(strings(&["a"])));
        let out = state.request_done(id, Ok(strings(&["x", "y"])), true);
        assert_eq!(out.effects, [Effect::Staged { done: true }]);
        assert!(matches!(state.open().unwrap().mode, Mode::Running { .. }));
        // Shown once the panel has their size, which ends the call.
        let out = state.unstage().unwrap();
        assert_eq!(ended(&out), [id]);
        assert_eq!(shown_options(&state), Some(strings(&["x", "y"])));
        assert!(state.unstage().is_none());
    }

    #[test]
    fn dismissing_parks_running_and_unseen_requests_and_drops_seen_ones() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        // Running: parked with its call.
        let running = start(&mut state, &mut passages, 1, 0..2);
        let out = state.dismiss(false);
        assert!(ended(&out).is_empty() && untracked(&out).is_empty());
        assert_eq!(out.effects.last(), Some(&Effect::Closed));
        let parked = &state.parked()[0];
        assert!(parked.reopened && parked.mode.is_request(running));

        // Finished while the panel waited for their size: unseen, kept.
        let id = start(&mut state, &mut passages, 2, 3..8);
        state.request_done(id, Ok(strings(&["a"])), true);
        state.set_highlight(0);
        state.dismiss(false);
        assert_eq!(state.parked().len(), 2);
        let parked = &state.parked()[1];
        assert_eq!(parked.mode, Mode::Results(strings(&["a"])));
        assert_eq!(parked.highlighted, None);

        // Seen: dropped, unless kept or persistent.
        let id = start(&mut state, &mut passages, 3, 10..13);
        state.request_done(id, Ok(strings(&["b"])), false);
        let out = state.dismiss(false);
        assert_eq!(untracked(&out), [3]);
        assert_eq!(state.parked().len(), 2);
        for (passage, range) in [(4, 14..15), (5, 16..17)] {
            let id = start(&mut state, &mut passages, passage, range);
            state.request_done(id, Ok(strings(&["c"])), false);
            if passage == 4 {
                state.keep(false);
            } else {
                state.dismiss(true);
            }
            let parked = state.parked().last().unwrap();
            assert_eq!(parked.passage, Some(passage));
            assert!(!parked.kept);
        }
        // An error or no options at all aren't worth coming back to.
        let id = start(&mut state, &mut passages, 6, 18..19);
        state.request_done(id, Err("failed".into()), false);
        assert_eq!(untracked(&state.dismiss(true)), [6]);
        let id = start(&mut state, &mut passages, 7, 18..19);
        state.request_done(id, Ok(Vec::new()), false);
        assert_eq!(untracked(&state.dismiss(true)), [7]);
        // Something that isn't a request just closes.
        state.show(0..1, "x".into(), Mode::Several(2));
        let out = state.dismiss(false);
        assert_eq!(out.effects, [Effect::Dismissed, Effect::Closed]);
    }

    #[test]
    fn a_parked_request_takes_its_result_and_drops_an_empty_one() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        let ids: Vec<_> = [(1, 0..2), (2, 3..5), (3, 6..8)]
            .into_iter()
            .map(|(passage, range)| {
                let id = start(&mut state, &mut passages, passage, range);
                state.dismiss(false);
                id
            })
            .collect();
        state.options_arrived(ids[0], strings(&["p"]), false, false);
        assert_eq!(state.parked()[0].mode.options(), Some(&strings(&["p"])[..]));
        let out = state.request_done(ids[0], Ok(strings(&["a", "b"])), false);
        assert_eq!(ended(&out), [ids[0]]);
        assert_eq!(state.parked()[0].mode, Mode::Results(strings(&["a", "b"])));
        state.request_done(ids[1], Err("no".into()), false);
        assert_eq!(state.parked()[1].mode, Mode::Error("no".into()));
        let out = state.request_done(ids[2], Ok(Vec::new()), false);
        assert_eq!(untracked(&out), [3]);
        assert_eq!(state.parked().len(), 2);
    }

    #[test]
    fn a_new_request_replaces_those_on_its_text_and_the_oldest_past_the_limit() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        let first = start(&mut state, &mut passages, 1, 4..6);
        state.dismiss(false);
        let out = {
            state.show(5..9, "text".into(), Mode::Actions(Vec::new()));
            passages.insert(2, 5..9);
            let id = state.next_id();
            state.started(id, "…".into(), 2, lookup(&passages), "A".into(), true)
        };
        assert_eq!(untracked(&out), [1]);
        assert_eq!(ended(&out), [first]);
        assert!(state.parked().is_empty());
        let open = state.open().unwrap();
        assert_eq!(
            (open.passage, open.action.as_str(), open.from_preview),
            (Some(2), "A", true)
        );
        state.dismiss(false);

        // A passage an edit removed goes too.
        passages.remove(&2);
        let mut ids = Vec::new();
        for (passage, range) in [(3, 10..11), (4, 12..13), (5, 14..15), (6, 16..17)] {
            ids.push(start(&mut state, &mut passages, passage, range));
            state.dismiss(false);
        }
        assert_eq!(state.parked().len(), 4);
        let parked: Vec<_> = state.parked().iter().map(|open| open.passage).collect();
        assert_eq!(parked, [Some(3), Some(4), Some(5), Some(6)]);
        let out = {
            state.show(20..21, "text".into(), Mode::Actions(Vec::new()));
            passages.insert(7, 20..21);
            let id = state.next_id();
            state.started(id, "…".into(), 7, lookup(&passages), "A".into(), false)
        };
        assert_eq!(untracked(&out), [3]);
        assert_eq!(ended(&out), [ids[0]]);
    }

    #[test]
    fn ranges_overlap_when_they_share_text_or_are_the_same_empty_range() {
        assert!(overlaps(&(0..4), &(3..6)));
        assert!(!overlaps(&(0..3), &(3..6)));
        assert!(overlaps(&(3..3), &(3..3)));
        assert!(overlaps(&(2..5), &(3..3)));
        assert!(!overlaps(&(3..3), &(3..6)));
    }

    #[test]
    fn edits_drop_the_requests_they_touched_with_their_calls() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        let parked = start(&mut state, &mut passages, 1, 0..2);
        state.dismiss(false);
        let shown = start(&mut state, &mut passages, 2, 3..5);
        passages.remove(&1);
        let out = state.drop_touched(lookup(&passages));
        assert_eq!(out.effects, [Effect::Notify, Effect::End(parked)]);
        passages.remove(&2);
        let out = state.drop_touched(lookup(&passages));
        assert_eq!(out.effects, [Effect::Closed, Effect::End(shown)]);
        assert!(!state.has_requests());
    }

    #[test]
    fn discarding_ends_the_shown_request_or_every_parked_one() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        let a = start(&mut state, &mut passages, 1, 0..2);
        state.dismiss(false);
        let b = start(&mut state, &mut passages, 2, 3..5);
        let out = state.discard();
        assert_eq!(
            out.effects,
            [Effect::Untrack(2), Effect::Closed, Effect::End(b)]
        );
        let out = state.discard_parked();
        assert_eq!(
            out.effects,
            [Effect::Untrack(1), Effect::Notify, Effect::End(a)]
        );
        assert!(state.discard_parked().effects.is_empty());
    }

    #[test]
    fn the_request_keys_cycle_through_the_requests_in_text_order() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        for (passage, range) in [(1, 10..12), (2, 0..2), (3, 5..7)] {
            let id = start(&mut state, &mut passages, passage, range);
            state.request_done(id, Ok(strings(&["x"])), false);
            state.keep(false);
        }
        let shown = |state: &State<u32>| state.open().and_then(|open| open.passage);
        // From the caret: the next after it, the previous before it.
        state.cycle(true, 3, lookup(&passages), false);
        assert_eq!(shown(&state), Some(3));
        assert_eq!(state.open().unwrap().highlighted, Some(0));
        state.dismiss(true);
        state.cycle(false, 3, lookup(&passages), true);
        assert_eq!(shown(&state), Some(2));
        // From the one shown, wrapping around.
        state.cycle(false, 0, lookup(&passages), true);
        assert_eq!(shown(&state), Some(1));
        state.cycle(true, 0, lookup(&passages), true);
        assert_eq!(shown(&state), Some(2));
        // With persistence the one passed over stays.
        assert_eq!(state.parked().len(), 2);
    }

    #[test]
    fn engaging_the_shown_request_keeps_it() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        let id = start(&mut state, &mut passages, 1, 0..2);
        state.request_done(id, Ok(strings(&["x"])), false);
        // The only request: the keys come back to it.
        let out = state.cycle(true, 0, lookup(&passages), false);
        assert!(out.effects.is_empty());
        assert_eq!(state.open().unwrap().passage, Some(1));
        // A click on a passage reopens it in the pane clicked, parking the
        // shown one if it's worth coming back to.
        state.keep(false);
        start(&mut state, &mut passages, 2, 3..5);
        let out = state.reopen_clicked(1, true, false);
        assert_eq!(out.effects[0], Effect::Dismissed);
        assert!(out.effects.contains(&Effect::Reveal(1)));
        let open = state.open().unwrap();
        assert!(open.from_preview && open.passage == Some(1));
        assert_eq!(state.parked()[0].passage, Some(2));
        // Not a parked request: nothing happens.
        assert!(state.reopen_clicked(1, false, false).effects.is_empty());
    }

    #[test]
    fn applying_an_option_ends_the_call_and_checks_the_passage() {
        let (mut state, mut passages) = (State::default(), Passages::new());
        let id = start(&mut state, &mut passages, 1, 3..8);
        // Nothing to apply until a preview is complete.
        assert_eq!(state.item_count(), 0);
        assert!(state.apply(0).is_none());
        state.options_arrived(id, strings(&["you"]), false, false);
        assert_eq!(state.move_highlight(1).effects, [Effect::Redraw]);
        assert_eq!(state.confirm(), Some(Confirm::Apply(0)));
        let out = state.apply(0).unwrap();
        assert_eq!(
            out.effects,
            [
                Effect::Changed,
                Effect::Apply {
                    passage: 1,
                    expected: Some("there".into()),
                    option: "you".into(),
                    action: "Alternatives".into(),
                },
                Effect::End(id),
            ]
        );
        assert!(state.open().is_none());
    }

    #[test]
    fn the_items_confirm_by_kind_and_the_highlight_wraps() {
        let actions = vec![SelectionAction {
            name: "Shorter".into(),
            prompt: "Make it shorter".into(),
        }];
        let mut state = State::<u32>::default();
        state.show(0..2, "Hi".into(), Mode::Actions(actions));
        assert_eq!(state.confirm(), None);
        assert_eq!(state.item_count(), 3);
        state.move_highlight(-1);
        assert_eq!(state.confirm(), Some(Confirm::Pick(2)));
        assert_eq!(state.pick(2), Some(Pick::StartComment));
        assert!(matches!(
            state.pick(0),
            Some(Pick::Run {
                action: Action::Alternatives,
                ..
            })
        ));
        assert_eq!(
            state.pick(1),
            Some(Pick::Run {
                action: Action::Instruction("Make it shorter".into()),
                label: "Shorter…".into(),
                name: "Shorter".into(),
            })
        );
        state.move_highlight(1);
        assert_eq!(state.open().unwrap().highlighted, Some(0));

        // Comment fades in, and back highlights Comment among the items.
        let out = state.start_comment();
        assert_eq!(out.effects, [Effect::Fade(true), Effect::Changed]);
        assert_eq!(state.confirm(), Some(Confirm::SendComment));
        let out = state.back(Mode::Several(2)).unwrap();
        assert_eq!(out.effects, [Effect::Fade(false), Effect::Changed]);
        assert_eq!(state.open().unwrap().highlighted, Some(0));
        assert_eq!(state.confirm(), Some(Confirm::StartComment));
        assert!(state.back(Mode::Several(2)).is_none());
    }

    /// A ghost streaming from the call it returns.
    fn ghost(state: &mut State<u32>) -> RequestId {
        let id = state.next_id();
        state.ghost_started(id);
        id
    }

    #[test]
    fn the_ghost_shows_what_is_not_yet_accepted_and_ends_when_replies_diverge() {
        let mut state = State::<u32>::default();
        let id = ghost(&mut state);
        let stale = state.next_id();
        assert_eq!(
            state.ghost_arrived(id, " jumps", false).effects,
            [Effect::Ghost(" jumps".into())]
        );
        assert!(
            state
                .ghost_arrived(stale, " nope", false)
                .effects
                .is_empty()
        );
        // Accepting a word keeps the call.
        assert!(
            state
                .ghost_accepted(" jumps", Some(true))
                .effects
                .is_empty()
        );
        assert_eq!(
            state.ghost_arrived(id, " jumps over.", false).effects,
            [Effect::Ghost(" over.".into())]
        );
        // A retry starts over: the ghost waits; then it says something else.
        assert_eq!(
            state.ghost_arrived(id, " ju", false).effects,
            [Effect::Ghost(String::new())]
        );
        let out = state.ghost_arrived(id, " leaps.", false);
        assert_eq!(out.effects, [Effect::ClearGhost, Effect::End(id)]);
        assert!(state.ghost().is_none());
    }

    #[test]
    fn the_ghost_ends_once_all_of_it_is_in_or_it_is_gone() {
        let mut state = State::<u32>::default();
        // Finished, then all accepted.
        let id = ghost(&mut state);
        state.ghost_arrived(id, " Next.", true);
        assert!(
            state
                .ghost_accepted(" Next", Some(false))
                .effects
                .is_empty()
        );
        let out = state.ghost_accepted(".", Some(true));
        assert_eq!(out.effects, [Effect::ClearGhost, Effect::End(id)]);
        // Accepted whole while still running: the editor's ghost is gone.
        let id = ghost(&mut state);
        state.ghost_arrived(id, " More", false);
        assert_eq!(
            state.ghost_accepted(" More", None).effects,
            [Effect::ClearGhost, Effect::End(id)]
        );
        // A finished continuation that adds nothing ends at once.
        let id = ghost(&mut state);
        state.ghost_accepted(" A", Some(true));
        assert_eq!(
            state.ghost_arrived(id, " A", true).effects,
            [Effect::ClearGhost, Effect::End(id)]
        );
    }

    #[test]
    fn a_ghost_failure_is_reported_unless_it_was_superseded() {
        let mut state = State::<u32>::default();
        let old = ghost(&mut state);
        let id = ghost(&mut state);
        assert!(state.ghost_failed(old, "old".into()).effects.is_empty());
        let out = state.ghost_failed(id, "pi exited".into());
        assert_eq!(
            out.effects,
            [
                Effect::ClearGhost,
                Effect::ContinueFailed("pi exited".into()),
                Effect::End(id)
            ]
        );
        // Replacing or dropping a ghost ends its call, leaving the editor's.
        let a = ghost(&mut state);
        let b = state.next_id();
        assert_eq!(state.ghost_started(b).effects, [Effect::End(a)]);
        assert_eq!(state.drop_ghost().effects, [Effect::End(b)]);
    }

    #[test]
    fn a_request_shows_in_its_own_pane_unless_that_is_hidden() {
        let mut open = Open::<u32>::new(0..1, String::new(), Mode::Several(1));
        assert!(!open.shows_in_preview((true, true)));
        assert!(open.shows_in_preview((false, true)));
        open.from_preview = true;
        assert!(open.shows_in_preview((true, true)));
        assert!(!open.shows_in_preview((true, false)));
        assert!(open.shows_in_preview((false, false)));
    }
}
