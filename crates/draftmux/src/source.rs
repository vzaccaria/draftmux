//! Reading a handed-off session file: its format, working directory and the
//! pi or omp profile it belongs to.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use draftmux_pi_profiles::OmpProfile;
use draftmux_storage::SourceKind;
use serde_json::Value;

/// What `draftmux open` records about the source session.
#[derive(Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub kind: SourceKind,
    pub cwd: PathBuf,
}

/// pi and omp files start with a `{"type":"session","version":…}` header
/// holding the cwd; omp keeps a `{"type":"title"}` line ahead of it, which
/// it rewrites in place. A session is omp's when it has that line or lives
/// in one of the user's omp profiles (`home`), since omp writes the title
/// only once it has one. Nothing after the header is read, so entry types
/// only omp writes (`session_activation`, `credential_pin`, …) don't
/// matter. Claude Code lines carry `uuid` and `sessionId`, often after
/// bookkeeping lines that don't; the latest `cwd` wins. Unparseable lines
/// are skipped, since the source session may be mid-write.
pub fn inspect(path: &Path, home: &Path) -> Result<SessionInfo> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut claude = false;
    let mut cwd = None;
    let mut first = true;
    let mut titled = false;
    // Byte lines, so a final line cut off mid-character is skipped like any
    // other unparseable line.
    for line in BufReader::new(file).split(b'\n') {
        let line = line.with_context(|| format!("reading {}", path.display()))?;
        if line.trim_ascii().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            first = false;
            continue;
        };
        if first && value["type"] == "title" {
            titled = true;
            continue;
        }
        if std::mem::take(&mut first) && value["type"] == "session" {
            let kind = if titled || in_omp_profile(path, home) {
                SourceKind::Omp
            } else {
                SourceKind::Pi
            };
            return session_header(&value, path, kind);
        }
        claude |= value.get("uuid").is_some() && value.get("sessionId").is_some();
        if let Some(dir) = value["cwd"].as_str() {
            cwd = Some(PathBuf::from(dir));
        }
    }
    if !claude {
        bail!(
            "{} is neither a pi or omp session nor a Claude Code transcript",
            path.display()
        );
    }
    let cwd = cwd.with_context(|| format!("{} records no working directory", path.display()))?;
    Ok(SessionInfo {
        kind: SourceKind::Claude,
        cwd,
    })
}

/// Whether `path` is in one of the omp profiles in `home`.
fn in_omp_profile(path: &Path, home: &Path) -> bool {
    draftmux_pi_profiles::detect_omp(home)
        .iter()
        .any(|profile| path.starts_with(&profile.dir))
}

/// pi's `--fork` copies entries unmigrated while stamping v3, so older
/// sessions are refused.
fn session_header(header: &Value, path: &Path, kind: SourceKind) -> Result<SessionInfo> {
    let version = header["version"].as_u64().unwrap_or(1);
    if version < 3 {
        let agent = match kind {
            SourceKind::Omp => "omp",
            _ => "pi",
        };
        bail!(
            "{} is a version {version} {agent} session; Draftmux needs version 3 or later \
             (open it once in a current {agent} to migrate it)",
            path.display()
        );
    }
    let cwd = header["cwd"]
        .as_str()
        .with_context(|| format!("{} has no cwd in its session header", path.display()))?;
    Ok(SessionInfo {
        kind,
        cwd: cwd.into(),
    })
}

/// Profile pinning: the `--pi-agent-dir` flag, else the profile a pi session
/// file lives in (`<profile>/sessions/<cwd slug>/<file>`), else the profile
/// the directory settings give (`settings`) if it is a folder, else the
/// default profile.
/// `source` is absolute, or empty for a source without a file; paths are
/// made absolute without resolving symlinks, like the recorded source path.
pub fn resolve_profile(
    flag: Option<&Path>,
    source: &Path,
    kind: SourceKind,
    settings: Option<&Path>,
    home: &Path,
) -> Result<PathBuf> {
    if let Some(dir) = flag {
        // pi expands `~` in PI_CODING_AGENT_DIR, so the flag may carry it.
        let dir = draftmux_settings::expand_home(dir, home);
        let dir = std::path::absolute(&dir)
            .with_context(|| format!("resolving pi agent dir {}", dir.display()))?;
        if !dir.is_dir() {
            bail!("pi agent dir {} is not a directory", dir.display());
        }
        return Ok(dir);
    }
    if kind == SourceKind::Pi
        && let Some(sessions) = source.parent().and_then(Path::parent)
        && sessions.file_name().is_some_and(|name| name == "sessions")
        && let Some(profile) = sessions.parent()
    {
        return Ok(profile.to_owned());
    }
    Ok(settings_profile(settings, home))
}

