//! The Send and Keep as Draft actions: run the command the handing-off
//! agent left with `draftmux open --on-send`, which takes the message from
//! there, such as putting an email in Letterbox's Outbox or Drafts. The
//! window then archives the draft. Cancel leaves it as it is.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use gpui::{App, KeyBinding, actions};

actions!(send, [SendDraft, KeepDraft, CancelDraft]);

/// How much of a failed command's output the error quotes.
const DETAIL_LINES: usize = 3;
const DETAIL_CHARS: usize = 300;

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(editor::secondary!("shift-enter"), SendDraft, None),
        KeyBinding::new(editor::secondary!("shift-s"), KeepDraft, None),
        // ⌘⇧. as nvim gets it in a terminal, where macOS turns ⌘. into Esc.
        // gpui names the shifted key by its character, which depends on the
        // layout: `>` on US, `:` on Italian.
        KeyBinding::new(editor::secondary!("shift-."), CancelDraft, None),
        KeyBinding::new(editor::secondary!(">"), CancelDraft, None),
        KeyBinding::new(editor::secondary!(":"), CancelDraft, None),
    ]);
}

/// What the command is asked to do with the message, in `DRAFTMUX_ACTION`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Send,
    /// Keep it as a draft at the destination, unsent.
    Draft,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Draft => "draft",
        }
    }
}

/// A draft to hand to its `on_send` command.
pub struct Request {
    pub id: String,
    pub command: String,
    pub action: Action,
    /// The draft's directory, where the command runs.
    pub cwd: PathBuf,
    /// The draft's text in Markdown, frontmatter included.
    pub text: String,
}

/// Runs `request`'s command with `sh`, a `/bin/sh` carrying the
/// environment to run it in, and waits for it. The command reads the body
/// without frontmatter on stdin, each frontmatter field in
/// `DRAFTMUX_FIELD_<NAME>`, the draft's ID in `DRAFTMUX_DRAFT_ID` and the
/// action in `DRAFTMUX_ACTION`. Returns the last line the command printed,
/// its result for the user; a failure quotes the end of what it printed.
pub fn run(mut sh: Command, request: &Request) -> Result<Option<String>> {
    let draft = markup::frontmatter::parse(&request.text);
    // A frontmatter the parser rejects reads as body: the command would get
    // no fields and the headers as text.
    if draft.body_offset == 0
        && request
            .text
            .lines()
            .next()
            .is_some_and(|line| line.trim_end() == "---")
    {
        bail!(
            "the draft's frontmatter isn't valid YAML; quote values that contain \
             ':', '#', '[' or quotes"
        );
    }
    let mut variables = std::collections::HashMap::new();
    for name in draft.fields.keys() {
        if let Some(other) = variables.insert(field_variable(name), name) {
            bail!(
                "the fields {other} and {name} would both be passed as {}",
                field_variable(name)
            );
        }
    }
    sh.arg("-c")
        .arg(&request.command)
        .current_dir(&request.cwd)
        .env("DRAFTMUX_DRAFT_ID", &request.id)
        .env("DRAFTMUX_ACTION", request.action.name())
        .envs(
            draft
                .fields
                .iter()
                .map(|(name, value)| (field_variable(name), value)),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = sh.spawn().context("couldn't start the send command")?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let body = draft.body.to_owned();
    // A command that doesn't read its stdin closes the pipe, so a failed
    // write isn't the command failing. Written beside the wait so a body
    // larger than the pipe can't block on a command waiting to print.
    let writer = std::thread::spawn(move || stdin.write_all(body.as_bytes()).ok());
    let output = child
        .wait_with_output()
        .context("couldn't wait for the send command")?;
    writer.join().ok();
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Ok(stdout
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .map(str::to_owned));
    }
    let status = match output.status.code() {
        Some(code) => format!("exited with {code}"),
        None => "was killed".to_owned(),
    };
    // Tools that report errors as JSON on stdout leave stderr empty.
    let printed = [&output.stderr, &output.stdout]
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(bytes))
        .find(|text| !text.trim().is_empty());
    match printed {
        Some(text) => bail!("the send command {status}: {}", detail(&text)),
        None => bail!("the send command {status}"),
    }
}

/// `DRAFTMUX_FIELD_` and `name` in upper case, with `_` for anything but
/// ASCII letters and digits.
fn field_variable(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("DRAFTMUX_FIELD_{name}")
}

