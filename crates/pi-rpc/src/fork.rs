//! Creating a draft's session by forking the source pi or omp session,
//! once, at handoff.

use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::agent::{DraftProcess, Flavor, draft_process};
use crate::connection::{Connection, Message, STOP_TIMEOUT};
use crate::protocol::{self, Incoming, State, ThinkingLevel};

/// The fork of one handoff.
pub struct ForkSpec {
    /// pi, or omp with the command running `omp`. Each forks only its own
    /// sessions.
    pub flavor: Flavor,
    /// The source session file. pi only reads it, apart from adding a
    /// missing final newline.
    pub source: PathBuf,
    /// The draft's session dir; pi writes the new session file into it.
    pub session_dir: PathBuf,
    /// The bundled `pi-extension/draftmux.ts`.
    pub extension: PathBuf,
    /// The source's working directory, which pi stamps into the new session.
    pub cwd: PathBuf,
    /// The draft's profile, set as [`Flavor::set_profile`] sets it.
    pub agent_dir: PathBuf,
    pub draft_path: PathBuf,
    /// Without one, the fork continues on the source session's model.
    pub model: Option<ModelOverride>,
    /// How long pi gets to start and answer.
    pub timeout: Duration,
}

/// A model and thinking level the draft starts on instead of the source's.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelOverride {
    pub provider: String,
    pub model_id: String,
    pub thinking: ThinkingLevel,
}

/// A forked session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forked {
    pub session_file: PathBuf,
    /// Why the model override wasn't applied; the session continues on the
    /// source's model.
    pub warning: Option<String>,
}

/// Runs `<command> --mode rpc --fork <source> --session-dir <dir> -e <ext>`,
/// applies the model override with `set_model` and `set_thinking_level`, and
/// returns the new session file, which pi reports in `get_state` and is
/// directly in `spec.session_dir`. pi records the override in the session, so
/// later starts with `--session` keep it. pi has written the whole fork before
/// it answers `get_state`, so a refused override, such as a model the profile
/// lacks, is a warning rather than an error. pi has exited when this returns,
/// and images in tool results have been replaced with a note.
///
/// omp also gets `--model` with the source session's model, since it exits
/// when it can't restore it; it doesn't record a model given at startup, so
/// the override still goes through `set_model`. A fork omp started but
/// failed to finish is removed.
///
/// `command` is the base pi or omp command, as a
/// [`CommandFactory`](crate::CommandFactory) builds it. Errors are messages
/// for the user.
pub fn fork(mut command: Command, spec: &ForkSpec) -> Result<Forked, String> {
    let name = spec.flavor.name();
    command
        .arg("--mode")
        .arg("rpc")
        .arg("--fork")
        .arg(&spec.source)
        .arg("--session-dir")
        .arg(&spec.session_dir);
    let omp = matches!(spec.flavor, Flavor::Omp { .. });
    if omp && let Some(model) = crate::omp::session_model(&spec.source) {
        command.arg("--model").arg(model);
    }
    draft_process(
        &mut command,
        &DraftProcess {
            flavor: &spec.flavor,
            extension: &spec.extension,
            cwd: &spec.cwd,
            agent_dir: &spec.agent_dir,
            draft_path: &spec.draft_path,
            instructions: None,
            summary: None,
        },
    );
    let before = if omp {
        crate::omp::session_files(&spec.session_dir)
    } else {
        Vec::new()
    };
    let (tx, rx) = mpsc::channel();
    let conn = Connection::spawn(command, move |message| {
        let _ = tx.send(message);
    })
    .map_err(|err| format!("couldn't start {name}: {err}"))?;
    let mut rpc = Rpc {
        name,
        conn,
        rx,
        next_id: 0,
        deadline: Instant::now() + spec.timeout,
        timeout: spec.timeout,
        exited: false,
        dialog: None,
    };
    let result = rpc.run(spec);
    rpc.close();
    match &result {
        Ok(forked) => {
            // The session works either way, so a failure leaves it as forked.
            if let Err(err) = crate::images::strip_tool_result_images(&forked.session_file) {
                eprintln!(
                    "draftmux: couldn't leave images out of {}: {err}",
                    forked.session_file.display()
                );
            }
        }
        Err(_) if omp => {
            for file in crate::omp::session_files(&spec.session_dir) {
                if !before.contains(&file) {
                    crate::omp::remove_session(&file);
                }
            }
        }
        Err(_) => {}
    }
    result
}

