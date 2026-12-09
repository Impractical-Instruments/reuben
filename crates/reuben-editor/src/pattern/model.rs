//! The pattern panel's state, apart from any frame: the buffer and the file it came from, which
//! lines a save or a send reaches, and the marks left by what the engine refused, what is not a
//! send, and what a Swap dropped.
//!
//! The engine is reached only through [`sends::Live`], so a save never holds the window: the
//! [`Live`] that decides which lines changed rides the send worker with the sends it makes, and
//! comes back with their outcomes.

use std::collections::VecDeque;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};

use reuben_api::engine::{Event, SendRefusal};
use reuben_native::live::PatternLine;
use reuben_native::live::{parse_pattern_file, pattern_entry, Entry, Live, Notice, Outcome};

use super::file;
use crate::sends;

/// What a save sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Every line whose text differs from what its address last queued, or whose last send was
    /// refused.
    Changed,
    /// The line at this 1-based number, whatever it last sent.
    Line(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkKind {
    Refused,
    Malformed,
    Dropped,
}

/// A problem shown on one line of the buffer. It stays until that line is edited, or until the
/// line is next accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    /// 0-based.
    pub line: usize,
    /// Bytes of that line.
    pub span: Range<usize>,
    pub message: String,
    pub kind: MarkKind,
}

/// The pattern file open in the panel.
pub struct PatternModel {
    path: Option<PathBuf>,
    buffer: String,
    /// The file's text as last read or written.
    saved: String,
    marks: Vec<Mark>,
    status: Option<String>,
    /// What the last send to land queued, one line each.
    queued: Vec<String>,
    /// `None` while it rides a send to the worker and back.
    live: Option<Live>,
    /// The text the last send to land was made from, which the lines [`Live`] names are lines of.
    sent_from: String,
    /// Saves made while a send was out, each with the text it saved.
    waiting: VecDeque<(Ask, String)>,
    /// Events heard while a send was out, for [`Live`] once it is back.
    heard: Vec<Event>,
    /// Each file opened gets a channel of its own, so a send made for one that lands after another
    /// opened goes nowhere.
    tx: Sender<Landing>,
    rx: Receiver<Landing>,
}

/// A send that came back.
struct Landing {
    live: Live,
    source: String,
    outcomes: Vec<Outcome>,
}

/// A send on its way: it lands when dropped, so its [`Live`] comes back even from a worker that
/// closed before running it.
struct Flight {
    live: Option<Live>,
    source: String,
    outcomes: Vec<Outcome>,
    tx: Sender<Landing>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        if let Some(live) = self.live.take() {
            let _ = self.tx.send(Landing {
                live,
                source: std::mem::take(&mut self.source),
                outcomes: std::mem::take(&mut self.outcomes),
            });
        }
    }
}

const NOT_RUNNING: &str = "the engine is not running, so nothing is sent";

impl Default for PatternModel {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            path: None,
            buffer: String::new(),
            saved: String::new(),
            marks: Vec::new(),
            status: None,
            queued: Vec::new(),
            live: Some(Live::new("")),
            sent_from: String::new(),
            waiting: VecDeque::new(),
            heard: Vec::new(),
            tx,
            rx,
        }
    }
}

impl PatternModel {
    /// Read the file at `path` into the buffer, in place of whatever was open. Nothing changes
    /// when it cannot be read.
    pub fn open(&mut self, path: PathBuf) -> std::io::Result<()> {
        let text = file::read(&path)?;
        self.start(path, text);
        Ok(())
    }

    /// Make an empty file at `path`, replacing one that is there, and open it.
    pub fn create(&mut self, path: PathBuf) -> std::io::Result<()> {
        file::write(&path, "")?;
        self.start(path, String::new());
        Ok(())
    }

    /// Open nothing.
    pub fn close(&mut self) {
        *self = Self::default();
    }

