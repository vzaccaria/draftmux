//! Client and process manager for agents that speak the Agent Client
//! Protocol (ACP, JSON-RPC 2.0 over stdio), such as Google Antigravity's
//! `agy acp`.
//!
//! [`Agent`] runs one session's agent process: it starts on demand,
//! creates or loads the session, applies its configuration options, sends
//! prompts, relays the session's updates and the agent's permission
//! requests, and stops when idle or blurred. A crash is reported and the
//! next request starts a new process on the same session.
//!
//! [`AcpDraftAgent`] keeps a draft's agent to Draftmux's rules behind the
//! shared agent contract: context blocks in the prompt, file changes only
//! to the draft, approved through the agent's permission requests, and a
//! record of the conversation of Draftmux's own. [`Flavor`] holds what
//! differs between agents; [`agy`] is Antigravity's.
//!
//! [`Oneshot`] runs a one-off prompt, such as a selection action, in a new
//! session that is deleted afterwards.
//!
//! The crate never reads an agent's credentials or its conversation
//! storage, and the agent's own loop runs every turn.

mod agent;
pub mod agy;
mod connection;
mod contract;
mod oneshot;
mod policy;
mod protocol;
mod transcript;

pub use agent::{
    Agent, AgentEvent, CommandFactory, Config, Error, LaunchSpec, PermissionRequest, PromptContext,
    Setting,
};
pub use contract::{
    AcpDraftAgent, DraftContext, DraftSession, Flavor, Record, Records, instructions_block,
};
pub use oneshot::{Cleanup, Oneshot, OneshotSpec, Reply};
pub use protocol::{ConfigOption, Diff, ToolCall};
