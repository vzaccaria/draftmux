//! The sessions a draft's agent starts on, for every way a draft is created
//! or moved to another agent: a handoff, a file opened for editing, a blank
//! or sample draft, and switching agents.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use claude_convert::ModelSelection;
use draftmux_pi_rpc::ModelOverride;
use draftmux_settings::Resolved;
use draftmux_storage::{
    AgySession, Backend, ClaudeSession, DraftSettings, OmpSession, OpencodeModel, OpencodeSession,
    PiSession,
};

use crate::open::Opencode;
use crate::source;

/// The agent a new, empty session runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    Pi,
    /// oh-my-pi, which speaks pi's protocol but keeps its own sessions and
    /// profiles.
    Omp,
    Claude,
    Agy,
    Opencode,
}

impl AgentKind {
    pub const ALL: [AgentKind; 5] = [
        AgentKind::Pi,
        AgentKind::Omp,
        AgentKind::Claude,
        AgentKind::Agy,
        AgentKind::Opencode,
    ];

    /// The agent `backend` runs on.
    pub fn of(backend: &Backend) -> Self {
        match backend {
            Backend::Pi(_) => AgentKind::Pi,
            Backend::Omp(_) => AgentKind::Omp,
            Backend::Claude(_) => AgentKind::Claude,
            Backend::Agy(_) => AgentKind::Agy,
            Backend::Opencode(_) => AgentKind::Opencode,
        }
    }

    /// A stable name for the agent, as `--backend` spells it.
    pub fn key(self) -> &'static str {
        match self {
            AgentKind::Pi => "pi",
            AgentKind::Omp => "omp",
            AgentKind::Claude => "claude",
            AgentKind::Agy => "agy",
            AgentKind::Opencode => "opencode",
        }
    }

    /// The agent [`key`](Self::key) names.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.key() == key)
    }

    /// The agent's name in a sentence.
    pub fn name(self) -> &'static str {
        match self {
            AgentKind::Pi => "pi",
            AgentKind::Omp => "omp",
            AgentKind::Claude => "Claude Code",
            AgentKind::Agy => "Antigravity",
            AgentKind::Opencode => "OpenCode",
        }
    }
}

/// The draft settings `resolved` gives a new session on `kind`. The
/// selection model is pi's, or omp's on omp; the other agents keep their
/// own.
pub fn draft_settings(resolved: &Resolved, kind: AgentKind) -> DraftSettings {
    match kind {
        AgentKind::Pi => resolved.draft_settings(),
        AgentKind::Omp => resolved.omp_draft_settings(),
        AgentKind::Claude | AgentKind::Agy | AgentKind::Opencode => DraftSettings {
            selection_model: None,
            ..resolved.draft_settings()
        },
    }
}

/// A new Claude Code session, created when it first runs, on the models
/// `resolved` gives it, with `CLAUDE_CONFIG_DIR` set to `config_dir`.
pub fn claude(resolved: &Resolved, config_dir: Option<PathBuf>) -> ClaudeSession {
    ClaudeSession {
        session_id: uuid::Uuid::new_v4(),
        transcript: None,
        config_dir,
        fork: None,
        model: resolved.claude_drafting_model.value.model().cloned(),
        effort: None,
        selection_model: resolved.claude_selection_model.value.model().cloned(),
    }
}

/// `CLAUDE_CONFIG_DIR` for a Claude Code session forked from `source`: the
/// directory Claude Code wrote the source under (`<dir>/projects/<project>/`),
/// else the `caller`'s own, so the session's transcript goes where the
/// source's did. None for `~/.claude`, which Claude Code uses when it is
/// unset; a login kept in the keychain is only found with it unset.
pub fn claude_config_dir(
    source: Option<&Path>,
    home: &Path,
    caller: Option<&Path>,
) -> Option<PathBuf> {
    let written_under = source
        .and_then(Path::parent)
        .and_then(Path::parent)
        .filter(|projects| projects.file_name() == Some("projects".as_ref()))
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let dir = written_under.or_else(|| {
        caller
            .filter(|dir| dir.is_absolute())
            .map(Path::to_path_buf)
    })?;
    (dir != home.join(".claude")).then_some(dir)
}

