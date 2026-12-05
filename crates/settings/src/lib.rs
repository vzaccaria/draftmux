//! Draftmux's own settings: defaults for every directory, directory rules
//! that override them, and how they resolve for a draft's working directory.
//!
//! The settings are `settings.json` in Draftmux's configuration directory
//! (see `draftmux_storage::config_dir`), written by the Settings window and
//! editable by hand; the app reloads the file when it changes. `draftmux
//! open` reads it, resolves it for the source session's cwd and keeps the
//! result in the new draft, so changes apply to new drafts only. The
//! alternatives count and selection actions are app-wide preferences.

mod matching;
mod pi_reads;
mod resolve;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use draftmux_pi_rpc::ModelOverride;
use draftmux_storage::{OpencodeModel, Target};
use serde::{Deserialize, Serialize};

pub use matching::{expand_home, tilde_path};
pub use pi_reads::{
    ContextFile, PiReads, ProjectSettings, Trust, omp_context_files, omp_reads, pi_reads,
};
pub use resolve::{Resolved, Source, Sourced};

/// Alternatives a selection action asks for unless set.
pub const DEFAULT_ALTERNATIVES: usize = 3;
/// The alternatives counts offered.
pub const ALTERNATIVES: std::ops::RangeInclusive<usize> = 1..=5;

/// The profile pi uses when nothing names one.
pub fn default_profile(home: &Path) -> PathBuf {
    home.join(".pi").join("agent")
}

/// The profile omp uses when nothing names one: its default profile.
pub fn default_omp_profile(home: &Path) -> PathBuf {
    home.join(".omp").join("agent")
}

/// Contents of `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The All directories scope.
    pub defaults: Scope,
    /// In the order the user added them; matching doesn't depend on it.
    pub directories: Vec<Rule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternatives: Option<usize>,
    /// Unset uses Shorten and Tighten; an empty list hides all custom actions.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_actions"
    )]
    pub selection_actions: Option<Vec<SelectionAction>>,
    /// Unset checks; `DRAFTMUX_NO_UPDATE_CHECK` turns checks off regardless.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_for_updates: Option<bool>,
    /// Experimental: parked selection requests stay after their options
    /// were seen, until discarded or applied.
    #[serde(
        rename = "experimentalErikPersistentBubbles",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub persistent_bubbles: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionAction {
    pub name: String,
    pub prompt: String,
}

impl SelectionAction {
    pub fn is_valid(&self) -> bool {
        !self.name.trim().is_empty() && !self.prompt.trim().is_empty()
    }
}

pub fn default_selection_actions() -> Vec<SelectionAction> {
    [
        (
            "Shorten",
            "Make it shorter while keeping the important meaning.",
        ),
        (
            "Tighten",
            "Tighten it: remove filler and redundancy, keep the meaning and tone.",
        ),
    ]
    .into_iter()
    .map(|(name, prompt)| SelectionAction {
        name: name.into(),
        prompt: prompt.into(),
    })
    .collect()
}

fn deserialize_actions<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<SelectionAction>>, D::Error> {
    let entries = Option::<Vec<serde_json::Value>>::deserialize(deserializer)?;
    Ok(entries.map(|entries| {
        entries
            .into_iter()
            .filter_map(|entry| serde_json::from_value::<SelectionAction>(entry).ok())
            .filter(SelectionAction::is_valid)
            .collect()
    }))
}

/// One scope's values; an unset field inherits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Scope {
    /// pi profile folder (`PI_CODING_AGENT_DIR`), `~` collapsed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drafting_model: Option<DraftingModel<ModelOverride>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_model: Option<SelectionModel<ModelOverride>>,
    /// The model of drafts on Claude Code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_drafting_model: Option<DraftingModel<String>>,
    /// The selection model of drafts on Claude Code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_selection_model: Option<SelectionModel<String>>,
    /// omp profile folder (`~/.omp/agent` or
    /// `~/.omp/profiles/<name>/agent`), `~` collapsed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omp_profile: Option<PathBuf>,
    /// The model of drafts on omp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omp_drafting_model: Option<DraftingModel<ModelOverride>>,
    /// The selection model of drafts on omp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omp_selection_model: Option<SelectionModel<ModelOverride>>,
    /// The model of drafts on opencode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode_drafting_model: Option<DraftingModel<OpencodeModel>>,
    /// The selection model of drafts on opencode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode_selection_model: Option<SelectionModel<OpencodeModel>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<DraftBackend>,
    /// What a handed-off draft starts from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<Handoff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
    /// Never empty; clearing the text unsets it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_files: Option<bool>,
}

