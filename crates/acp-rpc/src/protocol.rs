//! The parts of the Agent Client Protocol (JSON-RPC 2.0 over stdio) the
//! client uses, read leniently from `serde_json::Value`s: an agent may add
//! fields, and a field it leaves out reads as empty.

use draftmux_agent::Content;
use serde_json::{Value, json};

/// The ACP version this client speaks.
pub(crate) const PROTOCOL_VERSION: u64 = 1;

/// A request `id`'s `method` call with `params`.
pub(crate) fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub(crate) fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// The answer to the agent's request `id`.
pub(crate) fn response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// The error answer to the agent's request `id`.
pub(crate) fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// `initialize`'s parameters. The client offers no file system or
/// terminal access: the agent uses its own tools.
pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientCapabilities": {
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
        },
        "clientInfo": {"name": "draftmux", "version": env!("CARGO_PKG_VERSION")},
    })
}

/// A user message as ACP content blocks.
pub(crate) fn content_blocks(content: &[Content]) -> Vec<Value> {
    content
        .iter()
        .map(|part| match part {
            Content::Text(text) => json!({"type": "text", "text": text}),
            Content::Image(image) => {
                json!({"type": "image", "mimeType": image.media_type, "data": image.data})
            }
        })
        .collect()
}

/// What a JSON-RPC message is.
pub(crate) enum Kind<'a> {
    /// The answer to our request `id`: its result, or its error message.
    Response(u64, Result<&'a Value, String>),
    /// The agent's request `id`.
    Request(&'a Value, &'a str, &'a Value),
    Notification(&'a str, &'a Value),
    Invalid,
}

pub(crate) fn kind(message: &Value) -> Kind<'_> {
    let method = message["method"].as_str();
    let id = message.get("id").filter(|id| !id.is_null());
    match (method, id) {
        (Some(method), Some(id)) => Kind::Request(id, method, &message["params"]),
        (Some(method), None) => Kind::Notification(method, &message["params"]),
        (None, Some(id)) => {
            let Some(id) = id.as_u64() else {
                return Kind::Invalid;
            };
            match message.get("error").filter(|error| !error.is_null()) {
                Some(error) => Kind::Response(id, Err(error_message(error))),
                None => Kind::Response(id, Ok(&message["result"])),
            }
        }
        (None, None) => Kind::Invalid,
    }
}

/// A JSON-RPC error's message, with its data when that says more.
pub(crate) fn error_message(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("unknown error").trim();
    match &error["data"] {
        Value::String(data) if !data.trim().is_empty() && data.trim() != message => {
            format!("{message}: {}", data.trim())
        }
        Value::Object(data) => match data.get("details").or(data.get("message")) {
            Some(Value::String(detail)) if !detail.trim().is_empty() => {
                format!("{message}: {}", detail.trim())
            }
            _ => message.to_owned(),
        },
        _ => message.to_owned(),
    }
}

/// One of a session's configuration options, such as its model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    /// The current value's id.
    pub current: String,
    /// The values it takes, in the agent's order: id and display name.
    pub values: Vec<(String, String)>,
}

/// The `configOptions` of a `session/new`, `session/load` or
/// `session/set_config_option` result, or of a `config_option_update`.
/// `None` when there are none.
pub(crate) fn config_options(value: &Value) -> Option<Vec<ConfigOption>> {
    let options = value["configOptions"].as_array()?;
    Some(
        options
            .iter()
            .filter_map(|option| {
                Some(ConfigOption {
                    id: option["id"].as_str()?.to_owned(),
                    name: option["name"].as_str().unwrap_or_default().to_owned(),
                    current: option["currentValue"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    values: option["options"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        // Grouped options list their values under `options`.
                        .flat_map(|entry| match entry["options"].as_array() {
                            Some(group) => group.iter().collect(),
                            None => vec![entry],
                        })
                        .filter_map(|value| {
                            let id = value["value"].as_str()?;
                            let name = value["name"].as_str().unwrap_or(id);
                            Some((id.to_owned(), name.to_owned()))
                        })
                        .collect(),
                })
            })
            .collect(),
    )
}

/// A tool call as its `tool_call` and later `tool_call_update`s describe
/// it: each update replaces only the fields it has.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolCall {
    pub id: String,
    /// The agent's own name for the tool, when it says, such as agy's
    /// `write_file`. Not part of ACP.
    pub name: Option<String>,
    pub title: String,
    /// `read`, `edit`, `delete`, `move`, `search`, `execute`, `think`,
    /// `fetch`, `switch_mode` or `other`.
    pub kind: String,
    /// `pending`, `in_progress`, `completed` or `failed`.
    pub status: String,
    pub locations: Vec<String>,
    pub raw_input: Value,
    pub raw_output: Value,
    pub content: Vec<Value>,
}

impl ToolCall {
    /// The call a `tool_call` update or a permission request's `toolCall`
    /// describes.
    pub(crate) fn new(update: &Value) -> Option<Self> {
        let mut call = ToolCall {
            id: update["toolCallId"].as_str()?.to_owned(),
            kind: "other".into(),
            status: "pending".into(),
            ..ToolCall::default()
        };
        call.update(update);
        Some(call)
    }

    /// Applies the fields `update` has.
    pub(crate) fn update(&mut self, update: &Value) {
        if let Some(name) = update["name"].as_str() {
            self.name = Some(name.to_owned());
        }
        if let Some(title) = update["title"].as_str() {
            self.title = title.to_owned();
        }
        if let Some(kind) = update["kind"].as_str() {
            self.kind = kind.to_owned();
        }
        if let Some(status) = update["status"].as_str() {
            self.status = status.to_owned();
        }
        if let Some(locations) = update["locations"].as_array() {
            self.locations = locations
                .iter()
                .filter_map(|location| location["path"].as_str().map(str::to_owned))
                .collect();
        }
        if let Some(input) = update.get("rawInput").filter(|input| !input.is_null()) {
            self.raw_input = input.clone();
        }
        if let Some(output) = update.get("rawOutput").filter(|output| !output.is_null()) {
            self.raw_output = output.clone();
        }
        if let Some(content) = update["content"].as_array() {
            self.content = content.clone();
        }
    }

    /// The diffs in its content.
    pub fn diffs(&self) -> impl Iterator<Item = Diff<'_>> {
        self.content
            .iter()
            .filter(|item| item["type"] == "diff")
            .filter_map(|item| {
                Some(Diff {
                    path: item["path"].as_str()?,
                    old: item["oldText"].as_str(),
                    new: item["newText"].as_str()?,
                })
            })
    }

    /// Every path it names: its locations and its diffs' paths.
    pub fn paths(&self) -> Vec<&str> {
        let mut paths: Vec<&str> = self.locations.iter().map(String::as_str).collect();
        paths.extend(self.diffs().map(|diff| diff.path));
        paths
    }

    /// The text of its content, or of its raw output when it has none.
    pub fn output_text(&self) -> String {
        let text: Vec<&str> = self
            .content
            .iter()
            .filter(|item| item["type"] == "content")
            .filter_map(|item| item["content"]["text"].as_str())
            .collect();
        if !text.is_empty() {
            return text.join("\n");
        }
        match &self.raw_output {
            Value::String(text) => text.clone(),
            Value::Object(object) => match object.get("output").or(object.get("error")) {
                Some(Value::String(text)) => text.clone(),
                _ => String::new(),
            },
            _ => String::new(),
        }
    }
}

