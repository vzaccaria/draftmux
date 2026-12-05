//! Finds the agent session `draftmux` was called from, through the
//! environment pi, omp, Claude Code, opencode and Antigravity give their
//! shell commands.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

/// The calling session.
#[derive(Debug, PartialEq, Eq)]
pub enum Here {
    /// A session file, and the backend it hints a draft should run on.
    File { file: PathBuf, hint: Hint },
    /// An opencode session, by ID, as opencode's shell sets
    /// `OPENCODE_SESSION_ID`.
    Opencode(String),
    /// An Antigravity conversation, by ID, as agy's shell sets
    /// `ANTIGRAVITY_CONVERSATION_ID`.
    Agy(String),
}

/// Which agent and profile continue the calling session.
#[derive(Debug, PartialEq, Eq)]
pub enum Hint {
    /// Nothing to add; `open` picks the backend from the file and settings.
    None,
    /// omp, in this profile name when given.
    Omp(Option<String>),
    /// pi, in this agent dir.
    Pi(PathBuf),
}

/// The calling session, from the process environment.
pub fn current() -> Result<Here> {
    let home = std::env::home_dir().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    detect(&|name| std::env::var_os(name), &home)
}

/// The calling session, from `env` and `home`. Empty variables count as
/// unset.
pub fn detect(env: &dyn Fn(&str) -> Option<OsString>, home: &Path) -> Result<Here> {
    let var = |name: &str| env(name).filter(|value| !value.is_empty());
    if let Some(draft) = var("DRAFTMUX_DRAFT_PATH") {
        bail!(
            "this session is already a Draftmux draft; edit {} directly",
            Path::new(&draft).display()
        );
    }
    let id = |name: &str| var(name).map(|id| id.to_string_lossy().into_owned());
    if let Some(id) = id("OPENCODE_SESSION_ID") {
        return Ok(Here::Opencode(id));
    }
    if let Some(id) = id("ANTIGRAVITY_CONVERSATION_ID") {
        return Ok(Here::Agy(id));
    }
    let file = if var("PI_SESSION_ID").is_some() {
        var("PI_SESSION_FILE").map(PathBuf::from)
    } else if let Some(id) = var("CLAUDE_CODE_SESSION_ID") {
        let config = var("CLAUDE_CONFIG_DIR").map_or_else(|| home.join(".claude"), PathBuf::from);
        claude_transcript(&config.join("projects"), &id)
    } else if var("PI_CODING_AGENT").is_some_and(|value| value == "true") {
        bail!(
            "pi didn't set PI_SESSION_ID for bash; a pi extension that replaces the bash tool \
             may not pass it through"
        );
    } else {
        None
    };
    let Some(file) = file.filter(|file| file.is_file()) else {
        bail!("can't find this session's file");
    };
    let hint = if let Ok(rest) = file.strip_prefix(home.join(".omp/profiles")) {
        let mut parts = rest.components();
        match (parts.next(), parts.next()) {
            (Some(name), Some(agent)) if agent.as_os_str() == "agent" => {
                Hint::Omp(Some(name.as_os_str().to_string_lossy().into_owned()))
            }
            _ => Hint::Omp(None),
        }
    } else if file.starts_with(home.join(".omp")) {
        Hint::Omp(None)
    } else if var("OMPCODE").is_some() {
        Hint::Omp(var("OMP_PROFILE").map(|p| p.to_string_lossy().into_owned()))
    } else if let Some(dir) = var("PI_CODING_AGENT_DIR") {
        Hint::Pi(PathBuf::from(dir))
    } else {
        Hint::None
    };
    Ok(Here::File { file, hint })
}

