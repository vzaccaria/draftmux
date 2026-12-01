//! The pi and omp profiles the app knows, with each profile's defaults and
//! models.
//!
//! Detection and parsing live in `draftmux-pi-profiles`; this holds the
//! results in an entity views can observe. Model lists come from
//! `pi --list-models` and `omp models --json`, and omp's defaults from
//! `omp config list --json`, which take a few seconds per profile, so they
//! load in the background after the login-shell environment is captured.
//! Profiles are detected again when `profiles.json` changes.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use draftmux_pi_profiles::{
    AddedProfiles, Availability, Defaults, ModelRef, OmpProfile, Profile, availability, detect,
    detect_omp, list_models, list_omp_models,
};
use gpui::{App, AppContext as _, Context, Entity, Global, SharedString, Task};
use shell_env::ShellEnv;

use crate::file_watch::{WatchedFile, every_poll};

/// A profile's models as far as they are known.
#[derive(Debug, Clone)]
pub enum ModelList {
    Loading,
    Loaded(Arc<[ModelRef]>),
    Failed(SharedString),
}

impl ModelList {
    pub fn loaded(&self) -> Option<&[ModelRef]> {
        match self {
            ModelList::Loaded(models) => Some(models),
            _ => None,
        }
    }
}

pub struct ProfileEntry {
    pub profile: Profile,
    /// From the profile's `settings.json`; an error when it doesn't parse.
    pub defaults: Result<Defaults, SharedString>,
    pub models: ModelList,
    /// Dropping it discards a listing that a reload replaced.
    load: Option<Task<()>>,
}

impl ProfileEntry {
    /// Whether the profile has its own default model. `None` when
    /// `settings.json` names none.
    pub fn default_availability(&self) -> Option<Availability> {
        let model = self.defaults.as_ref().ok()?.model.as_ref()?;
        Some(availability(self.models.loaded(), model))
    }
}

pub struct OmpProfileEntry {
    pub profile: OmpProfile,
    /// From `omp config list --json`; none until read.
    pub defaults: Option<Result<Defaults, SharedString>>,
    pub models: ModelList,
    /// Dropping it discards a listing that a reload replaced.
    load: Option<Task<()>>,
}

impl OmpProfileEntry {
    /// The profile's name, `default` for omp's default profile.
    pub fn name(&self) -> String {
        omp_profile_name(self.profile.name.as_deref())
    }

    /// Whether the profile's default model is listed; `None` when it names
    /// none or isn't read yet.
    pub fn default_availability(&self) -> Option<Availability> {
        let model = self.defaults.as_ref()?.as_ref().ok()?.model.as_ref()?;
        Some(availability(self.models.loaded(), model))
    }
}

pub struct ProfileCatalog {
    home: PathBuf,
    data_dir: PathBuf,
    added: AddedProfiles,
    added_file: WatchedFile,
    entries: Vec<ProfileEntry>,
    omp_entries: Vec<OmpProfileEntry>,
    _poll: Task<()>,
}

struct GlobalCatalog(Entity<ProfileCatalog>);

impl Global for GlobalCatalog {}

/// Detects the profiles and starts loading their models.
pub fn init(data_dir: PathBuf, config_dir: &Path, cx: &mut App) {
    let catalog = cx.new(|cx| {
        let home = std::env::home_dir().unwrap_or_default();
        let added = AddedProfiles::new(config_dir);
        let mut catalog = ProfileCatalog {
            home,
            data_dir,
            added_file: WatchedFile::new(added.path().to_owned()),
            added,
            entries: Vec::new(),
            omp_entries: Vec::new(),
            _poll: every_poll(cx, ProfileCatalog::poll),
        };
        catalog.detect(cx);
        catalog
    });
    cx.set_global(GlobalCatalog(catalog));
}

