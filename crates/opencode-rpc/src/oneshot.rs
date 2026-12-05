//! One-off requests about a draft's session, such as selection actions,
//! through the [`draftmux_agent::generation`] contract.
//!
//! opencode answers from the session without adding to it ([`generate`]),
//! on the chat's server when the chat holds the draft's agent, else on a
//! server of its own. It applies no tools and sends the answer in one
//! piece, as one [`Event::Done`]. Cancelling returns at once: the request
//! goes on in the background and its answer is dropped, and a server of its
//! own stops then.
//!
//! [`generate`]: crate::generate

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use draftmux_agent::generation::{self, Cancelled, Event, Failure};

use crate::{CommandFactory, ModelRef, OpencodeAgent};

/// How often a request checks its cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// The server a request runs on.
pub enum Server {
    /// The chat's agent for the draft.
    Chat(Arc<OpencodeAgent>),
    /// A server started for the request with the factory this returns,
    /// which may take a while to find opencode.
    Own(Box<dyn FnOnce() -> Result<CommandFactory, String> + Send>),
}

/// A request on a draft's opencode session.
pub struct Oneshot {
    pub server: Server,
    /// The draft's session ID.
    pub session: String,
    /// With a model, a temporary copy of the session switched to it answers
    /// and is deleted afterwards; none answers on the session's own.
    pub model: Option<ModelRef>,
}

impl generation::Oneshot for Oneshot {
    /// Nothing starts ahead: the server is reached when the prompt is sent.
    fn start(self: Box<Self>, _temp_parent: &Path) -> Result<Box<dyn generation::Started>, String> {
        Ok(self)
    }
}

impl generation::Started for Oneshot {
    fn exited(&mut self) -> bool {
        false
    }

    fn run(
        self: Box<Self>,
        prompt: &str,
        timeout: Duration,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(Event) -> Result<(), String>,
    ) -> Result<(), Failure> {
        let Oneshot {
            server,
            session,
            model,
        } = *self;
        let generate: Box<dyn FnOnce() -> Result<String, String> + Send> = {
            let prompt = prompt.to_owned();
            match server {
                Server::Chat(agent) => Box::new(move || {
                    futures::executor::block_on(agent.generate(model, prompt, timeout))
                        .map_err(|err| err.to_string())
                }),
                Server::Own(command) => {
                    let command = command().map_err(Failure::Failed)?;
                    Box::new(move || {
                        crate::generate(&command, &session, model.as_ref(), &prompt, timeout)
                            .map_err(|err| err.to_string())
                    })
                }
            }
        };
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("opencode-oneshot".into())
            .spawn(move || {
                let _ = tx.send(generate());
            })
            .map_err(|err| Failure::Failed(format!("Couldn't start the opencode call: {err}")))?;
        let answer = loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Failure::Cancelled(Cancelled::Abandoned));
            }
            match rx.recv_timeout(CANCEL_POLL) {
                Ok(answer) => break answer,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    break Err("opencode's selection call stopped without an answer".into());
                }
            }
        };
        on_event(Event::Done(Ok(Some(answer.map_err(Failure::Failed)?)))).map_err(Failure::Failed)
    }
}
