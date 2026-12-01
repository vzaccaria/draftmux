use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ModelRef;
use crate::models::{LIST_TIMEOUT, run};

/// One pi config folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// The folder pi runs with as `PI_CODING_AGENT_DIR`.
    pub dir: PathBuf,
    /// A short name from the folder: `pi` for `~/.pi/agent`, `work` for
    /// `~/.pi-work/agent`.
    pub name: String,
}

/// The profiles to offer: every `<home>/.pi*/agent` folder, `~/.pi/agent`
/// first and the rest by name, then `added` in order. A folder reached
/// through two paths (a symlink) is listed once, under the first.
pub fn detect(home: &Path, added: &[PathBuf]) -> Vec<Profile> {
    let mut found: Vec<(String, PathBuf)> = std::fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let dir = entry.path().join("agent");
            (name.starts_with(".pi") && dir.is_dir()).then_some((name, dir))
        })
        .collect();
    found.sort_by(|(a, _), (b, _)| (a != ".pi", a).cmp(&(b != ".pi", b)));

    let mut profiles: Vec<Profile> = Vec::new();
    let mut seen = Vec::new();
    let candidates = found
        .into_iter()
        .map(|(folder, dir)| (detected_name(&folder), dir))
        .chain(added.iter().map(|dir| (added_name(dir), dir.clone())));
    for (name, dir) in candidates {
        let key = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if !seen.contains(&key) {
            seen.push(key);
            profiles.push(Profile { dir, name });
        }
    }
    profiles
}

/// `.pi` → `pi`, `.pi-work` → `work`.
fn detected_name(folder: &str) -> String {
    let rest = folder[".pi".len()..].trim_start_matches(['-', '_', '.']);
    if rest.is_empty() { "pi" } else { rest }.to_owned()
}

/// The folder's name, or its parent's for pi's usual `<folder>/agent`.
fn added_name(dir: &Path) -> String {
    let named = match dir.file_name() {
        Some(name) if name == "agent" => dir.parent().unwrap_or(dir),
        _ => dir,
    };
    named
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string())
}

/// One omp profile: the default one in `~/.omp/agent` or a named one in
/// `~/.omp/profiles/<name>/agent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpProfile {
    /// The profile's agent folder, where omp keeps its settings and
    /// sessions.
    pub dir: PathBuf,
    /// The name omp takes as `--profile` or `OMP_PROFILE`; none for the
    /// default profile.
    pub name: Option<String>,
}

impl OmpProfile {
    /// Makes `command` run omp with this profile: `OMP_PROFILE` for a named
    /// profile, `PI_CODING_AGENT_DIR` set to the folder for the default
    /// one. Profile variables `command` would otherwise inherit are
    /// removed, since omp prefers a profile name to a folder.
    pub fn set_env(&self, command: &mut Command) {
        command.env_remove("PI_PROFILE");
        match &self.name {
            Some(name) => command
                .env("OMP_PROFILE", name)
                .env_remove("PI_CODING_AGENT_DIR"),
            None => command
                .env("PI_CODING_AGENT_DIR", &self.dir)
                .env_remove("OMP_PROFILE"),
        };
    }
}

/// The omp profiles in `home`: `~/.omp/agent` first, then every
/// `~/.omp/profiles/<name>/agent` by name. Only folders that exist count;
/// omp creates a profile's folder the first time it runs with it.
pub fn detect_omp(home: &Path) -> Vec<OmpProfile> {
    let root = home.join(".omp");
    let mut named: Vec<OmpProfile> = std::fs::read_dir(root.join("profiles"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let dir = entry.path().join("agent");
            dir.is_dir().then_some(OmpProfile {
                dir,
                name: Some(name),
            })
        })
        .collect();
    named.sort_by(|a, b| a.name.cmp(&b.name));
    let default = root.join("agent");
    default
        .is_dir()
        .then_some(OmpProfile {
            dir: default,
            name: None,
        })
        .into_iter()
        .chain(named)
        .collect()
}

