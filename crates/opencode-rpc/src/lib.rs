//! Client and process manager for opencode 2's server.
//!
//! Each draft owns one `opencode serve --stdio --port 0` process, driven
//! through [`Agent`]: JSON requests over loopback HTTP with a random
//! password, and the server's events over server-sent events, subscribed
//! before any prompt. The server exits when its stdin, held as a lease,
//! closes. It starts when the draft is focused or first used and stops
//! when idle or switched away from. A crash, the process exiting or the
//! event stream breaking, is reported as [`AgentEvent::Crashed`] with the
//! interrupted prompt, and the next request starts a new server. opencode
//! keeps sessions in its database, so a new server continues where the
//! old one stopped. Servers older than 2.0 are refused.
//!
//! [`OpencodeAgent`] adapts an [`Agent`] to the backend-neutral
//! `draftmux_agent::Agent` contract the chat uses and keeps the agent to
//! its draft with session permission rules ([`draft_rules`]).
//!
//! A draft's session is created once at handoff by [`fork`] or
//! [`create_session`], after [`session_info`] reads the source's directory
//! and model, and [`switch_model`] may move it to another model;
//! [`generate`] answers a one-off prompt from a session's context, as for
//! selection actions, and [`models`] lists opencode's models. Each runs a
//! server of its own for the request. [`oneshot`] runs [`generate`] through
//! the one-off request contract, on the chat's server when there is one.
//!
//! The protocol follows opencode 2.4.3 as observed:
//!
//! - The model catalog fills in a few seconds after the server starts.
//! - A prompt restores an archived session, so [`LaunchSpec::archived`]
//!   archives it again after each prompt.
//! - Synthetic messages sent with `resume: false` are delivered with the
//!   next prompt, but after a compaction queued before them.
//!
//! The crate doesn't depend on gpui: requests return futures and events
//! arrive on a `futures` channel, both usable from gpui's executors.

mod agent;
mod contract;
mod error;
mod http;
pub mod oneshot;
mod policy;
mod server;
mod session;

use serde_json::{Value, json};

pub use agent::{Agent, AgentEvent, CommandFactory, Config, LaunchSpec, ModelInfo};
pub use contract::{DraftContext, OpencodeAgent};
pub use error::Error;
pub use policy::{DraftPaths, Effect, Rule, draft_rules};
pub use session::{
    Boundary, Forked, SessionInfo, create_session, fork, generate, models, session_info,
    switch_model,
};

/// A model as opencode names it, with the variant, its thinking setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub provider: String,
    pub id: String,
    /// `None` is the model's default variant.
    pub variant: Option<String>,
}

impl ModelRef {
    pub(crate) fn to_json(&self) -> Value {
        let mut model = json!({"id": self.id, "providerID": self.provider});
        if let Some(variant) = &self.variant {
            model["variant"] = json!(variant);
        }
        model
    }

    pub(crate) fn from_json(model: &Value) -> Option<Self> {
        Some(Self {
            provider: model["providerID"].as_str()?.to_owned(),
            id: model["id"].as_str()?.to_owned(),
            variant: model["variant"]
                .as_str()
                .filter(|variant| *variant != "default")
                .map(str::to_owned),
        })
    }
}
