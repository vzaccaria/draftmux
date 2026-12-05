//! Complete-option previews and the result from a call's
//! [`Event`]s, whichever agent reported them.

use std::time::Instant;

use draftmux_agent::generation::{Event, Stop, Usage};

/// The most reply text a call takes.
const MAX_BYTES: usize = 1024 * 1024;

/// What the reply holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    /// Up to this many options, as JSON.
    Options(usize),
    /// Plain text to insert at the cursor, given as the only option.
    Text,
}

impl Default for Format {
    fn default() -> Self {
        Format::Options(draftmux_settings::DEFAULT_ALTERNATIVES)
    }
}

pub(super) struct Stream {
    /// The agent's name in messages.
    name: &'static str,
    format: Format,
    /// Whether to preview; an agent that answers in one piece doesn't.
    previews: bool,
    text: String,
    shown: Vec<String>,
    result: Option<Result<Vec<String>, String>>,
    settled: bool,
    /// The result is the agent's last word on the request, which says more
    /// than how its process exited.
    last_word: bool,
    /// When the first reply started, and when its first text arrived.
    replied: Option<Instant>,
    wrote: Option<Instant>,
    usage: Option<Usage>,
    /// Thinking blocks started, over every reply.
    thought: usize,
}

impl Default for Stream {
    fn default() -> Self {
        Self::new("pi", Format::default(), true)
    }
}

impl Stream {
    pub fn new(name: &'static str, format: Format, previews: bool) -> Self {
        Self {
            name,
            format,
            previews,
            text: String::new(),
            shown: Vec::new(),
            result: None,
            settled: false,
            last_word: false,
            replied: None,
            wrote: None,
            usage: None,
            thought: 0,
        }
    }

    pub fn event(
        &mut self,
        event: Event,
        preview: &mut impl FnMut(Vec<String>),
    ) -> Result<(), String> {
        match event {
            Event::Reset => self.reset(preview),
            Event::Thinking => self.thought += 1,
            Event::Text(text) => self.text(&text, preview)?,
            Event::Usage(usage) => self.usage = usage,
            Event::Reply(reply) => self.reply(reply.map(Some), preview),
            Event::Settled => self.settled = true,
            Event::Done(reply) => {
                self.reply(reply, preview);
                self.settled = true;
                self.last_word = true;
            }
        }
        Ok(())
    }

    /// When the agent's first reply started and when its text started,
    /// which tells waiting for the model from its thinking.
    pub fn timings(&self) -> (Option<Instant>, Option<Instant>) {
        (self.replied, self.wrote)
    }

    /// How many thinking blocks the replies had. Counted from their starts,
    /// since Claude Code streams no thinking text.
    pub fn thought(&self) -> usize {
        self.thought
    }

    /// The tokens of the last reply, once it has ended.
    pub fn usage(&self) -> Option<Usage> {
        self.usage
    }

    /// The error in the agent's last word on the request, if any, which says
    /// more than its exit status: Claude Code exits non-zero after reporting
    /// a failed login.
    pub fn reported_error(&self) -> Option<String> {
        match &self.result {
            Some(Err(error)) if self.last_word => Some(error.clone()),
            _ => None,
        }
    }

    /// Appends streamed text and previews the options it completes, or the
    /// text so far.
    fn text(&mut self, text: &str, preview: &mut impl FnMut(Vec<String>)) -> Result<(), String> {
        if self.text.len() + text.len() > MAX_BYTES {
            return Err(format!("{}'s selection reply was too large", self.name));
        }
        self.text.push_str(text);
        self.wrote.get_or_insert_with(Instant::now);
        let shown = match self.format {
            Format::Options(count) => completed_options(&self.text, count),
            Format::Text => super::continuation(&self.text, false).into_iter().collect(),
        };
        self.publish(shown, preview);
        Ok(())
    }

    /// A reply ended with `reply`, its text or, `None`, the text streamed.
    fn reply(
        &mut self,
        reply: Result<Option<String>, Stop>,
        preview: &mut impl FnMut(Vec<String>),
    ) {
        let name = self.name;
        let result = match reply {
            Ok(Some(text)) => self.parse(&text),
            Ok(None) => self.parse(&self.text),
            Err(Stop::Truncated) => Err(format!("{name}'s selection reply was truncated")),
            Err(Stop::Cancelled) => Err(format!("{name}'s selection request was cancelled")),
            Err(Stop::Refused) => Err(format!("{name} refused the selection request")),
            Err(Stop::Unfinished) => Err(format!("{name} couldn't finish the selection request")),
            Err(Stop::Reported(error)) => Err(error),
        };
        self.publish(result.as_ref().cloned().unwrap_or_default(), preview);
        self.result = Some(result);
    }

    /// The reply's options, or its text as the only one.
    fn parse(&self, text: &str) -> Result<Vec<String>, String> {
        let name = self.name;
        match self.format {
            Format::Options(count) => super::parse(name, text, count),
            Format::Text => super::continuation(text, true)
                .map(|text| vec![text])
                .ok_or_else(|| format!("{name}'s reply had no continuation")),
        }
    }

