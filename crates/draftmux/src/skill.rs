//! `draftmux skill`: prints the agent skill's instructions, and installs the
//! stub skill that loads them, so the instructions always match the installed
//! binary.

use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::symlink as link_dir;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use draftmux_pi_profiles::{AddedProfiles, Profile, detect, detect_omp};
use draftmux_settings::{DraftBackend, Handoff, tilde_path};

/// The instructions the agent follows, printed by `draftmux skill`.
const BODY: &str = include_str!("skill.md");
/// The SKILL.md that agents load: frontmatter plus a body that runs
/// `draftmux skill`.
const STUB: &str = include_str!("../../../skills/draftmux/SKILL.md");
const NAME: &str = "draftmux";
/// The line of every stub that loads the instructions.
const LOADER: &str = "!`draftmux skill`";
/// The line of [`BODY`] that says which hand-off is the default.
const HANDOFF: &str = "{{handoff}}";

/// Print the instructions of the `draftmux` agent skill.
#[derive(clap::Args, Debug)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Install the skill for Claude Code, pi, omp, opencode 2 and Google
    /// Antigravity. Never replaces an existing skill it didn't install.
    Install,
}

/// Returns the process exit code.
pub fn main(args: Args) -> Result<u8> {
    match args.command {
        None => {
            let (handoff, backend) = handoff_here();
            // agy's shell sets it, and the agent runs `draftmux skill` there.
            let from_agy =
                std::env::var_os("ANTIGRAVITY_CONVERSATION_ID").is_some_and(|id| !id.is_empty());
            let body = body(handoff, backend, from_agy);
            crate::write_output(&mut io::stdout().lock(), body.as_bytes()).map(|()| 0)
        }
        Some(Command::Install) => install_main(),
    }
}

/// The hand-off and backend Draftmux's settings give the current
/// directory, which is the handing-off session's: the agent runs `draftmux
/// skill` from it.
fn handoff_here() -> (Handoff, DraftBackend) {
    let settings = crate::open::load_settings();
    match (std::env::current_dir(), std::env::home_dir()) {
        (Ok(cwd), Some(home)) => {
            let resolved = settings.resolve(&cwd, &home);
            (resolved.handoff.value, resolved.backend.value)
        }
        _ => (Handoff::FullHistory, DraftBackend::SameAsSource),
    }
}

/// The instructions, saying which hand-off `handoff` makes the default.
/// Drafts on Antigravity (`backend`), and drafts handed off from an
/// Antigravity session (`from_agy`), always start from a summary.
fn body(handoff: Handoff, backend: DraftBackend, from_agy: bool) -> String {
    let default = match (handoff, backend) {
        _ if from_agy => {
            "This is a Google Antigravity session, which Draftmux can't read: always follow \
             \"Summary hand-off\" below."
        }
        (_, DraftBackend::Agy) => {
            "Draftmux's settings run drafts from this directory on Google Antigravity, which \
             starts from a summary: always follow \"Summary hand-off\" below. To hand off the \
             full conversation instead, the draft must run on another agent: pass `--backend \
             pi`, or `--backend claude` from Claude Code."
        }
        (Handoff::FullHistory, _) => {
            "Draftmux's agent continues this conversation with its full history. When the \
             user asks to hand off a summary instead, follow \"Summary hand-off\" below."
        }
        (Handoff::Summary, _) => {
            "Draftmux's settings hand off drafts from this directory with a summary: follow \
             \"Summary hand-off\" below. Leave out `--summary` only when the user asks to \
             hand off the full conversation."
        }
    };
    BODY.replace(HANDOFF, default)
}