/// A new pi session in `cwd` with no messages, in the profile `agent_dir`,
/// written into `session_dir`. It continues on `model`; without one the
/// session names no model and pi uses the profile's default.
pub fn pi_empty(
    cwd: &Path,
    session_dir: &Path,
    agent_dir: PathBuf,
    model: Option<ModelOverride>,
) -> Result<Backend> {
    let selection = model.map_or_else(ModelSelection::default, model_selection);
    let file = claude_convert::empty(cwd, &selection, claude_convert::Agent::Pi)
        .write_into(session_dir)?;
    Ok(Backend::Pi(PiSession {
        agent_dir,
        session_file: Some(file),
    }))
}

/// A new omp session in `cwd` with no messages, in `profile`, written into
/// `session_dir`. It continues on `model`; without one the session names no
/// model and omp starts it on the profile's default.
pub fn omp_empty(
    cwd: &Path,
    session_dir: &Path,
    profile: draftmux_pi_profiles::OmpProfile,
    model: Option<ModelOverride>,
) -> Result<Backend> {
    let selection = model.map_or_else(ModelSelection::default, model_selection);
    let file = claude_convert::empty(cwd, &selection, claude_convert::Agent::Omp)
        .write_into(session_dir)?;
    Ok(Backend::Omp(OmpSession {
        agent_dir: profile.dir,
        profile: profile.name,
        session_file: Some(file),
    }))
}

/// `model` as the model a new pi session continues on.
pub fn model_selection(model: ModelOverride) -> ModelSelection {
    ModelSelection {
        model: Some(claude_convert::Model {
            provider: model.provider,
            id: model.model_id,
        }),
        thinking_level: Some(model.thinking.as_str().to_owned()),
    }
}

/// A new opencode session in `cwd`, archived so that opencode's session
/// lists leave it out, on the `drafting` model, else `fallback`, else
/// opencode's default. Blocks while it runs opencode's server.
pub fn opencode(
    opencode: &Opencode,
    cwd: &Path,
    drafting: Option<OpencodeModel>,
    fallback: Option<draftmux_opencode_rpc::ModelRef>,
    selection_model: Option<OpencodeModel>,
) -> Result<Backend, draftmux_opencode_rpc::Error> {
    let model = drafting
        .as_ref()
        .map(crate::opencode::model_ref)
        .or(fallback);
    let session = draftmux_opencode_rpc::create_session(
        &opencode.command(cwd),
        cwd,
        model.as_ref(),
        true,
        crate::open::FORK_TIMEOUT,
    )?;
    Ok(Backend::Opencode(OpencodeSession {
        session_id: session,
        fork: None,
        model: drafting,
        selection_model,
    }))
}

/// A new, empty session on `kind` in `cwd`, with the settings `resolved`
/// for it. A pi or omp session's file is written into `session_dir`; a Claude Code
/// session is created when it first runs; an opencode session is created
/// now on `opencode`, which fails without one. `claude_config_dir` is the
/// caller's `CLAUDE_CONFIG_DIR`.
pub fn empty(
    kind: AgentKind,
    cwd: &Path,
    session_dir: &Path,
    resolved: &Resolved,
    home: &Path,
    claude_config_dir: Option<&Path>,
    opencode: Option<&Opencode>,
) -> Result<Backend> {
    match kind {
        AgentKind::Opencode => {
            let opencode = opencode.ok_or_else(|| anyhow!("opencode 2 isn't available"))?;
            self::opencode(
                opencode,
                cwd,
                resolved.opencode_drafting_model.value.model().cloned(),
                None,
                resolved.opencode_selection_model.value.model().cloned(),
            )
            .map_err(|err| anyhow!("starting an opencode session: {err}"))
        }
        AgentKind::Agy => Ok(Backend::Agy(AgySession::default())),
        AgentKind::Claude => {
            let config_dir = self::claude_config_dir(None, home, claude_config_dir);
            Ok(Backend::Claude(claude(resolved, config_dir)))
        }
        AgentKind::Pi => {
            let agent_dir = source::settings_profile(resolved.profile.value.as_deref(), home);
            pi_empty(cwd, session_dir, agent_dir, resolved.model_override())
        }
        AgentKind::Omp => {
            let profile = source::settings_omp_profile(resolved.omp_profile.value.as_deref(), home);
            omp_empty(cwd, session_dir, profile, resolved.omp_model_override())
        }
    }
}
