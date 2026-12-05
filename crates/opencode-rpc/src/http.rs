//! A blocking HTTP client for one `opencode serve` on loopback: JSON
//! requests and the server-sent event stream, with basic auth.

use std::io::{BufRead, BufReader, Read};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::Error;

/// How long the event stream may stay silent. opencode sends a heartbeat
/// comment every 15 s, so a longer silence means the connection is gone.
const EVENT_SILENCE: Duration = Duration::from_secs(50);
/// The largest JSON answer read, such as a long session's messages.
const MAX_BODY: u64 = 256 * 1024 * 1024;
/// The longest event accepted on the stream.
const MAX_EVENT: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Client {
    base: String,
    authorization: String,
    requests: ureq::Agent,
    stream: ureq::Agent,
    /// When the client was made, just after its server answered.
    since: Instant,
}

impl Client {
    /// A client of the server at `base` (`http://127.0.0.1:N`) whose
    /// requests fail after `timeout`.
    pub(crate) fn new(base: &str, password: &str, timeout: Duration) -> Self {
        let agent = |timeout: Option<Duration>, per_read: Option<Duration>| {
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                // A proxy from the environment can't reach loopback.
                .proxy(None)
                .timeout_global(timeout)
                .timeout_per_read(per_read)
                .build()
                .new_agent()
        };
        Self {
            base: base.trim_end_matches('/').to_owned(),
            authorization: format!(
                "Basic {}",
                base64(format!("opencode:{password}").as_bytes())
            ),
            requests: agent(Some(timeout), None),
            stream: agent(None, Some(EVENT_SILENCE)),
            since: Instant::now(),
        }
    }

    /// How long ago the client was made.
    pub(crate) fn age(&self) -> Duration {
        self.since.elapsed()
    }

    pub(crate) fn get(&self, path: &str) -> Result<Value, Error> {
        self.call("GET", path, None, None)
    }

    pub(crate) fn post(&self, path: &str, body: &Value) -> Result<Value, Error> {
        self.call("POST", path, Some(body), None)
    }

    pub(crate) fn patch(&self, path: &str, body: &Value) -> Result<Value, Error> {
        self.call("PATCH", path, Some(body), None)
    }

    /// Sends a request and reads its JSON answer, `null` when it has none.
    /// `timeout` replaces the client's own.
    pub(crate) fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Option<Duration>,
    ) -> Result<Value, Error> {
        fn timed<B>(
            builder: ureq::RequestBuilder<B>,
            timeout: Option<Duration>,
        ) -> ureq::RequestBuilder<B> {
            match timeout {
                Some(timeout) => builder.config().timeout_global(Some(timeout)).build(),
                None => builder,
            }
        }
        let url = format!("{}{path}", self.base);
        let auth = self.authorization.as_str();
        let response = match method {
            "GET" => timed(self.requests.get(&url), timeout)
                .header("authorization", auth)
                .call(),
            "DELETE" => timed(self.requests.delete(&url), timeout)
                .header("authorization", auth)
                .call(),
            "POST" | "PATCH" | "PUT" => {
                let builder = match method {
                    "POST" => self.requests.post(&url),
                    "PATCH" => self.requests.patch(&url),
                    _ => self.requests.put(&url),
                };
                let body = body.cloned().unwrap_or_else(|| serde_json::json!({}));
                timed(builder, timeout)
                    .header("authorization", auth)
                    .header("content-type", "application/json")
                    .send(body.to_string())
            }
            _ => return Err(Error::Protocol(format!("unsupported method {method}"))),
        };
        answer(response, method, path)
    }

    /// Subscribes to the server's events. Returns once the server answered,
    /// so events from here on are delivered.
    pub(crate) fn events(&self) -> Result<Events, Error> {
        let url = format!("{}/api/event", self.base);
        let mut response = self
            .stream
            .get(&url)
            .header("authorization", self.authorization.as_str())
            .header("accept", "text/event-stream")
            .call()
            .map_err(transport)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.body_mut().read_to_string().unwrap_or_default();
            return Err(rejected(status, &body));
        }
        let reader = response.into_body().into_reader();
        Ok(Events {
            reader: BufReader::new(Box::new(reader)),
            parser: SseParser::default(),
        })
    }
}

