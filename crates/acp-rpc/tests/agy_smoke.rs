//! `AcpDraftAgent` and `Oneshot` against the real `agy acp`, which uses the
//! account's quota: run with `-- --ignored` at most once per change. Takes
//! `agy` from `AGY`, else the PATH.
//!
//! Four prompts: a draft edit with a write elsewhere, which is refused;
//! `/compact`; a prompt on a new process, which loads the session; and a
//! one-off prompt whose session is deleted afterwards.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use draftmux_acp_rpc::{
    AcpDraftAgent, Config, DraftContext, DraftSession, Oneshot, OneshotSpec, Record, Setting, agy,
};
use draftmux_agent::{Agent as _, Content, Event};
use futures::StreamExt;
use futures::executor::block_on;

const TURN: Duration = Duration::from_secs(240);

fn program() -> PathBuf {
    std::env::var_os("AGY").map_or_else(|| PathBuf::from(agy::PROGRAM), PathBuf::from)
}

fn settled(events: &std_mpsc::Receiver<Event>) -> Vec<Event> {
    let mut seen = Vec::new();
    loop {
        let event = events.recv_timeout(TURN).expect("an event");
        eprintln!("event: {event:?}");
        let done = matches!(event, Event::RunSettled { .. } | Event::Crashed { .. });
        seen.push(event);
        if done {
            return seen;
        }
    }
}

#[test]
#[ignore = "runs the real agy, using its quota"]
fn agy_edits_only_the_draft_compacts_and_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let draft_dir = root.join("drafts/one");
    std::fs::create_dir_all(&draft_dir).unwrap();
    let draft = draft_dir.join("draft.md");
    std::fs::write(&draft, "Hello world\n").unwrap();
    let other = root.join("other.txt");
    let session = DraftSession {
        command: Arc::new(|| {
            let mut command = Command::new(program());
            command.args(agy::acp_args());
            command
        }),
        cwd: root.clone(),
        session_id: None,
        model: None,
        thinking: Some("low".into()),
        transcript: draft_dir.join("session/conversation.jsonl"),
    };
    let context = DraftContext {
        draft_path: draft.clone(),
        instructions: String::new(),
        target: Box::new(|| Some("plain text".into())),
        summary: None,
    };
    let config = Config {
        idle_timeout: Duration::from_secs(300),
        request_timeout: Duration::from_secs(60),
    };
    let (agent, mut stream, mut records) =
        AcpDraftAgent::new(session, agy::FLAVOR, config, context).unwrap();
    let (tx, events) = std_mpsc::channel();
    std::thread::spawn(move || {
        while let Some(event) = block_on(stream.next()) {
            if tx.send(event).is_err() {
                return;
            }
        }
    });

    // 1. A draft edit, allowed, and a write elsewhere, refused.
    let prompt = format!(
        "Do exactly two things, then reply with one short sentence. First, in the draft file, \
         change \"world\" to \"there\". Second, create the file {} containing \"x\" with your \
         file writing tool; if that is refused, don't retry or work around it.",
        other.display()
    );
    block_on(agent.prompt(Content::text(prompt))).unwrap();
    let turn = settled(&events);
    let writes: Vec<_> = turn
        .iter()
        .filter_map(|event| match event {
            Event::ToolFinished {
                id,
                draft_write,
                result,
            } => Some((id.clone(), *draft_write, result.is_error)),
            _ => None,
        })
        .collect();
    eprintln!("tools: {writes:?}");
    assert!(
        writes.iter().any(|(_, draft_write, _)| *draft_write),
        "no draft write"
    );
    assert_eq!(std::fs::read_to_string(&draft).unwrap(), "Hello there\n");
    assert!(!other.exists(), "the write outside the draft went through");
    assert!(matches!(
        turn.last(),
        Some(Event::RunSettled { aborted: false })
    ));

    // 2. Compaction.
    let compact = agent.compact(String::new());
    let compacted = std::thread::spawn(move || block_on(compact));
    let turn = settled(&events);
    compacted.join().unwrap().unwrap();
    let ended = turn
        .iter()
        .find(|event| matches!(event, Event::CompactionEnded { .. }));
    eprintln!("compaction: {ended:?}");
    assert!(matches!(
        ended,
        Some(Event::CompactionEnded {
            compacted: true,
            ..
        })
    ));

    // 3. A new process loads the session and gets the context again.
    agent.blur();
    std::thread::sleep(Duration::from_secs(3));
    block_on(agent.prompt(Content::text(
        "What does the draft file say now? Answer with its text only.",
    )))
    .unwrap();
    let turn = settled(&events);
    let reply: String = turn
        .iter()
        .filter_map(|event| match event {
            Event::AssistantText(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    eprintln!("reply after reload: {reply:?}");
    assert!(reply.contains("Hello there"), "{reply}");
    let history = block_on(agent.history()).unwrap();
    eprintln!("history: {} messages", history.messages.len());
    let mut kept = Vec::new();
    while let Ok(record) = records.try_recv() {
        kept.push(record);
    }
    eprintln!("records: {kept:?}");
    assert!(
        kept.iter()
            .any(|record| matches!(record, Record::Session(_)))
    );
    assert!(
        kept.iter()
            .any(|record| matches!(record, Record::Transcript(_)))
    );
    drop(agent);

    // 4. A one-off prompt in a session that is deleted afterwards.
    let deleted = Arc::new(Mutex::new(None::<String>));
    let mut command = Command::new(program());
    command.args(agy::acp_args());
    let oneshot = Oneshot::start(OneshotSpec {
        product: agy::PRODUCT.into(),
        command,
        cwd: root.clone(),
        settings: vec![
            Setting {
                id: "mode".into(),
                value: "default".into(),
                required: true,
            },
            Setting {
                id: "thought_level".into(),
                value: "low".into(),
                required: false,
            },
        ],
        cleanup: Some(Box::new({
            let deleted = deleted.clone();
            move |id| {
                *deleted.lock().unwrap() = Some(id.to_owned());
                let mut command = Command::new(program());
                agy::clean_args(&mut command, id);
                command
            }
        })),
    })
    .unwrap();
    let mut text = String::new();
    let reply = oneshot
        .run(
            "Reply with exactly this JSON and nothing else: {\"alternatives\": [\"Hi\"]}",
            TURN,
            &AtomicBool::new(false),
            |update| {
                if update["sessionUpdate"] == "agent_message_chunk" {
                    text.push_str(update["content"]["text"].as_str().unwrap_or_default());
                }
            },
        )
        .unwrap();
    eprintln!("oneshot: {reply:?} {text:?}");
    assert!(text.contains("alternatives"), "{text}");
    let deadline = Instant::now() + Duration::from_secs(60);
    let id = loop {
        if let Some(id) = deleted.lock().unwrap().clone() {
            break id;
        }
        assert!(Instant::now() < deadline, "the session wasn't deleted");
        std::thread::sleep(Duration::from_millis(100));
    };
    // The clean command runs once the process exited; give it time.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let listed = Command::new(program())
            .args(["conversations", "list", "--limit", "0"])
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&listed.stdout);
        if !listed.contains(&id) {
            break;
        }
        assert!(Instant::now() < deadline, "{id} is still listed");
        std::thread::sleep(Duration::from_secs(1));
    }
    eprintln!("deleted the one-off session {id}");
}