fn install_main() -> Result<u8> {
    let home = std::env::home_dir().context("can't find the home directory")?;
    // The same config dir `draftmux open` finds Claude Code sessions in.
    let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    let added = draftmux_storage::prepare_config_dir()
        .and_then(|dir| AddedProfiles::new(&dir).load())
        .unwrap_or_default();
    let profiles = detect(&home, &added);
    let omp = !detect_omp(&home).is_empty();
    let claude = claude.is_dir().then_some(claude);
    let opencode = opencode_dirs(&home);
    let agy = agy_skills(&home);
    if claude.is_none() && profiles.is_empty() && !omp && opencode.is_none() && agy.is_none() {
        anyhow::bail!(
            "found no Claude Code (~/.claude), pi (~/.pi/agent), omp (~/.omp), opencode \
             (~/.config/opencode) or Antigravity (~/.gemini) config to install into"
        );
    }

    let agents_skills = home.join(".agents").join("skills");
    let mut entries = install(
        claude.as_deref(),
        &profiles,
        &agents_skills,
        omp,
        opencode.as_ref(),
    );
    entries.extend(agy.map(|skills| install_agy(&skills, &agents_skills)));
    let mut failed = false;
    for Entry {
        agent,
        path,
        outcome,
    } in entries
    {
        let path = tilde_path(&path, &home).display().to_string();
        match outcome {
            Outcome::Installed => println!("installed the draftmux skill for {agent} at {path}"),
            Outcome::Updated => println!("updated the draftmux skill for {agent} at {path}"),
            Outcome::Present => println!("the draftmux skill for {agent} is already at {path}"),
            Outcome::Taken => println!(
                "skipped {agent}: {path} already exists and draftmux didn't install it; remove it and run this again to replace it"
            ),
            Outcome::AgentsSkill => {
                println!("skipped {agent}: every pi profile already loads {path}")
            }
            Outcome::Reads => println!("{agent} reads the draftmux skill at {path}"),
            Outcome::Failed(err) => {
                failed = true;
                eprintln!("draftmux: installing for {agent} at {path}: {err:#}");
            }
        }
    }
    Ok(if failed { 1 } else { 0 })
}

struct Entry {
    agent: String,
    path: PathBuf,
    outcome: Outcome,
}

#[derive(Debug)]
enum Outcome {
    Installed,
    /// Replaced a stub from an earlier install.
    Updated,
    /// The path already holds exactly what install would create.
    Present,
    /// The path holds something else, which install leaves alone.
    Taken,
    /// pi skipped because `~/.agents/skills/draftmux` exists.
    AgentsSkill,
    /// omp, opencode or Antigravity skipped because it reads the skill at
    /// the path already.
    Reads,
    Failed(anyhow::Error),
}

/// What to put at a skill path: the stub in a new directory, or a link to
/// another skill directory.
enum Want<'a> {
    Stub,
    Link(&'a Path),
}

/// Where opencode 2 looks for skills of its own and Claude Code's.
struct OpencodeDirs {
    /// Its global config dir, whose `skills/` it reads.
    config: PathBuf,
    /// `~/.claude/skills`, which it reads unless told not to. Always in the
    /// home directory, whatever `CLAUDE_CONFIG_DIR` says.
    claude_skills: Option<PathBuf>,
}

/// opencode 2's skill directories, when its config dir exists: opencode
/// creates it on first run.
fn opencode_dirs(home: &Path) -> Option<OpencodeDirs> {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let config = var("OPENCODE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            var("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"))
                .join("opencode")
        });
    let claude = var("OPENCODE_DISABLE_CLAUDE_CODE").is_none()
        && var("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS").is_none();
    config.is_dir().then(|| OpencodeDirs {
        config,
        claude_skills: claude.then(|| home.join(".claude").join("skills")),
    })
}

/// Where Google Antigravity's `agy` looks for global skills of its own, when
/// its config dir `~/.gemini` exists.
fn agy_skills(home: &Path) -> Option<PathBuf> {
    let gemini = home.join(".gemini");
    gemini
        .is_dir()
        .then(|| gemini.join("config").join("skills"))
}

