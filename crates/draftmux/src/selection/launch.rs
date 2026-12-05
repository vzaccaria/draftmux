//! What a draft's selection calls run on: the one-off request of its
//! agent's backend, with the settings the draft kept and what starting the
//! agent takes. Each backend's request runs the call its own way (see the
//! `oneshot` modules of the `*-rpc` crates):
//!
//! - pi continues a copy of the draft's session that keeps its session ID,
//!   with the extension blocking every tool call. omp runs the same way,
//!   resuming the copy on the call's model or else the session's.
//! - Claude Code continues a copy of the draft's conversation as a new
//!   session that isn't saved, with no tools.
//! - Antigravity runs in a new agy session of its own on agy's own setup
//!   with every tool call rejected. It knows the conversation only from the
//!   draft's hand-off summary, which the prompt carries.
//! - opencode answers from the draft's session without adding to it, on the
//!   chat's server when the chat has the draft's agent, else on a server of
//!   its own, in one piece.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use draftmux_agent::generation::{Oneshot, Started};
use draftmux_claude_rpc::DraftSession;
use draftmux_pi_rpc::{Flavor, ThinkingLevel};
use draftmux_storage::{Backend as DraftBackend, Draft, Meta};
use shell_env::ShellEnv;

use super::{Launch, Start};
use crate::opencode::ChatServers;
use crate::resources;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Agent {
    #[default]
    Pi,
    /// oh-my-pi, run as pi is.
    Omp,
    Claude,
    Agy,
    Opencode,
}

impl Agent {
    /// The agent a draft on `backend` runs on.
    pub fn of(backend: &DraftBackend) -> Self {
        match backend {
            DraftBackend::Pi(_) => Agent::Pi,
            DraftBackend::Omp(_) => Agent::Omp,
            DraftBackend::Claude(_) => Agent::Claude,
            DraftBackend::Agy(_) => Agent::Agy,
            DraftBackend::Opencode(_) => Agent::Opencode,
        }
    }

    /// The agent's name in messages.
    pub fn name(self) -> &'static str {
        match self {
            Agent::Pi => "pi",
            Agent::Omp => "omp",
            Agent::Claude => "Claude Code",
            Agent::Agy => "Antigravity",
            Agent::Opencode => "opencode",
        }
    }
}

/// Selection-call settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionConfig {
    /// `None` keeps the model the agent restores from the forked session,
    /// which reuses the session's prompt cache. pi takes `provider/model`,
    /// Claude Code a model such as `haiku`.
    pub model: Option<String>,
    /// pi's, sent with `model` only; pi restores the session's otherwise.
    pub thinking: Option<ThinkingLevel>,
    /// Claude Code's `--effort`, or agy's thought level. Neither restores
    /// the session's, so a call on the draft's model passes the draft's.
    pub effort: Option<String>,
    /// Off runs pi with `--no-context-files`, as the draft's own pi.
    pub context_files: bool,
}

impl Default for SelectionConfig {
    fn default() -> Self {
        Self {
            model: None,
            thinking: None,
            effort: None,
            context_files: true,
        }
    }
}

impl SelectionConfig {
    /// For a draft, from the settings it kept at creation. A Claude draft
    /// without a selection model of its own uses the model and effort chosen
    /// for the draft; a selection model runs at its default effort, which the
    /// draft's may not fit.
    pub fn for_draft(meta: &Meta) -> Self {
        let settings = &meta.settings;
        if let DraftBackend::Agy(agy) = &meta.backend {
            return Self {
                model: agy.model.clone(),
                effort: agy.thought_level.clone(),
                ..Self::default()
            };
        }
        if let DraftBackend::Claude(claude) = &meta.backend {
            return match &claude.selection_model {
                Some(model) => Self {
                    model: Some(model.clone()),
                    ..Self::default()
                },
                None => Self {
                    model: claude.model.clone(),
                    effort: claude.effort.clone(),
                    ..Self::default()
                },
            };
        }
        let model = settings.selection_model.as_ref();
        Self {
            model: model.map(|m| format!("{}/{}", m.provider, m.model_id)),
            thinking: model.and_then(|m| ThinkingLevel::parse(&m.thinking)),
            effort: None,
            context_files: settings.context_files,
        }
    }

