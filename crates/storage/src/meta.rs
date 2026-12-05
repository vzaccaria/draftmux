use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

/// Contents of a draft's `meta.json`. The draft ID is the directory name and
/// is not stored here.
///
/// Read and written through [`MetaFile`], which keeps the Pi layout older
/// builds read and rejects any backend descriptor that isn't valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "MetaFile", into = "MetaFile")]
pub struct Meta {
    pub target: Target,
    /// The markup the text is written in. A Slack draft without it is in
    /// Slack's mrkdwn.
    pub syntax: Option<Syntax>,
    pub status: Status,
    pub title: String,
    /// The session the draft was handed off from; none for the sample draft,
    /// a blank draft and a file opened with `draftmux <FILE>`.
    /// Independent of [`Meta::backend`]: a Claude Code transcript converted
    /// into a pi session is a Claude source on the Pi backend.
    pub source: Option<Source>,
    /// Working directory the agent runs in.
    pub cwd: PathBuf,
    /// The agent the draft runs on, fixed when the draft is created.
    pub backend: Backend,
    /// Free-form note from the agent that handed the draft off
    /// (`draftmux open --note`).
    pub note: Option<String>,
    /// The summary of the source session the draft started from instead of
    /// its history (`draftmux open --summary`). The draft's session starts
    /// fresh, and a source session file stays available for details the
    /// summary leaves out.
    pub summary: Option<String>,
    /// Whether the app still has to ask the agent for the first draft. Set
    /// for a handed-off draft and cleared once the app sends that request,
    /// so it is sent once even if the app is restarted.
    pub first_draft_pending: bool,
    /// Settings resolved for the draft's directory when it was created.
    /// Later settings changes leave them alone.
    pub settings: DraftSettings,
    /// The file the draft was opened from (`draftmux open --draft-file`),
    /// which saving writes the draft back to.
    pub file: Option<LinkedFile>,
    /// Shell command the handing-off agent left to send the draft
    /// (`draftmux open --on-send`), run by the app's Send.
    pub on_send: Option<String>,
    /// When the app's Send last ran [`Meta::on_send`] successfully.
    pub sent_at: Option<DateTime<Utc>>,
    /// When the app's Keep as Draft last ran [`Meta::on_send`]
    /// successfully, leaving the message an unsent draft.
    pub kept_at: Option<DateTime<Utc>>,
    /// Whether the draft was started blank in the app. A blank draft left
    /// empty is deleted rather than kept.
    pub blank: bool,
    pub created_at: DateTime<Utc>,
    /// Last activity; the drafts list is sorted by this, newest first.
    pub updated_at: DateTime<Utc>,
}

impl Meta {
    /// The sample draft is the only draft with neither a source session nor
    /// a linked file that wasn't started blank.
    pub fn is_sample(&self) -> bool {
        self.source.is_none() && self.file.is_none() && !self.blank
    }

    /// Whether the draft's agent was ever sent a prompt, as far as its
    /// session shows: a pi or omp session file with a message, a Claude Code
    /// or Antigravity session with a transcript, or any opencode session,
    /// whose messages are in opencode's database, which Draftmux doesn't
    /// read. A session file that can't be read counts as started.
    pub fn chat_started(&self) -> bool {
        let session_file = match &self.backend {
            Backend::Pi(pi) => &pi.session_file,
            Backend::Omp(omp) => &omp.session_file,
            Backend::Claude(claude) => return claude.transcript.is_some(),
            Backend::Agy(agy) => return agy.transcript.is_some(),
            Backend::Opencode(_) => return true,
        };
        session_file.as_ref().is_some_and(|file| {
            std::fs::read_to_string(file).map_or(true, |text| {
                text.lines().any(|line| {
                    serde_json::from_str::<serde_json::Value>(line)
                        .is_ok_and(|entry| entry["type"] == "message")
                })
            })
        })
    }

    /// Whether the text is in Slack's mrkdwn rather than Markdown.
    pub fn is_mrkdwn(&self) -> bool {
        self.target == Target::Slack && self.syntax.is_none()
    }

    /// The draft's pi session; none for a draft on another backend.
    pub fn pi(&self) -> Option<&PiSession> {
        match &self.backend {
            Backend::Pi(pi) => Some(pi),
            Backend::Omp(_) | Backend::Claude(_) | Backend::Agy(_) | Backend::Opencode(_) => None,
        }
    }

    /// The draft's omp session; none for a draft on another backend.
    pub fn omp(&self) -> Option<&OmpSession> {
        match &self.backend {
            Backend::Omp(omp) => Some(omp),
            Backend::Pi(_) | Backend::Claude(_) | Backend::Agy(_) | Backend::Opencode(_) => None,
        }
    }

    /// Errors for a descriptor [`MetaFile`] would reject, so the store
    /// never writes one it couldn't read back.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if let Some(source) = &self.source {
            source.validate()?;
            if source.kind == SourceKind::Agy && self.summary.is_none() {
                return Err("a draft from an Antigravity conversation has no summary".into());
            }
        }
        let claude = match &self.backend {
            Backend::Pi(_) => return Ok(()),
            Backend::Omp(omp) => return omp.validate(),
            Backend::Agy(agy) => return self.validate_agy(agy),
            Backend::Claude(claude) => claude,
            Backend::Opencode(opencode) => return self.validate_opencode(opencode),
        };
        if self.settings.selection_model.is_some() {
            return Err("a Claude draft has a pi selection_model".into());
        }
        if let Some(dir) = &claude.config_dir
            && !dir.is_absolute()
        {
            return Err(format!(
                "the Claude config_dir {} is not absolute",
                dir.display()
            ));
        }
        if claude
            .fork
            .as_ref()
            .is_some_and(|fork| fork.source_session_id == claude.session_id)
        {
            return Err("a Claude draft's session is its fork source".into());
        }
        if let Some(transcript) = &claude.transcript {
            if !transcript.is_absolute() {
                return Err(format!(
                    "the Claude transcript {} is not absolute",
                    transcript.display()
                ));
            }
            // Claude Code resumes a transcript in place only under this
            // name, and writes to a new file beside it otherwise.
            let name = format!("{}.jsonl", claude.session_id);
            if transcript.file_name() != Some(name.as_ref()) {
                return Err(format!(
                    "the Claude transcript {} is not named {name}",
                    transcript.display()
                ));
            }
        }
        Ok(())
    }

    fn validate_agy(&self, agy: &AgySession) -> Result<(), String> {
        if self.settings.selection_model.is_some() {
            return Err("an Antigravity draft has a pi selection_model".into());
        }
        if agy
            .session_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err("an Antigravity draft has an empty session_id".into());
        }
        if let Some(transcript) = &agy.transcript
            && !transcript.is_absolute()
        {
            return Err(format!(
                "the Antigravity transcript {} is not absolute",
                transcript.display()
            ));
        }
        Ok(())
    }

    fn validate_opencode(&self, opencode: &OpencodeSession) -> Result<(), String> {
        if self.settings.selection_model.is_some() {
            return Err("an opencode draft has a pi selection_model".into());
        }
        if !is_opencode_session_id(&opencode.session_id) {
            return Err(format!(
                "{:?} is not an opencode session ID",
                opencode.session_id
            ));
        }
        if let Some(fork) = &opencode.fork {
            if !is_opencode_session_id(&fork.source_session_id) {
                return Err(format!(
                    "{:?} is not an opencode session ID",
                    fork.source_session_id
                ));
            }
            if fork.source_session_id == opencode.session_id {
                return Err("an opencode draft's session is its fork source".into());
            }
            if fork
                .boundary
                .as_ref()
                .is_some_and(|boundary| boundary.message.is_empty())
            {
                return Err("an opencode fork boundary has no message".into());
            }
        }
        if let Some(model) = &opencode.model
            && (model.provider.is_empty() || model.id.is_empty())
        {
            return Err("an opencode model lacks its provider or ID".into());
        }
        // An opencode draft forks or summarizes an opencode session,
        // summarizes an Antigravity conversation, or starts empty without
        // a source.
        match self.source.as_ref().map(|source| source.kind) {
            Some(SourceKind::Opencode) | None => Ok(()),
            Some(SourceKind::Agy) if opencode.fork.is_none() => Ok(()),
            Some(SourceKind::Agy) => {
                Err("an opencode draft forks an Antigravity conversation".into())
            }
            Some(SourceKind::Pi | SourceKind::Omp | SourceKind::Claude) => {
                Err("an opencode draft's source is a session file".into())
            }
        }
    }
}

