//! Finding opencode 2, starting its server for a draft, and the chat's
//! running opencode agents.
//!
//! opencode 1 and 2 share the `opencode` name, and opencode 1's server API
//! is a different one, so a candidate counts only when `--version` reports
//! 2 or later. The candidates, in order:
//!
//! - `DRAFTMUX_OPENCODE`, when set, and nothing else;
//! - `opencode2` on `PATH`, the alias npm and the install script add;
//! - `opencode` on `PATH`;
//! - `~/.opencode/bin/opencode`, where the install script and the desktop
//!   app's Install CLI put it;
//! - on macOS, the CLI inside the OpenCode desktop app.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use draftmux_opencode_rpc::{CommandFactory, ModelRef, OpencodeAgent};
use draftmux_storage::OpencodeModel;

/// Names the opencode 2 executable to use, skipping the search.
pub const OVERRIDE_VAR: &str = "DRAFTMUX_OPENCODE";

/// How long `opencode --version` gets to answer.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(unix)]
const PATH_NAMES: &[&str] = &["opencode2", "opencode"];
#[cfg(windows)]
const PATH_NAMES: &[&str] = &[
    "opencode2.exe",
    "opencode2.cmd",
    "opencode.exe",
    "opencode.cmd",
];

/// The opencode 2 executable for the environment `vars`, or a message for
/// the user. Blocks while it runs candidates' `--version`. A program found
/// is remembered for the same environment; a failed search is tried again
/// next time.
pub fn program(vars: &[(OsString, OsString)]) -> Result<PathBuf, String> {
    static FOUND: Mutex<Option<(Vec<Option<OsString>>, PathBuf)>> = Mutex::new(None);
    let key = vec![
        var(vars, OVERRIDE_VAR).cloned(),
        var(vars, "PATH").cloned(),
        var(vars, "HOME").cloned(),
    ];
    if let Some((known, program)) = &*FOUND.lock().unwrap()
        && *known == key
        && program.is_file()
    {
        return Ok(program.clone());
    }
    let program = find(vars, |program| version(program, vars))?;
    *FOUND.lock().unwrap() = Some((key, program.clone()));
    Ok(program)
}

/// The first candidate whose `version` is 2 or later.
fn find(
    vars: &[(OsString, OsString)],
    version: impl Fn(&Path) -> Result<semver::Version, String>,
) -> Result<PathBuf, String> {
    if let Some(program) = var(vars, OVERRIDE_VAR).filter(|value| !value.is_empty()) {
        let program = PathBuf::from(program);
        return match version(&program) {
            Ok(found) if found.major >= 2 => Ok(program),
            Ok(found) => Err(format!(
                "{OVERRIDE_VAR} names opencode {found} at {}, and Draftmux needs opencode 2 \
                 or later.",
                program.display()
            )),
            Err(err) => Err(format!("{OVERRIDE_VAR}: {err}")),
        };
    }
    let mut older = Vec::new();
    for program in candidates(vars) {
        match version(&program) {
            Ok(found) if found.major >= 2 => return Ok(program),
            Ok(found) => older.push(format!("opencode {found} at {}", program.display())),
            Err(err) => eprintln!("draftmux: skipping {}: {err}", program.display()),
        }
    }
    let install = format!(
        "Install opencode 2 with its install script or desktop app, or set {OVERRIDE_VAR} to \
         its path, then try again."
    );
    if older.is_empty() {
        return Err(format!(
            "opencode 2 wasn't found as opencode2 or opencode on your login shell's PATH, in \
             ~/.opencode/bin or in the OpenCode app. {install}"
        ));
    }
    Err(format!(
        "Draftmux needs opencode 2 or later, and found only {}. {install}",
        older.join(", ")
    ))
}