    fn start(&mut self, path: PathBuf, text: String) {
        let live = Live::new(path.display().to_string());
        *self = Self {
            path: Some(path),
            buffer: text.clone(),
            saved: text,
            live: Some(live),
            ..Self::default()
        };
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    /// The buffer to type into. Call [`edited`](Self::edited) after it changes.
    pub fn buffer_mut(&mut self) -> &mut String {
        &mut self.buffer
    }

    /// The buffer changed from `before`: a line that changed loses its marks, and the others move
    /// with their lines.
    pub fn edited(&mut self, before: &str) {
        let moved = moved(before, &self.buffer);
        self.marks.retain_mut(|mark| match moved(mark.line) {
            Some(line) => {
                mark.line = line;
                true
            }
            None => false,
        });
    }

    /// Whether the buffer differs from the file as last saved.
    pub fn dirty(&self) -> bool {
        self.path.is_some() && self.buffer != self.saved
    }

    pub fn marks(&self) -> &[Mark] {
        &self.marks
    }

    /// Why the last save did not write or send all it was asked to, if it did not.
    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    pub fn queued(&self) -> &[String] {
        &self.queued
    }

    /// Write the buffer to the file byte for byte, then send what `ask` asks for through `sender`,
    /// or say that nothing is sent when there is no engine. Never waits on the engine: a send to
    /// a worker lands on a later [`poll`](Self::poll).
    pub fn save(&mut self, ask: Ask, sender: Option<&sends::Live>) {
        let Some(path) = &self.path else {
            return;
        };
        if let Err(e) = file::write(path, &self.buffer) {
            self.status = Some(format!("not saved: {e}"));
            return;
        }
        self.saved = self.buffer.clone();
        self.status = None;
        match ask {
            Ask::Changed => {
                self.marks.retain(|m| m.kind != MarkKind::Malformed);
                for entry in parse_pattern_file(&self.saved) {
                    if let Entry::Malformed {
                        line,
                        column,
                        message,
                    } = entry
                    {
                        self.malformed(line, column, message);
                    }
                }
            }
            Ask::Line(line) => {
                if let Err((column, message)) = pattern_entry(&self.saved, line) {
                    self.malformed(line, column, message);
                    return;
                }
            }
        }
        self.waiting.push_back((ask, self.saved.clone()));
        self.poll(sender);
    }

    /// Take in the sends that landed, and send what waits on them through `sender`.
    pub fn poll(&mut self, sender: Option<&sends::Live>) {
        loop {
            while let Ok(landing) = self.rx.try_recv() {
                self.land(landing);
            }
            if self.live.is_none() || self.waiting.is_empty() {
                return;
            }
            let Some(sender) = sender else {
                self.status = Some(NOT_RUNNING.to_string());
                self.waiting.clear();
                return;
            };
            let (ask, source) = self.waiting.pop_front().expect("not empty");
            let flight = Flight {
                live: self.live.take(),
                source,
                outcomes: Vec::new(),
                tx: self.tx.clone(),
            };
            sender.run(Box::new(move |channel| {
                let mut flight = flight;
                let live = flight
                    .live
                    .as_mut()
                    .expect("a flight holds its Live until it lands");
                flight.outcomes = match ask {
                    Ask::Changed => live.send_changed(&flight.source, channel),
                    Ask::Line(line) => vec![live.send_line(&flight.source, line, channel)],
                };
                !(flight.outcomes.iter()).any(|o| matches!(o, Outcome::Unanswered(_)))
            }));
        }
    }

    /// Take in one of the engine's events.
    pub fn hear(&mut self, event: &Event) {
        match &mut self.live {
            Some(live) => {
                let notices = live.hear(event);
                self.noticed(notices);
            }
            None => self.heard.push(event.clone()),
        }
    }

    fn land(&mut self, landing: Landing) {
        self.live = Some(landing.live);
        let moved = moved(&landing.source, &self.buffer);
        self.queued.clear();
        for outcome in landing.outcomes {
            match outcome {
                Outcome::Queued { line, .. } => {
                    let at = moved(line.line - 1);
                    if let Some(at) = at {
                        self.marks.retain(|m| m.line != at);
                    }
                    let shown = at.map_or(line.line, |at| at + 1);
                    (self.queued).push(format!("queued {} (line {shown})", line.address));
                }
                Outcome::Refused { line, refusal } => {
                    if let Some(at) = moved(line.line - 1) {
                        let span = refused_span(line_of(&self.buffer, at), &line, &refusal);
                        self.mark(at, span, refusal.error, MarkKind::Refused);
                    }
                }
                // Marked when saved, from the same rule.
                Outcome::Malformed { .. } => {}
                Outcome::Unanswered(why) => self.status = Some(why),
            }
        }
        self.sent_from = landing.source;
        for event in std::mem::take(&mut self.heard) {
            self.hear(&event);
        }
    }

    fn noticed(&mut self, notices: Vec<Notice>) {
        let moved = moved(&self.sent_from, &self.buffer);
        for notice in notices {
            let Notice::Dropped { line, column, .. } = notice else {
                continue;
            };
            let Some(at) = moved(line - 1) else {
                continue;
            };
            let text = line_of(&self.buffer, at);
            let start = byte_at(text, column);
            let span = widened(text, start..text.trim_end().len().max(start));
            let message = "dropped by a Swap: the instrument changed; save to send it again";
            self.mark(at, span, message.to_string(), MarkKind::Dropped);
        }
    }

    /// Mark the 1-based `line` of the buffer as not a send, at 1-based `column`.
    fn malformed(&mut self, line: usize, column: usize, message: String) {
        let at = line - 1;
        let text = line_of(&self.buffer, at);
        let span = if skipped(text) {
            let start = text.len() - text.trim_start().len();
            start..text.trim_end().len().max(start)
        } else {
            let start = byte_at(text, column);
            let word = text[start..].find(char::is_whitespace);
            start..start + word.unwrap_or(text.len() - start)
        };
        let span = widened(text, span);
        self.mark(at, span, message, MarkKind::Malformed);
    }

    /// Mark `span` of line `at` in place of whatever marked it.
    fn mark(&mut self, at: usize, span: Range<usize>, message: String, kind: MarkKind) {
        self.marks.retain(|m| m.line != at);
        self.marks.push(Mark {
            line: at,
            span,
            message,
            kind,
        });
        self.marks.sort_by_key(|m| m.line);
    }
}

/// Whether a line is blank or a `#` comment, which a save skips.
fn skipped(text: &str) -> bool {
    let body = text.trim();
    body.is_empty() || body.starts_with('#')
}

/// The 0-based line `at` of `text`, without the line end.
pub fn line_of(text: &str, at: usize) -> &str {
    let line = text.split('\n').nth(at).unwrap_or_default();
    line.strip_suffix('\r').unwrap_or(line)
}

/// Where each 0-based line of `before` is in `after`, or `None` for a line that changed. Lines the
/// two share at their start and their end keep their place; every line between changed.
pub fn moved(before: &str, after: &str) -> impl Fn(usize) -> Option<usize> + use<> {
    let old: Vec<&str> = before.split('\n').collect();
    let new: Vec<&str> = after.split('\n').collect();
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = (old.iter().rev().zip(new.iter().rev()))
        .take(old.len().min(new.len()) - head)
        .take_while(|(a, b)| a == b)
        .count();
    let (old_tail, new_tail) = (old.len() - tail, new.len() - tail);
    let old_len = old.len();
    move |line| match line {
        _ if line < head => Some(line),
        _ if line >= old_tail && line < old_len => Some(line - old_tail + new_tail),
        _ => None,
    }
}

/// The byte where 1-based character `column` of `text` starts, or its end.
fn byte_at(text: &str, column: usize) -> usize {
    (text.char_indices().nth(column.saturating_sub(1))).map_or(text.len(), |(i, _)| i)
}

fn floor(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// `span` at least one character wide where `text` has one to give, so an underline shows.
fn widened(text: &str, span: Range<usize>) -> Range<usize> {
    if span.start < span.end {
        return span;
    }
    let at = span.start;
    match (text[at..].chars().next(), text[..at].chars().next_back()) {
        (Some(c), _) => at..at + c.len_utf8(),
        (None, Some(c)) => at - c.len_utf8()..at,
        (None, None) => at..at,
    }
}

/// Where in `text`, the line `line` was sent from, `refusal` falls: the span it names of the
/// pattern text, or the address when it refused the message as a whole.
fn refused_span(text: &str, line: &PatternLine, refusal: &SendRefusal) -> Range<usize> {
    if refusal.text.is_empty() && refusal.start == refusal.end {
        let start = byte_at(text, line.address_column);
        return start..floor(text, start + line.address.len());
    }
    let start = byte_at(text, line.column);
    let end = floor(text, start + line.text.len());
    let at = |offset: usize| floor(text, (start + refusal.offset + offset).min(end));
    widened(
        text,
        at(refusal.start)..at(refusal.end).max(at(refusal.start)),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use reuben_api::engine::{Channel, ControlArg, Request, Response, Transport};

    use super::*;
    use crate::sends::Sends;

    /// An engine that refuses any text holding `bad` at that word, queues the rest, and keeps
    /// each (address, text) it queued. While `held`, each exchange waits.
    #[derive(Debug, Default)]
    struct Fake {
        taken: Mutex<Vec<(String, String)>>,
        held: AtomicBool,
    }

    #[derive(Debug)]
    struct FakeLink(Arc<Fake>);

    impl Transport for FakeLink {
        fn round_trip(&self, line: &str, _: Duration) -> std::io::Result<String> {
            while self.0.held.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let messages = match serde_json::from_str(line) {
                Ok(Request::Send { messages }) => messages,
                Ok(Request::Ping) => return Ok(Response::Pong(Default::default()).to_ndjson()),
                _ => panic!("not a send: {line}"),
            };
            let m = &messages[0];
            let [ControlArg::Str(text)] = m.args.as_slice() else {
                panic!("not one string: {line}");
            };
            if let Some(at) = text.find("bad") {
                return Ok(Response::SendRefused(SendRefusal {
                    message: 0,
                    address: m.address.clone(),
                    text: text.clone(),
                    offset: 0,
                    start: at,
                    end: at + 3,
                    error: "unknown word 'bad'".to_string(),
                })
                .to_ndjson());
            }
            let taken = (m.address.clone(), text.clone());
            self.0.taken.lock().unwrap().push(taken);
            Ok(Response::Sent.to_ndjson())
        }

        fn endpoint(&self) -> &str {
            "fake"
        }
    }

    fn fake() -> (Arc<Fake>, sends::Live) {
        let engine = Arc::new(Fake::default());
        let live = sends::Live::Now(Channel::new(FakeLink(Arc::clone(&engine))));
        (engine, live)
    }

    fn taken(engine: &Fake) -> Vec<(String, String)> {
        std::mem::take(&mut *engine.taken.lock().unwrap())
    }

    fn sent(address: &str, text: &str) -> (String, String) {
        (address.to_string(), text.to_string())
    }

    /// A directory of its own under the system temp directory, removed on drop.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "reuben_editor_pattern_{name}_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create the directory");
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A model open on a file in `dir` that holds `text`.
    fn opened(dir: &Dir, text: &str) -> (PatternModel, PathBuf) {
        let path = dir.0.join("p.rpat");
        std::fs::write(&path, text).expect("seed the file");
        let mut model = PatternModel::default();
        model.open(path.clone()).expect("open");
        assert_eq!(model.buffer(), text);
        (model, path)
    }

    /// Replace the buffer with `text`, as typing it would.
    fn type_over(model: &mut PatternModel, text: &str) {
        let before = model.buffer().to_string();
        *model.buffer_mut() = text.to_string();
        model.edited(&before);
    }

    fn mark(line: usize, span: Range<usize>, kind: MarkKind) -> (usize, Range<usize>, MarkKind) {
        (line, span, kind)
    }

    fn marks(model: &PatternModel) -> Vec<(usize, Range<usize>, MarkKind)> {
        (model.marks().iter())
            .map(|m| (m.line, m.span.clone(), m.kind))
            .collect()
    }

    #[test]
    fn a_save_writes_the_buffer_byte_for_byte_and_sends_what_changed() {
        let dir = Dir::new("bytes");
        let (engine, live) = fake();
        let (mut model, path) = opened(&dir, "/a 1\n");
        assert!(!model.dirty());

        let typed = "# drums\r\n/a  1\t \n/b [0 1]*2\n\n";
        type_over(&mut model, typed);
        assert!(model.dirty());
        model.save(Ask::Changed, Some(&live));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), typed);
        assert!(!model.dirty());
        assert_eq!(taken(&engine), [sent("/a", "1"), sent("/b", "[0 1]*2")]);
        assert_eq!(model.queued(), ["queued /a (line 2)", "queued /b (line 3)"]);

        type_over(&mut model, "# drums\r\n/a  1\t \n/b [0 1]*3\n\n");
        model.save(Ask::Changed, Some(&live));
        assert_eq!(
            taken(&engine),
            [sent("/b", "[0 1]*3")],
            "an unchanged line is not sent again"
        );
    }

    #[test]
    fn a_refused_line_is_marked_at_its_span_until_that_line_is_edited() {
        let dir = Dir::new("refused");
        let (_, live) = fake();
        let (mut model, _) = opened(&dir, "");
        type_over(&mut model, "/a 1\n  /b 0 bad 1\n/c 2\n");
        model.save(Ask::Changed, Some(&live));
        assert_eq!(marks(&model), [mark(1, 7..10, MarkKind::Refused)]);
        assert_eq!(model.marks()[0].message, "unknown word 'bad'");

        type_over(&mut model, "/z 9\n/a 1\n  /b 0 bad 1\n/c 2\n");
        assert_eq!(
            marks(&model),
            [mark(2, 7..10, MarkKind::Refused)],
            "a line inserted above moves the mark with its line"
        );
        type_over(&mut model, "/z 9\n/a 1\n  /b 0 bad 1\n/c 22\n");
        assert_eq!(marks(&model).len(), 1, "editing another line keeps it");
        type_over(&mut model, "/z 9\n/a 1\n  /b 0 bad 12\n/c 22\n");
        assert_eq!(marks(&model), [], "editing the line clears it");
    }

    #[test]
    fn a_refused_line_stays_marked_until_it_is_next_accepted() {
        let dir = Dir::new("accepted");
        let (engine, live) = fake();
        let (mut model, _) = opened(&dir, "/a bad\n/b 1\n");
        model.save(Ask::Changed, Some(&live));
        assert_eq!(marks(&model), [mark(0, 3..6, MarkKind::Refused)]);
        taken(&engine);

        type_over(&mut model, "/a bad\n/b 2\n");
        model.save(Ask::Changed, Some(&live));
        assert_eq!(
            marks(&model),
            [mark(0, 3..6, MarkKind::Refused)],
            "still refused, so still marked"
        );
        assert_eq!(taken(&engine), [sent("/b", "2")]);

        type_over(&mut model, "/a ok\n/b 2\n");
        model.save(Ask::Changed, Some(&live));
        assert_eq!(marks(&model), []);
        assert_eq!(taken(&engine), [sent("/a", "ok")]);
    }

    #[test]
    fn a_malformed_line_is_marked_on_save_not_while_typing() {
        let dir = Dir::new("malformed");
        let (engine, live) = fake();
        let (mut model, _) = opened(&dir, "");
        type_over(&mut model, "drums bd\n/a 1\n/a 2\n");
        assert_eq!(marks(&model), [], "no feedback while typing");
        model.save(Ask::Changed, Some(&live));
        assert_eq!(
            marks(&model),
            [
                mark(0, 0..5, MarkKind::Malformed),
                mark(2, 0..2, MarkKind::Malformed),
            ]
        );
        assert_eq!(model.marks()[1].message, "`/a` is already set on line 2");
        assert_eq!(taken(&engine), [sent("/a", "1")]);
    }

    #[test]
    fn sending_the_caret_line_sends_it_alone() {
        let dir = Dir::new("line");
        let (engine, live) = fake();
        let (mut model, path) = opened(&dir, "");
        type_over(&mut model, "/a 1\n/b bad\n# note\n");
        model.save(Ask::Line(1), Some(&live));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "/a 1\n/b bad\n# note\n"
        );
        assert_eq!(taken(&engine), [sent("/a", "1")]);
        assert_eq!(marks(&model), [], "the refused line below was not sent");

        model.save(Ask::Line(3), Some(&live));
        assert_eq!(
            marks(&model),
            [mark(2, 0..6, MarkKind::Malformed)],
            "a comment is not a send"
        );
        assert_eq!(model.marks()[0].message, "line 3 is a comment, not a send");

        model.save(Ask::Changed, Some(&live));
        assert_eq!(
            marks(&model),
            [mark(1, 3..6, MarkKind::Refused)],
            "the save after it sends only what the line send did not"
        );
        assert_eq!(taken(&engine), []);
    }