/// Settings for drafts whose working directory is `path` or below it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// As shown, with `~` for the home directory.
    pub path: PathBuf,
    #[serde(flatten)]
    pub scope: Scope,
    /// The rule's instructions replace the inherited ones instead of
    /// following them; with no instructions of its own, it clears them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_instructions: bool,
}

impl Rule {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            scope: Scope::default(),
            replace_instructions: false,
        }
    }

    /// How many form rows the rule overrides, for the sidebar.
    pub fn override_count(&self) -> usize {
        let s = &self.scope;
        [
            s.profile.is_some(),
            s.drafting_model.is_some(),
            s.selection_model.is_some(),
            s.claude_drafting_model.is_some(),
            s.claude_selection_model.is_some(),
            s.omp_profile.is_some(),
            s.omp_drafting_model.is_some(),
            s.omp_selection_model.is_some(),
            s.opencode_drafting_model.is_some(),
            s.opencode_selection_model.is_some(),
            s.backend.is_some(),
            s.handoff.is_some(),
            s.target.is_some(),
            s.instructions.is_some() || self.replace_instructions,
            s.context_files.is_some(),
        ]
        .into_iter()
        .filter(|set| *set)
        .count()
    }
}

/// The model a new draft starts on, where `M` is how its agent names a
/// model: pi's model and thinking level, a Claude Code `--model` alias such
/// as `sonnet`, or an opencode model with its variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftingModel<M> {
    /// Continue on the source session's model, keeping its prompt cache.
    Session,
    Model(M),
}

impl<M> DraftingModel<M> {
    pub fn model(&self) -> Option<&M> {
        match self {
            DraftingModel::Session => None,
            DraftingModel::Model(model) => Some(model),
        }
    }
}

/// The model selection actions run on, named as in [`DraftingModel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionModel<M> {
    /// The draft session's model, keeping its prompt cache.
    Drafting,
    Model(M),
}

impl<M> SelectionModel<M> {
    pub fn model(&self) -> Option<&M> {
        match self {
            SelectionModel::Drafting => None,
            SelectionModel::Model(model) => Some(model),
        }
    }
}

/// The agent a new draft runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftBackend {
    /// pi, converting a Claude Code transcript to a pi session.
    Pi,
    /// The source's own agent: a Claude Code transcript continues on Claude
    /// Code, a pi session on pi, an omp session on omp.
    SameAsSource,
    /// oh-my-pi (`omp`), in the omp profile the settings choose.
    Omp,
    /// Google Antigravity's `agy`, starting fresh from a summary of the
    /// source session.
    Agy,
}

/// What a handed-off draft starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Handoff {
    /// The source session's whole history, forked or converted.
    FullHistory,
    /// A fresh session given a summary the handing-off agent writes, and
    /// the path of the source's transcript for details it leaves out.
    Summary,
}

impl Settings {
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join("settings.json")
    }

    /// The settings in `config_dir`; the built-in defaults when there's no
    /// file yet. A file that doesn't parse is an error.
    pub fn load(config_dir: &Path) -> Result<Self> {
        let path = Self::path(config_dir);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(config_dir)
            .with_context(|| format!("creating {}", config_dir.display()))?;
        let mut json = serde_json::to_vec_pretty(self).expect("settings serialize");
        json.push(b'\n');
        draftmux_storage::write_atomic(&Self::path(config_dir), &json)
    }

    pub fn selection_actions(&self) -> Vec<SelectionAction> {
        self.selection_actions
            .clone()
            .unwrap_or_else(default_selection_actions)
    }

    pub fn alternatives(&self) -> usize {
        self.alternatives.unwrap_or(DEFAULT_ALTERNATIVES)
    }
}

