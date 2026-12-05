//! Draftmux's own record of a draft's ACP conversation, as the chat showed
//! it: one JSON entry per line, appended as the conversation goes. The
//! agent keeps the conversation the model sees in its own storage, which
//! the client doesn't read; replaying it through `session/load` is up to
//! each agent, so the chat's history comes from this file instead.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use draftmux_agent as contract;
use serde::{Deserialize, Serialize};

/// One line of the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Entry {
    User {
        content: Vec<ContentEntry>,
    },
    Assistant {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCallEntry>,
        stop: StopEntry,
    },
    ToolResult {
        id: String,
        output: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        patch: Option<String>,
    },
    Compacted,
    /// The conversation's size in tokens as the model last saw it.
    Context {
        tokens: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ContentEntry {
    Text { text: String },
    Image { media_type: String, data: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ToolCallEntry {
    id: String,
    kind: ToolKindEntry,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
enum ToolKindEntry {
    Bash { command: String },
    Read { path: String },
    Edit { path: String },
    Write { path: String, content: String },
    Grep { pattern: String },
    Find { pattern: String },
    Ls { path: String },
    Other { name: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stop", rename_all = "snake_case")]
pub(crate) enum StopEntry {
    Completed,
    Aborted,
    Error { error: Option<String> },
}

impl Entry {
    pub(crate) fn user(content: &[contract::Content]) -> Self {
        Entry::User {
            content: content
                .iter()
                .map(|part| match part {
                    contract::Content::Text(text) => ContentEntry::Text { text: text.clone() },
                    contract::Content::Image(image) => ContentEntry::Image {
                        media_type: image.media_type.clone(),
                        data: image.data.clone(),
                    },
                })
                .collect(),
        }
    }

    pub(crate) fn assistant(
        text: &str,
        tool_calls: &[contract::ToolCall],
        stop: &contract::Stop,
    ) -> Self {
        Entry::Assistant {
            text: text.to_owned(),
            tool_calls: tool_calls.iter().map(ToolCallEntry::from).collect(),
            stop: match stop {
                contract::Stop::Completed => StopEntry::Completed,
                contract::Stop::Aborted => StopEntry::Aborted,
                contract::Stop::Error(error) => StopEntry::Error {
                    error: error.clone(),
                },
            },
        }
    }

    pub(crate) fn tool_result(id: &str, result: &contract::ToolResult) -> Self {
        Entry::ToolResult {
            id: id.to_owned(),
            output: result.output.clone(),
            is_error: result.is_error,
            duration_ms: result.duration.map(|d| d.as_millis() as u64),
            patch: result.patch.clone(),
        }
    }

    fn message(self) -> Option<contract::Message> {
        Some(match self {
            Entry::User { content } => contract::Message::User(
                content
                    .into_iter()
                    .map(|part| match part {
                        ContentEntry::Text { text } => contract::Content::Text(text),
                        ContentEntry::Image { media_type, data } => {
                            contract::Content::Image(contract::Image { media_type, data })
                        }
                    })
                    .collect(),
            ),
            Entry::Assistant {
                text,
                tool_calls,
                stop,
            } => contract::Message::Assistant {
                text,
                tool_calls: tool_calls
                    .into_iter()
                    .map(contract::ToolCall::from)
                    .collect(),
                stop: match stop {
                    StopEntry::Completed => contract::Stop::Completed,
                    StopEntry::Aborted => contract::Stop::Aborted,
                    StopEntry::Error { error } => contract::Stop::Error(error),
                },
            },
            Entry::ToolResult {
                id,
                output,
                is_error,
                duration_ms,
                patch,
            } => contract::Message::ToolResult {
                id,
                result: contract::ToolResult {
                    output,
                    is_error,
                    duration: duration_ms.map(Duration::from_millis),
                    patch,
                },
            },
            Entry::Compacted => contract::Message::Compacted,
            Entry::Context { .. } => return None,
        })
    }
}

impl From<&contract::ToolCall> for ToolCallEntry {
    fn from(call: &contract::ToolCall) -> Self {
        use contract::ToolKind as K;
        let kind = match call.kind.clone() {
            K::Bash { command } => ToolKindEntry::Bash { command },
            K::Read { path } => ToolKindEntry::Read { path },
            K::Edit { path } => ToolKindEntry::Edit { path },
            K::Write { path, content } => ToolKindEntry::Write { path, content },
            K::Grep { pattern } => ToolKindEntry::Grep { pattern },
            K::Find { pattern } => ToolKindEntry::Find { pattern },
            K::Ls { path } => ToolKindEntry::Ls { path },
            K::Other { name } => ToolKindEntry::Other { name },
        };
        Self {
            id: call.id.clone(),
            kind,
        }
    }
}

impl From<ToolCallEntry> for contract::ToolCall {
    fn from(entry: ToolCallEntry) -> Self {
        use contract::ToolKind as K;
        let kind = match entry.kind {
            ToolKindEntry::Bash { command } => K::Bash { command },
            ToolKindEntry::Read { path } => K::Read { path },
            ToolKindEntry::Edit { path } => K::Edit { path },
            ToolKindEntry::Write { path, content } => K::Write { path, content },
            ToolKindEntry::Grep { pattern } => K::Grep { pattern },
            ToolKindEntry::Find { pattern } => K::Find { pattern },
            ToolKindEntry::Ls { path } => K::Ls { path },
            ToolKindEntry::Other { name } => K::Other { name },
        };
        Self { id: entry.id, kind }
    }
}

/// The file a draft's conversation is recorded in.
pub(crate) struct Log {
    path: PathBuf,
}

impl Log {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Appends `entries` as one write, creating the file and its directory.
    pub(crate) fn append(&self, entries: &[Entry]) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut text = String::new();
        for entry in entries {
            text.push_str(&serde_json::to_string(entry).map_err(io::Error::other)?);
            text.push('\n');
        }
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(text.as_bytes())
    }

    /// The conversation recorded so far; empty when nothing was. A line
    /// that doesn't parse, such as one cut short by a crash, is skipped.
    pub(crate) fn history(&self) -> io::Result<contract::History> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err),
        };
        let mut messages = Vec::new();
        let mut context = None;
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let Ok(entry) = serde_json::from_str::<Entry>(line) else {
                eprintln!(
                    "acp-rpc: skipping an unreadable line of {}",
                    self.path.display()
                );
                continue;
            };
            match entry {
                Entry::Context { tokens } => context = Some(tokens),
                Entry::Compacted => {
                    context = None;
                    messages.push(contract::Message::Compacted);
                }
                entry => messages.extend(entry.message()),
            }
        }
        Ok(contract::History {
            earlier: 0,
            messages,
            context,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use draftmux_agent::{Content, Image, Message, Stop, ToolCall, ToolKind, ToolResult};

    #[test]
    fn entries_read_back_as_history() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(dir.path().join("session/conversation.jsonl"));
        assert_eq!(log.history().unwrap().messages, []);
        let prompt = vec![
            Content::Text("Hi".into()),
            Content::Image(Image {
                media_type: "image/png".into(),
                data: "AAA".into(),
            }),
        ];
        let call = ToolCall {
            id: "c1".into(),
            kind: ToolKind::Write {
                path: "/d.md".into(),
                content: "x".into(),
            },
        };
        let result = ToolResult {
            output: "ok".into(),
            is_error: false,
            duration: Some(Duration::from_millis(12)),
            patch: Some("@@ -1 +1 @@\n-a\n+x\n".into()),
        };
        log.append(&[
            Entry::user(&prompt),
            Entry::Context { tokens: 10 },
            Entry::assistant("Writing", std::slice::from_ref(&call), &Stop::Completed),
            Entry::tool_result("c1", &result),
            Entry::assistant("", &[], &Stop::Error(Some("boom".into()))),
        ])
        .unwrap();
        let history = log.history().unwrap();
        assert_eq!(history.context, Some(10));
        assert_eq!(
            history.messages,
            [
                Message::User(prompt),
                Message::Assistant {
                    text: "Writing".into(),
                    tool_calls: vec![call],
                    stop: Stop::Completed
                },
                Message::ToolResult {
                    id: "c1".into(),
                    result
                },
                Message::Assistant {
                    text: String::new(),
                    tool_calls: Vec::new(),
                    stop: Stop::Error(Some("boom".into()))
                },
            ]
        );

        // A torn line is skipped, and compaction forgets the size.
        let mut file = OpenOptions::new().append(true).open(log.path()).unwrap();
        file.write_all(b"{\"type\":\"us").unwrap();
        file.write_all(b"\n").unwrap();
        log.append(&[Entry::Compacted]).unwrap();
        let history = log.history().unwrap();
        assert_eq!(history.context, None);
        assert_eq!(history.messages.last(), Some(&Message::Compacted));
        assert_eq!(history.messages.len(), 5);
    }
}