    /// The model and thinking a call on `agent` asks for. Without a model
    /// of its own a call continues on the session's; without a thinking
    /// level pi restores the session's and Claude Code uses the model's
    /// default.
    fn describe(&self, agent: Agent) -> String {
        let model = self.model.as_deref().unwrap_or("of the session");
        let thinking = match (&self.effort, self.thinking, agent) {
            (Some(effort), _, _) => format!("effort {effort}"),
            (None, Some(thinking), _) => format!("thinking {}", thinking.as_str()),
            (None, None, Agent::Pi | Agent::Omp) => "thinking of the session".to_owned(),
            (None, None, Agent::Claude | Agent::Opencode) => "default effort".to_owned(),
            (None, None, Agent::Agy) => "default thinking".to_owned(),
        };
        format!("model {model}, {thinking}")
    }
}

/// The call on `draft`'s agent, with the settings the draft kept.
/// `opencode` has the chat's opencode agents, whose server a call takes when
/// the chat holds the draft's. Only gathers what the call takes, so it can run on the UI
/// thread: checking an agent's version and finding opencode wait for the
/// call to start.
pub(crate) fn launch(
    draft: &Draft,
    env: &ShellEnv,
    opencode: &ChatServers,
) -> Result<Launch, String> {
    let meta = &draft.meta;
    let config = SelectionConfig::for_draft(meta);
    let agent = Agent::of(&meta.backend);
    let cwd = meta.cwd.clone();
    let mut described = config.describe(agent);
    let mut summary = None;
    let mut streams = true;
    let oneshot: Box<dyn Oneshot> = match &meta.backend {
        DraftBackend::Pi(pi) => Box::new(draftmux_pi_rpc::oneshot::Oneshot {
            flavor: Flavor::Pi,
            pi: env.command(env.pi().map_err(|err| err.to_string())?),
            cwd: cwd.clone(),
            session_file: pi
                .session_file
                .clone()
                .ok_or("This draft has no pi session yet.")?,
            agent_dir: pi.agent_dir.clone(),
            extension: resources::pi_extension().map_err(|err| format!("{err:#}"))?,
            model: config.model.clone(),
            thinking: config.thinking,
            context_files: config.context_files,
        }),
        DraftBackend::Omp(omp) => Box::new(draftmux_pi_rpc::oneshot::Oneshot {
            flavor: Flavor::Omp {
                profile: omp.profile.clone(),
            },
            pi: env.command(env.omp().map_err(|err| err.to_string())?),
            cwd: cwd.clone(),
            session_file: omp
                .session_file
                .clone()
                .ok_or("This draft has no omp session yet.")?,
            agent_dir: omp.agent_dir.clone(),
            extension: resources::pi_extension().map_err(|err| format!("{err:#}"))?,
            model: config.model.clone(),
            thinking: config.thinking,
            context_files: config.context_files,
        }),
        DraftBackend::Claude(claude) => self::claude(
            env.claude().map_err(|err| err.to_string())?.to_path_buf(),
            env.vars().to_vec(),
            cwd.clone(),
            crate::chat::draft_session(draft, claude),
            config.model.clone(),
            config.effort.clone(),
        ),
        DraftBackend::Agy(_) => {
            let program = crate::chat::find_agy(env)?;
            let vars = env.vars().to_vec();
            summary = meta.summary.clone();
            Box::new(Checked {
                check: Box::new({
                    let (program, vars) = (program.clone(), vars.clone());
                    move || crate::chat::check_agy(&program, &vars)
                }),
                oneshot: draftmux_acp_rpc::agy::Request {
                    program,
                    env: vars,
                    cwd: cwd.clone(),
                    model: config.model.clone(),
                    thought_level: config.effort.clone(),
                },
            })
        }
        DraftBackend::Opencode(session) => {
            use draftmux_opencode_rpc::oneshot::{Oneshot, Server};
            streams = false;
            let model = session
                .selection_model
                .as_ref()
                .map(crate::opencode::model_ref);
            let server = match opencode.agent(&draft.id) {
                Some(agent) => Server::Chat(agent),
                None => own_server(env.vars().to_vec(), cwd.clone()),
            };
            described = format!(
                "with {} {}",
                model.as_ref().map_or_else(
                    || "the session's model".to_owned(),
                    |model| format!("{}/{}", model.provider, model.id),
                ),
                match server {
                    Server::Chat(_) => "on the chat's server",
                    Server::Own(_) => "on a server of its own",
                },
            );
            Box::new(Oneshot {
                server,
                session: session.session_id.clone(),
                model,
            })
        }
    };
    Ok(Launch {
        start: Start { agent, cwd, config },
        oneshot,
        described,
        summary,
        streams,
    })
}