/// Whether `id` is shaped like opencode's session IDs (`ses_…`), which its
/// API requires.
pub fn is_opencode_session_id(id: &str) -> bool {
    id.strip_prefix("ses_")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Whether `id` can name an Antigravity conversation, as agy's shell sets
/// `ANTIGRAVITY_CONVERSATION_ID`: a non-empty token without whitespace or
/// control characters.
pub fn is_agy_conversation_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The agent a draft runs on (see [`Meta::backend`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    Pi(PiSession),
    /// oh-my-pi, which speaks pi's RPC protocol but keeps its own sessions
    /// and profiles: pi can't open an omp session, so the backend is kept
    /// per draft.
    Omp(OmpSession),
    Claude(ClaudeSession),
    Agy(AgySession),
    Opencode(OpencodeSession),
}

impl Backend {
    /// A Pi backend pinned to the profile `agent_dir`, before its session
    /// exists.
    pub fn pi(agent_dir: impl Into<PathBuf>) -> Self {
        Backend::Pi(PiSession {
            agent_dir: agent_dir.into(),
            session_file: None,
        })
    }

    /// An omp backend on the profile at `agent_dir` (named `profile` when
    /// it is one of omp's named profiles), before its session exists.
    pub fn omp(agent_dir: impl Into<PathBuf>, profile: Option<String>) -> Self {
        Backend::Omp(OmpSession {
            agent_dir: agent_dir.into(),
            profile,
            session_file: None,
        })
    }
}

/// A draft's pi session. Stored as the top-level `pi_session_file` and
/// `pi_agent_dir`, without a `backend` key, as before there were other
/// backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiSession {
    /// pi profile the draft is pinned to (`PI_CODING_AGENT_DIR`).
    pub agent_dir: PathBuf,
    /// The draft's pi session file, known once the session has been created.
    pub session_file: Option<PathBuf>,
}

/// A draft's omp session. Stored under `backend` with no `pi_*` keys, so a
/// build that predates omp fails to read the draft rather than run it on
/// pi.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OmpSession {
    /// The omp profile's agent directory, such as `~/.omp/agent` or
    /// `~/.omp/profiles/<name>/agent`.
    pub agent_dir: PathBuf,
    /// The profile's name when it is a named profile (`OMP_PROFILE`); none
    /// for the default profile or a folder outside omp's profiles, run
    /// with `PI_CODING_AGENT_DIR` set to `agent_dir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The draft's omp session file, known once the session has been
    /// created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<PathBuf>,
}

impl OmpSession {
    fn validate(&self) -> Result<(), String> {
        if !self.agent_dir.is_absolute() {
            return Err(format!(
                "the omp agent_dir {} is not absolute",
                self.agent_dir.display()
            ));
        }
        if let Some(file) = &self.session_file
            && !file.is_absolute()
        {
            return Err(format!(
                "the omp session file {} is not absolute",
                file.display()
            ));
        }
        if self.profile.as_deref().is_some_and(str::is_empty) {
            return Err("the omp profile name is empty".into());
        }
        Ok(())
    }
}

/// A draft's Claude Code session. Stored under `backend` with no `pi_*`
/// keys, so a build that predates other backends fails to read the draft
/// rather than run it on pi.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeSession {
    /// The native session ID (`--session-id`), known before the session
    /// has a transcript.
    pub session_id: Uuid,
    /// Where the session's transcript, `<session_id>.jsonl`, was last
    /// recorded: in Claude Code's storage after the first run, then in the
    /// draft's `session/` once moved there. None until it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<PathBuf>,
    /// `CLAUDE_CONFIG_DIR` for the session; none leaves it unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<PathBuf>,
    /// The Claude Code session the draft's session forks, from a snapshot
    /// in the draft's `session/`; none for a session of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<ClaudeFork>,
    /// The model the user chose for the draft, as Claude Code's `--model`
    /// takes it, such as `sonnet`; passed to every process. None continues
    /// on the session's own model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The effort the user chose for the draft, as Claude Code's
    /// `--effort` takes it, such as `high`; passed to every process. None
    /// leaves it to the model's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The model selection actions run on, as `--model` takes it, kept from
    /// the settings at creation. None uses `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_model: Option<String>,
}

/// A draft's Google Antigravity (`agy`) session, which always starts
/// fresh from a summary hand-off. Stored under `backend` with no `pi_*`
/// keys, as [`ClaudeSession`] is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgySession {
    /// The ACP session agy created, which later processes load; none
    /// before the first process started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Draftmux's record of the conversation, in the draft's `session/`;
    /// none until the first prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<PathBuf>,
    /// The `model` configuration option the user chose for the draft; set
    /// on every process. None keeps agy's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The `thought_level` configuration option the user chose; set on
    /// every process, as agy doesn't keep it. None keeps agy's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_level: Option<String>,
}

