//! Session files as oh-my-pi (`omp`) keeps them. omp speaks pi's RPC
//! protocol, but it resumes only a session file with a header, exits when it
//! can't restore the session's model, and leaves a lock file next to each
//! session it opened.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};

/// Whether `name` is the lock file omp leaves next to a session file it
/// opened (`.<name>.jsonl.lock.os`), which is no session of its own.
pub fn is_lock_file(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with('.') && name.ends_with(".jsonl.lock.os")
}

/// The model the session at `file` is on, as omp's `--model` takes it
/// (`provider/id`): the last model change of the default role, in omp's
/// form (`model`) or pi's (`provider` and `modelId`). None when the session
/// names none or can't be read.
pub fn session_model(file: &Path) -> Option<String> {
    let text = fs::read_to_string(file).ok()?;
    text.lines()
        .rev()
        // Cheap check before parsing: most entries are messages.
        .filter(|line| line.contains("\"model_change\""))
        .find_map(|line| {
            let entry: Value = serde_json::from_str(line).ok()?;
            if entry["type"] != "model_change"
                || !matches!(
                    entry.get("role").and_then(Value::as_str),
                    None | Some("default")
                )
            {
                return None;
            }
            match entry["model"].as_str() {
                Some(model) => Some(model.to_owned()),
                None => Some(format!(
                    "{}/{}",
                    entry["provider"].as_str()?,
                    entry["modelId"].as_str()?
                )),
            }
        })
}

/// Creates a new, empty omp session for `cwd` in `dir`, named as omp names
/// its sessions (`<timestamp>_<id>.jsonl`), and returns its path. Without a
/// model change omp starts it on the profile's default model.
pub fn new_session(dir: &Path, cwd: &Path) -> io::Result<PathBuf> {
    let id = uuid::Uuid::now_v7().to_string();
    let now = Utc::now();
    let stamp = now.format("%Y-%m-%dT%H-%M-%S-%3fZ");
    let file = dir.join(format!("{stamp}_{id}.jsonl"));
    fs::create_dir_all(dir)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)?;
    write_header(&file, cwd, &id, now)?;
    Ok(file)
}

/// Writes a session header into `file` when it is missing or empty, since
/// omp resumes only a session file that has one.
pub(crate) fn ensure_header(file: &Path, cwd: &Path) -> io::Result<()> {
    if fs::metadata(file).is_ok_and(|meta| meta.len() > 0) {
        return Ok(());
    }
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    write_header(file, cwd, &uuid::Uuid::now_v7().to_string(), Utc::now())
}

fn write_header(file: &Path, cwd: &Path, id: &str, at: chrono::DateTime<Utc>) -> io::Result<()> {
    let header = json!({
        "type": "session",
        "version": 3,
        "id": id,
        "timestamp": at.to_rfc3339_opts(SecondsFormat::Millis, true),
        "cwd": cwd,
    });
    fs::write(file, format!("{header}\n"))
}

/// The session files in `dir`, lock files left out.
pub(crate) fn session_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension() == Some("jsonl".as_ref())
                && path.file_name().is_some_and(|name| !is_lock_file(name))
        })
        .collect()
}

/// Removes the session file `file` and the lock file omp left next to it.
pub(crate) fn remove_session(file: &Path) {
    let lock = file.file_name().map(|name| {
        let mut lock = std::ffi::OsString::from(".");
        lock.push(name);
        lock.push(".lock.os");
        file.with_file_name(lock)
    });
    for path in [Some(file.to_path_buf()), lock].into_iter().flatten() {
        if let Err(err) = fs::remove_file(&path)
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("pi-rpc: couldn't remove {}: {err}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_files() {
        assert!(is_lock_file(".2026_x.jsonl.lock.os".as_ref()));
        assert!(!is_lock_file("2026_x.jsonl".as_ref()));
        assert!(!is_lock_file(".2026_x.jsonl".as_ref()));
    }

    #[test]
    fn session_model_is_the_last_default_change() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        let lines = [
            r#"{"type":"title","v":1,"title":""}"#,
            r#"{"type":"session","version":3,"id":"s","cwd":"/w"}"#,
            r#"{"type":"model_change","id":"1","model":"anthropic/claude-haiku-4-5"}"#,
            r#"{"type":"message","id":"2","message":{"role":"user","content":"model_change"}}"#,
            r#"{"type":"model_change","id":"3","model":"openai/gpt-6","role":"default"}"#,
            r#"{"type":"model_change","id":"4","model":"openai/gpt-6-mini","role":"smol"}"#,
        ];
        fs::write(&file, lines.join("\n")).unwrap();
        assert_eq!(session_model(&file).as_deref(), Some("openai/gpt-6"));

        // pi's form, as a session converted for pi names its model.
        fs::write(
            &file,
            r#"{"type":"model_change","id":"1","provider":"anthropic","modelId":"claude-opus-5-5"}"#,
        )
        .unwrap();
        assert_eq!(
            session_model(&file).as_deref(),
            Some("anthropic/claude-opus-5-5")
        );

        fs::write(&file, r#"{"type":"session","version":3,"id":"s"}"#).unwrap();
        assert_eq!(session_model(&file), None);
        assert_eq!(session_model(&dir.path().join("missing.jsonl")), None);
    }

    #[test]
    fn header_is_written_only_into_a_missing_or_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session/s.jsonl");
        ensure_header(&file, Path::new("/work")).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        let header: Value = serde_json::from_str(text.trim_end()).unwrap();
        assert_eq!(header["type"], "session");
        assert_eq!(header["version"], 3);
        assert_eq!(header["cwd"], "/work");
        assert!(header["id"].as_str().is_some_and(|id| !id.is_empty()));

        ensure_header(&file, Path::new("/elsewhere")).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), text);

        fs::write(&file, "").unwrap();
        ensure_header(&file, Path::new("/work")).unwrap();
        assert!(fs::read_to_string(&file).unwrap().contains("\"session\""));
    }

    #[test]
    fn new_sessions_and_their_removal() {
        let dir = tempfile::tempdir().unwrap();
        let file = new_session(dir.path(), Path::new("/work")).unwrap();
        assert_eq!(file.parent(), Some(dir.path()));
        let lock = dir.path().join(format!(
            ".{}.lock.os",
            file.file_name().unwrap().to_str().unwrap()
        ));
        fs::write(&lock, "").unwrap();
        assert_eq!(session_files(dir.path()), [file.clone()]);

        remove_session(&file);
        assert!(!file.exists());
        assert!(!lock.exists());
    }
}