fn answer(
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    method: &str,
    path: &str,
) -> Result<Value, Error> {
    let mut response = response.map_err(transport)?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .read_to_string()
        .map_err(transport)?;
    if !(200..300).contains(&status) {
        return Err(rejected(status, &body));
    }
    if body.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&body).map_err(|err| {
        Error::Protocol(format!("{method} {path} answered with invalid JSON: {err}"))
    })
}

/// opencode's error answer: `{"_tag": ..., "message": ...}`.
fn rejected(status: u16, body: &str) -> Error {
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| {
            let body = body.trim();
            if body.is_empty() {
                format!("opencode answered with status {status}")
            } else {
                format!("opencode answered with status {status}: {body}")
            }
        });
    Error::Rejected(message)
}

fn transport(err: ureq::Error) -> Error {
    match err {
        ureq::Error::Timeout(_) => Error::Timeout,
        err => Error::Connection(err.to_string()),
    }
}

/// The server's events, in order. Ends when the connection does.
pub(crate) struct Events {
    reader: BufReader<Box<dyn Read + Send>>,
    parser: SseParser,
}

impl Iterator for Events {
    /// An event's JSON, or why the stream broke.
    type Item = Result<Value, String>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut line = Vec::new();
        loop {
            line.clear();
            match self.reader.read_until(b'\n', &mut line) {
                Ok(0) => return None,
                Ok(_) => {}
                Err(err) => return Some(Err(err.to_string())),
            }
            match self.parser.line(&line) {
                Ok(Some(data)) => match serde_json::from_str(&data) {
                    Ok(event) => return Some(Ok(event)),
                    Err(err) => eprintln!("opencode-rpc: skipping an event that isn't JSON: {err}"),
                },
                Ok(None) => {}
                Err(err) => return Some(Err(err)),
            }
        }
    }
}

/// Reads `text/event-stream` lines into the data of each event.
#[derive(Default)]
pub(crate) struct SseParser {
    data: Option<String>,
}

impl SseParser {
    /// Takes one line, with or without its line ending. Returns the data of
    /// the event a blank line completes.
    pub(crate) fn line(&mut self, line: &[u8]) -> Result<Option<String>, String> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return Ok(self.data.take());
        }
        if line.starts_with(b":") {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(line);
        let (field, value) = line.split_once(':').unwrap_or((&line, ""));
        if field == "data" {
            let value = value.strip_prefix(' ').unwrap_or(value);
            let data = self.data.get_or_insert_with(String::new);
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value);
            if data.len() > MAX_EVENT {
                return Err(format!("an event is longer than {MAX_EVENT} bytes"));
            }
        }
        Ok(None)
    }
}

/// A random password for one server, as hex.
pub(crate) fn password() -> Result<String, Error> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes)
        .map_err(|err| Error::Spawn(format!("couldn't make a server password: {err}")))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Standard base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard_encoding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"opencode:pw"), "b3BlbmNvZGU6cHc=");
    }

    #[test]
    fn events_are_framed_by_blank_lines() {
        let input = ": heartbeat\n\ndata: {\"a\":1}\r\n\r\nevent: x\ndata: {\"b\":\ndata:2}\nid: 7\n\ndata: tail";
        let mut parser = SseParser::default();
        let events: Vec<String> = input
            .split_inclusive('\n')
            .filter_map(|line| parser.line(line.as_bytes()).unwrap())
            .collect();
        assert_eq!(events, ["{\"a\":1}", "{\"b\":\n2}"]);
    }

    #[test]
    fn passwords_differ() {
        let a = password().unwrap();
        assert_eq!(a.len(), 48);
        assert_ne!(a, password().unwrap());
    }
}
