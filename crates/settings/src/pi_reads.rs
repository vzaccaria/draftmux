//! What pi or omp reads in a directory, for the Settings window's
//! read-only panel.
//!
//! pi's is predicted from files and follows pi 1.5.0: project settings are
//! `<dir>/.pi/settings.json`, loaded only when the project is trusted;
//! context files load regardless of trust. A profile extension can still
//! decide trust at runtime, so this is a preview; a running draft's own pi
//! reports the real status.
//!
//! omp 19 has no project trust and reads `<dir>/.omp/config.yml` as
//! project settings. It finds context files through many sources (its own
//! `.omp` folders, `AGENTS.md` and `CLAUDE.md` up the tree, `.claude`,
//! `.agents`, extra names from its settings), so they are read from the
//! system prompt omp reports instead of predicted.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// Entries of `<dir>/.pi/` that make pi ask whether to trust the project.
const TRUST_REQUIRING: [&str; 8] = [
    "settings.json",
    "mcp.json",
    "extensions",
    "skills",
    "prompts",
    "themes",
    "SYSTEM.md",
    "APPEND_SYSTEM.md",
];

/// The context file names pi looks for in each folder; the first found
/// is used.
const CONTEXT_NAMES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiReads {
    pub project_settings: Option<ProjectSettings>,
    pub trust: Trust,
    /// In the order pi loads them: the profile's own, then from the root
    /// down to the directory.
    pub context_files: Vec<ContextFile>,
}

/// `<dir>/.pi/settings.json`, or omp's `<dir>/.omp/config.yml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSettings {
    pub path: PathBuf,
    /// `provider/model`.
    pub model: Option<String>,
    pub thinking: Option<String>,
    /// Why the file couldn't be read.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trust {
    /// Nothing in the project needs trust.
    NotNeeded,
    /// Saved in the profile's `trust.json` for this folder or a parent.
    Trusted { saved_for: PathBuf },
    /// The profile sets `defaultProjectTrust` to `always`.
    TrustedByDefault,
    /// Saved as not trusted for this folder or a parent.
    Untrusted { saved_for: PathBuf },
    /// No decision; pi in RPC mode can't ask, so it skips the project.
    NotDecided,
    /// The profile's `trust.json` couldn't be read; pi fails to start.
    Unreadable(String),
    /// omp, which has no project trust: it always loads the project.
    NoTrust,
}

