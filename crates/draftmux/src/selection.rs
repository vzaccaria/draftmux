//! Selection actions as one-off agent calls that leave the draft's own
//! conversation alone, on the agent the draft runs on ([`launch`] says how
//! each backend's call runs).
//!
//! The prompt carries the editor text and the selection, and the agent
//! answers with replacement options as JSON. Continuing the sentence at the
//! cursor is the same call about an empty selection, answered with options
//! or with plain text. The agent reports its reply as
//! [`draftmux_agent::generation`] events, which stream complete options, or
//! the continuation so far, as previews.
//!
//! An agent that loads its session before it takes the prompt can start
//! ahead of the call ([`Warm`]) and wait for its prompt. A call takes it only
//! if it would start the same way, from an unchanged conversation file.
//! Each call logs the model and thinking it asked for, how long the agent
//! took to start replying, to start its text and to finish, how many
//! thinking blocks the reply had and the tokens it took.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use draftmux_agent::generation::{Cancelled, Failure, Oneshot, Started, Usage};
use draftmux_storage::{Meta, Target};
use serde::Deserialize;

#[cfg(test)]
mod cache_tests;
pub(crate) mod launch;
mod stream;

pub(crate) use launch::{Agent, SelectionConfig};
use stream::{Format, Stream};

/// A selection call waits for a full model turn over the whole session.
const TIMEOUT: Duration = Duration::from_secs(120);

/// pi gets the prompt on the command line, and macOS limits arguments plus
/// environment to 1 MiB.
const MAX_PROMPT_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Alternatives,
    /// The prompt of one of the user's selection actions.
    Instruction(String),
    /// Finish the sentence at the cursor, an empty selection: as options, or
    /// as plain text when `text`.
    Continue {
        text: bool,
    },
}

impl Action {
    fn instruction(&self) -> &str {
        match self {
            Action::Alternatives => {
                "Suggest alternatives for it that fit the surrounding text, ranging from close to far. \
                 The first keeps the meaning and changes only the wording. Each later one departs \
                 further and does the passage's job in the draft another way: a different angle, \
                 emphasis, structure or level of detail, or a different thing to say at that point, \
                 drawn from the draft and this conversation. Don't offer several rewordings of the \
                 same sentence, and don't contradict the draft or make up facts."
            }
            Action::Instruction(text) => text,
            Action::Continue { .. } => "",
        }
    }
}

/// The agent a call runs on: the draft's, as [`launch::launch`] makes it.
pub struct Launch {
    /// How the agent starts, besides its conversation.
    pub start: Start,
    pub oneshot: Box<dyn Oneshot>,
    /// The model and thinking the call asks for, for the log.
    pub described: String,
    /// The draft's hand-off summary, which the prompt carries to an agent
    /// that knows the conversation from it only.
    pub summary: Option<String>,
    /// The agent streams its reply and loads its session before it takes
    /// the prompt; one that doesn't answers in one piece, with no previews.
    pub streams: bool,
}

/// How a call's agent starts, besides the conversation it continues: two
/// calls with the same start the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub agent: Agent,
    pub cwd: PathBuf,
    pub config: SelectionConfig,
}

/// Which calls an agent started ahead fits: those that start the same way,
/// from the same conversation file, of the same size and modification
/// time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WarmKey {
    start: Start,
    conversation: Option<Conversation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Conversation {
    path: PathBuf,
    len: Option<u64>,
    modified: Option<SystemTime>,
}

impl WarmKey {
    fn of(launch: &Launch) -> Result<Self, String> {
        let conversation = launch.oneshot.conversation()?.map(|path| {
            let meta = std::fs::metadata(&path).ok();
            Conversation {
                len: meta.as_ref().map(|meta| meta.len()),
                modified: meta.and_then(|meta| meta.modified().ok()),
                path,
            }
        });
        Ok(Self {
            start: launch.start.clone(),
            conversation,
        })
    }
}

/// What a call is about: the selection in the editor's current text.
#[derive(Debug, Clone)]
pub struct Request {
    pub target: Target,
    pub text: String,
    pub range: Range<usize>,
    pub action: Action,
    /// How many options to ask for.
    pub alternatives: usize,
}

impl Request {
    pub fn new(
        meta: &Meta,
        text: String,
        range: Range<usize>,
        action: Action,
        alternatives: usize,
    ) -> Self {
        Self {
            target: meta.target,
            text,
            range,
            action,
            alternatives,
        }
    }

    fn selected(&self) -> &str {
        &self.text[self.range.clone()]
    }

    fn format(&self) -> Format {
        match self.action {
            Action::Continue { text: true } => Format::Text,
            _ => Format::Options(self.alternatives),
        }
    }

    /// Fits an option or the streamed text into the text around the
    /// selection: keeps the selection's own whitespace around a
    /// replacement, and spaces a continuation from its neighbours.
    fn fit(&self, option: &str) -> String {
        if let Action::Continue { .. } = self.action {
            let after = self.text[self.range.end..].chars().next();
            return join(&self.text[..self.range.start], option, after);
        }
        let (leading, trailing) = surrounding_whitespace(self.selected());
        format!("{leading}{option}{trailing}")
    }
}

/// A call's agent started before its request: it loads the session while
/// the user picks an action, then waits for the prompt. Dropping it stops
/// the agent and removes its temporary files.
pub struct Warm {
    /// Which calls it fits.
    key: WarmKey,
    started: Box<dyn Started>,
    at: Instant,
}

impl Warm {
    /// Whether it can take a call that would start with `key`: an agent
    /// that has exited, or that loaded an older conversation, can't.
    fn fits(&mut self, key: &WarmKey) -> bool {
        self.key == *key && !self.started.exited()
    }
}

/// `prompt` with the draft's hand-off summary, which is all an agent in a
/// session of its own knows of the conversation.
fn with_summary(prompt: String, summary: Option<&str>) -> String {
    match summary.map(str::trim).filter(|summary| !summary.is_empty()) {
        Some(summary) => format!(
            "{prompt}\n\nWhat the conversation the draft came from established, as its \
             summary:\n\n{summary}"
        ),
        None => prompt,
    }
}

/// Leaves `slot` holding an agent started for calls on `launch`, with its
/// temporary files in `temp_parent`: the one it holds if that still fits,
/// else a new one.
pub fn prestart(
    slot: &Mutex<Option<Warm>>,
    launch: Launch,
    temp_parent: &Path,
) -> Result<(), String> {
    if !launch.streams {
        return Ok(());
    }
    let key = WarmKey::of(&launch)?;
    let unfit = {
        let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if held.as_mut().is_some_and(|warm| warm.fits(&key)) {
            return Ok(());
        }
        held.take()
    };
    // Stopped outside the lock, which stopping may wait on.
    drop(unfit);
    let warm = Warm {
        key,
        started: launch.oneshot.start(temp_parent)?,
        at: Instant::now(),
    };
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(warm);
    Ok(())
}

/// Runs the call on `launch` and returns up to `request.alternatives`
/// replacements for the selection, with the selection's own leading and
/// trailing whitespace kept; or, continuing as text, the one continuation,
/// spaced to fit at the cursor. Runs on `warm` when it fits the call, else
/// starts the agent, with its temporary files in `temp_parent`; they are
/// gone when this returns. `preview` receives provisional complete options
/// (or an empty list to retract them); only the returned options may be
/// applied to the editor. Logs how long each part took.
pub fn run(
    launch: Launch,
    request: &Request,
    temp_parent: &Path,
    warm: Option<Warm>,
    cancel: &AtomicBool,
    preview: impl FnMut(Vec<String>),
) -> Result<Vec<String>, String> {
    let mut usage = None;
    run_with_usage(
        launch,
        request,
        temp_parent,
        warm,
        cancel,
        &mut usage,
        preview,
    )
}