/// A file change a tool call reports: the whole file's text after it, and
/// before it unless it created the file. A permission request's diff may
/// hold only the changed snippet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Diff<'a> {
    pub path: &'a str,
    pub old: Option<&'a str>,
    pub new: &'a str,
}

/// A text content block's text, such as a message chunk's.
pub(crate) fn chunk_text(update: &Value) -> Option<&str> {
    let content = &update["content"];
    (content["type"] == "text").then(|| content["text"].as_str())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_told_apart() {
        let response = json!({"jsonrpc": "2.0", "id": 3, "result": {"a": 1}});
        assert!(matches!(kind(&response), Kind::Response(3, Ok(r)) if r["a"] == 1));
        let failed = json!({"id": 4, "error": {"code": -1, "message": "no", "data": "why"}});
        assert!(matches!(kind(&failed), Kind::Response(4, Err(e)) if e == "no: why"));
        let request = json!({"id": "1", "method": "session/request_permission", "params": {}});
        assert!(
            matches!(kind(&request), Kind::Request(id, "session/request_permission", _) if id == "1")
        );
        let note = json!({"method": "session/update", "params": {"x": 1}});
        assert!(matches!(kind(&note), Kind::Notification("session/update", p) if p["x"] == 1));
        assert!(matches!(kind(&json!({"id": "x"})), Kind::Invalid));
    }

    #[test]
    fn config_options_read_flat_and_grouped_values() {
        let value = json!({"configOptions": [
            {"id": "model", "name": "Model", "currentValue": "a",
             "options": [{"value": "a", "name": "A"}, {"value": "b"}]},
            {"id": "grouped", "currentValue": "x",
             "options": [{"group": "g", "options": [{"value": "x", "name": "X"}]}]},
            {"name": "no id"}
        ]});
        let options = config_options(&value).unwrap();
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].current, "a");
        assert_eq!(
            options[0].values,
            [("a".into(), "A".into()), ("b".into(), "b".into())]
        );
        assert_eq!(options[1].values, [("x".into(), "X".into())]);
        assert_eq!(config_options(&json!({})), None);
    }

    #[test]
    fn tool_calls_merge_their_updates() {
        let mut call = ToolCall::new(&json!({
            "toolCallId": "c1", "name": "edit_file", "kind": "edit", "status": "in_progress",
            "title": "File d.md", "locations": [{"path": "/d.md"}],
            "rawInput": {"Path": "/d.md"}
        }))
        .unwrap();
        call.update(&json!({"toolCallId": "c1", "status": "completed",
            "content": [{"type": "diff", "path": "/d.md", "oldText": "a\n", "newText": "b\n"}]}));
        assert_eq!(call.status, "completed");
        assert_eq!(call.kind, "edit");
        assert_eq!(call.raw_input["Path"], "/d.md");
        assert_eq!(
            call.diffs().collect::<Vec<_>>(),
            [Diff {
                path: "/d.md",
                old: Some("a\n"),
                new: "b\n"
            }]
        );
        assert_eq!(call.paths(), ["/d.md", "/d.md"]);

        let mut failed = ToolCall::new(&json!({"toolCallId": "c2"})).unwrap();
        failed.update(&json!({"rawOutput": "denied"}));
        assert_eq!(failed.output_text(), "denied");
        failed.update(
            &json!({"content": [{"type": "content", "content": {"type": "text", "text": "out"}}]}),
        );
        assert_eq!(failed.output_text(), "out");
    }
}
