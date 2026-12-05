//! One-off requests, each on a server of its own that stops once answered:
//! reading a session's directory and model, forking a session at handoff,
//! creating one, switching its model, listing opencode's models, and
//! answering a prompt from a session's context. A server starts in about
//! 0.2 s.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::agent::{ModelInfo, catalog, models as parse_models, switch_model_with};
use crate::http::{self, Client};
use crate::server::{self, Server};
use crate::{CommandFactory, Error, ModelRef};

/// How long a one-off server may take to print its address.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// A session [`fork`] created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forked {
    /// The new session's ID.
    pub session: String,
    /// Where the copy of the source ends, when opencode reports it.
    pub boundary: Option<Boundary>,
}

/// The last message of the source a fork copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boundary {
    pub message: String,
    /// The copy ends before `message` rather than with it.
    pub before: bool,
}

/// What [`session_info`] reads about a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// The directory the session works in.
    pub directory: PathBuf,
    /// The model the session runs on; `None` until one is chosen, when
    /// opencode's default applies.
    pub model: Option<ModelRef>,
}

/// Reads `session`'s working directory and model.
pub fn session_info(
    command: &CommandFactory,
    session: &str,
    timeout: Duration,
) -> Result<SessionInfo, Error> {
    with_server(command, timeout, |client| {
        let answer = client.get(&format!("/api/session/{session}"))?;
        let data = &answer["data"];
        let directory = data["location"]["directory"]
            .as_str()
            .ok_or_else(|| Error::Protocol("the session has no directory".into()))?;
        Ok(SessionInfo {
            directory: directory.into(),
            model: ModelRef::from_json(&data["model"]),
        })
    })
}

/// Forks `session` into an independent session holding its messages,
/// through the last or up to `before`, a message ID. The fork takes the
/// source's model and permission rules; `archived` hides it from
/// opencode's session lists. `timeout` bounds each request.
pub fn fork(
    command: &CommandFactory,
    session: &str,
    before: Option<&str>,
    archived: bool,
    timeout: Duration,
) -> Result<Forked, Error> {
    with_server(command, timeout, |client| {
        fork_with(client, session, before, archived)
    })
}

/// [`fork`] on a running server.
fn fork_with(
    client: &Client,
    session: &str,
    before: Option<&str>,
    archived: bool,
) -> Result<Forked, Error> {
    let body = match before {
        Some(before) => json!({"before": before}),
        None => json!({}),
    };
    let answer = client.post(&format!("/api/session/{session}/fork"), &body)?;
    let data = &answer["data"];
    let id = data["id"]
        .as_str()
        .ok_or_else(|| Error::Protocol("the fork has no session ID".into()))?;
    if archived {
        archive(client, id)?;
    }
    let boundary = &data["fork"]["boundary"];
    Ok(Forked {
        session: id.to_owned(),
        boundary: boundary["messageID"].as_str().map(|message| Boundary {
            message: message.to_owned(),
            before: boundary["type"] == "before",
        }),
    })
}

/// Creates an empty session in `directory`, on `model` or opencode's
/// default, and returns its ID. `archived` hides it from opencode's
/// session lists.
pub fn create_session(
    command: &CommandFactory,
    directory: &Path,
    model: Option<&ModelRef>,
    archived: bool,
    timeout: Duration,
) -> Result<String, Error> {
    with_server(command, timeout, |client| {
        create_with(client, directory, model, archived)
    })
}

/// [`create_session`] on a running server.
fn create_with(
    client: &Client,
    directory: &Path,
    model: Option<&ModelRef>,
    archived: bool,
) -> Result<String, Error> {
    let mut body = json!({"location": {"directory": directory}});
    if let Some(model) = model {
        body["model"] = model.to_json();
    }
    let answer = client.post("/api/session", &body)?;
    let id = answer["data"]["id"]
        .as_str()
        .ok_or_else(|| Error::Protocol("the new session has no ID".into()))?;
    if archived {
        archive(client, id)?;
    }
    Ok(id.to_owned())
}