/// Installs the stub into agy's `skills` dir, unless agy reads the skill
/// from `agents_skills` (`~/.agents/skills`) already. agy skips a skill
/// without `name` in its frontmatter, which the stub has.
fn install_agy(skills: &Path, agents_skills: &Path) -> Entry {
    let agents_skill = agents_skills.join(NAME);
    if is_skill(&agents_skill) {
        return Entry {
            agent: "Antigravity".into(),
            path: agents_skill,
            outcome: Outcome::Reads,
        };
    }
    let path = skills.join(NAME);
    Entry {
        agent: "Antigravity".into(),
        outcome: place(&path, Want::Stub),
        path,
    }
}

/// Installs the stub into `claude` (Claude Code's config dir, if it exists),
/// each pi profile, for `omp` when it is installed, and for `opencode` into
/// its config dir unless it reads the skill from Claude Code's or
/// `~/.agents`.
///
/// pi skips a skill whose real path it has already loaded, but warns about
/// two different files with the same name. So every path install creates
/// leads to one `SKILL.md`, and a profile that also lists `~/.claude/skills`
/// in its settings still sees one `draftmux` skill: pi profiles link to
/// Claude Code's skill when there is one. pi reads `agents_skills`
/// (`~/.agents/skills`) in every profile, so a `draftmux` skill there already
/// covers pi, and Claude Code links to it instead of getting its own copy.
/// opencode reads both `~/.claude/skills` and `~/.agents/skills`, and lists
/// a skill found in two of its directories twice, so it gets a skill of its
/// own, linked to Claude Code's when there is one, only when neither has it.
///
/// omp reads both `~/.claude/skills` and `~/.agents/skills` in every
/// profile, so Claude Code's skill already covers it. Without Claude Code,
/// omp gets the stub in `agents_skills`, which then covers pi too.
fn install(
    claude: Option<&Path>,
    profiles: &[Profile],
    agents_skills: &Path,
    omp: bool,
    opencode: Option<&OpencodeDirs>,
) -> Vec<Entry> {
    let mut entries = install_claude_and_pi(claude, profiles, agents_skills, omp);
    let Some(opencode) = opencode else {
        return entries;
    };
    let agents_skill = agents_skills.join(NAME);
    let read = (opencode.claude_skills.iter().map(|dir| dir.join(NAME)))
        .chain([agents_skill])
        .find(|path| is_skill(path));
    entries.push(match read {
        Some(path) => Entry {
            agent: "opencode".into(),
            path,
            outcome: Outcome::Reads,
        },
        None => {
            let path = opencode.config.join("skills").join(NAME);
            let claude_skill = claude.map(|dir| dir.join("skills").join(NAME));
            let link = claude_skill.as_deref().filter(|path| is_skill(path));
            Entry {
                agent: "opencode".into(),
                outcome: place(&path, link.map_or(Want::Stub, Want::Link)),
                path,
            }
        }
    });
    entries
}

fn install_claude_and_pi(
    claude: Option<&Path>,
    profiles: &[Profile],
    agents_skills: &Path,
    omp: bool,
) -> Vec<Entry> {
    let mut entries = Vec::new();
    let agents_skill = agents_skills.join(NAME);
    if omp && claude.is_none() {
        entries.push(Entry {
            agent: "omp".into(),
            outcome: place(&agents_skill, Want::Stub),
            path: agents_skill.clone(),
        });
    }
    let agents_link = ((omp || !profiles.is_empty())
        && fs::symlink_metadata(&agents_skill).is_ok())
    .then_some(agents_skill.as_path());
    let claude_skill = claude.map(|dir| dir.join("skills").join(NAME));
    if let Some(path) = &claude_skill {
        let want = match agents_link {
            Some(target) if is_skill(target) => Want::Link(target),
            _ => Want::Stub,
        };
        entries.push(Entry {
            agent: "Claude Code".into(),
            outcome: place(path, want),
            path: path.clone(),
        });
        if omp {
            entries.push(Entry {
                agent: "omp".into(),
                path: path.clone(),
                outcome: Outcome::Reads,
            });
        }
    }

    if let Some(path) = agents_link {
        if !profiles.is_empty() {
            entries.push(Entry {
                agent: "pi".into(),
                path: path.to_owned(),
                outcome: Outcome::AgentsSkill,
            });
        }
        return entries;
    }
    let link = claude_skill.as_deref().filter(|path| is_skill(path));
    for profile in profiles {
        let path = profile.dir.join("skills").join(NAME);
        entries.push(Entry {
            agent: format!("pi ({})", profile.name),
            outcome: place(&path, link.map_or(Want::Stub, Want::Link)),
            path,
        });
    }
    entries
}

