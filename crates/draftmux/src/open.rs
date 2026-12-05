//! `draftmux open`: hands a session off to a new draft.
//!
//! Creates the draft directory itself with the draft's session, then asks
//! the app (launching it if needed) to focus the draft. The draft exists even
//! if the app can't be reached.
//!
//! A draft runs on the backend `--backend` names, else the one Draftmux's
//! settings give the source's directory, pi unless set. On pi, its pi
//! session is forked from a pi source or converted from a Claude Code
//! transcript. On omp, its omp session is forked from an omp or pi source
//! or converted from a Claude Code transcript. On Claude Code, a Claude Code
//! transcript is continued as a native Claude Code session, forked from a
//! snapshot of it taken into the draft's session directory. On Antigravity (`agy`), the draft starts a
//! fresh session from the summary the handing-off agent writes. An opencode
//! session (`--opencode-session`) always continues on opencode 2, as an
//! archived fork of the session, or a new session in its directory for a
//! summary hand-off. An Antigravity conversation (`--agy-conversation`) has
//! no file Draftmux reads, so its draft always starts fresh from a summary,
//! in the current directory, on any backend.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use claude_convert::{Agent, ModelSelection};
use draftmux_claude_rpc::Snapshot;
use draftmux_opencode_rpc::CommandFactory;
use draftmux_pi_profiles::OmpProfile;
use draftmux_pi_rpc::{Flavor, ForkSpec, ModelOverride};
use draftmux_settings::{DraftBackend, Settings};
use draftmux_storage::{
    AgySession, Backend, ClaudeFork, ClaudeSession, Draft, LinkedFile, NewDraft, OmpSession,
    OpencodeBoundary, OpencodeFork, OpencodeSession, PiSession, Source, SourceKind, Store, Target,
};

use crate::session::{self, AgentKind};
use crate::{ipc, opencode, resources, source};

/// How long pi or omp gets to start and fork the source session, and
/// opencode each request that reads, forks or creates a session.
pub(crate) const FORK_TIMEOUT: Duration = Duration::from_secs(30);

/// Create a draft from a pi, omp, Claude Code, opencode or Antigravity
/// session, focus it in the app and print its ID.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// pi or omp session file or Claude Code transcript to hand off from.
    /// Without it or another source, the session `draftmux` is called from,
    /// which also picks the backend and profile flags left out.
    session_file: Option<PathBuf>,
    /// The session file to hand off from, as `show --source` takes it; the
    /// same as SESSION_FILE.
    #[arg(long, value_name = "SESSION_FILE", conflicts_with = "session_file")]
    source: Option<PathBuf>,
    /// opencode 2 session to hand off from, by ID (`ses_…`), as opencode's
    /// shell sets `OPENCODE_SESSION_ID`. The draft runs on opencode 2.
    #[arg(
        long,
        value_name = "ID",
        conflicts_with_all = ["session_file", "source", "pi_agent_dir", "omp_profile"]
    )]
    opencode_session: Option<String>,
    /// Google Antigravity conversation to hand off from, by ID, as agy's
    /// shell sets `ANTIGRAVITY_CONVERSATION_ID`. Draftmux doesn't read the
    /// conversation, so this needs `--summary`; the draft works in the
    /// current directory.
    #[arg(
        long,
        value_name = "ID",
        conflicts_with_all = ["session_file", "source", "opencode_session"]
    )]
    agy_conversation: Option<String>,
    /// Agent the draft runs on. `claude` continues a Claude Code transcript
    /// as a native Claude Code session; a pi session can only continue on
    /// pi or omp, and an opencode session on opencode. `omp` continues a pi,
    /// omp or Claude Code session on oh-my-pi; pi can't continue an omp
    /// session's history, only start from its `--summary`. `agy` starts a
    /// fresh Google Antigravity session from the summary and needs
    /// `--summary`. A draft from an Antigravity conversation can run on any
    /// of them. Defaults to the backend Draftmux's settings give the
    /// session's directory, else pi; an omp session stays on omp unless
    /// this flag picks pi, and an Antigravity conversation the settings
    /// don't put on pi or omp goes to Antigravity.
    #[arg(long, value_enum)]
    backend: Option<BackendArg>,
    /// pi profile to pin the draft to (`PI_CODING_AGENT_DIR`). Defaults to the
    /// profile the session file is stored in, else the profile Draftmux's
    /// settings give the session's directory, else ~/.pi/agent. Ignored for
    /// a draft on Claude Code.
    #[arg(long, value_name = "DIR")]
    pi_agent_dir: Option<PathBuf>,
    /// omp profile for a draft on omp: a profile name
    /// (~/.omp/profiles/<NAME>/agent) or a profile's agent folder. Defaults
    /// to the profile an omp session is stored in, else the omp profile
    /// Draftmux's settings give the session's directory, else ~/.omp/agent.
    #[arg(long, value_name = "NAME|DIR")]
    omp_profile: Option<PathBuf>,
    /// Platform the message is for. Defaults to the one Draftmux's settings
    /// give the session's directory, else github.
    #[arg(long, value_parser = target_parser())]
    target: Option<Target>,
    /// Note for the draft from the handing-off agent, such as what to write.
    #[arg(long, conflicts_with = "draft_file")]
    note: Option<String>,
    /// Markdown file whose text the draft starts with, unchanged, instead of
    /// a first draft written by Draftmux's agent. Saving the draft writes it
    /// back to the file.
    #[arg(long, value_name = "PATH")]
    draft_file: Option<PathBuf>,
    /// Read a summary of the session from stdin and start the draft's
    /// session fresh from it instead of from the session's history. The
    /// draft's agent can still read a session file for details the summary
    /// leaves out.
    #[arg(long)]
    summary: bool,
    /// The summary read from stdin for `--summary`.
    #[arg(skip)]
    summary_text: Option<String>,
    /// The directory a draft from an Antigravity conversation works in; the
    /// current directory, agy's shell's, when unset.
    #[arg(skip)]
    here: Option<PathBuf>,
    /// Shell command that takes the draft when the user presses Send (⌘⇧↩)
    /// or Keep as Draft (⌘⇧S) in the app, told which in `DRAFTMUX_ACTION`
    /// (`send` or `draft`). It runs with `sh -c` in the draft's directory and
    /// the login shell's environment, reads the body without frontmatter on
    /// stdin and each frontmatter field in `DRAFTMUX_FIELD_<NAME>`. When it
    /// succeeds the app shows its last line and archives the draft.
    #[arg(long, value_name = "COMMAND")]
    on_send: Option<String>,
    /// Start the draft without a session to hand off from, for a tool that
    /// isn't an agent, such as Letterbox. The draft works in the current
    /// directory, its agent starts empty on `--backend` or the backend
    /// Draftmux's settings give the directory, with `--summary` as its
    /// context. Needs `--draft-file`.
    #[arg(
        long,
        requires = "draft_file",
        conflicts_with_all = [
            "session_file", "source", "opencode_session", "agy_conversation",
            "pi_agent_dir", "omp_profile",
        ]
    )]
    no_session: bool,
}

impl Args {
    /// Whether the arguments name no session to hand off from.
    fn names_no_source(&self) -> bool {
        self.session_file.is_none()
            && self.source.is_none()
            && self.opencode_session.is_none()
            && self.agy_conversation.is_none()
    }

    /// Hands off from `here`, taking its backend and profile where the
    /// flags don't choose them.
    fn fill_from(&mut self, here: crate::here::Here) {
        use crate::here::{Here, Hint};
        let hint = match here {
            Here::File { file, hint } => {
                self.session_file = Some(file);
                hint
            }
            Here::Opencode(id) => {
                self.opencode_session = Some(id);
                return;
            }
            Here::Agy(id) => {
                self.agy_conversation = Some(id);
                return;
            }
        };
        match hint {
            Hint::Omp(profile) if matches!(self.backend, None | Some(BackendArg::Omp)) => {
                self.backend = Some(BackendArg::Omp);
                if self.omp_profile.is_none() && self.pi_agent_dir.is_none() {
                    self.omp_profile = profile.map(PathBuf::from);
                }
            }
            Hint::Pi(dir)
                if matches!(self.backend, None | Some(BackendArg::Pi))
                    && self.omp_profile.is_none() =>
            {
                self.pi_agent_dir.get_or_insert(dir);
            }
            _ => {}
        }
    }
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum BackendArg {
    Pi,
    Omp,
    Claude,
    Agy,
    Opencode,
}

/// Parses `--target`, offering every target's name and accepting its
/// aliases.
fn target_parser() -> impl TypedValueParser<Value = Target> {
    PossibleValuesParser::new(
        Target::ALL
            .iter()
            .map(|target| PossibleValue::new(target.name()).aliases(target.aliases())),
    )
    .map(|name| Target::from_name(&name).expect("the parser accepts only target names"))
}

/// Runs the command and returns the process exit code.
pub fn main(args: Args) -> Result<u8> {
    // pi and omp run with the environment of the agent shell that called
    // `open`, which has the PATH and API keys the source session used.
    #[cfg(unix)]
    let program = |flavor: &Flavor| PathBuf::from(flavor.name());
    // Windows doesn't search PATH for npm's `pi.cmd` by the bare name.
    #[cfg(windows)]
    let env = shell_env::ShellEnv::capture();
    #[cfg(windows)]
    let program = |flavor: &Flavor| {
        let found = match flavor {
            Flavor::Pi => env.pi(),
            Flavor::Omp { .. } => env.omp(),
        };
        found.map_or_else(|_| PathBuf::from(flavor.name()), Path::to_path_buf)
    };
    let pi = |flavor: &Flavor| Command::new(program(flavor));
    let claude = claude_available;
    let opencode = opencode_available;
    let settings = load_settings();
    let mut args = args;
    if args.names_no_source() && !args.no_session {
        args.fill_from(crate::here::current()?);
    }
    if args.summary {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
            .context("reading the summary from stdin")?;
        args.summary_text = Some(text);
    }
    let draft = create(
        &args,
        &Store::open_default()?,
        &Agents {
            pi: &pi,
            claude: &claude,
            agy: &agy_available,
            opencode: &opencode,
        },
        &settings,
    )?;
    // Printed before focusing: the draft exists and `show` can read it even
    // if the app can't be reached.
    println!("{}", draft.id);
    match ipc::send(&ipc::Request::Focus {
        id: draft.id.clone(),
    }) {
        Ok(()) => Ok(0),
        Err(err) => {
            eprintln!(
                "draftmux: created the draft but couldn't focus it in the app: {err:#}\n\
                 draftmux: the draft is in {}; run `draftmux focus {}` to try again\n\
                 draftmux: don't run open again, that creates another draft",
                draft.dir.display(),
                draft.id
            );
            Ok(1)
        }
    }
}

/// Fails, with a message for the user, unless the app can run Claude Code.
/// The app runs it with the login shell's environment, so it is checked
/// with that.
pub(crate) fn claude_available() -> Result<(), String> {
    let env = shell_env::ShellEnv::capture();
    let program = env.claude().map_err(|err| err.to_string())?;
    crate::chat::claude_version(program, env.vars()).map(drop)
}

/// Fails, with a message for the user, unless the app can run Antigravity's
/// `agy`. The app runs it with the login shell's environment, so it is
/// checked with that.
pub(crate) fn agy_available() -> Result<(), String> {
    let env = shell_env::ShellEnv::capture();
    crate::chat::agy_program(&env).map(drop)
}

/// The opencode 2 the app runs, with the login shell's environment it runs
/// it with, or a message for the user.
pub(crate) fn opencode_available() -> Result<Opencode, String> {
    Opencode::find(&shell_env::ShellEnv::capture())
}

/// An opencode 2 executable and the environment to run it with.
pub(crate) struct Opencode {
    pub program: PathBuf,
    pub vars: Vec<(OsString, OsString)>,
}

impl Opencode {
    /// The opencode 2 found with `env`, run with its variables, or a message
    /// for the user. Blocks while it runs candidates' `--version`.
    pub(crate) fn find(env: &shell_env::ShellEnv) -> Result<Self, String> {
        Ok(Opencode {
            program: opencode::program(env.vars())?,
            vars: env.vars().to_vec(),
        })
    }

    /// Commands for its server, run in `cwd`.
    pub(crate) fn command(&self, cwd: &Path) -> CommandFactory {
        opencode::command_factory(self.program.clone(), self.vars.clone(), cwd.to_owned())
    }
}

/// What starting each agent takes: `pi` builds the base pi or omp command; `claude`
/// and `agy` fail, with a message for the user, unless the app can run
/// Claude Code or Antigravity; `opencode` finds the opencode 2 the app runs.
struct Agents<'a> {
    pi: &'a dyn Fn(&Flavor) -> Command,
    claude: &'a dyn Fn() -> Result<(), String>,
    agy: &'a dyn Fn() -> Result<(), String>,
    opencode: &'a dyn Fn() -> Result<Opencode, String>,
}

/// Draftmux's settings, or the defaults with a warning when they can't be
/// read: a settings problem never blocks creating a draft.
pub(crate) fn load_settings() -> Settings {
    draftmux_storage::prepare_config_dir()
        .and_then(|dir| Settings::load(&dir))
        .unwrap_or_else(|err| {
            eprintln!("draftmux: ignoring Draftmux's settings: {err:#}");
            Settings::default()
        })
}

/// Whether `file` is Markdown that its git repository doesn't ignore, such
/// as README.md, rather than a scratch file holding a message.
pub(crate) fn is_repository_markdown(file: &Path) -> bool {
    let markdown = file
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["md", "markdown", "mdx"]
                .iter()
                .any(|md| ext.eq_ignore_ascii_case(md))
        });
    let Ok(file) = std::path::absolute(file) else {
        return false;
    };
    let Some(dir) = file.parent().filter(|_| markdown) else {
        return false;
    };
    // `check-ignore` exits 1 for a file it doesn't ignore, 0 for an ignored
    // one and 128 outside a repository.
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["check-ignore", "-q", "--"])
        .arg(&file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.code() == Some(1))
}

/// What a handed-off draft's session starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// pi, forking the pi source session.
    PiFork,
    /// pi, converting the Claude Code transcript.
    PiConvert,
    /// pi, fresh from the summary.
    PiFresh,
    /// omp, forking the pi or omp source session.
    OmpFork,
    /// omp, converting the Claude Code transcript.
    OmpConvert,
    /// omp, fresh from the summary.
    OmpFresh,
    /// Claude Code, forking a snapshot of the Claude Code transcript.
    ClaudeFork,
    /// Claude Code, fresh from the summary.
    ClaudeFresh,
    /// Antigravity, fresh from the summary.
    AgyFresh,
    /// opencode, forking the opencode source session.
    OpencodeFork,
    /// opencode, fresh from the summary in a new session.
    OpencodeFresh,
}

impl Plan {
    /// The agent the draft runs on.
    fn agent(self) -> AgentKind {
        match self {
            Plan::PiFork | Plan::PiConvert | Plan::PiFresh => AgentKind::Pi,
            Plan::OmpFork | Plan::OmpConvert | Plan::OmpFresh => AgentKind::Omp,
            Plan::ClaudeFork | Plan::ClaudeFresh => AgentKind::Claude,
            Plan::AgyFresh => AgentKind::Agy,
            Plan::OpencodeFork | Plan::OpencodeFresh => AgentKind::Opencode,
        }
    }
}

