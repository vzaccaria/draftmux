//! Which tool calls a draft's agent may make, decided on the agent's
//! permission requests: reading and shell commands are open, file changes
//! are limited to the draft file, and everything else is refused.
//!
//! Shell commands aren't confined to the draft, as for the other
//! backends, so this keeps the agent on the draft rather than sandboxing
//! it. Commands an agent runs on after the call stay in its process group,
//! which ends with the agent.

use std::io;
use std::path::Path;

use draftmux_agent::draft::DraftFile;

use crate::protocol::ToolCall;

/// What a tool call may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Allow,
    /// A change to the draft file alone.
    DraftWrite,
    /// Refused, with the reason the model is shown.
    Deny(String),
}

/// The draft file of one agent, as located when the agent was made.
#[derive(Debug)]
pub(crate) struct DraftPolicy {
    draft: DraftFile,
}

impl DraftPolicy {
    pub(crate) fn new(draft: &Path) -> io::Result<Self> {
        Ok(Self {
            draft: DraftFile::new(draft)?,
        })
    }

    pub(crate) fn draft(&self) -> &Path {
        self.draft.path()
    }

    /// Decides `call` by its kind and the paths it names.
    pub(crate) fn decide(&self, call: &ToolCall) -> Decision {
        match call.kind.as_str() {
            "read" | "search" | "fetch" | "think" | "execute" => Decision::Allow,
            "edit" => {
                let paths = call.paths();
                if paths.is_empty() {
                    return Decision::Deny(format!(
                        "Draftmux: file changes need the absolute path of the draft file {}.",
                        self.draft().display()
                    ));
                }
                match paths.iter().find(|path| !self.is_draft(path)) {
                    None => Decision::DraftWrite,
                    Some(path) => Decision::Deny(format!(
                        "Draftmux: file changes are limited to the draft file {}; \"{path}\" is \
                         outside it. Give the draft's absolute path, and read or search other \
                         files instead of changing them.",
                        self.draft().display()
                    )),
                }
            }
            "delete" | "move" => Decision::Deny(format!(
                "Draftmux: files can't be deleted or moved in this draft; only the draft file {} \
                 can be changed.",
                self.draft().display()
            )),
            _ => Decision::Deny(format!(
                "Draftmux: {} isn't available in this draft. Read and search files, run shell \
                 commands, and change the draft file {}.",
                call.name.as_deref().unwrap_or(&call.title),
                self.draft().display()
            )),
        }
    }

    /// Whether `path`, as a tool was given it, names the draft file
    /// ([`DraftFile::is_draft`]).
    pub(crate) fn is_draft(&self, path: &str) -> bool {
        self.draft.is_draft(path)
    }
}

/// What the draft holds after `call`, an edit of it, applied to `before`,
/// or `None` when that can't be told. A diff without old text holds the
/// whole new file; one with old text is the whole file when that is what
/// the draft held, else a snippet replaced once, or everywhere when the
/// call's input asks for that.
pub(crate) fn expected(call: &ToolCall, before: Option<&str>) -> Option<String> {
    let mut text = before.map(str::to_owned);
    let mut changed = false;
    for diff in call.diffs() {
        let next = match diff.old {
            None => diff.new.to_owned(),
            Some(old) if text.as_deref() == Some(old) => diff.new.to_owned(),
            Some("") => return None,
            Some(old) => {
                let current = text.as_deref()?;
                if !current.contains(old) {
                    return None;
                }
                if replaces_all(&call.raw_input) {
                    current.replace(old, diff.new)
                } else {
                    current.replacen(old, diff.new, 1)
                }
            }
        };
        text = Some(next);
        changed = true;
    }
    text.filter(|_| changed)
}

