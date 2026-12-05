//! One `opencode serve --stdio` process: its address, the stdin lease,
//! output draining and shutdown.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::http::Client;

/// How long opencode gets to exit after stdin closes before SIGTERM, then
/// before the process group is killed. opencode treats stdin EOF as the end
/// of its lease and exits at once.
const EOF_GRACE: Duration = Duration::from_secs(3);
const TERM_GRACE: Duration = Duration::from_secs(2);
/// How long to wait for stdout and stderr to reach EOF after opencode exits.
/// A process it started can keep the pipes open.
const DRAIN_GRACE: Duration = Duration::from_secs(1);
const STDERR_TAIL: usize = 16 * 1024;

/// The arguments that make `opencode` serve one client over loopback.
pub(crate) const SERVE_ARGS: &[&str] = &["serve", "--stdio", "--port", "0"];
/// The environment variable opencode reads its server password from.
pub(crate) const PASSWORD_VAR: &str = "OPENCODE_PASSWORD";

pub(crate) struct Server {
    /// Held open as the server's lease: opencode exits when it closes.
    stdin: Option<ChildStdin>,
    group: draftmux_process::Group,
    exit: Arc<ExitState>,
}

/// The `url` opencode prints once it serves, or why it printed none.
pub(crate) struct Address(mpsc::Receiver<Result<String, String>>);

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

impl Server {
    /// Spawns `command` serving on a free loopback port with `password`,
    /// in its own process group. `on_exit` gets the exit status and the
    /// tail of stderr once the process exited and its output was read.
    pub(crate) fn spawn(
        mut command: Command,
        password: &str,
        on_exit: impl FnOnce(String, String) + Send + 'static,
    ) -> io::Result<(Self, Address)> {
        command
            .args(SERVE_ARGS)
            .env(PASSWORD_VAR, password)
            .env_remove("OPENCODE_SERVER_PASSWORD")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, group) = draftmux_process::spawn(&mut command)?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let exit = Arc::new(ExitState::default());
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let (ready_tx, ready) = mpsc::channel();

        let exit_out = exit.clone();
        thread::Builder::new()
            .name("opencode-stdout".into())
            .spawn(move || {
                read_stdout(stdout, ready_tx);
                exit_out.update(|inner| inner.stdout_done = true);
            })?;

        let (exit_err, tail_err) = (exit.clone(), tail.clone());
        thread::Builder::new()
            .name("opencode-stderr".into())
            .spawn(move || {
                read_tail(stderr, &tail_err);
                exit_err.update(|inner| inner.stderr_done = true);
            })?;

        let (exit_wait, wait_group) = (exit.clone(), group.clone());
        thread::Builder::new()
            .name("opencode-wait".into())
            .spawn(move || {
                let status = child.wait();
                exit_wait.update(|inner| inner.exited = true);
                // Whatever opencode started and left running goes with it.
                wait_group.kill();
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
                on_exit(status, stderr);
            })?;

        let server = Self {
            stdin: Some(stdin),
            group,
            exit,
        };
        Ok((server, Address(ready)))
    }
}

impl Address {
    /// Waits up to `timeout` for the address opencode serves on.
    pub(crate) fn wait(self, timeout: Duration) -> Result<String, String> {
        match self.0.recv_timeout(timeout) {
            Ok(ready) => ready,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "opencode printed no server address within {} s",
                timeout.as_secs()
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("opencode exited before printing its server address".into())
            }
        }
    }
}

impl Server {
    /// Closes stdin so opencode shuts down, then escalates to SIGTERM and
    /// killing the process group if it doesn't exit. Returns at once.
    pub(crate) fn stop(mut self) {
        drop(self.stdin.take());
        let (exit, group) = (self.exit.clone(), self.group.clone());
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
            .name("opencode-stop".into())
            .spawn(escalate)
        {
            eprintln!("opencode-rpc: couldn't start the stop thread: {err}");
            self.group.kill();
        }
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

/// Finds the `{"url": ...}` line among opencode's first lines, then reads
/// stdout to its end so opencode never blocks writing it.
fn read_stdout(stdout: impl Read, ready: mpsc::Sender<Result<String, String>>) {
    let mut reader = BufReader::new(stdout);
    let mut ready = Some(ready);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => return,
            Ok(_) => {}
            Err(err) => {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(format!("reading opencode's output failed: {err}")));
                }
                return;
            }
        }
        if let Some(sender) = &ready
            && let Ok(line) = serde_json::from_slice::<Value>(&buf)
            && let Some(url) = line["url"].as_str()
        {
            let _ = sender.send(Ok(url.to_owned()));
            ready = None;
        }
    }
}

/// Keeps the last [`STDERR_TAIL`] bytes of stderr for error reports.
fn read_tail(mut stderr: impl Read, tail: &Mutex<VecDeque<u8>>) {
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

/// Fails unless the server is opencode 2.0 or later.
pub(crate) fn check_version(client: &Client) -> Result<(), String> {
    let info = client
        .get("/api/info")
        .map_err(|err| format!("couldn't read opencode's version: {err}"))?;
    let version = info["version"].as_str().unwrap_or("unknown");
    if supported(version) {
        Ok(())
    } else {
        Err(format!(
            "opencode {version} isn't supported: Draftmux needs opencode 2.0 or later"
        ))
    }
}

/// Whether `version`, as `GET /api/info` reports it, is 2.0 or later.
fn supported(version: &str) -> bool {
    let version = version.trim().trim_start_matches('v');
    version
        .split(['.', '-'])
        .next()
        .and_then(|major| major.parse::<u64>().ok())
        .is_some_and(|major| major >= 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_line_is_found_among_other_output() {
        let (tx, rx) = mpsc::channel();
        read_stdout(
            "starting\n{\"level\":1}\n{\"url\":\"http://127.0.0.1:4096\"}\nmore\n".as_bytes(),
            tx,
        );
        assert_eq!(rx.recv().unwrap(), Ok("http://127.0.0.1:4096".into()));
    }

    #[test]
    fn versions_below_two_are_unsupported() {
        assert!(supported("2.4.3"));
        assert!(supported("v2.0.0-beta.1"));
        assert!(supported("10.1"));
        assert!(!supported("1.19.6"));
        assert!(!supported("0.0.0-dev"));
        assert!(!supported("local"));
    }
}
