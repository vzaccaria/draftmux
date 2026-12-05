//! Envelopes of the stream-json control protocol and the few frame fields
//! the lifecycle reads. Conversation frames stay `serde_json::Value`, so
//! fields and frame types the CLI adds pass through.

use draftmux_agent::Content;
use serde_json::{Value, json};

use crate::launch::{Hook, HookEvent, OnFailure};

/// What a process reported at `initialize`. The response also holds
/// account details, which are dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Init {
    pub models: Vec<ModelInfo>,
    /// claude confirmed it registered the hooks sent with `initialize`
    /// (`hooks_applied`).
    pub hooks_applied: bool,
    /// claude honors a hook's `onFailure` (`hook_on_failure_supported`).
    pub hook_on_failure_supported: bool,
}

/// A model `set_model` accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// What `set_model` and `--model` take, such as `sonnet`.
    pub value: String,
    /// The model id it currently stands for.
    pub resolved_model: Option<String>,
    pub display_name: String,
    pub description: String,
    /// The efforts `--effort` and `set_effort` take for the model
    /// (`supportedEffortLevels`), lowest first; empty when it has none.
    pub effort_levels: Vec<String>,
}

impl Init {
    pub(crate) fn parse(response: &Value) -> Self {
        let text = |v: &Value, key| v[key].as_str().map(str::to_owned);
        let models = response["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| {
                let value = text(model, "value")?;
                Some(ModelInfo {
                    resolved_model: text(model, "resolvedModel"),
                    display_name: text(model, "displayName").unwrap_or_else(|| value.clone()),
                    description: text(model, "description").unwrap_or_default(),
                    effort_levels: model["supportedEffortLevels"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|level| level.as_str().map(str::to_owned))
                        .collect(),
                    value,
                })
            })
            .collect();
        Self {
            models,
            hooks_applied: response["hooks_applied"] == true,
            hook_on_failure_supported: response["hook_on_failure_supported"] == true,
        }
    }
}

pub(crate) fn line(value: Value) -> String {
    let mut line = value.to_string();
    line.push('\n');
    line
}

pub(crate) fn control_request(id: &str, request: Value) -> String {
    line(json!({"type": "control_request", "request_id": id, "request": request}))
}

pub(crate) fn control_success(id: &str, response: Value) -> String {
    line(json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": id, "response": response},
    }))
}

pub(crate) fn control_error(id: &str, error: &str) -> String {
    line(json!({
        "type": "control_response",
        "response": {"subtype": "error", "request_id": id, "error": error},
    }))
}

/// A user message: `content` after the `context` blocks. Text alone is
/// sent as a string.
pub(crate) fn user_message(context: &[String], content: &[Content]) -> String {
    let content = match content {
        [Content::Text(text)] if context.is_empty() => json!(text),
        content => {
            let blocks: Vec<Value> = context
                .iter()
                .map(|text| json!({"type": "text", "text": text}))
                .chain(content.iter().map(|part| match part {
                    Content::Text(text) => json!({"type": "text", "text": text}),
                    Content::Image(image) => json!({"type": "image", "source": {
                        "type": "base64",
                        "media_type": image.media_type,
                        "data": image.data,
                    }}),
                }))
                .collect();
            json!(blocks)
        }
    };
    line(json!({
        "type": "user",
        "session_id": "",
        "parent_tool_use_id": null,
        "message": {"role": "user", "content": content},
    }))
}

pub(crate) fn permission_allow(input: Value) -> Value {
    json!({"behavior": "allow", "updatedInput": input})
}

pub(crate) fn permission_deny(message: &str) -> Value {
    json!({"behavior": "deny", "message": message})
}

/// No decision: a tool call proceeds to the usual permission checks, and a
/// run stops.
pub(crate) fn hook_continue() -> Value {
    json!({})
}