/// Where a draft's Claude Code session forked its source (see
/// [`ClaudeSession::fork`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeFork {
    /// The source's native session ID.
    pub source_session_id: Uuid,
    /// The uuid of the source's newest message when the draft was created.
    /// The conversation up to it is the source's, after it the draft's.
    pub boundary: Uuid,
}

/// A draft's opencode 2 session, a row in opencode's database rather than a
/// file. Stored under `backend` like [`ClaudeSession`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpencodeSession {
    /// The session's ID (`ses_…`).
    pub session_id: String,
    /// The opencode session the draft's session forks; none for a session
    /// of its own, such as one started from a summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<OpencodeFork>,
    /// The model the user chose for the draft, with its variant, which the
    /// session was switched to when the draft was created. The session keeps
    /// its own from then on, which a model switch in the chat changes; none
    /// continues on the source session's model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<OpencodeModel>,
    /// The model selection actions run on, kept from the settings at
    /// creation. None uses the session's own model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_model: Option<OpencodeModel>,
}

/// Where a draft's opencode session forked its source (see
/// [`OpencodeSession::fork`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpencodeFork {
    /// The source session's ID.
    pub source_session_id: String,
    /// The last message of the source the fork copied, when opencode
    /// reported it. The conversation up to it is the source's, after it the
    /// draft's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<OpencodeBoundary>,
}

/// See [`OpencodeFork::boundary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpencodeBoundary {
    /// The message's ID.
    pub message: String,
    /// The copy ends before `message` rather than with it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub before: bool,
}

/// An opencode model (see [`OpencodeSession::model`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpencodeModel {
    pub provider: String,
    pub id: String,
    /// The model's variant, its thinking setting; none is the model's
    /// default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// The `backend` value of `meta.json`. Pi has no variant: a draft without
/// `backend` is a Pi draft.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum BackendFile {
    Omp(OmpSession),
    Claude(ClaudeSession),
    Agy(AgySession),
    Opencode(OpencodeSession),
}

/// `meta.json` as stored. The `pi_*` and `backend` keys read as present even
/// when `null`, so a key that doesn't belong is an error whatever its value;
/// only `pi_session_file` may be `null`.
#[derive(Serialize, Deserialize)]
struct MetaFile {
    target: Target,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    syntax: Option<Syntax>,
    status: Status,
    #[serde(default)]
    title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<Source>,
    cwd: PathBuf,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    backend: Option<BackendFile>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pi_session_file: Option<Option<PathBuf>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pi_agent_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    first_draft_pending: bool,
    #[serde(default)]
    settings: DraftSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<LinkedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    on_send: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kept_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    blank: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// `Some` for a key that is present, so `null` reaches `T`.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl TryFrom<MetaFile> for Meta {
    type Error = String;

    fn try_from(file: MetaFile) -> Result<Self, String> {
        let backend = match (file.backend, file.pi_session_file, file.pi_agent_dir) {
            (None, session_file, Some(agent_dir)) => Backend::Pi(PiSession {
                agent_dir,
                session_file: session_file.flatten(),
            }),
            (None, _, None) => return Err("missing field `pi_agent_dir`".into()),
            (Some(BackendFile::Omp(omp)), None, None) => Backend::Omp(omp),
            (Some(BackendFile::Claude(claude)), None, None) => Backend::Claude(claude),
            (Some(BackendFile::Opencode(opencode)), None, None) => Backend::Opencode(opencode),
            (Some(BackendFile::Omp(_)), _, _) => {
                return Err("an omp draft has pi_session_file or pi_agent_dir".into());
            }
            (Some(BackendFile::Claude(_)), _, _) => {
                return Err("a Claude draft has pi_session_file or pi_agent_dir".into());
            }
            (Some(BackendFile::Agy(agy)), None, None) => Backend::Agy(agy),
            (Some(BackendFile::Agy(_)), _, _) => {
                return Err("an Antigravity draft has pi_session_file or pi_agent_dir".into());
            }
            (Some(BackendFile::Opencode(_)), _, _) => {
                return Err("an opencode draft has pi_session_file or pi_agent_dir".into());
            }
        };
        let meta = Meta {
            target: file.target,
            syntax: file.syntax,
            status: file.status,
            title: file.title,
            source: file.source,
            cwd: file.cwd,
            backend,
            note: file.note,
            summary: file.summary,
            first_draft_pending: file.first_draft_pending,
            settings: file.settings,
            file: file.file,
            on_send: file.on_send,
            sent_at: file.sent_at,
            kept_at: file.kept_at,
            blank: file.blank,
            created_at: file.created_at,
            updated_at: file.updated_at,
        };
        meta.validate()?;
        Ok(meta)
    }
}

impl From<Meta> for MetaFile {
    fn from(meta: Meta) -> Self {
        let (backend, pi_session_file, pi_agent_dir) = match meta.backend {
            Backend::Pi(pi) => (None, Some(pi.session_file), Some(pi.agent_dir)),
            Backend::Omp(omp) => (Some(BackendFile::Omp(omp)), None, None),
            Backend::Claude(claude) => (Some(BackendFile::Claude(claude)), None, None),
            Backend::Agy(agy) => (Some(BackendFile::Agy(agy)), None, None),
            Backend::Opencode(opencode) => (Some(BackendFile::Opencode(opencode)), None, None),
        };
        MetaFile {
            target: meta.target,
            syntax: meta.syntax,
            status: meta.status,
            title: meta.title,
            source: meta.source,
            cwd: meta.cwd,
            backend,
            pi_session_file,
            pi_agent_dir,
            note: meta.note,
            summary: meta.summary,
            first_draft_pending: meta.first_draft_pending,
            settings: meta.settings,
            file: meta.file,
            on_send: meta.on_send,
            sent_at: meta.sent_at,
            kept_at: meta.kept_at,
            blank: meta.blank,
            created_at: meta.created_at,
            updated_at: meta.updated_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    /// GitHub Markdown as a comment, issue or PR shows it.
    Github,
    /// GitHub Markdown as a file in a repository, such as README.md, shows
    /// it: a single newline inside a paragraph is a space.
    #[serde(rename = "github-file")]
    GithubFile,
    Slack,
    /// Markdown pasted as rich text, such as into an email or a document.
    Rich,
    /// Markdown for an email sent from Letterbox, rendered with Letterbox's
    /// stylesheet and copied as rich text.
    Letterbox,
    /// Plain text, such as an email body. `email` also reads as this
    /// target.
    #[serde(alias = "email")]
    Plain,
}

impl Target {
    /// Every target, in the order the app offers them.
    pub const ALL: &[Target] = &[
        Target::Github,
        Target::GithubFile,
        Target::Slack,
        Target::Rich,
        Target::Letterbox,
        Target::Plain,
    ];

    /// The name settings, `meta.json` and `draftmux open --target` use.
    pub fn name(self) -> &'static str {
        match self {
            Target::Github => "github",
            Target::GithubFile => "github-file",
            Target::Slack => "slack",
            Target::Rich => "rich",
            Target::Letterbox => "letterbox",
            Target::Plain => "plain",
        }
    }

    /// Other names that read as this target.
    pub fn aliases(self) -> &'static [&'static str] {
        match self {
            Target::Plain => &["email"],
            _ => &[],
        }
    }

