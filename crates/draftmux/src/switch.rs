//! Moving a draft that continues no session, such as a blank draft or a
//! file opened for editing, to a new, empty session on another agent. The
//! chat header's agent name offers the agents the app can run.

use std::path::{Path, PathBuf};

use anyhow::Result;
use draftmux_settings::Resolved;
use draftmux_storage::{Backend, DraftSettings, Meta};
use shell_env::ShellEnv;

use crate::open::Opencode;
use crate::session::{self, AgentKind};

/// The agents the app can run with `env`, in [`AgentKind::ALL`] order, for
/// a draft whose settings name the pi profile `pi_profile` and the omp
/// profile `omp_profile`: pi or omp when it is on the login shell's PATH and
/// its profile is a folder, and each other agent when the check the app
/// makes before starting it passes. Blocks while it runs the agents' version
/// checks.
pub fn available(
    env: &ShellEnv,
    pi_profile: Option<&Path>,
    omp_profile: Option<&Path>,
    home: &Path,
) -> Vec<AgentKind> {
    AgentKind::ALL
        .into_iter()
        .filter(|kind| match kind {
            AgentKind::Pi => {
                env.pi().is_ok() && crate::source::settings_profile(pi_profile, home).is_dir()
            }
            AgentKind::Omp => {
                env.omp().is_ok()
                    && crate::source::settings_omp_profile(omp_profile, home)
                        .dir
                        .is_dir()
            }
            AgentKind::Claude => crate::chat::claude_program(env).is_ok(),
            AgentKind::Agy => crate::chat::agy_program(env).is_ok(),
            AgentKind::Opencode => crate::opencode::program(env.vars()).is_ok(),
        })
        .collect()
}

/// The agents the draft `meta` can move to, of those `available`, in
/// [`AgentKind::ALL`] order: none for a draft that continues a session,
/// whose conversation only its own agent can continue.
pub fn targets(meta: &Meta, available: &[AgentKind]) -> Vec<AgentKind> {
    if meta.source.is_some() {
        return Vec::new();
    }
    let current = AgentKind::of(&meta.backend);
    AgentKind::ALL
        .into_iter()
        .filter(|kind| *kind != current && available.contains(kind))
        .collect()
}

/// The question asked before moving a draft's conversation on `from` to a
/// new one on `to`, and its detail.
pub fn confirm(from: AgentKind, to: AgentKind) -> (String, String) {
    let (from, to) = (from.name(), to.name());
    (
        format!("Switch this draft to {to}?"),
        format!(
            "{to} starts a new conversation; this one with {from} isn't carried over. The \
             draft's text stays as it is."
        ),
    )
}

/// A draft's move to a new, empty session on another agent, gathered on
/// the UI thread for [`Switch::session`] to run elsewhere.
pub struct Switch {
    pub to: AgentKind,
    /// The draft's working directory.
    pub cwd: PathBuf,
    /// The draft's session directory, where a pi session's file goes.
    pub session_dir: PathBuf,
    /// The settings for the draft's directory.
    pub resolved: Resolved,
    pub home: PathBuf,
    /// The app's `CLAUDE_CONFIG_DIR`.
    pub claude_config_dir: Option<PathBuf>,
}

