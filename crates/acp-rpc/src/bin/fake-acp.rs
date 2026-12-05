//! A scripted stand-in for an ACP agent such as `agy acp`, used by the
//! integration tests.
//!
//! `FAKE_ACP_DIR` holds `script-<n>` for the n-th process started with it;
//! each line is one step:
//!
//! - `>>> {json}`: read one stdin message and require it to equal `json`,
//!   ignoring `jsonrpc`. For a request, the script's `id` is mapped to the
//!   one received, and printed responses with that id get the received one.
//!   A prompt's `<draftmux-…>` text blocks are ignored unless `json` has
//!   one.
//! - `{json}`: print it, with `jsonrpc` added.
//! - `### sleep <ms>`, `### stderr <text>`, `### exit <code>`.
//! - `### eof`: wait for stdin to close, then exit 0. `eof-<n>` is created
//!   first.
//! - `### hang`: sleep until killed.
//! - `### write <path> <json string>`: replace a file's content with the
//!   string, as a tool writes the draft.
//! - `### no-input <ms>`: require that no message arrives for that long.
//!
//! A mismatch prints to stderr and exits 99. The arguments and cwd are
//! written to `record-<n>` first, and every message received is appended
//! to `received-<n>`.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some("clean".as_ref()) {
        let session = args.next().unwrap();
        std::fs::write(args.next().unwrap(), session.to_str().unwrap()).unwrap();
        return;
    }
    let dir = PathBuf::from(std::env::var_os("FAKE_ACP_DIR").unwrap());
    let n = claim(&dir);
    let record = json!({
        "args": std::env::args().skip(1).collect::<Vec<_>>(),
        "cwd": std::env::current_dir().unwrap(),
    });
    std::fs::write(dir.join(format!("record-{n}")), record.to_string()).unwrap();
    let script = std::fs::read_to_string(dir.join(format!("script-{n}"))).unwrap();
    // Unbuffered by std, so `no-input` can poll the descriptor.
    // SAFETY: fd 0 is open and only used through this reader.
    #[cfg(unix)]
    let mut stdin = std::io::BufReader::new(unsafe {
        <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(0)
    });
    #[cfg(windows)]
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let mut ids = HashMap::<String, Value>::new();
    let received_log = dir.join(format!("received-{n}"));

    for step in script.lines().filter(|line| !line.trim().is_empty()) {
        if let Some(expected) = step.strip_prefix(">>> ") {
            let mut expected: Value = serde_json::from_str(expected).unwrap();
            let mut line = String::new();
            if stdin.read_line(&mut line).unwrap() == 0 {
                fail(&format!("stdin closed, expected {expected}"));
            }
            append(&received_log, line.trim_end());
            let mut received: Value = serde_json::from_str(&line).unwrap();
            for message in [&mut expected, &mut received] {
                message.as_object_mut().unwrap().remove("jsonrpc");
            }
            if expected.get("method").is_some() {
                let from = expected.as_object_mut().unwrap().remove("id");
                let to = received.as_object_mut().unwrap().remove("id");
                if let (Some(from), Some(to)) = (from, to) {
                    ids.insert(from.to_string(), to);
                }
            }
            if !has_blocks(&expected) {
                drop_blocks(&mut received);
            }
            if received != expected {
                fail(&format!("expected {expected}, received {received}"));
            }
        } else if let Some(directive) = step.strip_prefix("### ") {
            let (name, arg) = directive.split_once(' ').unwrap_or((directive, ""));
            match name {
                "sleep" => std::thread::sleep(Duration::from_millis(arg.parse().unwrap())),
                "stderr" => eprintln!("{arg}"),
                "exit" => std::process::exit(arg.parse().unwrap()),
                "eof" => {
                    std::fs::write(dir.join(format!("eof-{n}")), "").unwrap();
                    loop {
                        let mut rest = String::new();
                        if stdin.read_line(&mut rest).unwrap() == 0 {
                            std::process::exit(0);
                        }
                        // A session/close may come before stdin closes.
                        append(&received_log, rest.trim_end());
                    }
                }
                "hang" => loop {
                    std::thread::sleep(Duration::from_secs(60));
                },
                "write" => {
                    let (path, text) = arg.split_once(' ').unwrap();
                    let text: String = serde_json::from_str(text).unwrap();
                    std::fs::write(path, text).unwrap();
                }
                #[cfg(unix)]
                "no-input" => {
                    let ms: i32 = arg.parse().unwrap();
                    if !stdin.buffer().is_empty() || readable(ms) {
                        let mut line = String::new();
                        if stdin.read_line(&mut line).unwrap() > 0 {
                            fail(&format!("expected no input, received {line}"));
                        }
                    }
                }
                other => fail(&format!("unknown directive {other}")),
            }
        } else {
            let mut value: Value = serde_json::from_str(step).unwrap();
            if value.get("method").is_none()
                && let Some(id) = value.get("id")
                && let Some(to) = ids.get(&id.to_string())
            {
                value["id"] = to.clone();
            }
            value["jsonrpc"] = json!("2.0");
            writeln!(stdout, "{value}").unwrap();
            stdout.flush().unwrap();
        }
    }
}

fn is_block(block: &Value) -> bool {
    block["text"]
        .as_str()
        .is_some_and(|text| text.starts_with("<draftmux-"))
}

fn has_blocks(message: &Value) -> bool {
    message["params"]["prompt"]
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(is_block))
}

fn drop_blocks(message: &mut Value) {
    if let Some(blocks) = message
        .pointer_mut("/params/prompt")
        .and_then(Value::as_array_mut)
    {
        blocks.retain(|block| !is_block(block));
    }
}

fn append(path: &Path, line: &str) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

/// The lowest process number not yet taken in `dir`.
fn claim(dir: &Path) -> usize {
    (0..)
        .find(|n| {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(format!("claimed-{n}")))
            {
                Ok(_) => true,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(err) => fail(&format!("claiming a script in {}: {err}", dir.display())),
            }
        })
        .unwrap()
}

/// Whether stdin becomes readable within `ms`.
#[cfg(unix)]
fn readable(ms: i32) -> bool {
    let mut fd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: polls one valid pollfd.
    unsafe { libc::poll(&mut fd, 1, ms) > 0 }
}

fn fail(message: &str) -> ! {
    eprintln!("fake-acp: {message}");
    std::process::exit(99);
}