/// The profile the directory settings give (`settings`) if it is a folder,
/// else the default profile.
pub fn settings_profile(settings: Option<&Path>, home: &Path) -> PathBuf {
    if let Some(dir) = settings {
        if dir.is_dir() {
            return dir.to_owned();
        }
        eprintln!(
            "draftmux: profile {} from settings is not a directory; using the default",
            dir.display()
        );
    }
    draftmux_settings::default_profile(home)
}

/// The omp profile a draft on omp runs in: the `--omp-profile` flag, else
/// the profile that wrote `omp_source`, the omp session the draft
/// continues, else the profile the directory settings give (`settings`).
/// The flag is a profile name (`~/.omp/profiles/<name>/agent`) or, when it
/// has more than one component or starts with `~`, a profile's agent
/// folder. An omp source in no profile's sessions folder falls back to the
/// settings.
pub fn resolve_omp_profile(
    flag: Option<&Path>,
    omp_source: Option<&Path>,
    settings: Option<&Path>,
    home: &Path,
) -> Result<OmpProfile> {
    let profiles = draftmux_pi_profiles::detect_omp(home);
    if let Some(flag) = flag {
        if let Some(name) = profile_name(flag) {
            return profiles
                .into_iter()
                .find(|profile| profile.name.as_deref() == Some(name))
                .with_context(|| {
                    format!(
                        "omp has no profile named {name}; run `omp --profile {name}` once to \
                         create it, or pass the profile's agent folder"
                    )
                });
        }
        let dir = draftmux_settings::expand_home(flag, home);
        let dir = std::path::absolute(&dir)
            .with_context(|| format!("resolving omp profile {}", dir.display()))?;
        if !dir.is_dir() {
            bail!("omp profile {} is not a directory", dir.display());
        }
        return Ok(omp_profile_at(dir, profiles));
    }
    if let Some(source) = omp_source {
        if let Some(profile) = profiles
            .iter()
            .find(|profile| source.starts_with(profile.dir.join("sessions")))
        {
            return Ok(profile.clone());
        }
        // A profile run with `PI_CODING_AGENT_DIR` from a folder of its own:
        // `<profile>/sessions/<cwd slug>/<file>`.
        if let Some(dir) = source
            .parent()
            .and_then(Path::parent)
            .filter(|sessions| sessions.file_name().is_some_and(|name| name == "sessions"))
            .and_then(Path::parent)
        {
            return Ok(OmpProfile {
                dir: dir.to_owned(),
                name: None,
            });
        }
    }
    Ok(settings_omp_profile(settings, home))
}

/// The omp profile the directory settings give (`settings`) if it is a
/// folder, else omp's default profile. A folder of one of the user's named
/// profiles runs as that profile.
pub fn settings_omp_profile(settings: Option<&Path>, home: &Path) -> OmpProfile {
    let dir = match settings {
        Some(dir) if dir.is_dir() => dir.to_owned(),
        Some(dir) => {
            eprintln!(
                "draftmux: omp profile {} from settings is not a directory; using the default",
                dir.display()
            );
            draftmux_settings::default_omp_profile(home)
        }
        None => draftmux_settings::default_omp_profile(home),
    };
    omp_profile_at(dir, draftmux_pi_profiles::detect_omp(home))
}

/// The profile among `profiles` whose agent folder is `dir`, else an
/// unnamed one run with `PI_CODING_AGENT_DIR`.
fn omp_profile_at(dir: PathBuf, profiles: Vec<OmpProfile>) -> OmpProfile {
    profiles
        .into_iter()
        .find(|profile| profile.dir == dir)
        .unwrap_or(OmpProfile { dir, name: None })
}

