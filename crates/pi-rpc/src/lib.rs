//! Client and process manager for `pi --mode rpc`, and for oh-my-pi
//! (`omp`), which speaks the same protocol ([`Flavor`]).
//!
//! Each draft owns one pi process, driven through [`Agent`]: JSONL commands
//! on stdin, replies and events on stdout. The process starts when the
//! draft is focused or first used, stops when idle or switched away from,
//! and a crash is reported as [`AgentEvent::Crashed`] with the interrupted
//! prompt so the chat can offer a retry. Session files hold all state, so a
//! new process continues where the old one stopped.
//!
//! The crate doesn't depend on gpui: requests return futures and events
//! arrive on a `futures` channel, both usable from gpui's executors.
//!
//! [`PiAgent`] adapts an [`Agent`] to the backend-neutral
//! `draftmux_agent::Agent` contract the chat uses, keeping pi's wire
//! messages and history conventions inside this crate.
//!
//! A draft's session is created once at handoff by [`fork`], which forks the
//! source pi session, blocks until pi has exited and leaves images in tool
//! results out of the copy.

mod agent;
mod connection;
mod contract;
mod fork;
mod images;
pub mod omp;
mod protocol;

pub use agent::{
    Agent, AgentEvent, CommandFactory, Error, Flavor, LaunchSpec, long_cache_retention,
};
pub use contract::PiAgent;
pub use fork::{ForkSpec, Forked, ModelOverride, fork};
pub use protocol::{AssistantDelta, Disposition, Event, Model, State, ThinkingLevel};