struct Rpc {
    /// The agent's name in messages.
    name: &'static str,
    conn: Connection,
    rx: mpsc::Receiver<Message>,
    next_id: u64,
    deadline: Instant,
    timeout: Duration,
    exited: bool,
    /// The last extension dialog cancelled. pi 1.5.0 reads no commands until
    /// startup finishes, so a dialog shown during startup can't be answered
    /// and pi never replies.
    dialog: Option<String>,
}

impl Rpc {
    fn run(&mut self, spec: &ForkSpec) -> Result<Forked, String> {
        let state: State = serde_json::from_value(self.request(&protocol::Command::GetState)?)
            .map_err(|err| format!("unexpected get_state answer from {}: {err}", self.name))?;
        let file = match state.session_file {
            Some(file) if file.parent() == Some(&spec.session_dir) && file.is_file() => file,
            other => {
                return Err(format!(
                    "{} reported session file {} instead of a file in {}",
                    self.name,
                    other.map_or("none".into(), |file| file.display().to_string()),
                    spec.session_dir.display()
                ));
            }
        };
        let warning = spec.model.as_ref().and_then(|model| {
            self.request(&protocol::Command::SetModel {
                provider: model.provider.clone(),
                model_id: model.model_id.clone(),
            })
            .and_then(|_| {
                self.request(&protocol::Command::SetThinkingLevel {
                    level: model.thinking,
                })
            })
            .err()
            .map(|err| {
                format!(
                    "couldn't switch to {}/{}, so the draft continues on the session's model: {err}",
                    model.provider, model.model_id
                )
            })
        });
        Ok(Forked {
            session_file: file,
            warning,
        })
    }

    /// Sends `command` and waits for its answer's data.
    fn request(&mut self, command: &protocol::Command) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id.to_string();
        // A write fails when pi has exited; the exit is reported below.
        let _ = self.conn.send(command.to_line(&id));
        loop {
            let wait = self.deadline.saturating_duration_since(Instant::now());
            let message = match self.rx.recv_timeout(wait) {
                Ok(message) => message,
                Err(_) => {
                    let mut error = format!(
                        "{} didn't answer within {} s",
                        self.name,
                        self.timeout.as_secs_f32()
                    );
                    if let Some(title) = &self.dialog {
                        error.push_str(&format!(
                            "; an extension showed a dialog while {} started (\"{title}\"), \
                             which Draftmux can't answer",
                            self.name
                        ));
                    }
                    return Err(error);
                }
            };
            match message {
                Message::Line(Incoming::Response(response))
                    if response.id.as_ref() == Some(&id) =>
                {
                    return if response.success {
                        Ok(response.data.unwrap_or(Value::Null))
                    } else {
                        Err(format!(
                            "{} rejected {}: {}",
                            self.name,
                            response.command,
                            response.error.unwrap_or_default()
                        ))
                    };
                }
                Message::Line(Incoming::Dialog { id, title, .. }) => {
                    let _ = self.conn.send(protocol::cancel_dialog_line(&id));
                    self.dialog = Some(title);
                }
                Message::Line(_) => {}
                Message::Exited { status, stderr } => {
                    self.exited = true;
                    let mut error = format!("{} exited before answering ({status})", self.name);
                    if !stderr.is_empty() {
                        error.push_str(": ");
                        error.push_str(&stderr);
                    }
                    return Err(error);
                }
            }
        }
    }

    /// Stops pi and waits for it to exit.
    fn close(self) {
        let Rpc {
            conn,
            rx,
            mut exited,
            ..
        } = self;
        conn.stop();
        let deadline = Instant::now() + STOP_TIMEOUT + Duration::from_secs(1);
        while !exited {
            let wait = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(Message::Exited { .. }) => exited = true,
                Ok(Message::Line(_)) => {}
                Err(_) => {
                    eprintln!("pi-rpc: pi didn't exit after the fork");
                    return;
                }
            }
        }
    }
}