/// Why a session can't be handed off as asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// An opencode session on another backend.
    OnlyOpencode(BackendArg),
    /// A session file on opencode.
    NotOpencode,
    /// A pi session on Claude Code.
    NotClaude,
    /// An omp session on Claude Code.
    OmpNotClaude,
    /// An omp session continued on pi, which can't open it.
    OmpNotPi,
    /// A session file on Antigravity without a summary.
    AgyNeedsSummary,
    /// An Antigravity conversation without a summary.
    ConversationNeedsSummary,
}

impl Refusal {
    /// The message for the user about the source named `source`.
    fn message(self, source: &str) -> String {
        match self {
            Refusal::OnlyOpencode(backend) => {
                let name =
                    clap::ValueEnum::to_possible_value(&backend).expect("every backend has a name");
                let name = name.get_name();
                format!(
                    "{source} is an opencode session, and only opencode can continue it; leave \
                     out --backend {name}"
                )
            }
            Refusal::NotOpencode => format!(
                "{source} isn't an opencode session, and opencode can only continue its own; \
                 pass --opencode-session with an opencode session's ID"
            ),
            Refusal::NotClaude => format!(
                "{source} is a pi session, and Claude Code can only continue its own sessions; \
                 leave out --backend claude to continue it on pi"
            ),
            Refusal::OmpNotClaude => format!(
                "{source} is an omp session, and Claude Code can only continue its own sessions; \
                 leave out --backend claude to continue it on omp"
            ),
            Refusal::OmpNotPi => format!(
                "{source} is an omp session, which pi can't open; leave out --backend pi to \
                 continue it on omp, or start the draft on pi from a --summary"
            ),
            Refusal::AgyNeedsSummary => "Antigravity drafts start fresh from a summary of the \
                                         session; pass --summary with the summary on stdin"
                .to_owned(),
            Refusal::ConversationNeedsSummary => "Draftmux doesn't read Antigravity \
                                                  conversations, so a draft from one starts \
                                                  from a summary; pass --summary with the \
                                                  summary on stdin"
                .to_owned(),
        }
    }
}

/// Plans the session of a draft handed off from a `source` session, with a
/// summary when `summary`: on `backend` when `--backend` names one, else on
/// `configured`, the backend the settings give the source's directory.
///
/// A session file continues on its own agent, or on pi, which converts a
/// Claude Code transcript, or on omp, which also forks a pi session; pi
/// can't open an omp session, so the settings' pi, also the default, leaves
/// an omp source on omp. Antigravity starts fresh and needs a summary. An
/// opencode session only continues on opencode. An Antigravity conversation
/// has no file to continue, so it needs a summary and starts fresh on any
/// backend, Antigravity unless the settings choose pi. `configured` is None
/// only where the plan doesn't depend on it, for a source planned before its
/// directory is known: an opencode session, or an Antigravity conversation
/// without a summary.
fn plan(
    source: SourceKind,
    backend: Option<BackendArg>,
    configured: Option<DraftBackend>,
    summary: bool,
) -> Result<Plan, Refusal> {
    let backend = match (source, backend) {
        (SourceKind::Opencode, None | Some(BackendArg::Opencode)) => BackendArg::Opencode,
        (SourceKind::Opencode, Some(backend)) => return Err(Refusal::OnlyOpencode(backend)),
        (SourceKind::Agy, _) if !summary => return Err(Refusal::ConversationNeedsSummary),
        (SourceKind::Pi | SourceKind::Omp | SourceKind::Claude, Some(BackendArg::Opencode)) => {
            return Err(Refusal::NotOpencode);
        }
        (SourceKind::Pi, Some(BackendArg::Claude)) => return Err(Refusal::NotClaude),
        (SourceKind::Omp, Some(BackendArg::Claude)) => return Err(Refusal::OmpNotClaude),
        (SourceKind::Omp, Some(BackendArg::Pi)) if !summary => return Err(Refusal::OmpNotPi),
        (_, Some(backend)) => backend,
        (_, None) => match configured.expect("the settings are resolved without --backend") {
            DraftBackend::Omp => BackendArg::Omp,
            DraftBackend::Pi | DraftBackend::SameAsSource if source == SourceKind::Omp => {
                BackendArg::Omp
            }
            DraftBackend::Pi => BackendArg::Pi,
            DraftBackend::Agy => BackendArg::Agy,
            DraftBackend::SameAsSource => match source {
                SourceKind::Pi => BackendArg::Pi,
                SourceKind::Omp => BackendArg::Omp,
                SourceKind::Claude => BackendArg::Claude,
                SourceKind::Agy => BackendArg::Agy,
                SourceKind::Opencode => BackendArg::Opencode,
            },
        },
    };
    match (backend, summary, source) {
        (BackendArg::Omp, true, _) => Ok(Plan::OmpFresh),
        (BackendArg::Omp, false, SourceKind::Claude) => Ok(Plan::OmpConvert),
        (BackendArg::Omp, false, _) => Ok(Plan::OmpFork),
        (BackendArg::Pi, true, _) => Ok(Plan::PiFresh),
        (BackendArg::Pi, false, SourceKind::Pi) => Ok(Plan::PiFork),
        (BackendArg::Pi, false, _) => Ok(Plan::PiConvert),
        (BackendArg::Claude, true, _) => Ok(Plan::ClaudeFresh),
        (BackendArg::Claude, false, _) => Ok(Plan::ClaudeFork),
        (BackendArg::Agy, true, _) => Ok(Plan::AgyFresh),
        (BackendArg::Agy, false, _) => Err(Refusal::AgyNeedsSummary),
        (BackendArg::Opencode, true, _) => Ok(Plan::OpencodeFresh),
        (BackendArg::Opencode, false, _) => Ok(Plan::OpencodeFork),
    }
}

/// The session a draft is handed off from, once found.
struct Handoff {
    /// What the draft records as its source.
    source: Source,
    /// Names the source in messages.
    label: String,
    /// The directory the source session works in, and the draft too.
    cwd: PathBuf,
    /// For an opencode session, the opencode 2 that read it and the model
    /// it ran on.
    opencode: Option<(Opencode, Option<draftmux_opencode_rpc::ModelRef>)>,
}

impl Handoff {
    /// The pi or omp session file or Claude Code transcript handed off.
    fn file(&self) -> Option<&Path> {
        matches!(
            self.source.kind,
            SourceKind::Pi | SourceKind::Omp | SourceKind::Claude
        )
        .then_some(self.source.path.as_path())
    }

    /// Fails unless the draft's directory still exists. The message names
    /// the source, except for a draft from an Antigravity conversation on
    /// anything but Claude Code, which names only the directory.
    fn check_cwd(&self, plan: Plan) -> Result<()> {
        if self.cwd.is_dir() {
            return Ok(());
        }
        if self.source.kind == SourceKind::Agy && plan != Plan::ClaudeFresh {
            bail!("{} no longer exists", self.cwd.display());
        }
        bail!(
            "{} was started in {}, which no longer exists",
            self.label,
            self.cwd.display()
        );
    }
}

/// Creates a draft from `--draft-file` with no source session
/// (`--no-session`): it works in the current directory, and its agent starts
/// empty on `--backend`, else on the backend the settings give the directory,
/// with the summary as its context.
#[allow(clippy::too_many_arguments)]
fn create_unsourced(
    args: &Args,
    store: &Store,
    agents: &Agents,
    settings: &Settings,
    home: &Path,
    text: String,
    file: LinkedFile,
    summary: Option<String>,
) -> Result<Draft> {
    let cwd = std::env::current_dir().context("reading the current directory")?;
    let resolved = settings.resolve(&cwd, home);
    let caller = std::env::var_os("CLAUDE_CONFIG_DIR");
    let caller = caller.as_deref().map(Path::new);
    let kind = match args.backend {
        Some(BackendArg::Pi) => AgentKind::Pi,
        Some(BackendArg::Omp) => AgentKind::Omp,
        Some(BackendArg::Claude) => {
            (agents.claude)().map_err(|err| anyhow!("can't start a Claude Code session: {err}"))?;
            AgentKind::Claude
        }
        Some(BackendArg::Agy) => {
            (agents.agy)().map_err(|err| anyhow!("can't start Antigravity: {err}"))?;
            AgentKind::Agy
        }
        Some(BackendArg::Opencode) => AgentKind::Opencode,
        None => crate::edit::agent_kind(
            &resolved,
            &crate::edit::Env {
                home,
                claude: agents.claude,
                agy: agents.agy,
                claude_config_dir: caller,
            },
        ),
    };
    let opencode = match kind {
        AgentKind::Opencode => Some((agents.opencode)().map_err(|err| anyhow!("{err}"))?),
        _ => None,
    };
    let target = match args.target {
        Some(target) => target,
        None if is_repository_markdown(&file.path) => Target::GithubFile,
        None => resolved.target.value,
    };
    let new = NewDraft {
        target,
        title: String::new(),
        source: None,
        cwd: cwd.clone(),
        note: None,
        summary,
        settings: session::draft_settings(&resolved, kind),
        text,
        file: Some(file),
        on_send: args.on_send.clone(),
    };
    store.create_with_session(new, |dir| {
        session::empty(
            kind,
            &cwd,
            &dir.session_dir(),
            &resolved,
            home,
            caller,
            opencode.as_ref(),
        )
    })
}

/// `settings` are resolved for the source session's directory and kept in
/// the draft. Unless they set a drafting model, a pi or omp source continues
/// on its own model, a Claude Code source converted to pi or omp on the
/// profile's default and one on Claude Code on its own model. An opencode
/// session continues on its own model.
fn create(args: &Args, store: &Store, agents: &Agents, settings: &Settings) -> Result<Draft> {
    let summary = match &args.summary_text {
        Some(text) if text.trim().is_empty() => {
            bail!("--summary read no summary from stdin; pass it with a heredoc")
        }
        Some(text) => Some(text.trim().to_owned()),
        None => None,
    };
    if args
        .on_send
        .as_deref()
        .is_some_and(|command| command.trim().is_empty())
    {
        bail!("--on-send needs a command");
    }
    // Read before the draft exists, so a missing file creates nothing.
    let (text, file) = match &args.draft_file {
        Some(file) => {
            let text = std::fs::read_to_string(file)
                .with_context(|| format!("reading {}", file.display()))?;
            let path = std::path::absolute(file)
                .with_context(|| format!("resolving {}", file.display()))?;
            let linked = LinkedFile::new(path, text.as_bytes());
            (text, Some(linked))
        }
        None => (String::new(), None),
    };
    let home = std::env::home_dir().context("no home directory")?;
    if args.no_session {
        let file = file.expect("clap requires --draft-file with --no-session");
        return create_unsourced(args, store, agents, settings, &home, text, file, summary);
    }
    let (handoff, resolved, plan) = find(args, agents, settings, &home, summary.is_some())?;
    let on_omp = plan.agent() == AgentKind::Omp;
    if args.omp_profile.is_some() && !on_omp {
        bail!("--omp-profile is for a draft on omp; add --backend omp");
    }
    if args.pi_agent_dir.is_some() && on_omp {
        bail!("--pi-agent-dir is for a draft on pi; pass --omp-profile to choose the omp profile");
    }
    let new = || NewDraft {
        target: match (args.target, &args.draft_file) {
            (Some(target), _) => target,
            (None, Some(file)) if is_repository_markdown(file) => {
                eprintln!(
                    "draftmux: previewing {} as a file in its repository",
                    file.display()
                );
                Target::GithubFile
            }
            (None, _) => resolved.target.value,
        },
        title: String::new(),
        source: Some(handoff.source.clone()),
        cwd: handoff.cwd.clone(),
        note: args.note.clone(),
        summary: summary.clone(),
        settings: session::draft_settings(&resolved, plan.agent()),
        text,
        file,
        on_send: args.on_send.clone(),
    };
    let label = &handoff.label;
    let cwd = &handoff.cwd;
    match plan {
        Plan::PiFork | Plan::PiConvert | Plan::PiFresh => {
            let agent_dir = source::resolve_profile(
                args.pi_agent_dir.as_deref(),
                &handoff.source.path,
                handoff.source.kind,
                resolved.profile.value.as_deref(),
                &home,
            )?;
            let model = resolved.model_override();
            let new = new();
            if plan == Plan::PiConvert {
                // Converted before the draft exists, so a transcript that
                // can't be converted creates nothing.
                let model = pi_conversion_model(model, &agent_dir);
                let session = convert_claude(&handoff.source.path, cwd, &model, Agent::Pi)?;
                return store.create_with_session(new, |dir| {
                    let file = session.write_into(&dir.session_dir())?;
                    Ok(Backend::Pi(PiSession {
                        agent_dir,
                        session_file: Some(file),
                    }))
                });
            }
            handoff.check_cwd(plan)?;
            if plan == Plan::PiFresh {
                return store.create_with_session(new, |dir| {
                    session::pi_empty(cwd, &dir.session_dir(), agent_dir, model)
                });
            }
            let extension = resources::pi_extension()?;
            let source = &handoff.source.path;
            store.create_with_session(new, |dir| {
                let spec = ForkSpec {
                    flavor: Flavor::Pi,
                    source: source.clone(),
                    session_dir: dir.session_dir(),
                    extension,
                    cwd: cwd.clone(),
                    agent_dir: agent_dir.clone(),
                    draft_path: dir.draft_path(),
                    model,
                    timeout: FORK_TIMEOUT,
                };
                let forked = draftmux_pi_rpc::fork((agents.pi)(&Flavor::Pi), &spec)
                    .map_err(|err| anyhow!("forking {}: {err}", source.display()))?;
                if let Some(warning) = forked.warning {
                    eprintln!("draftmux: {warning}");
                }
                Ok(Backend::Pi(PiSession {
                    agent_dir,
                    session_file: Some(forked.session_file),
                }))
            })
        }
        Plan::OmpFork | Plan::OmpConvert | Plan::OmpFresh => {
            let profile = source::resolve_omp_profile(
                args.omp_profile.as_deref(),
                (handoff.source.kind == SourceKind::Omp).then_some(handoff.source.path.as_path()),
                resolved.omp_profile.value.as_deref(),
                &home,
            )?;
            create_omp(store, new(), &handoff, plan, &profile, &resolved, agents.pi)
        }
        Plan::ClaudeFork | Plan::ClaudeFresh => {
            let caller = std::env::var_os("CLAUDE_CONFIG_DIR");
            let caller = caller.as_deref().map(Path::new);
            let config_dir = session::claude_config_dir(handoff.file(), &home, caller);
            let session = session::claude(&resolved, config_dir);
            let new = new();
            handoff.check_cwd(plan)?;
            if plan == Plan::ClaudeFresh {
                (agents.claude)().map_err(|err| {
                    anyhow!(
                        "can't start a Claude Code session for {label}: {err}\n\
                         draftmux: add --backend pi to start it on pi instead"
                    )
                })?;
                return store.create(new, Backend::Claude(session));
            }
            // A draft's backend never changes, so an unusable Claude Code
            // creates nothing rather than falling back to pi.
            (agents.claude)().map_err(|err| {
                anyhow!(
                    "can't continue {label} on Claude Code: {err}\n\
                     draftmux: add --backend pi to continue it on pi instead"
                )
            })?;
            store.create_with_session(new, |dir| {
                let fork = fork_claude(&handoff.source.path, &dir.session_dir(), cwd)?;
                Ok(Backend::Claude(ClaudeSession {
                    fork: Some(fork),
                    ..session
                }))
            })
        }
        Plan::AgyFresh => {
            let new = new();
            handoff.check_cwd(plan)?;
            (agents.agy)().map_err(|err| {
                anyhow!(
                    "can't start an Antigravity session for {label}: {err}\n\
                     draftmux: add --backend pi to start it on pi instead"
                )
            })?;
            store.create(new, Backend::Agy(AgySession::default()))
        }
        Plan::OpencodeFork | Plan::OpencodeFresh => {
            let checked;
            let (opencode, fallback) = match &handoff.opencode {
                Some((opencode, model)) => (opencode, model.clone()),
                None => {
                    checked = (agents.opencode)().map_err(|err| {
                        anyhow!("can't start an opencode session for {label}: {err}")
                    })?;
                    (&checked, None)
                }
            };
            let drafting = resolved.opencode_drafting_model.value.model().cloned();
            let selection_model = resolved.opencode_selection_model.value.model().cloned();
            let new = new();
            // An opencode session's directory is checked when it is read.
            if handoff.opencode.is_none() {
                handoff.check_cwd(plan)?;
            }
            store.create_with_session(new, |_| {
                if plan == Plan::OpencodeFresh {
                    return crate::session::opencode(
                        opencode,
                        cwd,
                        drafting,
                        fallback,
                        selection_model,
                    )
                    .map_err(|err| anyhow!("starting an opencode session for {label}: {err}"));
                }
                let id = (handoff.source.session_id.as_deref())
                    .expect("an opencode source names its session");
                fork_opencode(opencode, cwd, id, drafting, selection_model)
            })
        }
    }
}