/// Whether an edit's input asks to replace every occurrence.
fn replaces_all(input: &serde_json::Value) -> bool {
    [
        "replace_all",
        "replaceAll",
        "ReplaceAll",
        "AllowMultiple",
        "allow_multiple",
    ]
    .iter()
    .any(|key| input[key] == true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        policy: DraftPolicy,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let dir = root.join("drafts/one");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("draft.md"), "Hi\n").unwrap();
        let policy = DraftPolicy::new(&dir.join("draft.md")).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            policy,
        }
    }

    fn call(kind: &str, paths: &[&Path]) -> ToolCall {
        let locations: Vec<_> = paths
            .iter()
            .map(|path| json!({"path": path.to_str().unwrap()}))
            .collect();
        ToolCall::new(&json!({
            "toolCallId": "c", "kind": kind, "name": "tool", "locations": locations
        }))
        .unwrap()
    }

    #[test]
    fn reading_and_commands_are_open_and_other_tools_are_refused() {
        let f = fixture();
        let hosts = Path::new("/etc/hosts");
        for kind in ["read", "search", "fetch", "think", "execute"] {
            assert_eq!(
                f.policy.decide(&call(kind, &[hosts])),
                Decision::Allow,
                "{kind}"
            );
        }
        let draft = f.root.join("drafts/one/draft.md");
        for kind in ["delete", "move", "other", "switch_mode", "browser"] {
            assert!(
                matches!(f.policy.decide(&call(kind, &[&draft])), Decision::Deny(_)),
                "{kind} allowed"
            );
        }
    }

    #[test]
    fn edits_reach_only_the_draft() {
        let f = fixture();
        let dir = f.root.join("drafts/one");
        let draft = dir.join("draft.md");
        assert_eq!(
            f.policy.decide(&call("edit", &[&draft])),
            Decision::DraftWrite
        );
        let canonical = draft.canonicalize().unwrap();
        assert_eq!(
            f.policy.decide(&call("edit", &[&draft, &canonical])),
            Decision::DraftWrite
        );
        let dotted = f.root.join("drafts/one/../one/./draft.md");
        assert_eq!(
            f.policy.decide(&call("edit", &[&dotted])),
            Decision::DraftWrite
        );
        for outside in [
            dir.join("meta.json"),
            dir.join("draft.md.bak"),
            f.root.join("missing/draft.md"),
            PathBuf::from("draft.md"),
        ] {
            assert!(
                matches!(
                    f.policy.decide(&call("edit", &[&draft, &outside])),
                    Decision::Deny(reason) if reason.contains("draft file")
                ),
                "{}",
                outside.display()
            );
        }
        // An edit that names no path, and one whose diff names another file.
        assert!(matches!(
            f.policy.decide(&call("edit", &[])),
            Decision::Deny(_)
        ));
        let mut diffed = call("edit", &[&draft]);
        diffed
            .update(&json!({"content": [{"type": "diff", "path": "/etc/hosts", "newText": "x"}]}));
        assert!(matches!(f.policy.decide(&diffed), Decision::Deny(_)));
        // A deleted draft can be written again.
        fs::remove_file(&draft).unwrap();
        assert_eq!(
            f.policy.decide(&call("edit", &[&draft])),
            Decision::DraftWrite
        );
    }

    fn diff(old: Option<&str>, new: &str, input: serde_json::Value) -> ToolCall {
        let mut item = json!({"type": "diff", "path": "/d", "newText": new});
        if let Some(old) = old {
            item["oldText"] = json!(old);
        }
        ToolCall::new(&json!({"toolCallId": "c", "content": [item], "rawInput": input})).unwrap()
    }

    #[test]
    fn expected_text_of_writes_and_edits() {
        let none = json!({});
        assert_eq!(
            expected(&diff(None, "new", none.clone()), Some("old")).as_deref(),
            Some("new")
        );
        assert_eq!(
            expected(&diff(None, "new", none.clone()), None).as_deref(),
            Some("new")
        );
        // The whole file, as a finished edit reports it.
        assert_eq!(
            expected(&diff(Some("a a"), "b a", none.clone()), Some("a a")).as_deref(),
            Some("b a")
        );
        // A snippet, as a permission request reports it.
        assert_eq!(
            expected(&diff(Some("a"), "b", none.clone()), Some("a a")).as_deref(),
            Some("b a")
        );
        assert_eq!(
            expected(
                &diff(Some("a"), "b", json!({"AllowMultiple": true})),
                Some("a a")
            )
            .as_deref(),
            Some("b b")
        );
        assert_eq!(
            expected(&diff(Some("z"), "b", none.clone()), Some("a")),
            None
        );
        assert_eq!(
            expected(&diff(Some(""), "b", none.clone()), Some("a")),
            None
        );
        assert_eq!(expected(&diff(Some("a"), "b", none.clone()), None), None);
        let no_diff = ToolCall::new(&json!({"toolCallId": "c"})).unwrap();
        assert_eq!(expected(&no_diff, Some("a")), None);
    }
}
