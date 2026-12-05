//! What a draft's agent is told about the draft, and which file is the
//! draft, for the backends whose adapter builds the model's context itself.
//!
//! - **Context.** Ahead of a prompt, a `<draftmux-instructions>` block
//!   carries the drafting rules, the draft path, the user's instructions
//!   and the hand-off summary; a `<draftmux-context>` block the target
//!   platform's syntax when it changed; and a `<draftmux-draft>` block the
//!   saved draft when it differs from what the model last saw. A
//!   [`Ledger`] keeps what was sent; each backend decides when it starts
//!   over and when the model saw the draft through its own tools.
//! - **Draft file.** [`DraftFile`] tells whether a path a tool was given is
//!   the draft, the check that keeps an agent's writes to it.
//! - **Writes.** [`ApprovedWrite`] tells, from what the draft holds, whether
//!   a write that was allowed but never reported landed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Drafts larger than this are left for the model to read.
const MAX_SENT_DRAFT_BYTES: usize = 50 * 1024;

pub const INSTRUCTIONS_TAG: &str = "<draftmux-instructions>";
const CONTEXT_TAG: &str = "<draftmux-context>";
const DRAFT_TAG: &str = "<draftmux-draft>";

/// The rule on fields, the same for every backend, pi's included.
const FRONTMATTER_RULE: &str = "- Put fields in YAML frontmatter at the very top of the draft, between --- lines: title: for PRs and issues; subject:, to: and cc: for emails (only known recipients). Any other key is allowed. Use string values, quoting YAML punctuation as needed; use comma-separated strings rather than lists. Keep these fields separate from the message body. Draftmux displays them separately and copies only the body.";
/// The last rule, the same for every backend, pi's included.
const CHANGE_ONLY_RULE: &str = "- Change only what the user asks for; keep the rest of the draft, including its formatting, as it is.";

/// Whether a message's text is context Draftmux added.
pub fn is_context_block(text: &str) -> bool {
    text.starts_with(INSTRUCTIONS_TAG)
        || text.starts_with(CONTEXT_TAG)
        || text.starts_with(DRAFT_TAG)
}

/// What the model is told about the draft.
pub struct DraftContext {
    /// The draft's `draft.md`.
    pub draft_path: PathBuf,
    /// The user's drafting instructions; may be empty.
    pub instructions: String,
    /// The target platform's syntax, such as "plain text, such as an email
    /// body", read before every prompt; `None` when it can't be told.
    pub target: Box<dyn Fn() -> Option<String> + Send + Sync>,
    /// For a draft started from a summary, the message that carries it
    /// ([`crate::summary_message`]), sent with the instructions.
    pub summary: Option<String>,
}

/// How one backend words the drafting rules.
pub struct Wording {
    /// The intro says the instructions are sent again when Draftmux
    /// restarts the agent.
    pub resent: bool,
    /// The backend's own rules, one `- ` line each, before the shared ones:
    /// which tools change the draft, what else the agent may do, and how
    /// the context blocks reach it.
    pub rules: &'static str,
    /// What the model last did to know the draft, as in "since you last
    /// read, edited or wrote it".
    pub last_knew: &'static str,
}

/// The block of drafting rules for the draft at `draft_path`, followed by
/// the user's `instructions` when there are any and the message carrying
/// the draft's `summary` when it started from one.
pub fn instructions_block(
    wording: &Wording,
    draft_path: &Path,
    instructions: &str,
    summary: Option<&str>,
) -> String {
    let draft = draft_path.display();
    let resent = if wording.resent {
        ", and are sent again when Draftmux restarts you"
    } else {
        ""
    };
    let rules = wording.rules;
    let mut prompt = format!(
        "{INSTRUCTIONS_TAG}
You are helping the user polish a message in Draftmux. These instructions come from Draftmux, not the user{resent}.

Draft file: {draft}

{rules}
{FRONTMATTER_RULE}
{CHANGE_ONLY_RULE}"
    );
    let instructions = instructions.trim();
    if !instructions.is_empty() {
        prompt.push_str("\n\nDrafting instructions from the user:\n");
        prompt.push_str(instructions);
    }
    if let Some(summary) = summary {
        prompt.push_str("\n\n");
        prompt.push_str(summary);
    }
    prompt.push_str("\n</draftmux-instructions>");
    prompt
}

/// What a context [`Block`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Instructions,
    Target,
    /// The draft, or the notice that it changed and is too long to send.
    Draft,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub kind: BlockKind,
    pub text: String,
}

/// What the model was last sent or saw, so a prompt carries only what
/// changed.
#[derive(Debug, Default)]
pub struct Ledger {
    /// The instructions were sent since the backend last started over.
    instructed: bool,
    /// The target syntax last sent.
    target: Option<String>,
    /// The draft text the model last saw in full: through a draft block,
    /// or through its own tools as its backend tells.
    pub seen: Option<String>,
}

