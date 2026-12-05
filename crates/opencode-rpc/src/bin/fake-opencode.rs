//! A scripted stand-in for `opencode serve --stdio --port 0`, used by the
//! integration tests. It serves HTTP on a loopback port, prints
//! `{"url": ...}` and exits when stdin closes, as opencode does.
//!
//! `FAKE_OPENCODE_SCRIPT` names a script of rules, each answering one
//! request:
//!
//! ```text
//! > POST /api/session/ses_1/prompt
//! < 200 {"data": {}}
//! event {"type": "session.execution.started", "data": {"sessionID": "ses_1"}}
//! sleep 50
//! ```
//!
//! - `> METHOD PATH` starts a rule matching that request; the path matches
//!   without its query. Each rule answers once, in script order.
//! - `< STATUS [json]` is the answer; without one it is `204`.
//! - After answering, the rule's actions run in order: `event <json>`
//!   sends an event to every subscriber, `sleep <ms>`, `close-events` ends
//!   the event streams, `exit <code>` exits, and `stderr <text>`. A rule
//!   with the action `repeat` answers every matching request from then on.
//! - `### ignore-eof` before the rules keeps serving after stdin closes.
//!
//! A rule for `GET /api/event` runs its actions once a subscriber is
//! connected. Requests no rule matches get defaults: `GET /api/info` is
//! version 2.4.3, `GET /api/session/:id` a session on `p/m` in the
//! fake's working directory, `PATCH` and `synthetic` succeed, and anything
//! else is 404.
//!
//! Requests whose password isn't `OPENCODE_PASSWORD` get 401. With
//! `FAKE_OPENCODE_RECORD` set, the pid, arguments, cwd and environment are
//! written there as JSON, every request is appended to `<record>.requests`
//! as a JSON line, and `<record>.eof` is created when stdin closes, when
//! the directory still exists.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

#[derive(Clone)]
struct Rule {
    method: String,
    path: String,
    status: u16,
    body: Option<String>,
    actions: Vec<String>,
}

struct State {
    rules: Mutex<Vec<Option<Rule>>>,
    subscribers: Mutex<Vec<TcpStream>>,
    authorization: String,
    record: Option<String>,
}

fn main() {
    let record = std::env::var("FAKE_OPENCODE_RECORD").ok();
    if let Some(path) = &record {
        let record = json!({
            "pid": std::process::id(),
            "args": std::env::args().skip(1).collect::<Vec<_>>(),
            "cwd": std::env::current_dir().unwrap(),
            "env": std::env::vars().collect::<HashMap<_, _>>(),
        });
        std::fs::write(path, record.to_string()).unwrap();
    }
    let script = std::fs::read_to_string(std::env::var("FAKE_OPENCODE_SCRIPT").unwrap()).unwrap();
    let (rules, ignore_eof) = parse(&script);
    let password = std::env::var("OPENCODE_PASSWORD").unwrap_or_default();
    let state = Arc::new(State {
        rules: Mutex::new(rules.into_iter().map(Some).collect()),
        subscribers: Mutex::new(Vec::new()),
        authorization: format!(
            "Basic {}",
            base64(format!("opencode:{password}").as_bytes())
        ),
        record: record.clone(),
    });

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    println!("{}", json!({"url": format!("http://127.0.0.1:{port}")}));
    std::io::stdout().flush().unwrap();

    thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
        // The test may have removed its directory by now.
        if let Some(path) = &record {
            let _ = std::fs::write(format!("{path}.eof"), "");
        }
        if !ignore_eof {
            std::process::exit(0);
        }
    });

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let state = state.clone();
        thread::spawn(move || serve(&state, stream));
    }
}

fn parse(script: &str) -> (Vec<Rule>, bool) {
    let mut rules: Vec<Rule> = Vec::new();
    let mut ignore_eof = false;
    for line in script
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if line == "### ignore-eof" {
            ignore_eof = true;
        } else if let Some(request) = line.strip_prefix("> ") {
            let (method, path) = request.split_once(' ').unwrap();
            rules.push(Rule {
                method: method.to_owned(),
                path: path.to_owned(),
                status: 204,
                body: None,
                actions: Vec::new(),
            });
        } else if let Some(answer) = line.strip_prefix("< ") {
            let rule = rules.last_mut().unwrap();
            let (status, body) = answer.split_once(' ').unwrap_or((answer, ""));
            rule.status = status.parse().unwrap();
            rule.body = (!body.is_empty()).then(|| body.to_owned());
        } else {
            rules.last_mut().unwrap().actions.push(line.to_owned());
        }
    }
    (rules, ignore_eof)
}