/// Finds the session `args` hands off, with a summary when `summary`, and
/// the settings for its directory, and plans the draft's session.
fn find(
    args: &Args,
    agents: &Agents,
    settings: &Settings,
    home: &Path,
    summary: bool,
) -> Result<(Handoff, draftmux_settings::Resolved, Plan)> {
    if let Some(id) = args.agy_conversation.as_deref() {
        // Draftmux doesn't read the conversation, so its draft works in the
        // current directory, once it has the summary it starts from.
        let cwd = match &args.here {
            _ if !summary => None,
            Some(dir) => Some(dir.clone()),
            None => Some(std::env::current_dir().context("reading the current directory")?),
        };
        let resolved = cwd.as_ref().map(|cwd| settings.resolve(cwd, home));
        let configured = resolved.as_ref().map(|resolved| resolved.backend.value);
        let plan = plan(SourceKind::Agy, args.backend, configured, summary)
            .map_err(|refusal| anyhow!(refusal.message(id)))?;
        if !draftmux_storage::is_agy_conversation_id(id) {
            bail!("{id:?} is not an Antigravity conversation ID");
        }
        let (Some(cwd), Some(resolved)) = (cwd, resolved) else {
            unreachable!("an Antigravity conversation is only planned with a summary");
        };
        let handoff = Handoff {
            source: Source::agy(id),
            label: format!("Antigravity conversation {id}"),
            cwd,
            opencode: None,
        };
        return Ok((handoff, resolved, plan));
    }
    if let Some(id) = args.opencode_session.as_deref() {
        let plan = plan(SourceKind::Opencode, args.backend, None, summary)
            .map_err(|refusal| anyhow!(refusal.message(id)))?;
        if !draftmux_storage::is_opencode_session_id(id) {
            bail!("{id:?} is not an opencode session ID, which looks like ses_…");
        }
        let opencode = (agents.opencode)()
            .map_err(|err| anyhow!("can't continue opencode session {id}: {err}"))?;
        let here = std::env::current_dir().context("reading the current directory")?;
        let info = draftmux_opencode_rpc::session_info(&opencode.command(&here), id, FORK_TIMEOUT)
            .map_err(|err| anyhow!("reading opencode session {id}: {err}"))?;
        let cwd = info.directory;
        if !cwd.is_dir() {
            bail!(
                "opencode session {id} was started in {}, which no longer exists",
                cwd.display()
            );
        }
        let resolved = settings.resolve(&cwd, home);
        let handoff = Handoff {
            source: Source::opencode(id),
            label: id.to_owned(),
            cwd,
            opencode: Some((opencode, info.model)),
        };
        return Ok((handoff, resolved, plan));
    }
    let session_file = args
        .session_file
        .as_ref()
        .or(args.source.as_ref())
        .expect("clap requires a session file, --opencode-session or --agy-conversation");
    // `show --source` matches this path exactly and normalizes its argument
    // the same way.
    let path = std::path::absolute(session_file)
        .with_context(|| format!("resolving {}", session_file.display()))?;
    let info = source::inspect(&path, home)?;
    let resolved = settings.resolve(&info.cwd, home);
    let label = path.display().to_string();
    let plan = plan(
        info.kind,
        args.backend,
        Some(resolved.backend.value),
        summary,
    )
    .map_err(|refusal| anyhow!(refusal.message(&label)))?;
    let handoff = Handoff {
        source: Source::file(info.kind, path),
        label,
        cwd: info.cwd,
        opencode: None,
    };
    Ok((handoff, resolved, plan))
}

/// Creates the omp draft `new` in `profile` as `plan` says: its session
/// started fresh for a summary, converted from a Claude Code source or
/// forked by omp from a pi or omp one. `pi` builds the omp command.
fn create_omp(
    store: &Store,
    new: NewDraft,
    handoff: &Handoff,
    plan: Plan,
    profile: &OmpProfile,
    resolved: &draftmux_settings::Resolved,
    pi: &dyn Fn(&Flavor) -> Command,
) -> Result<Draft> {
    let model = resolved.omp_model_override();
    let flavor = Flavor::Omp {
        profile: profile.name.clone(),
    };
    let cwd = &handoff.cwd;
    let session = |session_file| {
        Backend::Omp(OmpSession {
            agent_dir: profile.dir.clone(),
            profile: profile.name.clone(),
            session_file: Some(session_file),
        })
    };
    // omp reads the profile's default model in the directory.
    handoff.check_cwd(plan)?;
    if plan == Plan::OmpFresh {
        return store.create_with_session(new, |dir| {
            session::omp_empty(cwd, &dir.session_dir(), profile.clone(), model)
        });
    }
    let source = &handoff.source.path;
    if plan == Plan::OmpConvert {
        // Converted before the draft exists, so a transcript that can't be
        // converted creates nothing.
        let model = omp_conversion_model(model, pi(&flavor), profile, cwd)?;
        let converted = convert_claude(source, cwd, &model, Agent::Omp)?;
        return store.create_with_session(new, |dir| {
            Ok(session(converted.write_into(&dir.session_dir())?))
        });
    }
    let extension = resources::pi_extension()?;
    store.create_with_session(new, |dir| {
        let spec = ForkSpec {
            flavor: flavor.clone(),
            source: source.clone(),
            session_dir: dir.session_dir(),
            extension,
            cwd: cwd.clone(),
            agent_dir: profile.dir.clone(),
            draft_path: dir.draft_path(),
            model,
            timeout: FORK_TIMEOUT,
        };
        let forked = draftmux_pi_rpc::fork(pi(&flavor), &spec)
            .map_err(|err| anyhow!("forking {}: {err}", source.display()))?;
        if let Some(warning) = forked.warning {
            eprintln!("draftmux: {warning}");
        }
        Ok(session(forked.session_file))
    })
}

/// The model a Claude Code transcript converted for omp continues on:
/// `model`, else the default model of the omp `profile` in `cwd`, read by
/// running `omp`. omp can't resume the converted conversation without one.
fn omp_conversion_model(
    model: Option<ModelOverride>,
    omp: Command,
    profile: &OmpProfile,
    cwd: &Path,
) -> Result<ModelSelection> {
    if let Some(model) = model {
        return Ok(session::model_selection(model));
    }
    let defaults = draftmux_pi_profiles::Defaults::read_omp(omp, profile, cwd)
        .context("reading the omp profile's default model")?;
    if defaults.model.is_none() {
        bail!(
            "the omp profile in {} has no default model to continue the conversation on; \
             set one in omp or a drafting model for omp in Draftmux's settings",
            profile.dir.display()
        );
    }
    Ok(ModelSelection {
        model: defaults.model,
        thinking_level: defaults.thinking_level,
    })
}

/// An archived fork of the opencode session `id`, which opencode's session
/// lists leave out, in `cwd`, on the `drafting` model, else the source's. A
/// fork that can't switch to the drafting model continues on the source's
/// with a warning.
fn fork_opencode(
    opencode: &Opencode,
    cwd: &Path,
    id: &str,
    drafting: Option<draftmux_storage::OpencodeModel>,
    selection_model: Option<draftmux_storage::OpencodeModel>,
) -> Result<Backend> {
    let command = opencode.command(cwd);
    let forked = draftmux_opencode_rpc::fork(&command, id, None, true, FORK_TIMEOUT)
        .map_err(|err| anyhow!("forking opencode session {id}: {err}"))?;
    let model = drafting.filter(|model| {
        let switched = draftmux_opencode_rpc::switch_model(
            &command,
            &forked.session,
            &crate::opencode::model_ref(model),
            FORK_TIMEOUT,
        );
        if let Err(err) = &switched {
            eprintln!(
                "draftmux: couldn't switch the draft to {}/{}, so it continues on the \
                 source session's model: {err}",
                model.provider, model.id
            );
        }
        switched.is_ok()
    });
    Ok(Backend::Opencode(OpencodeSession {
        session_id: forked.session,
        fork: Some(OpencodeFork {
            source_session_id: id.to_owned(),
            boundary: forked.boundary.map(|boundary| OpencodeBoundary {
                message: boundary.message,
                before: boundary.before,
            }),
        }),
        model,
        selection_model,
    }))
}

/// Takes a snapshot of `source`, the Claude Code transcript started in
/// `cwd`, into `session_dir`, for a session forked from it.
fn fork_claude(source: &Path, session_dir: &Path, cwd: &Path) -> Result<ClaudeFork> {
    let snapshot = Snapshot::take(source, session_dir)
        .map_err(|err| anyhow!("copying {}: {err}", source.display()))?;
    // Inspected separately, so the source may have moved on in between.
    if snapshot.cwd != cwd {
        bail!(
            "{} changed its working directory while being copied; try again",
            source.display()
        );
    }
    let uuid = |value: &str| {
        uuid::Uuid::parse_str(value)
            .with_context(|| format!("{} has an invalid id {value:?}", source.display()))
    };
    Ok(ClaudeFork {
        source_session_id: uuid(&snapshot.session_id)?,
        boundary: uuid(&snapshot.boundary)?,
    })
}

/// The model a Claude Code transcript converted for pi continues on:
/// `model`, else the pi profile's default. A `settings.json` that doesn't
/// parse is reported and skipped, as pi does, leaving the model to pi.
fn pi_conversion_model(model: Option<ModelOverride>, pi_agent_dir: &Path) -> ModelSelection {
    match model {
        Some(model) => session::model_selection(model),
        None => ModelSelection::profile_default(pi_agent_dir).unwrap_or_else(|err| {
            eprintln!("draftmux: ignoring the profile's default model: {err:#}");
            ModelSelection::default()
        }),
    }
}

