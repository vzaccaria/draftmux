//! Google Antigravity's CLI, `agy`, as an ACP agent: `agy acp` serves the
//! protocol on stdio. What is particular to it lives here: its tool names,
//! its configuration option ids, its `/compact` command and the commands
//! that check its version and delete a conversation.
//!
//! Draftmux never reads agy's credentials or conversation storage; agy's
//! own agent loop runs every turn.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use draftmux_agent::ToolKind;
use draftmux_agent::generation;

use crate::agent::Setting;
use crate::contract::Flavor;
use crate::oneshot::{Oneshot, OneshotSpec};
use crate::protocol::ToolCall;

/// The program's name on the PATH.
pub const PROGRAM: &str = "agy";

/// The product's name for the user.
pub const PRODUCT: &str = "Antigravity";

/// The oldest agy whose ACP server Draftmux was checked against.
const MIN_VERSION: [u32; 3] = [1, 5, 0];

pub const FLAVOR: Flavor = Flavor {
    product: PRODUCT,
    provider: "antigravity",
    model_option: "model",
    thinking_option: "thought_level",
    ask_mode: Some(("mode", "default")),
    compact_command: "/compact",
    tool_kind,
    unasked_hint: "Remove the rules under permissions.allow (and any toolPermission setting \
                   that approves file edits) in ~/.gemini/antigravity-cli/settings.json, so that \
                   agy asks before editing files, then restart Draftmux.",
};

/// Arguments that start agy's ACP server.
pub fn acp_args() -> [&'static str; 1] {
    ["acp"]
}

/// Adds the arguments that delete conversation `id` without asking.
pub fn clean_args(command: &mut Command, id: &str) {
    command.args(["conversations", "clean", "--yes", id]);
}

/// Adds the argument that prints agy's version.
pub fn version_args(command: &mut Command) {
    command.arg("--version");
}

/// A one-off request in a new agy session of its own, such as a selection
/// action: agy's ACP server in `cwd`, on agy's own setup with `model` and
/// `thought_level` when set, in the mode that asks before edits and
/// commands, so every tool call is rejected. Its session is deleted
/// afterwards. It knows nothing of the draft's conversation beyond what the
/// prompt says.
pub struct Request {
    /// The `agy` executable.
    pub program: PathBuf,
    /// The exact environment agy runs with.
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub thought_level: Option<String>,
}

impl generation::Oneshot for Request {
    fn start(self: Box<Self>, _temp_parent: &Path) -> Result<Box<dyn generation::Started>, String> {
        let Request {
            program,
            env,
            cwd,
            model,
            thought_level,
        } = *self;
        let mut command = env_command(&program, &env);
        command.args(acp_args());
        let mut settings = Vec::new();
        if let Some((id, value)) = FLAVOR.ask_mode {
            settings.push(Setting {
                id: id.into(),
                value: value.into(),
                required: true,
            });
        }
        for (id, value) in [
            (FLAVOR.model_option, model),
            (FLAVOR.thinking_option, thought_level),
        ] {
            if let Some(value) = value {
                settings.push(Setting {
                    id: id.into(),
                    value,
                    required: false,
                });
            }
        }
        let oneshot = Oneshot::start(OneshotSpec {
            product: PRODUCT.into(),
            command,
            cwd,
            settings,
            cleanup: Some(Box::new(move |id| {
                let mut command = env_command(&program, &env);
                clean_args(&mut command, id);
                command
            })),
        })?;
        Ok(Box::new(oneshot))
    }
}

/// A command for `program` with exactly `env`.
fn env_command(program: &Path, env: &[(OsString, OsString)]) -> Command {
    let mut command = Command::new(program);
    command.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
    command
}