/// Whether `dir` is a skill directory, following links.
fn is_skill(dir: &Path) -> bool {
    dir.join("SKILL.md").is_file()
}

/// Creates `want` at `path` unless something is already there. A stub that
/// install wrote earlier, in any version, is updated to `want`; anything
/// else is left alone.
fn place(path: &Path, want: Want) -> Outcome {
    let ours = stub_text(path).filter(|text| is_stub(text));
    let result = match (&want, fs::symlink_metadata(path)) {
        // Windows reads links back as verbatim (`\\?\C:\…`) paths.
        (Want::Link(target), Ok(_))
            if fs::read_link(path).is_ok_and(|l| *dunce::simplified(&l) == **target) =>
        {
            return Outcome::Present;
        }
        (Want::Stub, Ok(_)) if ours.as_deref() == Some(STUB) => return Outcome::Present,
        (Want::Stub, Ok(_)) if ours.is_some() => fs::write(path.join("SKILL.md"), STUB)
            .with_context(|| format!("writing {}", path.display())),
        // `remove_dir` fails if anything else appeared in the directory.
        (Want::Link(_), Ok(_)) if ours.is_some() => fs::remove_file(path.join("SKILL.md"))
            .and_then(|()| fs::remove_dir(path))
            .map_err(anyhow::Error::from)
            .and_then(|()| create(path, &want)),
        (_, Ok(_)) => return Outcome::Taken,
        (_, Err(e)) if e.kind() == io::ErrorKind::NotFound => {
            return match create(path, &want) {
                Ok(()) => Outcome::Installed,
                Err(err) => Outcome::Failed(err),
            };
        }
        (_, Err(e)) => Err(e.into()),
    };
    match result {
        Ok(()) => Outcome::Updated,
        Err(err) => Outcome::Failed(err),
    }
}

/// The text of `path/SKILL.md` when `path` is a directory, not a link,
/// holding only that regular file, as `create` makes it.
fn stub_text(path: &Path) -> Option<String> {
    let file = path.join("SKILL.md");
    (fs::symlink_metadata(path).ok()?.is_dir()
        && fs::read_dir(path).ok()?.count() == 1
        && fs::symlink_metadata(&file).ok()?.is_file())
    .then(|| fs::read_to_string(&file).ok())
    .flatten()
}

/// Whether `text` is a stub install wrote, in this or any other version:
/// every version names the skill `draftmux` and loads `draftmux skill`.
fn is_stub(text: &str) -> bool {
    let mut lines = text.lines();
    lines.any(|line| line == "name: draftmux") && lines.any(|line| line == LOADER)
}

/// Links `path` to the directory `target` with a junction, which unlike a
/// symlink needs neither administrator rights nor Developer Mode. Like
/// `symlink`, it fails if `path` exists.
#[cfg(windows)]
fn link_dir(target: impl AsRef<Path>, path: impl AsRef<Path>) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    let (target, path) = (target.as_ref(), path.as_ref());
    // Through variables, which cmd expands once, so a `%` or `!` in a path
    // stays literal; paths can't contain quotes.
    let status = std::process::Command::new("cmd")
        .env("DRAFTMUX_LINK_PATH", path)
        .env("DRAFTMUX_LINK_TARGET", target)
        .raw_arg(r#"/d /v:off /c mklink /J "%DRAFTMUX_LINK_PATH%" "%DRAFTMUX_LINK_TARGET%""#)
        .stdout(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "mklink /J {} failed ({status})",
            path.display()
        )));
    }
    Ok(())
}