/// The folders the user added, in `profiles.json` in Draftmux's
/// configuration directory. Stateless like the drafts store: every call reads the file.
#[derive(Debug, Clone)]
pub struct AddedProfiles {
    path: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
struct AddedFile {
    added: Vec<PathBuf>,
}

impl AddedProfiles {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            path: config_dir.join("profiles.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The added folders; none when the file doesn't exist.
    pub fn load(&self) -> Result<Vec<PathBuf>> {
        Ok(self.read()?.added)
    }

    /// Adds a folder and returns it as stored: a leading `~` expanded and
    /// made absolute without resolving symlinks, as pi does with
    /// `PI_CODING_AGENT_DIR`. Adding a folder twice keeps one entry.
    pub fn add(&self, dir: &Path, home: &Path) -> Result<PathBuf> {
        let dir = match dir.strip_prefix("~") {
            Ok(rest) => home.join(rest),
            Err(_) => dir.to_owned(),
        };
        let dir =
            std::path::absolute(&dir).with_context(|| format!("resolving {}", dir.display()))?;
        if !dir.is_dir() {
            bail!("{} is not a folder", dir.display());
        }
        let mut file = self.read()?;
        if !file.added.contains(&dir) {
            file.added.push(dir.clone());
            let dir_of_file = self.path.parent().expect("profiles.json has a parent");
            std::fs::create_dir_all(dir_of_file)
                .with_context(|| format!("creating {}", dir_of_file.display()))?;
            let json = serde_json::to_vec_pretty(&file).expect("profiles serialize");
            draftmux_storage::write_atomic(&self.path, &json)?;
        }
        Ok(dir)
    }

    fn read(&self) -> Result<AddedFile> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", self.path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(AddedFile::default()),
            Err(err) => Err(err).with_context(|| format!("reading {}", self.path.display())),
        }
    }
}

/// A profile's defaults from its `settings.json`. pi uses them when a
/// session names no model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Defaults {
    pub model: Option<ModelRef>,
    /// A pi thinking level such as `medium`, as written.
    pub thinking_level: Option<String>,
}

impl Defaults {
    /// `defaultProvider` + `defaultModel` and `defaultThinkingLevel` from
    /// `<agent_dir>/settings.json`. A missing file or key is unknown; a file
    /// that doesn't parse is an error.
    pub fn read(agent_dir: &Path) -> Result<Self> {
        let path = agent_dir.join("settings.json");
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let bytes = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes);
        let settings: Value =
            serde_json::from_slice(bytes).with_context(|| format!("parsing {}", path.display()))?;
        let string = |key: &str| settings[key].as_str().map(str::to_owned);
        Ok(Self {
            model: string("defaultProvider")
                .zip(string("defaultModel"))
                .map(|(provider, id)| ModelRef { provider, id }),
            thinking_level: string("defaultThinkingLevel"),
        })
    }

    /// omp's defaults for `profile` in `cwd`, from `omp config list --json`
    /// run there, so settings in the project's `.omp` folder count. The
    /// model is the `default` model role, written `provider/id` with an
    /// optional `:level`; the thinking level is that suffix, or else
    /// `defaultThinkingLevel`. `command` is the omp executable with the
    /// environment to run it in.
    pub fn read_omp(mut command: Command, profile: &OmpProfile, cwd: &Path) -> Result<Self> {
        command.args(["config", "list", "--json"]);
        profile.set_env(&mut command);
        parse_omp_config(&run(command, cwd, "omp config list --json", LIST_TIMEOUT)?)
    }
}

/// Parses `omp config list --json` output (omp 19.4.0): every setting as
/// `{"value": …, "type": …, "description": …}`, without `value` when the
/// setting has none.
fn parse_omp_config(stdout: &str) -> Result<Defaults> {
    let config: Value =
        serde_json::from_str(stdout).context("parsing the output of omp config list --json")?;
    if !config.is_object() {
        bail!("unexpected output from omp config list --json");
    }
    let role = config["modelRoles"]["value"]["default"]
        .as_str()
        .and_then(parse_model_role);
    let default_level = config["defaultThinkingLevel"]["value"].as_str();
    let (model, level) = match role {
        Some((model, level)) => (Some(model), level.or(default_level)),
        None => (None, default_level),
    };
    Ok(Defaults {
        model,
        thinking_level: level.map(str::to_owned),
    })
}