#[cfg(test)]
mod tests {
    use draftmux_pi_rpc::ThinkingLevel;

    use super::*;

    #[test]
    fn missing_file_is_the_defaults_and_saves_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), Settings::default());

        let mut settings = Settings::default();
        settings.defaults.drafting_model = Some(DraftingModel::Session);
        settings.defaults.selection_model = Some(SelectionModel::Model(ModelOverride {
            provider: "anthropic".into(),
            model_id: "claude-haiku-5-5".into(),
            thinking: ThinkingLevel::Low,
        }));
        let mut rule = Rule::new("~/work".into());
        rule.scope.target = Some(Target::Slack);
        rule.replace_instructions = true;
        settings.directories.push(rule);
        settings.alternatives = Some(4);
        settings.save(dir.path()).unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), settings);

        let json = std::fs::read_to_string(Settings::path(dir.path())).unwrap();
        assert!(json.contains(r#""drafting_model": "session""#), "{json}");
        assert!(json.contains(r#""path": "~/work""#), "{json}");
    }

    #[test]
    fn persistent_bubbles_reads_its_experimental_key() {
        let settings: Settings =
            serde_json::from_str(r#"{"experimentalErikPersistentBubbles": true}"#).unwrap();
        assert!(settings.persistent_bubbles);
        let json = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!json.contains("experimental"), "{json}");
    }

    #[test]
    fn selection_actions_default_only_when_unset() {
        let settings: Settings = serde_json::from_str(r#"{"alternatives":4}"#).unwrap();
        assert_eq!(settings.selection_actions(), default_selection_actions());
        assert_eq!(settings.alternatives(), 4);
        let empty: Settings = serde_json::from_str(r#"{"selection_actions":[]}"#).unwrap();
        assert!(empty.selection_actions().is_empty());
        let json = serde_json::to_string(&empty).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), empty);
        assert!(
            !serde_json::to_string(&settings)
                .unwrap()
                .contains("selection_actions")
        );
    }

    #[test]
    fn selection_actions_skip_invalid_entries_and_preserve_order_and_prompts() {
        let settings: Settings = serde_json::from_str(
            r#"{"selection_actions":[
            {"name":"Second", "prompt":"  Keep this\nexactly.  "},
            {"name":" ", "prompt":"No"},
            {"name":"Blank prompt", "prompt":"\n "},
            {"name":"Missing prompt"},
            {"name":123, "prompt":"Wrong type"},
            null,
            {"name":"First", "prompt":"Another prompt"}
        ]}"#,
        )
        .unwrap();
        let actions = settings.selection_actions();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].name, "Second");
        assert_eq!(actions[0].prompt, "  Keep this\nexactly.  ");
        assert_eq!(actions[1].name, "First");
        let dir = tempfile::tempdir().unwrap();
        settings.save(dir.path()).unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), settings);
    }

    #[test]
    fn backend_and_claude_drafting_model_round_trip() {
        let mut settings = Settings::default();
        settings.defaults.backend = Some(DraftBackend::SameAsSource);
        settings.defaults.claude_drafting_model = Some(DraftingModel::Session);
        let mut rule = Rule::new("~/work".into());
        rule.scope.backend = Some(DraftBackend::Pi);
        rule.scope.claude_drafting_model = Some(DraftingModel::Model("opus".into()));
        settings.directories.push(rule);
        let dir = tempfile::tempdir().unwrap();
        settings.save(dir.path()).unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), settings);

        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(Settings::path(dir.path())).unwrap()).unwrap();
        assert_eq!(
            json["defaults"],
            serde_json::json!({"backend": "same_as_source", "claude_drafting_model": "session"})
        );
        assert_eq!(json["directories"][0]["backend"], "pi");
        assert_eq!(
            json["directories"][0]["claude_drafting_model"],
            serde_json::json!({"model": "opus"})
        );

        // Files without the fields load as before and don't gain them.
        let old: Settings =
            serde_json::from_str(r#"{"defaults":{"target":"slack"},"directories":[]}"#).unwrap();
        assert_eq!(old.defaults.backend, None);
        assert_eq!(old.defaults.claude_drafting_model, None);
        let json = serde_json::to_string(&old).unwrap();
        assert!(
            !json.contains("backend") && !json.contains("claude_drafting"),
            "{json}"
        );
    }

    #[test]
    fn model_fields_keep_their_json() {
        let mut settings = Settings::default();
        let d = &mut settings.defaults;
        d.drafting_model = Some(DraftingModel::Session);
        d.selection_model = Some(SelectionModel::Drafting);
        d.claude_drafting_model = Some(DraftingModel::Session);
        d.claude_selection_model = Some(SelectionModel::Drafting);
        d.opencode_drafting_model = Some(DraftingModel::Session);
        d.opencode_selection_model = Some(SelectionModel::Drafting);
        let mut rule = Rule::new("~/work".into());
        let s = &mut rule.scope;
        s.drafting_model = Some(DraftingModel::Model(ModelOverride {
            provider: "anthropic".into(),
            model_id: "claude-opus-5-5".into(),
            thinking: ThinkingLevel::Xhigh,
        }));
        s.selection_model = Some(SelectionModel::Model(ModelOverride {
            provider: "openai".into(),
            model_id: "gpt-6".into(),
            thinking: ThinkingLevel::Off,
        }));
        s.claude_drafting_model = Some(DraftingModel::Model("opus".into()));
        s.claude_selection_model = Some(SelectionModel::Model("claude-x".into()));
        s.opencode_drafting_model = Some(DraftingModel::Model(OpencodeModel {
            provider: "anthropic".into(),
            id: "big".into(),
            variant: Some("high".into()),
        }));
        s.opencode_selection_model = Some(SelectionModel::Model(OpencodeModel {
            provider: "openai".into(),
            id: "small".into(),
            variant: None,
        }));
        settings.directories.push(rule);
        let expected = r#"{
  "defaults": {
    "drafting_model": "session",
    "selection_model": "drafting",
    "claude_drafting_model": "session",
    "claude_selection_model": "drafting",
    "opencode_drafting_model": "session",
    "opencode_selection_model": "drafting"
  },
  "directories": [
    {
      "path": "~/work",
      "drafting_model": {
        "model": {
          "provider": "anthropic",
          "model_id": "claude-opus-5-5",
          "thinking": "xhigh"
        }
      },
      "selection_model": {
        "model": {
          "provider": "openai",
          "model_id": "gpt-6",
          "thinking": "off"
        }
      },
      "claude_drafting_model": {
        "model": "opus"
      },
      "claude_selection_model": {
        "model": "claude-x"
      },
      "opencode_drafting_model": {
        "model": {
          "provider": "anthropic",
          "id": "big",
          "variant": "high"
        }
      },
      "opencode_selection_model": {
        "model": {
          "provider": "openai",
          "id": "small"
        }
      }
    }
  ]
}
"#;
        let dir = tempfile::tempdir().unwrap();
        settings.save(dir.path()).unwrap();
        let json = std::fs::read_to_string(Settings::path(dir.path())).unwrap();
        assert_eq!(json, expected);
        assert_eq!(Settings::load(dir.path()).unwrap(), settings);

        // Each field takes only its own follow value.
        for bad in [
            r#"{"defaults":{"drafting_model":"drafting"}}"#,
            r#"{"defaults":{"selection_model":"session"}}"#,
            r#"{"defaults":{"claude_drafting_model":"drafting"}}"#,
            r#"{"defaults":{"opencode_selection_model":"session"}}"#,
            r#"{"defaults":{"drafting_model":{"model":{"provider":"a","model_id":"b","thinking":"huge"}}}}"#,
        ] {
            assert!(serde_json::from_str::<Settings>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unparseable_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(Settings::path(dir.path()), "{\"defaults\":").unwrap();
        assert!(Settings::load(dir.path()).is_err());
    }

    #[test]
    fn override_count_counts_rows() {
        let mut rule = Rule::new("/r".into());
        assert_eq!(rule.override_count(), 0);
        rule.replace_instructions = true;
        rule.scope.target = Some(Target::Github);
        assert_eq!(rule.override_count(), 2);
        rule.scope.instructions = Some("x".into());
        assert_eq!(rule.override_count(), 2);
    }
}