/// The version agy printed for `--version` when it is supported, else a
/// message for the user.
pub fn check_version(output: &str) -> Result<String, String> {
    let output = output.trim();
    let version = output
        .split_whitespace()
        .find(|word| word.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or_default();
    let parts: Option<Vec<u32>> = version.split('.').map(|n| n.parse().ok()).collect();
    match parts {
        Some(parts) if parts.len() == 3 && parts[..] >= MIN_VERSION[..] => Ok(version.into()),
        _ => Err(format!(
            "Draftmux needs Antigravity's agy {} or later; agy --version reports {}. Update \
             agy, then restart Draftmux.",
            MIN_VERSION.map(|n| n.to_string()).join("."),
            if output.is_empty() {
                "nothing".to_owned()
            } else {
                format!("\"{output}\"")
            }
        )),
    }
}

/// The chat row of one of agy's tool calls, by its tool name or else its
/// ACP kind.
fn tool_kind(call: &ToolCall) -> ToolKind {
    let input = &call.raw_input;
    let field = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| input[key].as_str())
            .map(str::to_owned)
    };
    let path = || {
        field(&[
            "Path",
            "AbsolutePath",
            "TargetFile",
            "File",
            "path",
            "file_path",
        ])
        .or_else(|| call.locations.first().cloned())
        .unwrap_or_else(|| call.title.clone())
    };
    match (call.name.as_deref(), call.kind.as_str()) {
        (Some("write_file" | "write_to_file"), _) => ToolKind::Write {
            path: path(),
            content: field(&["Content", "CodeContent", "content"]).unwrap_or_default(),
        },
        (Some("edit_file" | "replace_file_content" | "multi_replace_file_content"), _)
        | (_, "edit") => ToolKind::Edit { path: path() },
        (Some("run_command"), _) | (_, "execute") => ToolKind::Bash {
            command: field(&["CommandLine", "command", "Command"])
                .unwrap_or_else(|| call.title.clone()),
        },
        (Some("list_dir"), _) => ToolKind::Ls { path: path() },
        (Some("find_by_name"), _) => ToolKind::Find {
            pattern: field(&["Pattern", "pattern"]).unwrap_or_else(|| call.title.clone()),
        },
        (Some("grep_search"), _) | (_, "search") => ToolKind::Grep {
            pattern: field(&["Query", "Pattern", "pattern", "query"])
                .unwrap_or_else(|| call.title.clone()),
        },
        (_, "read") => ToolKind::Read { path: path() },
        (name, _) => ToolKind::Other {
            name: name.map_or_else(|| call.title.clone(), str::to_owned),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_from_one_five_are_supported() {
        assert_eq!(check_version("1.5.21\n").as_deref(), Ok("1.5.21"));
        assert_eq!(check_version("agy 2.0.0").as_deref(), Ok("2.0.0"));
        assert!(
            check_version("1.4.9")
                .unwrap_err()
                .contains("1.5.0 or later")
        );
        assert!(check_version("").unwrap_err().contains("nothing"));
    }

    #[test]
    fn tool_calls_map_to_chat_rows() {
        let call = |value| ToolCall::new(&value).unwrap();
        assert_eq!(
            tool_kind(&call(
                json!({"toolCallId": "1", "name": "write_file", "kind": "edit",
                "rawInput": {"Path": "/d.md", "Content": "x"}})
            )),
            ToolKind::Write {
                path: "/d.md".into(),
                content: "x".into()
            }
        );
        assert_eq!(
            tool_kind(&call(
                json!({"toolCallId": "1", "name": "edit_file", "kind": "edit",
                "locations": [{"path": "/d.md"}]})
            )),
            ToolKind::Edit {
                path: "/d.md".into()
            }
        );
        assert_eq!(
            tool_kind(&call(
                json!({"toolCallId": "1", "name": "run_command", "kind": "execute",
                "rawInput": {"CommandLine": "ls"}})
            )),
            ToolKind::Bash {
                command: "ls".into()
            }
        );
        assert_eq!(
            tool_kind(&call(
                json!({"toolCallId": "1", "title": "Thinking", "kind": "think"})
            )),
            ToolKind::Other {
                name: "Thinking".into()
            }
        );
    }
}