    #[test]
    fn a_send_a_swap_dropped_is_marked_and_sent_on_the_next_save() {
        let dir = Dir::new("dropped");
        let (engine, live) = fake();
        let (mut model, _) = opened(&dir, "/a 1\n/b 2\n");
        model.save(Ask::Changed, Some(&live));
        taken(&engine);
        model.hear(&Event::SendsDropped {
            addresses: vec!["/b".to_string()],
        });
        assert_eq!(marks(&model), [mark(1, 3..4, MarkKind::Dropped)]);
        assert!(model.marks()[0].message.contains("dropped by a Swap"));

        model.save(Ask::Changed, Some(&live));
        assert_eq!(taken(&engine), [sent("/b", "2")]);
        assert_eq!(marks(&model), [], "accepted again");
    }

    #[test]
    fn a_send_dropped_after_a_line_send_is_marked_at_its_own_line() {
        let dir = Dir::new("dropped_after_line");
        let (_, live) = fake();
        let (mut model, _) = opened(&dir, "/a 1\n/b 2\n/c 3\n");
        model.save(Ask::Changed, Some(&live));
        type_over(&mut model, "/z 0\n/a 1\n/b 2\n/c 3\n");
        model.save(Ask::Line(2), Some(&live));
        model.hear(&Event::SendsDropped {
            addresses: vec!["/c".to_string()],
        });
        assert_eq!(marks(&model), [mark(3, 3..4, MarkKind::Dropped)]);
    }