    fn publish(&mut self, options: Vec<String>, preview: &mut impl FnMut(Vec<String>)) {
        if self.previews && self.shown != options {
            self.shown = options.clone();
            preview(options);
        }
    }

    /// A reply starts, replacing any before it.
    fn reset(&mut self, preview: &mut impl FnMut(Vec<String>)) {
        self.replied.get_or_insert_with(Instant::now);
        self.text.clear();
        self.result = None;
        self.settled = false;
        self.last_word = false;
        self.publish(Vec::new(), preview);
    }

    pub fn finish(self) -> Result<Vec<String>, String> {
        if let Some(Err(error)) = &self.result {
            return Err(error.clone());
        }
        if !self.settled {
            return Err(format!("{} didn't finish the selection request", self.name));
        }
        match self.result {
            Some(result) => result,
            None => self.parse(""),
        }
    }
}

/// Only canonical envelopes stream. Wrapped replies still use the tolerant
/// final parser. A delimiter after the string proves the whole value arrived.
fn completed_options(text: &str, count: usize) -> Vec<String> {
    let mut rest = text;
    for token in ["{", "\"alternatives\"", ":", "["] {
        let Some(tail) = rest.trim_start().strip_prefix(token) else {
            return Vec::new();
        };
        rest = tail;
    }
    let mut options = Vec::new();
    while options.len() < count {
        let mut values =
            serde_json::Deserializer::from_str(rest.trim_start()).into_iter::<String>();
        let Some(Ok(value)) = values.next() else {
            break;
        };
        rest = rest.trim_start()[values.byte_offset()..].trim_start();
        let Some(delimiter @ (b',' | b']')) = rest.as_bytes().first().copied() else {
            break;
        };
        let option = value.trim();
        if !option.is_empty() && !options.iter().any(|o| o == option) {
            options.push(option.to_string());
        }
        if delimiter == b']' {
            break;
        }
        rest = &rest[1..];
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(stream: &mut Stream, events: Vec<Event>, updates: &mut Vec<Vec<String>>) {
        for event in events {
            stream
                .event(event, &mut |options| updates.push(options))
                .unwrap();
        }
    }

    fn text(text: &str) -> Event {
        Event::Text(text.into())
    }

    fn reply(text: &str) -> Event {
        Event::Reply(Ok(text.into()))
    }

    #[test]
    fn complete_strings_only_with_escapes_unicode_and_deduplication() {
        let json =
            r#"{"alternatives":["  "," café 🙂\n\"quote\" ","café 🙂\n\"quote\"","two","three"]}"#;
        let mut stream = Stream::default();
        let mut updates = Vec::new();
        for char in json.chars() {
            send(&mut stream, vec![text(&char.to_string())], &mut updates);
        }
        assert_eq!(updates.iter().map(Vec::len).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(updates[2], super::super::parse("pi", json, 3).unwrap());
        assert_eq!(completed_options(json, 1).len(), 1);
        for json in [
            r#"{"alternatives":["unfinished"#,
            r#"{"alternatives":["closed"  "#,
            r#"{"alternatives":["\u12"#,
        ] {
            assert!(completed_options(json, 3).is_empty());
        }
        send(&mut stream, vec![reply(json), Event::Settled], &mut updates);
        assert_eq!(stream.finish().unwrap(), updates[2]);
    }

    #[test]
    fn reset_clears_preview_and_the_reply_is_authoritative() {
        let mut stream = Stream::default();
        let mut updates = Vec::new();
        send(
            &mut stream,
            vec![
                text(r#"{"alternatives":["old","#),
                Event::Reset,
                reply("```json\n{\"alternatives\":[\"final\"]}\n```"),
                Event::Settled,
            ],
            &mut updates,
        );
        assert_eq!(
            updates,
            [vec!["old".to_string()], vec![], vec!["final".into()]]
        );
        assert_eq!(stream.finish().unwrap(), ["final"]);
    }

    #[test]
    fn rejects_stops_and_missing_settlement() {
        for stop in [Stop::Unfinished, Stop::Truncated, Stop::Cancelled] {
            let mut stream = Stream::default();
            let mut updates = Vec::new();
            send(
                &mut stream,
                vec![
                    text(r#"{"alternatives":["old","#),
                    Event::Reply(Err(stop)),
                    Event::Settled,
                ],
                &mut updates,
            );
            assert!(updates.last().unwrap().is_empty());
            assert!(stream.finish().is_err());
        }
        let mut stream = Stream::default();
        send(
            &mut stream,
            vec![reply(r#"{"alternatives":["new"]}"#)],
            &mut Vec::new(),
        );
        assert_eq!(
            stream.finish().unwrap_err(),
            "pi didn't finish the selection request"
        );
        // An aborted settlement.
        let mut stream = Stream::default();
        send(
            &mut stream,
            vec![
                reply(r#"{"alternatives":["new"]}"#),
                Event::Reply(Err(Stop::Cancelled)),
            ],
            &mut Vec::new(),
        );
        assert_eq!(
            stream.finish().unwrap_err(),
            "pi's selection request was cancelled"
        );
    }

    #[test]
    fn wrapped_output_does_not_preview_and_text_is_bounded() {
        let mut stream = Stream::default();
        let mut updates = Vec::new();
        send(
            &mut stream,
            vec![
                Event::Thinking,
                text("```json\n{\"alternatives\":[\"one\"]}"),
            ],
            &mut updates,
        );
        assert!(updates.is_empty());
        assert_eq!(stream.thought(), 1);
        let mut stream = Stream {
            text: "x".repeat(MAX_BYTES),
            ..Stream::default()
        };
        assert_eq!(
            stream.event(text("x"), &mut |_| {}).unwrap_err(),
            "pi's selection reply was too large"
        );
    }

    #[test]
    fn text_mode_previews_the_text_so_far_and_resets_retract_it() {
        let mut stream = Stream::new("pi", Format::Text, true);
        let mut updates = Vec::new();
        send(
            &mut stream,
            vec![
                text(" jumps"),
                text(" over"),
                Event::Reset,
                text("leaps."),
                reply("leaps.\n\nMore."),
                Event::Settled,
            ],
            &mut updates,
        );
        assert_eq!(
            updates,
            [
                vec!["jumps".to_string()],
                vec!["jumps over".to_string()],
                vec![],
                vec!["leaps.".to_string()],
            ]
        );
        assert_eq!(stream.finish().unwrap(), ["leaps."]);

        let mut stream = Stream::new("Claude Code", Format::Text, true);
        send(
            &mut stream,
            vec![Event::Done(Ok(Some("  ".into())))],
            &mut Vec::new(),
        );
        assert_eq!(
            stream.finish().unwrap_err(),
            "Claude Code's reply had no continuation"
        );
    }

    #[test]
    fn the_last_word_settles_and_only_its_errors_outrank_the_exit() {
        let mut stream = Stream::new("Claude Code", Format::default(), true);
        let mut updates = Vec::new();
        send(
            &mut stream,
            vec![
                text(r#"{"alternatives":["new","#),
                Event::Done(Ok(Some(r#"{"alternatives":["new","two"]}"#.into()))),
            ],
            &mut updates,
        );
        assert_eq!(updates.last().unwrap(), &["new", "two"]);
        assert_eq!(stream.reported_error(), None);
        assert_eq!(stream.finish().unwrap(), ["new", "two"]);

        let mut stream = Stream::new("Claude Code", Format::default(), true);
        send(
            &mut stream,
            vec![Event::Done(Err(Stop::Reported("Not logged in".into())))],
            &mut Vec::new(),
        );
        assert_eq!(stream.reported_error().as_deref(), Some("Not logged in"));

        let mut stream = Stream::new("Claude Code", Format::default(), true);
        send(
            &mut stream,
            vec![Event::Done(Ok(Some("no options".into())))],
            &mut Vec::new(),
        );
        assert_eq!(
            stream.reported_error().as_deref(),
            Some("Claude Code's reply had no alternatives")
        );

        // A reply's error isn't the last word: the exit status says more.
        let mut stream = Stream::default();
        send(
            &mut stream,
            vec![Event::Reply(Err(Stop::Unfinished)), Event::Settled],
            &mut Vec::new(),
        );
        assert_eq!(stream.reported_error(), None);
    }

    #[test]
    fn the_last_word_without_text_parses_the_text_streamed() {
        let mut stream = Stream::new("Antigravity", Format::default(), true);
        send(
            &mut stream,
            vec![
                Event::Reset,
                text("Let me look."),
                Event::Reset,
                text(r#"{"alternatives":["a"]}"#),
                Event::Done(Ok(None)),
            ],
            &mut Vec::new(),
        );
        assert_eq!(stream.finish().unwrap(), ["a"]);
        for (stop, error) in [
            (
                Stop::Truncated,
                "Antigravity's selection reply was truncated",
            ),
            (
                Stop::Cancelled,
                "Antigravity's selection request was cancelled",
            ),
            (Stop::Refused, "Antigravity refused the selection request"),
            (
                Stop::Unfinished,
                "Antigravity couldn't finish the selection request",
            ),
        ] {
            let mut stream = Stream::new("Antigravity", Format::default(), true);
            send(&mut stream, vec![Event::Done(Err(stop))], &mut Vec::new());
            assert_eq!(stream.finish().unwrap_err(), error);
        }
    }

    #[test]
    fn an_answer_in_one_piece_has_no_previews() {
        let mut stream = Stream::new("opencode", Format::default(), false);
        let mut updates = Vec::new();
        send(
            &mut stream,
            vec![Event::Done(Ok(Some(r#"{"alternatives":["a"]}"#.into())))],
            &mut updates,
        );
        assert!(updates.is_empty());
        assert_eq!(stream.finish().unwrap(), ["a"]);
    }
}