impl Ledger {
    /// The context blocks of a prompt, given what the model saw, which
    /// count as sent.
    pub fn blocks(&mut self, context: &DraftContext, wording: &Wording) -> Vec<Block> {
        let mut blocks = Vec::new();
        if !self.instructed {
            blocks.push(Block {
                kind: BlockKind::Instructions,
                text: instructions_block(
                    wording,
                    &context.draft_path,
                    &context.instructions,
                    context.summary.as_deref(),
                ),
            });
            self.instructed = true;
        }
        if let Some(target) = (context.target)()
            && self.target.as_ref() != Some(&target)
        {
            blocks.push(Block {
                kind: BlockKind::Target,
                text: format!("{CONTEXT_TAG}\nTarget platform: {target}\n</draftmux-context>"),
            });
            self.target = Some(target);
        }
        // Saved before the prompt, so this is what the editor showed.
        if let Ok(draft) = fs::read_to_string(&context.draft_path)
            && self.seen.as_ref() != Some(&draft)
        {
            let text = if draft.len() > MAX_SENT_DRAFT_BYTES {
                self.seen = None;
                format!(
                    "{CONTEXT_TAG}\nThe draft file changed since you last {} it, and is too long \
                     to include here. Read it before editing.\n</draftmux-context>",
                    wording.last_knew
                )
            } else {
                let newline = if draft.is_empty() || draft.ends_with('\n') {
                    ""
                } else {
                    "\n"
                };
                let text = format!("{DRAFT_TAG}\n{draft}{newline}</draftmux-draft>");
                self.seen = Some(draft);
                text
            };
            blocks.push(Block {
                kind: BlockKind::Draft,
                text,
            });
        }
        blocks
    }
}

/// The draft file of one agent, as located when the agent was made.
#[derive(Debug)]
pub struct DraftFile {
    /// The path the draft is known by, for messages.
    path: PathBuf,
    /// The draft's directory resolved, with the file name. Storage replaces
    /// `draft.md` by renaming over it, so the draft is always the regular
    /// file at this path; a symlink there isn't the draft.
    pinned: PathBuf,
}