/// `<projects>/*/<id>.jsonl`, the first that exists.
fn claude_transcript(projects: &Path, id: &OsString) -> Option<PathBuf> {
    let mut name = id.clone();
    name.push(".jsonl");
    std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(&name))
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    impl Here {
        fn hint(&self) -> &Hint {
            match self {
                Here::File { hint, .. } => hint,
                other => panic!("not a session file: {other:?}"),
            }
        }

        fn file(&self) -> &Path {
            match self {
                Here::File { file, .. } => file,
                other => panic!("not a session file: {other:?}"),
            }
        }
    }

    fn run(home: &Path, vars: &[(&str, &Path)]) -> Result<Here> {
        let map: HashMap<String, OsString> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.as_os_str().to_owned()))
            .collect();
        detect(&|name| map.get(name).cloned(), home)
    }

    fn touch(path: &Path) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
        path.to_owned()
    }

    #[test]
    fn draft_session_refuses() {
        let home = tempfile::tempdir().unwrap();
        let file = touch(&home.path().join("s.jsonl"));
        let err = run(
            home.path(),
            &[
                ("DRAFTMUX_DRAFT_PATH", Path::new("/d/draft.md")),
                ("PI_SESSION_ID", Path::new("x")),
                ("PI_SESSION_FILE", &file),
            ],
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "this session is already a Draftmux draft; edit /d/draft.md directly"
        );
    }

    #[test]
    fn pi_session_with_agent_dir() {
        let home = tempfile::tempdir().unwrap();
        let file = touch(&home.path().join("work/sessions/s.jsonl"));
        let here = run(
            home.path(),
            &[
                ("PI_SESSION_ID", Path::new("x")),
                ("PI_SESSION_FILE", &file),
                ("PI_CODING_AGENT_DIR", Path::new("/p/work")),
                ("CLAUDE_CODE_SESSION_ID", Path::new("ignored")),
            ],
        )
        .unwrap();
        assert_eq!(
            here,
            Here::File {
                file,
                hint: Hint::Pi("/p/work".into())
            }
        );
    }

    #[test]
    fn omp_profile_from_path_wins_over_env() {
        let home = tempfile::tempdir().unwrap();
        let file = touch(
            &home
                .path()
                .join(".omp/profiles/work/agent/sessions/a/s.jsonl"),
        );
        let here = run(
            home.path(),
            &[
                ("PI_SESSION_ID", Path::new("x")),
                ("PI_SESSION_FILE", &file),
                ("OMPCODE", Path::new("1")),
                ("OMP_PROFILE", Path::new("other")),
            ],
        )
        .unwrap();
        assert_eq!(*here.hint(), Hint::Omp(Some("work".into())));
        let file = touch(&home.path().join(".omp/agent/sessions/a/s.jsonl"));
        let here = run(
            home.path(),
            &[
                ("PI_SESSION_ID", Path::new("x")),
                ("PI_SESSION_FILE", &file),
            ],
        )
        .unwrap();
        assert_eq!(*here.hint(), Hint::Omp(None));
    }

    #[test]
    fn ompcode_elsewhere_uses_omp_profile() {
        let home = tempfile::tempdir().unwrap();
        let file = touch(&home.path().join("x/s.jsonl"));
        let here = run(
            home.path(),
            &[
                ("PI_SESSION_ID", Path::new("x")),
                ("PI_SESSION_FILE", &file),
                ("OMPCODE", Path::new("1")),
                ("OMP_PROFILE", Path::new("work")),
                ("PI_CODING_AGENT_DIR", Path::new("/p")),
            ],
        )
        .unwrap();
        assert_eq!(*here.hint(), Hint::Omp(Some("work".into())));
    }

    #[test]
    fn claude_transcript_in_config_dir() {
        let home = tempfile::tempdir().unwrap();
        let file = touch(&home.path().join(".claude/projects/-a-b/abc.jsonl"));
        let here = run(home.path(), &[("CLAUDE_CODE_SESSION_ID", Path::new("abc"))]).unwrap();
        assert_eq!(
            here,
            Here::File {
                file,
                hint: Hint::None
            }
        );
        let config = home.path().join("cfg");
        let file = touch(&config.join("projects/-c/abc.jsonl"));
        let here = run(
            home.path(),
            &[
                ("CLAUDE_CODE_SESSION_ID", Path::new("abc")),
                ("CLAUDE_CONFIG_DIR", &config),
            ],
        )
        .unwrap();
        assert_eq!(here.file(), file);
    }

    #[test]
    fn opencode_and_antigravity_name_their_sessions_by_id() {
        let home = tempfile::tempdir().unwrap();
        let file = touch(&home.path().join("s.jsonl"));
        let pi = [
            ("PI_SESSION_ID", Path::new("x")),
            ("PI_SESSION_FILE", &file),
        ];
        let with = |name, id| {
            let mut vars = pi.to_vec();
            vars.push((name, Path::new(id)));
            run(home.path(), &vars).unwrap()
        };
        assert_eq!(
            with("OPENCODE_SESSION_ID", "ses_a"),
            Here::Opencode("ses_a".into())
        );
        assert_eq!(
            with("ANTIGRAVITY_CONVERSATION_ID", "conv-1"),
            Here::Agy("conv-1".into())
        );
        // A draft's own session still refuses.
        let err = run(
            home.path(),
            &[
                ("DRAFTMUX_DRAFT_PATH", Path::new("/d/draft.md")),
                ("OPENCODE_SESSION_ID", Path::new("ses_a")),
            ],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("already a Draftmux draft"),
            "{err}"
        );
    }

    #[test]
    fn pi_without_session_id_explains() {
        let home = tempfile::tempdir().unwrap();
        let err = run(home.path(), &[("PI_CODING_AGENT", Path::new("true"))]).unwrap_err();
        assert!(err.to_string().contains("PI_SESSION_ID"), "{err}");
    }

    #[test]
    fn missing_file_fails() {
        let home = tempfile::tempdir().unwrap();
        for vars in [
            vec![
                ("PI_SESSION_ID", Path::new("x")),
                ("PI_SESSION_FILE", Path::new("/nonexistent/s.jsonl")),
            ],
            vec![("CLAUDE_CODE_SESSION_ID", Path::new("nope"))],
            vec![],
        ] {
            let err = run(home.path(), &vars).unwrap_err();
            assert_eq!(err.to_string(), "can't find this session's file");
        }
    }
}