/// Creates `want` at `path`, failing rather than replacing anything that
/// appeared there since `place` checked.
fn create(path: &Path, want: &Want) -> Result<()> {
    let parent = path.parent().expect("skill paths have a parent");
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    match want {
        Want::Link(target) => link_dir(target, path)?,
        Want::Stub => {
            fs::create_dir(path)?;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path.join("SKILL.md"))?
                .write_all(STUB.as_bytes())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_instructions_cover_fields_and_safe_readback() {
        assert!(super::BODY.contains("YAML frontmatter"));
        assert!(super::BODY.contains("fields.title"));
        assert!(super::BODY.contains("fields.subject"));
        assert!(super::BODY.contains("--json"));
        assert!(!super::BODY.contains("--body-file \"$p\""));
    }

    #[test]
    fn the_setting_picks_the_default_hand_off() {
        use draftmux_settings::{DraftBackend, Handoff};
        let full = super::body(Handoff::FullHistory, DraftBackend::SameAsSource, false);
        let summary = super::body(Handoff::Summary, DraftBackend::Pi, false);
        let agy = super::body(Handoff::FullHistory, DraftBackend::Agy, false);
        let from_agy = super::body(Handoff::FullHistory, DraftBackend::SameAsSource, true);
        for body in [&full, &summary, &agy, &from_agy] {
            assert!(!body.contains(super::HANDOFF));
            assert!(body.contains("--summary <<'DRAFTMUX_SUMMARY'"));
            assert!(body.contains("wordings the user rejected"));
        }
        assert!(full.contains("continues this conversation with its full history"));
        assert!(summary.contains("hand off drafts from this directory with a summary"));
        assert!(!full.contains("from this directory with a summary"));
        assert!(agy.contains("always follow \"Summary hand-off\""));
        assert!(full.contains("--backend agy"));
        assert!(from_agy.contains("This is a Google Antigravity session"));
        assert!(!from_agy.contains("continues this conversation with its full history"));
    }

    use super::*;

    fn profile(home: &Path, name: &str) -> Profile {
        let dir = home.join(format!(".{name}")).join("agent");
        fs::create_dir_all(&dir).unwrap();
        Profile {
            dir,
            name: name.into(),
        }
    }

    fn outcomes(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| format!("{}: {:?}", e.agent, e.outcome))
            .collect()
    }

    #[test]
    fn stub_loads_the_body() {
        assert!(STUB.starts_with("---\nname: draftmux\n"));
        assert!(STUB.contains("disable-model-invocation: true\n"));
        assert!(STUB.contains(&format!("\n{LOADER}\n")));
        // Install must keep recognizing the stubs it wrote before.
        assert!(is_stub(STUB));
        // Claude Code substitutes these in command output too.
        assert!(!BODY.contains("!`") && !BODY.contains("$ARGUMENTS"));
    }

    #[test]
    fn installs_claude_stub_and_links_pi_to_it() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let claude = home.join(".claude");
        fs::create_dir(&claude).unwrap();
        let profiles = [profile(home, "pi"), profile(home, "pi-work")];
        let agents = home.join(".agents/skills");

        let entries = install(Some(&claude), &profiles, &agents, false, None);
        assert_eq!(
            outcomes(&entries),
            [
                "Claude Code: Installed",
                "pi (pi): Installed",
                "pi (pi-work): Installed"
            ]
        );
        let claude_skill = claude.join("skills/draftmux");
        assert_eq!(
            fs::read_to_string(claude_skill.join("SKILL.md")).unwrap(),
            STUB
        );
        for profile in &profiles {
            let link = profile.dir.join("skills/draftmux");
            assert_eq!(fs::read_link(&link).unwrap(), claude_skill);
        }

        let again = install(Some(&claude), &profiles, &agents, false, None);
        assert_eq!(
            outcomes(&again),
            [
                "Claude Code: Present",
                "pi (pi): Present",
                "pi (pi-work): Present"
            ]
        );
    }

    #[test]
    fn pi_alone_gets_its_own_stub() {
        let home = tempfile::tempdir().unwrap();
        let profiles = [profile(home.path(), "pi")];
        let entries = install(
            None,
            &profiles,
            &home.path().join(".agents/skills"),
            false,
            None,
        );
        assert_eq!(outcomes(&entries), ["pi (pi): Installed"]);
        let file = profiles[0].dir.join("skills/draftmux/SKILL.md");
        assert_eq!(fs::read_to_string(file).unwrap(), STUB);
    }

    #[test]
    fn leaves_existing_skills_alone() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let claude = home.join(".claude");
        let skills = claude.join("skills");
        fs::create_dir_all(&skills).unwrap();
        // A link to a checkout the user made by hand.
        let checkout = home.join("checkout/skills/draftmux");
        fs::create_dir_all(&checkout).unwrap();
        link_dir(&checkout, skills.join("draftmux")).unwrap();
        // An edited copy and a dangling link in the pi profiles.
        let edited = profile(home, "pi");
        let edited_skill = edited.dir.join("skills/draftmux");
        fs::create_dir_all(&edited_skill).unwrap();
        fs::write(edited_skill.join("SKILL.md"), "mine").unwrap();
        let dangling = profile(home, "pi-work");
        fs::create_dir_all(dangling.dir.join("skills")).unwrap();
        link_dir(home.join("gone"), dangling.dir.join("skills/draftmux")).unwrap();

        let entries = install(
            Some(&claude),
            &[edited, dangling.clone()],
            &home.join(".agents/skills"),
            false,
            None,
        );
        assert_eq!(
            outcomes(&entries),
            [
                "Claude Code: Taken",
                "pi (pi): Taken",
                "pi (pi-work): Taken"
            ]
        );
        assert_eq!(fs::read_link(skills.join("draftmux")).unwrap(), checkout);
        assert_eq!(
            fs::read_to_string(edited_skill.join("SKILL.md")).unwrap(),
            "mine"
        );
        assert_eq!(
            fs::read_link(dangling.dir.join("skills/draftmux")).unwrap(),
            home.join("gone")
        );
    }

    #[test]
    fn agents_skill_covers_pi() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let claude = home.join(".claude");
        fs::create_dir(&claude).unwrap();
        let agents = home.join(".agents/skills");
        fs::create_dir_all(agents.join("draftmux")).unwrap();
        fs::write(agents.join("draftmux/SKILL.md"), "mine").unwrap();
        let profiles = [profile(home, "pi")];

        let entries = install(Some(&claude), &profiles, &agents, false, None);
        assert_eq!(
            outcomes(&entries),
            ["Claude Code: Installed", "pi: AgentsSkill"]
        );
        assert_eq!(
            fs::read_link(claude.join("skills/draftmux")).unwrap(),
            agents.join("draftmux")
        );
        assert!(fs::symlink_metadata(profiles[0].dir.join("skills/draftmux")).is_err());
    }

    #[test]
    fn links_an_earlier_pi_stub_once_claude_has_the_skill() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let profiles = [profile(home, "pi")];
        let agents = home.join(".agents/skills");
        install(None, &profiles, &agents, false, None);

        let claude = home.join(".claude");
        fs::create_dir(&claude).unwrap();
        let entries = install(Some(&claude), &profiles, &agents, false, None);
        assert_eq!(
            outcomes(&entries),
            ["Claude Code: Installed", "pi (pi): Updated"]
        );
        assert_eq!(
            fs::read_link(profiles[0].dir.join("skills/draftmux")).unwrap(),
            claude.join("skills/draftmux")
        );
    }

    #[test]
    fn does_not_link_pi_to_a_directory_without_a_skill() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let claude = home.join(".claude");
        fs::create_dir_all(claude.join("skills/draftmux")).unwrap();
        let profiles = [profile(home, "pi")];

        let entries = install(
            Some(&claude),
            &profiles,
            &home.join(".agents/skills"),
            false,
            None,
        );
        assert_eq!(
            outcomes(&entries),
            ["Claude Code: Taken", "pi (pi): Installed"]
        );
        let file = profiles[0].dir.join("skills/draftmux/SKILL.md");
        assert_eq!(fs::read_to_string(file).unwrap(), STUB);
    }

    #[test]
    fn updates_stubs_from_earlier_versions_only() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let claude = home.join(".claude");
        let skill = claude.join("skills/draftmux");
        fs::create_dir_all(&skill).unwrap();
        let old = "---\nname: draftmux\ndescription: old\n---\n\n!`draftmux skill`\n";
        fs::write(skill.join("SKILL.md"), old).unwrap();
        // The full skill copied by hand, without the loader line.
        let copied = profile(home, "pi");
        let copied_skill = copied.dir.join("skills/draftmux");
        fs::create_dir_all(&copied_skill).unwrap();
        let full = format!("---\nname: draftmux\n---\n\n{BODY}");
        fs::write(copied_skill.join("SKILL.md"), &full).unwrap();
        // An earlier stub with something else added beside it.
        let extra = profile(home, "pi-work");
        let extra_skill = extra.dir.join("skills/draftmux");
        fs::create_dir_all(&extra_skill).unwrap();
        fs::write(extra_skill.join("SKILL.md"), old).unwrap();
        fs::write(extra_skill.join("notes.md"), "mine").unwrap();

        let entries = install(
            Some(&claude),
            &[copied, extra],
            &home.join(".agents/skills"),
            false,
            None,
        );
        assert_eq!(
            outcomes(&entries),
            [
                "Claude Code: Updated",
                "pi (pi): Taken",
                "pi (pi-work): Taken"
            ]
        );
        assert_eq!(fs::read_to_string(skill.join("SKILL.md")).unwrap(), STUB);
        assert_eq!(
            fs::read_to_string(copied_skill.join("SKILL.md")).unwrap(),
            full
        );
        assert_eq!(
            fs::read_to_string(extra_skill.join("SKILL.md")).unwrap(),
            old
        );
    }

    fn opencode(home: &Path) -> OpencodeDirs {
        let config = home.join(".config/opencode");
        fs::create_dir_all(&config).unwrap();
        OpencodeDirs {
            config,
            claude_skills: Some(home.join(".claude/skills")),
        }
    }

    #[test]
    fn opencode_reads_the_claude_code_skill() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let claude = home.join(".claude");
        fs::create_dir(&claude).unwrap();
        let opencode = opencode(home);

        let entries = install(
            Some(&claude),
            &[],
            &home.join(".agents/skills"),
            false,
            Some(&opencode),
        );
        assert_eq!(
            outcomes(&entries),
            ["Claude Code: Installed", "opencode: Reads"]
        );
        assert_eq!(entries[1].path, claude.join("skills/draftmux"));
        assert!(fs::symlink_metadata(opencode.config.join("skills")).is_err());
    }

    #[test]
    fn opencode_reads_the_agents_skill() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let agents = home.join(".agents/skills");
        fs::create_dir_all(agents.join("draftmux")).unwrap();
        fs::write(agents.join("draftmux/SKILL.md"), "mine").unwrap();
        let profiles = [profile(home, "pi")];

        let entries = install(None, &profiles, &agents, false, Some(&opencode(home)));
        assert_eq!(outcomes(&entries), ["pi: AgentsSkill", "opencode: Reads"]);
        assert_eq!(entries[1].path, agents.join("draftmux"));
    }

    #[test]
    fn opencode_gets_a_skill_where_it_reads_none() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        // Claude Code's config elsewhere, which opencode doesn't read.
        let claude = home.join("claude-config");
        fs::create_dir(&claude).unwrap();
        let opencode = opencode(home);
        let agents = home.join(".agents/skills");

        let entries = install(Some(&claude), &[], &agents, false, Some(&opencode));
        assert_eq!(
            outcomes(&entries),
            ["Claude Code: Installed", "opencode: Installed"]
        );
        let skill = opencode.config.join("skills/draftmux");
        assert_eq!(
            fs::read_link(&skill).unwrap(),
            claude.join("skills/draftmux")
        );

        // Alone, it gets the stub.
        let home = tempfile::tempdir().unwrap();
        let opencode = super::OpencodeDirs {
            claude_skills: None,
            ..self::opencode(home.path())
        };
        let entries = install(None, &[], &agents, false, Some(&opencode));
        assert_eq!(outcomes(&entries), ["opencode: Installed"]);
        let file = opencode.config.join("skills/draftmux/SKILL.md");
        assert_eq!(fs::read_to_string(file).unwrap(), STUB);
        let again = install(None, &[], &agents, false, Some(&opencode));
        assert_eq!(outcomes(&again), ["opencode: Present"]);
    }

    #[test]
    fn agy_gets_a_stub_unless_it_reads_the_agents_skill() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        assert!(agy_skills(home).is_none());
        fs::create_dir(home.join(".gemini")).unwrap();
        let skills = agy_skills(home).unwrap();
        assert_eq!(skills, home.join(".gemini/config/skills"));
        let agents = home.join(".agents/skills");

        let entry = install_agy(&skills, &agents);
        assert_eq!(outcomes(&[entry]), ["Antigravity: Installed"]);
        let stub = fs::read_to_string(skills.join("draftmux/SKILL.md")).unwrap();
        assert_eq!(stub, STUB);
        assert!(stub.starts_with("---\nname: draftmux\n"));
        let again = install_agy(&skills, &agents);
        assert_eq!(outcomes(&[again]), ["Antigravity: Present"]);

        // A skill install didn't write is left alone.
        fs::write(skills.join("draftmux/SKILL.md"), "mine").unwrap();
        let taken = install_agy(&skills, &agents);
        assert_eq!(outcomes(&[taken]), ["Antigravity: Taken"]);
        assert_eq!(
            fs::read_to_string(skills.join("draftmux/SKILL.md")).unwrap(),
            "mine"
        );

        fs::create_dir_all(agents.join("draftmux")).unwrap();
        fs::write(agents.join("draftmux/SKILL.md"), STUB).unwrap();
        let reads = install_agy(&home.join("elsewhere"), &agents);
        assert_eq!(outcomes(&[reads]), ["Antigravity: Reads"]);
        assert!(!home.join("elsewhere").exists());
    }

    #[test]
    fn omp_alone_gets_the_agents_stub_which_covers_pi() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let agents = home.join(".agents/skills");
        let profiles = [profile(home, "pi")];

        let entries = install(None, &profiles, &agents, true, None);
        assert_eq!(outcomes(&entries), ["omp: Installed", "pi: AgentsSkill"]);
        assert_eq!(
            fs::read_to_string(agents.join("draftmux/SKILL.md")).unwrap(),
            STUB
        );
        assert!(fs::symlink_metadata(profiles[0].dir.join("skills/draftmux")).is_err());

        let again = install(None, &[], &agents, true, None);
        assert_eq!(outcomes(&again), ["omp: Present"]);
    }

    #[test]
    fn omp_reads_the_claude_skill() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let claude = home.join(".claude");
        fs::create_dir(&claude).unwrap();
        let agents = home.join(".agents/skills");

        let entries = install(Some(&claude), &[], &agents, true, None);
        assert_eq!(outcomes(&entries), ["Claude Code: Installed", "omp: Reads"]);
        assert!(fs::symlink_metadata(agents.join("draftmux")).is_err());
    }
}
