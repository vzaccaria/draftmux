//! In-process MCP servers ("SDK" servers): tools a host serves to claude
//! over the control channel instead of from a separate process.
//!
//! A server is declared to claude with `--mcp-config` as
//! `{"type": "sdk", "name": …}`. claude then sends each JSON-RPC message
//! for it as an `mcp_message` control request and takes the JSON-RPC reply
//! from the control response's `mcp_response`. A notification gets an empty
//! result as its acknowledgement. claude sends the server's `initialize`
//! before it answers the agent's own `initialize`, and calls go through the
//! usual permission checks first, under the name
//! `mcp__<server>__<tool>` ([`tool_name`]).

use std::fmt;
use std::sync::Arc;

use draftmux_agent::Content;
use futures::future::BoxFuture;
use serde_json::{Value, json};

/// The MCP protocol version answered when claude doesn't name one.
const PROTOCOL_VERSION: &str = "2025-06-18";
/// JSON-RPC "method not found".
const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC "internal error".
const INTERNAL_ERROR: i64 = -32603;

/// The tools of one in-process MCP server, served by the host. Requests
/// return futures, which claude-rpc drives on a thread of its own, so they
/// may wait on the host's executor.
pub trait ToolHost: Send + Sync {
    /// The tools the model can call (`tools/list`).
    fn tools(&self) -> BoxFuture<'static, Result<Vec<ToolSpec>, String>>;

    /// Runs a call of one of [`ToolHost::tools`] (`tools/call`). An `Err`
    /// fails the request itself; a tool that ran and failed returns
    /// [`ToolOutput::is_error`] instead, which the model sees.
    fn call(&self, call: McpCall) -> BoxFuture<'static, Result<ToolOutput, String>>;

    /// What the model is told about the server, returned at `initialize`.
    fn instructions(&self) -> Option<String> {
        None
    }
}

/// An in-process MCP server for [`LaunchSpec::mcp_servers`].
///
/// [`LaunchSpec::mcp_servers`]: crate::LaunchSpec::mcp_servers
#[derive(Clone)]
pub struct SdkMcpServer {
    /// The server's name, which its tools' names start with
    /// ([`tool_name`]). Letters, digits, `_` and `-` keep the names
    /// predictable.
    pub name: String,
    pub host: Arc<dyn ToolHost>,
}

impl fmt::Debug for SdkMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SdkMcpServer")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// A tool as `tools/list` describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// The JSON Schema of the tool's arguments, an `object` schema.
    pub input_schema: Value,
}

/// A `tools/call` request.
#[derive(Debug, Clone, PartialEq)]
pub struct McpCall {
    /// The tool's name on its server, without the `mcp__` prefix.
    pub name: String,
    pub arguments: Value,
    /// The model's `tool_use` id, as permission requests and hooks name the
    /// call.
    pub tool_use_id: Option<String>,
}

/// What a tool returned to the model: text and images.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: Vec<Content>,
    pub is_error: bool,
}

/// The name claude gives tool `tool` of server `server`, as permission
/// requests, hooks and transcripts show it. claude replaces characters
/// other than letters, digits, `_` and `-` in the server name with `_`.
pub fn tool_name(server: &str, tool: &str) -> String {
    format!("{}{tool}", tool_prefix(server))
}

/// The start of the names of `server`'s tools.
pub(crate) fn tool_prefix(server: &str) -> String {
    let server: String = server
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("mcp__{server}__")
}

/// The `--mcp-config` value declaring `servers`.
pub(crate) fn config(servers: &[SdkMcpServer]) -> String {
    let servers: serde_json::Map<String, Value> = servers
        .iter()
        .map(|server| {
            (
                server.name.clone(),
                json!({"type": "sdk", "name": server.name}),
            )
        })
        .collect();
    json!({ "mcpServers": servers }).to_string()
}

/// How to answer one `mcp_message`.
pub(crate) enum Answer {
    /// The control response, ready now.
    Now(Value),
    /// The host must be asked first.
    Later(Job),
}

/// A request for the host, run off the agent's lock.
pub(crate) struct Job {
    host: Arc<dyn ToolHost>,
    id: Value,
    request: Request,
}

enum Request {
    List,
    Call(McpCall),
}