/// [`run`], also leaving the tokens the reply took, as the agent reported
/// them, in `usage`.
fn run_with_usage(
    launch: Launch,
    request: &Request,
    temp_parent: &Path,
    warm: Option<Warm>,
    cancel: &AtomicBool,
    usage: &mut Option<Usage>,
    mut preview: impl FnMut(Vec<String>),
) -> Result<Vec<String>, String> {
    let prompt = with_summary(prompt(request)?, launch.summary.as_deref());
    let name = launch.start.agent.name();
    let (started, reused) = if launch.streams {
        let key = WarmKey::of(&launch)?;
        match warm.and_then(|mut warm| warm.fits(&key).then_some(warm)) {
            Some(warm) => (warm.started, Some(warm.at.elapsed())),
            None => (launch.oneshot.start(temp_parent)?, None),
        }
    } else {
        (launch.oneshot.start(temp_parent)?, None)
    };
    let with_whitespace = |options: Vec<String>| {
        options
            .into_iter()
            .map(|option| request.fit(&option))
            .collect()
    };
    let mut stream = Stream::new(name, request.format(), launch.streams);
    let sent = Instant::now();
    // The temporary files live until the agent has exited, including on
    // cancellation.
    let output = started.run(&prompt, TIMEOUT, cancel, &mut |event| {
        stream.event(event, &mut |options| preview(with_whitespace(options)))
    });
    eprintln!(
        "{} draftmux: selection call on {name} {} ({}); thinking blocks {}{}",
        crate::diagnostics::timestamp(),
        timings(sent, reused, stream.timings(), &output),
        launch.described,
        stream.thought(),
        stream
            .usage()
            .map(|usage| format!(
                "; tokens: {} input, {} cache read, {} cache write, {} output",
                usage.input, usage.cache_read, usage.cache_write, usage.output
            ))
            .unwrap_or_default(),
    );
    *usage = stream.usage();
    let result = match output {
        Ok(()) => stream.finish(),
        Err(Failure::Cancelled(_)) => Err(format!("{name} was cancelled")),
        Err(Failure::Failed(err)) => Err(stream.reported_error().unwrap_or(err)),
    }
    .map(with_whitespace);
    if result.is_err() && launch.streams {
        preview(Vec::new());
    }
    result
}

/// How a call went, from sending the prompt at `sent`: when the reply
/// started, when its text started and when the agent finished.
fn timings(
    sent: Instant,
    reused: Option<Duration>,
    (reply, text): (Option<Instant>, Option<Instant>),
    output: &Result<(), Failure>,
) -> String {
    let since = |at: Option<Instant>| {
        at.map_or("-".to_owned(), |at| {
            format!("{:.2}s", at.duration_since(sent).as_secs_f32())
        })
    };
    let started = match reused {
        Some(waited) => format!("pre-started {:.1}s before", waited.as_secs_f32()),
        None => "started cold".to_owned(),
    };
    let outcome = match output {
        Ok(()) => "done",
        Err(Failure::Failed(_)) => "failed",
        Err(Failure::Cancelled(Cancelled::Terminated)) => "cancelled, the agent stopped,",
        Err(Failure::Cancelled(Cancelled::Stopping)) => "cancelled, the agent stopping,",
        Err(Failure::Cancelled(Cancelled::Abandoned)) => "cancelled, the answer to be dropped,",
    };
    format!(
        "({started}): reply {}, text {}, {outcome} {}",
        since(reply),
        since(text),
        since(Some(Instant::now())),
    )
}

const START: &str = "<<<SELECTION>>>";
const END: &str = "<<<END SELECTION>>>";
const CURSOR: &str = "<<<CURSOR>>>";

/// What the draft is written in. `pi-extension/draftmux.ts` describes the
/// targets with the same text, and Claude drafts get it as their target
/// platform.
pub(crate) fn syntax(target: Target) -> &'static str {
    match target {
        Target::Github => {
            "GitHub-flavored Markdown, rendered as in a GitHub comment: every line break inside a paragraph shows, so keep each paragraph on one line rather than wrapping it"
        }
        Target::GithubFile => {
            "GitHub-flavored Markdown for a file in a repository, such as README.md, rendered as GitHub shows a repository file: a single line break inside a paragraph shows as a space, so wrap paragraphs and list items to the width the file already uses; frontmatter is part of the file"
        }
        Target::Slack => {
            "Markdown for a Slack message: every line break shows as written; **bold**, *italic*, ~~strike~~, `code`, [text](url) links; :shortcode: emoji and <@U…> mentions work; headings paste as a bold line and tables as a code block; keep list items to one line"
        }
        Target::Rich => {
            "Markdown, pasted as rich text into an email or document (headings, bold, italic, links, lists, quotes, code and tables carry over; no raw HTML, alerts or @mentions; no subject line)"
        }
        Target::Letterbox => {
            "Markdown for an email that will be sent from Letterbox, rendered with Letterbox's stylesheet (headings, bold, italic, links, lists, quotes, code and tables carry over; no raw HTML, alerts or @mentions; no subject line)"
        }
        Target::Plain => {
            "plain text, such as an email body (no Markdown syntax such as **bold**, # headings, backticks, [text](url) links or tables; write URLs in full; no subject line)"
        }
    }
}

/// Starts with a fixed line, so pi never reads it as a flag (`-…`) or a
/// file reference (`@…`), and Claude Code never as a slash command.
fn prompt(request: &Request) -> Result<String, String> {
    let count = request.alternatives;
    if let Action::Continue { text } = request.action {
        return continue_prompt(request, text, count);
    }
    let selected = request.selected().trim();
    if selected.is_empty() {
        return Err("Select some text first".into());
    }
    let text = &request.text;
    let marked = format!(
        "{}{START}{}{END}{}",
        &text[..request.range.start],
        request.selected(),
        &text[request.range.end..]
    );
    let syntax = syntax(request.target);
    let prompt = format!(
        "[Draftmux selection request]\n\
         This is a one-off request about the draft, separate from editing the draft file. \
         Don't edit files or use tools; answer with JSON only.\n\
         \n\
         The current draft, written in {syntax}, with the selected passage between {START} and {END}:\n\
         \n\
         {marked}\n\
         \n\
         Selected passage:\n\
         \n\
         {selected}\n\
         \n\
         Task for the selected passage: {instruction}\n\
         \n\
         Reply with exactly this JSON shape and nothing else: {{\"alternatives\": [\"...\"]}}\n\
         - Give {count} distinct options, each a complete replacement for the selected passage only, \
         fitting the text around it.\n\
         - Write them in {syntax}, keeping the passage's formatting and line breaks where they still fit.\n\
         - No commentary, numbering or code fences.",
        instruction = request.action.instruction(),
    );
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err("The draft is too long for a selection action".into());
    }
    Ok(prompt)
}

