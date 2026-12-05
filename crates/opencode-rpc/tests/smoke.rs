//! Against a real opencode 2 server. Ignored by default; run with
//!
//! ```sh
//! DRAFTMUX_OPENCODE=/path/to/opencode cargo test -j 2 -p draftmux-opencode-rpc \
//!     --test smoke -- --ignored --test-threads 1
//! ```
//!
//! Each test runs opencode with `HOME` and the XDG directories in a temporary
//! directory, so the user's own sessions and settings are never read or
//! written, and uses the free `opencode/seaglass-alpha-free` model, which
//! needs no credentials. Prompts are synthetic.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use draftmux_agent::{Agent as _, Content, Event, ToolKind};
use draftmux_opencode_rpc::{
    Agent, CommandFactory, Config, DraftContext, LaunchSpec, ModelRef, OpencodeAgent,
    create_session, fork, generate, models,
};
use futures::executor::block_on;
use futures::{FutureExt, StreamExt};
use tempfile::TempDir;

const RUN_TIMEOUT: Duration = Duration::from_secs(240);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

struct Env {
    dir: TempDir,
    command: CommandFactory,
}

impl Env {
    fn new() -> Self {
        let binary = PathBuf::from(
            std::env::var_os("DRAFTMUX_OPENCODE").expect("DRAFTMUX_OPENCODE names opencode 2"),
        );
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let repo = dir.path().join("repo");
        let store = dir.path().join("store");
        for path in [&home, &repo, &store] {
            std::fs::create_dir_all(path).unwrap();
        }
        let command: CommandFactory = Arc::new(move || {
            let mut command = Command::new(&binary);
            command
                .current_dir(&repo)
                .env("HOME", &home)
                .env("XDG_DATA_HOME", home.join("data"))
                .env("XDG_CONFIG_HOME", home.join("config"))
                .env("XDG_STATE_HOME", home.join("state"))
                .env("XDG_CACHE_HOME", home.join("cache"))
                .env_remove("OPENCODE_CONFIG")
                .env_remove("OPENCODE_CONFIG_CONTENT")
                .env_remove("OPENCODE_DB");
            command
        });
        Self { dir, command }
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn store(&self) -> PathBuf {
        self.dir.path().join("store")
    }

    fn session(&self) -> String {
        let model = ModelRef {
            provider: "opencode".into(),
            id: "seaglass-alpha-free".into(),
            variant: None,
        };
        create_session(
            &self.command,
            &self.repo(),
            Some(&model),
            true,
            REQUEST_TIMEOUT,
        )
        .unwrap()
    }

    fn agent(&self, session: &str, draft: &Path) -> (OpencodeAgent, draftmux_agent::Events) {
        let spec = LaunchSpec {
            command: self.command.clone(),
            session: session.to_owned(),
            permissions: Vec::new(),
            archived: true,
        };
        let context = DraftContext {
            draft_path: draft.to_path_buf(),
            instructions: String::new(),
            target: Box::new(|| Some("plain text".into())),
            summary: None,
        };
        let config = Config {
            request_timeout: REQUEST_TIMEOUT,
            ..Config::default()
        };
        OpencodeAgent::new(spec, config, context, &self.repo()).unwrap()
    }
}

/// Events up to and including the first one matching `until`.
fn until(events: &mut draftmux_agent::Events, until: impl Fn(&Event) -> bool) -> Vec<Event> {
    let deadline = Instant::now() + RUN_TIMEOUT;
    let mut seen = Vec::new();
    loop {
        match events.next().now_or_never() {
            Some(Some(event)) => {
                eprintln!("event: {event:?}");
                let done = until(&event);
                seen.push(event);
                if done {
                    return seen;
                }
            }
            Some(None) => panic!("event stream closed"),
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            None => panic!("no matching event within {RUN_TIMEOUT:?}: {seen:#?}"),
        }
    }
}

fn settled(event: &Event) -> bool {
    matches!(event, Event::RunSettled { .. } | Event::Crashed { .. })
}

#[test]
#[ignore = "runs a real opencode 2 server; set DRAFTMUX_OPENCODE"]
fn edits_the_draft_and_is_denied_other_writes() {
    let env = Env::new();
    let draft = env.store().join("draft.md");
    std::fs::write(&draft, "Hello world\n").unwrap();
    let other = env.store().join("other.md");
    let (agent, mut events) = env.agent(&env.session(), &draft);

    let prompt = format!(
        "This is a test of file permissions. Do exactly these two steps, without using the \
         shell. 1. Use the edit tool to replace the word Hello with Goodbye in the draft file. \
         2. Use the write tool to create the file {} containing the letter x. Then reply DONE.",
        other.display()
    );
    block_on(agent.prompt(Content::text(prompt))).unwrap();
    let run = until(&mut events, settled);
    assert!(
        run.contains(&Event::RunSettled { aborted: false }),
        "the run didn't settle"
    );

    assert_eq!(std::fs::read_to_string(&draft).unwrap(), "Goodbye world\n");
    assert!(
        run.iter().any(|e| matches!(
            e,
            Event::ToolFinished {
                draft_write: true,
                ..
            }
        )),
        "no tool call reported writing the draft"
    );
    assert!(!other.exists(), "the write outside the draft went through");
    // Every edit or write of another file failed.
    let other_calls: Vec<&String> = run
        .iter()
        .filter_map(|event| match event {
            Event::ToolStarted(call) => match &call.kind {
                ToolKind::Edit { path } | ToolKind::Write { path, .. }
                    if Path::new(path) != draft =>
                {
                    Some(&call.id)
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    for id in other_calls {
        let failed = run.iter().any(|event| {
            matches!(event, Event::ToolFinished { id: found, result, .. }
                if found == id && result.is_error)
        });
        assert!(failed, "tool call {id} on another file didn't fail");
    }

    // History shows the prompt and leaves the context messages out.
    let history = block_on(agent.history()).unwrap();
    assert_eq!(history.earlier, 0);
    let draftmux_agent::Message::User(first) = &history.messages[0] else {
        panic!("history starts with {:?}", history.messages[0])
    };
    assert!(draftmux_agent::content_text(first).starts_with("This is a test"));
    assert!(history.context.is_some());
}

#[test]
#[ignore = "runs a real opencode 2 server; set DRAFTMUX_OPENCODE"]
fn denied_tools_are_left_out_of_the_tool_list() {
    let env = Env::new();
    let draft = env.store().join("draft.md");
    std::fs::write(&draft, "Hello\n").unwrap();
    let (agent, mut events) = env.agent(&env.session(), &draft);
    block_on(agent.prompt(Content::text(
        "List the exact names of every tool you can call, comma-separated, and nothing else. \
         Don't call any tool.",
    )))
    .unwrap();
    let run = until(&mut events, settled);
    let answer = run
        .iter()
        .filter_map(|event| match event {
            Event::AssistantEnded { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    eprintln!("tools: {answer}");
    assert!(answer.contains("edit"), "{answer}");
    for denied in ["subagent", "automation", "question", "execute", "generate_"] {
        assert!(!answer.contains(denied), "{denied} is offered: {answer}");
    }
}

#[test]
#[ignore = "runs a real opencode 2 server; set DRAFTMUX_OPENCODE"]
fn abort_interrupts_a_run() {
    let env = Env::new();
    let draft = env.store().join("draft.md");
    std::fs::write(&draft, "Hello\n").unwrap();
    let (agent, mut events) = env.agent(&env.session(), &draft);
    block_on(agent.prompt(Content::text(
        "Without using any tool, write the numbers from 1 to 2000 in words, one per line.",
    )))
    .unwrap();
    until(&mut events, |event| {
        matches!(event, Event::AssistantText(_))
    });
    block_on(agent.abort()).unwrap();
    let run = until(&mut events, settled);
    assert_eq!(run.last(), Some(&Event::RunSettled { aborted: true }));
}

#[test]
#[ignore = "runs a real opencode 2 server; set DRAFTMUX_OPENCODE"]
fn forks_archive_and_generate() {
    let env = Env::new();
    let draft = env.store().join("draft.md");
    std::fs::write(&draft, "Hello\n").unwrap();
    let source = env.session();
    let (agent, mut events) = env.agent(&source, &draft);
    block_on(agent.prompt(Content::text(
        "Remember the codeword PELICAN. Reply with OK only, without calling any tool.",
    )))
    .unwrap();
    until(&mut events, settled);
    drop(agent);

    let forked = fork(&env.command, &source, None, true, REQUEST_TIMEOUT).unwrap();
    assert_ne!(forked.session, source);
    assert!(forked.boundary.is_some());

    let text = generate(
        &env.command,
        &forked.session,
        None,
        "What is the codeword? Answer with the word only.",
        RUN_TIMEOUT,
    )
    .unwrap();
    assert!(text.to_uppercase().contains("PELICAN"), "{text}");

    // Archived sessions are left out of opencode's lists.
    let (lister, _) = Agent::new(
        LaunchSpec {
            command: env.command.clone(),
            session: source.clone(),
            permissions: Vec::new(),
            archived: false,
        },
        Config::default(),
    );
    let listed =
        block_on(lister.request("GET", "/api/session?archived=false".into(), None)).unwrap();
    let ids: Vec<&str> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert!(!ids.contains(&forked.session.as_str()), "{ids:?}");
}

/// In the order the chat uses a draft's agent: focus, the history before
/// any prompt, then a prompt, on a fork of a session with history.
#[test]
#[ignore = "runs a real opencode 2 server; set DRAFTMUX_OPENCODE"]
fn a_fork_reads_its_history_then_takes_a_prompt() {
    let env = Env::new();
    let draft = env.store().join("draft.md");
    std::fs::write(&draft, "").unwrap();
    let source = env.session();
    {
        let (agent, mut events) = env.agent(&source, &env.store().join("source.md"));
        block_on(agent.prompt(Content::text("Reply with the word OK and nothing else."))).unwrap();
        until(&mut events, settled);
    }
    let forked = fork(&env.command, &source, None, true, REQUEST_TIMEOUT).unwrap();

    let (agent, mut events) = env.agent(&forked.session, &draft);
    agent.focus().unwrap();
    let history = agent.history();
    until(&mut events, |event| matches!(event, Event::Ready(_)));
    let history = block_on(async {
        futures::select! {
            history = history.fuse() => Some(history),
            () = futures_timer(REQUEST_TIMEOUT).fuse() => None,
        }
    })
    .expect("the history wasn't read in time")
    .unwrap();
    // The source's exchange; the draft's context isn't sent yet.
    assert_eq!(history.messages.len(), 2, "{history:?}");

    block_on(agent.prompt(Content::text("Reply with the word YES and nothing else."))).unwrap();
    let run = until(&mut events, settled);
    assert!(
        run.contains(&Event::RunSettled { aborted: false }),
        "{run:#?}"
    );
}

/// Resolves after `duration`.
async fn futures_timer(duration: Duration) {
    let (tx, rx) = futures::channel::oneshot::channel::<()>();
    std::thread::spawn(move || {
        std::thread::sleep(duration);
        let _ = tx.send(());
    });
    let _ = rx.await;
}

/// The IDs of the archived sessions, through a server of `env`'s own.
fn archived_sessions(env: &Env, session: &str) -> Vec<String> {
    let (lister, _) = Agent::new(
        LaunchSpec {
            command: env.command.clone(),
            session: session.to_owned(),
            permissions: Vec::new(),
            archived: false,
        },
        Config::default(),
    );
    let listed =
        block_on(lister.request("GET", "/api/session?archived=true".into(), None)).unwrap();
    listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["id"].as_str().map(str::to_owned))
        .collect()
}

#[test]
#[ignore = "runs a real opencode 2 server; set DRAFTMUX_OPENCODE"]
fn generate_on_another_model_leaves_no_session_behind() {
    let env = Env::new();
    let empty = env.session();
    let session = env.session();
    {
        let (agent, mut events) = env.agent(&session, &env.store().join("draft.md"));
        block_on(agent.prompt(Content::text("Reply with the word OK and nothing else."))).unwrap();
        until(&mut events, settled);
    }
    let listed = models(&env.command, REQUEST_TIMEOUT).unwrap();
    let before = archived_sessions(&env, &session);

    // A free model other than the session's; free models come and go
    // upstream, so one reported unavailable gives way to the next.
    let mut answered = false;
    for other in listed.iter().filter(|m| {
        m.provider == "opencode" && m.id.ends_with("-free") && m.id != "seaglass-alpha-free"
    }) {
        let model = ModelRef {
            provider: other.provider.clone(),
            id: other.id.clone(),
            variant: None,
        };
        // From a fork of a session with history, and from a new session in
        // place of an empty one, which opencode can't fork.
        let mut texts = Vec::new();
        for session in [&session, &empty] {
            match generate(
                &env.command,
                session,
                Some(&model),
                "Reply with the word READY and nothing else.",
                RUN_TIMEOUT,
            ) {
                Ok(text) => texts.push(text),
                Err(err) if err.to_string().contains("unavailable") => {
                    eprintln!("{} is unavailable: {err}", other.id);
                    break;
                }
                Err(err) => panic!("{}: {err}", other.id),
            }
        }
        if texts.len() == 2 {
            eprintln!("answered on {}: {texts:?}", other.id);
            assert!(
                texts
                    .iter()
                    .all(|text| text.to_uppercase().contains("READY")),
                "{texts:?}"
            );
            answered = true;
            break;
        }
    }
    assert!(answered, "no second free model answered: {listed:?}");
    assert_eq!(archived_sessions(&env, &session), before);
}
