//! Draft storage: one directory per draft, no database.
//!
//! Each draft lives in `<root>/<id>/` with `draft.md` (the message text),
//! `meta.json` (see [`Meta`]), `session/` (where a Pi draft's session file
//! lives) and, once the agent has edited it, `history.json` (see
//! [`History`]).
//! The drafts list is a scan of these directories. Files are replaced
//! atomically, so a reader such as the `draftmux` CLI sees either the old or
//! the new contents, never a partial write.

mod atomic;
mod autosave;
mod config;
mod history;
mod linked;
mod meta;
mod store;

pub use atomic::write as write_atomic;
pub use autosave::{Autosave, Conflict};
pub use config::{CONFIG_DIR_VAR, CONFIG_FILES, config_dir, prepare_config_dir};
pub use history::{Edit, History};
pub use linked::{FileSave, FileState, sha256};
pub use meta::{
    Backend, ClaudeFork, ClaudeSession, DraftSettings, LinkedFile, Meta, ModelChoice, OmpSession,
    PiSession, Source, SourceKind, Status, Syntax, Target,
};
pub use store::{DATA_DIR_VAR, Draft, NewDraft, Scan, Store, by_activity, data_dir};
