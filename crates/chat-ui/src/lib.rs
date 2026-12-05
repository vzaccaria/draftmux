//! Draftmux's agent chat, for any GPUI app that talks to a
//! [`draftmux_agent::Agent`]: the transcript and composer ([`Chat`]), which
//! asks its app for what depends on what the conversation is about through
//! [`ChatHost`]; the model and thinking control with its model picker; and
//! the word-level changes an edit tool made.
//!
//! Hosts call [`init`] once to bind the composer's keys, and
//! [`model_picker::init`] for the picker's.

mod chat;
pub mod chat_model;
pub mod edit_changes;
mod host;
pub mod model_picker;

pub use chat::{
    COMPOSER_RADIUS, Chat, ChatEvent, CompactSession, Send, Stop, close_button, init, quote_label,
};
pub use host::{AgentInfo, ChatHost, StartedAgent, SwitchOffer, SwitchTarget};