impl Switch {
    /// The new session and the draft settings that go with it: the
    /// selection model is pi's on pi and omp's on omp. `opencode` finds opencode 2, and
    /// is called only for a move to opencode, whose server creates the
    /// session. Blocks while opencode runs.
    pub fn session(
        &self,
        opencode: impl FnOnce() -> Result<Opencode, String>,
    ) -> Result<(Backend, DraftSettings)> {
        let opencode = match self.to {
            AgentKind::Opencode => {
                Some(opencode().map_err(|err| anyhow::anyhow!("can't run opencode: {err}"))?)
            }
            _ => None,
        };
        let backend = session::empty(
            self.to,
            &self.cwd,
            &self.session_dir,
            &self.resolved,
            &self.home,
            self.claude_config_dir.as_deref(),
            opencode.as_ref(),
        )?;
        let settings = session::draft_settings(&self.resolved, self.to);
        Ok((backend, settings))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use draftmux_core::drafts::Drafts;
    use draftmux_pi_rpc::{ModelOverride, ThinkingLevel};
    use draftmux_settings::{DraftingModel, SelectionModel, Settings};
    use draftmux_storage::{Draft, OpencodeModel, Source, Store};
    use serde_json::{Value, json};

    use super::*;
    use crate::edit::Env;

    /// A blank draft in `home`, on pi.
    fn blank(store: &Store, settings: &Settings, home: &Path) -> Draft {
        let env = Env {
            home,
            claude: &|| Err("no claude".into()),
            agy: &|| Err("no agy".into()),
            claude_config_dir: None,
        };
        crate::blank::create(store, settings, &env).unwrap()
    }

    /// Settings with a selection model for pi, Claude Code and opencode,
    /// and an opencode drafting model.
    fn settings() -> Settings {
        let opencode = |id: &str| OpencodeModel {
            provider: "opencode".into(),
            id: id.into(),
            variant: None,
        };
        let mut settings = Settings::default();
        let defaults = &mut settings.defaults;
        defaults.selection_model = Some(SelectionModel::Model(ModelOverride {
            provider: "anthropic".into(),
            model_id: "claude-haiku-5-5".into(),
            thinking: ThinkingLevel::Low,
        }));
        defaults.claude_selection_model = Some(SelectionModel::Model("haiku".into()));
        defaults.opencode_drafting_model = Some(DraftingModel::Model(opencode("big")));
        defaults.opencode_selection_model = Some(SelectionModel::Model(opencode("small")));
        settings
    }

    /// The fake opencode server, creating session `ses_new` for every
    /// request, recording into `dir/record`.
    fn fake_opencode(dir: &Path) -> impl Fn() -> Result<Opencode, String> {
        let script = dir.join("script");
        fs::write(
            &script,
            format!(
                "> POST /api/session\n< 200 {}\nrepeat\n",
                json!({"data": {"id": "ses_new"}})
            ),
        )
        .unwrap();
        let record = dir.join("record");
        move || {
            Ok(Opencode {
                program: crate::opencode::fake_server(),
                vars: vec![
                    #[cfg(windows)]
                    ("SystemRoot".into(), std::env::var_os("SystemRoot").unwrap()),
                    ("FAKE_OPENCODE_SCRIPT".into(), script.clone().into()),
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
                let request = format!("{} {}", line["method"], line["path"]).replace('"', "");
                (request, line["body"].clone())
            })
            .filter(|(request, _)| request != "GET /api/info")
            .collect()
    }

    /// Moves `draft` to `to` as the app does, and returns it as stored.
    fn switch(
        drafts: &mut Drafts,
        draft: &Draft,
        to: AgentKind,
        settings: &Settings,
        home: &Path,
        opencode: &dyn Fn() -> Result<Opencode, String>,
    ) -> Draft {
        let switch = Switch {
            to,
            cwd: draft.meta.cwd.clone(),
            session_dir: draft.session_dir(),
            resolved: settings.resolve(&draft.meta.cwd, home),
            home: home.to_owned(),
            claude_config_dir: None,
        };
        let (backend, draft_settings) = switch.session(opencode).unwrap();
        drafts
            .set_backend(&draft.id, backend, draft_settings)
            .unwrap();
        drafts.store().load(&draft.id).unwrap()
    }

    /// The draft is on `kind`, with the selection model that agent keeps
    /// and a session it can start.
    fn assert_on(draft: &Draft, kind: AgentKind, home: &Path) {
        let meta = &draft.meta;
        assert_eq!(AgentKind::of(&meta.backend), kind, "{:?}", meta.backend);
        assert!(meta.source.is_none());
        // Only pi keeps its selection model in the draft settings.
        assert_eq!(
            meta.settings.selection_model.is_some(),
            kind == AgentKind::Pi
        );
        match &meta.backend {
            Backend::Pi(pi) => {
                assert_eq!(pi.agent_dir, draftmux_settings::default_profile(home));
                let file = pi.session_file.as_ref().unwrap();
                assert!(file.starts_with(draft.session_dir()) && file.is_file());
            }
            Backend::Claude(claude) => {
                assert_eq!(claude.transcript, None);
                assert_eq!(claude.selection_model.as_deref(), Some("haiku"));
            }
            Backend::Omp(omp) => {
                assert_eq!(omp.agent_dir, draftmux_settings::default_omp_profile(home));
                let file = omp.session_file.as_ref().unwrap();
                assert!(file.starts_with(draft.session_dir()) && file.is_file());
            }
            Backend::Agy(agy) => assert_eq!(agy, &Default::default()),
            Backend::Opencode(opencode) => {
                assert_eq!(opencode.session_id, "ses_new");
                assert_eq!(opencode.fork, None);
                assert_eq!(opencode.model.as_ref().unwrap().id, "big");
                assert_eq!(opencode.selection_model.as_ref().unwrap().id, "small");
            }
        }
        assert!(!meta.is_sample() && meta.blank);
    }

    #[test]
    fn switches_between_every_pair_of_agents() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let store = Store::new(home.join("drafts"));
        let settings = settings();
        let opencode = fake_opencode(home);
        let draft = blank(&store, &settings, home);
        let mut drafts = Drafts::new(store.clone());
        for from in AgentKind::ALL {
            for to in AgentKind::ALL.into_iter().filter(|to| *to != from) {
                let draft = switch(&mut drafts, &draft, from, &settings, home, &opencode);
                assert_on(&draft, from, home);
                let draft = switch(&mut drafts, &draft, to, &settings, home, &opencode);
                assert_on(&draft, to, home);
            }
        }
    }

    #[test]
    fn opencode_starts_an_archived_session_in_the_drafts_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let store = Store::new(home.join("drafts"));
        let settings = settings();
        let draft = blank(&store, &settings, home);
        let mut drafts = Drafts::new(store.clone());
        let opencode = fake_opencode(home);

        let draft = switch(
            &mut drafts,
            &draft,
            AgentKind::Opencode,
            &settings,
            home,
            &opencode,
        );

        assert_on(&draft, AgentKind::Opencode, home);
        // An empty opencode draft is the only kind with no source.
        assert!(draft.meta.source.is_none());
        let requests = opencode_requests(home);
        let (request, body) = &requests[0];
        assert_eq!(request, "POST /api/session");
        assert_eq!(body["location"]["directory"], json!(home));
        assert_eq!(
            body["model"],
            json!({"providerID": "opencode", "id": "big"})
        );
        assert_eq!(requests[1].0, "PATCH /api/session/ses_new");
    }

    #[test]
    fn no_opencode_leaves_the_draft_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let store = Store::new(home.join("drafts"));
        let draft = blank(&store, &Settings::default(), home);
        let switch = Switch {
            to: AgentKind::Opencode,
            cwd: draft.meta.cwd.clone(),
            session_dir: draft.session_dir(),
            resolved: Settings::default().resolve(home, home),
            home: home.to_owned(),
            claude_config_dir: None,
        };
        let err = switch
            .session(|| Err("opencode 2 wasn't found".into()))
            .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "can't run opencode: opencode 2 wasn't found"
        );
        assert_eq!(store.load(&draft.id).unwrap().meta, draft.meta);
    }

    #[test]
    fn offers_the_other_available_agents() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let mut meta = blank(&store, &Settings::default(), tmp.path()).meta;
        use AgentKind::*;
        let all = AgentKind::ALL;
        let cases: [(Backend, &[AgentKind], &[AgentKind]); 8] = [
            (Backend::pi("/p"), &all, &[Omp, Claude, Agy, Opencode]),
            (Backend::omp("/o", None), &all, &[Pi, Claude, Agy, Opencode]),
            (Backend::pi("/p"), &[Pi, Opencode], &[Opencode]),
            (Backend::pi("/p"), &[Pi], &[]),
            (Backend::pi("/p"), &[], &[]),
            (
                Backend::Agy(Default::default()),
                &[Opencode, Claude],
                &[Claude, Opencode],
            ),
            (
                Backend::Agy(Default::default()),
                &all,
                &[Pi, Omp, Claude, Opencode],
            ),
            (
                Backend::Opencode(draftmux_storage::OpencodeSession {
                    session_id: "ses_1".into(),
                    fork: None,
                    model: None,
                    selection_model: None,
                }),
                &all,
                &[Pi, Omp, Claude, Agy],
            ),
        ];
        for (backend, available, offered) in cases {
            meta.backend = backend;
            assert_eq!(targets(&meta, available), offered, "{:?}", meta.backend);
        }
        let claude =
            crate::session::claude(&Settings::default().resolve(tmp.path(), tmp.path()), None);
        meta.backend = Backend::Claude(claude);
        assert_eq!(targets(&meta, &all), [Pi, Omp, Agy, Opencode]);

        // A draft that continues a session stays on its agent.
        meta.source = Some(Source::opencode("ses_src"));
        assert_eq!(targets(&meta, &all), []);
    }

    #[test]
    fn confirmation_names_both_agents() {
        assert_eq!(
            confirm(AgentKind::Opencode, AgentKind::Pi),
            (
                "Switch this draft to pi?".to_owned(),
                "pi starts a new conversation; this one with OpenCode isn't carried over. The \
                 draft's text stays as it is."
                    .to_owned()
            )
        );
    }

    #[test]
    fn keys_name_each_agent() {
        for kind in AgentKind::ALL {
            assert_eq!(AgentKind::from_key(kind.key()), Some(kind));
        }
        assert_eq!(AgentKind::from_key("Claude Code"), None);
    }
}