/// The levels omp accepts as a `:level` suffix on a model.
const OMP_THINKING_LEVELS: [&str; 8] = [
    "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
];

/// A model role as omp writes it: `provider/id`, optionally followed by
/// `:level`. A suffix that isn't a thinking level is part of the ID, as in
/// `ollama-cloud/clef:27b`.
fn parse_model_role(role: &str) -> Option<(ModelRef, Option<&str>)> {
    let (base, level) = match role.rsplit_once(':') {
        Some((base, level)) if OMP_THINKING_LEVELS.contains(&level) => (base, Some(level)),
        _ => (role, None),
    };
    let (provider, id) = base.split_once('/')?;
    (!provider.is_empty() && !id.is_empty()).then(|| (ModelRef::new(provider, id), level))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn names(profiles: &[Profile]) -> Vec<&str> {
        profiles.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn detects_pi_folders_with_an_agent_dir() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        for dir in [
            ".pi-work/agent",
            ".pi/agent",
            ".pi-alt/agent",
            ".pinned",
            ".pip",
        ] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::create_dir_all(home.join(".config/agent")).unwrap();
        fs::write(home.join(".pi-file"), "").unwrap();

        let profiles = detect(home, &[]);
        assert_eq!(names(&profiles), ["pi", "alt", "work"]);
        assert_eq!(profiles[0].dir, home.join(".pi/agent"));
    }

    #[cfg(unix)]
    #[test]
    fn added_folders_follow_and_duplicates_are_dropped() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        fs::create_dir_all(home.join(".pi/agent")).unwrap();
        fs::create_dir_all(home.join("profiles/team/agent")).unwrap();
        fs::create_dir_all(home.join("custom")).unwrap();
        std::os::unix::fs::symlink(home.join(".pi/agent"), home.join("link")).unwrap();

        let added = [
            home.join("profiles/team/agent"),
            home.join("link"),
            home.join("custom"),
            home.join("custom"),
        ];
        let profiles = detect(home, &added);
        assert_eq!(names(&profiles), ["pi", "team", "custom"]);
    }

    #[test]
    fn added_profiles_round_trip() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        fs::create_dir_all(home.join("work/agent")).unwrap();
        let store = AddedProfiles::new(&home.join("data"));
        assert!(store.load().unwrap().is_empty());

        let dir = store.add(Path::new("~/work/agent"), home).unwrap();
        assert_eq!(dir, home.join("work/agent"));
        store.add(&home.join("work/agent"), home).unwrap();
        assert_eq!(store.load().unwrap(), [home.join("work/agent")]);

        assert!(store.add(&home.join("missing"), home).is_err());
        assert_eq!(store.load().unwrap().len(), 1);
    }

    #[test]
    fn defaults_from_settings() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Defaults::read(dir.path()).unwrap(), Defaults::default());

        let settings = dir.path().join("settings.json");
        fs::write(
            &settings,
            "\u{feff}{\"defaultProvider\":\"openai\",\"defaultModel\":\"gpt-6\",\"defaultThinkingLevel\":\"low\"}",
        )
        .unwrap();
        assert_eq!(
            Defaults::read(dir.path()).unwrap(),
            Defaults {
                model: Some(ModelRef::new("openai", "gpt-6")),
                thinking_level: Some("low".into()),
            }
        );

        fs::write(&settings, "{\"defaultModel\":\"gpt-6\"}").unwrap();
        assert_eq!(Defaults::read(dir.path()).unwrap(), Defaults::default());

        fs::write(&settings, "{\"defaultModel\":").unwrap();
        assert!(Defaults::read(dir.path()).is_err());
    }

    #[test]
    fn detects_omp_profiles_by_folder() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        for dir in [
            ".omp/agent",
            ".omp/profiles/work/agent",
            ".omp/profiles/alt/agent",
            ".omp/profiles/empty",
        ] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::write(home.join(".omp/profiles/file"), "").unwrap();

        assert_eq!(
            detect_omp(home),
            [
                OmpProfile {
                    dir: home.join(".omp/agent"),
                    name: None,
                },
                OmpProfile {
                    dir: home.join(".omp/profiles/alt/agent"),
                    name: Some("alt".into()),
                },
                OmpProfile {
                    dir: home.join(".omp/profiles/work/agent"),
                    name: Some("work".into()),
                },
            ]
        );

        fs::remove_dir(home.join(".omp/agent")).unwrap();
        let names: Vec<_> = detect_omp(home).into_iter().map(|p| p.name).collect();
        assert_eq!(names, [Some("alt".into()), Some("work".into())]);

        assert!(detect_omp(&home.join("missing")).is_empty());
    }

    /// Captured from omp 19.4.0, trimmed to a few settings.
    const OMP_CONFIG: &str = include_str!("../tests/fixtures/omp-config-list.json");

    #[test]
    fn omp_defaults_from_config_list() {
        assert_eq!(
            parse_omp_config(OMP_CONFIG).unwrap(),
            Defaults {
                model: Some(ModelRef::new("anthropic", "claude-opus-5-5")),
                thinking_level: Some("low".into()),
            }
        );

        let config = r#"{
            "modelRoles": {"value": {"default": "ollama-cloud/clef:27b"}, "type": "record"},
            "defaultThinkingLevel": {"value": "high", "type": "enum"}
        }"#;
        assert_eq!(
            parse_omp_config(config).unwrap(),
            Defaults {
                model: Some(ModelRef::new("ollama-cloud", "clef:27b")),
                thinking_level: Some("high".into()),
            }
        );

        let config = r#"{
            "modelRoles": {"value": {}, "type": "record"},
            "defaultThinkingLevel": {"type": "enum"}
        }"#;
        assert_eq!(parse_omp_config(config).unwrap(), Defaults::default());

        assert!(parse_omp_config("").is_err());
        assert!(parse_omp_config("[]").is_err());
    }

    #[test]
    fn model_roles_split_off_a_thinking_level() {
        let role = |text| parse_model_role(text).map(|(m, l)| (m.to_string(), l));
        assert_eq!(
            role("ollama-cloud/clef:27b:max"),
            Some(("ollama-cloud/clef:27b".into(), Some("max")))
        );
        assert_eq!(
            role("openai-codex/gpt-6-astra"),
            Some(("openai-codex/gpt-6-astra".into(), None))
        );
        assert_eq!(
            role("openrouter/z-ai/glm-5:auto"),
            Some(("openrouter/z-ai/glm-5".into(), Some("auto")))
        );
        assert_eq!(role("claude-opus:high"), None);
        assert_eq!(role("/id"), None);
        assert_eq!(role("provider/:low"), None);
    }

    #[cfg(unix)]
    #[test]
    fn reads_omp_defaults_in_the_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/omp-config-list.json");
        let script = format!(
            r#"[ "$1 $2 $3" = "config list --json" ] || exit 3
[ "$PWD" = "{cwd}" ] || exit 5
[ "$OMP_PROFILE" = work ] || exit 6
cat '{fixture}'"#,
            cwd = dir.path().canonicalize().unwrap().display(),
            fixture = fixture.display(),
        );
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script).arg("omp");
        let profile = OmpProfile {
            dir: dir.path().join("agent"),
            name: Some("work".into()),
        };
        let defaults = Defaults::read_omp(command, &profile, dir.path()).unwrap();
        assert_eq!(
            defaults.model,
            Some(ModelRef::new("anthropic", "claude-opus-5-5"))
        );
    }
}