/// Switches `session` to `model` from its next model call on, and returns
/// the model opencode then reports.
pub fn switch_model(
    command: &CommandFactory,
    session: &str,
    model: &ModelRef,
    timeout: Duration,
) -> Result<ModelRef, Error> {
    with_server(command, timeout, |client| {
        let data = switch_model_with(client, session, model)?;
        ModelRef::from_json(&data["model"])
            .ok_or_else(|| Error::Protocol("the session reports no model".into()))
    })
}

/// The models opencode offers, disabled ones left out. Its catalog loads
/// after the server starts, so this takes a few seconds.
pub fn models(command: &CommandFactory, timeout: Duration) -> Result<Vec<ModelInfo>, Error> {
    with_server(command, timeout, |client| {
        Ok(parse_models(&catalog(client)?))
    })
}

/// Answers `prompt` from `session`'s full context without adding to its
/// history, as for a selection action. Waits up to `timeout` for the
/// model.
///
/// opencode answers on the session's model. With `model`, the answer comes
/// from a temporary archived fork of the session switched to it, deleted
/// afterwards whether or not the answer came. opencode can't fork a session
/// without messages, so for one the temporary session is a new one in its
/// directory, which has the same (empty) context.
pub fn generate(
    command: &CommandFactory,
    session: &str,
    model: Option<&ModelRef>,
    prompt: &str,
    timeout: Duration,
) -> Result<String, Error> {
    with_server(command, timeout, |client| {
        match generate_with(client, session, model, prompt, timeout)? {
            Value::String(text) => Ok(text),
            _ => unreachable!(),
        }
    })
}

/// `generate` on a running server; the text as a JSON string.
pub(crate) fn generate_with(
    client: &Client,
    session: &str,
    model: Option<&ModelRef>,
    prompt: &str,
    timeout: Duration,
) -> Result<Value, Error> {
    let Some(model) = model else {
        return generate_on(client, session, prompt, timeout);
    };
    let empty = client.get(&format!("/api/session/{session}/message?limit=1"))?["data"]
        .as_array()
        .is_none_or(|messages| messages.is_empty());
    let (temporary, answer) = if empty {
        let info = client.get(&format!("/api/session/{session}"))?;
        let directory = info["data"]["location"]["directory"]
            .as_str()
            .ok_or_else(|| Error::Protocol("the session has no directory".into()))?;
        let temporary = create_with(client, Path::new(directory), Some(model), true)?;
        let answer = generate_on(client, &temporary, prompt, timeout);
        (temporary, answer)
    } else {
        let temporary = fork_with(client, session, None, true)?.session;
        let answer = switch_model_with(client, &temporary, model)
            .and_then(|_| generate_on(client, &temporary, prompt, timeout));
        (temporary, answer)
    };
    if let Err(err) = client.call("DELETE", &format!("/api/session/{temporary}"), None, None) {
        eprintln!("opencode-rpc: couldn't delete the temporary session {temporary}: {err}");
    }
    answer
}

/// `POST /api/session/:id/generate`.
fn generate_on(
    client: &Client,
    session: &str,
    prompt: &str,
    timeout: Duration,
) -> Result<Value, Error> {
    let mut answer = client.call(
        "POST",
        &format!("/api/session/{session}/generate"),
        Some(&json!({"prompt": prompt})),
        Some(timeout),
    )?;
    match answer["data"]["text"].take() {
        Value::String(text) => Ok(Value::String(text)),
        _ => Err(Error::Protocol("the answer has no text".into())),
    }
}

pub(crate) fn archive(client: &Client, session: &str) -> Result<(), Error> {
    client
        .patch(
            &format!("/api/session/{session}"),
            &json!({"archived": true}),
        )
        .map(|_| ())
}

/// Runs `request` on a server started for it, then stops the server.
fn with_server<T>(
    command: &CommandFactory,
    timeout: Duration,
    request: impl FnOnce(&Client) -> Result<T, Error>,
) -> Result<T, Error> {
    let password = http::password()?;
    let (server, address) = Server::spawn(command(), &password, |_, _| {})
        .map_err(|err| Error::Spawn(err.to_string()))?;
    let answer = (|| {
        let address = address.wait(STARTUP_TIMEOUT).map_err(Error::Startup)?;
        let client = Client::new(&address, &password, timeout);
        server::check_version(&client).map_err(Error::Startup)?;
        request(&client)
    })();
    server.stop();
    answer
}