/// The executables to try, in order, without duplicates.
fn candidates(vars: &[(OsString, OsString)]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut add = |path: PathBuf| {
        if is_executable(&path) && !found.contains(&path) {
            found.push(path);
        }
    };
    if let Some(path) = var(vars, "PATH") {
        for name in PATH_NAMES {
            for dir in std::env::split_paths(path).filter(|dir| dir.is_absolute()) {
                add(dir.join(name));
            }
        }
    }
    let home = var(vars, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .filter(|home| home.is_absolute());
    if let Some(home) = &home {
        let bin = home.join(".opencode").join("bin");
        add(bin.join(if cfg!(windows) {
            "opencode.exe"
        } else {
            "opencode"
        }));
    }
    if cfg!(target_os = "macos") {
        let apps = [
            Some(PathBuf::from("/Applications")),
            home.map(|home| home.join("Applications")),
        ];
        for apps in apps.into_iter().flatten() {
            for app in ["OpenCode.app", "OpenCode Beta.app"] {
                add(apps.join(app).join("Contents/Resources/opencode-cli"));
            }
        }
    }
    found
}

/// `program`'s version, as `--version` prints it: `opencode v2.4.3` for
/// opencode 2, `1.17.13` for opencode 1. Blocks while it runs `program`
/// with `vars`.
fn version(program: &Path, vars: &[(OsString, OsString)]) -> Result<semver::Version, String> {
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(vars.iter().map(|(k, v)| (k, v)))
        .arg("--version");
    let output = draftmux_process::run("opencode", command, None, VERSION_TIMEOUT, None)?;
    parse_version(&output).ok_or_else(|| {
        format!(
            "{} --version printed {:?}, not a version",
            program.display(),
            output.trim()
        )
    })
}

fn parse_version(output: &str) -> Option<semver::Version> {
    let word = output.split_whitespace().last()?;
    semver::Version::parse(word.strip_prefix('v').unwrap_or(word)).ok()
}

/// Commands for `program` with exactly the environment `vars`, in `cwd`,
/// the directory of the session the server is for.
pub fn command_factory(
    program: PathBuf,
    vars: Vec<(OsString, OsString)>,
    cwd: PathBuf,
) -> CommandFactory {
    Arc::new(move || {
        let mut command = Command::new(&program);
        command
            .env_clear()
            .envs(vars.iter().map(|(k, v)| (k, v)))
            .current_dir(&cwd);
        command
    })
}

/// The stored `model` as opencode takes it.
pub fn model_ref(model: &OpencodeModel) -> ModelRef {
    ModelRef {
        provider: model.provider.clone(),
        id: model.id.clone(),
        variant: model.variant.clone(),
    }
}

/// The chat's opencode agents by draft ID, while the chat holds them, so
/// that selection actions run on the chat's server rather than a server of
/// their own. Clones share the agents.
#[derive(Clone, Default)]
pub struct ChatServers(Rc<RefCell<HashMap<String, Weak<OpencodeAgent>>>>);

impl ChatServers {
    /// Makes `agent` the one [`ChatServers::agent`] returns for draft `id`.
    pub fn register(&self, id: &str, agent: &Arc<OpencodeAgent>) {
        let mut agents = self.0.borrow_mut();
        agents.retain(|_, agent| agent.strong_count() > 0);
        agents.insert(id.to_owned(), Arc::downgrade(agent));
    }

    /// The chat's agent for draft `id`, while the chat holds it.
    pub fn agent(&self, id: &str) -> Option<Arc<OpencodeAgent>> {
        self.0.borrow().get(id)?.upgrade()
    }
}

/// The value of the variable `name`, ignoring case on Windows.
fn var<'a>(vars: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsString> {
    vars.iter()
        .find(|(k, _)| {
            if cfg!(windows) {
                k.eq_ignore_ascii_case(name)
            } else {
                k == name
            }
        })
        .map(|(_, v)| v)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// The `fake-opencode` binary of `draftmux-opencode-rpc`, built into
/// this target directory when it isn't there.
#[cfg(test)]
pub(crate) fn fake_server() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let dir = std::env::current_exe().unwrap();
            let dir = dir.parent().unwrap().parent().unwrap();
            let path = dir.join(format!("fake-opencode{}", std::env::consts::EXE_SUFFIX));
            if !path.is_file() {
                let status = Command::new(env!("CARGO"))
                    .args([
                        "build",
                        "-p",
                        "draftmux-opencode-rpc",
                        "--bin",
                        "fake-opencode",
                    ])
                    .status()
                    .unwrap();
                assert!(status.success() && path.is_file(), "building fake-opencode");
            }
            path
        })
        .clone()
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::*;

    fn script(path: &Path, version: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\necho '{version}'\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn vars(path: &[&Path], home: &Path) -> Vec<(OsString, OsString)> {
        vec![
            ("PATH".into(), std::env::join_paths(path).unwrap()),
            ("HOME".into(), home.into()),
        ]
    }

    fn found(vars: &[(OsString, OsString)]) -> Result<PathBuf, String> {
        find(vars, |program| version(program, vars))
    }

    #[test]
    fn reads_both_version_formats() {
        assert_eq!(parse_version("opencode v2.4.3\n").unwrap().major, 2);
        assert_eq!(parse_version("1.17.13\n").unwrap().major, 1);
        assert_eq!(parse_version("opencode\n"), None);
    }

    #[test]
    fn skips_opencode_1_for_a_later_opencode_2() {
        let tmp = tempfile::tempdir().unwrap();
        let (bin, home) = (tmp.path().join("bin"), tmp.path().join("home"));
        script(&bin.join("opencode"), "1.17.13");
        let installed = home.join(".opencode/bin/opencode");
        script(&installed, "opencode v2.4.3");
        assert_eq!(found(&vars(&[&bin], &home)).unwrap(), installed);

        // `opencode2` on PATH comes first.
        let alias = tmp.path().join("npm/opencode2");
        script(&alias, "opencode v2.5.0");
        let vars = vars(&[&bin, &tmp.path().join("npm")], &home);
        assert_eq!(found(&vars).unwrap(), alias);
    }

    #[test]
    fn names_the_opencode_1_it_found() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        script(&bin.join("opencode"), "1.17.13");
        let err = found(&vars(&[&bin], &tmp.path().join("home"))).unwrap_err();
        assert!(
            err.starts_with(
                "Draftmux needs opencode 2 or later, and found only opencode 1.17.13 at"
            ),
            "{err}"
        );
        assert!(err.contains("DRAFTMUX_OPENCODE"), "{err}");

        let err = found(&vars(&[], &tmp.path().join("home"))).unwrap_err();
        assert!(err.starts_with("opencode 2 wasn't found"), "{err}");
    }

    #[test]
    fn the_override_is_the_only_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        script(&bin.join("opencode"), "opencode v2.4.3");
        let old = tmp.path().join("old");
        script(&old, "1.17.13");
        let mut vars = vars(&[&bin], tmp.path());
        vars.push((OVERRIDE_VAR.into(), old.clone().into()));
        let err = found(&vars).unwrap_err();
        assert!(
            err.contains("DRAFTMUX_OPENCODE names opencode 1.17.13"),
            "{err}"
        );
        vars.last_mut().unwrap().1 = bin.join("opencode").into();
        assert_eq!(found(&vars).unwrap(), bin.join("opencode"));
    }
}