/// Converts `transcript` into a session for `agent` continuing on `model`.
fn convert_claude(
    transcript: &Path,
    cwd: &Path,
    model: &ModelSelection,
    agent: Agent,
) -> Result<claude_convert::Session> {
    let file = std::fs::File::open(transcript)
        .with_context(|| format!("opening {}", transcript.display()))?;
    claude_convert::convert(std::io::BufReader::new(file), cwd, model, agent)
        .with_context(|| format!("converting {}", transcript.display()))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::Instant;

    use draftmux_pi_rpc::{Agent, LaunchSpec, State, ThinkingLevel};
    use draftmux_settings::{DraftingModel, Rule, SelectionModel};
    use draftmux_storage::{DraftSettings, ModelChoice, OpencodeModel};
    use futures::executor::block_on;

    use clap::Parser;
    use serde_json::{Value, json};

    use super::*;
    use crate::session::claude_config_dir;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    fn here(file: &str, hint: crate::here::Hint) -> crate::here::Here {
        crate::here::Here::File {
            file: file.into(),
            hint,
        }
    }

    #[test]
    fn detected_session_fills_left_out_flags() {
        use crate::here::Hint;
        let mut args = parse(&[]);
        args.fill_from(here("/s.jsonl", Hint::Omp(Some("work".into()))));
        assert_eq!(args.session_file.as_deref(), Some(Path::new("/s.jsonl")));
        assert_eq!(args.backend, Some(BackendArg::Omp));
        assert_eq!(args.omp_profile.as_deref(), Some(Path::new("work")));

        let mut args = parse(&["--omp-profile", "mine"]);
        args.fill_from(here("/s.jsonl", Hint::Omp(Some("work".into()))));
        assert_eq!(args.omp_profile.as_deref(), Some(Path::new("mine")));

        let mut args = parse(&["--backend", "pi"]);
        args.fill_from(here("/s.jsonl", Hint::Omp(Some("work".into()))));
        assert_eq!(args.backend, Some(BackendArg::Pi));
        assert_eq!(args.omp_profile, None);

        let mut args = parse(&[]);
        args.fill_from(here("/s.jsonl", Hint::Pi("/p".into())));
        assert_eq!(args.backend, None);
        assert_eq!(args.pi_agent_dir.as_deref(), Some(Path::new("/p")));

        let mut args = parse(&["--pi-agent-dir", "/mine"]);
        args.fill_from(here("/s.jsonl", Hint::Pi("/p".into())));
        assert_eq!(args.pi_agent_dir.as_deref(), Some(Path::new("/mine")));

        let mut args = parse(&["--backend", "claude"]);
        args.fill_from(here("/s.jsonl", Hint::Pi("/p".into())));
        assert_eq!(args.pi_agent_dir, None);

        let mut args = parse(&[]);
        args.fill_from(crate::here::Here::Opencode("ses_a".into()));
        assert_eq!(args.opencode_session.as_deref(), Some("ses_a"));
        assert_eq!(args.session_file, None);
        let mut args = parse(&["--summary"]);
        args.fill_from(crate::here::Here::Agy("conv-1".into()));
        assert_eq!(args.agy_conversation.as_deref(), Some("conv-1"));
    }

    #[test]
    fn session_file_is_optional() {
        assert_eq!(parse(&["--note", "x"]).session_file, None);
        assert_eq!(
            parse(&["/s.jsonl"]).session_file.as_deref(),
            Some(Path::new("/s.jsonl"))
        );
    }

    fn parse(argv: &[&str]) -> Args {
        Cli::try_parse_from(std::iter::once("open").chain(argv.iter().copied()))
            .unwrap()
            .args
    }

    /// A stand-in for `pi --mode rpc --fork`: records its arguments, creates
    /// a session file in `--session-dir` and answers `get_state` with it.
    #[cfg(unix)]
    const FAKE_PI: &str = r#"
printf '%s\n' "$@" > "$FAKE_PI_ARGS"
while [ $# -gt 0 ]; do [ "$1" = --session-dir ] && dir=$2; shift; done
file="$dir/fork.jsonl"
: > "$file"
read -r line
id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"thinkingLevel":"off","isStreaming":false,"isCompacting":false,"sessionFile":"%s","sessionId":"s","messageCount":0,"pendingMessageCount":0}}\n' "$id" "$file"
cat > /dev/null
"#;

    #[cfg(unix)]
    fn fake_pi(args_file: &Path) -> impl Fn(&Flavor) -> Command + use<> {
        let args_file = args_file.to_owned();
        move |_: &Flavor| {
            let mut command = Command::new("sh");
            command
                .args(["-c", FAKE_PI, "fake-pi"])
                .env("FAKE_PI_ARGS", &args_file);
            command
        }
    }

    /// `super::create` with no opencode, for sources other agents continue.
    fn create(
        args: &Args,
        store: &Store,
        pi: &dyn Fn(&Flavor) -> Command,
        claude: &dyn Fn() -> Result<(), String>,
        agy: &dyn Fn() -> Result<(), String>,
        settings: &Settings,
    ) -> Result<Draft> {
        let agents = Agents {
            pi,
            claude,
            agy,
            opencode: &|| panic!("opencode isn't needed"),
        };
        super::create(args, store, &agents, settings)
    }

    /// `super::create` on `opencode`, for an opencode session.
    fn create_on(
        args: &Args,
        store: &Store,
        opencode: &dyn Fn() -> Result<Opencode, String>,
    ) -> Result<Draft> {
        create_on_with(args, store, opencode, &Settings::default())
    }

    fn create_on_with(
        args: &Args,
        store: &Store,
        opencode: &dyn Fn() -> Result<Opencode, String>,
        settings: &Settings,
    ) -> Result<Draft> {
        let agents = Agents {
            pi: &no_pi,
            claude: &no_claude,
            agy: &no_agy,
            opencode,
        };
        super::create(args, store, &agents, settings)
    }

    /// Settings with opencode's drafting model `big` at variant `low` and
    /// selection model `small`.
    fn opencode_models() -> Settings {
        let model = |id: &str, variant: Option<&str>| OpencodeModel {
            provider: "opencode".into(),
            id: id.into(),
            variant: variant.map(str::to_owned),
        };
        let mut settings = Settings::default();
        settings.defaults.opencode_drafting_model =
            Some(DraftingModel::Model(model("big", Some("low"))));
        settings.defaults.opencode_selection_model =
            Some(SelectionModel::Model(model("small", None)));
        settings
    }

    /// Runs the fake opencode server with `script` for every server
    /// started, recording into `dir/record`.
    fn fake_opencode_with(dir: &Path, script: &str) -> impl Fn() -> Result<Opencode, String> {
        let path = dir.join("script");
        fs::write(&path, script).unwrap();
        let record = dir.join("record");
        move || {
            Ok(Opencode {
                program: crate::opencode::fake_server(),
                vars: vec![
                    #[cfg(windows)]
                    ("SystemRoot".into(), std::env::var_os("SystemRoot").unwrap()),
                    ("FAKE_OPENCODE_SCRIPT".into(), path.clone().into()),
                    ("FAKE_OPENCODE_RECORD".into(), record.clone().into()),
                ],
            })
        }
    }

    /// The requests the fake servers got, as `METHOD PATH` and the body.
    fn opencode_requests(dir: &Path) -> Vec<(String, Value)> {
        let text = fs::read_to_string(dir.join("record.requests")).unwrap_or_default();
        text.lines()
            .map(|line| {
                let line: Value = serde_json::from_str(line).unwrap();
                (
                    format!(
                        "{} {}",
                        line["method"].as_str().unwrap(),
                        line["path"].as_str().unwrap()
                    ),
                    line["body"].clone(),
                )
            })
            .filter(|(request, _)| request != "GET /api/info")
            .collect()
    }

    /// The source session's answer: in `cwd`, on a model with a variant.
    fn opencode_source(cwd: &Path) -> String {
        let session = json!({"data": {
            "id": "ses_src",
            "location": {"directory": cwd},
            "model": {"providerID": "opencode", "id": "seaglass-alpha-free", "variant": "high"},
        }});
        format!("> GET /api/session/ses_src\n< 200 {session}\n")
    }

    fn no_pi(_: &Flavor) -> Command {
        panic!("pi isn't needed")
    }

    fn no_claude() -> Result<(), String> {
        panic!("Claude Code isn't needed")
    }

    fn no_agy() -> Result<(), String> {
        Err("agy wasn't found".into())
    }

    fn agy_ok() -> Result<(), String> {
        Ok(())
    }

    fn claude_ok() -> Result<(), String> {
        Ok(())
    }

    /// Settings whose All directories scope sets the drafting model.
    fn drafting_on(model: ModelOverride) -> Settings {
        let mut settings = Settings::default();
        settings.defaults.drafting_model = Some(DraftingModel::Model(model));
        settings
    }

    /// A v3 pi session in `<profile>/sessions/`, started in `cwd`.
    fn pi_session(profile: &Path, cwd: &Path) -> PathBuf {
        let sessions = profile.join("sessions/--repo--");
        fs::create_dir_all(&sessions).unwrap();
        let session = sessions.join("s.jsonl");
        let header = json!({"type":"session","version":3,"id":"x","timestamp":"t","cwd":cwd});
        fs::write(&session, header.to_string() + "\n").unwrap();
        session
    }

    #[cfg(unix)]
    #[test]
    fn pi_source_is_forked_into_the_draft_session() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("agent");
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = pi_session(&profile, &cwd);
        let store = Store::new(tmp.path().join("drafts"));
        let args_file = tmp.path().join("args");

        let session_arg = session.to_str().unwrap();
        let args = parse(&[session_arg, "--target", "slack", "--note", "release notes"]);
        let draft = create(
            &args,
            &store,
            &fake_pi(&args_file),
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();

        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.source.as_ref().unwrap().kind, SourceKind::Pi);
        assert_eq!(meta.source.as_ref().unwrap().path, session);
        assert_eq!(meta.cwd, cwd);
        assert_eq!(meta.pi().unwrap().agent_dir, profile);
        assert_eq!(meta.target, Target::Slack);
        assert_eq!(meta.note.as_deref(), Some("release notes"));
        assert_eq!(
            meta.pi().unwrap().session_file,
            Some(draft.session_dir().join("fork.jsonl"))
        );

        let recorded = fs::read_to_string(&args_file).unwrap();
        let recorded: Vec<&str> = recorded.lines().collect();
        let session_dir = draft.session_dir();
        let extension = resources::pi_extension().unwrap();
        assert_eq!(
            recorded,
            [
                "--mode",
                "rpc",
                "--fork",
                session_arg,
                "--session-dir",
                session_dir.to_str().unwrap(),
                "-e",
                extension.to_str().unwrap(),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_fork_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = pi_session(&tmp.path().join("agent"), &cwd);
        let store = Store::new(tmp.path().join("drafts"));
        let pi = |_: &Flavor| {
            let mut command = Command::new("sh");
            command.args(["-c", "echo 'Error: no such model' >&2; exit 1"]);
            command
        };

        let err = create(
            &parse(&[session.to_str().unwrap()]),
            &store,
            &pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("forking"), "{err}");
        assert!(err.contains("Error: no such model"), "{err}");
        assert!(store.scan().unwrap().drafts.is_empty());
        assert_eq!(fs::read_dir(tmp.path().join("drafts")).unwrap().count(), 0);
    }

    #[test]
    fn pi_source_whose_cwd_is_gone_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let session = pi_session(&tmp.path().join("agent"), &tmp.path().join("deleted"));
        let store = Store::new(tmp.path().join("drafts"));

        let err = create(
            &parse(&[session.to_str().unwrap()]),
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no longer exists"), "{err}");
        assert!(store.scan().unwrap().drafts.is_empty());
    }

    #[test]
    fn pre_v3_pi_source_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("s.jsonl");
        let header = json!({"type":"session","version":2,"cwd":tmp.path()});
        fs::write(&session, header.to_string()).unwrap();
        let store = Store::new(tmp.path().join("drafts"));

        let err = create(
            &parse(&[session.to_str().unwrap()]),
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("needs version 3"), "{err}");
        assert!(store.scan().unwrap().drafts.is_empty());
    }

    #[test]
    fn bad_source_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("s.jsonl");
        fs::write(&session, "{}\n").unwrap();
        let store = Store::new(tmp.path().join("drafts"));

        assert!(
            create(
                &parse(&[session.to_str().unwrap()]),
                &store,
                &no_pi,
                &no_claude,
                &no_agy,
                &Settings::default()
            )
            .is_err()
        );
        assert!(store.scan().unwrap().drafts.is_empty());
    }

    /// A compacted Claude Code transcript in `cwd`. The codename is only in
    /// the compact summary, the port only in a tool result the compaction
    /// preserved, and the file name only in the last answer.
    fn claude_transcript(cwd: &Path) -> String {
        let line = |mut value: Value| {
            value["sessionId"] = "s".into();
            value["cwd"] = cwd.to_str().unwrap().into();
            value["timestamp"] = "2026-11-08T10:00:00.000Z".into();
            value.to_string() + "\n"
        };
        let assistant = |uuid: &str, parent: &str, id: &str, block: Value| {
            line(json!({
                "type": "assistant", "uuid": uuid, "parentUuid": parent,
                "message": { "id": id, "model": "claude-opus-5-5", "content": [block] },
            }))
        };
        let user = |uuid: &str, parent: Option<&str>, content: Value, summary: bool| {
            line(json!({
                "type": "user", "uuid": uuid, "parentUuid": parent,
                "isCompactSummary": summary,
                "message": { "role": "user", "content": content },
            }))
        };
        [
            user("u0", None, "The codename is OLDNAME.".into(), false),
            assistant(
                "a1",
                "u0",
                "m1",
                json!({ "type": "tool_use", "id": "t1", "name": "Bash",
                        "input": { "command": "grep port config.toml" } }),
            ),
            user(
                "r1",
                Some("a1"),
                json!([{ "type": "tool_result", "tool_use_id": "t1", "content": "port = 48217" }]),
                false,
            ),
            line(json!({
                "type": "system", "subtype": "compact_boundary", "uuid": "b", "parentUuid": null,
                "compactMetadata": { "preservedMessages": { "uuids": ["a1", "r1"] } },
            })),
            user(
                "s",
                Some("b"),
                "Summary: the release codename is MARIGOLD-7 (it was renamed from OLDNAME).".into(),
                true,
            ),
            user("u1", Some("s"), "Which file sets the port?".into(), false),
            assistant(
                "a2",
                "u1",
                "m2",
                json!({ "type": "text", "text": "The port is set in config.toml." }),
            ),
        ]
        .concat()
    }

    fn claude_draft(tmp: &Path, profile: &Path) -> (Store, Draft) {
        let cwd = tmp.join("project");
        fs::create_dir_all(&cwd).unwrap();
        let transcript = tmp.join("transcript.jsonl");
        fs::write(&transcript, claude_transcript(&cwd)).unwrap();
        let store = Store::new(tmp.join("drafts"));
        let args = parse(&[
            transcript.to_str().unwrap(),
            "--pi-agent-dir",
            profile.to_str().unwrap(),
            "--backend",
            "pi",
        ]);
        let draft = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();
        (store, draft)
    }

    fn session_entries(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn claude_source_gets_a_converted_session_on_the_profile_default() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("agent");
        fs::create_dir_all(&profile).unwrap();
        fs::write(
            profile.join("settings.json"),
            r#"{"defaultProvider":"openai","defaultModel":"gpt-6","defaultThinkingLevel":"low"}"#,
        )
        .unwrap();
        let (store, draft) = claude_draft(tmp.path(), &profile);

        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.source.as_ref().unwrap().kind, SourceKind::Claude);
        let file = meta.pi().unwrap().session_file.clone().unwrap();
        assert_eq!(file.parent().unwrap(), draft.session_dir());

        let entries = session_entries(&file);
        assert_eq!(entries[0]["type"], "session");
        assert_eq!(
            entries[0]["cwd"],
            tmp.path().join("project").to_str().unwrap()
        );
        let tail = &entries[entries.len() - 2..];
        assert_eq!(tail[0]["provider"], "openai");
        assert_eq!(tail[0]["modelId"], "gpt-6");
        assert_eq!(tail[1]["thinkingLevel"], "low");
    }

    #[test]
    fn draft_file_starts_the_draft_with_its_text() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        fs::write(&transcript, claude_transcript(&cwd)).unwrap();
        let file = tmp.path().join("CONTRIBUTING.md");
        let text = "# Contributing\n\nOpen an issue first.\n";
        fs::write(&file, text).unwrap();
        let store = Store::new(tmp.path().join("drafts"));

        let args = parse(&[
            transcript.to_str().unwrap(),
            "--pi-agent-dir",
            tmp.path().to_str().unwrap(),
            "--draft-file",
            file.to_str().unwrap(),
            "--backend",
            "pi",
        ]);
        let draft = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();

        assert_eq!(store.read_text(&draft.id).unwrap(), text);
        let meta = store.load(&draft.id).unwrap().meta;
        assert!(!meta.first_draft_pending);
        assert!(meta.source.is_some());
        assert!(meta.pi().unwrap().session_file.is_some());
        let linked = meta.file.unwrap();
        assert_eq!(linked.path, file);
        assert!(linked.state(text).unwrap().saved);
    }

    #[test]
    fn draft_file_in_a_repository_previews_as_a_github_file() {
        let tmp = tempfile::tempdir().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        fs::write(&transcript, claude_transcript(tmp.path())).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join("history")).unwrap();
        let git = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(git.success());
        fs::write(repo.join(".gitignore"), "history/\n").unwrap();
        let readme = repo.join("README.md");
        let scratch = repo.join("history/pr.md");
        let outside = tmp.path().join("pr.md");
        for file in [&readme, &scratch, &outside] {
            fs::write(file, "# Title\n").unwrap();
        }
        let target = |file: &Path, extra: &[&str]| {
            let mut argv = vec![
                transcript.to_str().unwrap(),
                "--pi-agent-dir",
                tmp.path().to_str().unwrap(),
                "--backend",
                "pi",
                "--draft-file",
                file.to_str().unwrap(),
            ];
            argv.extend(extra);
            let draft = create(
                &parse(&argv),
                &store,
                &no_pi,
                &no_claude,
                &no_agy,
                &Settings::default(),
            )
            .unwrap();
            draft.meta.target
        };

        assert_eq!(target(&readme, &[]), Target::GithubFile);
        assert_eq!(target(&readme, &["--target", "github"]), Target::Github);
        assert_eq!(target(&scratch, &[]), Target::Github);
        assert_eq!(target(&outside, &[]), Target::Github);
    }

    #[test]
    fn missing_draft_file_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let session = pi_session(&tmp.path().join("agent"), tmp.path());
        let store = Store::new(tmp.path().join("drafts"));

        let missing = tmp.path().join("missing.md");
        let args = parse(&[
            session.to_str().unwrap(),
            "--draft-file",
            missing.to_str().unwrap(),
        ]);
        let err = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("missing.md"), "{err:#}");
        assert!(store.scan().unwrap().drafts.is_empty());
    }

    #[test]
    fn draft_file_conflicts_with_note() {
        let argv = ["open", "s.jsonl", "--note", "x", "--draft-file", "d.md"];
        assert!(Cli::try_parse_from(argv).is_err());
    }

    #[test]
    fn unreadable_profile_settings_leave_the_model_to_pi() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("agent");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("settings.json"), "{\"defaultModel\":").unwrap();
        let (_, draft) = claude_draft(tmp.path(), &profile);

        let entries = session_entries(&draft.meta.pi().unwrap().session_file.clone().unwrap());
        assert_eq!(entries.last().unwrap()["type"], "message");
    }

    const SOURCE_ID: &str = "6c1d1b9e-2f4a-4b8e-9d3c-7a5e1f0b2c4d";
    const LEAF: &str = "0cf5a4d1-79c4-4901-a3ef-8d3611211105";

    /// A Claude Code session in `cwd`, in a config dir's `projects/` under
    /// `config`, ending with a complete answer and a line cut off mid-write.
    fn native_transcript(config: &Path, cwd: &Path) -> PathBuf {
        let dir = config.join("projects/-project");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{SOURCE_ID}.jsonl"));
        let line = |value: Value| {
            let mut value = value;
            value["sessionId"] = SOURCE_ID.into();
            value["cwd"] = cwd.to_str().unwrap().into();
            value.to_string() + "\n"
        };
        let text = [
            line(
                json!({"type": "user", "uuid": "a2a9f0c6-55d6-4a9b-8d57-3f3f0b7c1e01",
                "parentUuid": null, "message": {"role": "user", "content": "Write notes"}}),
            ),
            line(json!({"type": "assistant", "uuid": LEAF,
                "parentUuid": "a2a9f0c6-55d6-4a9b-8d57-3f3f0b7c1e01",
                "message": {"id": "m1", "role": "assistant",
                    "content": [{"type": "text", "text": "Sure."}]}})),
            r#"{"type":"user","uuid":"cut"#.into(),
        ]
        .concat();
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn claude_backend_forks_a_snapshot_of_a_claude_source() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let config = tmp.path().join("claude-work");
        let transcript = native_transcript(&config, &cwd);
        let source_bytes = fs::read(&transcript).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let mut settings = Settings::default();
        settings.defaults.selection_model = Some(SelectionModel::Model(ModelOverride {
            provider: "anthropic".into(),
            model_id: "claude-haiku-5-5".into(),
            thinking: ThinkingLevel::Low,
        }));
        settings.defaults.claude_selection_model = Some(SelectionModel::Model("haiku".into()));

        let args = parse(&[transcript.to_str().unwrap(), "--backend", "claude"]);
        let draft = create(&args, &store, &no_pi, &claude_ok, &no_agy, &settings).unwrap();

        let meta = store.load(&draft.id).unwrap().meta;
        assert!(meta.pi().is_none());
        assert_eq!(meta.source.as_ref().unwrap().kind, SourceKind::Claude);
        assert_eq!(meta.cwd, cwd);
        assert!(meta.first_draft_pending);
        assert_eq!(meta.settings.selection_model, None);
        let Backend::Claude(session) = &meta.backend else {
            panic!("not Claude: {:?}", meta.backend);
        };
        assert_ne!(session.session_id.to_string(), SOURCE_ID);
        assert_eq!(session.transcript, None);
        assert_eq!(session.model, None);
        assert_eq!(session.selection_model.as_deref(), Some("haiku"));
        assert_eq!(session.config_dir.as_deref(), Some(config.as_path()));
        assert_eq!(
            session.fork,
            Some(ClaudeFork {
                source_session_id: SOURCE_ID.parse().unwrap(),
                boundary: LEAF.parse().unwrap(),
            })
        );
        // The snapshot is in the draft's session directory, without the
        // cut-off line, and the source is untouched.
        let snapshot = fs::read(draft.session_dir().join("source.jsonl")).unwrap();
        let complete = source_bytes.iter().rposition(|&b| b == b'\n').unwrap() + 1;
        assert_eq!(snapshot, source_bytes[..complete]);
        assert_eq!(fs::read(&transcript).unwrap(), source_bytes);
    }

    #[test]
    fn claude_backend_refuses_a_pi_source_and_ignores_a_pi_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = pi_session(&tmp.path().join("agent"), &cwd);
        let store = Store::new(tmp.path().join("drafts"));

        let args = parse(&[session.to_str().unwrap(), "--backend", "claude"]);
        let err = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("is a pi session"), "{err}");

        let transcript = native_transcript(&tmp.path().join("config"), &cwd);
        let profile = tmp.path().join("agent");
        let profile = profile.to_str().unwrap();
        let args = parse(&[
            transcript.to_str().unwrap(),
            "--backend",
            "claude",
            "--pi-agent-dir",
            profile,
        ]);
        let draft = create(
            &args,
            &store,
            &no_pi,
            &claude_ok,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();
        let meta = store.load(&draft.id).unwrap().meta;
        assert!(meta.pi().is_none());
        assert!(matches!(meta.backend, Backend::Claude(_)));

        // Choosing pi explicitly keeps the profile override.
        let args = parse(&[
            session.to_str().unwrap(),
            "--backend",
            "pi",
            "--pi-agent-dir",
            profile,
        ]);
        assert_eq!(args.backend, Some(BackendArg::Pi));
        assert_eq!(parse(&[session.to_str().unwrap()]).backend, None);
    }

    /// Settings with a rule on `dir` that continues Claude Code sources on
    /// Claude Code with `sonnet`, and sets pi's drafting model.
    fn claude_rule_on(dir: &Path) -> Settings {
        let mut settings = drafting_on(ModelOverride {
            provider: "anthropic".into(),
            model_id: "claude-opus-5-5".into(),
            thinking: ThinkingLevel::High,
        });
        let mut rule = Rule::new(dir.to_owned());
        rule.scope.backend = Some(DraftBackend::SameAsSource);
        rule.scope.claude_drafting_model = Some(DraftingModel::Model("sonnet".into()));
        settings.directories.push(rule);
        settings
    }

    #[cfg(unix)]
    #[test]
    fn backend_setting_picks_the_backend_unless_the_flag_does() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let transcript = native_transcript(&tmp.path().join("config"), &cwd);
        let store = Store::new(tmp.path().join("drafts"));
        let settings = claude_rule_on(tmp.path());

        // The setting continues a Claude Code source on Claude Code, on the
        // Claude drafting model; pi's drafting model doesn't apply.
        let args = parse(&[transcript.to_str().unwrap()]);
        let draft = create(&args, &store, &no_pi, &claude_ok, &no_agy, &settings).unwrap();
        let Backend::Claude(session) = &store.load(&draft.id).unwrap().meta.backend else {
            panic!("not Claude: {:?}", draft.meta.backend);
        };
        assert_eq!(session.model.as_deref(), Some("sonnet"));
        assert!(session.fork.is_some());

        // `--backend pi` converts it to pi instead, on pi's drafting model.
        let args = parse(&[
            transcript.to_str().unwrap(),
            "--backend",
            "pi",
            "--pi-agent-dir",
            tmp.path().to_str().unwrap(),
        ]);
        let draft = create(&args, &store, &no_pi, &no_claude, &no_agy, &settings).unwrap();
        let file = draft.meta.pi().unwrap().session_file.clone().unwrap();
        let entries = session_entries(&file);
        assert_eq!(entries[entries.len() - 2]["modelId"], "claude-opus-5-5");

        // A pi source stays on pi.
        let mut settings = settings;
        settings.defaults.drafting_model = None;
        let session = pi_session(&tmp.path().join("agent"), &cwd);
        let args_file = tmp.path().join("args");
        let args = parse(&[session.to_str().unwrap()]);
        let draft = create(
            &args,
            &store,
            &fake_pi(&args_file),
            &no_claude,
            &no_agy,
            &settings,
        )
        .unwrap();
        assert!(draft.meta.pi().is_some());

        // Without the setting, `--backend claude` continues on Claude Code
        // on the session's model.
        let args = parse(&[transcript.to_str().unwrap(), "--backend", "claude"]);
        let draft = create(
            &args,
            &store,
            &no_pi,
            &claude_ok,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();
        let Backend::Claude(session) = &draft.meta.backend else {
            panic!("not Claude: {:?}", draft.meta.backend);
        };
        assert_eq!(session.model, None);
    }

    fn with_summary(mut args: Args, summary: &str) -> Args {
        args.summary_text = Some(summary.to_owned());
        args
    }

    #[test]
    fn a_summary_starts_a_fresh_pi_session() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("agent");
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = pi_session(&profile, &cwd);
        let store = Store::new(tmp.path().join("drafts"));

        let args = parse(&[
            "--summary",
            session.to_str().unwrap(),
            "--note",
            "release notes",
        ]);
        let args = with_summary(args, "\nThe reviewer is Odile.\n");
        let draft = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();

        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.summary.as_deref(), Some("The reviewer is Odile."));
        assert_eq!(meta.note.as_deref(), Some("release notes"));
        assert_eq!(meta.source.as_ref().unwrap().path, session);
        assert!(meta.first_draft_pending);
        assert_eq!(meta.pi().unwrap().agent_dir, profile);
        // A new session of its own, with none of the source's entries.
        let file = meta.pi().unwrap().session_file.clone().unwrap();
        assert!(file.starts_with(draft.session_dir()));
        let entries = session_entries(&file);
        assert!(
            entries.iter().all(|entry| entry["type"] != "message"),
            "{entries:?}"
        );
    }

    #[test]
    fn no_session_starts_an_empty_session_in_the_current_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let mail = tmp.path().join("mail.md");
        fs::write(&mail, "---\nto: \"Ada\"\n---\n\nCiao\n").unwrap();

        let args = parse(&[
            "--no-session",
            "--draft-file",
            mail.to_str().unwrap(),
            "--backend",
            "pi",
            "--target",
            "letterbox",
            "--on-send",
            "letterbox outbox submit",
            "--summary",
        ]);
        let args = with_summary(args, "Ada asked about the plan.");
        let draft = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();

        let meta = store.load(&draft.id).unwrap().meta;
        assert!(meta.source.is_none() && !meta.is_sample() && !meta.blank);
        assert!(!meta.first_draft_pending);
        assert_eq!(meta.cwd, std::env::current_dir().unwrap());
        assert_eq!(meta.target, Target::Letterbox);
        assert_eq!(meta.summary.as_deref(), Some("Ada asked about the plan."));
        assert_eq!(meta.on_send.as_deref(), Some("letterbox outbox submit"));
        assert_eq!(meta.file.as_ref().unwrap().path, mail);
        assert_eq!(
            store.read_text(&draft.id).unwrap(),
            "---\nto: \"Ada\"\n---\n\nCiao\n"
        );
        let file = meta.pi().unwrap().session_file.clone().unwrap();
        assert!(file.starts_with(draft.session_dir()));
    }

    #[test]
    fn no_session_needs_a_draft_file_and_no_source() {
        let parse = |argv: &[&str]| {
            Cli::try_parse_from(std::iter::once("open").chain(argv.iter().copied()))
        };
        assert!(parse(&["--no-session"]).is_err());
        assert!(parse(&["--no-session", "--draft-file", "m.md", "s.jsonl"]).is_err());
        assert!(parse(&["--no-session", "--draft-file", "m.md"]).is_ok());
    }

    #[test]
    fn a_summary_starts_a_fresh_claude_session_without_a_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let config = tmp.path().join("claude-work");
        let transcript = native_transcript(&config, &cwd);
        let store = Store::new(tmp.path().join("drafts"));

        let args = parse(&[
            transcript.to_str().unwrap(),
            "--backend",
            "claude",
            "--summary",
        ]);
        let args = with_summary(args, "The reviewer is Odile.");
        let draft = create(
            &args,
            &store,
            &no_pi,
            &claude_ok,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();

        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.summary.as_deref(), Some("The reviewer is Odile."));
        assert_eq!(meta.source.as_ref().unwrap().path, transcript);
        let Backend::Claude(session) = &meta.backend else {
            panic!("not Claude: {:?}", meta.backend);
        };
        assert_eq!(session.fork, None);
        assert_eq!(session.config_dir.as_deref(), Some(config.as_path()));
        assert_eq!(fs::read_dir(draft.session_dir()).unwrap().count(), 0);
    }

    #[test]
    fn a_summary_starts_a_fresh_agy_session_from_pi_or_claude() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let pi_source = pi_session(&tmp.path().join("agent"), &cwd);
        let claude_source = native_transcript(&tmp.path().join("claude"), &cwd);
        let store = Store::new(tmp.path().join("drafts"));
        let mut settings = Settings::default();
        settings.defaults.backend = Some(DraftBackend::Agy);

        for (source, args) in [
            (&pi_source, vec!["--backend", "agy", "--summary"]),
            // The setting picks agy too.
            (&claude_source, vec!["--summary"]),
        ] {
            let mut argv = vec![source.to_str().unwrap()];
            argv.extend(args);
            let args = with_summary(parse(&argv), "The reviewer is Odile.");
            let draft = create(&args, &store, &no_pi, &no_claude, &agy_ok, &settings).unwrap();
            let meta = store.load(&draft.id).unwrap().meta;
            assert_eq!(meta.backend, Backend::Agy(AgySession::default()));
            assert_eq!(meta.summary.as_deref(), Some("The reviewer is Odile."));
            assert_eq!(meta.source.as_ref().unwrap().path, *source);
            assert_eq!(meta.settings.selection_model, None);
        }
    }

    #[test]
    fn agy_needs_a_summary_and_agy() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = pi_session(&tmp.path().join("agent"), &cwd);
        let store = Store::new(tmp.path().join("drafts"));

        let args = parse(&[session.to_str().unwrap(), "--backend", "agy"]);
        let err = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &agy_ok,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("--summary"), "{err}");
        let args = with_summary(
            parse(&[session.to_str().unwrap(), "--backend", "agy", "--summary"]),
            "Summary.",
        );
        let err = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("agy wasn't found"), "{err:#}");
        assert!(store.scan().unwrap().drafts.is_empty());
    }

    /// An omp session in `<profile>/sessions/`, started in `cwd` on
    /// anthropic/claude-opus-5-5, with the title line omp keeps first.
    fn omp_session(profile: &Path, cwd: &Path) -> PathBuf {
        let sessions = profile.join("sessions/-repo-");
        fs::create_dir_all(&sessions).unwrap();
        let session = sessions.join("s.jsonl");
        let lines = [
            json!({"type":"title","v":1,"title":"Fix the parser","source":"auto"}),
            json!({"type":"session","version":3,"id":"x","timestamp":"t","cwd":cwd}),
            json!({"type":"model_change","id":"a","parentId":null,"timestamp":"t",
                   "model":"anthropic/claude-opus-5-5"}),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(&session, text).unwrap();
        session
    }

    fn lines(file: &Path) -> Vec<String> {
        fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn omp_source_is_forked_on_omp_in_the_profile_that_wrote_it() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("omp-agent");
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = omp_session(&profile, &cwd);
        let session_arg = session.to_str().unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let args_file = tmp.path().join("args");

        let draft = create(
            &parse(&[session_arg]),
            &store,
            &fake_pi(&args_file),
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();

        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.source.as_ref().unwrap().kind, SourceKind::Omp);
        assert_eq!(meta.cwd, cwd);
        let omp = meta.omp().unwrap();
        assert_eq!(omp.agent_dir, profile);
        assert_eq!(omp.profile, None);
        assert_eq!(
            omp.session_file,
            Some(draft.session_dir().join("fork.jsonl"))
        );
        let recorded = lines(&args_file);
        assert!(
            recorded
                .windows(2)
                .any(|pair| pair == ["--fork", session_arg]),
            "{recorded:?}"
        );
        assert!(
            recorded
                .windows(2)
                .any(|pair| pair == ["--model", "anthropic/claude-opus-5-5"]),
            "{recorded:?}"
        );

        // pi can't open it, and a pi profile is no omp profile.
        let profile_arg = profile.to_str().unwrap();
        for (argv, expected) in [
            ([session_arg, "--backend", "pi"], "pi can't open"),
            (
                [session_arg, "--pi-agent-dir", profile_arg],
                "--omp-profile",
            ),
        ] {
            let err = create(
                &parse(&argv),
                &store,
                &no_pi,
                &no_claude,
                &no_agy,
                &Settings::default(),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains(expected), "{err}");
        }
        assert_eq!(store.scan().unwrap().drafts.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn pi_source_continues_on_omp_in_the_named_profile_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = pi_session(&tmp.path().join("agent"), &cwd);
        let omp_profile = tmp.path().join("omp-work");
        fs::create_dir_all(&omp_profile).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let args_file = tmp.path().join("args");

        let draft = create(
            &parse(&[
                session.to_str().unwrap(),
                "--backend",
                "omp",
                "--omp-profile",
                omp_profile.to_str().unwrap(),
            ]),
            &store,
            &fake_pi(&args_file),
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();

        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.source.as_ref().unwrap().kind, SourceKind::Pi);
        assert_eq!(meta.omp().unwrap().agent_dir, omp_profile);
        assert!(lines(&args_file).contains(&"--fork".to_owned()));

        // The flag is only for a draft on omp.
        let err = create(
            &parse(&[
                session.to_str().unwrap(),
                "--omp-profile",
                omp_profile.to_str().unwrap(),
            ]),
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("--backend omp"), "{err}");
    }

    #[test]
    fn a_summary_starts_a_fresh_omp_session_on_the_settings_model() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("omp-agent");
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = omp_session(&profile, &cwd);
        let store = Store::new(tmp.path().join("drafts"));
        let summary = || with_summary(parse(&["--summary", session.to_str().unwrap()]), "Odile.");

        // Without a model in the settings omp starts on the profile's
        // default: the session is only a header.
        let draft = create(
            &summary(),
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();
        let file = draft.meta.omp().unwrap().session_file.clone().unwrap();
        assert!(file.starts_with(draft.session_dir()));
        let entries = session_entries(&file);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0]["cwd"], cwd.to_str().unwrap());

        let mut settings = Settings::default();
        settings.defaults.omp_drafting_model = Some(DraftingModel::Model(ModelOverride {
            provider: "openai".into(),
            model_id: "gpt-6".into(),
            thinking: ThinkingLevel::Low,
        }));
        let draft = create(&summary(), &store, &no_pi, &no_claude, &no_agy, &settings).unwrap();
        let entries = session_entries(&draft.meta.omp().unwrap().session_file.clone().unwrap());
        assert_eq!(entries[1]["type"], "model_change");
        assert_eq!(entries[1]["model"], "openai/gpt-6");
        assert_eq!(entries[2]["thinkingLevel"], "low");

        // pi starts from the summary too, though it can't open the session.
        let mut args = summary();
        args.backend = Some(BackendArg::Pi);
        let draft = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();
        assert!(draft.meta.pi().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn claude_source_on_omp_is_converted_to_continue_on_the_omp_default() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        fs::write(&transcript, claude_transcript(&cwd)).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let omp_with_default = |default: &'static str| {
            move |_: &Flavor| {
                let mut command = Command::new("sh");
                let config = format!(r#"{{"modelRoles":{{"value":{{"default":"{default}"}}}}}}"#);
                command.args(["-c", &format!("printf '%s' '{config}'"), "fake-omp"]);
                command
            }
        };
        let args = parse(&[transcript.to_str().unwrap(), "--backend", "omp"]);

        let draft = create(
            &args,
            &store,
            &omp_with_default("openai/gpt-6:low"),
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();
        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.source.as_ref().unwrap().kind, SourceKind::Claude);
        let entries = session_entries(&meta.omp().unwrap().session_file.clone().unwrap());
        assert!(entries.iter().any(|entry| entry["type"] == "message"));
        let tail = &entries[entries.len() - 2..];
        assert_eq!(tail[0]["model"], "openai/gpt-6");
        assert_eq!(tail[1]["thinkingLevel"], "low");

        // Without a model omp couldn't resume the conversation.
        let err = create(
            &args,
            &store,
            &omp_with_default(""),
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("no default model"), "{err:#}");
        assert_eq!(store.scan().unwrap().drafts.len(), 1);
    }

    /// omp's rows of the plan: an omp source stays on omp unless a flag
    /// moves it, which pi does only from a summary, and the settings' omp
    /// puts any source on omp.
    #[test]
    fn plans_keep_an_omp_source_on_omp() {
        use BackendArg as B;
        use DraftBackend as Set;
        use Plan::*;
        use Refusal::*;
        use SourceKind as S;
        type Case = (S, Option<B>, Set, bool, Result<Plan, Refusal>);
        let cases: [Case; 16] = [
            (S::Omp, None, Set::Pi, false, Ok(OmpFork)),
            (S::Omp, None, Set::SameAsSource, false, Ok(OmpFork)),
            (S::Omp, None, Set::Omp, false, Ok(OmpFork)),
            (S::Omp, None, Set::Pi, true, Ok(OmpFresh)),
            (S::Omp, Some(B::Pi), Set::Omp, false, Err(OmpNotPi)),
            (S::Omp, Some(B::Pi), Set::Omp, true, Ok(PiFresh)),
            (S::Omp, Some(B::Claude), Set::Pi, false, Err(OmpNotClaude)),
            (S::Omp, Some(B::Opencode), Set::Pi, false, Err(NotOpencode)),
            (S::Omp, Some(B::Agy), Set::Pi, false, Err(AgyNeedsSummary)),
            (S::Pi, None, Set::Omp, false, Ok(OmpFork)),
            (S::Pi, Some(B::Omp), Set::Pi, false, Ok(OmpFork)),
            (S::Claude, None, Set::Omp, false, Ok(OmpConvert)),
            (
                S::Claude,
                Some(B::Omp),
                Set::SameAsSource,
                true,
                Ok(OmpFresh),
            ),
            (S::Claude, None, Set::Pi, false, Ok(PiConvert)),
            (S::Agy, None, Set::Omp, true, Ok(OmpFresh)),
            (
                S::Opencode,
                Some(B::Omp),
                Set::Omp,
                false,
                Err(OnlyOpencode(B::Omp)),
            ),
        ];
        for (source, backend, configured, summary, expected) in cases {
            let configured = (source != S::Opencode).then_some(configured);
            assert_eq!(
                plan(source, backend, configured, summary),
                expected,
                "{source:?} --backend {backend:?} on {configured:?}, summary {summary}"
            );
        }
        for (refusal, message) in [
            (
                OmpNotPi,
                "s is an omp session, which pi can't open; leave out --backend pi to continue \
                 it on omp, or start the draft on pi from a --summary",
            ),
            (
                OmpNotClaude,
                "s is an omp session, and Claude Code can only continue its own sessions; leave \
                 out --backend claude to continue it on omp",
            ),
        ] {
            assert_eq!(refusal.message("s"), message);
        }
    }

    #[test]
    fn an_empty_summary_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = pi_session(&tmp.path().join("agent"), &cwd);
        let store = Store::new(tmp.path().join("drafts"));

        let args = with_summary(parse(&[session.to_str().unwrap(), "--summary"]), " \n");
        let err = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no summary"), "{err}");
        assert!(store.scan().unwrap().drafts.is_empty());
    }

    #[test]
    fn unusable_claude_code_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let transcript = native_transcript(&tmp.path().join("config"), &cwd);
        let store = Store::new(tmp.path().join("drafts"));
        let missing = || Err("Claude Code wasn't found on your login shell's PATH.".to_owned());

        let from_setting = parse(&[transcript.to_str().unwrap()]);
        let flagged = parse(&[transcript.to_str().unwrap(), "--backend", "claude"]);
        for (args, settings) in [
            (&from_setting, claude_rule_on(tmp.path())),
            (&flagged, Settings::default()),
        ] {
            let err = create(args, &store, &no_pi, &missing, &no_agy, &settings).unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains("can't continue"), "{err}");
            assert!(err.contains("wasn't found"), "{err}");
            assert!(err.contains("--backend pi"), "{err}");
        }
        assert_eq!(
            fs::read_dir(tmp.path().join("drafts")).map_or(0, |d| d.count()),
            0
        );
    }

    #[test]
    fn claude_backend_with_a_source_that_cant_be_forked_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let gone = native_transcript(&tmp.path().join("config"), &tmp.path().join("deleted"));
        let args = parse(&[gone.to_str().unwrap(), "--backend", "claude"]);
        let err = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no longer exists"), "{err}");

        // Recognized as Claude Code, but without a complete message.
        let cut = tmp.path().join("cut.jsonl");
        let line = serde_json::json!({
            "type": "user",
            "uuid": "1",
            "sessionId": "s",
            "cwd": tmp.path(),
            "message": {"content": "hi"},
        })
        .to_string();
        fs::write(&cut, line).unwrap();
        let args = parse(&[cut.to_str().unwrap(), "--backend", "claude"]);
        let err = create(
            &args,
            &store,
            &no_pi,
            &claude_ok,
            &no_agy,
            &Settings::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("copying"), "{err:#}");
        assert!(store.scan().unwrap().drafts.is_empty());
        assert_eq!(fs::read_dir(tmp.path().join("drafts")).unwrap().count(), 0);
    }

    #[test]
    fn a_claude_fork_uses_the_config_dir_its_source_was_written_under() {
        let home = Path::new("/Users/me");
        let config = |source: &str, caller: Option<&str>| {
            claude_config_dir(Some(Path::new(source)), home, caller.map(Path::new))
        };
        assert_eq!(
            config("/Users/me/.claude/projects/-a/s.jsonl", Some("/cfg")),
            None
        );
        assert_eq!(
            config("/Users/me/.claude-work/projects/-a/s.jsonl", None),
            Some("/Users/me/.claude-work".into())
        );
        // Copied out of Claude's storage: the caller's, when absolute.
        let cfg = std::path::absolute("/cfg").unwrap();
        assert_eq!(config("/tmp/s.jsonl", cfg.to_str()), Some(cfg.clone()));
        assert_eq!(config("/tmp/s.jsonl", Some("cfg")), None);
        assert_eq!(config("/tmp/s.jsonl", Some("/Users/me/.claude")), None);
        assert_eq!(config("/tmp/s.jsonl", None), None);
    }

    #[test]
    fn unconvertible_claude_transcript_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let transcript = tmp.path().join("c.jsonl");
        // Recognized as Claude Code, but compaction hasn't finished writing.
        fs::write(
            &transcript,
            concat!(
                r#"{"type":"user","uuid":"1","sessionId":"s","cwd":"/r","message":{"content":"hi"}}"#,
                "\n",
                r#"{"type":"system","subtype":"compact_boundary","uuid":"2","sessionId":"s"}"#,
            ),
        )
        .unwrap();
        let store = Store::new(tmp.path().join("drafts"));

        let args = parse(&[
            transcript.to_str().unwrap(),
            "--pi-agent-dir",
            tmp.path().to_str().unwrap(),
        ]);
        assert!(
            create(
                &args,
                &store,
                &no_pi,
                &no_claude,
                &no_agy,
                &Settings::default()
            )
            .is_err()
        );
        assert!(store.scan().unwrap().drafts.is_empty());
    }

    /// Settings with a rule on `dir` that sets the profile, target,
    /// instructions, context files and selection model.
    fn rule_on(dir: &Path, profile: &Path) -> Settings {
        let mut settings = Settings::default();
        settings.defaults.instructions = Some("No emoji.".into());
        let mut rule = Rule::new(dir.to_owned());
        rule.scope.profile = Some(profile.to_owned());
        rule.scope.target = Some(Target::Slack);
        rule.scope.instructions = Some("Casual.".into());
        rule.scope.context_files = Some(false);
        rule.scope.selection_model = Some(SelectionModel::Model(ModelOverride {
            provider: "anthropic".into(),
            model_id: "claude-haiku-5-5".into(),
            thinking: ThinkingLevel::Low,
        }));
        settings.directories.push(rule);
        settings
    }

    #[test]
    fn directory_settings_fill_in_what_the_flags_leave_out() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("work-agent");
        fs::create_dir_all(&profile).unwrap();
        let cwd = tmp.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        fs::write(&transcript, claude_transcript(&cwd)).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let mut settings = rule_on(tmp.path(), &profile);
        settings.defaults.backend = Some(DraftBackend::Pi);

        let draft = create(
            &parse(&[transcript.to_str().unwrap()]),
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &settings,
        )
        .unwrap();
        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.pi().unwrap().agent_dir, profile);
        assert_eq!(meta.target, Target::Slack);
        assert_eq!(
            meta.settings,
            DraftSettings {
                instructions: Some("No emoji.\n\nCasual.".into()),
                context_files: false,
                selection_model: Some(ModelChoice {
                    provider: "anthropic".into(),
                    model_id: "claude-haiku-5-5".into(),
                    thinking: "low".into(),
                }),
            }
        );

        // Flags win over settings.
        let flagged = parse(&[
            transcript.to_str().unwrap(),
            "--pi-agent-dir",
            tmp.path().to_str().unwrap(),
            "--target",
            "github",
        ]);
        let other = create(&flagged, &store, &no_pi, &no_claude, &no_agy, &settings)
            .unwrap()
            .meta;
        assert_eq!(other.pi().unwrap().agent_dir, tmp.path());
        assert_eq!(other.target, Target::Github);

        // Later changes leave existing drafts alone.
        settings.directories.clear();
        let _ = create(
            &parse(&[transcript.to_str().unwrap()]),
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &settings,
        );
        assert_eq!(store.load(&draft.id).unwrap().meta, meta);
    }

    #[cfg(unix)]
    #[test]
    fn rejected_model_override_still_creates_the_draft() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("agent");
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let session = pi_session(&profile, &cwd);
        let store = Store::new(tmp.path().join("drafts"));
        // Answers get_state, then refuses set_model.
        let pi = |_: &Flavor| {
            let mut command = Command::new("sh");
            command.args(["-c", REFUSING_PI, "fake-pi"]);
            command
        };
        let settings = drafting_on(ModelOverride {
            provider: "openrouter".into(),
            model_id: "missing".into(),
            thinking: ThinkingLevel::High,
        });
        let draft = create(
            &parse(&[session.to_str().unwrap()]),
            &store,
            &pi,
            &no_claude,
            &no_agy,
            &settings,
        )
        .unwrap();
        assert_eq!(
            store
                .load(&draft.id)
                .unwrap()
                .meta
                .pi()
                .unwrap()
                .session_file,
            Some(draft.session_dir().join("fork.jsonl"))
        );
    }

    #[cfg(unix)]
    const REFUSING_PI: &str = r#"