/// `flag` as an omp profile name: a single plain component, not `~`.
fn profile_name(flag: &Path) -> Option<&str> {
    let mut components = flag.components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(name)), None) if name != "~" => name.to_str(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn write(dir: &Path, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn detects_pi_header_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "s.jsonl",
            concat!(
                r#"{"type":"session","version":3,"id":"x","timestamp":"t","cwd":"/repo"}"#,
                "\n",
                r#"{"type":"message","id":"a","parentId":null,"cwd":"/elsewhere"}"#,
                "\n",
            ),
        );
        let info = inspect(&path, dir.path()).unwrap();
        assert_eq!(info.kind, SourceKind::Pi);
        assert_eq!(info.cwd, Path::new("/repo"));
    }

    #[test]
    fn rejects_pre_v3_pi_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let v2 = write(
            dir.path(),
            "v2.jsonl",
            r#"{"type":"session","version":2,"cwd":"/r"}"#,
        );
        let v1 = write(dir.path(), "v1.jsonl", r#"{"type":"session","cwd":"/r"}"#);
        for path in [v2, v1] {
            let err = inspect(&path, dir.path()).unwrap_err().to_string();
            assert!(err.contains("needs version 3"), "{err}");
        }
    }

    #[test]
    fn detects_claude_after_bookkeeping_with_latest_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "c.jsonl",
            concat!(
                r#"{"type":"last-prompt","sessionId":"s"}"#,
                "\n",
                r#"{"type":"user","uuid":"1","parentUuid":null,"sessionId":"s","cwd":"/a"}"#,
                "\n\n",
                r#"{"type":"assistant","uuid":"2","parentUuid":"1","sessionId":"s","cwd":"/b"}"#,
                "\n",
                r#"{"type":"assistant","uuid":"3","par"#,
            ),
        );
        let info = inspect(&path, dir.path()).unwrap();
        assert_eq!(info.kind, SourceKind::Claude);
        assert_eq!(info.cwd, Path::new("/b"));
    }

    #[test]
    fn skips_tail_cut_off_mid_character() {
        let dir = tempfile::tempdir().unwrap();
        let mut contents = br#"{"type":"user","uuid":"1","sessionId":"s","cwd":"/a"}"#.to_vec();
        contents.extend_from_slice(b"\n{\"type\":\"assistant\",\"text\":\"\xe2\x82");
        let path = write(dir.path(), "c.jsonl", contents);
        assert_eq!(inspect(&path, dir.path()).unwrap().cwd, Path::new("/a"));
    }

    #[test]
    fn rejects_unknown_files() {
        let dir = tempfile::tempdir().unwrap();
        let empty = write(dir.path(), "empty.jsonl", "");
        let other = write(dir.path(), "other.jsonl", "{\"a\":1}\nnot json\n");
        let no_cwd = write(
            dir.path(),
            "nocwd.jsonl",
            r#"{"type":"user","uuid":"1","sessionId":"s"}"#,
        );
        for path in [empty, other, no_cwd] {
            assert!(
                inspect(&path, dir.path()).is_err(),
                "{} accepted",
                path.display()
            );
        }
    }

    /// The start of a real omp 19.4.0 session, contents stripped: the title
    /// line omp rewrites in place, the header and entries pi doesn't write.
    const OMP_SESSION: &str = concat!(
        r#"{"type":"title","v":1,"title":"Fix the parser","source":"auto","updatedAt":"2026-12-01T18:24:55.349Z","pad":"    "}"#,
        "\n",
        r#"{"type":"session","version":3,"id":"01a232d0-ff3b-708f-8c13-7aa244714942","timestamp":"2026-12-01T18:14:47.355Z","cwd":"/repo"}"#,
        "\n",
        r#"{"type":"model_change","id":"15ded7ae","parentId":null,"timestamp":"2026-12-01T18:14:47.392Z","runtime":{"version":"19.4.0"},"model":"anthropic/claude-opus-5-5","resolvedModelIsFallback":false}"#,
        "\n",
        r#"{"type":"thinking_level_change","id":"871798c3","parentId":"15ded7ae","timestamp":"2026-12-01T18:14:47.392Z","runtime":{"version":"19.4.0"},"thinkingLevel":"low","configured":null}"#,
        "\n",
        r#"{"type":"custom","customType":"session_activation","id":"affa3ab2","parentId":"871798c3","timestamp":"2026-12-01T18:14:47.396Z","runtime":{"version":"19.4.0"}}"#,
        "\n",
        r#"{"type":"credential_pin","id":"b41fd787","parentId":"affa3ab2","timestamp":"2026-12-01T18:24:54.510Z","runtime":{"version":"19.4.0"},"provider":"anthropic","hash":"075e"}"#,
        "\n",
    );

    /// `OMP_SESSION` without its title line, as omp writes a session before
    /// it has a title.
    fn untitled_omp_session() -> &'static str {
        &OMP_SESSION[OMP_SESSION.find('\n').unwrap() + 1..]
    }

    #[test]
    fn detects_omp_by_its_title_line_anywhere() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "s.jsonl", OMP_SESSION);
        let info = inspect(&path, dir.path()).unwrap();
        assert_eq!(info.kind, SourceKind::Omp);
        assert_eq!(info.cwd, Path::new("/repo"));
    }

    #[test]
    fn detects_an_untitled_omp_session_by_its_profile() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        for (profile, kind) in [
            (".omp/agent", SourceKind::Omp),
            (".omp/profiles/work/agent", SourceKind::Omp),
            (".pi/agent", SourceKind::Pi),
        ] {
            let sessions = home.join(profile).join("sessions/-repo-");
            fs::create_dir_all(&sessions).unwrap();
            let path = write(&sessions, "s.jsonl", untitled_omp_session());
            let info = inspect(&path, home).unwrap();
            assert_eq!((info.kind, info.cwd.as_path()), (kind, Path::new("/repo")));
        }
    }

    #[test]
    fn omp_profile_flag_takes_a_name_or_a_folder() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let work = home.join(".omp/profiles/work/agent");
        let custom = home.join("custom-omp");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&custom).unwrap();
        let resolve = |flag: &str| resolve_omp_profile(Some(Path::new(flag)), None, None, home);
        let named = OmpProfile {
            dir: work.clone(),
            name: Some("work".into()),
        };

        assert_eq!(resolve("work").unwrap(), named);
        assert_eq!(resolve("~/.omp/profiles/work/agent").unwrap(), named);
        assert_eq!(
            resolve(custom.to_str().unwrap()).unwrap(),
            OmpProfile {
                dir: custom,
                name: None
            }
        );
        let err = resolve("missing").unwrap_err().to_string();
        assert!(err.contains("no profile named missing"), "{err}");
        assert!(resolve("~/missing").is_err());
    }

    #[test]
    fn omp_profile_falls_back_to_session_location_then_settings_then_default() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let work = home.join(".omp/profiles/work/agent");
        let settings = home.join("settings-omp");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&settings).unwrap();
        let resolve = |source: &str, settings: Option<&Path>| {
            resolve_omp_profile(None, Some(Path::new(source)), settings, home).unwrap()
        };

        let in_work = work.join("sessions/-repo-/s.jsonl");
        assert_eq!(
            resolve(in_work.to_str().unwrap(), Some(&settings)),
            OmpProfile {
                dir: work.clone(),
                name: Some("work".into())
            }
        );
        assert_eq!(
            resolve("/elsewhere/agent/sessions/-repo-/s.jsonl", None),
            OmpProfile {
                dir: "/elsewhere/agent".into(),
                name: None
            }
        );
        // A session outside any sessions folder, such as a copy.
        assert_eq!(resolve("/tmp/s.jsonl", Some(&settings)).dir, settings);
        let default = OmpProfile {
            dir: home.join(".omp/agent"),
            name: None,
        };
        assert_eq!(resolve("/tmp/s.jsonl", None), default);
        let missing = home.join("missing");
        assert_eq!(resolve("/tmp/s.jsonl", Some(&missing)), default);
        // A settings folder that is a named profile runs as that profile.
        assert_eq!(
            settings_omp_profile(Some(&work), home).name.as_deref(),
            Some("work")
        );
    }

    #[test]
    fn profile_flag_expands_tilde_and_must_exist() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        fs::create_dir_all(home.join(".pi-work/agent")).unwrap();
        let source = Path::new("/x/sessions/slug/s.jsonl");

        let flag = Path::new("~/.pi-work/agent");
        let settings = Some(Path::new("/settings/agent"));
        let profile = resolve_profile(Some(flag), source, SourceKind::Pi, settings, home).unwrap();
        assert_eq!(profile, home.join(".pi-work/agent"));

        let missing = home.join("missing");
        assert!(resolve_profile(Some(&missing), source, SourceKind::Pi, None, home).is_err());
    }

    #[test]
    fn profile_falls_back_to_session_location_then_settings_then_default() {
        let dir = tempfile::tempdir().unwrap();
        let settings_profile = dir.path().join("settings/agent");
        fs::create_dir_all(&settings_profile).unwrap();
        let home = Path::new("/home/me");
        let settings = Some(settings_profile.as_path());
        let pi = Path::new("/p/.pi-work/agent/sessions/--repo--/s.jsonl");
        assert_eq!(
            resolve_profile(None, pi, SourceKind::Pi, settings, home).unwrap(),
            Path::new("/p/.pi-work/agent")
        );

        let custom = Path::new("/tmp/elsewhere/s.jsonl");
        let claude = Path::new("/home/me/.claude/projects/sessions/s.jsonl");
        for (source, kind) in [(custom, SourceKind::Pi), (claude, SourceKind::Claude)] {
            assert_eq!(
                resolve_profile(None, source, kind, settings, home).unwrap(),
                settings_profile
            );
            assert_eq!(
                resolve_profile(None, source, kind, None, home).unwrap(),
                Path::new("/home/me/.pi/agent")
            );
            // A profile folder that's gone falls back to the default.
            let missing = Some(Path::new("/settings/missing"));
            assert_eq!(
                resolve_profile(None, source, kind, missing, home).unwrap(),
                Path::new("/home/me/.pi/agent")
            );
        }
    }
}