impl Job {
    /// Asks the host and blocks until it answers; returns the control
    /// response.
    pub(crate) fn run(self) -> Value {
        let result = match self.request {
            Request::List => futures::executor::block_on(self.host.tools()).map(|tools| {
                let tools: Vec<Value> = tools
                    .into_iter()
                    .map(|tool| {
                        json!({
                            "name": tool.name,
                            "description": tool.description,
                            "inputSchema": tool.input_schema,
                        })
                    })
                    .collect();
                json!({ "tools": tools })
            }),
            Request::Call(call) => {
                futures::executor::block_on(self.host.call(call)).map(|output| {
                    json!({
                        "content": output.content.iter().map(content_block).collect::<Vec<_>>(),
                        "isError": output.is_error,
                    })
                })
            }
        };
        match result {
            Ok(result) => reply(json!({"jsonrpc": "2.0", "id": self.id, "result": result})),
            Err(message) => error(&self.id, INTERNAL_ERROR, &message),
        }
    }

    /// The answer sent when the host never gave one.
    pub(crate) fn fallback(&self) -> Value {
        error(&self.id, INTERNAL_ERROR, "the tool host didn't answer")
    }
}

/// The answer to `message`, a JSON-RPC message for server `server`.
pub(crate) fn answer(servers: &[SdkMcpServer], server: &str, message: &Value) -> Answer {
    let Some(id) = message.get("id").filter(|id| !id.is_null()).cloned() else {
        // A notification, such as `notifications/initialized`, or a
        // response: nothing to send but the acknowledgement.
        return Answer::Now(reply(json!({"jsonrpc": "2.0", "result": {}})));
    };
    let Some(found) = servers.iter().find(|s| s.name == server) else {
        return Answer::Now(error(
            &id,
            METHOD_NOT_FOUND,
            &format!("no MCP server named {server}"),
        ));
    };
    let method = message["method"].as_str().unwrap_or_default();
    let params = &message["params"];
    let result = match method {
        "initialize" => {
            let mut result = json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": found.name, "version": "1.0.0"},
            });
            if let Some(instructions) = found.host.instructions() {
                result["instructions"] = json!(instructions);
            }
            result
        }
        "ping" => json!({}),
        "tools/list" | "tools/call" => {
            let request = if method == "tools/list" {
                Request::List
            } else {
                Request::Call(McpCall {
                    name: params["name"].as_str().unwrap_or_default().to_owned(),
                    arguments: params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                    tool_use_id: params["_meta"]["claudecode/toolUseId"]
                        .as_str()
                        .map(str::to_owned),
                })
            };
            return Answer::Later(Job {
                host: found.host.clone(),
                id,
                request,
            });
        }
        _ => {
            return Answer::Now(error(
                &id,
                METHOD_NOT_FOUND,
                &format!("{server} doesn't support {method}"),
            ));
        }
    };
    Answer::Now(reply(json!({"jsonrpc": "2.0", "id": id, "result": result})))
}

fn reply(response: Value) -> Value {
    json!({ "mcp_response": response })
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    reply(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    }))
}

/// An MCP content block.
fn content_block(content: &Content) -> Value {
    match content {
        Content::Text(text) => json!({"type": "text", "text": text}),
        Content::Image(image) => {
            json!({"type": "image", "data": image.data, "mimeType": image.media_type})
        }
    }
}

#[cfg(test)]
mod tests {
    use draftmux_agent::Image;
    use futures::FutureExt;

    use super::*;

    struct Host;

    impl ToolHost for Host {
        fn tools(&self) -> BoxFuture<'static, Result<Vec<ToolSpec>, String>> {
            async {
                Ok(vec![ToolSpec {
                    name: "frame".into(),
                    description: "A frame.".into(),
                    input_schema: json!({"type": "object", "properties": {"t": {"type": "number"}}}),
                }])
            }
            .boxed()
        }

