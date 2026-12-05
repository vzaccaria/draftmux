//! `AcpDraftAgent` and `Oneshot` against `fake-acp`: startup and settings,
//! context blocks, permission answers, draft writes, crashes, cancelling,
//! compaction, model switching and history. The scripts change the draft
//! with `### write` where the agent's tool would.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use draftmux_acp_rpc::{
    AcpDraftAgent, Config, DraftContext, DraftSession, Oneshot, OneshotSpec, Record, Setting, agy,
    instructions_block,
};
use draftmux_agent::{Agent as _, Content, Event, Message, Model, Stop};
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(10);
const SLACK: &str = "Markdown for a Slack message";

fn line(value: Value) -> String {
    value.to_string()
}

fn expect(value: Value) -> String {
    format!(">>> {value}")
}

fn options(model: &str, thinking: &str) -> Value {
    json!([
        {"id": "mode", "name": "Mode", "type": "select", "currentValue": "default",
         "options": [{"value": "default", "name": "Default"}, {"value": "auto", "name": "Auto"}]},
        {"id": "model", "name": "Model", "type": "select", "currentValue": model,
         "options": [{"value": "m1", "name": "M1"}, {"value": "m2", "name": "M2"}]},
        {"id": "thought_level", "name": "Thinking", "type": "select", "currentValue": thinking,
         "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]},
    ])
}

fn request(id: u64, method: &str, params: Value) -> String {
    expect(json!({"id": id, "method": method, "params": params}))
}

fn respond(id: impl Into<Value>, result: Value) -> String {
    line(json!({"id": id.into(), "result": result}))
}

/// Startup on a new (`load` none) or loaded session `s1`, with the
/// harness's settings.
fn startup(root: &Path, load: bool) -> String {
    let mut steps = vec![
        request(
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false},
                "clientInfo": {"name": "draftmux", "version": env!("CARGO_PKG_VERSION")},
            }),
        ),
        respond(
            1,
            json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}),
        ),
    ];
    if load {
        steps.push(request(
            2,
            "session/load",
            json!({"sessionId": "s1", "cwd": root, "mcpServers": []}),
        ));
        // The replay isn't reported.
        steps.push(update(json!({"sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": "old"}})));
        steps.push(update(json!({"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "old reply"}})));
        steps.push(respond(2, json!({"configOptions": options("m1", "high")})));
    } else {
        steps.push(request(
            2,
            "session/new",
            json!({"cwd": root, "mcpServers": []}),
        ));
        steps.push(respond(
            2,
            json!({"sessionId": "s1", "configOptions": options("m1", "high")}),
        ));
    }
    for (id, (option, value)) in [
        ("mode", "default"),
        ("model", "m1"),
        ("thought_level", "low"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = id as u64 + 3;
        steps.push(request(
            id,
            "session/set_config_option",
            json!({"sessionId": "s1", "configId": option, "value": value}),
        ));
        steps.push(respond(id, json!({"configOptions": options("m1", "low")})));
    }
    steps.join("\n")
}

fn prompt_in(blocks: &[String], text: &str) -> String {
    let prompt: Vec<Value> = blocks
        .iter()
        .map(String::as_str)
        .chain([text])
        .map(|text| json!({"type": "text", "text": text}))
        .collect();
    request(
        10,
        "session/prompt",
        json!({"sessionId": "s1", "prompt": prompt}),
    )
}

fn prompt(text: &str) -> String {
    prompt_in(&[], text)
}

fn end_turn(reason: &str) -> String {
    respond(
        10,
        json!({"stopReason": reason, "usage": {"inputTokens": 5}}),
    )
}

fn update(update: Value) -> String {
    line(json!({"method": "session/update", "params": {"sessionId": "s1", "update": update}}))
}

fn chunk(text: &str) -> String {
    update(
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
    )
}

fn permission(id: &str, call: Value) -> String {
    line(
        json!({"id": id, "method": "session/request_permission", "params": {
        "sessionId": "s1", "toolCall": call, "options": [
            {"optionId": "always", "name": "Always", "kind": "allow_always"},
            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
            {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
        ]}}),
    )
}

fn chose(id: &str, option: &str) -> String {
    expect(json!({"id": id, "result": {"outcome": {"outcome": "selected", "optionId": option}}}))
}

fn write_file(path: &Path, text: &str) -> String {
    format!("### write {} {}", path.display(), json!(text))
}

fn edit_call(id: &str, path: &Path) -> String {
    update(
        json!({"sessionUpdate": "tool_call", "toolCallId": id, "name": "edit_file",
        "kind": "edit", "status": "in_progress", "title": "Edit", "locations": [{"path": path}],
        "rawInput": {"Path": path}}),
    )
}

fn finished(id: &str, status: &str, content: Value) -> String {
    update(
        json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status,
        "content": content, "rawOutput": {"output": "done"}}),
    )
}

fn diff(path: &Path, old: &str, new: &str) -> Value {
    json!([{"type": "diff", "path": path, "oldText": old, "newText": new}])
}

fn target_block() -> String {
    format!("<draftmux-context>\nTarget platform: {SLACK}\n</draftmux-context>")
}

fn draft_block(text: &str) -> String {
    let newline = if text.ends_with('\n') { "" } else { "\n" };
    format!("<draftmux-draft>\n{text}{newline}</draftmux-draft>")
}

struct Harness {
    agent: Option<AcpDraftAgent>,
    events: std_mpsc::Receiver<Event>,
    records: futures::channel::mpsc::UnboundedReceiver<Record>,
    dir: TempDir,
    root: PathBuf,
    draft: PathBuf,
}

impl Harness {
    /// A draft holding `text`; process `n` runs `scripts(n)`, built from
    /// the draft's path and the root directory.
    fn new(text: &str, scripts: impl Fn(&Path, &Path) -> Vec<String>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let draft_dir = root.join("drafts/one");
        std::fs::create_dir_all(&draft_dir).unwrap();
        let draft = draft_dir.join("draft.md");
        std::fs::write(&draft, text).unwrap();
        for (i, script) in scripts(&draft, &root).iter().enumerate() {
            std::fs::write(root.join(format!("script-{i}")), script).unwrap();
        }
        let fake_dir = root.clone();
        let session = DraftSession {
            command: Arc::new(move || {
                let mut command = Command::new(env!("CARGO_BIN_EXE_fake-acp"));
                command.env("FAKE_ACP_DIR", &fake_dir);
                command
            }),
            cwd: root.clone(),
            session_id: None,
            model: Some("m1".into()),
            thinking: Some("low".into()),
            transcript: draft_dir.join("session/conversation.jsonl"),
        };
        let target = Arc::new(Mutex::new(Some(SLACK.to_owned())));
        let context = DraftContext {
            draft_path: draft.clone(),
            instructions: "Be brief.".into(),
            target: Box::new(move || target.lock().unwrap().clone()),
            summary: None,
        };
        let config = Config {
            idle_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(5),
        };
        let (agent, mut stream, records) =
            AcpDraftAgent::new(session, agy::FLAVOR, config, context).unwrap();
        let (tx, events) = std_mpsc::channel();
        std::thread::spawn(move || {
            while let Some(event) = block_on(stream.next()) {
                if tx.send(event).is_err() {
                    return;
                }
            }
        });
        Self {
            agent: Some(agent),
            events,
            records,
            dir,
            root,
            draft,
        }
    }

    fn agent(&self) -> &AcpDraftAgent {
        self.agent.as_ref().unwrap()
    }

    fn prompt(&self, text: &str) {
        block_on(self.agent().prompt(Content::text(text))).unwrap();
    }

    fn next(&self) -> Event {
        self.events.recv_timeout(TIMEOUT).expect("an event")
    }

    fn until(&self, done: impl Fn(&Event) -> bool) -> Vec<Event> {
        let mut events = Vec::new();
        loop {
            let event = self.next();
            let stop = done(&event);
            events.push(event);
            if stop {
                return events;
            }
        }
    }

    fn settled(&self) -> Vec<Event> {
        self.until(|event| matches!(event, Event::RunSettled { .. }))
    }

    fn records(&mut self) -> Vec<Record> {
        let mut records = Vec::new();
        while let Ok(record) = self.records.try_recv() {
            records.push(record);
        }
        records
    }

    fn received(&self, n: usize) -> Vec<Value> {
        std::fs::read_to_string(self.root.join(format!("received-{n}")))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Waits until process `n` reached its `### eof`.
    fn at_eof(&self, n: usize) {
        let eof = self.root.join(format!("eof-{n}"));
        let deadline = Instant::now() + TIMEOUT;
        while !eof.exists() {
            assert!(Instant::now() < deadline, "script {n} didn't finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn history(&self) -> Vec<Message> {
        block_on(self.agent().history()).unwrap().messages
    }
}

fn texts(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Event::AssistantText(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// `(id, draft_write, is_error)` of each finished tool.
fn finished_tools(events: &[Event]) -> Vec<(String, bool, bool)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::ToolFinished {
                id,
                result,
                draft_write,
            } => Some((id.clone(), *draft_write, result.is_error)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_run_streams_and_is_recorded() {
    let mut h = Harness::new("Hi\n", |draft, root| {
        vec![
            [
                startup(root, false),
                prompt_in(
                    &[
                        instructions_block(draft, "Be brief.", None),
                        target_block(),
                        draft_block("Hi\n"),
                    ],
                    "Hello?",
                ),
                update(json!({"sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "hmm"}})),
                chunk("Hel"),
                chunk("lo"),
                update(json!({"sessionUpdate": "usage_update", "used": 42, "size": 1000})),
                end_turn("end_turn"),
                // A second prompt carries no blocks: nothing changed.
                prompt("Again"),
                chunk("Sure"),
                end_turn("end_turn"),
                "### eof".into(),
            ]
            .join("\n"),
        ]
    });
    h.agent().focus().unwrap();
    let ready = h.next();
    let Event::Ready(state) = ready else {
        panic!("{ready:?}")
    };
    assert_eq!(state.model.map(|m| m.id).as_deref(), Some("m1"));
    assert_eq!(state.thinking.as_deref(), Some("low"));
    let models = block_on(h.agent().available_models()).unwrap();
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["m1", "m2"]
    );
    assert_eq!(
        block_on(h.agent().thinking_levels()).unwrap(),
        ["low", "high"]
    );

    h.prompt("Hello?");
    let events = h.settled();
    assert!(matches!(events[0], Event::RunStarted));
    assert!(
        matches!(&events[1], Event::UserMessage(content) if content == &Content::text("Hello?"))
    );
    assert_eq!(texts(&events), "Hello");
    assert!(events.iter().any(|e| matches!(e, Event::Context(42))));
    assert!(events.iter().any(
        |e| matches!(e, Event::AssistantEnded { text, stop: Stop::Completed } if text == "Hello")
    ));

    h.prompt("Again");
    assert_eq!(texts(&h.settled()), "Sure");
    let history = block_on(h.agent().history()).unwrap();
    assert_eq!(history.context, Some(42));
    assert_eq!(history.messages.len(), 4);
    assert!(matches!(&history.messages[1], Message::Assistant { text, .. } if text == "Hello"));

    let records = h.records();
    assert_eq!(records[0], Record::Session("s1".into()));
    assert!(records.contains(&Record::Transcript(
        h.draft.parent().unwrap().join("session/conversation.jsonl")
    )));

    h.agent().blur();
    h.at_eof(0);
}

#[test]
fn draft_edits_are_allowed_once_and_other_files_refused() {
    let h = Harness::new("Hi\n", |draft, root| {
        let other = root.join("other.md");
        vec![
            [
                startup(root, false),
                prompt("Fix it"),
                edit_call("t1", draft),
                permission(
                    "p1",
                    json!({"toolCallId": "t1", "status": "pending",
                    "content": diff(draft, "Hi", "Hello")}),
                ),
                chose("p1", "allow"),
                write_file(draft, "Hello\n"),
                finished("t1", "completed", diff(draft, "Hi\n", "Hello\n")),
                update(json!({"sessionUpdate": "tool_call", "toolCallId": "t2",
                    "name": "write_file", "kind": "edit", "status": "in_progress",
                    "locations": [{"path": other}], "rawInput": {"Path": other, "Content": "x"}})),
                permission("p2", json!({"toolCallId": "t2", "status": "pending"})),
                chose("p2", "deny"),
                finished("t2", "failed", json!([])),
                update(json!({"sessionUpdate": "tool_call", "toolCallId": "t3",
                    "name": "run_command", "kind": "execute", "status": "pending",
                    "rawInput": {"CommandLine": "ls"}})),
                permission("p3", json!({"toolCallId": "t3"})),
                chose("p3", "allow"),
                finished("t3", "completed", json!([])),
                chunk("Done"),
                end_turn("end_turn"),
                "### eof".into(),
            ]
            .join("\n"),
        ]
    });
    h.prompt("Fix it");
    let events = h.settled();
    assert_eq!(
        finished_tools(&events),
        [
            ("t1".into(), true, false),
            ("t2".into(), false, true),
            ("t3".into(), false, false)
        ]
    );
    let patch = events.iter().find_map(|event| match event {
        Event::ToolFinished { id, result, .. } if id == "t1" => result.patch.clone(),
        _ => None,
    });
    assert_eq!(patch.as_deref(), Some("@@ -1 +1 @@\n-Hi\n+Hello\n"));
    assert!(!h.root.join("other.md").exists());
    // The tool rows came before the reply, in a message of their own.
    assert!(matches!(
        &h.history()[1],
        Message::Assistant { text, tool_calls, .. } if text.is_empty() && tool_calls.len() == 3
    ));
}

#[test]
fn an_edit_that_never_reports_counts_by_what_the_draft_holds() {
    let h = Harness::new("Hi\n", |draft, root| {
        vec![
            [
                startup(root, false),
                prompt("Fix it"),
                edit_call("t1", draft),
                permission(
                    "p1",
                    json!({"toolCallId": "t1", "content": diff(draft, "Hi", "Hey")}),
                ),
                chose("p1", "allow"),
                write_file(draft, "Hey\n"),
                "### exit 1".into(),
            ]
            .join("\n"),
        ]
    });
    h.prompt("Fix it");
    let events = h.until(|event| matches!(event, Event::Crashed { .. }));
    assert_eq!(finished_tools(&events), [("t1".into(), true, true)]);
    let Some(Event::Crashed { failed_prompt, .. }) = events.last() else {
        unreachable!()
    };
    assert_eq!(failed_prompt.as_deref(), Some(&Content::text("Fix it")[..]));
}

#[test]
fn a_crashed_session_is_loaded_again_with_its_context() {
    let h = Harness::new("Hi\n", |draft, root| {
        let blocks = [
            instructions_block(draft, "Be brief.", None),
            target_block(),
            draft_block("Hi\n"),
        ];
        vec![
            [
                startup(root, false),
                prompt("One"),
                chunk("partial"),
                "### stderr boom".into(),
                "### exit 3".into(),
            ]
            .join("\n"),
            [
                startup(root, true),
                // Everything again: a new process may have lost it.
                prompt_in(&blocks, "Two"),
                chunk("ok"),
                end_turn("end_turn"),
                "### eof".into(),
            ]
            .join("\n"),
        ]
    });
    h.prompt("One");
    let events = h.until(|event| matches!(event, Event::Crashed { .. }));
    let Some(Event::Crashed { error, .. }) = events.last() else {
        unreachable!()
    };
    assert!(
        error.contains("exit status: 3") && error.contains("boom"),
        "{error}"
    );

    h.prompt("Two");
    let events = h.settled();
    assert_eq!(
        texts(&events),
        "ok",
        "the replay isn't reported: {events:?}"
    );
    let history = h.history();
    assert!(
        matches!(&history[1], Message::Assistant { text, stop: Stop::Aborted, .. }
        if text == "partial")
    );
}

#[test]
fn an_edit_approved_by_the_agents_own_settings_stops_it() {
    let h = Harness::new("Hi\n", |draft, root| {
        vec![
            [
                startup(root, false),
                prompt("Fix it"),
                edit_call("t1", draft),
                write_file(draft, "Hey\n"),
                finished("t1", "completed", diff(draft, "Hi\n", "Hey\n")),
                "### eof".into(),
            ]
            .join("\n"),
            [
                startup(root, true),
                prompt("Again"),
                edit_call("t2", draft),
                permission(
                    "p1",
                    json!({"toolCallId": "t2", "content": diff(draft, "Hey", "Ho")}),
                ),
                chose("p1", "deny"),
                finished("t2", "failed", json!([])),
                end_turn("end_turn"),
                "### eof".into(),
            ]
            .join("\n"),
        ]
    });
    h.prompt("Fix it");
    let events = h.until(|event| matches!(event, Event::Crashed { .. }));
    assert_eq!(finished_tools(&events), [("t1".into(), true, false)]);
    let Some(Event::Crashed { error, .. }) = events.last() else {
        unreachable!()
    };
    assert!(error.contains("permissions.allow"), "{error}");
    h.at_eof(0);

    // Draft edits stay refused.
    h.prompt("Again");
    let events = h.settled();
    assert_eq!(finished_tools(&events), [("t2".into(), false, true)]);
}

#[test]
fn abort_cancels_the_turn() {
    let h = Harness::new("Hi\n", |_, root| {
        vec![
            [
                startup(root, false),
                prompt("Long"),
                chunk("Working"),
                expect(json!({"method": "session/cancel", "params": {"sessionId": "s1"}})),
                end_turn("cancelled"),
                "### eof".into(),
            ]
            .join("\n"),
        ]
    });
    h.prompt("Long");
    h.until(|event| matches!(event, Event::AssistantText(_)));
    block_on(h.agent().abort()).unwrap();
    let events = h.settled();
    assert!(matches!(
        events.last(),
        Some(Event::RunSettled { aborted: true })
    ));
    assert!(events.iter().any(|e| matches!(
        e,
        Event::AssistantEnded {
            stop: Stop::Aborted,
            ..
        }
    )));
}

#[test]
fn compaction_runs_the_compact_command() {
    let h = Harness::new("Hi\n", |_, root| {
        vec![
            [
                startup(root, false),
                prompt("/compact"),
                chunk("Compacted the conversation."),
                update(json!({"sessionUpdate": "usage_update", "used": 7, "size": 1000})),
                end_turn("end_turn"),
                "### eof".into(),
            ]
            .join("\n"),
        ]
    });
    let compacted = std::thread::spawn({
        let compact = h.agent().compact(String::new());
        move || block_on(compact)
    });
    let events = h.settled();
    compacted.join().unwrap().unwrap();
    assert!(events.iter().any(|e| matches!(e, Event::CompactionStarted)));
    assert!(events.iter().any(|e| matches!(
        e,
        Event::CompactionEnded {
            compacted: true,
            tokens: Some(7),
            error: None
        }
    )));
    assert_eq!(texts(&events), "");
    assert!(!events.iter().any(|e| matches!(e, Event::UserMessage(_))));
    // The command went without context blocks.
    let prompt = h
        .received(0)
        .into_iter()
        .find(|message| message["method"] == "session/prompt")
        .unwrap();
    assert_eq!(
        prompt["params"]["prompt"],
        json!([{"type": "text", "text": "/compact"}])
    );
    assert_eq!(h.history(), [Message::Compacted]);
}

#[test]
fn switching_the_model_sets_the_option_and_records_it() {
    let mut h = Harness::new("Hi\n", |_, root| {
        vec![
            [
                startup(root, false),
                request(
                    20,
                    "session/set_config_option",
                    json!({"sessionId": "s1", "configId": "model", "value": "m2"}),
                ),
                respond(20, json!({"configOptions": options("m2", "low")})),
                "### eof".into(),
            ]
            .join("\n"),
        ]
    });
    h.agent().focus().unwrap();
    h.until(|event| matches!(event, Event::Ready(_)));
    let state = block_on(h.agent().switch_model(Model {
        provider: "antigravity".into(),
        id: "m2".into(),
    }))
    .unwrap();
    assert_eq!(state.model.map(|m| m.id).as_deref(), Some("m2"));
    assert!(h.records().contains(&Record::Model("m2".into())));
    // The dir outlives the agent's process.
    let _ = &h.dir;
}

#[test]
fn a_oneshot_rejects_tools_and_deletes_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let script = [
        request(
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false},
                "clientInfo": {"name": "draftmux", "version": env!("CARGO_PKG_VERSION")},
            }),
        ),
        respond(1, json!({})),
        request(2, "session/new", json!({"cwd": root, "mcpServers": []})),
        respond(2, json!({"sessionId": "s1"})),
        request(
            3,
            "session/set_config_option",
            json!({"sessionId": "s1", "configId": "mode", "value": "default"}),
        ),
        respond(3, json!({})),
        prompt("Suggest"),
        chunk("Option"),
        permission("p1", json!({"toolCallId": "t1"})),
        chose("p1", "deny"),
        end_turn("end_turn"),
        request(30, "session/close", json!({"sessionId": "s1"})),
        respond(30, json!({})),
        "### eof".into(),
    ]
    .join("\n");
    std::fs::write(root.join("script-0"), script).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_fake-acp"));
    command.env("FAKE_ACP_DIR", &root);
    let cleaned = root.join("cleaned");
    let target = cleaned.clone();
    let oneshot = Oneshot::start(OneshotSpec {
        product: "Fake".into(),
        command,
        cwd: root.clone(),
        settings: vec![Setting {
            id: "mode".into(),
            value: "default".into(),
            required: true,
        }],
        cleanup: Some(Box::new(move |id| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_fake-acp"));
            command.arg("clean").arg(id).arg(&target);
            command
        })),
    })
    .unwrap();
    let mut text = String::new();
    let reply = oneshot
        .run("Suggest", TIMEOUT, &AtomicBool::new(false), |update| {
            if update["sessionUpdate"] == "agent_message_chunk" {
                text.push_str(update["content"]["text"].as_str().unwrap());
            }
        })
        .unwrap();
    assert_eq!(text, "Option");
    assert_eq!(reply.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(reply.usage["inputTokens"], 5);
    let deadline = Instant::now() + TIMEOUT;
    while !cleaned.exists() {
        assert!(Instant::now() < deadline, "the session wasn't deleted");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(std::fs::read_to_string(&cleaned).unwrap(), "s1");
    assert!(root.join("eof-0").exists());
}