/// Adds `context` for the model, after the tool call or ahead of it.
pub(crate) fn hook_context(event: HookEvent, context: &str) -> Value {
    json!({"hookSpecificOutput": {
        "hookEventName": event.name(),
        "additionalContext": context,
    }})
}

/// For `Stop`, makes the model continue the run with `reason` as a user
/// message; for `PostToolUse`, shows the model `reason`.
pub(crate) fn hook_block(reason: &str) -> Value {
    json!({"decision": "block", "reason": reason})
}

/// Blocks the call. An error response or a malformed decision would let it
/// run, so every refusal, including internal failures, is this.
pub(crate) fn hook_deny(reason: &str) -> Value {
    json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": reason,
    }})
}

/// The callback id of `LaunchSpec::hooks[index]`.
pub(crate) fn hook_id(index: usize) -> String {
    format!("draftmux_hook_{index}")
}

/// The `hooks` field of `initialize`: each event's matchers, in order.
pub(crate) fn hooks(hooks: &[Hook]) -> Value {
    let mut events = serde_json::Map::new();
    for (i, hook) in hooks.iter().enumerate() {
        let mut entry = json!({"hookCallbackIds": [hook_id(i)]});
        if let Some(matcher) = &hook.matcher {
            entry["matcher"] = json!(matcher);
        }
        if let Some(timeout) = hook.timeout {
            entry["timeout"] = json!(timeout);
        }
        if let Some(on_failure) = hook.on_failure {
            entry["onFailure"] = json!(match on_failure {
                OnFailure::Continue => "continue",
                OnFailure::Block => "block",
            });
        }
        let matchers = events.entry(hook.event.name()).or_insert_with(|| json!([]));
        matchers.as_array_mut().expect("an array").push(entry);
    }
    Value::Object(events)
}

/// Whether a run's `result` says it was interrupted (`aborted_streaming`,
/// `aborted_tools`).
pub(crate) fn result_aborted(result: &Value) -> bool {
    result["terminal_reason"]
        .as_str()
        .is_some_and(|reason| reason.starts_with("aborted"))
}

