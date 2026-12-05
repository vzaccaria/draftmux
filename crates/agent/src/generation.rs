//! One-off generations, such as selection actions: a request about a
//! draft's conversation that leaves the conversation alone. A backend
//! adapter starts its agent, possibly ahead of the prompt, runs the prompt
//! once and reports the reply as [`Event`]s, so the caller never reads a
//! backend's wire format.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// What a request reports while it runs, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A reply starts, replacing any text before it, such as after a retry
    /// or a tool call whose preceding text was commentary.
    Reset,
    /// A thinking block started.
    Thinking,
    /// More of the current reply's text, with a blank line already put
    /// between its text blocks.
    Text(String),
    /// The tokens the reply took, as the agent reported them, or none.
    Usage(Option<Usage>),
    /// A reply ended: its whole text, which supersedes the text streamed,
    /// or why there is none. The request goes on until [`Event::Settled`],
    /// and a later [`Event::Reset`] can replace the reply.
    Reply(Result<String, Stop>),
    /// The request ended after its last [`Event::Reply`].
    Settled,
    /// The last reply, which also ends the request: its whole text, `None`
    /// for the text streamed since the last [`Event::Reset`], or why there
    /// is none. What the caller makes of it is the agent's own account of
    /// the request, which says more than how its process exited.
    Done(Result<Option<String>, Stop>),
}

/// Why a reply has no text to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// It ran out of tokens.
    Truncated,
    Cancelled,
    Refused,
    /// It ended for another reason, such as an error.
    Unfinished,
    /// The agent's own message for the user.
    Reported(String),
}

/// The tokens a reply took, as the agent reported them. Input that was
/// neither read from nor written to the prompt cache is `input`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

/// Why [`Started::run`] ended without finishing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// A message for the user.
    Failed(String),
    Cancelled(Cancelled),
}

/// What became of a cancelled request's work when [`Started::run`]
/// returned. Cancelling always stops delivery; only some backends can
/// confirm the work stopped too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cancelled {
    /// The request's processes have exited.
    Terminated,
    /// The agent was asked to stop and is shut down in the background.
    Stopping,
    /// The work goes on in the background, and its result is dropped.
    Abandoned,
}

impl Failure {
    /// `Cancelled(how)` when `cancel` is set, whatever the error, else
    /// `Failed(error)`.
    pub fn of(error: String, cancel: &AtomicBool, how: Cancelled) -> Self {
        if cancel.load(Ordering::Relaxed) {
            Failure::Cancelled(how)
        } else {
            Failure::Failed(error)
        }
    }
}

/// A request ready to start, holding what starting it takes.
pub trait Oneshot: Send {
    /// The conversation file the request continues, whose state decides
    /// whether a request started earlier still fits; `None` when it
    /// continues none.
    fn conversation(&self) -> Result<Option<PathBuf>, String> {
        Ok(None)
    }

    /// Starts the agent, which loads the conversation and waits for its
    /// prompt. Temporary files go in a directory of their own in
    /// `temp_parent`, which is gone once the request has ended or the
    /// started request is dropped.
    fn start(self: Box<Self>, temp_parent: &Path) -> Result<Box<dyn Started>, String>;
}

/// A started request waiting for its prompt. Dropping it stops the agent.
pub trait Started: Send {
    /// Whether the agent has exited, so it can't take the prompt.
    fn exited(&mut self) -> bool;

    /// Sends `prompt` and passes what the agent reports to `on_event`.
    /// An error from `on_event` ends the request with that error. Fails
    /// after `timeout`, or soon after `cancel` is set.
    fn run(
        self: Box<Self>,
        prompt: &str,
        timeout: Duration,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event) -> Result<(), String>,
    ) -> Result<(), Failure>;
}
