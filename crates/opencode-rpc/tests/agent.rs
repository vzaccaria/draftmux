//! [`OpencodeAgent`] and the session functions against `fake-opencode`
//! replaying scripts shaped like opencode 2.4.3's answers and events.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use draftmux_agent::{
    Agent as _, Content, ErrorKind, Event, Message, Model, State, Stop, ToolCall, ToolKind,
};
use draftmux_opencode_rpc::{
    CommandFactory, Config, DraftContext, Error, LaunchSpec, ModelRef, OpencodeAgent, SessionInfo,
    create_session, fork, generate, models, session_info, switch_model,
};
use futures::executor::block_on;
use futures::{FutureExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(10);
const SESSION: &str = "ses_1";

struct Harness {
    agent: OpencodeAgent,
    events: draftmux_agent::Events,
    spawns: Arc<AtomicUsize>,
    dir: TempDir,
}

/// A command running `fake-opencode` with `scripts[n]` on its `n`th start,
/// recording to `record.<n>`.
fn command(dir: &TempDir, scripts: &[&str], spawns: Arc<AtomicUsize>) -> CommandFactory {
    let paths: Vec<PathBuf> = scripts
        .iter()
        .enumerate()
        .map(|(i, script)| {
            let path = dir.path().join(format!("script-{i}"));
            std::fs::write(&path, script).unwrap();
            path
        })
        .collect();
    let record = dir.path().join("record");
    Arc::new(move || {
        let n = spawns.fetch_add(1, Ordering::SeqCst);
        let mut command = Command::new(env!("CARGO_BIN_EXE_fake-opencode"));
        command.env_clear();
        #[cfg(windows)]
        command.env("SystemRoot", std::env::var_os("SystemRoot").unwrap());
        command
            .env("FAKE_OPENCODE_SCRIPT", &paths[n])
            .env("FAKE_OPENCODE_RECORD", record.with_extension(n.to_string()))
            .env("OPENCODE_SERVER_PASSWORD", "stale");
        command
    })
}

impl Harness {
    fn new(scripts: &[&str]) -> Self {
        Self::with_config(scripts, Config::default())
    }

    fn with_config(scripts: &[&str], config: Config) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let spawns = Arc::new(AtomicUsize::new(0));
        let draft = dir.path().join("store/draft.md");
        std::fs::create_dir_all(draft.parent().unwrap()).unwrap();
        std::fs::write(&draft, "Hello\n").unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let spec = LaunchSpec {
            command: command(&dir, scripts, spawns.clone()),
            session: SESSION.into(),
            permissions: Vec::new(),
            archived: true,
        };
        let context = DraftContext {
            draft_path: draft,
            instructions: "Be brief.".into(),
            target: Box::new(|| Some("plain text".into())),
            summary: None,
        };
        let (agent, events) = OpencodeAgent::new(spec, config, context, &repo).unwrap();
        Self {
            agent,
            events,
            spawns,
            dir,
        }
    }

    fn draft(&self) -> PathBuf {
        self.dir.path().join("store/draft.md")
    }

    fn record_path(&self, n: usize) -> PathBuf {
        self.dir.path().join("record").with_extension(n.to_string())
    }

    fn record(&self, n: usize) -> Value {
        let path = self.record_path(n);
        wait_for(|| path.exists());
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// The requests server `n` received so far.
    fn requests(&self, n: usize) -> Vec<Value> {
        let path = self.record_path(n).with_extension(format!("{n}.requests"));
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Whether server `n` saw stdin close.
    fn saw_eof(&self, n: usize) -> bool {
        self.record_path(n)
            .with_extension(format!("{n}.eof"))
            .exists()
    }

    fn next(&mut self) -> Event {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.events.next().now_or_never() {
                Some(Some(event)) => return event,
                Some(None) => panic!("event stream closed"),
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
                None => panic!("no event within {TIMEOUT:?}"),
            }
        }
    }

    /// Events up to and including the first one matching `until`.
    fn until(&mut self, until: impl Fn(&Event) -> bool) -> Vec<Event> {
        let mut events = Vec::new();
        loop {
            let event = self.next();
            let done = until(&event);
            events.push(event);
            if done {
                return events;
            }
        }
    }
}

fn wait_for(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "condition not met in time");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn event(kind: &str, data: Value) -> String {
    let mut data = data;
    data["sessionID"] = json!(SESSION);
    format!("event {}", json!({"type": kind, "data": data}))
}

fn ready() -> Event {
    Event::Ready(State {
        model: Some(Model {
            provider: "p".into(),
            id: "m".into(),
        }),
        thinking: None,
        running: None,
    })
}

const PROMPT_ACCEPTED: &str = r#"< 200 {"data": {"id": "msg_1", "type": "user"}}"#;

#[test]
fn a_run_maps_to_contract_events() {
    let mut h = Harness::new(&["placeholder"]);
    let draft = h.draft();
    let script = [
        "> POST /api/session/ses_1/prompt".to_owned(),
        PROMPT_ACCEPTED.into(),
        event(
            "session.inbox.enqueued",
            json!({"inboxID": "in_1", "item": {"type": "user", "payload": {"text": "shorten it"}}}),
        ),
        event("session.execution.started", json!({})),
        event("session.inbox.delivered", json!({"inboxID": "in_0"})),
        event("session.inbox.delivered", json!({"inboxID": "in_1"})),
        event("session.step.started", json!({"assistantMessageID": "msg_2"})),
        event("session.reasoning.delta", json!({"delta": "hmm"})),
        event("session.text.started", json!({"ordinal": 0})),
        event("session.text.delta", json!({"delta": "Short"})),
        event("session.text.delta", json!({"delta": "ening."})),
        event("session.text.ended", json!({"text": "Shortening."})),
        event("session.tool.input.started", json!({"id": "t1", "name": "edit"})),
        event(
            "session.tool.called",
            json!({"id": "t1", "input": {"path": draft, "oldString": "Hello", "newString": "Hi"}, "executed": true}),
        ),
        event(
            "session.tool.success",
            json!({"id": "t1", "content": [{"type": "text", "text": "Edited."}],
                   "metadata": {"files": [{"file": draft, "patch": "@@ -1 +1 @@\n-Hello\n+Hi"}]}}),
        ),
        event("session.tool.input.started", json!({"id": "t2", "name": "write"})),
        event(
            "session.tool.called",
            json!({"id": "t2", "input": {"path": "/elsewhere/x.md", "content": "x"}, "executed": true}),
        ),
        event(
            "session.tool.failed",
            json!({"id": "t2", "error": {"type": "permission.rejected", "message": "Permission denied: edit"}}),
        ),
        event(
            "session.step.ended",
            json!({"finish": "tool-calls", "tokens": {"input": 10, "output": 5, "reasoning": 1, "cache": {"read": 100, "write": 4}}}),
        ),
        event("session.step.started", json!({"assistantMessageID": "msg_3"})),
        event("session.text.started", json!({"ordinal": 0})),
        event("session.text.delta", json!({"delta": "Done."})),
        event("session.text.ended", json!({"text": "Done."})),
        event("session.text.started", json!({"ordinal": 1})),
        event("session.text.delta", json!({"delta": "Anything else?"})),
        event("session.text.ended", json!({"text": "Anything else?"})),
        event(
            "session.step.ended",
            json!({"finish": "stop", "tokens": {"input": 20, "output": 5, "reasoning": 0, "cache": {"read": 100, "write": 0}}}),
        ),
        event("session.execution.succeeded", json!({})),
    ]
    .join("\n");
    std::fs::write(h.dir.path().join("script-0"), script).unwrap();

    let content = vec![
        Content::Text("shorten it".into()),
        Content::Image(draftmux_agent::Image {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        }),
    ];
    let prompted = block_on(h.agent.prompt(content)).unwrap();
    assert_eq!(prompted, draftmux_agent::Prompted::Running);
    let events = h.until(|event| matches!(event, Event::RunSettled { .. }));
    let draft = h.draft().display().to_string();
    assert_eq!(
        events,
        vec![
            ready(),
            Event::RunStarted,
            Event::UserMessage(vec![Content::Text("shorten it".into())]),
            Event::AssistantStarted,
            Event::AssistantText("Short".into()),
            Event::AssistantText("ening.".into()),
            Event::ToolStarted(ToolCall {
                id: "t1".into(),
                kind: ToolKind::Edit {
                    path: draft.clone()
                },
            }),
            match_tool_finished(&events, "t1"),
            Event::ToolStarted(ToolCall {
                id: "t2".into(),
                kind: ToolKind::Write {
                    path: "/elsewhere/x.md".into(),
                    content: "x".into()
                },
            }),
            match_tool_finished(&events, "t2"),
            Event::Context(120),
            Event::AssistantEnded {
                text: "Shortening.".into(),
                stop: Stop::Completed
            },
            Event::AssistantStarted,
            Event::AssistantText("Done.".into()),
            Event::AssistantBlock,
            Event::AssistantText("Anything else?".into()),
            Event::Context(125),
            Event::AssistantEnded {
                text: "Done.\n\nAnything else?".into(),
                stop: Stop::Completed
            },
            Event::RunSettled { aborted: false },
        ]
    );
    let Event::ToolFinished {
        result,
        draft_write,
        ..
    } = match_tool_finished(&events, "t1")
    else {
        unreachable!()
    };
    assert!(draft_write);
    assert!(!result.is_error);
    assert_eq!(result.output, "Edited.");
    assert_eq!(result.patch.as_deref(), Some("@@ -1 +1 @@\n-Hello\n+Hi"));
    assert!(result.duration.is_some());
    let Event::ToolFinished {
        result,
        draft_write,
        ..
    } = match_tool_finished(&events, "t2")
    else {
        unreachable!()
    };
    assert!(!draft_write);
    assert!(result.is_error);
    assert_eq!(result.output, "Permission denied: edit");

    // The server was started as opencode's, with a password of its own.
    let record = h.record(0);
    assert_eq!(record["args"], json!(["serve", "--stdio", "--port", "0"]));
    let password = record["env"]["OPENCODE_PASSWORD"].as_str().unwrap();
    assert!(password.len() >= 32);
    assert!(record["env"]["OPENCODE_SERVER_PASSWORD"].is_null());

    // Subscribed, then set up the session, then the context and prompt.
    let requests = h.requests(0);
    assert!(requests.iter().all(|r| r["authorized"] == true));
    let calls: Vec<String> = requests
        .iter()
        .map(|r| {
            format!(
                "{} {}",
                r["method"].as_str().unwrap(),
                r["path"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            "GET /api/info",
            "GET /api/event",
            "PATCH /api/session/ses_1",
            "GET /api/session/ses_1",
            "POST /api/session/ses_1/synthetic",
            "POST /api/session/ses_1/synthetic",
            "POST /api/session/ses_1/synthetic",
            "POST /api/session/ses_1/prompt",
            "PATCH /api/session/ses_1",
        ]
    );
    let setup = &requests[2]["body"];
    assert_eq!(setup["archived"], true);
    let rules = setup["permissions"].as_array().unwrap();
    assert_eq!(
        rules[0],
        json!({"action": "edit", "resource": "*", "effect": "deny"})
    );
    assert!(rules.contains(
        &json!({"action": "edit", "resource": draft.replace('\\', "/"), "effect": "allow"})
    ));
    assert!(
        rules.contains(
            &json!({"action": "edit", "resource": "../store/draft.md", "effect": "allow"})
        )
    );
    assert!(rules.contains(&json!({"action": "execute", "resource": "*", "effect": "deny"})));
    let synthetic: Vec<&Value> = requests[4..7].iter().map(|r| &r["body"]).collect();
    assert_eq!(
        synthetic[0]["metadata"],
        json!({"draftmux": "instructions"})
    );
    assert_eq!(synthetic[0]["resume"], false);
    assert!(synthetic[0]["text"].as_str().unwrap().contains(&draft));
    assert_eq!(
        synthetic[1]["text"],
        "<draftmux-context>\nTarget platform: plain text\n</draftmux-context>"
    );
    assert_eq!(
        synthetic[2]["text"],
        "<draftmux-draft>\nHello\n</draftmux-draft>"
    );
    assert_eq!(
        requests[7]["body"],
        json!({"text": "shorten it", "files": [{"uri": "data:image/png;base64,AAAA"}]})
    );
    assert_eq!(requests[8]["body"], json!({"archived": true}));
}

fn match_tool_finished(events: &[Event], id: &str) -> Event {
    events
        .iter()
        .find(|event| matches!(event, Event::ToolFinished { id: found, .. } if found == id))
        .cloned()
        .unwrap_or_else(|| panic!("no ToolFinished for {id}"))
}

#[test]
fn the_rules_go_once_and_the_draft_when_it_changed() {
    let accepted = format!(
        "> POST /api/session/ses_1/prompt\n{PROMPT_ACCEPTED}\n{}\n{}",
        event("session.execution.started", json!({})),
        event("session.execution.succeeded", json!({}))
    );
    let script = [accepted.as_str(); 3].join("\n");
    let mut h = Harness::new(&[&script]);
    block_on(h.agent.prompt(Content::text("a"))).unwrap();
    h.until(|event| matches!(event, Event::RunSettled { .. }));
    block_on(h.agent.prompt(Content::text("b"))).unwrap();
    h.until(|event| matches!(event, Event::RunSettled { .. }));
    std::fs::write(h.draft(), "Edited by the user\n").unwrap();
    block_on(h.agent.prompt(Content::text("c"))).unwrap();
    h.until(|event| matches!(event, Event::RunSettled { .. }));

    let kinds: Vec<String> = h
        .requests(0)
        .iter()
        .filter(|r| r["method"] == "POST")
        .map(|r| match r["body"]["metadata"]["draftmux"].as_str() {
            Some(kind) => kind.to_owned(),
            None => r["body"]["text"].as_str().unwrap().to_owned(),
        })
        .collect();
    assert_eq!(
        kinds,
        ["instructions", "context", "draft", "a", "b", "draft", "c"]
    );
}

#[test]
fn a_prompt_while_running_is_busy() {
    let script = format!(
        "> POST /api/session/ses_1/prompt\n{PROMPT_ACCEPTED}\n{}",
        event("session.execution.started", json!({}))
    );
    let mut h = Harness::new(&[&script]);
    block_on(h.agent.prompt(Content::text("a"))).unwrap();
    h.until(|event| matches!(event, Event::RunStarted));
    let err = block_on(h.agent.prompt(Content::text("b"))).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert_eq!(err.message, Error::Busy.to_string());
}

#[test]
fn abort_interrupts_the_run() {
    let script = [
        "> POST /api/session/ses_1/prompt".to_owned(),
        PROMPT_ACCEPTED.into(),
        event("session.execution.started", json!({})),
        event("session.step.started", json!({})),
        event("session.text.started", json!({"ordinal": 0})),
        event("session.text.delta", json!({"delta": "Partial"})),
        "> POST /api/session/ses_1/interrupt".into(),
        r#"< 200 {"interrupted": true}"#.into(),
        event(
            "session.step.failed",
            json!({"error": {"type": "aborted", "message": "Step interrupted"}}),
        ),
        event("session.execution.interrupted", json!({"reason": "user"})),
    ]
    .join("\n");
    let mut h = Harness::new(&[&script]);
    block_on(h.agent.prompt(Content::text("a"))).unwrap();
    h.until(|event| matches!(event, Event::AssistantText(_)));
    block_on(h.agent.abort()).unwrap();
    let events = h.until(|event| matches!(event, Event::RunSettled { .. }));
    assert_eq!(
        events,
        [
            Event::AssistantEnded {
                text: String::new(),
                stop: Stop::Aborted
            },
            Event::RunSettled { aborted: true },
        ]
    );
}

#[test]
fn a_failed_run_reports_its_error() {
    let script = [
        "> POST /api/session/ses_1/prompt".to_owned(),
        PROMPT_ACCEPTED.into(),
        event("session.execution.started", json!({})),
        event(
            "session.retry.scheduled",
            json!({"attempt": 1, "at": 0, "error": {"type": "provider", "message": "Overloaded."}}),
        ),
        event(
            "session.execution.failed",
            json!({"error": {"type": "provider", "message": "No credits."}}),
        ),
    ]
    .join("\n");
    let mut h = Harness::new(&[&script]);
    block_on(h.agent.prompt(Content::text("a"))).unwrap();
    let events = h.until(|event| matches!(event, Event::RunSettled { .. }));
    assert_eq!(
        events[2..],
        [
            Event::Retrying {
                attempt: 1,
                max_attempts: 10,
                error: "Overloaded.".into()
            },
            Event::AssistantStarted,
            Event::AssistantEnded {
                text: String::new(),
                stop: Stop::Error(Some("No credits.".into()))
            },
            Event::RunSettled { aborted: false },
        ]
    );
}

#[test]
fn a_crash_reports_the_interrupted_prompt_and_the_next_request_restarts() {
    let crash = [
        "> POST /api/session/ses_1/prompt".to_owned(),
        PROMPT_ACCEPTED.into(),
        event("session.execution.started", json!({})),
        "sleep 50".into(),
        "stderr boom".into(),
        "exit 3".into(),
    ]
    .join("\n");
    let mut h = Harness::new(&[&crash, ""]);
    block_on(h.agent.prompt(Content::text("a"))).unwrap();
    let events = h.until(|event| matches!(event, Event::Crashed { .. }));
    let Some(Event::Crashed {
        error,
        failed_prompt,
    }) = events.last()
    else {
        unreachable!()
    };
    assert!(error.contains("exit status: 3"), "{error}");
    assert!(error.contains("boom"), "{error}");
    assert_eq!(failed_prompt.as_ref(), Some(&Content::text("a")));

    h.agent.focus().unwrap();
    assert_eq!(h.next(), ready());
    assert_eq!(h.spawns.load(Ordering::SeqCst), 2);
}

#[test]
fn a_broken_event_stream_is_a_crash_and_stops_the_server() {
    let script = [
        "> POST /api/session/ses_1/prompt".to_owned(),
        PROMPT_ACCEPTED.into(),
        event("session.execution.started", json!({})),
        "close-events".into(),
    ]
    .join("\n");
    let mut h = Harness::new(&[&script]);
    block_on(h.agent.prompt(Content::text("a"))).unwrap();
    let events = h.until(|event| matches!(event, Event::Crashed { .. }));
    let Some(Event::Crashed {
        error,
        failed_prompt,
    }) = events.last()
    else {
        unreachable!()
    };
    assert!(error.contains("event stream"), "{error}");
    assert_eq!(failed_prompt.as_ref(), Some(&Content::text("a")));
    wait_for(|| h.saw_eof(0));
}

#[test]
fn old_servers_are_refused() {
    let script = "> GET /api/info\n< 200 {\"version\": \"1.19.6\"}";
    let mut h = Harness::new(&[script]);
    let err = block_on(h.agent.prompt(Content::text("a"))).unwrap_err();
    assert!(
        err.message.contains("needs opencode 2.0"),
        "{}",
        err.message
    );
    let Event::Crashed {
        error,
        failed_prompt,
    } = h.next()
    else {
        panic!("expected a crash")
    };
    assert!(error.contains("opencode 1.19.6 isn't supported"), "{error}");
    assert_eq!(failed_prompt, Some(Content::text("a")));
    wait_for(|| h.saw_eof(0));
}

#[test]
fn a_server_whose_version_cant_be_read_fails_to_start() {
    let mut h = Harness::new(&["> GET /api/info\n< 404"]);
    h.agent.focus().unwrap();
    let Event::Crashed {
        error,
        failed_prompt,
    } = h.next()
    else {
        panic!("expected a crash")
    };
    assert!(
        error.contains("couldn't read opencode's version"),
        "{error}"
    );
    assert_eq!(failed_prompt, None);
    wait_for(|| h.saw_eof(0));
}

#[test]
fn blur_stops_an_idle_server_and_idle_servers_stop_on_their_own() {
    let mut h = Harness::new(&["", ""]);
    h.agent.focus().unwrap();
    assert_eq!(h.next(), ready());
    h.agent.blur();
    wait_for(|| h.saw_eof(0));

    let mut h = Harness::with_config(
        &[""],
        Config {
            idle_timeout: Duration::from_millis(200),
            ..Config::default()
        },
    );
    h.agent.focus().unwrap();
    assert_eq!(h.next(), ready());
    wait_for(|| h.saw_eof(0));
}

#[test]
fn blur_during_a_run_stops_once_it_settles() {
    let script = [
        "> POST /api/session/ses_1/prompt".to_owned(),
        PROMPT_ACCEPTED.into(),
        event("session.execution.started", json!({})),
        "sleep 300".into(),
        event("session.execution.succeeded", json!({})),
    ]
    .join("\n");
    let mut h = Harness::new(&[&script]);
    block_on(h.agent.prompt(Content::text("a"))).unwrap();
    h.until(|event| matches!(event, Event::RunStarted));
    h.agent.blur();
    std::thread::sleep(Duration::from_millis(100));
    assert!(!h.saw_eof(0));
    h.until(|event| matches!(event, Event::RunSettled { .. }));
    wait_for(|| h.saw_eof(0));
}

#[test]
fn dropping_the_agent_stops_the_server() {
    let mut h = Harness::new(&[""]);
    h.agent.focus().unwrap();
    assert_eq!(h.next(), ready());
    let Harness { agent, dir, .. } = h;
    drop(agent);
    let eof = dir.path().join("record.0.eof");
    wait_for(|| eof.exists());
}

#[test]
fn a_session_already_running_reports_its_run() {
    let script = r#"
> GET /api/session/ses_1
< 200 {"data": {"id": "ses_1", "model": {"id": "m", "providerID": "p", "variant": "high"}, "time": {"created": 1, "updated": 1, "busy": 5, "idle": 2}}}
"#;
    let mut h = Harness::new(&[script]);
    h.agent.focus().unwrap();
    assert_eq!(
        h.next(),
        Event::Ready(State {
            model: Some(Model {
                provider: "p".into(),
                id: "m".into()
            }),
            thinking: Some("high".into()),
            running: None,
        })
    );
    assert_eq!(h.next(), Event::RunStarted);
}

#[test]
fn permission_requests_are_rejected() {
    let script = [
        "> POST /api/session/ses_1/prompt".to_owned(),
        PROMPT_ACCEPTED.into(),
        event("session.execution.started", json!({})),
        event(
            "permission.asked",
            json!({"id": "per_1", "action": "read", "resources": ["/etc/hosts"]}),
        ),
    ]
    .join("\n");
    let mut h = Harness::new(&[&script]);
    block_on(h.agent.prompt(Content::text("a"))).unwrap();
    h.until(|event| matches!(event, Event::RunStarted));
    wait_for(|| {
        h.requests(0).iter().any(|r| {
            r["path"] == "/api/session/ses_1/permission/per_1/reply"
                && r["body"]["decision"] == "reject"
        })
    });
}

#[test]
fn models_wait_for_the_catalog_and_thinking_levels_are_variants() {
    let script = r#"
> GET /api/session/ses_1
< 200 {"data": {"id": "ses_1", "model": {"id": "m", "providerID": "p", "variant": "default"}, "time": {"created": 1, "updated": 1}}}
> GET /api/model
< 200 {"data": []}
> GET /api/model
< 200 {"data": [{"id": "m", "providerID": "p", "name": "M", "variants": [{"id": "low"}, {"id": "high"}]}, {"id": "off", "providerID": "p", "name": "Off", "enabled": false}]}
repeat
> POST /api/session/ses_1/model
> GET /api/session/ses_1
< 200 {"data": {"id": "ses_1", "model": {"id": "m", "providerID": "p", "variant": "high"}, "time": {"created": 1, "updated": 1}}}
"#;
    let h = Harness::new(&[script]);
    let models = block_on(h.agent.available_models()).unwrap();
    assert_eq!(
        models,
        [Model {
            provider: "p".into(),
            id: "m".into()
        }]
    );
    assert_eq!(
        block_on(h.agent.thinking_levels()).unwrap(),
        ["low", "high"]
    );
    let state = block_on(h.agent.set_thinking(Some("high".into()))).unwrap();
    assert_eq!(state.thinking.as_deref(), Some("high"));
    let switch = h
        .requests(0)
        .into_iter()
        .find(|r| r["path"] == "/api/session/ses_1/model")
        .unwrap();
    assert_eq!(
        switch["body"],
        json!({"model": {"id": "m", "providerID": "p", "variant": "high"}})
    );
}

#[test]
fn compact_resolves_when_compaction_ends() {
    let script = [
        "> POST /api/session/ses_1/compact".to_owned(),
        r#"< 200 {"data": {"type": "compaction"}}"#.into(),
        event("session.execution.started", json!({})),
        event("session.compaction.started", json!({"reason": "manual"})),
        event(
            "session.compaction.ended",
            json!({"reason": "manual", "text": "Summary."}),
        ),
        event("session.execution.succeeded", json!({})),
    ]
    .join("\n");
    let mut h = Harness::new(&[&script]);
    block_on(h.agent.compact("keep the names".into())).unwrap();
    let events = h.until(|event| matches!(event, Event::RunSettled { .. }));
    assert_eq!(
        events[1..],
        [
            Event::RunStarted,
            Event::CompactionStarted,
            Event::CompactionEnded {
                compacted: true,
                tokens: None,
                error: None
            },
            Event::RunSettled { aborted: false },
        ]
    );
    let compact = h
        .requests(0)
        .into_iter()
        .find(|r| r["path"] == "/api/session/ses_1/compact")
        .unwrap();
    assert_eq!(compact["body"], json!({}));
}

#[test]
fn history_reads_every_page() {
    let page = |from: usize, n: usize| -> Vec<Value> {
        (from..from + n)
            .map(|i| json!({"type": "user", "text": format!("m{i}")}))
            .collect()
    };
    let mut first = vec![
        json!({"type": "synthetic", "text": "<draftmux-instructions>\n", "metadata": {"draftmux": "instructions"}}),
    ];
    first.extend(page(0, 199));
    let script = format!(
        "> GET /api/session/ses_1/message\n< 200 {}\n> GET /api/session/ses_1/message\n< 200 {}",
        json!({"data": first, "cursor": {"next": "c/1"}}),
        json!({"data": page(199, 3), "cursor": {"next": "c/2"}}),
    );
    let h = Harness::new(&[&script]);
    let history = block_on(h.agent.history()).unwrap();
    assert_eq!(history.earlier, 0);
    assert_eq!(history.messages.len(), 202);
    assert_eq!(
        history.messages[201],
        Message::User(vec![Content::Text("m201".into())])
    );
    let paths: Vec<String> = h
        .requests(0)
        .iter()
        .filter(|r| r["path"].as_str().unwrap().contains("/message"))
        .map(|r| r["path"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        paths,
        [
            "/api/session/ses_1/message?limit=200&order=asc",
            "/api/session/ses_1/message?limit=200&order=asc&cursor=c%2F1",
        ]
    );
}

#[test]
fn fork_create_and_generate_run_servers_of_their_own() {
    let dir = tempfile::tempdir().unwrap();
    let spawns = Arc::new(AtomicUsize::new(0));
    let scripts = [
        r#"
> POST /api/session/ses_1/fork
< 200 {"data": {"id": "ses_2", "fork": {"sessionID": "ses_1", "boundary": {"type": "through", "messageID": "msg_9"}}}}
"#,
        r#"
> POST /api/session
< 200 {"data": {"id": "ses_3"}}
"#,
        r#"
> POST /api/session/ses_2/generate
< 200 {"data": {"text": "A title", "tokens": {}, "cost": 0}}
"#,
    ];
    let command = command(&dir, &scripts, spawns);
    let forked = fork(&command, "ses_1", None, true, TIMEOUT).unwrap();
    assert_eq!(forked.session, "ses_2");
    let boundary = forked.boundary.unwrap();
    assert_eq!(boundary.message, "msg_9");
    assert!(!boundary.before);
    let model = ModelRef {
        provider: "opencode".into(),
        id: "seaglass".into(),
        variant: Some("low".into()),
    };
    let created = create_session(&command, dir.path(), Some(&model), false, TIMEOUT).unwrap();
    assert_eq!(created, "ses_3");
    let text = generate(&command, "ses_2", None, "Title this.", TIMEOUT).unwrap();
    assert_eq!(text, "A title");

    let requests = |n: usize| -> Vec<Value> {
        std::fs::read_to_string(dir.path().join(format!("record.{n}.requests")))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let fork_requests = requests(0);
    assert_eq!(fork_requests[1]["path"], "/api/session/ses_1/fork");
    assert_eq!(fork_requests[2]["body"], json!({"archived": true}));
    assert_eq!(
        requests(1)[1]["body"],
        json!({"location": {"directory": dir.path()}, "model": {"id": "seaglass", "providerID": "opencode", "variant": "low"}})
    );
    assert_eq!(requests(2)[1]["body"], json!({"prompt": "Title this."}));
    for n in 0..3 {
        let eof = dir.path().join(format!("record.{n}.eof"));
        wait_for(|| eof.exists());
    }
}

#[test]
fn session_info_reads_the_directory_and_model() {
    let dir = tempfile::tempdir().unwrap();
    let scripts = [
        r#"
> GET /api/session/ses_1
< 200 {"data": {"id": "ses_1", "location": {"directory": "/work/app"}, "model": {"id": "m", "providerID": "p", "variant": "high"}}}
"#,
        r#"
> GET /api/session/ses_2
< 200 {"data": {"id": "ses_2", "location": {"directory": "/work/app"}}}
"#,
        r#"
> GET /api/session/ses_3
< 200 {"data": {"id": "ses_3"}}
"#,
    ];
    let command = command(&dir, &scripts, Arc::new(AtomicUsize::new(0)));
    assert_eq!(
        session_info(&command, "ses_1", TIMEOUT).unwrap(),
        SessionInfo {
            directory: "/work/app".into(),
            model: Some(ModelRef {
                provider: "p".into(),
                id: "m".into(),
                variant: Some("high".into()),
            }),
        }
    );
    assert_eq!(
        session_info(&command, "ses_2", TIMEOUT).unwrap().model,
        None
    );
    assert_eq!(
        session_info(&command, "ses_3", TIMEOUT).unwrap_err(),
        Error::Protocol("the session has no directory".into())
    );
}

#[test]
fn a_missing_session_is_rejected_with_opencodes_message() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
> POST /api/session/ses_x/fork
< 404 {"_tag": "SessionNotFoundError", "sessionID": "ses_x", "message": "Session not found: ses_x"}
"#;
    let command = command(&dir, &[script], Arc::new(AtomicUsize::new(0)));
    let err = fork(&command, "ses_x", None, false, TIMEOUT).unwrap_err();
    assert_eq!(err, Error::Rejected("Session not found: ses_x".into()));
}

#[test]
fn a_rejected_prompt_leaves_the_server_free_to_stop() {
    let script = r#"
> POST /api/session/ses_1/prompt
< 400 {"_tag": "InvalidModelError", "message": "No model is configured."}
"#;
    let h = Harness::new(&[script]);
    let err = block_on(h.agent.prompt(Content::text("a"))).unwrap_err();
    assert_eq!(err.message, "No model is configured.");
    h.agent.blur();
    wait_for(|| h.saw_eof(0));
}

/// The requests the `n`th server started by `command` received.
fn recorded(dir: &TempDir, n: usize) -> Vec<Value> {
    let eof = dir.path().join(format!("record.{n}.eof"));
    wait_for(|| eof.exists());
    std::fs::read_to_string(dir.path().join(format!("record.{n}.requests")))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn method_paths(requests: &[Value]) -> Vec<String> {
    requests
        .iter()
        .map(|r| {
            format!(
                "{} {}",
                r["method"].as_str().unwrap(),
                r["path"].as_str().unwrap()
            )
        })
        .filter(|line| line != "GET /api/info")
        .collect()
}

#[test]
fn generate_on_another_model_answers_from_a_deleted_fork() {
    let dir = tempfile::tempdir().unwrap();
    let scripts = [
        r#"
> GET /api/session/ses_1/message
< 200 {"data": [{"id": "msg_1", "type": "user"}]}
> POST /api/session/ses_1/fork
< 200 {"data": {"id": "ses_tmp"}}
> POST /api/session/ses_tmp/model
< 200 {"data": {}}
> POST /api/session/ses_tmp/generate
< 200 {"data": {"text": "On haiku", "tokens": {}, "cost": 0}}
"#,
        r#"
> GET /api/session/ses_1/message
< 200 {"data": [{"id": "msg_1", "type": "user"}]}
> POST /api/session/ses_1/fork
< 200 {"data": {"id": "ses_tmp2"}}
> POST /api/session/ses_tmp2/model
< 200 {"data": {}}
> POST /api/session/ses_tmp2/generate
< 503 {"_tag": "ServiceUnavailable", "message": "the model is down"}
"#,
        r#"
> GET /api/session/ses_1/message
< 200 {"data": []}
> POST /api/session
< 200 {"data": {"id": "ses_new"}}
> POST /api/session/ses_new/generate
< 200 {"data": {"text": "Fresh", "tokens": {}, "cost": 0}}
"#,
    ];
    let command = command(&dir, &scripts, Arc::default());
    let model = ModelRef {
        provider: "anthropic".into(),
        id: "haiku".into(),
        variant: Some("low".into()),
    };
    let text = generate(&command, "ses_1", Some(&model), "Shorter?", TIMEOUT).unwrap();
    assert_eq!(text, "On haiku");
    let requests = recorded(&dir, 0);
    assert_eq!(
        method_paths(&requests),
        [
            "GET /api/session/ses_1/message?limit=1",
            "POST /api/session/ses_1/fork",
            "PATCH /api/session/ses_tmp",
            "POST /api/session/ses_tmp/model",
            "GET /api/session/ses_tmp",
            "POST /api/session/ses_tmp/generate",
            "DELETE /api/session/ses_tmp",
        ]
    );
    assert_eq!(requests[3]["body"], json!({"archived": true}));
    assert_eq!(
        requests[4]["body"],
        json!({"model": {"providerID": "anthropic", "id": "haiku", "variant": "low"}})
    );

    // A failed answer still deletes the fork.
    let err = generate(&command, "ses_1", Some(&model), "Shorter?", TIMEOUT).unwrap_err();
    assert!(err.to_string().contains("the model is down"), "{err}");
    assert_eq!(
        method_paths(&recorded(&dir, 1)).last().unwrap(),
        "DELETE /api/session/ses_tmp2"
    );

    // opencode can't fork a session without messages; a new one in its
    // directory, on the model, answers instead.
    let text = generate(&command, "ses_1", Some(&model), "Shorter?", TIMEOUT).unwrap();
    assert_eq!(text, "Fresh");
    let requests = recorded(&dir, 2);
    assert_eq!(
        method_paths(&requests),
        [
            "GET /api/session/ses_1/message?limit=1",
            "GET /api/session/ses_1",
            "POST /api/session",
            "PATCH /api/session/ses_new",
            "POST /api/session/ses_new/generate",
            "DELETE /api/session/ses_new",
        ]
    );
    assert_eq!(
        requests[3]["body"]["model"],
        json!({"providerID": "anthropic", "id": "haiku", "variant": "low"})
    );
}

#[test]
fn models_and_switch_model_run_servers_of_their_own() {
    let dir = tempfile::tempdir().unwrap();
    let scripts = [
        r#"
> GET /api/model
< 200 {"data": [{"providerID": "opencode", "id": "a", "name": "A"}]}
> GET /api/model
< 200 {"data": [{"providerID": "opencode", "id": "a", "name": "A", "variants": [{"id": "low"}, {"id": "high"}]}, {"providerID": "x", "id": "b", "name": "B", "enabled": false}]}
repeat
"#,
        r#"
> POST /api/session/ses_1/model
< 200 {"data": {}}
"#,
    ];
    let command = command(&dir, &scripts, Arc::default());
    // The answer once the catalog stopped changing.
    let listed = models(&command, TIMEOUT).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].provider.as_str(), listed[0].id.as_str()),
        ("opencode", "a")
    );
    assert_eq!(listed[0].variants, ["low", "high"]);

    let model = ModelRef {
        provider: "p".into(),
        id: "m".into(),
        variant: None,
    };
    let switched = switch_model(&command, "ses_1", &model, TIMEOUT).unwrap();
    assert_eq!(
        (switched.provider.as_str(), switched.id.as_str()),
        ("p", "m")
    );
    let requests = recorded(&dir, 1);
    assert_eq!(
        method_paths(&requests),
        ["POST /api/session/ses_1/model", "GET /api/session/ses_1"]
    );
}