    #[test]
    fn with_no_engine_a_save_still_writes_and_says_nothing_was_sent() {
        let dir = Dir::new("no_engine");
        let (engine, live) = fake();
        let (mut model, path) = opened(&dir, "");
        type_over(&mut model, "/a 1\noops\n");
        model.save(Ask::Changed, None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "/a 1\noops\n");
        assert_eq!(marks(&model), [mark(1, 0..4, MarkKind::Malformed)]);
        assert!(model.status().is_some_and(|s| s.contains("not running")));

        model.save(Ask::Changed, Some(&live));
        assert_eq!(taken(&engine), [sent("/a", "1")], "the next save sends it");
        assert_eq!(model.status(), None);
    }

    #[test]
    fn a_save_to_a_stalled_engine_returns_at_once_and_lands_on_a_later_poll() {
        let dir = Dir::new("stalled");
        let engine = Arc::new(Fake::default());
        engine.held.store(true, Ordering::Release);
        let sends = Sends::start(Channel::new(FakeLink(Arc::clone(&engine))), || {});
        let live = sends.live();
        let (mut model, _) = opened(&dir, "");

        type_over(&mut model, "/a bad\n");
        let started = Instant::now();
        model.save(Ask::Changed, Some(&live));
        type_over(&mut model, "/a bad\n/b 1\n");
        model.save(Ask::Changed, Some(&live));
        model.hear(&Event::Opened {
            name: "x".to_string(),
            hash: "h".to_string(),
        });
        model.poll(Some(&live));
        assert!(
            started.elapsed() < crate::sends::RETURNS_AT_ONCE,
            "a save waited"
        );
        assert_eq!(marks(&model), []);

        type_over(&mut model, "/z 0\n/a bad\n/b 1\n");
        engine.held.store(false, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(5);
        while taken(&engine).is_empty() {
            assert!(Instant::now() < deadline, "the second save never landed");
            model.poll(Some(&live));
            std::thread::sleep(Duration::from_millis(1));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while model.queued().is_empty() {
            assert!(Instant::now() < deadline, "never heard of it");
            model.poll(Some(&live));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            marks(&model),
            [mark(1, 3..6, MarkKind::Refused)],
            "marked on its line as the buffer has it now"
        );
    }

    #[test]
    fn a_send_that_lands_after_another_file_opened_is_let_go() {
        let dir = Dir::new("reopened");
        let engine = Arc::new(Fake::default());
        engine.held.store(true, Ordering::Release);
        let sends = Sends::start(Channel::new(FakeLink(Arc::clone(&engine))), || {});
        let live = sends.live();
        let (mut model, _) = opened(&dir, "/a bad\n");
        model.save(Ask::Changed, Some(&live));
        let other = dir.0.join("q.rpat");
        std::fs::write(&other, "/b bad\n").expect("seed");
        model.open(other).expect("open");
        engine.held.store(false, Ordering::Release);
        model.save(Ask::Changed, Some(&live));
        let deadline = Instant::now() + Duration::from_secs(5);
        while model.marks().is_empty() {
            assert!(
                Instant::now() < deadline,
                "the second file's save never landed"
            );
            model.poll(Some(&live));
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(20));
        model.poll(Some(&live));
        assert_eq!(
            marks(&model),
            [mark(0, 3..6, MarkKind::Refused)],
            "only the open file's refusal is marked"
        );
        assert_eq!(model.marks()[0].line, 0);
    }
}
