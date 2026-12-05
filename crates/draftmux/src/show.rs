//! `draftmux show`: reads a draft back for the agent that started it.
//!
//! Reads the draft directory directly, so it works whether or not the app is
//! running. A Slack draft still in mrkdwn is shown as the Markdown the app
//! would rewrite it to, without changing it; `--path`, which hands out the
//! file for editing, rewrites it first, so edits are made in Markdown. The
//! sample draft has no source session to read back for, so it is never shown.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use clap::ArgGroup;
use draftmux_storage::{Draft, FileState, SourceKind, Status, Store, Target};
use serde::Serialize;

/// Print a draft's text as the app last saved it.
#[derive(clap::Args, Debug)]
#[command(group(
    ArgGroup::new("draft").args(["id", "source", "opencode_session", "agy_conversation"])
))]
pub struct Args {
    /// Draft ID, as printed by `draftmux open`.
    id: Option<String>,
    /// Session file the draft was handed off from, as passed to `draftmux
    /// open`. If several drafts match, the most recently active one is shown.
    /// Without any of these, the session `draftmux` is called from.
    #[arg(long, value_name = "SESSION_FILE")]
    source: Option<PathBuf>,
    /// opencode session the draft was handed off from, as passed to
    /// `draftmux open --opencode-session`. If several drafts match, the most
    /// recently active one is shown.
    #[arg(long, value_name = "ID")]
    opencode_session: Option<String>,
    /// Antigravity conversation the draft was handed off from, as passed to
    /// `draftmux open --agy-conversation`. If several drafts match, the most
    /// recently active one is shown.
    #[arg(long, value_name = "ID")]
    agy_conversation: Option<String>,
    /// Print the absolute path of the live draft.md instead of its text.
    #[arg(long, conflicts_with = "json")]
    path: bool,
    /// Print the ID, title, target, status, path, linked file, send command
    /// and text as JSON.
    #[arg(long)]
    json: bool,
}

impl Args {
    fn lookup(&self) -> Option<crate::show::Lookup<'_>> {
        crate::show::Lookup::new(
            self.id.as_deref(),
            self.source.as_deref(),
            self.opencode_session.as_deref(),
            self.agy_conversation.as_deref(),
        )
    }
}

#[derive(Serialize)]
struct JsonOutput<'a> {
    id: &'a str,
    title: &'a str,
    target: Target,
    status: Status,
    path: &'a Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<FileJson<'a>>,
    /// The command the app's Send runs (`open --on-send`).
    #[serde(skip_serializing_if = "Option::is_none")]
    on_send: Option<&'a str>,
    /// When the app's Send ran it successfully.
    #[serde(skip_serializing_if = "Option::is_none")]
    sent_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the app's Keep as Draft ran it successfully.
    #[serde(skip_serializing_if = "Option::is_none")]
    kept_at: Option<chrono::DateTime<chrono::Utc>>,
    body: &'a str,
    fields: &'a markup::frontmatter::Fields,
}

/// The file the draft was opened from, and whether it holds the draft.
#[derive(Serialize)]
struct FileJson<'a> {
    path: &'a Path,
    #[serde(flatten)]
    state: FileState,
}

/// Runs the command against the default drafts directory.
pub fn main(args: Args) -> Result<()> {
    let mut args = args;
    if args.lookup().is_none() {
        match crate::here::current()? {
            crate::here::Here::File { file, .. } => args.source = Some(file),
            crate::here::Here::Opencode(id) => args.opencode_session = Some(id),
            crate::here::Here::Agy(id) => args.agy_conversation = Some(id),
        }
    }
    let store = Store::open_default()?;
    run(&args, &store, &mut io::stdout().lock(), &mut io::stderr())
}

fn run(args: &Args, store: &Store, out: &mut impl Write, err: &mut impl Write) -> Result<()> {
    let lookup = args
        .lookup()
        .expect("main fills --source when no draft is named");
    let mut draft = resolve(lookup, store, err)?;
    let path = draft.draft_path();
    let output = if args.path {
        crate::drafts::convert_mrkdwn(store, &mut draft)?;
        format!("{}\n", path.display())
    } else {
        let mut body = store.read_text(&draft.id)?;
        if draft.meta.is_mrkdwn() {
            body = markup::slack::from_mrkdwn(&body);
        }
        if args.json {
            let parsed = markup::frontmatter::parse(&body);
            let file = match &draft.meta.file {
                Some(file) => Some(FileJson {
                    path: &file.path,
                    state: file.state(&body)?,
                }),
                None => None,
            };
            let json = JsonOutput {
                id: &draft.id,
                title: &draft.meta.title,
                target: draft.meta.target,
                status: draft.meta.status,
                path: &path,
                file,
                on_send: draft.meta.on_send.as_deref(),
                sent_at: draft.meta.sent_at,
                kept_at: draft.meta.kept_at,
                body: parsed.body,
                fields: &parsed.fields,
            };
            let mut json = serde_json::to_string_pretty(&json)?;
            json.push('\n');
            json
        } else {
            body
        }
    };
    crate::write_output(out, output.as_bytes())
}

