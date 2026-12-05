//! One running agent process: stdio pipes, reader and writer threads and
//! shutdown.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

/// How long the agent gets to exit after stdin closes before SIGTERM, then
/// before the process group is killed.
const EOF_GRACE: Duration = Duration::from_secs(2);
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for stdout and stderr to reach EOF after the agent
/// exits. A process it started can keep the pipes open.
const DRAIN_GRACE: Duration = Duration::from_secs(1);
const STDERR_TAIL: usize = 16 * 1024;
/// The longest stdout record accepted; a longer one is skipped.
const MAX_RECORD: usize = 32 << 20;

pub(crate) enum Message {
    /// One JSON-RPC message the agent printed.
    Line(Value),
    /// The process exited and its output was read. Always the last message.
    Exited { status: String, stderr: String },
}

pub(crate) struct Connection {
    /// Lines for the writer thread, which owns the agent's stdin. Writing
    /// blocks while the agent doesn't read, so callers only queue.
    stdin: Option<mpsc::Sender<String>>,
    group: draftmux_process::Group,
    exit: Arc<ExitState>,
}

#[derive(Default)]
struct ExitState {
    inner: Mutex<ExitInner>,
    changed: Condvar,
}

#[derive(Default)]
struct ExitInner {
    exited: bool,
    stdout_done: bool,
    stderr_done: bool,
}

impl Connection {
    /// Spawns `command` in its own process group with piped stdio. Every
    /// message the agent prints, then its exit, is passed to `on_message`
    /// from a background thread. `name` names the threads and log lines.
    pub(crate) fn spawn(
        name: &'static str,
        mut command: Command,
        on_message: impl Fn(Message) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, group) = draftmux_process::spawn(&mut command)?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let exit = Arc::new(ExitState::default());
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let on_message = Arc::new(on_message);

        let (exit_out, on_line) = (exit.clone(), on_message.clone());
        thread::Builder::new()
            .name(format!("{name}-stdout"))
            .spawn(move || {
                read_records(name, stdout, |value| on_line(Message::Line(value)));
                exit_out.update(|inner| inner.stdout_done = true);
            })?;

        let (exit_err, tail_err) = (exit.clone(), tail.clone());
        thread::Builder::new()
            .name(format!("{name}-stderr"))
            .spawn(move || {
                read_tail(stderr, &tail_err);
                exit_err.update(|inner| inner.stderr_done = true);
            })?;

        let (lines, queue) = mpsc::channel::<String>();
        thread::Builder::new()
            .name(format!("{name}-stdin"))
            .spawn(move || {
                // Ends when the sender is dropped, closing stdin, or when the
                // agent exits and the write fails.
                for line in queue {
                    if let Err(err) = stdin
                        .write_all(line.as_bytes())
                        .and_then(|()| stdin.flush())
                    {
                        eprintln!("acp-rpc: writing to {name} failed: {err}");
                        return;
                    }
                }
            })?;

        let exit_wait = exit.clone();
        let wait_group = group.clone();
        thread::Builder::new()
            .name(format!("{name}-wait"))
            .spawn(move || {
                let status = child.wait();
                exit_wait.update(|inner| inner.exited = true);
                // Whatever the agent started and left running goes with it.
                wait_group.kill();
                // Deliver everything it wrote before reporting the exit.
                exit_wait.wait_until(Instant::now() + DRAIN_GRACE, |inner| {
                    inner.stdout_done && inner.stderr_done
                });
                let stderr = String::from_utf8_lossy(tail.lock().unwrap().make_contiguous())
                    .trim()
                    .to_string();
                let status = match status {
                    Ok(status) => match status.code() {
                        Some(code) => format!("exit status: {code}"),
                        None => status.to_string(),
                    },
                    Err(err) => format!("wait failed: {err}"),
                };
                on_message(Message::Exited { status, stderr });
            })?;

