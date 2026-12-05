//! What a [`Chat`](crate::Chat) asks of the app it is in.
//!
//! The chat draws conversations and sends what the user writes; the app
//! decides what each conversation is about. A [`ChatHost`] starts each
//! session's agent, names the files the agent works on, puts what goes with
//! the next message (such as quoted text or images) in the composer, and
//! shows where an edit landed.
//!
//! The chat calls the host while it is itself being updated or drawn, so a
//! host mustn't update the chat entity from these calls. It may update its
//! own entities; to redraw the chat after they change, notify the chat
//! entity from an observer.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use draftmux_agent::transcript::Item;
use draftmux_agent::{Agent, Content, Event, Events};
use gpui::{AnyElement, App, SharedString, Task, Window};

use crate::chat_model;

/// How the chat names and draws the agent a session talks to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgentInfo {
    /// The name the chat's own text uses for the agent, such as "Starting
    /// Claude…".
    pub short_name: &'static str,
    /// The name in the chat's header.
    pub title: &'static str,
    /// The header's icon for the agent, an asset path.
    pub icon: &'static str,
    /// The icon's size in pixels, which evens out marks drawn at different
    /// weights.
    pub icon_size: f32,
}

/// A session's agent, as [`ChatHost::start_agent`] started it.
pub struct StartedAgent {
    pub agent: Arc<dyn Agent>,
    /// The agent's events, which the chat applies to the session's
    /// transcript.
    pub events: Events,
    /// How the model control names the agent's model and thinking setting.
    pub model: chat_model::ModelTerms,
    /// The host's own work for this agent, such as reading a side channel
    /// it reports on. Dropped with the session.
    pub tasks: Vec<Task<()>>,
}

/// An offer to move a session to another agent: the header's agent name
/// opens a menu of the session's agent, checked, and the agents it can move
/// to.
pub struct SwitchOffer {
    /// The agent name's tooltip, such as "Switch agent".
    pub tooltip: SharedString,
    /// The menu's agents, in order; never empty.
    pub targets: Vec<SwitchTarget>,
}

/// An agent a session can move to, a row in [`SwitchOffer`]'s menu.
#[derive(Clone)]
pub struct SwitchTarget {
    /// The host's name for the agent, which
    /// [`ChatEvent::SwitchAgent`](crate::ChatEvent::SwitchAgent) passes back.
    pub key: SharedString,
    /// How the menu row names and draws the agent.
    pub info: AgentInfo,
    /// The question asked before leaving a conversation behind for this
    /// agent, and its detail.
    pub confirm: (String, String),
}

pub trait ChatHost: 'static {
    /// Starts session `id`'s agent, or says why it can't. The chat focuses
    /// the agent and loads its history once it starts.
    fn start_agent(&self, id: &str, cx: &mut App) -> Task<Result<StartedAgent, String>>;

    /// The agent session `id` talks to, known before it starts; with no
    /// `id`, the agent the header shows when no session is.
    fn agent_info(&self, id: Option<&str>, cx: &App) -> AgentInfo;

    /// The directory session `id`'s agent works in; tool rows show paths
    /// in it relative to it.
    fn working_dir(&self, id: &str, cx: &App) -> Option<PathBuf>;

    /// The tool rows' name for `path`, an absolute path session `id`'s agent
    /// used, in place of the usual relative or `~` form.
    fn path_label(&self, _id: &str, _path: &Path, _cx: &App) -> Option<String> {
        None
    }

    /// A short note beside the agent's name in the header, and its tooltip.
    fn header_detail(&self, _id: &str, _cx: &App) -> Option<(String, String)> {
        None
    }

    /// The agents session `id` can move to, if any. Picking one emits
    /// [`ChatEvent::SwitchAgent`](crate::ChatEvent::SwitchAgent).
    fn switch_offer(&self, _id: &str, _cx: &App) -> Option<SwitchOffer> {
        None
    }

    /// Drawn above session `id`'s transcript.
    fn banner(&self, _id: &str, _cx: &mut App) -> Option<AnyElement> {
        None
    }

    /// Items shown above session `id`'s restored history, which leaves out
    /// `earlier` messages the session continues from.
    fn history_preamble(&self, _id: &str, _earlier: usize, _cx: &App) -> Vec<Item> {
        Vec::new()
    }

    /// The new text of the file a finished tool wrote, when `event` is a
    /// write the host follows. It is reported with
    /// [`ChatEvent::FilesChanged`](crate::ChatEvent::FilesChanged) and
    /// counted in the tool's stats.
    fn written_text(&self, _id: &str, _event: &Event, _cx: &App) -> Option<String> {
        None
    }

    /// What compacting the conversation keeps, beyond the agent's own
    /// summary.
    fn compact_instructions(&self, id: &str, cx: &App) -> String;

    /// The composer's placeholder for session `id`, with
    /// [`attachments`](Self::attachments) as they are now.
    fn placeholder(&self, id: &str, cx: &App) -> SharedString;

    /// Drawn in the composer's footer beside the send button: what goes
    /// with the next message, such as chips for quoted text or images.
    fn attachments(&self, _id: &str, _window: &mut Window, _cx: &mut App) -> Option<AnyElement> {
        None
    }

    /// The prompt for `message`, the composer's text, with what is
    /// attached to it, which the message takes.
    fn attach(&self, _id: &str, message: &str, _cx: &mut App) -> Vec<Content> {
        Content::text(message)
    }

    /// Where `text`, an edit's new text, is now in what the host shows of
    /// the edited file, for revealing the edit's changes there.
    fn locate_edit(&self, _id: &str, _text: &str, _cx: &App) -> Option<usize> {
        None
    }

    /// Shows `range` of what [`locate_edit`](Self::locate_edit) searched.
    fn reveal_edit(&self, _id: &str, _range: Range<usize>, _cx: &mut App) {}

    /// The tooltip of a change [`locate_edit`](Self::locate_edit) found.
    fn reveal_edit_label(&self) -> SharedString {
        "Show the change".into()
    }
}