/// The prompt for continuing at the cursor, `request.range.start`.
fn continue_prompt(request: &Request, text: bool, count: usize) -> Result<String, String> {
    let at = request.range.start;
    let marked = format!("{}{CURSOR}{}", &request.text[..at], &request.text[at..]);
    let syntax = syntax(request.target);
    let reply = if text {
        "Reply with only the text to insert, on one line: no quotes, commentary, \
         explanation or code fences."
            .to_owned()
    } else {
        format!(
            "Reply with exactly this JSON shape and nothing else: {{\"alternatives\": [\"...\"]}}\n\
             - Give {count} distinct options, each only the text to insert at the cursor, on one line.\n\
             - No commentary, numbering or code fences."
        )
    };
    let prompt = format!(
        "[Draftmux continue request]\n\
         This is a one-off request about the draft, separate from editing the draft file. \
         Don't edit files or use tools.\n\
         \n\
         The current draft, written in {syntax}, with the cursor marked by {CURSOR}:\n\
         \n\
         {marked}\n\
         \n\
         Task: write the text to insert at the cursor that finishes the sentence the cursor is in, \
         in the draft's voice and using what this conversation knows. If the cursor is at the end \
         of a sentence, write the next sentence instead. Write only that one sentence or the rest \
         of it, in {syntax}. Your text goes in at the cursor as is: start where the text before \
         the cursor leaves off and don't repeat any of it.\n\
         \n\
         {reply}"
    );
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err("The draft is too long to continue".into());
    }
    Ok(prompt)
}

/// The continuation in a plain-text reply, or the part of it streamed so
/// far (`done` false): the first line, without a code fence, a wrapping
/// quote or a preamble line ending in a colon. `None` when there's nothing
/// to show yet, or, when `done`, nothing usable.
fn continuation(reply: &str, done: bool) -> Option<String> {
    let mut text = reply.trim_start();
    if let Some(fenced) = text.strip_prefix("```") {
        // The fence's language tag runs to the end of its line.
        text = fenced.split_once('\n')?.1.trim_start();
    }
    let (first, rest) = match text.split_once('\n') {
        Some((first, rest)) => (first, Some(rest)),
        None => (text, None),
    };
    let preamble = first.trim_end().ends_with(':');
    let line = match rest {
        Some(rest) if preamble && !rest.trim().is_empty() => {
            rest.trim_start().split('\n').next().unwrap_or_default()
        }
        // A colon may yet turn out to end a preamble.
        None if preamble && !done => return None,
        _ => first,
    };
    let mut line = line.trim_end_matches("```");
    if done {
        line = line.trim();
        for (open, close) in [('"', '"'), ('“', '”'), ('`', '`')] {
            if let Some(inner) = line
                .strip_prefix(open)
                .and_then(|inner| inner.strip_suffix(close))
                .filter(|inner| !inner.contains(close))
            {
                line = inner.trim();
            }
        }
    } else {
        line = line.trim_start_matches(['"', '“', '`']);
    }
    (!line.trim().is_empty()).then(|| line.to_owned())
}

/// `continuation` to insert between the text before the cursor and `after`,
/// the character after it: one space between it and the text before it,
/// unless that ends in whitespace or opens a word, the continuation starts
/// with punctuation that attaches to it, or the cursor is inside a word; and
/// one space after it when a word follows.
fn join(before: &str, continuation: &str, after: Option<char>) -> String {
    let text = continuation.trim();
    if text.is_empty() {
        return String::new();
    }
    let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let inside_word = word(before.chars().next_back()) && word(after);
    let attaches = text.starts_with([',', '.', ';', ':', '!', '?', ')', ']', '}', '…', '\'', '’']);
    let space_before = before
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_whitespace())
        && !attaches
        && !inside_word
        && !opens_word(before);
    let space_after = !inside_word && (word(after) || matches!(after, Some('(' | '[' | '"' | '“')));
    format!(
        "{}{text}{}",
        if space_before { " " } else { "" },
        if space_after { " " } else { "" }
    )
}

/// Whether `before` ends in marks that open the next word: a bracket or an
/// opening curly quote, or emphasis, code or quote marks at the start of a
/// word, as in `**` before bold text.
fn opens_word(before: &str) -> bool {
    if before.ends_with(['(', '[', '{', '“', '‘']) {
        return true;
    }
    let marks = before.trim_end_matches(['*', '_', '~', '`', '"', '\'']);
    marks.len() < before.len() && marks.chars().next_back().is_none_or(char::is_whitespace)
}

#[derive(Deserialize)]
struct Reply {
    alternatives: Vec<String>,
}

/// The options in `agent`'s reply: the JSON object it contains, even when
/// the model wrapped it in a code fence or text. Empty and repeated options
/// are dropped.
fn parse(agent: &str, output: &str, count: usize) -> Result<Vec<String>, String> {
    let none = || format!("{agent}'s reply had no alternatives");
    let json = output
        .find('{')
        .zip(output.rfind('}'))
        .filter(|(start, end)| start < end)
        .map(|(start, end)| &output[start..=end]);
    let reply: Reply = json
        .and_then(|json| serde_json::from_str(json).ok())
        .ok_or_else(none)?;
    let mut options: Vec<String> = Vec::new();
    for option in reply.alternatives {
        let option = option.trim();
        if !option.is_empty() && !options.iter().any(|o| o == option) {
            options.push(option.to_string());
        }
    }
    options.truncate(count);
    if options.is_empty() {
        return Err(none());
    }
    Ok(options)
}