while [ $# -gt 0 ]; do [ "$1" = --session-dir ] && dir=$2; shift; done
file="$dir/fork.jsonl"
: > "$file"
read -r line
id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"thinkingLevel":"off","isStreaming":false,"isCompacting":false,"sessionFile":"%s","sessionId":"s","messageCount":0,"pendingMessageCount":0}}\n' "$id" "$file"
read -r line
id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
printf '{"type":"response","id":"%s","command":"set_model","success":false,"error":"Model not found"}\n' "$id"
cat > /dev/null
"#;

    /// Real pi loads a converted session and answers from it. Opt-in: it
    /// sends the fixture to the profile's default model. Run with `cargo test
    /// -j 2 -p draftmux --bin draftmux real_pi_answers -- --ignored`;
    /// `DRAFTMUX_SMOKE_PI_AGENT_DIR`
    /// picks the profile (default `~/.pi/agent`), which needs a default model.
    #[test]
    #[ignore = "runs real pi against the profile's default model"]
    fn real_pi_answers_from_a_converted_session() {
        let home = std::env::home_dir().unwrap();
        let profile = std::env::var_os("DRAFTMUX_SMOKE_PI_AGENT_DIR")
            .map_or_else(|| home.join(".pi/agent"), PathBuf::from);
        let tmp = tempfile::tempdir().unwrap();
        let (_, draft) = claude_draft(tmp.path(), &profile);
        let file = draft.meta.pi().unwrap().session_file.clone().unwrap();
        let tail = session_entries(&file)
            .into_iter()
            .find(|e| e["type"] == "model_change")
            .expect("the profile has no default model");

        let env = shell_env::ShellEnv::capture();
        let mut child = env
            .command(env.pi().unwrap())
            .args(["-p", "--session"])
            .arg(&file)
            .args([
                "--no-extensions",
                "--no-skills",
                "--no-context-files",
                "--no-tools",
            ])
            .arg(
                "Answer from this conversation only, in one line: what is the release \
                 codename, which port number did the grep find, and which file sets it?",
            )
            .env("PI_CODING_AGENT_DIR", &profile)
            .current_dir(&draft.meta.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > Duration::from_secs(180) {
                child.kill().unwrap();
                panic!("pi didn't answer within 180 s");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let output = child.wait_with_output().unwrap();
        let answer = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "pi failed: {stderr}");
        for fact in ["MARIGOLD-7", "48217", "config.toml"] {
            assert!(answer.contains(fact), "{fact} missing from {answer:?}");
        }

        // Print mode doesn't report a model it couldn't restore, so check the
        // model that answered: pi appends its reply to the session file.
        let reply = session_entries(&file).pop().unwrap();
        assert_eq!(reply["message"]["role"], "assistant", "{reply}");
        assert_eq!(reply["message"]["provider"], tail["provider"]);
        assert_eq!(reply["message"]["model"], tail["modelId"]);
    }

    #[test]
    fn model_override_replaces_the_claude_profile_default() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("agent");
        fs::create_dir_all(&profile).unwrap();
        fs::write(
            profile.join("settings.json"),
            r#"{"defaultProvider":"openai","defaultModel":"gpt-6"}"#,
        )
        .unwrap();
        let cwd = tmp.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        fs::write(&transcript, claude_transcript(&cwd)).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let args = parse(&[
            transcript.to_str().unwrap(),
            "--pi-agent-dir",
            profile.to_str().unwrap(),
            "--backend",
            "pi",
        ]);
        let model = ModelOverride {
            provider: "anthropic".into(),
            model_id: "claude-opus-5-5".into(),
            thinking: ThinkingLevel::High,
        };
        let draft = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &no_agy,
            &drafting_on(model),
        )
        .unwrap();

        let entries = session_entries(&draft.meta.pi().unwrap().session_file.clone().unwrap());
        let tail = &entries[entries.len() - 2..];
        assert_eq!(tail[0]["provider"], "anthropic");
        assert_eq!(tail[0]["modelId"], "claude-opus-5-5");
        assert_eq!(tail[1]["thinkingLevel"], "high");
    }

    /// What a real pi started on `session_file` with `--session`, as the app
    /// starts drafts, resolves for it.
    fn real_pi_state(
        env: &Arc<shell_env::ShellEnv>,
        profile: &Path,
        session_file: &Path,
        cwd: &Path,
    ) -> (State, Vec<draftmux_pi_rpc::Model>) {
        let pi = env.pi().unwrap().to_owned();
        let env = env.clone();
        let spec = LaunchSpec {
            command: Arc::new(move || env.command(&pi)),
            flavor: Flavor::Pi,
            session_file: session_file.to_owned(),
            cwd: cwd.to_owned(),
            agent_dir: profile.to_owned(),
            context_files: true,
            draft: Some(draftmux_pi_rpc::DraftExtension {
                extension: resources::pi_extension().unwrap(),
                draft_path: cwd.join("draft.md"),
                instructions: None,
                summary: None,
            }),
        };
        let (agent, _events) = Agent::new(spec, Duration::from_secs(60), Duration::from_secs(60));
        let state = block_on(agent.get_state()).expect("get_state");
        let models = block_on(agent.get_available_models()).expect("get_available_models");
        (state, models)
    }

    /// Real pi forks a pi session at handoff: the draft continues on the
    /// source's model, an override sticks across restarts, and the source and
    /// the profile's settings are left alone. Opt-in; calls no model. Run with
    /// `cargo test -j 2 -p draftmux --bin draftmux real_pi_forks -- --ignored`;
    /// `DRAFTMUX_SMOKE_PI_AGENT_DIR`
    /// picks the profile (default `~/.pi/agent`), which needs two models with
    /// credentials.
    #[test]
    #[ignore = "runs real pi against the user's profile"]
    fn real_pi_forks_a_pi_session() {
        let home = std::env::home_dir().unwrap();
        let profile = std::env::var_os("DRAFTMUX_SMOKE_PI_AGENT_DIR")
            .map_or_else(|| home.join(".pi/agent"), PathBuf::from);
        let settings = fs::read(profile.join("settings.json")).ok();
        let env = Arc::new(shell_env::ShellEnv::capture());
        let tmp = tempfile::tempdir().unwrap();
        // Resolved like pi's own cwd, which it records in session headers.
        let cwd = tmp.path().canonicalize().unwrap().join("repo");
        fs::create_dir_all(&cwd).unwrap();

        // A model other than the one pi picks for a new session, so restoring
        // the source's model can't pass by falling back to the default.
        let (fresh, models) =
            real_pi_state(&env, &profile, &tmp.path().join("probe/new.jsonl"), &cwd);
        let default = fresh.model.expect("the profile has no default model");
        let source_model = models
            .iter()
            .find(|m| m.provider == default.provider && m.id != default.id)
            .or_else(|| models.iter().find(|m| m.id != default.id))
            .expect("the profile needs a second model")
            .clone();

        let entry = |value: Value| value.to_string();
        let source_lines = [
            entry(
                json!({"type":"session","version":3,"id":"src","timestamp":"2026-11-08T10:00:00.000Z","cwd":cwd}),
            ),
            entry(
                json!({"type":"model_change","id":"e1","parentId":null,"timestamp":"2026-11-08T10:00:00.000Z",
                         "provider":source_model.provider,"modelId":source_model.id}),
            ),
            entry(
                json!({"type":"message","id":"e2","parentId":"e1","timestamp":"2026-11-08T10:00:01.000Z",
                         "message":{"role":"user","content":[{"type":"text","text":"The codename is MARIGOLD-7."}],"timestamp":1}}),
            ),
            entry(
                json!({"type":"message","id":"e3","parentId":"e2","timestamp":"2026-11-08T10:00:02.000Z",
                         "message":{"role":"assistant","content":[{"type":"text","text":"Noted."}],
                                    "api":source_model.api,"provider":source_model.provider,"model":source_model.id,
                                    "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
                                             "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
                                    "stopReason":"stop","timestamp":2}}),
            ),
        ];
        // Without a final newline, which pi adds to the source.
        let original = source_lines.join("\n");
        let source = tempfile::Builder::new()
            .suffix(".jsonl")
            .tempfile_in(tmp.path())
            .unwrap()
            .into_temp_path()
            .keep()
            .unwrap();
        fs::write(&source, &original).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let pi_path = env.pi().unwrap().to_owned();
        let pi = |_: &Flavor| env.command(&pi_path);
        let args = parse(&[
            source.to_str().unwrap(),
            "--pi-agent-dir",
            profile.to_str().unwrap(),
        ]);

        let started = Instant::now();
        let draft = create(
            &args,
            &store,
            &pi,
            &no_claude,
            &no_agy,
            &Settings::default(),
        )
        .unwrap();
        eprintln!("fork took {} ms", started.elapsed().as_millis());
        assert_eq!(fs::read_to_string(&source).unwrap(), original + "\n");
        let file = draft.meta.pi().unwrap().session_file.clone().unwrap();
        assert_eq!(file.parent(), Some(draft.session_dir().as_path()));
        let entries = session_entries(&file);
        assert_eq!(entries[0]["version"], 3);
        assert_eq!(entries[0]["cwd"], cwd.to_str().unwrap());
        assert_eq!(entries[0]["parentSession"], source.to_str().unwrap());
        assert_ne!(entries[0]["id"], "src");
        let copied: Vec<Value> = source_lines[1..]
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries[1..=copied.len()], copied[..]);
        let (state, _) = real_pi_state(&env, &profile, &file, &cwd);
        let model = state.model.unwrap();
        assert_eq!(
            (model.provider, model.id),
            (source_model.provider.clone(), source_model.id.clone())
        );

        // The override: back to the default model, on a thinking level the
        // model supports.
        let thinking = if default.reasoning {
            ThinkingLevel::Low
        } else {
            ThinkingLevel::Off
        };
        let model = ModelOverride {
            provider: default.provider.clone(),
            model_id: default.id.clone(),
            thinking,
        };
        let draft = create(&args, &store, &pi, &no_claude, &no_agy, &drafting_on(model)).unwrap();
        let file = draft.meta.pi().unwrap().session_file.clone().unwrap();
        let (state, _) = real_pi_state(&env, &profile, &file, &cwd);
        let model = state.model.unwrap();
        assert_eq!((model.provider, model.id), (default.provider, default.id));
        assert_eq!(state.thinking_level, Some(thinking));

        assert_eq!(
            fs::read_to_string(&source).unwrap(),
            source_lines.join("\n") + "\n"
        );
        assert_eq!(
            fs::read(profile.join("settings.json")).ok(),
            settings,
            "pi's settings changed"
        );
    }

    #[test]
    fn opencode_session_is_forked_archived_in_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let fork = json!({"data": {
            "id": "ses_fork",
            "fork": {"boundary": {"messageID": "msg_9", "type": "after"}},
        }});
        let script = format!(
            "{}> POST /api/session/ses_src/fork\n< 200 {fork}\n",
            opencode_source(&cwd)
        );
        let opencode = fake_opencode_with(tmp.path(), &script);
        let args = parse(&["--opencode-session", "ses_src", "--target", "github"]);
        let draft = create_on(&args, &store, &opencode).unwrap();

        let meta = &draft.meta;
        assert_eq!(meta.cwd, cwd);
        assert_eq!(meta.source, Some(Source::opencode("ses_src")));
        assert_eq!(
            meta.backend,
            Backend::Opencode(OpencodeSession {
                session_id: "ses_fork".into(),
                fork: Some(OpencodeFork {
                    source_session_id: "ses_src".into(),
                    boundary: Some(OpencodeBoundary {
                        message: "msg_9".into(),
                        before: false,
                    }),
                }),
                // On the source's model, which keeps its prompt cache.
                model: None,
                selection_model: None,
            })
        );
        assert_eq!(meta.settings.selection_model, None);
        let requests: Vec<String> = opencode_requests(tmp.path())
            .into_iter()
            .map(|(request, _)| request)
            .collect();
        assert_eq!(
            requests,
            [
                "GET /api/session/ses_src",
                "POST /api/session/ses_src/fork",
                "PATCH /api/session/ses_fork",
            ]
        );
        // The fork's server ran in the session's directory.
        let record: Value =
            serde_json::from_str(&fs::read_to_string(tmp.path().join("record")).unwrap()).unwrap();
        assert_eq!(
            Path::new(record["cwd"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            cwd.canonicalize().unwrap()
        );
    }

    #[test]
    fn opencode_fork_switches_to_the_drafting_model() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let script = format!(
            "{}> POST /api/session/ses_src/fork\n< 200 {}\n> POST /api/session/ses_fork/model\n",
            opencode_source(&cwd),
            json!({"data": {"id": "ses_fork"}})
        );
        let opencode = fake_opencode_with(tmp.path(), &script);
        let args = parse(&["--opencode-session", "ses_src"]);
        let draft = create_on_with(&args, &store, &opencode, &opencode_models()).unwrap();

        let Backend::Opencode(session) = &draft.meta.backend else {
            panic!("{:?}", draft.meta.backend);
        };
        assert_eq!(session.model.as_ref().unwrap().id, "big");
        assert_eq!(session.selection_model.as_ref().unwrap().id, "small");
        let requests = opencode_requests(tmp.path());
        let switch = requests
            .iter()
            .find(|(request, _)| request == "POST /api/session/ses_fork/model")
            .unwrap();
        assert_eq!(
            switch.1,
            json!({"model": {"providerID": "opencode", "id": "big", "variant": "low"}})
        );
    }

    #[test]
    fn opencode_fork_that_cant_switch_stays_on_the_sources_model() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let missing = json!({"_tag": "ModelNotFoundError", "message": "no model big"});
        let script = format!(
            "{}> POST /api/session/ses_src/fork\n< 200 {}\n> POST /api/session/ses_fork/model\n< 400 {missing}\n",
            opencode_source(&cwd),
            json!({"data": {"id": "ses_fork"}})
        );
        let opencode = fake_opencode_with(tmp.path(), &script);
        let args = parse(&["--opencode-session", "ses_src"]);
        let draft = create_on_with(&args, &store, &opencode, &opencode_models()).unwrap();

        let Backend::Opencode(session) = &draft.meta.backend else {
            panic!("{:?}", draft.meta.backend);
        };
        assert_eq!(session.session_id, "ses_fork");
        assert_eq!(session.model, None);
        assert_eq!(session.selection_model.as_ref().unwrap().id, "small");
    }

    #[test]
    fn opencode_summary_starts_on_the_drafting_model() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let script = format!(
            "{}> POST /api/session\n< 200 {}\n",
            opencode_source(&cwd),
            json!({"data": {"id": "ses_new"}})
        );
        let opencode = fake_opencode_with(tmp.path(), &script);
        let mut args = parse(&["--opencode-session", "ses_src", "--summary"]);
        args.summary_text = Some("We fixed the cache.\n".into());
        let draft = create_on_with(&args, &store, &opencode, &opencode_models()).unwrap();

        let Backend::Opencode(session) = &draft.meta.backend else {
            panic!("{:?}", draft.meta.backend);
        };
        assert_eq!(session.model.as_ref().unwrap().id, "big");
        let requests = opencode_requests(tmp.path());
        assert_eq!(requests[1].0, "POST /api/session");
        assert_eq!(
            requests[1].1["model"],
            json!({"providerID": "opencode", "id": "big", "variant": "low"})
        );
    }

    #[test]
    fn opencode_summary_starts_a_new_session_on_the_sources_model() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let draft_file = tmp.path().join("notes.txt");
        fs::write(&draft_file, "Start\n").unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let script = format!(
            "{}> POST /api/session\n< 200 {}\n",
            opencode_source(&cwd),
            json!({"data": {"id": "ses_new"}})
        );
        let opencode = fake_opencode_with(tmp.path(), &script);
        let mut args = parse(&[
            "--opencode-session",
            "ses_src",
            "--summary",
            "--draft-file",
            draft_file.to_str().unwrap(),
        ]);
        args.summary_text = Some("We fixed the cache.\n".into());
        let draft = create_on(&args, &store, &opencode).unwrap();

        assert_eq!(draft.meta.summary.as_deref(), Some("We fixed the cache."));
        assert_eq!(store.read_text(&draft.id).unwrap(), "Start\n");
        let Backend::Opencode(session) = &draft.meta.backend else {
            panic!("{:?}", draft.meta.backend);
        };
        assert_eq!(session.session_id, "ses_new");
        assert_eq!(session.fork, None);
        let requests = opencode_requests(tmp.path());
        let (request, body) = &requests[1];
        assert_eq!(request, "POST /api/session");
        assert_eq!(body["location"]["directory"], json!(cwd));
        assert_eq!(
            body["model"],
            json!({"providerID": "opencode", "id": "seaglass-alpha-free", "variant": "high"})
        );
        assert_eq!(requests[2].0, "PATCH /api/session/ses_new");
    }

    #[test]
    fn opencode_sessions_continue_only_on_opencode() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let unused = || -> Result<Opencode, String> { panic!("opencode isn't needed") };

        let args = parse(&["--opencode-session", "ses_src", "--backend", "pi"]);
        let err = create_on(&args, &store, &unused).unwrap_err().to_string();
        assert!(err.contains("only opencode can continue it"), "{err}");

        let args = parse(&["--opencode-session", "not-a-session"]);
        let err = create_on(&args, &store, &unused).unwrap_err().to_string();
        assert!(err.contains("is not an opencode session ID"), "{err}");

        let session = pi_session(&tmp.path().join("agent"), tmp.path());
        let args = parse(&[session.to_str().unwrap(), "--backend", "opencode"]);
        let err = create_on(&args, &store, &unused).unwrap_err().to_string();
        assert!(err.contains("isn't an opencode session"), "{err}");

        let missing = || Err("Draftmux needs opencode 2 or later".to_owned());
        let args = parse(&["--opencode-session", "ses_src"]);
        let err = create_on(&args, &store, &missing).unwrap_err().to_string();
        assert!(err.contains("needs opencode 2"), "{err}");

        assert!(store.scan().unwrap().drafts.is_empty());
    }

    #[test]
    fn opencode_session_in_a_removed_directory_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let script = opencode_source(&tmp.path().join("gone"));
        let opencode = fake_opencode_with(tmp.path(), &script);
        let args = parse(&["--opencode-session", "ses_src"]);
        let err = create_on(&args, &store, &opencode).unwrap_err().to_string();
        assert!(err.contains("which no longer exists"), "{err}");
        assert!(store.scan().unwrap().drafts.is_empty());
    }

    /// Arguments handing off the Antigravity conversation `conv-1` from
    /// `cwd`, with `extra` and a summary.
    fn from_agy(cwd: &Path, extra: &[&str]) -> Args {
        let mut argv = vec!["--agy-conversation", "conv-1", "--summary"];
        argv.extend(extra);
        let mut args = with_summary(parse(&argv), "The reviewer is Odile.\n");
        args.here = Some(cwd.to_owned());
        args
    }

    #[test]
    fn an_agy_conversation_starts_a_fresh_agy_session_in_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(tmp.path().join("drafts"));

        let args = from_agy(&cwd, &["--note", "release notes", "--target", "slack"]);
        let draft = create(
            &args,
            &store,
            &no_pi,
            &no_claude,
            &agy_ok,
            &Settings::default(),
        )
        .unwrap();
        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.backend, Backend::Agy(AgySession::default()));
        assert_eq!(meta.source, Some(Source::agy("conv-1")));
        assert_eq!(meta.summary.as_deref(), Some("The reviewer is Odile."));
        assert_eq!(meta.note.as_deref(), Some("release notes"));
        assert_eq!(meta.target, Target::Slack);
        assert_eq!(meta.cwd, cwd);
        assert_eq!(meta.settings.selection_model, None);
        assert!(meta.first_draft_pending);
    }

    #[test]
    fn an_agy_conversation_needs_a_summary_an_id_and_its_backend() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let settings = Settings::default();

        let mut args = parse(&["--agy-conversation", "conv-1"]);
        args.here = Some(cwd.clone());
        let err = create(&args, &store, &no_pi, &no_claude, &agy_ok, &settings).unwrap_err();
        assert!(err.to_string().contains("--summary"), "{err}");

        let mut args = from_agy(&cwd, &[]);
        args.agy_conversation = Some("conv 1".into());
        let err = create(&args, &store, &no_pi, &no_claude, &agy_ok, &settings).unwrap_err();
        assert!(
            err.to_string().contains("not an Antigravity conversation"),
            "{err}"
        );

        let args = from_agy(&cwd, &[]);
        let err = create(&args, &store, &no_pi, &no_claude, &no_agy, &settings).unwrap_err();
        assert!(err.to_string().contains("agy wasn't found"), "{err:#}");
        assert!(err.to_string().contains("--backend pi"), "{err:#}");

        let args = from_agy(&tmp.path().join("gone"), &[]);
        let err = create(&args, &store, &no_pi, &no_claude, &agy_ok, &settings).unwrap_err();
        assert!(err.to_string().contains("no longer exists"), "{err}");

        assert!(store.scan().unwrap().drafts.is_empty());
    }

    #[test]
    fn an_agy_conversation_starts_a_fresh_pi_session_on_the_flag_or_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let flag_profile = tmp.path().join("flag/agent");
        let settings_profile = tmp.path().join("settings/agent");
        fs::create_dir_all(&flag_profile).unwrap();
        fs::create_dir_all(&settings_profile).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let mut settings = Settings::default();
        settings.defaults.backend = Some(DraftBackend::Pi);
        settings.defaults.profile = Some(settings_profile.clone());

        let flag = flag_profile.to_str().unwrap();
        for (args, profile) in [
            (from_agy(&cwd, &[]), &settings_profile),
            (
                from_agy(&cwd, &["--backend", "pi", "--pi-agent-dir", flag]),
                &flag_profile,
            ),
        ] {
            let draft = create(&args, &store, &no_pi, &no_claude, &no_agy, &settings).unwrap();
            let meta = store.load(&draft.id).unwrap().meta;
            assert_eq!(meta.source, Some(Source::agy("conv-1")));
            assert_eq!(meta.pi().unwrap().agent_dir, *profile);
            let file = meta.pi().unwrap().session_file.clone().unwrap();
            assert!(file.starts_with(draft.session_dir()));
            let entries = session_entries(&file);
            assert_eq!(entries[0]["cwd"], cwd.to_str().unwrap());
            assert!(entries.iter().all(|entry| entry["type"] != "message"));
        }
    }

    #[test]
    fn an_agy_conversation_starts_a_fresh_claude_session() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let settings = Settings::default();

        let args = from_agy(&cwd, &["--backend", "claude"]);
        let draft = create(&args, &store, &no_pi, &claude_ok, &no_agy, &settings).unwrap();
        let meta = store.load(&draft.id).unwrap().meta;
        let Backend::Claude(session) = &meta.backend else {
            panic!("not Claude: {:?}", meta.backend);
        };
        assert_eq!(
            (session.fork.as_ref(), session.transcript.as_ref()),
            (None, None)
        );
        assert_eq!(meta.source, Some(Source::agy("conv-1")));
        assert_eq!(fs::read_dir(draft.session_dir()).unwrap().count(), 0);

        let unusable = || Err("claude wasn't found".to_owned());
        let err = create(&args, &store, &no_pi, &unusable, &no_agy, &settings).unwrap_err();
        assert!(err.to_string().contains("claude wasn't found"), "{err}");
    }

    #[test]
    fn an_agy_conversation_starts_a_new_opencode_session_in_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let script = format!(
            "> POST /api/session\n< 200 {}\n",
            json!({"data": {"id": "ses_new"}})
        );
        let opencode = fake_opencode_with(tmp.path(), &script);
        let args = from_agy(&cwd, &["--backend", "opencode"]);
        let draft = create_on_with(&args, &store, &opencode, &opencode_models()).unwrap();

        let meta = store.load(&draft.id).unwrap().meta;
        assert_eq!(meta.source, Some(Source::agy("conv-1")));
        let Backend::Opencode(session) = &meta.backend else {
            panic!("{:?}", meta.backend);
        };
        assert_eq!(session.session_id, "ses_new");
        assert_eq!(session.fork, None);
        assert_eq!(session.model.as_ref().unwrap().id, "big");
        assert_eq!(session.selection_model.as_ref().unwrap().id, "small");
        let requests = opencode_requests(tmp.path());
        let (request, body) = &requests[0];
        assert_eq!(request, "POST /api/session");
        assert_eq!(body["location"]["directory"], json!(cwd));
        assert_eq!(
            body["model"],
            json!({"providerID": "opencode", "id": "big", "variant": "low"})
        );
    }

    #[test]
    fn a_session_is_named_one_way() {
        let try_parse = |argv: &[&str]| {
            Cli::try_parse_from(std::iter::once("open").chain(argv.iter().copied()))
        };
        assert_eq!(
            parse(&["--source", "/s/a.jsonl"]).source,
            Some("/s/a.jsonl".into())
        );
        // None names the session `draftmux` is called from.
        assert!(try_parse(&[]).is_ok());
        assert!(try_parse(&["/s/a.jsonl", "--source", "/s/b.jsonl"]).is_err());
        assert!(try_parse(&["/s/a.jsonl", "--opencode-session", "ses_a"]).is_err());
        assert!(try_parse(&["--opencode-session", "ses_a", "--pi-agent-dir", "/p"]).is_err());
        assert!(try_parse(&["--opencode-session", "ses_a", "--omp-profile", "work"]).is_err());
        assert!(try_parse(&["--agy-conversation", "c", "--opencode-session", "ses_a"]).is_err());
        assert!(try_parse(&["--agy-conversation", "c", "/s/a.jsonl"]).is_err());
        assert!(try_parse(&["--agy-conversation", "c", "--source", "/s/a.jsonl"]).is_err());
        assert!(try_parse(&["--agy-conversation", "c", "--pi-agent-dir", "/p"]).is_ok());
    }

    /// Every source, `--backend` and summary, with the backend the settings
    /// give the source's directory: pi, the source's own agent, Antigravity.
    #[test]
    fn plan_decision_table() {
        use BackendArg as B;
        use Plan::*;
        use Refusal::*;
        use SourceKind as S;
        let configured = [
            DraftBackend::Pi,
            DraftBackend::SameAsSource,
            DraftBackend::Agy,
        ];
        // Without and with a summary, for each of `configured`.
        type Row = (S, Option<B>, [[Result<Plan, Refusal>; 2]; 3]);
        let pi_fork = [Ok(PiFork), Ok(PiFresh)];
        let pi_convert = [Ok(PiConvert), Ok(PiFresh)];
        let claude = [Ok(ClaudeFork), Ok(ClaudeFresh)];
        let agy = [Err(AgyNeedsSummary), Ok(AgyFresh)];
        let not_opencode = [Err(NotOpencode); 2];
        let files: [Row; 10] = [
            (S::Pi, None, [pi_fork, pi_fork, agy]),
            (S::Pi, Some(B::Pi), [pi_fork; 3]),
            (S::Pi, Some(B::Claude), [[Err(NotClaude); 2]; 3]),
            (S::Pi, Some(B::Agy), [agy; 3]),
            (S::Pi, Some(B::Opencode), [not_opencode; 3]),
            (S::Claude, None, [pi_convert, claude, agy]),
            (S::Claude, Some(B::Pi), [pi_convert; 3]),
            (S::Claude, Some(B::Claude), [claude; 3]),
            (S::Claude, Some(B::Agy), [agy; 3]),
            (S::Claude, Some(B::Opencode), [not_opencode; 3]),
        ];
        let need = Err(ConversationNeedsSummary);
        let conversations: [Row; 5] = [
            (
                S::Agy,
                None,
                [
                    [need, Ok(PiFresh)],
                    [need, Ok(AgyFresh)],
                    [need, Ok(AgyFresh)],
                ],
            ),
            (S::Agy, Some(B::Pi), [[need, Ok(PiFresh)]; 3]),
            (S::Agy, Some(B::Claude), [[need, Ok(ClaudeFresh)]; 3]),
            (S::Agy, Some(B::Agy), [[need, Ok(AgyFresh)]; 3]),
            (S::Agy, Some(B::Opencode), [[need, Ok(OpencodeFresh)]; 3]),
        ];
        for (source, backend, expected) in files.into_iter().chain(conversations) {
            for (configured, expected) in configured.into_iter().zip(expected) {
                for (summary, expected) in [false, true].into_iter().zip(expected) {
                    // An Antigravity conversation without a summary is
                    // planned before its directory's settings are known.
                    let configured = (source != S::Agy || summary).then_some(configured);
                    assert_eq!(
                        plan(source, backend, configured, summary),
                        expected,
                        "{source:?} --backend {backend:?} on {configured:?}, summary {summary}"
                    );
                }
            }
        }
        // An opencode session is planned before its directory is known.
        let opencode = [
            (None, [Ok(OpencodeFork), Ok(OpencodeFresh)]),
            (Some(B::Opencode), [Ok(OpencodeFork), Ok(OpencodeFresh)]),
            (Some(B::Pi), [Err(OnlyOpencode(B::Pi)); 2]),
            (Some(B::Claude), [Err(OnlyOpencode(B::Claude)); 2]),
            (Some(B::Agy), [Err(OnlyOpencode(B::Agy)); 2]),
        ];
        for (backend, expected) in opencode {
            for (summary, expected) in [false, true].into_iter().zip(expected) {
                assert_eq!(plan(S::Opencode, backend, None, summary), expected);
            }
        }
    }

    #[test]
    fn refusals_name_the_source_and_the_way_out() {
        let cases = [
            (
                Refusal::OnlyOpencode(BackendArg::Claude),
                "ses_a is an opencode session, and only opencode can continue it; leave out \
                 --backend claude",
            ),
            (
                Refusal::NotOpencode,
                "ses_a isn't an opencode session, and opencode can only continue its own; pass \
                 --opencode-session with an opencode session's ID",
            ),
            (
                Refusal::NotClaude,
                "ses_a is a pi session, and Claude Code can only continue its own sessions; \
                 leave out --backend claude to continue it on pi",
            ),
            (
                Refusal::AgyNeedsSummary,
                "Antigravity drafts start fresh from a summary of the session; pass --summary \
                 with the summary on stdin",
            ),
            (
                Refusal::ConversationNeedsSummary,
                "Draftmux doesn't read Antigravity conversations, so a draft from one starts \
                 from a summary; pass --summary with the summary on stdin",
            ),
        ];
        for (refusal, message) in cases {
            assert_eq!(refusal.message("ses_a"), message);
        }
    }
}