impl ProfileCatalog {
    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalCatalog>().0.clone()
    }

    pub fn entries(&self) -> &[ProfileEntry] {
        &self.entries
    }

    pub fn entry(&self, dir: &Path) -> Option<&ProfileEntry> {
        self.entries.iter().find(|entry| entry.profile.dir == dir)
    }

    pub fn omp_entries(&self) -> &[OmpProfileEntry] {
        &self.omp_entries
    }

    pub fn omp_entry(&self, dir: &Path) -> Option<&OmpProfileEntry> {
        self.omp_entries.iter().find(|entry| entry.profile.dir == dir)
    }

    /// Adds a profile folder (kept in `profiles.json`) and loads it.
    pub fn add(&mut self, dir: &Path, cx: &mut Context<Self>) -> Result<()> {
        self.added.add(dir, &self.home)?;
        self.added_file.mark_seen();
        self.detect(cx);
        Ok(())
    }

    /// Reads the profile's `settings.json` again and relists its models.
    pub fn reload(&mut self, dir: &Path, cx: &mut Context<Self>) {
        if let Some(ix) = self.entries.iter().position(|e| e.profile.dir == dir) {
            self.entries[ix].defaults = read_defaults(dir);
            self.load(ix, cx);
        }
    }

    /// Reads the omp profile's defaults and models again.
    pub fn reload_omp(&mut self, dir: &Path, cx: &mut Context<Self>) {
        if let Some(ix) = self.omp_entries.iter().position(|e| e.profile.dir == dir) {
            self.load_omp(ix, cx);
        }
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        if self.added_file.changed() {
            self.detect(cx);
        }
    }

    /// Detects profiles again, keeping what is known about ones already
    /// listed and loading the new ones.
    fn detect(&mut self, cx: &mut Context<Self>) {
        let added = self.added.load().unwrap_or_else(|err| {
            eprintln!("draftmux: ignoring added pi profiles: {err:#}");
            Vec::new()
        });
        let mut old = std::mem::take(&mut self.entries);
        for profile in detect(&self.home, &added) {
            match old.iter().position(|e| e.profile.dir == profile.dir) {
                Some(ix) => self.entries.push(old.swap_remove(ix)),
                None => {
                    self.entries.push(ProfileEntry {
                        defaults: read_defaults(&profile.dir),
                        profile,
                        models: ModelList::Loading,
                        load: None,
                    });
                    self.load(self.entries.len() - 1, cx);
                }
            }
        }
        let mut old = std::mem::take(&mut self.omp_entries);
        for profile in detect_omp(&self.home) {
            match old.iter().position(|e| e.profile.dir == profile.dir) {
                Some(ix) => self.omp_entries.push(old.swap_remove(ix)),
                None => {
                    self.omp_entries.push(OmpProfileEntry {
                        profile,
                        defaults: None,
                        models: ModelList::Loading,
                        load: None,
                    });
                    self.load_omp(self.omp_entries.len() - 1, cx);
                }
            }
        }
        cx.notify();
    }

    fn load(&mut self, ix: usize, cx: &mut Context<Self>) {
        let dir = self.entries[ix].profile.dir.clone();
        let cwd = self.data_dir.clone();
        self.entries[ix].models = ModelList::Loading;
        self.entries[ix].load = Some(cx.spawn(async move |this, cx| {
            let env = cx.update(|cx| ShellEnv::ready(cx)).await;
            let listing = {
                let dir = dir.clone();
                cx.background_spawn(async move {
                    let pi = env.pi()?;
                    std::fs::create_dir_all(&cwd)
                        .with_context(|| format!("creating {}", cwd.display()))?;
                    list_models(env.command(pi), &dir, &cwd)
                })
            };
            let models = match listing.await {
                Ok(models) => ModelList::Loaded(models.into()),
                Err(err) => {
                    eprintln!("draftmux: listing models of {}: {err:#}", dir.display());
                    ModelList::Failed(format!("{err:#}").into())
                }
            };
            this.update(cx, |this, cx| {
                if let Some(entry) = this.entries.iter_mut().find(|e| e.profile.dir == dir) {
                    entry.models = models;
                    entry.load = None;
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn load_omp(&mut self, ix: usize, cx: &mut Context<Self>) {
        let profile = self.omp_entries[ix].profile.clone();
        let cwd = self.data_dir.clone();
        self.omp_entries[ix].models = ModelList::Loading;
        self.omp_entries[ix].defaults = None;
        self.omp_entries[ix].load = Some(cx.spawn(async move |this, cx| {
            let env = cx.update(|cx| ShellEnv::ready(cx)).await;
            let read = {
                let profile = profile.clone();
                cx.background_spawn(async move {
                    let omp = match env.omp() {
                        Ok(omp) => omp,
                        Err(err) => {
                            let err: SharedString = err.to_string().into();
                            return (Err(err.clone()), Err(anyhow!(err)));
                        }
                    };
                    if let Err(err) = std::fs::create_dir_all(&cwd) {
                        let err = format!("creating {}: {err}", cwd.display());
                        return (Err(err.clone().into()), Err(anyhow!(err)));
                    }
                    let defaults = Defaults::read_omp(env.command(omp), &profile, &cwd)
                        .map_err(|err| format!("{err:#}").into());
                    (defaults, list_omp_models(env.command(omp), &profile, &cwd))
                })
            };
            let (defaults, models) = read.await;
            let models = match models {
                Ok(models) => ModelList::Loaded(models.into()),
                Err(err) => {
                    eprintln!(
                        "draftmux: listing models of omp profile {}: {err:#}",
                        profile.dir.display()
                    );
                    ModelList::Failed(format!("{err:#}").into())
                }
            };
            this.update(cx, |this, cx| {
                if let Some(entry) = this
                    .omp_entries
                    .iter_mut()
                    .find(|e| e.profile.dir == profile.dir)
                {
                    entry.defaults = Some(defaults);
                    entry.models = models;
                    entry.load = None;
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }
}

fn read_defaults(dir: &Path) -> Result<Defaults, SharedString> {
    Defaults::read(dir).map_err(|err| format!("{err:#}").into())
}

/// An omp profile's name as the app shows it: its own name, or `default`
/// for omp's default profile.
pub fn omp_profile_name(name: Option<&str>) -> String {
    name.unwrap_or("default").to_owned()
}

/// How long omp may take to report its state.
const STATE_TIMEOUT: Duration = Duration::from_secs(15);

/// The system prompt omp builds for a session in `cwd` with `profile`, with
/// the context files it loads there: `systemPrompt` from `get_state` in
/// RPC mode, without a session file or extensions. `command` is the omp
/// executable with the environment to run it in.
pub fn omp_system_prompt(
    mut command: Command,
    profile: &OmpProfile,
    cwd: &Path,
) -> Result<Vec<String>> {
    const ID: &str = "draftmux-state";
    command
        .args([
            "--mode",
            "rpc",
            "--no-session",
            "--no-extensions",
            "--no-title",
            "--no-lsp",
        ])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    profile.set_env(&mut command);
    // The environment can carry values from a session the app was launched
    // from, which the bundled extension would read.
    for var in [
        "DRAFTMUX_MODE",
        "DRAFTMUX_DRAFT_PATH",
        "DRAFTMUX_INSTRUCTIONS",
        "DRAFTMUX_SUMMARY",
    ] {
        command.env_remove(var);
    }
    let (mut child, group) = draftmux_process::spawn(&mut command).context("starting omp")?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    // omp answers the request, then exits once its input ends.
    let written = writeln!(stdin, r#"{{"type":"get_state","id":"{ID}"}}"#);
    drop(stdin);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let state = BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .filter(|line| line.contains(ID))
            .find_map(|line| {
                let record: serde_json::Value = serde_json::from_str(&line).ok()?;
                (record["id"] == ID && record["type"] == "response").then_some(record)
            });
        let _ = tx.send(state);
    });
    let state = rx.recv_timeout(STATE_TIMEOUT);
    group.kill();
    let _ = child.wait();
    written.context("writing to omp")?;
    let state = match state {
        Ok(Some(state)) => state,
        Ok(None) => bail!("omp exited without reporting its state"),
        Err(_) => bail!("omp didn't report its state within {STATE_TIMEOUT:?}"),
    };
    if state["success"] != true {
        bail!(
            "omp couldn't report its state: {}",
            state["error"].as_str().unwrap_or("no reason given")
        );
    }
    Ok(match &state["data"]["systemPrompt"] {
        serde_json::Value::String(prompt) => vec![prompt.clone()],
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    })
}
