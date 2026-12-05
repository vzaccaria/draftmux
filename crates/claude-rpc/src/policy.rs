//! Which tool calls a draft's agent may make: reading is open, writing is
//! limited to the draft file.
//!
//! The agent gets Read, Glob, Grep, Bash, Edit and Write. Edit and Write are
//! confined to the draft; Bash isn't, so this keeps the agent on the draft
//! rather than sandboxing it. Bash may not run in the background, since a
//! process outliving the call escapes the agent's process group. The tools
//! of the in-process MCP servers the agent was launched with are the
//! host's own, and open.

use std::io;
use std::path::Path;

use draftmux_agent::draft::DraftFile;
use serde_json::Value;

/// What a tool call may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    /// A call that doesn't write.
    Allow,
    /// An Edit or Write of the draft file.
    DraftWrite,
    /// Refused, with the reason the model is shown.
    Deny(String),
}

/// The draft file of one agent, as located when the agent was made.
#[derive(Debug)]
pub(crate) struct DraftPolicy {
    draft: DraftFile,
    /// The name prefixes of the SDK MCP servers' tools, `mcp__<server>__`.
    mcp_tools: Vec<String>,
}

impl DraftPolicy {
    /// The policy of the draft at `draft`, whose agent serves the SDK MCP
    /// servers named `mcp_servers`.
    pub(crate) fn new(draft: &Path, mcp_servers: &[&str]) -> io::Result<Self> {
        Ok(Self {
            draft: DraftFile::new(draft)?,
            mcp_tools: mcp_servers
                .iter()
                .map(|server| crate::mcp::tool_prefix(server))
                .collect(),
        })
    }

    pub(crate) fn draft(&self) -> &Path {
        self.draft.path()
    }

    /// Decides a call of `tool` with `input` (its `tool_input`).
    pub(crate) fn decide(&self, tool: &str, input: &Value) -> Decision {
        match tool {
            "Read" | "Glob" | "Grep" => Decision::Allow,
            "Bash" if input["run_in_background"] == true => Decision::Deny(
                "Draftmux: Bash can't run commands in the background in this draft; \
                 run them in the foreground."
                    .into(),
            ),
            "Bash" => Decision::Allow,
            "Edit" | "Write" => match input["file_path"].as_str() {
                Some(path) if self.is_draft(path) => Decision::DraftWrite,
                Some(path) => Decision::Deny(format!(
                    "Draftmux: {tool} is limited to the draft file {}; \"{path}\" is outside it. \
                     Give the draft's absolute path, and use Read, Glob, Grep or Bash to \
                     inspect other files.",
                    self.draft().display()
                )),
                None => Decision::Deny(format!(
                    "Draftmux: {tool} needs the absolute path of the draft file {}.",
                    self.draft().display()
                )),
            },
            tool if self.mcp_tools.iter().any(|prefix| {
                tool.strip_prefix(prefix.as_str())
                    .is_some_and(|t| !t.is_empty())
            }) =>
            {
                Decision::Allow
            }
            _ => Decision::Deny(format!(
                "Draftmux: {tool} isn't available in this draft. Use Read, Glob, Grep or \
                 Bash, and Edit or Write on the draft file."
            )),
        }
    }

    /// Whether `path`, as a tool was given it, names the draft file
    /// ([`DraftFile::is_draft`]).
    pub(crate) fn is_draft(&self, path: &str) -> bool {
        self.draft.is_draft(path)
    }
}