impl Trust {
    /// Whether pi loads the project's `.pi/` resources.
    pub fn loads_project(&self) -> bool {
        matches!(
            self,
            Trust::Trusted { .. } | Trust::TrustedByDefault | Trust::NoTrust
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFile {
    pub path: PathBuf,
    /// The profile's own file rather than one up the directory tree.
    pub from_profile: bool,
}

/// What pi started in `dir` with `PI_CODING_AGENT_DIR=profile` reads.
pub fn pi_reads(dir: &Path, profile: &Path, home: &Path) -> PiReads {
    let real = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
    let settings_path = dir.join(".pi/settings.json");
    PiReads {
        project_settings: settings_path
            .is_file()
            .then(|| project_settings(settings_path)),
        trust: trust(&real, profile, home),
        context_files: context_files(dir, profile),
    }
}

/// JSON as pi reads its files, after an optional byte order mark.
fn parse_json(bytes: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice(bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(bytes))
}

fn project_settings(path: PathBuf) -> ProjectSettings {
    let parsed = std::fs::read(&path)
        .map_err(|err| err.to_string())
        .and_then(|bytes| parse_json(&bytes).map_err(|err| err.to_string()));
    match parsed {
        Ok(settings) => {
            let string = |key: &str| settings[key].as_str().map(str::to_owned);
            ProjectSettings {
                model: string("defaultModel").map(|model| match string("defaultProvider") {
                    Some(provider) => format!("{provider}/{model}"),
                    None => model,
                }),
                thinking: string("defaultThinkingLevel"),
                path,
                error: None,
            }
        }
        Err(err) => ProjectSettings {
            path,
            model: None,
            thinking: None,
            error: Some(err),
        },
    }
}

fn needs_trust(real: &Path, home: &Path) -> bool {
    let config = real.join(".pi");
    if TRUST_REQUIRING
        .iter()
        .any(|entry| config.join(entry).exists())
    {
        return true;
    }
    let home = home.canonicalize().unwrap_or_else(|_| home.to_owned());
    let user_skills = home.join(".agents/skills");
    real.ancestors().any(|dir| {
        let skills = dir.join(".agents/skills");
        skills != user_skills && skills.exists()
    })
}

fn trust(real: &Path, profile: &Path, home: &Path) -> Trust {
    if !needs_trust(real, home) {
        return Trust::NotNeeded;
    }
    let path = profile.join("trust.json");
    let saved = match std::fs::read(&path) {
        Ok(bytes) => match parse_json(&bytes) {
            Ok(Value::Object(map)) => map,
            Ok(_) => return Trust::Unreadable(format!("{} isn't an object", path.display())),
            Err(err) => return Trust::Unreadable(format!("{}: {err}", path.display())),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(err) => return Trust::Unreadable(format!("{}: {err}", path.display())),
    };
    // The nearest folder with a saved decision; keys are compared exactly.
    for dir in real.ancestors() {
        let key = dir.to_string_lossy();
        match saved.get(key.as_ref()) {
            Some(Value::Bool(true)) => {
                return Trust::Trusted {
                    saved_for: dir.into(),
                };
            }
            Some(Value::Bool(false)) => {
                return Trust::Untrusted {
                    saved_for: dir.into(),
                };
            }
            _ => {}
        }
    }
    let default = std::fs::read(profile.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|settings| settings["defaultProjectTrust"].as_str().map(str::to_owned));
    match default.as_deref() {
        Some("always") => Trust::TrustedByDefault,
        _ => Trust::NotDecided,
    }
}

fn first_context_file(dir: &Path) -> Option<PathBuf> {
    CONTEXT_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

fn context_files(dir: &Path, profile: &Path) -> Vec<ContextFile> {
    let mut files: Vec<ContextFile> = first_context_file(profile)
        .map(|path| ContextFile {
            path,
            from_profile: true,
        })
        .into_iter()
        .collect();
    let mut tree: Vec<PathBuf> = dir.ancestors().filter_map(first_context_file).collect();
    tree.reverse();
    for path in tree {
        if !files.iter().any(|file| file.path == path) {
            files.push(ContextFile {
                path,
                from_profile: false,
            });
        }
    }
    files
}

/// What omp reads in `dir` apart from context files, which
/// [`omp_context_files`] finds in the system prompt omp reports.
pub fn omp_reads(dir: &Path) -> PiReads {
    let settings_path = dir.join(".omp/config.yml");
    PiReads {
        project_settings: settings_path
            .is_file()
            .then(|| omp_project_settings(settings_path)),
        trust: Trust::NoTrust,
        context_files: Vec::new(),
    }
}

/// The context files in a system prompt omp reported for a session
/// (`systemPrompt` in its `get_state`), in the order it lists them: each
/// is a `<file path="…">` block. Files in the `profile` folder count as the
/// profile's own.
pub fn omp_context_files(system_prompt: &[String], profile: &Path) -> Vec<ContextFile> {
    const OPEN: &str = "<file path=\"";
    let mut files: Vec<ContextFile> = Vec::new();
    for part in system_prompt {
        for line in part.lines() {
            let Some(path) = line
                .trim_start()
                .strip_prefix(OPEN)
                .and_then(|rest| rest.strip_suffix("\">"))
            else {
                continue;
            };
            let path = PathBuf::from(path);
            if !files.iter().any(|file| file.path == path) {
                files.push(ContextFile {
                    from_profile: path.starts_with(profile),
                    path,
                });
            }
        }
    }
    files
}

/// `.omp/config.yml`: the `default` model role, written `provider/id` with
/// an optional `:level`, and `defaultThinkingLevel` unless the role names
/// a level.
fn omp_project_settings(path: PathBuf) -> ProjectSettings {
    let parsed = std::fs::read(&path)
        .map_err(|err| err.to_string())
        .and_then(|bytes| {
            serde_yaml_ng::from_slice::<Value>(&bytes).map_err(|err| err.to_string())
        });
    match parsed {
        Ok(config) => {
            let (model, level) = match config["modelRoles"]["default"].as_str() {
                Some(role) => {
                    let (model, level) = split_omp_role(role);
                    (Some(model.to_owned()), level)
                }
                None => (None, None),
            };
            ProjectSettings {
                model,
                thinking: level
                    .or(config["defaultThinkingLevel"].as_str())
                    .map(str::to_owned),
                path,
                error: None,
            }
        }
        Err(err) => ProjectSettings {
            path,
            model: None,
            thinking: None,
            error: Some(err),
        },
    }
}

/// `provider/id:level` → (`provider/id`, `level`). A suffix that isn't a
/// thinking level is part of the ID, as in `ollama-cloud/clef:27b`.
fn split_omp_role(role: &str) -> (&str, Option<&str>) {
    match role.rsplit_once(':') {
        Some((model, level)) if draftmux_pi_rpc::ThinkingLevel::parse(level).is_some() => {
            (model, Some(level))
        }
        _ => (role, None),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        home: PathBuf,
        profile: PathBuf,
        project: PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let profile = home.join(".pi/agent");
        let project = home.join("code/app");
        fs::create_dir_all(&profile).unwrap();
        fs::create_dir_all(project.join(".pi")).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            home,
            profile,
            project,
        }
    }

    fn reads(f: &Fixture) -> PiReads {
        pi_reads(&f.project, &f.profile, &f.home)
    }

    #[test]
    fn project_without_trust_requiring_files_needs_no_trust() {
        let f = fixture();
        let r = reads(&f);
        assert_eq!(r.trust, Trust::NotNeeded);
        assert_eq!(r.project_settings, None);
        // The user's own skills folder doesn't count.
        fs::create_dir_all(f.home.join(".agents/skills")).unwrap();
        assert_eq!(reads(&f).trust, Trust::NotNeeded);
    }

    #[test]
    fn project_settings_follow_the_nearest_saved_decision() {
        let f = fixture();
        fs::write(
            f.project.join(".pi/settings.json"),
            r#"{"defaultProvider":"anthropic","defaultModel":"sonnet","defaultThinkingLevel":"high"}"#,
        )
        .unwrap();
        let r = reads(&f);
        assert_eq!(r.trust, Trust::NotDecided);
        assert!(!r.trust.loads_project());
        let settings = r.project_settings.unwrap();
        assert_eq!(settings.model.as_deref(), Some("anthropic/sonnet"));
        assert_eq!(settings.thinking.as_deref(), Some("high"));

        let code = f.home.join("code");
        let trust = |json: String| fs::write(f.profile.join("trust.json"), json).unwrap();
        trust(serde_json::json!({ code.display().to_string(): true }).to_string());
        assert_eq!(
            reads(&f).trust,
            Trust::Trusted {
                saved_for: code.clone()
            }
        );

        // A nearer decision wins; null entries are skipped.
        trust(
            serde_json::json!({
                code.display().to_string(): true,
                f.project.display().to_string(): false,
            })
            .to_string(),
        );
        assert_eq!(
            reads(&f).trust,
            Trust::Untrusted {
                saved_for: f.project.clone()
            }
        );
        trust(
            serde_json::json!({
                code.display().to_string(): true,
                f.project.display().to_string(): null,
            })
            .to_string(),
        );
        assert!(reads(&f).trust.loads_project());

        trust("[]".into());
        assert!(matches!(reads(&f).trust, Trust::Unreadable(_)));
    }

    #[test]
    fn default_project_trust_always_trusts_undecided_projects() {
        let f = fixture();
        fs::create_dir_all(f.project.join(".pi/extensions")).unwrap();
        fs::write(
            f.profile.join("settings.json"),
            r#"{"defaultProjectTrust":"always"}"#,
        )
        .unwrap();
        assert_eq!(reads(&f).trust, Trust::TrustedByDefault);
    }

    #[test]
    fn project_skills_up_the_tree_need_trust() {
        let f = fixture();
        fs::create_dir_all(f.home.join("code/.agents/skills")).unwrap();
        assert_eq!(reads(&f).trust, Trust::NotDecided);
    }

    #[test]
    fn unparseable_project_settings_are_reported() {
        let f = fixture();
        fs::write(f.project.join(".pi/settings.json"), "{").unwrap();
        assert!(reads(&f).project_settings.unwrap().error.is_some());
    }

    #[test]
    fn context_files_profile_first_then_root_down_one_per_folder() {
        let f = fixture();
        fs::write(f.profile.join("AGENTS.md"), "").unwrap();
        fs::write(f.root.join("CLAUDE.md"), "").unwrap();
        fs::write(f.project.join("CLAUDE.md"), "").unwrap();
        fs::write(f.project.join("AGENTS.md"), "").unwrap();
        let paths: Vec<(PathBuf, bool)> = reads(&f)
            .context_files
            .into_iter()
            .map(|c| (c.path, c.from_profile))
            .collect();
        assert_eq!(
            paths,
            [
                (f.profile.join("AGENTS.md"), true),
                (f.root.join("CLAUDE.md"), false),
                (f.project.join("AGENTS.md"), false),
            ]
        );
    }

    #[test]
    fn omp_needs_no_trust_and_reads_its_config_yml() {
        let f = fixture();
        let r = omp_reads(&f.project);
        assert_eq!(r.trust, Trust::NoTrust);
        assert!(r.trust.loads_project());
        assert_eq!(r.project_settings, None);

        fs::create_dir_all(f.project.join(".omp")).unwrap();
        let config = f.project.join(".omp/config.yml");
        fs::write(
            &config,
            "modelRoles:\n  smol: openai/gpt-6:low\n  default: ollama-cloud/clef:27b:max\n\
             defaultThinkingLevel: auto\n",
        )
        .unwrap();
        let settings = omp_reads(&f.project).project_settings.unwrap();
        assert_eq!(settings.path, config);
        assert_eq!(settings.model.as_deref(), Some("ollama-cloud/clef:27b"));
        assert_eq!(settings.thinking.as_deref(), Some("max"));

        // Without a level on the role, the default level applies.
        fs::write(
            &config,
            "modelRoles:\n  default: ollama-cloud/clef:27b\ndefaultThinkingLevel: auto\n",
        )
        .unwrap();
        let settings = omp_reads(&f.project).project_settings.unwrap();
        assert_eq!(settings.model.as_deref(), Some("ollama-cloud/clef:27b"));
        assert_eq!(settings.thinking.as_deref(), Some("auto"));

        fs::write(&config, "modelRoles: [").unwrap();
        assert!(
            omp_reads(&f.project)
                .project_settings
                .unwrap()
                .error
                .is_some()
        );
    }

    #[test]
    fn omp_context_files_come_from_the_system_prompt() {
        let profile = Path::new("/home/me/.omp/agent");
        // Shaped like omp 19.4.0's `systemPrompt`.
        let prompt = [
            "You are omp.\n<project-context>\n<repo-rules>\nMUST follow these context files:\n\
             <file path=\"/home/me/.omp/agent/AGENTS.md\">\n# Mine\n</file>\n\
             <file path=\"/work/app/AGENTS.md\">\n# App\n<file path=\"/work/app/AGENTS.md\">\n</file>\n\
             </repo-rules>"
                .to_owned(),
            "Tools: read, write".to_owned(),
        ];
        let files: Vec<(PathBuf, bool)> = omp_context_files(&prompt, profile)
            .into_iter()
            .map(|c| (c.path, c.from_profile))
            .collect();
        assert_eq!(
            files,
            [
                (profile.join("AGENTS.md"), true),
                (PathBuf::from("/work/app/AGENTS.md"), false),
            ]
        );
        assert!(omp_context_files(&[], profile).is_empty());
    }
}