/// The whitespace before and after the selection's text, which options
/// replace without it.
fn surrounding_whitespace(selected: &str) -> (&str, &str) {
    let start = selected.len() - selected.trim_start().len();
    let end = selected.trim_end().len().max(start);
    (&selected[..start], &selected[end..])
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::AtomicBool;

    use draftmux_claude_rpc::DraftSession;
    use draftmux_opencode_rpc::ModelRef;

    use super::*;

    fn request(text: &str, selected: &str, action: Action) -> Request {
        let start = text.find(selected).unwrap();
        Request {
            target: Target::Github,
            text: text.to_string(),
            range: start..start + selected.len(),
            action,
            alternatives: draftmux_settings::DEFAULT_ALTERNATIVES,
        }
    }

    /// A call on `agent` in `cwd` with `oneshot`.
    fn launch(agent: Agent, cwd: &Path, oneshot: Box<dyn Oneshot>) -> Launch {
        Launch {
            start: Start {
                agent,
                cwd: cwd.to_path_buf(),
                config: SelectionConfig::default(),
            },
            oneshot,
            described: String::new(),
            summary: None,
            streams: agent != Agent::Opencode,
        }
    }

    /// `pi` on a draft session written to `drafts`, which a call copies,
    /// running in `drafts`.
    #[cfg(unix)]
    fn pi(pi: Command, drafts: &Path) -> Launch {
        let session_file = drafts.join("s.jsonl");
        fs::write(&session_file, "{}\n").unwrap();
        pi_on(pi, session_file, "/profile".into(), "/ext".into(), drafts)
    }

    fn pi_on(
        pi: Command,
        session_file: PathBuf,
        agent_dir: PathBuf,
        extension: PathBuf,
        cwd: &Path,
    ) -> Launch {
        let config = SelectionConfig::default();
        launch(
            Agent::Pi,
            cwd,
            Box::new(draftmux_pi_rpc::oneshot::Oneshot {
                flavor: draftmux_pi_rpc::Flavor::Pi,
                pi,
                cwd: cwd.to_path_buf(),
                session_file,
                agent_dir,
                extension,
                model: config.model,
                thinking: config.thinking,
                context_files: config.context_files,
            }),
        )
    }

    /// Claude Code as `program` on `session`, running in `cwd`.
    fn claude(
        program: PathBuf,
        env: Vec<(OsString, OsString)>,
        session: DraftSession,
        model: Option<&str>,
        cwd: &Path,
    ) -> Launch {
        let mut launch = launch(
            Agent::Claude,
            cwd,
            launch::claude(
                program,
                env,
                cwd.to_path_buf(),
                session,
                model.map(Into::into),
                None,
            ),
        );
        launch.start.config.model = model.map(Into::into);
        launch
    }

    #[test]
    fn prompt_marks_the_selection_in_the_draft() {
        let request = request(
            "Hello there.\n\n-- a dash line\n",
            "-- a dash line\n",
            Action::Instruction("make it formal".into()),
        );
        let prompt = prompt(&request).unwrap();
        assert!(prompt.starts_with("[Draftmux selection request]\n"));
        assert!(
            prompt.contains("Hello there.\n\n<<<SELECTION>>>-- a dash line\n<<<END SELECTION>>>\n")
        );
        assert!(prompt.contains("Selected passage:\n\n-- a dash line\n\nTask"));
        assert!(prompt.contains("Task for the selected passage: make it formal"));
        assert!(prompt.contains("Give 3 distinct options"));
        assert!(prompt.contains("GitHub-flavored Markdown"));
    }

    #[test]
    fn custom_actions_pass_the_prompt_unchanged() {
        let mut actions = draftmux_settings::default_selection_actions();
        actions.push(draftmux_settings::SelectionAction {
            name: "Custom".into(),
            prompt: "Keep the details.\n  Use a warmer tone.  ".into(),
        });
        for action in actions {
            let request = request(
                "Hi there",
                "there",
                Action::Instruction(action.prompt.clone()),
            );
            assert_eq!(request.action.instruction(), action.prompt);
            assert!(prompt(&request).unwrap().contains(&format!(
                "Task for the selected passage: {}\n\n",
                action.prompt
            )));
        }
    }

    #[test]
    fn syntax_matches_the_draft_prompt() {
        let extension = include_str!("../../../pi-extension/draftmux.ts");
        for &target in Target::ALL {
            let literal = format!("\"{}\"", syntax(target));
            assert!(extension.contains(&literal), "{literal}");
        }
    }

    #[test]
    fn prompt_names_slack_syntax_and_refuses_blank_or_huge_selections() {
        let mut slack = request(
            "Ship it today",
            "today",
            Action::Instruction("Shorten it".into()),
        );
        slack.target = Target::Slack;
        assert!(
            prompt(&slack)
                .unwrap()
                .contains("Markdown for a Slack message")
        );
        slack.target = Target::Plain;
        assert!(
            prompt(&slack)
                .unwrap()
                .contains("plain text, such as an email")
        );

        let blank = request("a \n b", " \n ", Action::Alternatives);
        assert!(prompt(&blank).is_err());

        let long = "word ".repeat(60_000);
        let huge = request(&long, "word", Action::Alternatives);
        assert_eq!(
            prompt(&huge).unwrap_err(),
            "The draft is too long for a selection action"
        );
    }

    #[test]
    fn parse_reads_json_inside_fences_and_text() {
        let output = "Sure!\n```json\n{\"alternatives\": [\"one\", \"two\\nlines\", \" one \", \"\", \"four\"]}\n```\n";
        assert_eq!(
            parse("pi", output, 3).unwrap(),
            ["one", "two\nlines", "four"]
        );
        assert_eq!(parse("pi", output, 1).unwrap(), ["one"]);
    }

    #[test]
    fn parse_rejects_replies_without_options() {
        for output in [
            "No JSON here",
            "{\"alternatives\": []}",
            "{\"other\": 1}",
            "} {",
        ] {
            assert_eq!(
                parse("pi", output, 3).unwrap_err(),
                "pi's reply had no alternatives"
            );
        }
    }

    #[test]
    fn whitespace_around_the_selection_is_kept() {
        assert_eq!(surrounding_whitespace("  word \n"), ("  ", " \n"));
        assert_eq!(surrounding_whitespace("word"), ("", ""));
        assert_eq!(surrounding_whitespace("   "), ("   ", ""));
    }

    /// A fake pi that records the session copy it continues, which is gone
    /// once the call returns.
    #[cfg(unix)]
    #[test]
    fn run_returns_options_and_removes_the_temp_dir() {
        let bin = tempfile::tempdir().unwrap();
        let script = bin.path().join("pi");
        fs::write(
            &script,
            r#"cat > "$0.stdin"
while [ "$1" ]; do [ "$1" = --session ] && cp "$2" "$0.session"; shift; done
echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"{\"alternatives\":[\"over here\","}}'
echo '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"alternatives\":[\"over here\",\"here\"]}"}]}}'
echo '{"type":"agent_settled","aborted":false}'"#,
        )
        .unwrap();
        let mut pi = Command::new("/bin/sh");
        pi.arg(&script);
        let drafts = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let request = request("Hi there\n", "there\n", Action::Alternatives);

        let mut previews = Vec::new();
        let options = run(
            self::pi(pi, drafts.path()),
            &request,
            parent.path(),
            None,
            &AtomicBool::new(false),
            |options| previews.push(options),
        )
        .unwrap();
        assert_eq!(options, ["over here\n", "here\n"]);
        let prompt = fs::read_to_string(bin.path().join("pi.stdin")).unwrap();
        assert!(
            prompt.contains("<<<SELECTION>>>there\n<<<END SELECTION>>>"),
            "{prompt}"
        );
        assert_eq!(previews[0], ["over here\n"]);
        assert_eq!(previews.last().unwrap(), &options);
        assert_eq!(
            fs::read_to_string(bin.path().join("pi.session")).unwrap(),
            "{}\n"
        );
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
    }

    /// A call takes the agent started ahead while the session is as it
    /// loaded it, and starts another once the session has changed.
    #[cfg(unix)]
    #[test]
    fn a_call_runs_on_the_agent_started_ahead_unless_the_session_changed() {
        let bin = tempfile::tempdir().unwrap();
        let script = bin.path().join("pi");
        fs::write(
            &script,
            r#"echo start >> "$0.starts"
cat > /dev/null
echo '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"alternatives\":[\"here\"]}"}]}}'
echo '{"type":"agent_settled","aborted":false}'"#,
        )
        .unwrap();
        let starts = || {
            fs::read_to_string(bin.path().join("pi.starts"))
                .unwrap()
                .lines()
                .count()
        };
        let session_file = bin.path().join("s.jsonl");
        fs::write(&session_file, "{}\n").unwrap();
        let backend = || {
            let mut pi = Command::new("/bin/sh");
            pi.arg(&script);
            pi_on(
                pi,
                session_file.clone(),
                "/profile".into(),
                "/ext".into(),
                bin.path(),
            )
        };
        let parent = tempfile::tempdir().unwrap();
        let request = request("Hi there", "there", Action::Alternatives);
        let call = |warm| {
            run(
                backend(),
                &request,
                parent.path(),
                warm,
                &AtomicBool::new(false),
                |_| {},
            )
        };

        let slot = Mutex::new(None);
        prestart(&slot, backend(), parent.path()).unwrap();
        // Still fits: kept rather than started again.
        prestart(&slot, backend(), parent.path()).unwrap();
        assert_eq!(call(slot.lock().unwrap().take()).unwrap(), ["here"]);
        assert_eq!(starts(), 1);

        // One started on another model doesn't fit.
        let mut other = backend();
        other.start.config.model = Some("anthropic/claude-haiku-5-5".into());
        prestart(&slot, other, parent.path()).unwrap();
        while starts() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(call(slot.lock().unwrap().take()).unwrap(), ["here"]);
        assert_eq!(starts(), 3);

        prestart(&slot, backend(), parent.path()).unwrap();
        while starts() < 4 {
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::write(&session_file, "{}\n{}\n").unwrap();
        assert_eq!(call(slot.lock().unwrap().take()).unwrap(), ["here"]);
        assert_eq!(starts(), 5, "the stale agent was replaced");
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn failed_process_retracts_complete_previews() {
        let mut pi = Command::new("/bin/sh");
        pi.args(["-c", r#"echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"{\"alternatives\":[\"preview\","}}'; exit 1"#]);
        let drafts = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let request = request("word", "word", Action::Alternatives);
        let mut previews = Vec::new();
        assert!(
            run(
                self::pi(pi, drafts.path()),
                &request,
                parent.path(),
                None,
                &AtomicBool::new(false),
                |options| previews.push(options)
            )
            .is_err()
        );
        assert_eq!(previews, [vec!["preview".to_string()], Vec::new()]);
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_reports_pi_errors() {
        let mut pi = Command::new("/bin/sh");
        pi.args(["-c", "echo 'No API key found for anthropic' >&2; exit 1"]);
        let drafts = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let request = request(
            "Hi there",
            "there",
            Action::Instruction("Shorten it".into()),
        );
        let err = run(
            self::pi(pi, drafts.path()),
            &request,
            parent.path(),
            None,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err, "No API key found for anthropic");
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
    }

    fn cursor(text: &str, at: &str, text_reply: bool) -> Request {
        let at = text.find(at).unwrap();
        Request {
            target: Target::Github,
            text: text.to_string(),
            range: at..at,
            action: Action::Continue { text: text_reply },
            alternatives: draftmux_settings::DEFAULT_ALTERNATIVES,
        }
    }

    #[test]
    fn continue_prompt_marks_the_cursor_and_asks_for_text_or_options() {
        let request = cursor("The fox jumps. It was", " jumps", true);
        let text = prompt(&request).unwrap();
        assert!(text.starts_with("[Draftmux continue request]\n"), "{text}");
        assert!(text.contains("The fox<<<CURSOR>>> jumps. It was\n"));
        assert!(text.contains("finishes the sentence the cursor is in"));
        assert!(text.contains("Reply with only the text to insert"));
        assert!(!text.contains("alternatives"));

        let options = prompt(&Request {
            alternatives: 4,
            ..cursor("Ship it", "", false)
        })
        .unwrap();
        assert!(options.contains("<<<CURSOR>>>Ship it"));
        assert!(options.contains("{\"alternatives\": [\"...\"]}"));
        assert!(options.contains("Give 4 distinct options"));

        let long = "word ".repeat(60_000);
        assert_eq!(
            prompt(&cursor(&long, "word", true)).unwrap_err(),
            "The draft is too long to continue"
        );
    }

    #[test]
    fn continuation_takes_the_first_line_without_wrappers_or_preambles() {
        let done = |reply| continuation(reply, true);
        assert_eq!(
            done(" jumps over the dog.  ").unwrap(),
            "jumps over the dog."
        );
        assert_eq!(done("\"jumps over.\"").unwrap(), "jumps over.");
        assert_eq!(done("“jumps over.”").unwrap(), "jumps over.");
        assert_eq!(done("```text\njumps over.\n```").unwrap(), "jumps over.");
        assert_eq!(done("jumps over.\n\nMore text.").unwrap(), "jumps over.");
        assert_eq!(
            done("Here's a continuation:\n\njumps over.").unwrap(),
            "jumps over."
        );
        // A quote that only starts the text belongs to it.
        assert_eq!(done("\"Hi,\" she said.").unwrap(), "\"Hi,\" she said.");
        assert_eq!(done("as follows:").unwrap(), "as follows:");
        for empty in ["", "  \n ", "```\n```", "\"\""] {
            assert_eq!(done(empty), None, "{empty:?}");
        }

        let partial = |reply| continuation(reply, false);
        assert_eq!(partial(" jumps ").unwrap(), "jumps ");
        assert_eq!(partial("\"jumps").unwrap(), "jumps");
        assert_eq!(partial("```"), None);
        assert_eq!(partial("Here's a continuation:"), None);
        assert_eq!(partial("Here's one:\njumps").unwrap(), "jumps");
    }

    #[test]
    fn join_spaces_a_continuation_from_its_neighbours() {
        let cases = [
            ("x", "jumps", None, " jumps"),
            ("one.", "Next one.", None, " Next one."),
            ("said \"hi.\"", "Next.", Some('\n'), " Next."),
            ("x ", " jumps ", None, "jumps"),
            ("", "Start.", None, "Start."),
            ("x\n", "Start.", Some('\n'), "Start."),
            ("x", ", and more", None, ", and more"),
            ("x", "'s done.", None, "'s done."),
            // Inside a word, the rest of it.
            ("ju", "mps", Some('s'), "mps"),
            ("x,", "and then", Some('t'), " and then "),
            ("x", "jumps over", Some(' '), " jumps over"),
            ("x", "jumps over", Some('.'), " jumps over"),
            ("x", "  ", Some('t'), ""),
            // Marks that open a word take it without a space; closing ones
            // are spaced from the next.
            ("- UX: **", "Task lists", None, "Task lists"),
            ("**", "Task lists", None, "Task lists"),
            ("see `", "join", None, "join"),
            ("a (", "rarely", None, "rarely"),
            ("said “", "Hi", None, "Hi"),
            ("**bold**", "and more", None, " and more"),
            ("x*", "and more", None, " and more"),
        ];
        for (before, text, after, joined) in cases {
            assert_eq!(
                join(before, text, after),
                joined,
                "{before:?} {text:?} {after:?}"
            );
        }
    }

    /// A fake pi that streams `reply` as one text delta per character.
    #[cfg(unix)]
    fn streaming_pi(dir: &Path, reply: &str) -> Command {
        let mut events = String::new();
        for c in reply.chars() {
            let delta = serde_json::json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":c.to_string()}});
            events.push_str(&format!("{delta}\n"));
        }
        let end = serde_json::json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":reply}]}});
        events.push_str(&format!(
            "{end}\n{{\"type\":\"agent_settled\",\"aborted\":false}}\n"
        ));
        fs::write(dir.join("events"), events).unwrap();
        let script = dir.join("pi");
        fs::write(
            &script,
            format!(
                "cat > \"$0.stdin\"\ncat '{}'\n",
                dir.join("events").display()
            ),
        )
        .unwrap();
        let mut pi = Command::new("/bin/sh");
        pi.arg(&script);
        pi
    }

    #[cfg(unix)]
    #[test]
    fn continuing_as_text_streams_the_continuation_spaced_to_fit() {
        let bin = tempfile::tempdir().unwrap();
        let drafts = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let request = cursor("The quick fox\n", "\n", true);
        let mut previews = Vec::new();
        let result = run(
            self::pi(streaming_pi(bin.path(), "jumps over."), drafts.path()),
            &request,
            parent.path(),
            None,
            &AtomicBool::new(false),
            |options| previews.push(options),
        )
        .unwrap();
        assert_eq!(result, [" jumps over."]);
        assert_eq!(previews.first().unwrap(), &[" j"]);
        assert_eq!(previews.last().unwrap(), &result);
        // Every preview extends the one before.
        for pair in previews.windows(2) {
            assert!(pair[1][0].starts_with(&pair[0][0]), "{pair:?}");
        }
        let prompt = fs::read_to_string(bin.path().join("pi.stdin")).unwrap();
        assert!(prompt.contains("The quick fox<<<CURSOR>>>\n"), "{prompt}");
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn continuing_with_options_spaces_each() {
        let bin = tempfile::tempdir().unwrap();
        let drafts = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let mut request = cursor("Done.", "", false);
        request.range = 5..5;
        let reply = r#"{"alternatives":["Next one.","Then this."]}"#;
        let options = run(
            self::pi(streaming_pi(bin.path(), reply), drafts.path()),
            &request,
            parent.path(),
            None,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(options, [" Next one.", " Then this."]);
    }

    #[cfg(unix)]
    #[test]
    fn claude_continues_as_text_from_a_copy_of_the_conversation() {
        let tmp = tempfile::tempdir().unwrap();
        let session = claude_session(&tmp.path().join("draft"));
        let before = fs::read(session.owned()).unwrap();
        let parent = tmp.path().join("temp");
        fs::create_dir_all(&parent).unwrap();
        let frames = r#"{"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant"}}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"jumps "}}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"over."}}}
{"type":"result","subtype":"success","is_error":false,"result":"jumps over.","stop_reason":"end_turn","terminal_reason":"completed"}"#;
        let mut request = cursor("The fox", "", true);
        request.range = 7..7;
        let mut previews = Vec::new();
        let result = run(
            claude(
                fake_claude(tmp.path(), frames, 0),
                vec![("PATH".into(), "/usr/bin:/bin".into())],
                session.clone(),
                None,
                tmp.path(),
            ),
            &request,
            &parent,
            None,
            &AtomicBool::new(false),
            |options| previews.push(options),
        )
        .unwrap();
        assert_eq!(result, [" jumps over."]);
        assert_eq!(
            previews,
            [vec![" jumps".to_string()], vec![" jumps over.".to_string()]]
        );
        let stdin = claude_prompt(tmp.path());
        assert!(
            stdin.starts_with("[Draftmux continue request]\n"),
            "{stdin}"
        );
        assert_eq!(fs::read(session.owned()).unwrap(), before);
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);

        // An empty reply is a failure, with the reason.
        let tmp = tempfile::tempdir().unwrap();
        let session = claude_session(&tmp.path().join("draft"));
        let frames = r#"{"type":"result","subtype":"success","is_error":false,"result":"```\n```","stop_reason":"end_turn","terminal_reason":"completed"}"#;
        let request = cursor("The fox", "", true);
        let err = run(
            claude(
                fake_claude(tmp.path(), frames, 0),
                vec![("PATH".into(), "/usr/bin:/bin".into())],
                session,
                None,
                tmp.path(),
            ),
            &request,
            tmp.path(),
            None,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err, "Claude Code's reply had no continuation");
    }

    /// Needs pi on `PATH` with a working default model in `~/.pi/agent`:
    /// `cargo test -j 2 -p draftmux --bin draftmux real_pi_selection -- --ignored`.
    #[test]
    #[ignore]
    fn real_pi_selection_call_leaves_the_draft_session_alone() {
        let agent_dir = std::env::var_os("PI_CODING_AGENT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join(".pi/agent"));
        let cwd = tempfile::tempdir().unwrap();
        let draft_session = tempfile::tempdir().unwrap();
        let status = Command::new("pi")
            .args(["-p", "Reply with OK and nothing else.", "--session-dir"])
            .arg(draft_session.path())
            .current_dir(cwd.path())
            .env("PI_CODING_AGENT_DIR", &agent_dir)
            .stdin(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "creating the source session");
        let session_file = fs::read_dir(draft_session.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let before = fs::read(&session_file).unwrap();

        let text = "Thanks for the detailed report! I'll take a look tomorrow.\n";
        let start = text.find("I'll").unwrap();
        let request = Request {
            target: Target::Github,
            text: text.to_string(),
            range: start..text.len(),
            // Tool calls are blocked; the model still answers in text.
            action: Action::Instruction(
                "First run `ls` with bash, then make it more casual.".into(),
            ),
            alternatives: draftmux_settings::DEFAULT_ALTERNATIVES,
        };
        let parent = tempfile::tempdir().unwrap();
        let extension = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../pi-extension/draftmux.ts"
        ));
        let started = std::time::Instant::now();
        let mut first_preview = None;
        let backend = pi_on(
            Command::new("pi"),
            session_file.clone(),
            agent_dir.clone(),
            extension.to_path_buf(),
            cwd.path(),
        );
        let options = run(
            backend,
            &request,
            parent.path(),
            None,
            &AtomicBool::new(false),
            |options| {
                if !options.is_empty() {
                    first_preview.get_or_insert(started.elapsed());
                }
                eprintln!("preview at {:?}: {options:?}", started.elapsed());
            },
        )
        .unwrap();
        eprintln!(
            "first preview: {first_preview:?}; finished at {:?}; options: {options:?}",
            started.elapsed()
        );
        assert!(first_preview.is_some());
        assert!(!options.is_empty() && options.len() <= 3);
        assert!(options.iter().all(|o| o.ends_with('\n')));

        assert_eq!(
            fs::read(&session_file).unwrap(),
            before,
            "draft session unchanged"
        );
        assert_eq!(fs::read_dir(draft_session.path()).unwrap().count(), 1);
        assert_eq!(
            fs::read_dir(parent.path()).unwrap().count(),
            0,
            "temp dir removed"
        );

        // Continuing the sentence at the cursor streams one line of text.
        let continuation = run(
            pi_on(
                Command::new("pi"),
                session_file.clone(),
                agent_dir,
                extension.to_path_buf(),
                cwd.path(),
            ),
            &continue_request(),
            parent.path(),
            None,
            &AtomicBool::new(false),
            |options| eprintln!("continuation preview: {options:?}"),
        )
        .unwrap();
        check_continuation(&continuation);
        assert_eq!(fs::read(&session_file).unwrap(), before);
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
    }

    /// A request to continue "I'll take a look" after its last word.
    fn continue_request() -> Request {
        let text = "Thanks for the detailed report! I'll take a look\n";
        let at = text.len() - 1;
        Request {
            target: Target::Github,
            text: text.to_string(),
            range: at..at,
            action: Action::Continue { text: true },
            alternatives: draftmux_settings::DEFAULT_ALTERNATIVES,
        }
    }

    fn check_continuation(options: &[String]) {
        eprintln!("continuation: {options:?}");
        let [continuation] = options else {
            panic!("one continuation: {options:?}")
        };
        assert!(continuation.starts_with(' '), "spaced from the word before");
        assert!(continuation.trim().len() > 1);
        assert!(!continuation.contains('\n'));
        assert!(!continuation.contains(CURSOR));
    }

    /// A fake `claude` (`claude.sh`) that answers `--version`, records its
    /// arguments and stdin in `args` and `stdin`, checks the conversation's
    /// copy exists while it runs, and prints `frames`.
    #[cfg(unix)]
    fn fake_claude(dir: &Path, frames: &str, status: i32) -> PathBuf {
        let script = dir.join("claude.sh");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
[ "$1" = --version ] && echo '2.1.293 (Claude Code)' && exit 0
printf '%s\n' "$@" > "{dir}/args"
cat > "{dir}/stdin"
while [ $# -gt 0 ]; do [ "$1" = --resume ] && test -f "$2" && touch "{dir}/copy-existed"; shift; done
cat <<'FRAMES'
{frames}
FRAMES
exit {status}
"#,
                dir = dir.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// The prompt the fake claude in `dir` got: the text of the one user
    /// message on its stdin.
    #[cfg(unix)]
    fn claude_prompt(dir: &Path) -> String {
        let stdin = fs::read_to_string(dir.join("stdin")).unwrap();
        let mut lines = stdin.lines();
        let message: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(lines.next(), None);
        assert_eq!(message["type"], "user");
        message["message"]["content"].as_str().unwrap().to_owned()
    }

    /// A Claude draft whose conversation is the claude-rpc fixture, adopted
    /// into `dir`.
    fn claude_session(dir: &Path) -> DraftSession {
        let session = DraftSession {
            id: "11111111-1111-4111-8111-111111111111".into(),
            dir: dir.to_path_buf(),
            config_dir: Some(dir.join("config")),
            fork_boundary: None,
            transcript: None,
        };
        fs::create_dir_all(dir).unwrap();
        fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../claude-rpc/tests/fixtures/transcripts/fork-source.jsonl"
            ),
            session.owned(),
        )
        .unwrap();
        session
    }

    #[cfg(unix)]
    fn run_claude(
        tmp: &Path,
        frames: &str,
        status: i32,
        previews: &mut Vec<Vec<String>>,
    ) -> Result<Vec<String>, String> {
        let session = claude_session(&tmp.join("draft"));
        let parent = tmp.join("temp");
        fs::create_dir_all(&parent).unwrap();
        let request = request("Hi there\n", "there\n", Action::Alternatives);
        let before = fs::read(session.owned()).unwrap();
        let backend = claude(
            fake_claude(tmp, frames, status),
            vec![("PATH".into(), "/usr/bin:/bin".into())],
            session.clone(),
            Some("haiku"),
            tmp,
        );
        let result = run(
            backend,
            &request,
            &parent,
            None,
            &AtomicBool::new(false),
            |options| previews.push(options),
        );
        assert_eq!(fs::read(session.owned()).unwrap(), before);
        assert_eq!(fs::read_dir(&session.dir).unwrap().count(), 1);
        assert_eq!(
            fs::read_dir(&parent).unwrap().count(),
            0,
            "temp dir removed"
        );
        result
    }

    #[cfg(unix)]
    #[test]
    fn claude_answers_from_a_copy_of_the_conversation() {
        let tmp = tempfile::tempdir().unwrap();
        let frames = r#"{"type":"system","subtype":"init"}
{"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant"}}}
{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"text","text":""}}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"{\"alternatives\":[\"over here\","}}}
{"type":"assistant","message":{"content":[{"type":"text","text":"{\"alternatives\":[\"over here\",\"here\"]}"}]}}
{"type":"result","subtype":"success","is_error":false,"result":"{\"alternatives\":[\"over here\",\"here\"]}","stop_reason":"end_turn","terminal_reason":"completed"}"#;
        let mut previews = Vec::new();
        let options = run_claude(tmp.path(), frames, 0, &mut previews).unwrap();
        assert_eq!(options, ["over here\n", "here\n"]);
        assert_eq!(previews[0], ["over here\n"]);
        assert_eq!(previews.last().unwrap(), &options);

        let args = fs::read_to_string(tmp.path().join("args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert!(args.starts_with(&[
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json"
        ]));
        for flag in [
            "--no-session-persistence",
            "--fork-session",
            "--strict-mcp-config",
        ] {
            assert!(args.contains(&flag), "{flag}");
        }
        let tools = args.iter().position(|a| *a == "--tools").unwrap();
        assert_eq!(args[tools + 1], "");
        let model = args.iter().position(|a| *a == "--model").unwrap();
        assert_eq!(args[model + 1], "haiku");
        assert!(tmp.path().join("copy-existed").exists());
        let stdin = claude_prompt(tmp.path());
        assert!(
            stdin.starts_with("[Draftmux selection request]\n"),
            "{stdin}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_failures_retract_previews_and_say_why() {
        // A missing login: claude reports it, then exits 1.
        let tmp = tempfile::tempdir().unwrap();
        let frames = r#"{"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant"}}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"{\"alternatives\":[\"early\","}}}
{"type":"assistant","error":"authentication_failed","message":{"content":[{"type":"text","text":"Not logged in · Please run /login"}]}}
{"type":"result","subtype":"success","is_error":true,"result":"Not logged in · Please run /login","terminal_reason":"api_error"}"#;
        let mut previews = Vec::new();
        let err = run_claude(tmp.path(), frames, 1, &mut previews).unwrap_err();
        assert!(err.contains("isn't logged in"), "{err}");
        assert_eq!(previews.first().unwrap(), &["early\n"]);
        assert!(previews.last().unwrap().is_empty());

        // A reply with nothing but thinking.
        let tmp = tempfile::tempdir().unwrap();
        let frames = r#"{"type":"user","isSynthetic":true,"message":{"content":[{"type":"text","text":"[Your previous response had no visible output.]"}]}}
{"type":"result","subtype":"success","is_error":false,"result":"","stop_reason":"end_turn","terminal_reason":"completed"}"#;
        let err = run_claude(tmp.path(), frames, 0, &mut Vec::new()).unwrap_err();
        assert_eq!(err, "Claude Code's reply had no alternatives");

        // No result before exiting.
        let tmp = tempfile::tempdir().unwrap();
        let frames = r#"{"type":"system","subtype":"init"}"#;
        let err = run_claude(tmp.path(), frames, 0, &mut Vec::new()).unwrap_err();
        assert_eq!(err, "Claude Code didn't finish the selection request");
    }

    #[cfg(unix)]
    #[test]
    fn a_claude_draft_whose_transcript_is_lost_runs_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = claude_session(&tmp.path().join("draft"));
        fs::remove_file(session.owned()).unwrap();
        session.transcript = Some(session.owned());
        let request = request("Hi there", "there", Action::Alternatives);
        let backend = claude(
            fake_claude(tmp.path(), "", 0),
            vec![("PATH".into(), "/usr/bin:/bin".into())],
            session,
            None,
            tmp.path(),
        );
        let err = run(
            backend,
            &request,
            tmp.path(),
            None,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("transcript"), "{err}");
        assert!(!tmp.path().join("args").exists(), "claude never ran");
    }

    /// Needs a logged-in Claude Code 2.1.293 or later as `claude` on `PATH`:
    /// `cargo test -j 2 -p draftmux --bin draftmux real_claude_selection -- --ignored`.
    /// Leaves no transcript behind.
    #[test]
    #[ignore]
    fn real_claude_selection_call_leaves_the_draft_session_alone() {
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let program = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("claude"))
            .find(|path| path.is_file())
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap().join("cwd");
        fs::create_dir(&cwd).unwrap();
        let mut session = claude_session(&tmp.path().join("draft"));
        // Keychain logins don't follow another config dir.
        session.config_dir = None;
        let before = fs::read(session.owned()).unwrap();

        let text = "Thanks for the detailed report! I'll take a look tomorrow.\n";
        let start = text.find("I'll").unwrap();
        let request = Request {
            target: Target::Github,
            text: text.to_string(),
            range: start..text.len(),
            action: Action::Instruction("Make it more casual.".into()),
            alternatives: draftmux_settings::DEFAULT_ALTERNATIVES,
        };
        let parent = tmp.path().join("temp");
        fs::create_dir(&parent).unwrap();
        let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let mut first_preview = false;
        let options = run(
            claude(program.clone(), env, session.clone(), Some("haiku"), &cwd),
            &request,
            &parent,
            None,
            &AtomicBool::new(false),
            |options| first_preview |= !options.is_empty(),
        )
        .unwrap();
        eprintln!("options: {options:?}");
        assert!(first_preview);
        assert!(!options.is_empty() && options.len() <= 3);
        assert!(options.iter().all(|o| o.ends_with('\n')));
        assert_eq!(fs::read(session.owned()).unwrap(), before);
        assert_eq!(fs::read_dir(&session.dir).unwrap().count(), 1);
        assert_eq!(
            fs::read_dir(&parent).unwrap().count(),
            0,
            "temp dir removed"
        );

        // Continuing the sentence at the cursor streams one line of text.
        let continuation = run(
            claude(
                program,
                std::env::vars_os().collect(),
                session.clone(),
                Some("haiku"),
                &cwd,
            ),
            &continue_request(),
            &parent,
            None,
            &AtomicBool::new(false),
            |options| eprintln!("continuation preview: {options:?}"),
        )
        .unwrap();
        check_continuation(&continuation);
        assert_eq!(fs::read(session.owned()).unwrap(), before);
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);

        // Claude Code names the project directory after the cwd; whatever it
        // made for this temporary one must hold no transcript.
        let name = cwd.to_str().unwrap().replace(['/', '.', '_'], "-");
        let project = home.join(".claude/projects").join(&name);
        if project.exists() {
            let files: Vec<_> = walk(&project);
            assert!(files.is_empty(), "left behind: {files:?}");
            let memory = project.join("memory");
            if memory.is_dir() {
                fs::remove_dir(memory).unwrap();
            }
            fs::remove_dir(&project).unwrap();
        }
    }

    /// opencode on `session`, on a server of the call's own in `cwd`.
    fn opencode(
        env: Vec<(OsString, OsString)>,
        session: &str,
        model: Option<ModelRef>,
        cwd: &Path,
    ) -> Launch {
        launch(
            Agent::Opencode,
            cwd,
            Box::new(draftmux_opencode_rpc::oneshot::Oneshot {
                server: launch::own_server(env, cwd.to_path_buf()),
                session: session.into(),
                model,
            }),
        )
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(walk(&path));
            } else {
                files.push(path);
            }
        }
        files
    }

    /// Runs a selection call on opencode, without a chat agent, through the
    /// fake server answering `generate` with `reply`. Returns the result and
    /// the requests the server got.
    #[cfg(unix)]
    fn opencode_call(request: &Request, reply: &str) -> (Result<Vec<String>, String>, String) {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        // `--version` answers as opencode 2; anything else is the server.
        let wrapper = tmp.path().join("opencode");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 'opencode v2.4.3'; exit 0; }}\nexec '{}' \"$@\"\n",
                crate::opencode::fake_server().display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let script = tmp.path().join("script");
        let answer = serde_json::json!({"data": {"text": reply}});
        fs::write(
            &script,
            format!("> POST /api/session/ses_d/generate\n< 200 {answer}\n"),
        )
        .unwrap();
        let record = tmp.path().join("record");
        let env = vec![
            (
                OsString::from("DRAFTMUX_OPENCODE"),
                wrapper.into_os_string(),
            ),
            ("FAKE_OPENCODE_SCRIPT".into(), script.into_os_string()),
            (
                "FAKE_OPENCODE_RECORD".into(),
                record.clone().into_os_string(),
            ),
        ];
        let result = run(
            opencode(env, "ses_d", None, tmp.path()),
            request,
            tmp.path(),
            None,
            &AtomicBool::new(false),
            |_| {},
        );
        let requests = fs::read_to_string(record.with_extension("requests")).unwrap_or_default();
        (result, requests)
    }

    #[cfg(unix)]
    #[test]
    fn opencode_answers_from_the_drafts_session() {
        let request = request("Hello  world  again", " world ", Action::Alternatives);
        let (result, requests) = opencode_call(
            &request,
            "```json\n{\"alternatives\": [\"there\", \"everyone\", \"there\"]}\n```",
        );
        assert_eq!(result.unwrap(), [" there ", " everyone "]);
        let generate = requests
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|line| line["path"] == "/api/session/ses_d/generate")
            .unwrap();
        let prompt = generate["body"]["prompt"].as_str().unwrap();
        assert!(
            prompt.contains(START) && prompt.contains("world"),
            "{prompt}"
        );

        let cursor = request.clone();
        let cursor = Request {
            range: 5..5,
            action: Action::Continue { text: true },
            ..cursor
        };
        let (result, _) = opencode_call(&cursor, "");
        assert_eq!(result.unwrap_err(), "opencode's reply had no continuation");
    }

    /// Against a real opencode 2 server, with `HOME` and the XDG directories
    /// in a temporary directory and the free `opencode/seaglass-alpha-free`
    /// model, which needs no credentials. Run with `DRAFTMUX_OPENCODE` set
    /// to opencode 2 and `--ignored`.
    #[test]
    #[ignore = "runs a real opencode 2 server; set DRAFTMUX_OPENCODE"]
    fn opencode_answers_on_a_real_server() {
        let program = std::env::var_os("DRAFTMUX_OPENCODE").expect("DRAFTMUX_OPENCODE");
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let mut env: Vec<(OsString, OsString)> = vec![
            ("DRAFTMUX_OPENCODE".into(), program.clone()),
            ("HOME".into(), home.clone().into()),
            ("XDG_DATA_HOME".into(), home.join("data").into()),
            ("XDG_CONFIG_HOME".into(), home.join("config").into()),
            ("XDG_STATE_HOME".into(), home.join("state").into()),
            ("XDG_CACHE_HOME".into(), home.join("cache").into()),
        ];
        if let Some(path) = std::env::var_os("PATH") {
            env.push(("PATH".into(), path));
        }
        let factory = crate::opencode::command_factory(program.into(), env.clone(), repo.clone());
        let model = draftmux_opencode_rpc::ModelRef {
            provider: "opencode".into(),
            id: "seaglass-alpha-free".into(),
            variant: None,
        };
        let session = draftmux_opencode_rpc::create_session(
            &factory,
            &repo,
            Some(&model),
            true,
            Duration::from_secs(60),
        )
        .unwrap();
        let request = request(
            "The deploy failed because the cache was stale.",
            "failed",
            Action::Alternatives,
        );
        let run_on = |model: Option<ModelRef>| {
            run(
                opencode(env.clone(), &session, model, &repo),
                &request,
                tmp.path(),
                None,
                &AtomicBool::new(false),
                |_| {},
            )
        };
        let options = run_on(None).unwrap();
        eprintln!("alternatives: {options:?}");
        assert!(!options.is_empty());

        // On a selection model. Free models come and go upstream, so the
        // first one that answers.
        let models = draftmux_opencode_rpc::models(&factory, Duration::from_secs(60)).unwrap();
        let answered = models
            .iter()
            .filter(|m| m.provider == "opencode" && m.id.ends_with("-free") && m.id != model.id)
            .find_map(|other| {
                let options = run_on(Some(ModelRef {
                    provider: other.provider.clone(),
                    id: other.id.clone(),
                    variant: None,
                }));
                eprintln!("on {}: {options:?}", other.id);
                options.ok().filter(|options| !options.is_empty())
            });
        assert!(answered.is_some(), "no other free model answered");
    }
}
