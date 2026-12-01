//! The sample draft: a normal draft that explains the app, created on the
//! first launch and on request from the empty drafts list. It has no source
//! session, so its session starts empty: on omp when the settings choose
//! omp, else on pi.

use std::path::Path;

use anyhow::Result;
use draftmux_settings::{DraftBackend, Settings};
use draftmux_storage::{Backend, Draft, NewDraft, Store, Target};

use crate::edit::{self, AgentKind};

pub const TITLE: &str = "Welcome to Draftmux";

pub const TEXT: &str = "\
## Welcome to Draftmux

This is a sample draft. Real drafts arrive from your coding agent: run `/draftmux` in Claude Code or `/skill:draftmux` in pi and it opens here with the conversation attached. To write something from scratch, click + beside Drafts for a blank draft.

### Try it on this draft

- Edit this text; the preview on the right follows as you type
- Switch the target to Slack, Rich text or Plain text above the preview
- Select a sentence for quick rewrites
- Ask the agent on the right to *make it shorter*

### When you're done

Copy the message out. With a handed-off draft you can instead tell the agent it's done, and it reads the draft back. Archive this one once you've had a look.
";

/// Whether `store` has never held a draft: no drafts, archived or
/// unreadable, and no sample created before. A store that can't be read
/// counts as used.
pub fn first_launch(store: &Store) -> bool {
    let empty = store
        .scan()
        .is_ok_and(|scan| scan.drafts.is_empty() && scan.errors.is_empty());
    empty && store.sample_created().is_ok_and(|created| !created)
}

/// Creates a sample draft in the home directory with the settings a handoff
/// from there would get, and records that the sample was created.
pub fn create(store: &Store, settings: &Settings, home: &Path) -> Result<Draft> {
    let resolved = settings.resolve(home, home);
    let kind = match resolved.backend.value {
        DraftBackend::Omp => AgentKind::Omp,
        DraftBackend::Pi | DraftBackend::SameAsSource => AgentKind::Pi,
    };
    let new = NewDraft {
        target: Target::Github,
        title: TITLE.to_owned(),
        source: None,
        cwd: home.to_owned(),
        // Replaced by the session's.
        backend: Backend::pi(home),
        note: None,
        summary: None,
        settings: edit::session_settings(kind, &resolved),
        text: TEXT.to_owned(),
        file: None,
    };
    let draft = store.create_with_session(new, |draft| {
        let file = claude_convert::empty(home, &model).write_into(&draft.session_dir())?;
        Ok(Backend::Pi(PiSession {
            agent_dir: pi_agent_dir,
            session_file: Some(file),
        }))
    })?;
    // The draft itself keeps the store from counting as unused.
    if let Err(err) = store.mark_sample_created() {
        eprintln!("draftmux: recording the sample draft: {err:#}");
    }
    Ok(draft)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_on_omp_when_settings_choose_omp() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let profile = home.join(".omp/agent");
        std::fs::create_dir_all(&profile).unwrap();
        let store = Store::new(tmp.path().join("drafts"));
        let mut settings = Settings::default();
        settings.defaults.backend = Some(DraftBackend::Omp);

        let draft = create(&store, &settings, &home).unwrap();
        let omp = draft.meta.omp().expect("not on omp");
        assert_eq!(omp.agent_dir, profile);
        assert_eq!(omp.profile, None);
        assert!(omp.session_file.as_ref().unwrap().is_file());
        assert!(draft.meta.is_sample());
    }
}