/// The error a `result` reports. A failed login gives `is_error` with
/// subtype `success`, so the subtype isn't consulted.
pub(crate) fn result_error(result: &Value) -> Option<String> {
    if result["is_error"] != true {
        return None;
    }
    let text = result["result"].as_str().filter(|text| !text.is_empty());
    let errors = result["errors"].as_array().map(|errors| {
        errors
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("; ")
    });
    Some(
        text.map(str::to_owned)
            .or(errors.filter(|errors| !errors.is_empty()))
            .unwrap_or_else(|| "the run failed".into()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_keeps_models_only() {
        let response = json!({
            "account": {"email": "someone@example.com"},
            "models": [
                {"value": "sonnet", "resolvedModel": "claude-sonnet-5-5",
                 "displayName": "Sonnet 5.5", "description": "Efficient",
                 "supportsEffort": true, "supportedEffortLevels": ["low", "high"]},
                {"value": "claude-x"},
                {"displayName": "no value"},
            ],
        });
        let init = Init::parse(&response);
        assert_eq!(
            init.models,
            [
                ModelInfo {
                    value: "sonnet".into(),
                    resolved_model: Some("claude-sonnet-5-5".into()),
                    display_name: "Sonnet 5.5".into(),
                    description: "Efficient".into(),
                    effort_levels: vec!["low".into(), "high".into()],
                },
                ModelInfo {
                    value: "claude-x".into(),
                    resolved_model: None,
                    display_name: "claude-x".into(),
                    description: String::new(),
                    effort_levels: vec![],
                },
            ]
        );
        assert!(!format!("{init:?}").contains("someone"));
    }

    #[test]
    fn hooks_are_registered_per_event_with_their_callback_ids() {
        let hook = |event, matcher: Option<&str>, on_failure| Hook {
            event,
            matcher: matcher.map(str::to_owned),
            timeout: Some(5),
            on_failure,
        };
        let registered = hooks(&[
            hook(HookEvent::PreToolUse, None, None),
            hook(
                HookEvent::PostToolUse,
                Some("Edit|Write"),
                Some(OnFailure::Continue),
            ),
            hook(HookEvent::Stop, None, Some(OnFailure::Block)),
            hook(HookEvent::PostToolUse, Some("Bash"), None),
        ]);
        assert_eq!(
            registered,
            json!({
                "PreToolUse": [{"hookCallbackIds": ["draftmux_hook_0"], "timeout": 5}],
                "PostToolUse": [
                    {"hookCallbackIds": ["draftmux_hook_1"], "matcher": "Edit|Write",
                     "timeout": 5, "onFailure": "continue"},
                    {"hookCallbackIds": ["draftmux_hook_3"], "matcher": "Bash", "timeout": 5},
                ],
                "Stop": [{"hookCallbackIds": ["draftmux_hook_2"], "timeout": 5,
                          "onFailure": "block"}],
            })
        );
        // Draftmux's own hook, as sent before hooks took events.
        let draft = hooks(&[Hook {
            event: HookEvent::PreToolUse,
            matcher: None,
            timeout: Some(30),
            on_failure: None,
        }]);
        assert_eq!(
            draft.to_string(),
            r#"{"PreToolUse":[{"hookCallbackIds":["draftmux_hook_0"],"timeout":30}]}"#
        );
    }

    #[test]
    fn hook_answers() {
        assert_eq!(
            hook_context(HookEvent::PostToolUse, "Scene error at t=1"),
            json!({"hookSpecificOutput": {"hookEventName": "PostToolUse",
                "additionalContext": "Scene error at t=1"}})
        );
        assert_eq!(
            hook_block("Fix it"),
            json!({"decision": "block", "reason": "Fix it"})
        );
    }

    #[test]
    fn user_messages_carry_text_and_images_in_order() {
        let line = |context: &[String], content: &[Content]| -> Value {
            serde_json::from_str(&user_message(context, content)).unwrap()
        };
        let text = Content::text("hi");
        assert_eq!(line(&[], &text)["message"]["content"], json!("hi"));
        assert_eq!(
            line(&["<ctx>".into()], &text)["message"]["content"],
            json!([{"type": "text", "text": "<ctx>"}, {"type": "text", "text": "hi"}])
        );
        let image = Content::Image(draftmux_agent::Image {
            media_type: "image/png".into(),
            data: "iVBOR".into(),
        });
        let content = [
            Content::Text("look".into()),
            image,
            Content::Text("and".into()),
        ];
        assert_eq!(
            line(&[], &content)["message"]["content"],
            json!([
                {"type": "text", "text": "look"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                    "data": "iVBOR"}},
                {"type": "text", "text": "and"},
            ])
        );
    }

    #[test]
    fn results() {
        // Recorded from 2.1.293: a missing login, an interrupt, a success.
        let auth = json!({"type": "result", "subtype": "success", "is_error": true,
            "result": "Not logged in · Please run /login", "terminal_reason": "api_error"});
        let aborted = json!({"type": "result", "subtype": "error_during_execution",
            "is_error": true, "terminal_reason": "aborted_streaming",
            "errors": ["[ede_diagnostic] result_type=user"]});
        let missing = json!({"type": "result", "subtype": "error_during_execution",
            "is_error": true, "num_turns": 0,
            "errors": ["No conversation found with session ID: x"]});
        let done = json!({"type": "result", "subtype": "success", "is_error": false,
            "result": "OK", "terminal_reason": "completed"});
        assert_eq!(
            result_error(&auth).as_deref(),
            Some("Not logged in · Please run /login")
        );
        assert!(!result_aborted(&auth));
        assert!(result_aborted(&aborted));
        assert_eq!(
            result_error(&missing).as_deref(),
            Some("No conversation found with session ID: x")
        );
        assert_eq!(result_error(&done), None);
        assert!(!result_aborted(&done));
    }
}