/// Serves one connection's requests until it closes.
fn serve(state: &Arc<State>, stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or_default().to_owned();
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let length: usize = headers
            .get("content-length")
            .and_then(|length| length.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let authorized = headers.get("authorization") == Some(&state.authorization);
        let path = target.split('?').next().unwrap_or_default().to_owned();
        if let Some(record) = &state.record {
            let line =
                json!({"method": method, "path": target, "body": body, "authorized": authorized});
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(format!("{record}.requests"))
            {
                let _ = writeln!(file, "{line}");
            }
        }
        if !authorized {
            respond(&mut stream, 401, Some(r#"{"message":"unauthorized"}"#));
            continue;
        }
        let rule = {
            let mut rules = state.rules.lock().unwrap();
            rules
                .iter_mut()
                .find(|rule| {
                    rule.as_ref()
                        .is_some_and(|rule| rule.method == method && rule.path == path)
                })
                .and_then(|slot| match slot {
                    Some(rule) if rule.actions.iter().any(|action| action == "repeat") => {
                        Some(rule.clone())
                    }
                    _ => slot.take(),
                })
        };
        if method == "GET" && path == "/api/event" {
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n\r\n";
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            let connected = json!({"type": "server.connected", "data": {}});
            let _ = write!(stream, ": heartbeat\n\ndata: {connected}\n\n");
            state
                .subscribers
                .lock()
                .unwrap()
                .push(stream.try_clone().unwrap());
            if let Some(rule) = rule {
                run(state, &rule.actions);
            }
            return;
        }
        match rule {
            Some(rule) => {
                respond(&mut stream, rule.status, rule.body.as_deref());
                let state = state.clone();
                thread::spawn(move || run(&state, &rule.actions));
            }
            None => {
                let (status, body) = default(&method, &path);
                respond(&mut stream, status, body.as_deref());
            }
        }
    }
}

fn default(method: &str, path: &str) -> (u16, Option<String>) {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method, segments.as_slice()) {
        ("GET", ["api", "info"]) => (200, Some(json!({"version": "2.4.3"}).to_string())),
        ("GET", ["api", "session", id]) => (
            200,
            Some(
                json!({"data": {
                    "id": id,
                    "model": {"id": "m", "providerID": "p", "variant": "default"},
                    "time": {"created": 1, "updated": 1},
                    "location": {"directory": std::env::current_dir().unwrap()},
                }})
                .to_string(),
            ),
        ),
        ("PATCH", _) | ("DELETE", ["api", "session", _]) => (204, None),
        ("POST", ["api", "session", _, "synthetic"]) => (200, Some(r#"{"data":{}}"#.into())),
        _ => (
            404,
            Some(
                json!({"_tag": "NotFound", "message": format!("no route for {method} {path}")})
                    .to_string(),
            ),
        ),
    }
}

fn respond(stream: &mut TcpStream, status: u16, body: Option<&str>) {
    let body = body.unwrap_or_default();
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Status",
    };
    let content_type = if body.is_empty() {
        String::new()
    } else {
        "content-type: application/json\r\n".into()
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\n{content_type}content-length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.flush();
}

fn run(state: &State, actions: &[String]) {
    for action in actions {
        let (name, arg) = action.split_once(' ').unwrap_or((action, ""));
        match name {
            "event" => {
                let event: Value = serde_json::from_str(arg).unwrap();
                let mut subscribers = state.subscribers.lock().unwrap();
                subscribers.retain_mut(|stream| {
                    write!(stream, "data: {event}\n\n")
                        .and_then(|()| stream.flush())
                        .is_ok()
                });
            }
            "sleep" => thread::sleep(Duration::from_millis(arg.parse().unwrap())),
            "close-events" => {
                for stream in state.subscribers.lock().unwrap().drain(..) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            }
            "stderr" => eprintln!("{arg}"),
            "repeat" => {}
            "exit" => std::process::exit(arg.parse().unwrap()),
            _ => {
                eprintln!("fake-opencode: unknown action {action}");
                std::process::exit(99);
            }
        }
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &byte)| n | (u32::from(byte) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}