        Ok(Self {
            stdin: Some(lines),
            group,
            exit,
        })
    }

    /// Queues `message` as one line. Fails only once writing has failed.
    pub(crate) fn send(&self, message: &Value) -> io::Result<()> {
        let mut line = message.to_string();
        line.push('\n');
        self.stdin
            .as_ref()
            .and_then(|stdin| stdin.send(line).ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "the agent's stdin is closed"))
    }

    /// A function that queues messages as [`send`](Self::send) does, for
    /// another thread. It fails once stdin is closed.
    pub(crate) fn sender(&self) -> impl Fn(&Value) -> io::Result<()> + Send + 'static {
        let stdin = self.stdin.clone();
        move |message| {
            let mut line = message.to_string();
            line.push('\n');
            stdin
                .as_ref()
                .and_then(|stdin| stdin.send(line).ok())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "the agent's stdin is closed")
                })
        }
    }

    /// Closes stdin after the queued lines so the agent shuts down, then
    /// escalates to SIGTERM and killing the process group if it doesn't
    /// exit. Returns at once.
    pub(crate) fn stop(mut self) {
        self.stdin = None;
        let group = self.group.clone();
        let exit = self.exit.clone();
        let escalate = move || {
            if exit.wait_until(Instant::now() + EOF_GRACE, |inner| inner.exited) {
                return;
            }
            group.terminate();
            if exit.wait_until(Instant::now() + TERM_GRACE, |inner| inner.exited) {
                return;
            }
            group.kill();
        };
        if let Err(err) = thread::Builder::new()
            .name("acp-stop".into())
            .spawn(escalate)
        {
            eprintln!("acp-rpc: couldn't start the stop thread: {err}");
            self.group.kill();
        }
    }

    /// Kills the process group now.
    pub(crate) fn kill(self) {
        self.group.kill();
    }
}

impl ExitState {
    fn update(&self, f: impl FnOnce(&mut ExitInner)) {
        f(&mut self.inner.lock().unwrap());
        self.changed.notify_all();
    }

    /// Waits until `done` holds or `deadline` passes. Returns whether it holds.
    fn wait_until(&self, deadline: Instant, done: impl Fn(&ExitInner) -> bool) -> bool {
        let mut inner = self.inner.lock().unwrap();
        while !done(&inner) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            inner = self.changed.wait_timeout(inner, deadline - now).unwrap().0;
        }
        true
    }
}

/// Reads LF-terminated JSON records. Only `\n` frames a record; U+2028 and
/// other separators can appear inside JSON strings. Lines that aren't JSON
/// objects are logged and skipped.
fn read_records(name: &str, stdout: impl Read, mut on_record: impl FnMut(Value)) {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match (&mut reader)
            .take(MAX_RECORD as u64 + 1)
            .read_until(b'\n', &mut buf)
        {
            Ok(0) => return,
            Ok(_) => {}
            Err(err) => {
                eprintln!("acp-rpc: reading {name}'s stdout failed: {err}");
                return;
            }
        }
        if buf.len() > MAX_RECORD && buf.last() != Some(&b'\n') {
            eprintln!("acp-rpc: skipping a record from {name} over {MAX_RECORD} bytes");
            // Skip the rest of the line.
            let mut rest = Vec::new();
            if reader.read_until(b'\n', &mut rest).is_err() {
                return;
            }
            continue;
        }
        let mut line = buf.as_slice();
        line = line.strip_suffix(b"\n").unwrap_or(line);
        line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Value>(line) {
            Ok(value) if value.is_object() => on_record(value),
            _ => eprintln!(
                "acp-rpc: skipping a malformed record from {name}: {}",
                String::from_utf8_lossy(&line[..line.len().min(200)])
            ),
        }
    }
}

/// Keeps the last [`STDERR_TAIL`] bytes of stderr for error reports.
fn read_tail(stderr: impl Read, tail: &Mutex<VecDeque<u8>>) {
    let mut stderr = stderr;
    let mut chunk = [0; 4096];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let mut tail = tail.lock().unwrap();
                tail.extend(&chunk[..n]);
                let excess = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..excess);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_lf_framed_objects() {
        let input = b"{\"a\":1}\r\n\n  \nnot json\n[1]\n{\"b\":\"x\\u2028y\"}\n{\"c\":3}";
        let mut seen = Vec::new();
        read_records("test", &input[..], |value| seen.push(value));
        assert_eq!(
            seen,
            [
                serde_json::json!({"a": 1}),
                serde_json::json!({"b": "x\u{2028}y"}),
                serde_json::json!({"c": 3}),
            ]
        );
    }
}