/// Claude Code as `program` continuing `session`, its version checked
/// before it starts.
pub(super) fn claude(
    program: PathBuf,
    env: Vec<(OsString, OsString)>,
    cwd: PathBuf,
    session: DraftSession,
    model: Option<String>,
    effort: Option<String>,
) -> Box<dyn Oneshot> {
    Box::new(Checked {
        check: Box::new({
            let (program, env) = (program.clone(), env.clone());
            move || crate::chat::check_claude(&program, &env)
        }),
        oneshot: draftmux_claude_rpc::Oneshot {
            program,
            cwd,
            env,
            session,
            model,
            effort,
        },
    })
}

/// An opencode server of the request's own, in `cwd` with `env`.
pub(super) fn own_server(
    env: Vec<(OsString, OsString)>,
    cwd: PathBuf,
) -> draftmux_opencode_rpc::oneshot::Server {
    draftmux_opencode_rpc::oneshot::Server::Own(Box::new(move || {
        let program = crate::opencode::program(&env)?;
        Ok(crate::opencode::command_factory(program, env, cwd))
    }))
}

/// A request whose agent's version is checked before it starts.
struct Checked<O> {
    check: Box<dyn FnOnce() -> Result<(), String> + Send>,
    oneshot: O,
}

impl<O: Oneshot + 'static> Oneshot for Checked<O> {
    fn conversation(&self) -> Result<Option<PathBuf>, String> {
        self.oneshot.conversation()
    }

    fn start(self: Box<Self>, temp_parent: &Path) -> Result<Box<dyn Started>, String> {
        (self.check)()?;
        Box::new(self.oneshot).start(temp_parent)
    }
}

#[cfg(test)]
mod tests {
    use draftmux_storage::{ClaudeSession, DraftSettings, Target};

    use super::*;

    fn meta(backend: DraftBackend) -> Meta {
        Meta {
            target: Target::Github,
            syntax: None,
            status: draftmux_storage::Status::Active,
            title: String::new(),
            source: None,
            cwd: "/repo".into(),
            backend,
            note: None,
            summary: None,
            first_draft_pending: false,
            settings: DraftSettings::default(),
            file: None,
            on_send: None,
            sent_at: None,
            kept_at: None,
            blank: false,
            created_at: Default::default(),
            updated_at: Default::default(),
        }
    }

    #[test]
    fn config_for_a_draft_comes_from_its_settings() {
        let mut meta = meta(DraftBackend::pi("/profile"));
        assert_eq!(
            SelectionConfig::for_draft(&meta),
            SelectionConfig::default()
        );
        meta.settings = DraftSettings {
            instructions: None,
            context_files: false,
            selection_model: Some(draftmux_storage::ModelChoice {
                provider: "anthropic".into(),
                model_id: "claude-haiku-5-5".into(),
                thinking: "xhigh".into(),
            }),
        };
        assert_eq!(
            SelectionConfig::for_draft(&meta),
            SelectionConfig {
                model: Some("anthropic/claude-haiku-5-5".into()),
                thinking: Some(ThinkingLevel::Xhigh),
                effort: None,
                context_files: false,
            }
        );
    }

    #[test]
    fn a_claude_draft_s_config_takes_its_own_models() {
        let mut claude = ClaudeSession {
            session_id: "0196f1d2-7c1e-7a40-9b8e-3d1c2b4a5f60".parse().unwrap(),
            transcript: None,
            config_dir: None,
            fork: None,
            model: None,
            effort: None,
            selection_model: None,
        };
        let config = |claude: &ClaudeSession| {
            SelectionConfig::for_draft(&meta(DraftBackend::Claude(claude.clone())))
        };
        assert_eq!(config(&claude), SelectionConfig::default());
        claude.model = Some("opus".into());
        claude.effort = Some("low".into());
        assert_eq!(
            config(&claude),
            SelectionConfig {
                model: Some("opus".into()),
                effort: Some("low".into()),
                ..SelectionConfig::default()
            }
        );
        claude.selection_model = Some("haiku".into());
        assert_eq!(
            config(&claude),
            SelectionConfig {
                model: Some("haiku".into()),
                ..SelectionConfig::default()
            }
        );
    }
}