/// What the draft holds after the Edit or Write `input` applied to
/// `before`, or `None` when that can't be told.
pub(crate) fn expected(tool: &str, input: &Value, before: Option<&str>) -> Option<String> {
    match tool {
        "Write" => input["content"].as_str().map(str::to_owned),
        "Edit" => {
            let before = before?;
            let old = input["old_string"].as_str().filter(|old| !old.is_empty())?;
            let new = input["new_string"].as_str()?;
            if !before.contains(old) {
                return None;
            }
            // Claude Code's Edit deletes a removed line's newline with it.
            let line = format!("{old}\n");
            let old = if new.is_empty() && !old.ends_with('\n') && before.contains(&line) {
                line.as_str()
            } else {
                old
            };
            Some(if input["replace_all"] == true {
                before.replace(old, new)
            } else {
                before.replacen(old, new, 1)
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct Fixture {
        _tmp: tempfile::TempDir,
        /// The temporary directory as given, which on macOS is under a
        /// symlinked `/var`.
        root: PathBuf,
        policy: DraftPolicy,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let dir = root.join("drafts/one");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("draft.md"), "Hi\n").unwrap();
        fs::write(dir.join("meta.json"), "{}").unwrap();
        let policy = DraftPolicy::new(&dir.join("draft.md"), &[]).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            policy,
        }
    }

    #[cfg(unix)]
    fn write(path: &Path) -> Value {
        json!({"file_path": path.to_str().unwrap(), "content": "x"})
    }

    #[test]
    fn reading_and_foreground_bash_are_open_and_other_tools_are_refused() {
        let f = fixture();
        for tool in ["Read", "Glob", "Grep"] {
            assert_eq!(
                f.policy.decide(tool, &json!({"file_path": "/etc/hosts"})),
                Decision::Allow
            );
        }
        assert_eq!(
            f.policy.decide("Bash", &json!({"command": "ls"})),
            Decision::Allow
        );
        let background = json!({"command": "sleep 9", "run_in_background": true});
        let Decision::Deny(reason) = f.policy.decide("Bash", &background) else {
            panic!("background Bash allowed");
        };
        assert!(reason.contains("background"), "{reason}");
        for tool in ["MultiEdit", "NotebookEdit", "Task", "mcp__x__y"] {
            let Decision::Deny(reason) = f.policy.decide(tool, &json!({})) else {
                panic!("{tool} allowed");
            };
            assert!(reason.contains(tool), "{reason}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn writes_reach_the_draft_by_any_alias() {
        let f = fixture();
        let draft = f.root.join("drafts/one/draft.md");
        let link = f.root.join("link");
        symlink(f.root.join("drafts/one"), &link).unwrap();
        let aliases = [
            draft.clone(),
            draft.canonicalize().unwrap(),
            f.root.join("drafts/one/../one/./draft.md"),
            link.join("draft.md"),
        ];
        for path in &aliases {
            for tool in ["Edit", "Write"] {
                assert_eq!(
                    f.policy.decide(tool, &write(path)),
                    Decision::DraftWrite,
                    "{tool} {}",
                    path.display()
                );
            }
        }
        // The file system decides whether case matters.
        let upper = f.root.join("drafts/one/DRAFT.md");
        let insensitive = upper.exists();
        assert_eq!(f.policy.is_draft(upper.to_str().unwrap()), insensitive);
        // A draft that was deleted can be written again.
        fs::remove_file(&draft).unwrap();
        assert_eq!(
            f.policy.decide("Write", &write(&draft)),
            Decision::DraftWrite
        );
    }

    #[test]
    fn writes_elsewhere_are_refused() {
        let f = fixture();
        let dir = f.root.join("drafts/one");
        let outside = [
            json!({"file_path": dir.join("meta.json").to_str().unwrap()}),
            json!({"file_path": dir.join("draft.md.bak").to_str().unwrap()}),
            json!({"file_path": f.root.join("missing/draft.md").to_str().unwrap()}),
            // Relative paths depend on claude's working directory.
            json!({"file_path": "draft.md"}),
            json!({"file_path": "drafts/one/draft.md"}),
            json!({"file_path": "~/draft.md"}),
            json!({"file_path": 3}),
            json!({}),
        ];
        for input in &outside {
            for tool in ["Edit", "Write"] {
                let Decision::Deny(reason) = f.policy.decide(tool, input) else {
                    panic!("{tool} {input} allowed");
                };
                assert!(reason.contains("draft file"), "{reason}");
            }
        }
    }

    #[test]
    fn the_tools_of_its_own_mcp_servers_are_open() {
        let f = fixture();
        let draft = f.root.join("drafts/one/draft.md");
        let policy = DraftPolicy::new(&draft, &["scenecast"]).unwrap();
        assert_eq!(
            policy.decide("mcp__scenecast__frame", &json!({"t": 0})),
            Decision::Allow
        );
        for tool in [
            "mcp__scenecast__",
            "mcp__other__frame",
            "mcp__scenecastx__frame",
        ] {
            assert!(
                matches!(policy.decide(tool, &json!({})), Decision::Deny(_)),
                "{tool} allowed"
            );
        }
        // Without servers, none are.
        assert!(matches!(
            f.policy.decide("mcp__scenecast__frame", &json!({})),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn expected_text_of_writes_and_edits() {
        let edit = |old: &str, new: &str, all: bool| json!({"file_path": "/d", "old_string": old, "new_string": new, "replace_all": all});
        assert_eq!(
            expected("Write", &json!({"content": "new"}), None).as_deref(),
            Some("new")
        );
        assert_eq!(
            expected("Edit", &edit("a", "b", false), Some("a a")).as_deref(),
            Some("b a")
        );
        assert_eq!(
            expected("Edit", &edit("a", "b", true), Some("a a")).as_deref(),
            Some("b b")
        );
        assert_eq!(
            expected("Edit", &edit("Hello", "", false), Some("Hello\nWorld\n")).as_deref(),
            Some("World\n")
        );
        assert_eq!(
            expected("Edit", &edit("a", "", true), Some("a\nba\na")).as_deref(),
            Some("ba")
        );
        assert_eq!(
            expected("Edit", &edit("end", "", false), Some("the end")).as_deref(),
            Some("the ")
        );
        assert_eq!(expected("Edit", &edit("z", "b", false), Some("a")), None);
        assert_eq!(expected("Edit", &edit("", "b", false), Some("a")), None);
        assert_eq!(expected("Edit", &edit("a", "b", false), None), None);
        assert_eq!(expected("Read", &json!({}), Some("a")), None);
    }
}