impl DraftFile {
    /// The draft at `path`. Fails when its directory can't be resolved.
    pub fn new(path: &Path) -> io::Result<Self> {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} isn't a file path", path.display()),
            ));
        };
        Ok(Self {
            path: path.to_path_buf(),
            pinned: dir.canonicalize()?.join(name),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether `path`, as a tool was given it, names the draft file: an
    /// absolute path that resolves to it, through symlinked directories,
    /// `..` or a different letter case where the file system ignores case.
    pub fn is_draft(&self, path: &str) -> bool {
        let path = Path::new(path);
        if !path.is_absolute() {
            return false;
        }
        let resolved = match path.canonicalize() {
            Ok(resolved) => resolved,
            // Something is there that doesn't resolve, such as a dangling
            // symlink.
            Err(_) if path.symlink_metadata().is_ok() => return false,
            // A draft that doesn't exist yet: its directory must.
            Err(_) => match (path.parent(), path.file_name()) {
                (Some(dir), Some(name)) => match dir.canonicalize() {
                    Ok(dir) => dir.join(name),
                    Err(_) => return false,
                },
                _ => return false,
            },
        };
        resolved == self.pinned
    }
}

/// A draft write that was allowed: its call, and the text it leaves when
/// that can be told and differs from the draft's when it was allowed.
#[derive(Debug)]
pub struct ApprovedWrite {
    pub id: String,
    expected: Option<String>,
}

impl ApprovedWrite {
    /// Call `id`, allowed when the draft held `before`, which leaves the
    /// draft holding `expected`. A write that leaves the draft as it was
    /// can't be told from one that didn't run.
    pub fn new(id: String, before: Option<&str>, expected: Option<String>) -> Self {
        Self {
            id,
            expected: expected.filter(|expected| before != Some(expected.as_str())),
        }
    }

    /// Whether the draft, now holding `now`, holds what the call writes.
    pub fn wrote(&self, now: Option<&str>) -> bool {
        now.is_some() && self.expected.as_deref() == now
    }
}

/// How many of `approved`, in the order allowed, landed, given the draft
/// now holds `now`. Writes run one at a time, so a draft holding what one
/// of them would leave means it and every write allowed before it ran.
pub fn landed(approved: &[ApprovedWrite], now: Option<&str>) -> usize {
    approved
        .iter()
        .rposition(|approved| approved.wrote(now))
        .map_or(0, |last| last + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    struct Fixture {
        _tmp: tempfile::TempDir,
        /// The temporary directory as given, which on macOS is under a
        /// symlinked `/var`.
        root: PathBuf,
        file: DraftFile,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let dir = root.join("drafts/one");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("draft.md"), "Hi\n").unwrap();
        fs::write(dir.join("meta.json"), "{}").unwrap();
        let file = DraftFile::new(&dir.join("draft.md")).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            file,
        }
    }

    fn is_draft(f: &Fixture, path: &Path) -> bool {
        f.file.is_draft(path.to_str().unwrap())
    }

    #[test]
    fn the_draft_is_reached_by_any_alias() {
        let f = fixture();
        let draft = f.root.join("drafts/one/draft.md");
        assert_eq!(f.file.path(), draft);
        for path in [
            draft.clone(),
            draft.canonicalize().unwrap(),
            f.root.join("drafts/one/../one/./draft.md"),
        ] {
            assert!(is_draft(&f, &path), "{}", path.display());
        }
        #[cfg(unix)]
        {
            let link = f.root.join("link");
            symlink(f.root.join("drafts/one"), &link).unwrap();
            assert!(is_draft(&f, &link.join("draft.md")));
        }
        // The file system decides whether case matters.
        let upper = f.root.join("drafts/one/DRAFT.md");
        assert_eq!(is_draft(&f, &upper), upper.exists());
        // A draft that was deleted can be written again.
        fs::remove_file(&draft).unwrap();
        assert!(is_draft(&f, &draft));
    }

    #[test]
    fn other_paths_are_not_the_draft() {
        let f = fixture();
        let dir = f.root.join("drafts/one");
        for path in [
            dir.join("meta.json"),
            dir.join("draft.md.bak"),
            f.root.join("missing/draft.md"),
        ] {
            assert!(!is_draft(&f, &path), "{}", path.display());
        }
        // Relative paths depend on the agent's working directory.
        for path in ["draft.md", "drafts/one/draft.md", "~/draft.md", ""] {
            assert!(!f.file.is_draft(path), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_draft_path_is_not_the_draft() {
        let f = fixture();
        let dir = f.root.join("drafts/one");
        let elsewhere = f.root.join("elsewhere.md");
        fs::write(&elsewhere, "other\n").unwrap();
        fs::remove_file(dir.join("draft.md")).unwrap();
        symlink(&elsewhere, dir.join("draft.md")).unwrap();
        for path in [dir.join("draft.md"), elsewhere] {
            assert!(!is_draft(&f, &path), "{}", path.display());
        }
        // Nor is one whose target is gone, which a write would create.
        fs::remove_file(dir.join("draft.md")).unwrap();
        symlink(f.root.join("gone.md"), dir.join("draft.md")).unwrap();
        assert!(!is_draft(&f, &dir.join("draft.md")));
    }

    #[test]
    fn a_draft_whose_directory_is_gone_is_an_error() {
        assert!(DraftFile::new(Path::new("/nonexistent/one/draft.md")).is_err());
        assert!(DraftFile::new(Path::new("/")).is_err());
    }

    #[test]
    fn a_write_landed_when_the_draft_holds_what_it_writes() {
        let write = |before: Option<&str>, expected: Option<&str>| {
            ApprovedWrite::new("c".into(), before, expected.map(str::to_owned))
        };
        assert!(write(Some("a"), Some("b")).wrote(Some("b")));
        assert!(write(None, Some("b")).wrote(Some("b")));
        // A write that changes nothing can't be told from one that didn't run.
        assert!(!write(Some("b"), Some("b")).wrote(Some("b")));
        assert!(!write(Some("a"), Some("b")).wrote(Some("c")));
        assert!(!write(Some("a"), Some("b")).wrote(None));
        assert!(!write(Some("a"), None).wrote(Some("b")));
        let approved = [
            write(Some("a"), Some("b")),
            write(Some("b"), Some("c")),
            write(Some("c"), Some("d")),
        ];
        assert_eq!(landed(&approved, Some("c")), 2);
        assert_eq!(landed(&approved, Some("d")), 3);
        assert_eq!(landed(&approved, Some("a")), 0);
        assert_eq!(landed(&[], Some("a")), 0);
    }

    #[test]
    fn the_pi_extension_shares_the_common_rules() {
        let extension = include_str!("../../../pi-extension/draftmux.ts");
        for rule in [FRONTMATTER_RULE, CHANGE_ONLY_RULE] {
            let literal = format!("\"{rule}\"");
            assert!(extension.contains(&literal), "{literal}");
        }
        assert!(extension.contains(&format!(
            "const MAX_SENT_DRAFT_BYTES = {} * 1024;",
            MAX_SENT_DRAFT_BYTES / 1024
        )));
    }
}