/// The last non-blank lines of `text`, joined, cut to [`DETAIL_CHARS`].
fn detail(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let joined = lines[lines.len().saturating_sub(DETAIL_LINES)..].join(" · ");
    match joined.char_indices().nth(DETAIL_CHARS) {
        Some((end, _)) => format!("{}…", &joined[..end]),
        None => joined,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn request(dir: &std::path::Path, command: &str, text: &str) -> Request {
        Request {
            id: "draft-1".into(),
            command: command.into(),
            action: Action::Send,
            cwd: dir.to_owned(),
            text: text.into(),
        }
    }

    #[test]
    fn hands_the_body_on_stdin_and_the_fields_in_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let text = "---\nto: \"Ada Lovelace, Bob\"\nreply-to: Carol\nsubject: Plan\n---\nHi Ada,\n\nsee you.\n";
        let command = r#"cat > body.md; printf '%s\n' "$DRAFTMUX_DRAFT_ID" "$DRAFTMUX_ACTION" "$DRAFTMUX_FIELD_TO" "$DRAFTMUX_FIELD_REPLY_TO" "$DRAFTMUX_FIELD_SUBJECT" "${DRAFTMUX_FIELD_CC-unset}" > env"#;
        run(Command::new("/bin/sh"), &request(dir.path(), command, text)).unwrap();
        let read = |name| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("body.md"), "Hi Ada,\n\nsee you.\n");
        assert_eq!(
            read("env"),
            "draft-1\nsend\nAda Lovelace, Bob\nCarol\nPlan\nunset\n"
        );
    }

    #[test]
    fn returns_the_last_printed_line_and_passes_the_draft_action() {
        let dir = tempfile::tempdir().unwrap();
        let mut keep = request(
            dir.path(),
            r#"echo working; echo "kept as $DRAFTMUX_ACTION"; echo"#,
            "body",
        );
        keep.action = Action::Draft;
        assert_eq!(
            run(Command::new("/bin/sh"), &keep).unwrap().as_deref(),
            Some("kept as draft")
        );
        let silent = request(dir.path(), "true", "body");
        assert_eq!(run(Command::new("/bin/sh"), &silent).unwrap(), None);
    }

    #[test]
    fn passes_a_letterbox_frontmatter_as_letterbox_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let text = "---\nsubject: \"Re: Lunch\"\nto: \"Ada <ada at example>\"\ncc:\nattach: |\n  /tmp/a.pdf\n  /tmp/b.pdf\nreply: \"<id-1 at example>\"\nreply_all: false\n---\n\nSee you.\n";
        let command = r#"cat > body.md; printf '[%s]\n' "$DRAFTMUX_FIELD_SUBJECT" "$DRAFTMUX_FIELD_CC" "$DRAFTMUX_FIELD_ATTACH" "$DRAFTMUX_FIELD_REPLY" "$DRAFTMUX_FIELD_REPLY_ALL" > env"#;
        run(Command::new("/bin/sh"), &request(dir.path(), command, text)).unwrap();
        let read = |name| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("body.md"), "\nSee you.\n");
        assert_eq!(
            read("env"),
            "[Re: Lunch]\n[]\n[/tmp/a.pdf\n/tmp/b.pdf\n]\n[<id-1 at example>]\n[false]\n"
        );
    }

    /// The frontmatter `letterbox compose` writes: single-quoted values with
    /// `''` for a quote, an empty attach and a reply id in angle brackets.
    #[test]
    fn passes_a_letterbox_compose_frontmatter_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let text = "---\nto: 'Dan O''Brien <dan at example>'\nsubject: 'Re: [PAC] esame #1'\nattach: ''\nreply: '<id-2 at example>'\nreply_all: true\n---\nGrazie.\n";
        let command = r#"cat > body.md; printf '[%s]\n' "$DRAFTMUX_FIELD_TO" "$DRAFTMUX_FIELD_SUBJECT" "$DRAFTMUX_FIELD_ATTACH" "$DRAFTMUX_FIELD_REPLY" "$DRAFTMUX_FIELD_REPLY_ALL" > env"#;
        run(Command::new("/bin/sh"), &request(dir.path(), command, text)).unwrap();
        let read = |name| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("body.md"), "Grazie.\n");
        assert_eq!(
            read("env"),
            "[Dan O'Brien <dan at example>]\n[Re: [PAC] esame #1]\n[]\n[<id-2 at example>]\n[true]\n"
        );
    }

    #[test]
    fn refuses_an_invalid_frontmatter_or_colliding_fields_without_running() {
        let dir = tempfile::tempdir().unwrap();
        let touch = "touch ran";
        let invalid = request(
            dir.path(),
            touch,
            "---\nsubject: Re: Lunch\nto: Ada\n---\nbody\n",
        );
        let err = run(Command::new("/bin/sh"), &invalid).unwrap_err();
        assert!(
            err.to_string().contains("frontmatter isn't valid YAML"),
            "{err}"
        );
        let colliding = request(
            dir.path(),
            touch,
            "---\nreply-all: \"true\"\nreply_all: \"false\"\n---\nbody\n",
        );
        let err = run(Command::new("/bin/sh"), &colliding).unwrap_err();
        assert!(
            err.to_string().contains("DRAFTMUX_FIELD_REPLY_ALL"),
            "{err}"
        );
        assert!(!dir.path().join("ran").exists());
    }

    #[test]
    fn a_failure_quotes_the_end_of_stderr_else_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(
            Command::new("/bin/sh"),
            &request(
                dir.path(),
                "echo one >&2; echo two >&2; echo three >&2; echo four >&2; exit 3",
                "body",
            ),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "the send command exited with 3: two · three · four"
        );
        let err = run(
            Command::new("/bin/sh"),
            &request(dir.path(), r#"echo '{"error":"queue"}'; exit 1"#, "body"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"the send command exited with 1: {"error":"queue"}"#
        );
    }

    #[test]
    fn a_command_that_ignores_a_large_body_still_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let text = "x".repeat(1 << 20);
        run(Command::new("/bin/sh"), &request(dir.path(), "true", &text)).unwrap();
    }
}