    /// The target `name` or one of its aliases names.
    pub fn from_name(name: &str) -> Option<Target> {
        Target::ALL
            .iter()
            .copied()
            .find(|target| target.name() == name || target.aliases().contains(&name))
    }

    pub fn label(self) -> &'static str {
        match self {
            Target::Github => "GitHub",
            Target::GithubFile => "GitHub file",
            Target::Slack => "Slack",
            Target::Rich => "Rich text",
            Target::Letterbox => "Letterbox",
            Target::Plain => "Plain text",
        }
    }
}

/// The markup of a draft's text (see [`Meta::syntax`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Syntax {
    /// Markdown, read with Slack's line and block rules in a Slack draft,
    /// or plain text in a plain-text draft.
    Markdown,
}

/// The settings a draft keeps from its creation (see [`Meta::settings`]).
/// A `meta.json` without `settings` loads with these defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DraftSettings {
    /// Sent to the drafting agent by the bundled pi extension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Whether pi loads `AGENTS.md`/`CLAUDE.md` context files; off runs pi
    /// with `--no-context-files`.
    pub context_files: bool,
    /// The model selection actions run on; none keeps the draft session's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_model: Option<ModelChoice>,
}

impl Default for DraftSettings {
    fn default() -> Self {
        Self {
            instructions: None,
            context_files: true,
            selection_model: None,
        }
    }
}

/// A model with the thinking level it runs at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub provider: String,
    pub model_id: String,
    /// A pi thinking level such as `high`.
    pub thinking: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Active,
    Archived,
}

/// A file a draft was opened from (see [`Meta::file`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedFile {
    /// Absolute path to the file.
    pub path: PathBuf,
    /// SHA-256, in hex, of the file's contents when the draft last read or
    /// wrote it. A file that hashes otherwise was changed outside the
    /// draft.
    pub sha256: String,
}

/// The session the draft was handed off from: a session file, or an
/// opencode session or Antigravity conversation, which their agents keep in
/// storage of their own and Draftmux names by ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub kind: SourceKind,
    /// The pi session file or Claude Code transcript, absolute; empty for
    /// a session named by ID.
    #[serde(default, skip_serializing_if = "is_empty_path")]
    pub path: PathBuf,
    /// The opencode session's or Antigravity conversation's ID; none for a
    /// session file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl Source {
    /// A pi session file or Claude Code transcript.
    pub fn file(kind: SourceKind, path: impl Into<PathBuf>) -> Self {
        Self {
            kind,
            path: path.into(),
            session_id: None,
        }
    }

    /// The opencode session `id`.
    pub fn opencode(id: impl Into<String>) -> Self {
        Self {
            kind: SourceKind::Opencode,
            path: PathBuf::new(),
            session_id: Some(id.into()),
        }
    }

    /// The Antigravity conversation `id`, which has no file Draftmux can
    /// read: a draft from it always starts from a summary.
    pub fn agy(id: impl Into<String>) -> Self {
        Self {
            kind: SourceKind::Agy,
            path: PathBuf::new(),
            session_id: Some(id.into()),
        }
    }

    /// An opencode or Antigravity source names a session and no file, any
    /// other a file and no session.
    fn validate(&self) -> Result<(), String> {
        match (self.kind, &self.session_id) {
            (SourceKind::Agy, Some(id)) if self.path.as_os_str().is_empty() => {
                if is_agy_conversation_id(id) {
                    Ok(())
                } else {
                    Err(format!("{id:?} is not an Antigravity conversation ID"))
                }
            }
            (SourceKind::Agy, _) => {
                Err("an Antigravity source needs a session_id and no path".into())
            }
            (SourceKind::Opencode, Some(id)) if self.path.as_os_str().is_empty() => {
                if is_opencode_session_id(id) {
                    Ok(())
                } else {
                    Err(format!("{id:?} is not an opencode session ID"))
                }
            }
            (SourceKind::Opencode, _) => {
                Err("an opencode source needs a session_id and no path".into())
            }
            (_, None) if !self.path.as_os_str().is_empty() => Ok(()),
            (_, _) => Err("a session file source needs a path and no session_id".into()),
        }
    }
}