/// Which draft a command reads: by ID, or the most recently active one
/// handed off from a session.
pub(crate) enum Lookup<'a> {
    Id(&'a str),
    /// A session file, as passed to `open`.
    File(&'a Path),
    /// The ID of an opencode session or Antigravity conversation.
    Session(SourceKind, &'a str),
}

impl<'a> Lookup<'a> {
    /// From the arguments clap allows at most one of; none when none is
    /// given, which names the session `draftmux` is called from.
    pub fn new(
        id: Option<&'a str>,
        file: Option<&'a Path>,
        opencode: Option<&'a str>,
        agy: Option<&'a str>,
    ) -> Option<Self> {
        Some(match (id, file, opencode, agy) {
            (_, Some(file), _, _) => Lookup::File(file),
            (_, _, Some(session), _) => Lookup::Session(SourceKind::Opencode, session),
            (_, _, _, Some(conversation)) => Lookup::Session(SourceKind::Agy, conversation),
            (Some(id), _, _, _) => Lookup::Id(id),
            (None, None, None, None) => return None,
        })
    }
}

/// The draft `lookup` names: for a session, the most recently active draft
/// from it, reporting the others on `err`.
pub(crate) fn resolve(lookup: Lookup, store: &Store, err: &mut impl Write) -> Result<Draft> {
    // `open` records the source as an absolute path without resolving
    // symlinks; normalize the same way so a relative argument still matches.
    let (file, session) = match lookup {
        Lookup::Id(id) => {
            return match crate::drafts::load(store, id)? {
                draft if draft.meta.is_sample() => Err(anyhow!("no draft with id {id}")),
                draft => Ok(draft),
            };
        }
        Lookup::File(source) => (
            Some(
                std::path::absolute(source)
                    .with_context(|| format!("resolving {}", source.display()))?,
            ),
            None,
        ),
        Lookup::Session(kind, id) => (None, Some((kind, id))),
    };
    let scan = store.scan()?;
    scan.report_errors(err)?;
    // The scan is sorted by activity, newest first, and includes archived
    // drafts.
    let mut matches = scan.drafts.into_iter().filter(|draft| {
        draft.meta.source.as_ref().is_some_and(|s| match &file {
            Some(file) => s.session_id.is_none() && s.path == *file,
            None => session
                .is_some_and(|(kind, id)| s.kind == kind && s.session_id.as_deref() == Some(id)),
        })
    });
    let missing = || match (&file, session) {
        (Some(file), _) => anyhow!("no draft from source {}", file.display()),
        (None, Some((SourceKind::Agy, id))) => {
            anyhow!("no draft from Antigravity conversation {id}")
        }
        (None, session) => anyhow!(
            "no draft from opencode session {}",
            session.map_or("", |(_, id)| id)
        ),
    };
    let draft = matches.next().ok_or_else(missing)?;
    let others: Vec<Draft> = matches.collect();
    if !others.is_empty() {
        writeln!(
            err,
            "draftmux: showing {}, the most recently active of {} drafts from this source; others:",
            draft.id,
            others.len() + 1
        )?;
        for other in &others {
            writeln!(
                err,
                "  {}  {}  {}  {}",
                other.id,
                match other.meta.status {
                    Status::Active => "active  ",
                    Status::Archived => "archived",
                },
                other.meta.updated_at.format("%Y-%m-%d %H:%M"),
                other.meta.title
            )?;
        }
    }
    Ok(draft)
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use draftmux_storage::{NewDraft, Source};

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    fn parse(argv: &[&str]) -> Result<Args, clap::Error> {
        Cli::try_parse_from(std::iter::once("show").chain(argv.iter().copied())).map(|c| c.args)
    }

    struct Output {
        result: Result<()>,
        out: String,
        err: String,
    }

    fn show(store: &Store, argv: &[&str]) -> Output {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = run(&parse(argv).unwrap(), store, &mut out, &mut err);
        Output {
            result,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    fn create(store: &Store, title: &str, source: &str, text: &str, minutes: i64) -> Draft {
        let draft = store
            .create(
                NewDraft {
                    target: Target::Github,
                    title: title.to_owned(),
                    source: Some(Source {
                        kind: SourceKind::Pi,
                        // As `open` records it: absolute, which on Windows
                        // adds the current drive.
                        path: std::path::absolute(source).unwrap(),
                        session_id: None,
                    }),
                    cwd: "/tmp/repo".into(),
                    note: None,
                    summary: None,
                    settings: Default::default(),
                    text: String::new(),
                    file: None,
                    on_send: None,
                },
                draftmux_storage::Backend::pi("/tmp/.pi/agent"),
            )
            .unwrap();
        store.save_text(&draft.id, text).unwrap();
        let at = chrono::DateTime::UNIX_EPOCH + chrono::Duration::minutes(minutes);
        store
            .update_meta(&draft.id, |meta| meta.updated_at = at)
            .unwrap();
        store.load(&draft.id).unwrap()
    }

    const BODY: &str = "Fix `$HOME` \"quoting\" — ünïcode\r\n\n\nno trailing newline";

    #[test]
    fn prints_body_verbatim_by_id() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let draft = create(&store, "PR", "/s/a.jsonl", BODY, 0);

        let output = show(&store, &[&draft.id]);
        output.result.unwrap();
        assert_eq!(output.out, BODY);
        assert_eq!(output.err, "");
    }

    #[test]
    fn shows_a_mrkdwn_slack_draft_as_markdown_without_changing_it() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let draft = create(&store, "Slack", "/s/a.jsonl", "*Ship* it", 0);
        store
            .update_meta(&draft.id, |meta| {
                meta.target = Target::Slack;
                meta.syntax = None;
            })
            .unwrap();

        let output = show(&store, &[&draft.id]);
        output.result.unwrap();
        assert_eq!(output.out, "**Ship** it");
        assert_eq!(store.read_text(&draft.id).unwrap(), "*Ship* it");
        assert_eq!(store.load(&draft.id).unwrap().meta.syntax, None);
    }

    #[test]
    fn path_rewrites_a_mrkdwn_slack_draft_as_markdown_for_editing() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let draft = create(&store, "Slack", "/s/a.jsonl", "*Ship* it", 0);
        store
            .update_meta(&draft.id, |meta| {
                meta.target = Target::Slack;
                meta.syntax = None;
            })
            .unwrap();
        let before = store.load(&draft.id).unwrap().meta.updated_at;

        let output = show(&store, &[&draft.id, "--path"]);
        output.result.unwrap();
        assert_eq!(output.out.trim_end(), draft.draft_path().to_str().unwrap());
        assert_eq!(store.read_text(&draft.id).unwrap(), "**Ship** it");
        let meta = store.load(&draft.id).unwrap().meta;
        assert!(!meta.is_mrkdwn());
        assert_eq!(meta.updated_at, before);

        // Markdown written there stays Markdown.
        store.save_text(&draft.id, "**Now** it").unwrap();
        show(&store, &[&draft.id, "--path"]).result.unwrap();
        assert_eq!(store.read_text(&draft.id).unwrap(), "**Now** it");
    }

    #[test]
    fn source_picks_most_recent_and_lists_others_including_archived() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let old = create(&store, "old", "/s/a.jsonl", "old", 1);
        let newest = create(&store, "newest", "/s/a.jsonl", "newest", 3);
        let archived = create(&store, "archived", "/s/a.jsonl", "archived", 2);
        store.archive(&archived.id).unwrap();
        create(&store, "other session", "/s/b.jsonl", "b", 9);

        let output = show(&store, &["--source", "/s/a.jsonl"]);
        output.result.unwrap();
        assert_eq!(output.out, "newest");
        let listed: Vec<&str> = output
            .err
            .lines()
            .skip(1)
            .map(|line| line.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(listed, [&archived.id, &old.id]);
        assert!(
            output
                .err
                .starts_with(&format!("draftmux: showing {}", newest.id))
        );
        assert!(output.err.contains("archived"));

        // A sole match prints nothing on stderr, and archived drafts are
        // still readable.
        store.archive(&newest.id).unwrap();
        let output = show(&store, &["--source", "/s/b.jsonl"]);
        assert_eq!((output.out.as_str(), output.err.as_str()), ("b", ""));
        assert_eq!(show(&store, &[&newest.id]).out, "newest");
    }

    #[test]
    fn relative_source_matches_the_absolute_path_open_records() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let recorded = std::env::current_dir().unwrap().join("s.jsonl");
        create(&store, "PR", recorded.to_str().unwrap(), BODY, 0);

        assert_eq!(show(&store, &["--source", "s.jsonl"]).out, BODY);
    }

    #[test]
    fn path_prints_absolute_live_draft_path() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().join("Application Support"));
        let draft = create(&store, "PR", "/s/a.jsonl", BODY, 0);

        let output = show(&store, &["--source", "/s/a.jsonl", "--path"]);
        output.result.unwrap();
        let path = output.out.strip_suffix('\n').unwrap();
        assert!(Path::new(path).is_absolute());
        assert_eq!(Path::new(path), draft.draft_path());
        assert_eq!(std::fs::read_to_string(path).unwrap(), BODY);
    }

    #[test]
    fn json_includes_metadata_and_body() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let draft = create(&store, "Release notes", "/s/a.jsonl", BODY, 0);
        store.archive(&draft.id).unwrap();

        let output = show(&store, &[&draft.id, "--json"]);
        output.result.unwrap();
        let json: serde_json::Value = serde_json::from_str(&output.out).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": draft.id,
                "title": "Release notes",
                "target": "github",
                "status": "archived",
                "path": draft.draft_path(),
                "body": BODY,
                "fields": {},
            })
        );
    }

    #[test]
    fn json_includes_the_linked_file_and_whether_it_holds_the_draft() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path().join("drafts"));
        let path = root.path().join("README.md");
        std::fs::write(&path, BODY).unwrap();
        let draft = create(&store, "", "/s/a.jsonl", BODY, 0);
        store
            .update_meta(&draft.id, |meta| {
                meta.file = Some(draftmux_storage::LinkedFile::new(&path, BODY.as_bytes()));
            })
            .unwrap();
        let file = |store: &Store| {
            let output = show(store, &[&draft.id, "--json"]);
            output.result.unwrap();
            let json: serde_json::Value = serde_json::from_str(&output.out).unwrap();
            json["file"].clone()
        };

        assert_eq!(
            file(&store),
            serde_json::json!({"path": path, "saved": true, "changed_on_disk": false})
        );
        store.save_text(&draft.id, "edited").unwrap();
        std::fs::write(&path, "theirs").unwrap();
        assert_eq!(
            file(&store),
            serde_json::json!({"path": path, "saved": false, "changed_on_disk": true})
        );
    }

    #[test]
    fn json_separates_ordered_fields_but_plain_show_preserves_file() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let text = "---\nto: raine@example.com\ncc:\nsubject: Hello\ncustom: value\n---\nBody";
        let draft = create(&store, "", "/s/a.jsonl", text, 0);
        let output = show(&store, &[&draft.id, "--json"]);
        output.result.unwrap();
        let json: serde_json::Value = serde_json::from_str(&output.out).unwrap();
        assert_eq!(json["body"], "Body");
        assert_eq!(json["title"], "");
        assert_eq!(json["fields"]["subject"], "Hello");
        assert_eq!(json["fields"]["cc"], "");
        assert!(output.out.find("\"to\":").unwrap() < output.out.find("\"cc\":").unwrap());
        assert!(output.out.find("\"cc\":").unwrap() < output.out.find("\"subject\":").unwrap());
        assert_eq!(show(&store, &[&draft.id]).out, text);
    }

    #[test]
    fn no_match_is_a_clear_error() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        create(&store, "PR", "/s/a.jsonl", "a", 0);

        let missing = "0190abcd-0000-7000-8000-000000000000";
        let output = show(&store, &[missing]);
        assert_eq!(
            output.result.unwrap_err().to_string(),
            format!("no draft with id {missing}")
        );
        assert_eq!(output.out, "");

        let output = show(&store, &["--source", "/s/other.jsonl"]);
        assert_eq!(
            output.result.unwrap_err().to_string(),
            format!(
                "no draft from source {}",
                std::path::absolute("/s/other.jsonl").unwrap().display()
            )
        );

        assert!(show(&store, &["../x"]).result.is_err());
    }

    #[test]
    fn sample_draft_is_never_shown() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let sample = create(&store, "Welcome", "/s/a.jsonl", "sample", 0);
        store
            .update_meta(&sample.id, |meta| meta.source = None)
            .unwrap();

        let output = show(&store, &[&sample.id]);
        assert_eq!(
            output.result.unwrap_err().to_string(),
            format!("no draft with id {}", sample.id)
        );
        assert_eq!(output.out, "");
        assert!(show(&store, &["--source", "/s/a.jsonl"]).result.is_err());
    }

    #[test]
    fn unreadable_drafts_are_reported_but_do_not_block_others() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        create(&store, "good", "/s/a.jsonl", "good", 0);
        let bad = create(&store, "bad", "/s/a.jsonl", "bad", 1);
        std::fs::write(bad.dir.join("meta.json"), "{").unwrap();

        let output = show(&store, &["--source", "/s/a.jsonl"]);
        output.result.unwrap();
        assert_eq!(output.out, "good");
        assert!(output.err.starts_with("draftmux: skipping "));
    }

    #[test]
    fn takes_at_most_one_selector_and_one_output_mode() {
        assert!(parse(&[]).is_ok());
        assert!(parse(&["id", "--source", "/s/a.jsonl"]).is_err());
        assert!(parse(&["id", "--path", "--json"]).is_err());
        assert!(parse(&["id", "--json"]).is_ok());
    }

    #[test]
    fn opencode_session_finds_drafts_handed_off_from_it() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let opencode = |session: &str, text: &str| {
            let draft = store
                .create(
                    NewDraft {
                        target: Target::Github,
                        title: String::new(),
                        source: Some(Source::opencode(session)),
                        cwd: "/tmp/repo".into(),
                        note: None,
                        summary: None,
                        settings: Default::default(),
                        text: String::new(),
                        file: None,
                        on_send: None,
                    },
                    draftmux_storage::Backend::Opencode(draftmux_storage::OpencodeSession {
                        session_id: format!("{session}fork"),
                        fork: None,
                        model: None,
                        selection_model: None,
                    }),
                )
                .unwrap();
            store.save_text(&draft.id, text).unwrap();
        };
        opencode("ses_a", "from a");
        opencode("ses_b", "from b");
        create(&store, "Pi", "/s/a.jsonl", "from pi", 0);

        let output = show(&store, &["--opencode-session", "ses_b"]);
        output.result.unwrap();
        assert_eq!(output.out, "from b");

        let output = show(&store, &["--opencode-session", "ses_c"]);
        let err = output.result.unwrap_err().to_string();
        assert_eq!(err, "no draft from opencode session ses_c");
    }

    #[test]
    fn agy_conversation_finds_drafts_handed_off_from_it() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let new = |source: Source, text: &str| {
            let draft = store
                .create(
                    NewDraft {
                        target: Target::Github,
                        title: String::new(),
                        source: Some(source),
                        cwd: "/tmp/repo".into(),
                        note: None,
                        summary: Some("What the message needs.".into()),
                        settings: Default::default(),
                        text: String::new(),
                        file: None,
                        on_send: None,
                    },
                    draftmux_storage::Backend::Agy(Default::default()),
                )
                .unwrap();
            store.save_text(&draft.id, text).unwrap();
        };
        new(Source::agy("conv-a"), "from a");
        new(Source::agy("ses_b"), "from agy b");
        let opencode = Source::opencode("ses_b");
        let draft = store
            .create(
                NewDraft {
                    target: Target::Github,
                    title: String::new(),
                    source: Some(opencode),
                    cwd: "/tmp/repo".into(),
                    note: None,
                    summary: None,
                    settings: Default::default(),
                    text: String::new(),
                    file: None,
                    on_send: None,
                },
                draftmux_storage::Backend::pi("/tmp/.pi/agent"),
            )
            .unwrap();
        store.save_text(&draft.id, "from opencode b").unwrap();

        let output = show(&store, &["--agy-conversation", "conv-a"]);
        output.result.unwrap();
        assert_eq!(output.out, "from a");
        // The same ID from another agent is another session.
        let output = show(&store, &["--agy-conversation", "ses_b"]);
        output.result.unwrap();
        assert_eq!(output.out, "from agy b");
        let output = show(&store, &["--opencode-session", "ses_b"]);
        output.result.unwrap();
        assert_eq!(output.out, "from opencode b");

        let output = show(&store, &["--agy-conversation", "conv-c"]);
        let err = output.result.unwrap_err().to_string();
        assert_eq!(err, "no draft from Antigravity conversation conv-c");
        assert!(parse(&["--agy-conversation", "a", "--opencode-session", "ses_b"]).is_err());
    }
}