        fn call(&self, call: McpCall) -> BoxFuture<'static, Result<ToolOutput, String>> {
            async move {
                if call.name != "frame" {
                    return Err(format!("no tool {}", call.name));
                }
                Ok(ToolOutput {
                    content: vec![
                        Content::Text(format!("t={} {:?}", call.arguments["t"], call.tool_use_id)),
                        Content::Image(Image {
                            media_type: "image/png".into(),
                            data: "iVBOR".into(),
                        }),
                    ],
                    is_error: false,
                })
            }
            .boxed()
        }

        fn instructions(&self) -> Option<String> {
            Some("Use frame to look.".into())
        }
    }

    fn servers() -> Vec<SdkMcpServer> {
        vec![SdkMcpServer {
            name: "scenecast".into(),
            host: Arc::new(Host),
        }]
    }

    fn now(answer: Answer) -> Value {
        match answer {
            Answer::Now(value) => value,
            Answer::Later(job) => job.run(),
        }
    }

    #[test]
    fn config_declares_sdk_servers() {
        assert_eq!(
            serde_json::from_str::<Value>(&config(&servers())).unwrap(),
            json!({"mcpServers": {"scenecast": {"type": "sdk", "name": "scenecast"}}})
        );
        assert_eq!(tool_name("scenecast", "frame"), "mcp__scenecast__frame");
        assert_eq!(tool_name("my server.v2", "x"), "mcp__my_server_v2__x");
    }

    // Shapes recorded from Claude Code 2.1.325.
    #[test]
    fn handshake_and_notifications() {
        let initialize = json!({"method": "initialize", "params": {"protocolVersion": "2025-11-25",
            "capabilities": {}, "clientInfo": {"name": "claude-code"}}, "jsonrpc": "2.0", "id": 0});
        assert_eq!(
            now(answer(&servers(), "scenecast", &initialize)),
            json!({"mcp_response": {"jsonrpc": "2.0", "id": 0, "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "scenecast", "version": "1.0.0"},
                "instructions": "Use frame to look.",
            }}})
        );
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert_eq!(
            now(answer(&servers(), "scenecast", &initialized)),
            json!({"mcp_response": {"jsonrpc": "2.0", "result": {}}})
        );
        let unknown = json!({"jsonrpc": "2.0", "method": "resources/list", "id": 4});
        assert_eq!(
            now(answer(&servers(), "scenecast", &unknown))["mcp_response"]["error"]["code"],
            METHOD_NOT_FOUND
        );
        let elsewhere = json!({"jsonrpc": "2.0", "method": "tools/list", "id": 5});
        let reply = now(answer(&servers(), "other", &elsewhere));
        assert_eq!(reply["mcp_response"]["id"], 5);
        assert_eq!(reply["mcp_response"]["error"]["code"], METHOD_NOT_FOUND);
    }

    #[test]
    fn tools_are_listed_and_called_by_the_host() {
        let list = json!({"method": "tools/list", "jsonrpc": "2.0", "id": 1});
        assert_eq!(
            now(answer(&servers(), "scenecast", &list)),
            json!({"mcp_response": {"jsonrpc": "2.0", "id": 1, "result": {"tools": [{
                "name": "frame",
                "description": "A frame.",
                "inputSchema": {"type": "object", "properties": {"t": {"type": "number"}}},
            }]}}})
        );
        let call = json!({"method": "tools/call", "params": {"name": "frame", "arguments": {"t": 0},
            "_meta": {"claudecode/toolUseId": "toolu_1", "progressToken": 2}}, "jsonrpc": "2.0", "id": 2});
        assert_eq!(
            now(answer(&servers(), "scenecast", &call)),
            json!({"mcp_response": {"jsonrpc": "2.0", "id": 2, "result": {
                "content": [
                    {"type": "text", "text": "t=0 Some(\"toolu_1\")"},
                    {"type": "image", "data": "iVBOR", "mimeType": "image/png"},
                ],
                "isError": false,
            }}})
        );
        let missing =
            json!({"method": "tools/call", "params": {"name": "nope"}, "jsonrpc": "2.0", "id": 3});
        let Answer::Later(job) = answer(&servers(), "scenecast", &missing) else {
            panic!("a call waits for the host");
        };
        assert_eq!(
            job.fallback()["mcp_response"]["error"]["code"],
            INTERNAL_ERROR
        );
        assert_eq!(
            job.run(),
            json!({"mcp_response": {"jsonrpc": "2.0", "id": 3,
                "error": {"code": INTERNAL_ERROR, "message": "no tool nope"}}})
        );
    }
}