fn is_empty_path(path: &std::path::Path) -> bool {
    path.as_os_str().is_empty()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Pi,
    Omp,
    Claude,
    Opencode,
    /// A Google Antigravity (`agy`) conversation.
    Agy,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const FIXTURE: &str = r#"{
  "target": "slack",
  "status": "archived",
  "title": "Release notes",
  "source": {
    "kind": "claude",
    "path": "/Users/me/.claude/projects/x/abc.jsonl"
  },
  "cwd": "/Users/me/code/app",
  "pi_session_file": "/Users/me/Library/Application Support/Draftmux/drafts/x/session/s.jsonl",
  "pi_agent_dir": "/Users/me/.pi/agent",
  "settings": {
    "instructions": "Short paragraphs.",
    "context_files": false,
    "selection_model": {
      "provider": "anthropic",
      "model_id": "claude-haiku-5-5",
      "thinking": "low"
    }
  },
  "created_at": "2026-11-08T10:00:00Z",
  "updated_at": "2026-11-08T11:30:00Z"
}"#;

    #[test]
    fn round_trips_through_json() {
        let meta: Meta = serde_json::from_str(FIXTURE).unwrap();
        assert_eq!(meta.target, Target::Slack);
        assert_eq!(meta.status, Status::Archived);
        assert_eq!(meta.source.as_ref().unwrap().kind, SourceKind::Claude);
        // A converted Claude Code transcript runs on Pi.
        assert_eq!(
            meta.pi().unwrap().agent_dir,
            Path::new("/Users/me/.pi/agent")
        );
        assert_eq!(meta.updated_at.to_rfc3339(), "2026-11-08T11:30:00+00:00");

        let json = serde_json::to_string_pretty(&meta).unwrap();
        assert_eq!(json, FIXTURE);
    }

    #[test]
    fn optional_fields_default_when_missing() {
        let mut value: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("title");
        object.remove("pi_session_file");
        object.remove("settings");

        let meta: Meta = serde_json::from_value(value).unwrap();
        assert_eq!(meta.title, "");
        assert_eq!(meta.syntax, None);
        assert_eq!(meta.backend, Backend::pi("/Users/me/.pi/agent"));
        assert_eq!(meta.note, None);
        assert!(!meta.first_draft_pending);
        assert_eq!(meta.settings, DraftSettings::default());
        assert!(meta.settings.context_files);

        // Written as before there were other backends.
        let json = serde_json::to_value(&meta).unwrap();
        assert_eq!(json["pi_session_file"], serde_json::Value::Null);
        assert!(json.get("backend").is_none());
    }

    #[test]
    fn sample_draft_has_no_source_key() {
        let mut meta: Meta = serde_json::from_str(FIXTURE).unwrap();
        meta.source = None;
        let json = serde_json::to_value(&meta).unwrap();
        assert!(json.get("source").is_none());
        let back: Meta = serde_json::from_value(json).unwrap();
        assert!(back.is_sample());
    }

    #[test]
    fn blank_round_trips_and_defaults_to_false() {
        let mut meta: Meta = serde_json::from_str(FIXTURE).unwrap();
        assert!(!meta.blank);
        assert!(serde_json::to_value(&meta).unwrap().get("blank").is_none());

        meta.source = None;
        meta.blank = true;
        let json = serde_json::to_value(&meta).unwrap();
        assert_eq!(json["blank"], true);
        let back: Meta = serde_json::from_value(json).unwrap();
        assert!(back.blank);
        // A blank draft has no source either, but isn't the sample.
        assert!(!back.is_sample());
    }

    #[test]
    fn chat_started_reads_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        let mut meta: Meta = serde_json::from_str(FIXTURE).unwrap();
        meta.backend = Backend::Pi(PiSession {
            agent_dir: "/a".into(),
            session_file: Some(file.clone()),
        });
        // Unreadable counts as started.
        assert!(meta.chat_started());
        std::fs::write(&file, "{\"type\":\"session\",\"version\":3}\n").unwrap();
        assert!(!meta.chat_started());
        std::fs::write(
            &file,
            "{\"type\":\"session\"}\n{\"type\":\"message\",\"message\":{}}\n",
        )
        .unwrap();
        assert!(meta.chat_started());
        meta.backend = Backend::pi("/a");
        assert!(!meta.chat_started());

        let mut claude = ClaudeSession {
            session_id: Uuid::nil(),
            transcript: None,
            config_dir: None,
            fork: None,
            model: None,
            effort: None,
            selection_model: None,
        };
        meta.backend = Backend::Claude(claude.clone());
        assert!(!meta.chat_started());
        claude.transcript = Some("/t/00000000-0000-0000-0000-000000000000.jsonl".into());
        meta.backend = Backend::Claude(claude);
        assert!(meta.chat_started());
    }

    #[test]
    fn linked_file_is_stored_only_when_known() {
        let mut meta: Meta = serde_json::from_str(FIXTURE).unwrap();
        assert_eq!(meta.file, None);
        assert!(serde_json::to_value(&meta).unwrap().get("file").is_none());
        meta.file = Some(LinkedFile {
            path: "/Users/me/code/app/README.md".into(),
            sha256: "ab12".into(),
        });
        let json = serde_json::to_value(&meta).unwrap();
        assert_eq!(
            json["file"],
            serde_json::json!({"path": "/Users/me/code/app/README.md", "sha256": "ab12"})
        );
        assert_eq!(serde_json::from_value::<Meta>(json).unwrap(), meta);
    }

    #[test]
    fn syntax_is_stored_by_name_when_known() {
        let mut meta: Meta = serde_json::from_str(FIXTURE).unwrap();
        assert!(serde_json::to_value(&meta).unwrap().get("syntax").is_none());
        meta.syntax = Some(Syntax::Markdown);
        let json = serde_json::to_value(&meta).unwrap();
        assert_eq!(json["syntax"], "markdown");
        assert_eq!(serde_json::from_value::<Meta>(json).unwrap(), meta);
    }

    #[test]
    fn targets_are_stored_by_name() {
        for (target, json) in [
            (Target::Github, r#""github""#),
            (Target::GithubFile, r#""github-file""#),
            (Target::Slack, r#""slack""#),
            (Target::Rich, r#""rich""#),
            (Target::Letterbox, r#""letterbox""#),
            (Target::Plain, r#""plain""#),
        ] {
            assert_eq!(serde_json::to_string(&target).unwrap(), json);
            assert_eq!(serde_json::from_str::<Target>(json).unwrap(), target);
        }
        assert_eq!(
            serde_json::from_str::<Target>(r#""email""#).unwrap(),
            Target::Plain
        );
    }

    #[test]
    fn target_names_match_serde() {
        for &target in Target::ALL {
            let json = format!("\"{}\"", target.name());
            assert_eq!(serde_json::to_string(&target).unwrap(), json);
            assert_eq!(Target::from_name(target.name()), Some(target));
            for alias in target.aliases() {
                let json = format!("\"{alias}\"");
                assert_eq!(serde_json::from_str::<Target>(&json).unwrap(), target);
                assert_eq!(Target::from_name(alias), Some(target));
            }
        }
        assert_eq!(Target::from_name("Github"), None);
    }

    const CLAUDE_FIXTURE: &str = r#"{
  "target": "github",
  "syntax": "markdown",
  "status": "active",
  "title": "PR body",
  "source": {
    "kind": "claude",
    "path": "/Users/me/.claude/projects/x/abc.jsonl"
  },
  "cwd": "/Users/me/code/app",
  "backend": {
    "kind": "claude",
    "session_id": "0196f1d2-7c1e-7a40-9b8e-3d1c2b4a5f60",
    "transcript": "/Users/me/.claude/projects/-Users-me-code-app/0196f1d2-7c1e-7a40-9b8e-3d1c2b4a5f60.jsonl",
    "config_dir": "/Users/me/.claude-work",
    "fork": {
      "source_session_id": "6c1d1b9e-2f4a-4b8e-9d3c-7a5e1f0b2c4d",
      "boundary": "0cf5a4d1-79c4-4901-a3ef-8d3611211105"
    },
    "model": "sonnet",
    "selection_model": "haiku"
  },
  "first_draft_pending": true,
  "settings": {
    "context_files": true
  },
  "created_at": "2026-11-08T10:00:00Z",
  "updated_at": "2026-11-08T11:30:00Z"
}"#;

    fn claude_value() -> serde_json::Value {
        serde_json::from_str(CLAUDE_FIXTURE).unwrap()
    }

    fn parse(value: serde_json::Value) -> Result<Meta, String> {
        serde_json::from_value(value).map_err(|err| err.to_string())
    }

    // Its fixture holds Unix absolute paths.
    #[cfg(unix)]
    #[test]
    fn claude_session_round_trips_without_pi_keys() {
        let meta: Meta = serde_json::from_str(CLAUDE_FIXTURE).unwrap();
        let Backend::Claude(claude) = &meta.backend else {
            panic!("not Claude: {:?}", meta.backend);
        };
        assert_eq!(
            claude.session_id.to_string(),
            "0196f1d2-7c1e-7a40-9b8e-3d1c2b4a5f60"
        );
        assert!(meta.pi().is_none());
        assert_eq!(serde_json::to_string_pretty(&meta).unwrap(), CLAUDE_FIXTURE);

        // Before the session has a transcript, and without a config dir.
        let mut value = claude_value();
        let backend = value["backend"].as_object_mut().unwrap();
        backend.remove("transcript");
        backend.remove("config_dir");
        backend.remove("fork");
        backend.remove("model");
        backend.remove("selection_model");
        let meta = parse(value.clone()).unwrap();
        let Backend::Claude(claude) = &meta.backend else {
            panic!("not Claude");
        };
        assert_eq!((&claude.transcript, &claude.config_dir), (&None, &None));
        assert_eq!((&claude.fork, &claude.model), (&None, &None));
        assert_eq!(claude.selection_model, None);
        assert_eq!(serde_json::to_value(&meta).unwrap(), value);
    }

    #[test]
    fn rejects_unknown_and_inconsistent_descriptors() {
        type Edit = fn(&mut serde_json::Value);
        let cases: &[(&str, Edit)] = &[
            ("unknown backend", |v| v["backend"]["kind"] = "codex".into()),
            // Pi is stored without a backend, so `pi` has no second form.
            ("explicit pi", |v| {
                v["backend"] = serde_json::json!({"kind": "pi"})
            }),
            ("backend without kind", |v| {
                v["backend"].as_object_mut().unwrap().remove("kind");
            }),
            ("null backend", |v| v["backend"] = serde_json::Value::Null),
            ("unknown Claude field", |v| {
                v["backend"]["temperature"] = "high".into()
            }),
            ("Claude with a pi profile", |v| {
                v["pi_agent_dir"] = "/Users/me/.pi/agent".into();
            }),
            ("Claude with a null pi session", |v| {
                v["pi_session_file"] = serde_json::Value::Null;
            }),
            ("Claude with a null pi profile", |v| {
                v["pi_agent_dir"] = serde_json::Value::Null;
            }),
            ("Claude with a pi selection model", |v| {
                v["settings"]["selection_model"] = serde_json::json!({
                    "provider": "anthropic",
                    "model_id": "claude-haiku-5-5",
                    "thinking": "low"
                });
            }),
            ("bad session id", |v| {
                v["backend"]["session_id"] = "abc".into()
            }),
            ("missing session id", |v| {
                v["backend"].as_object_mut().unwrap().remove("session_id");
            }),
            ("relative transcript", |v| {
                v["backend"]["transcript"] = "0196f1d2-7c1e-7a40-9b8e-3d1c2b4a5f60.jsonl".into();
            }),
            ("transcript named for another session", |v| {
                v["backend"]["transcript"] = "/tmp/copy.jsonl".into();
            }),
            ("fork of itself", |v| {
                v["backend"]["fork"]["source_session_id"] = v["backend"]["session_id"].clone()
            }),
            ("fork without boundary", |v| {
                v["backend"]["fork"]
                    .as_object_mut()
                    .unwrap()
                    .remove("boundary");
            }),
            ("bad fork boundary", |v| {
                v["backend"]["fork"]["boundary"] = "leaf".into()
            }),
            ("unknown fork field", |v| {
                v["backend"]["fork"]["snapshot"] = "/tmp/source.jsonl".into()
            }),
            ("relative config dir", |v| {
                v["backend"]["config_dir"] = ".claude".into()
            }),
            ("Claude draft without backend", |v| {
                v.as_object_mut().unwrap().remove("backend");
            }),
        ];
        for (name, edit) in cases {
            let mut value = claude_value();
            edit(&mut value);
            assert!(parse(value).is_err(), "{name} accepted");
        }

        let mut value: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        value["pi_agent_dir"] = serde_json::Value::Null;
        assert!(parse(value.clone()).is_err());
        value.as_object_mut().unwrap().remove("pi_agent_dir");
        assert_eq!(parse(value).unwrap_err(), "missing field `pi_agent_dir`");
    }

    const OPENCODE_FIXTURE: &str = r#"{
  "target": "slack",
  "status": "active",
  "title": "",
  "source": {
    "kind": "opencode",
    "session_id": "ses_dcc7c7678ffe1Alneq2D7qFJEp"
  },
  "cwd": "/Users/me/code/app",
  "backend": {
    "kind": "opencode",
    "session_id": "ses_1d0f3e2b9ffeQ1x2y3z4w5v6u7",
    "fork": {
      "source_session_id": "ses_dcc7c7678ffe1Alneq2D7qFJEp",
      "boundary": {
        "message": "msg_23383298dffe01AbCdEfGhIj",
        "before": true
      }
    },
    "model": {
      "provider": "opencode",
      "id": "seaglass-alpha-free",
      "variant": "high"
    },
    "selection_model": {
      "provider": "opencode",
      "id": "hy4-flash-free"
    }
  },
  "first_draft_pending": true,
  "settings": {
    "context_files": true
  },
  "created_at": "2026-12-01T10:00:00Z",
  "updated_at": "2026-12-01T10:00:00Z"
}"#;

    fn opencode_value() -> serde_json::Value {
        serde_json::from_str(OPENCODE_FIXTURE).unwrap()
    }

    #[test]
    fn opencode_session_round_trips_without_pi_keys() {
        let meta: Meta = serde_json::from_str(OPENCODE_FIXTURE).unwrap();
        let Backend::Opencode(opencode) = &meta.backend else {
            panic!("not opencode: {:?}", meta.backend);
        };
        assert_eq!(opencode.session_id, "ses_1d0f3e2b9ffeQ1x2y3z4w5v6u7");
        let fork = opencode.fork.as_ref().unwrap();
        assert_eq!(fork.source_session_id, "ses_dcc7c7678ffe1Alneq2D7qFJEp");
        assert!(fork.boundary.as_ref().unwrap().before);
        assert_eq!(
            opencode.model.as_ref().unwrap().variant.as_deref(),
            Some("high")
        );
        assert_eq!(
            opencode.selection_model.as_ref().map(|m| m.id.as_str()),
            Some("hy4-flash-free")
        );
        assert_eq!(
            meta.source,
            Some(Source::opencode("ses_dcc7c7678ffe1Alneq2D7qFJEp"))
        );
        assert!(meta.pi().is_none() && !meta.is_sample() && meta.chat_started());
        assert_eq!(
            serde_json::to_string_pretty(&meta).unwrap(),
            OPENCODE_FIXTURE
        );

        // No models chosen, and a boundary through its message.
        let mut value = opencode_value();
        let backend = value["backend"].as_object_mut().unwrap();
        backend.remove("model");
        backend.remove("selection_model");
        backend["fork"]["boundary"]
            .as_object_mut()
            .unwrap()
            .remove("before");
        let meta = parse(value.clone()).unwrap();
        let Backend::Opencode(opencode) = &meta.backend else {
            panic!("not opencode");
        };
        assert_eq!(opencode.model, None);
        assert_eq!(opencode.selection_model, None);
        assert!(
            !opencode
                .fork
                .as_ref()
                .unwrap()
                .boundary
                .as_ref()
                .unwrap()
                .before
        );
        assert_eq!(serde_json::to_value(&meta).unwrap(), value);
        value["backend"].as_object_mut().unwrap().remove("fork");
        let meta = parse(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&meta).unwrap(), value);
    }

    #[test]
    fn rejects_inconsistent_opencode_descriptors() {
        type Edit = fn(&mut serde_json::Value);
        let cases: &[(&str, Edit)] = &[
            ("unknown opencode field", |v| {
                v["backend"]["directory"] = "/tmp".into()
            }),
            ("opencode with a pi profile", |v| {
                v["pi_agent_dir"] = "/Users/me/.pi/agent".into();
            }),
            ("opencode with a null pi session", |v| {
                v["pi_session_file"] = serde_json::Value::Null;
            }),
            ("opencode with a pi selection model", |v| {
                v["settings"]["selection_model"] = serde_json::json!({
                    "provider": "anthropic",
                    "model_id": "claude-haiku-5-5",
                    "thinking": "low"
                });
            }),
            ("missing session id", |v| {
                v["backend"].as_object_mut().unwrap().remove("session_id");
            }),
            ("session id without prefix", |v| {
                v["backend"]["session_id"] = "1d0f3e2b9ffe".into()
            }),
            ("session id with a path", |v| {
                v["backend"]["session_id"] = "ses_1/../x".into()
            }),
            ("bare prefix", |v| {
                v["backend"]["session_id"] = "ses_".into()
            }),
            ("fork of itself", |v| {
                v["backend"]["fork"]["source_session_id"] = v["backend"]["session_id"].clone()
            }),
            ("bad fork source", |v| {
                v["backend"]["fork"]["source_session_id"] = "main".into()
            }),
            ("unknown fork field", |v| {
                v["backend"]["fork"]["directory"] = "/tmp".into()
            }),
            ("boundary without message", |v| {
                v["backend"]["fork"]["boundary"] = serde_json::json!({"before": true})
            }),
            ("empty boundary message", |v| {
                v["backend"]["fork"]["boundary"]["message"] = "".into()
            }),
            ("unknown boundary field", |v| {
                v["backend"]["fork"]["boundary"]["type"] = "before".into()
            }),
            ("model without provider", |v| {
                v["backend"]["model"]
                    .as_object_mut()
                    .unwrap()
                    .remove("provider");
            }),
            ("empty model id", |v| {
                v["backend"]["model"]["id"] = "".into()
            }),
            ("model in pi's shape", |v| {
                v["backend"]["model"] = serde_json::json!({
                    "provider": "opencode",
                    "model_id": "seaglass",
                    "thinking": "low"
                })
            }),
            (
                "source from a file",
                |v| v["source"] = serde_json::json!({"kind": "claude", "path": "/s/a.jsonl"}),
            ),
            ("opencode source with a path", |v| {
                v["source"]["path"] = "/s/a.jsonl".into()
            }),
            ("opencode source without a session", |v| {
                v["source"].as_object_mut().unwrap().remove("session_id");
            }),
            ("opencode source with a bad session", |v| {
                v["source"]["session_id"] = "abc".into()
            }),
            ("opencode draft without backend", |v| {
                v.as_object_mut().unwrap().remove("backend");
            }),
        ];
        for (name, edit) in cases {
            let mut value = opencode_value();
            edit(&mut value);
            assert!(parse(value).is_err(), "{name} accepted");
        }

        // A session file source with an opencode session.
        let mut value = claude_value();
        value["source"]["session_id"] = "ses_dcc7c7678ffe".into();
        assert!(parse(value).is_err());
        let mut value = claude_value();
        value["source"].as_object_mut().unwrap().remove("path");
        assert!(parse(value).is_err());
    }

    // Its fixture holds Unix absolute paths.
    #[cfg(unix)]
    #[test]
    fn agy_source_round_trips_on_any_backend_with_a_summary() {
        let source = serde_json::json!({
            "kind": "agy",
            "session_id": "0f3c2a1b-8d4e-4f6a-9b7c-1e2d3c4b5a69"
        });
        let mut pi: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        let mut opencode = opencode_value();
        opencode["backend"].as_object_mut().unwrap().remove("fork");
        let mut agy = claude_value();
        agy["backend"] = serde_json::json!({"kind": "agy"});
        for value in [&mut pi, &mut claude_value(), &mut opencode, &mut agy] {
            value["source"] = source.clone();
            value["summary"] = "What the message needs.".into();
            let meta = parse(value.clone()).unwrap();
            assert_eq!(
                meta.source,
                Some(Source::agy("0f3c2a1b-8d4e-4f6a-9b7c-1e2d3c4b5a69"))
            );
            assert_eq!(serde_json::to_value(&meta).unwrap(), *value);
        }

        type Edit = fn(&mut serde_json::Value);
        let cases: &[(&str, Edit)] = &[
            ("no summary", |v| {
                v.as_object_mut().unwrap().remove("summary");
            }),
            ("a path", |v| v["source"]["path"] = "/s/a.jsonl".into()),
            ("no conversation", |v| {
                v["source"].as_object_mut().unwrap().remove("session_id");
            }),
            ("an empty conversation", |v| {
                v["source"]["session_id"] = "".into()
            }),
            ("a conversation with a space", |v| {
                v["source"]["session_id"] = "a b".into()
            }),
        ];
        for (name, edit) in cases {
            let mut value = pi.clone();
            edit(&mut value);
            assert!(parse(value).is_err(), "{name} accepted");
        }
        // An opencode draft summarizes it, but can't fork it.
        let mut fork = opencode_value();
        fork["source"] = source;
        fork["summary"] = "What the message needs.".into();
        assert!(parse(fork).is_err());
    }

    /// `Meta` as builds before other backends read it: `pi_agent_dir` is
    /// required and unknown keys are ignored.
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct PiOnlyMeta {
        target: Target,
        #[serde(default)]
        syntax: Option<Syntax>,
        status: Status,
        #[serde(default)]
        title: String,
        #[serde(default)]
        source: Option<Source>,
        cwd: PathBuf,
        #[serde(default)]
        pi_session_file: Option<PathBuf>,
        pi_agent_dir: PathBuf,
        #[serde(default)]
        note: Option<String>,
        #[serde(default)]
        first_draft_pending: bool,
        #[serde(default)]
        settings: DraftSettings,
        created_at: DateTime<Utc>,
        updated_at: DateTime<Utc>,
    }

    // Its fixture holds Unix absolute paths.
    #[cfg(unix)]
    #[test]
    fn agy_session_round_trips_and_rejects_what_doesnt_belong() {
        let mut value = claude_value();
        value["backend"] = serde_json::json!({
            "kind": "agy",
            "session_id": "81273a03-a065-41fd-856a-6ab6908785e1",
            "transcript": "/Users/me/drafts/x/session/conversation.jsonl",
            "model": "gemini-4-neon",
            "thought_level": "high"
        });
        let meta = parse(value.clone()).unwrap();
        let Backend::Agy(agy) = &meta.backend else {
            panic!("not agy: {:?}", meta.backend);
        };
        assert_eq!(agy.model.as_deref(), Some("gemini-4-neon"));
        assert!(meta.chat_started());
        assert!(meta.pi().is_none());
        assert_eq!(serde_json::to_value(&meta).unwrap(), value);

        // Before its first process.
        let fresh = serde_json::json!({"kind": "agy"});
        let mut empty = value.clone();
        empty["backend"] = fresh.clone();
        let meta = parse(empty).unwrap();
        assert_eq!(meta.backend, Backend::Agy(AgySession::default()));
        assert!(!meta.chat_started());
        assert_eq!(serde_json::to_value(&meta).unwrap()["backend"], fresh);

        type Edit = fn(&mut serde_json::Value);
        let cases: &[(&str, Edit)] = &[
            ("unknown field", |v| v["backend"]["fork"] = "x".into()),
            ("pi profile", |v| v["pi_agent_dir"] = "/p".into()),
            ("relative transcript", |v| {
                v["backend"]["transcript"] = "conversation.jsonl".into()
            }),
            ("empty session id", |v| {
                v["backend"]["session_id"] = "".into()
            }),
            ("pi selection model", |v| {
                v["settings"]["selection_model"] = serde_json::json!({
                    "provider": "google", "model_id": "gemini", "thinking": "low"
                });
            }),
        ];
        for (name, edit) in cases {
            let mut value = value.clone();
            edit(&mut value);
            assert!(parse(value).is_err(), "{name} accepted");
        }
        // Older builds fail to read it rather than run it on pi.
        let old = serde_json::to_string(&parse(value).unwrap()).unwrap();
        assert!(serde_json::from_str::<PiOnlyMeta>(&old).is_err());
    }

    #[test]
    fn older_builds_reject_claude_and_opencode_drafts_and_read_pi_ones() {
        for fixture in [CLAUDE_FIXTURE, OPENCODE_FIXTURE] {
            let err = serde_json::from_str::<PiOnlyMeta>(fixture)
                .err()
                .expect("an older build read a Claude or opencode draft");
            assert!(
                err.to_string().contains("missing field `pi_agent_dir`"),
                "{err}"
            );
        }

        let meta: Meta = serde_json::from_str(FIXTURE).unwrap();
        let old: PiOnlyMeta = serde_json::from_str(&serde_json::to_string(&meta).unwrap()).unwrap();
        let pi = meta.pi().unwrap();
        assert_eq!(old.pi_agent_dir, pi.agent_dir);
        assert_eq!(old.pi_session_file, pi.session_file);
    }

    const OMP_FIXTURE: &str = r#"{
  "target": "github",
  "status": "active",
  "title": "Review reply",
  "source": {
    "kind": "omp",
    "path": "/Users/me/.omp/agent/sessions/x/s.jsonl"
  },
  "cwd": "/Users/me/code/app",
  "backend": {
    "kind": "omp",
    "agent_dir": "/Users/me/.omp/profiles/work/agent",
    "profile": "work",
    "session_file": "/Users/me/drafts/x/session/s.jsonl"
  },
  "settings": {
    "context_files": true
  },
  "created_at": "2026-12-01T10:00:00Z",
  "updated_at": "2026-12-01T11:30:00Z"
}"#;

    #[cfg(unix)]
    #[test]
    fn omp_session_round_trips_and_older_builds_reject_it() {
        let meta: Meta = serde_json::from_str(OMP_FIXTURE).unwrap();
        let omp = meta.omp().expect("not omp");
        assert_eq!(omp.profile.as_deref(), Some("work"));
        assert_eq!(meta.source.as_ref().unwrap().kind, SourceKind::Omp);
        assert!(meta.pi().is_none());
        assert_eq!(serde_json::to_string_pretty(&meta).unwrap(), OMP_FIXTURE);

        let err = serde_json::from_str::<PiOnlyMeta>(OMP_FIXTURE)
            .err()
            .expect("an older build read an omp draft");
        assert!(err.to_string().contains("pi_agent_dir"), "{err}");

        type Edit = fn(&mut serde_json::Value);
        let cases: &[(&str, Edit)] = &[
            ("relative agent dir", |v| {
                v["backend"]["agent_dir"] = ".omp/agent".into()
            }),
            ("relative session file", |v| {
                v["backend"]["session_file"] = "s.jsonl".into()
            }),
            ("empty profile", |v| v["backend"]["profile"] = "".into()),
            ("unknown omp field", |v| v["backend"]["model"] = "x".into()),
            ("omp with a pi profile", |v| {
                v["pi_agent_dir"] = "/Users/me/.pi/agent".into()
            }),
        ];
        for (name, edit) in cases {
            let mut value: serde_json::Value = serde_json::from_str(OMP_FIXTURE).unwrap();
            edit(&mut value);
            assert!(parse(value).is_err(), "{name} accepted");
        }
    }
}
