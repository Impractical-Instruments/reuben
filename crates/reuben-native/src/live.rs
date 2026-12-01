//! The text-editor clients: `reuben send` sends one string to an input that compiles its text, and
//! `reuben live` sends a pattern file's lines each time it is saved. Both reach the running
//! `reuben play` through the engine channel's `send` verb and nothing else.
//!
//! Every problem prints as `<file>:<line>:<col>: error: <message>`, 1-based, the column counted in
//! characters, followed by the refused text with its span marked: the one shape VS Code problem
//! matchers, Vim's `errorformat` and Emacs's compilation mode all read.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use notify::{EventKind, RecursiveMode, Watcher};
use reuben_api::engine::{
    Channel, ChannelError, ControlArg, ControlMessage, Event, SendOutcome, SendRefusal,
};

/// The read budget for a `send`: it queues and compiles one line of text, and answers at once.
pub const SEND_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the pattern file must go untouched before it is read. One save is several events — a
/// temporary file, a rename, sometimes a truncate before the bytes.
const QUIET: Duration = Duration::from_millis(50);

/// The longest a save waits to be read while later touches keep arriving.
const LONGEST_WAIT: Duration = Duration::from_millis(500);

/// Send `text` to `address` as one string.
pub fn send_text(
    channel: &Channel,
    address: &str,
    text: &str,
) -> Result<SendOutcome, ChannelError> {
    channel.send(vec![ControlMessage {
        address: address.to_string(),
        args: vec![ControlArg::Str(text.to_string())],
    }])
}

/// The 0-based line and character column of byte `at` in `text`, moved back onto a `char`
/// boundary.
fn locate(text: &str, at: usize) -> (usize, usize) {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let before = &text[..at];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    (
        before.matches('\n').count(),
        before[line_start..].chars().count(),
    )
}

/// The report of `refusal` of `text`, whose first character sits at 1-based `line` and `column` of
/// `file`, and whose address starts at `address_column` of that line: the location line, then the
/// refused text with its span marked. A refusal of the message as a whole, which marks no span of
/// its text, is located at the address.
pub fn refusal_report(
    file: &str,
    line: usize,
    address_column: usize,
    column: usize,
    text: &str,
    refusal: &SendRefusal,
) -> String {
    if refusal.text.is_empty() && refusal.start == refusal.end {
        return format!("{file}:{line}:{address_column}: error: {}", refusal.error);
    }
    let (down, across) = locate(text, refusal.offset + refusal.start);
    let column = if down == 0 {
        column + across
    } else {
        across + 1
    };
    let mut report = format!("{file}:{}:{column}: error: {}", line + down, refusal.error);
    if !refusal.text.is_empty() {
        report.push('\n');
        report.push_str(&refusal.marked());
    }
    report
}

/// One line of a pattern file to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternLine {
    /// 1-based.
    pub line: usize,
    /// 1-based, in characters: where the address starts.
    pub address_column: usize,
    /// 1-based, in characters: where the text starts.
    pub column: usize,
    pub address: String,
    pub text: String,
}

/// What one non-blank, non-comment line of a pattern file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Send(PatternLine),
    /// A line that is not an address, whitespace, then text; or one naming an address an earlier
    /// line already sets, which would make "changed since its last send" mean two things.
    Malformed {
        line: usize,
        column: usize,
        message: String,
    },
}

/// Why a raw line of a pattern file is not a send, if it is not: the one rule for what is skipped.
fn skipped(raw: &str) -> Option<&'static str> {
    let body = raw.trim();
    if body.is_empty() {
        Some("blank")
    } else if body.starts_with('#') {
        Some("a comment")
    } else {
        None
    }
}

/// What the line at 1-based `line` says on its own, or `None` if it is skipped. Whether an earlier
/// line already set its address is [`parse_pattern_file`]'s to say.
fn parse_line(line: usize, raw: &str) -> Option<Entry> {
    if skipped(raw).is_some() {
        return None;
    }
    let content = raw.trim_end();
    let body = content.trim_start();
    let lead = content.len() - body.len();
    let column_at = |byte: usize| content[..byte].chars().count() + 1;
    let address_end = body.find(char::is_whitespace).unwrap_or(body.len());
    let address = &body[..address_end];
    if !address.starts_with('/') {
        return Some(Entry::Malformed {
            line,
            column: column_at(lead),
            message: format!("expected an address starting with `/`, found `{address}`"),
        });
    }
    let rest = &body[address_end..];
    let text = rest.trim_start();
    let text_start = lead + address_end + (rest.len() - text.len());
    if text.is_empty() {
        return Some(Entry::Malformed {
            line,
            column: column_at(text_start),
            message: format!("expected a pattern after `{address}`"),
        });
    }
    Some(Entry::Send(PatternLine {
        line,
        address_column: column_at(lead),
        column: column_at(text_start),
        address: address.to_string(),
        text: text.to_string(),
    }))
}

/// The entries of a pattern file: one per line that is neither blank nor a `#` comment, in order.
/// Trailing whitespace is not part of a line's text.
pub fn parse_pattern_file(source: &str) -> Vec<Entry> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut entries = Vec::new();
    for (i, raw) in source.lines().enumerate() {
        let line = i + 1;
        let Some(entry) = parse_line(line, raw) else {
            continue;
        };
        let Entry::Send(l) = entry else {
            entries.push(entry);
            continue;
        };
        if let Some(first) = seen.get(&l.address) {
            entries.push(Entry::Malformed {
                line,
                column: raw.chars().count() - raw.trim_start().chars().count() + 1,
                message: format!("`{}` is already set on line {first}", l.address),
            });
            continue;
        }
        seen.insert(l.address.clone(), line);
        entries.push(Entry::Send(l));
    }
    entries
}

/// The send on 1-based `line` of a pattern file, parsed as `reuben live` parses it, or the
/// 1-based column and message of why that line is not one. An address another line also sets is no
/// concern of this line's.
pub fn pattern_entry(source: &str, line: usize) -> Result<PatternLine, (usize, String)> {
    let Some(raw) = source.lines().nth(line.wrapping_sub(1)) else {
        return Err((1, format!("the file has {} lines", source.lines().count())));
    };
    match parse_line(line, raw) {
        Some(Entry::Send(l)) => Ok(l),
        Some(Entry::Malformed {
            column, message, ..
        }) => Err((column, message)),
        None => {
            let what = skipped(raw).unwrap_or("not a send");
            Err((1, format!("line {line} is {what}, not a send")))
        }
    }
}

/// [`pattern_entry`], with why the line is not a send as a `<file>:<line>:<col>: error: …` report.
pub fn pattern_line(file: &str, source: &str, line: usize) -> Result<PatternLine, String> {
    pattern_entry(source, line)
        .map_err(|(column, message)| format!("{file}:{line}:{column}: error: {message}"))
}

/// What became of one line of a pattern file that a save or a send reached.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The engine queued the line's text. `fixed` when the address's previous send was refused.
    Queued { line: PatternLine, fixed: bool },
    /// The engine refused the line's text, and its address plays what it played.
    Refused {
        line: PatternLine,
        refusal: SendRefusal,
    },
    /// The line is not a send. See [`Entry::Malformed`].
    Malformed {
        line: usize,
        column: usize,
        message: String,
    },
    /// The engine stopped answering. Nothing after this was sent; the next save sends it.
    Unanswered(String),
}

/// What one of the engine's events means for a pattern file's sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// A Swap dropped the send of the line at 1-based `line` and `column`; it is sent again on the
    /// next save.
    Dropped {
        address: String,
        line: usize,
        column: usize,
    },
    /// An edit reset the live value `address` held; it is sent again on the next save.
    Reset { address: String },
    /// `name` was opened in place of what the sends were made to; every line is sent on the next
    /// save.
    Reopened { name: String },
    /// The instrument the sends were made to was closed; every line is sent on the next save.
    Closed,
}

/// What `reuben live` remembers between saves of one pattern file.
#[derive(Debug)]
pub struct Live {
    /// The file as the user named it, the spelling every report uses.
    file: String,
    /// Each address's text the engine last queued.
    sent: BTreeMap<String, String>,
    /// The addresses whose last send was refused.
    failing: BTreeSet<String>,
    /// Where each address sits in the file as last read.
    at: BTreeMap<String, (usize, usize)>,
}

impl Live {
    pub fn new(file: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            sent: BTreeMap::new(),
            failing: BTreeSet::new(),
            at: BTreeMap::new(),
        }
    }

    /// Send each line of `source` whose text differs from what its address last queued, or whose
    /// last send was refused, one `send` per line, and say what became of each line it reached, in
    /// order. A refused line leaves its address playing what it played. An engine that stops
    /// answering ends the batch early; what was not sent is sent on the next save.
    pub fn send_changed(&mut self, source: &str, channel: &Channel) -> Vec<Outcome> {
        let entries = parse_pattern_file(source);
        self.locate(&entries);
        let mut outcomes = Vec::new();
        for entry in entries {
            let l = match entry {
                Entry::Send(l) => l,
                Entry::Malformed {
                    line,
                    column,
                    message,
                } => {
                    outcomes.push(Outcome::Malformed {
                        line,
                        column,
                        message,
                    });
                    continue;
                }
            };
            if !self.failing.contains(&l.address) && self.sent.get(&l.address) == Some(&l.text) {
                continue;
            }
            let outcome = self.send(l, channel);
            let unanswered = matches!(outcome, Outcome::Unanswered(_));
            outcomes.push(outcome);
            if unanswered {
                break;
            }
        }
        outcomes
    }

    /// Send the line at 1-based `line` of `source` whatever it last sent, and remember it as a save
    /// would, so the next save does not send it again unchanged.
    pub fn send_line(&mut self, source: &str, line: usize, channel: &Channel) -> Outcome {
        match pattern_entry(source, line) {
            Ok(l) => {
                self.locate(&parse_pattern_file(source));
                self.at.insert(l.address.clone(), (l.line, l.column));
                self.send(l, channel)
            }
            Err((column, message)) => Outcome::Malformed {
                line,
                column,
                message,
            },
        }
    }

    /// Take where each address sits from `entries`, the whole file as just sent, so a dropped
    /// send is named at its line in that text.
    fn locate(&mut self, entries: &[Entry]) {
        self.at = entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Send(l) => Some((l.address.clone(), (l.line, l.column))),
                Entry::Malformed { .. } => None,
            })
            .collect();
        self.failing.retain(|address| self.at.contains_key(address));
    }

    fn send(&mut self, l: PatternLine, channel: &Channel) -> Outcome {
        match send_text(channel, &l.address, &l.text) {
            Ok(SendOutcome::Queued) => {
                let fixed = self.failing.remove(&l.address);
                self.sent.insert(l.address.clone(), l.text.clone());
                Outcome::Queued { line: l, fixed }
            }
            Ok(SendOutcome::Refused(refusal)) => {
                self.failing.insert(l.address.clone());
                Outcome::Refused { line: l, refusal }
            }
            Err(e) => Outcome::Unanswered(e.to_string()),
        }
    }

    /// [`send_changed`](Self::send_changed), reported between a `reuben live: sending <file>` line
    /// and a `reuben live: done` line.
    pub fn save(
        &mut self,
        source: &str,
        channel: &Channel,
        out: &mut impl Write,
    ) -> io::Result<()> {
        writeln!(out, "reuben live: sending {}", self.file)?;
        let outcomes = self.send_changed(source, channel);
        let file = &self.file;
        let (mut queued, mut errors) = (0, 0);
        for outcome in outcomes {
            match outcome {
                Outcome::Queued { line, fixed } => {
                    queued += 1;
                    let fixed = if fixed { "fixed, " } else { "" };
                    // No location prefix: an error list reads every `file:line:col:` line as a
                    // problem, so only errors and warnings carry one.
                    writeln!(
                        out,
                        "reuben live: {fixed}queued {} (line {})",
                        line.address, line.line
                    )?;
                }
                Outcome::Refused { line: l, refusal } => {
                    errors += 1;
                    writeln!(
                        out,
                        "{}",
                        refusal_report(file, l.line, l.address_column, l.column, &l.text, &refusal)
                    )?;
                }
                Outcome::Malformed {
                    line,
                    column,
                    message,
                } => {
                    errors += 1;
                    writeln!(out, "{file}:{line}:{column}: error: {message}")?;
                }
                Outcome::Unanswered(e) => writeln!(out, "reuben live: {e}")?,
            }
        }
        let s = if errors == 1 { "" } else { "s" };
        writeln!(
            out,
            "reuben live: done ({queued} queued, {errors} error{s})"
        )?;
        out.flush()
    }

    /// Take in one of the engine's events: a send a Swap made stale, and any address whose live
    /// value the engine let go, is sent again on the next save even if its line is unchanged. Says
    /// what the event means for the lines last sent.
    pub fn hear(&mut self, event: &Event) -> Vec<Notice> {
        let mut notices = Vec::new();
        match event {
            Event::SendsDropped { addresses } => {
                for address in addresses {
                    self.sent.remove(address);
                    if let Some(&(line, column)) = self.at.get(address) {
                        notices.push(Notice::Dropped {
                            address: address.clone(),
                            line,
                            column,
                        });
                    }
                }
            }
            Event::Opened { name, .. } => {
                if !self.sent.is_empty() {
                    notices.push(Notice::Reopened { name: name.clone() });
                }
                self.sent.clear();
            }
            Event::Closed => {
                if !self.sent.is_empty() {
                    notices.push(Notice::Closed);
                }
                self.sent.clear();
            }
            Event::Changed { reset, .. } => {
                let gone: Vec<String> = match reset {
                    Some(reset) => reset
                        .iter()
                        .filter(|a| self.sent.contains_key(*a))
                        .cloned()
                        .collect(),
                    None => self.sent.keys().cloned().collect(),
                };
                for address in gone {
                    self.sent.remove(&address);
                    notices.push(Notice::Reset { address });
                }
            }
            // The same instrument at a new path: the engine kept every live value.
            Event::Moved { .. } | Event::Invalid { .. } | Event::SurfaceChanged { .. } => {}
        }
        notices
    }

    /// [`hear`](Self::hear), reported to `out`: a dropped send is named at its line so the
    /// performer resends it.
    pub fn event(&mut self, event: &Event, out: &mut impl Write) -> io::Result<()> {
        let notices = self.hear(event);
        let file = &self.file;
        for notice in notices {
            match notice {
                Notice::Dropped {
                    address,
                    line,
                    column,
                } => writeln!(
                    out,
                    "{file}:{line}:{column}: warning: dropped: instrument changed, resend \
                     {address}"
                )?,
                Notice::Reopened { name } => writeln!(
                    out,
                    "reuben live: {name} was opened; every line is sent on the next save"
                )?,
                Notice::Closed => writeln!(
                    out,
                    "reuben live: the instrument was closed; every line is sent on the next save"
                )?,
                Notice::Reset { address } => writeln!(
                    out,
                    "reuben live: an edit reset {address}; it is sent on the next save"
                )?,
            }
        }
        out.flush()
    }

    /// Forget every send, so the next save sends every line: the engine may have restarted.
    pub fn forget(&mut self) {
        self.sent.clear();
    }
}

/// Why `reuben live` stopped.
#[derive(Debug)]
pub enum LiveError {
    /// The engine's event stream could not be opened.
    Subscribe(ChannelError),
    /// The pattern file's directory could not be watched.
    Watch(notify::Error),
    Io(io::Error),
}

impl std::fmt::Display for LiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LiveError::Subscribe(e) => write!(f, "could not follow the engine's events: {e}"),
            LiveError::Watch(e) => write!(f, "could not watch the pattern file: {e}"),
            LiveError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LiveError {}

impl From<io::Error> for LiveError {
    fn from(e: io::Error) -> Self {
        LiveError::Io(e)
    }
}

/// What wakes the live loop.
enum Wake {
    Touched,
    Event(Event),
    /// The engine closed the event stream.
    Lost,
}

/// Follow the engine's events on a thread of its own, forwarding each to `wake`.
fn follow(channel: &Channel, wake: Sender<Wake>) -> Result<(), ChannelError> {
    let events = channel.subscribe()?;
    std::thread::Builder::new()
        .name("live-events".to_string())
        .spawn(move || {
            for event in events {
                if wake.send(Wake::Event(event)).is_err() {
                    return;
                }
            }
            let _ = wake.send(Wake::Lost);
        })
        .map_err(|e| ChannelError::Channel(e.to_string()))?;
    Ok(())
}

/// Send `path`'s lines now and after every save until the process ends, reporting to `out` under
/// the name `shown`.
///
/// The directory is watched, not the file: an editor that saves by renaming a new file over the
/// old one replaces the file a watch on it would follow.
pub fn run(
    path: &Path,
    shown: &str,
    channel: &Channel,
    out: &mut impl Write,
) -> Result<(), LiveError> {
    let path: PathBuf = std::path::absolute(path)?;
    let dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let name = path.file_name().map(ToOwned::to_owned);

    let (wake, woken) = mpsc::channel();
    follow(channel, wake.clone()).map_err(LiveError::Subscribe)?;
    let touched = wake.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let ours = match event {
            // Reading the file is an event too on Linux, and every save is read.
            Ok(event) if matches!(event.kind, EventKind::Access(_)) => false,
            Ok(event) if event.need_rescan() => true,
            Err(_) => true,
            Ok(event) => (event.paths.iter()).any(|p| p.file_name() == name.as_deref()),
        };
        if ours {
            let _ = touched.send(Wake::Touched);
        }
    })
    .map_err(LiveError::Watch)?;
    watcher
        .watch(&dir, RecursiveMode::NonRecursive)
        .map_err(LiveError::Watch)?;

    let mut live = Live::new(shown);
    let mut subscribed = true;
    let mut first: Option<Instant> = None;
    let mut due = Some(Instant::now());
    loop {
        let woke = match due {
            Some(due) => woken.recv_timeout(due.saturating_duration_since(Instant::now())),
            None => woken.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match woke {
            Ok(Wake::Touched) => {
                let now = Instant::now();
                let first = *first.get_or_insert(now);
                due = Some((now + QUIET).min(first + LONGEST_WAIT));
                continue;
            }
            Ok(Wake::Event(event)) => {
                live.event(&event, out)?;
                continue;
            }
            Ok(Wake::Lost) => {
                subscribed = false;
                writeln!(
                    out,
                    "reuben live: lost the engine's events; following them again on the next save"
                )?;
                out.flush()?;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if due.is_none_or(|due| Instant::now() < due) {
            continue;
        }
        (first, due) = (None, None);
        if !subscribed && follow(channel, wake.clone()).is_ok() {
            subscribed = true;
            live.forget();
        }
        match std::fs::read_to_string(&path) {
            Ok(source) => live.save(&source, channel, out)?,
            Err(e) => {
                writeln!(out, "reuben live: cannot read {shown}: {e}")?;
                out.flush()?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(text: &str, start: usize, end: usize) -> SendRefusal {
        SendRefusal {
            message: 0,
            address: "/p".to_string(),
            text: text.to_string(),
            offset: 0,
            start,
            end,
            error: "bad".to_string(),
        }
    }

    #[test]
    fn a_set_file_is_an_address_whitespace_then_text_per_line() {
        let source = "# comment\n\n  # indented comment\n/a  bd ~ [sd sd] ~  \r\n\t/b\tx\n";
        assert_eq!(
            parse_pattern_file(source),
            vec![
                Entry::Send(PatternLine {
                    line: 4,
                    address_column: 1,
                    column: 5,
                    address: "/a".to_string(),
                    text: "bd ~ [sd sd] ~".to_string(),
                }),
                Entry::Send(PatternLine {
                    line: 5,
                    address_column: 2,
                    column: 5,
                    address: "/b".to_string(),
                    text: "x".to_string(),
                }),
            ]
        );
    }

    #[test]
    fn a_malformed_line_is_an_error_at_its_place() {
        assert_eq!(
            parse_pattern_file("drums bd\n/a   \n/b x\n /b y\n"),
            vec![
                Entry::Malformed {
                    line: 1,
                    column: 1,
                    message: "expected an address starting with `/`, found `drums`".to_string(),
                },
                Entry::Malformed {
                    line: 2,
                    column: 3,
                    message: "expected a pattern after `/a`".to_string(),
                },
                Entry::Send(PatternLine {
                    line: 3,
                    address_column: 1,
                    column: 4,
                    address: "/b".to_string(),
                    text: "x".to_string(),
                }),
                Entry::Malformed {
                    line: 4,
                    column: 2,
                    message: "`/b` is already set on line 3".to_string(),
                },
            ]
        );
    }

    #[test]
    fn a_report_locates_the_span_in_characters_from_where_the_text_starts() {
        assert_eq!(
            refusal_report("f.rpat", 7, 1, 10, "é x", &refusal("é x", 3, 4)),
            "f.rpat:7:12: error: bad\né x\n  ^"
        );
        assert_eq!(
            refusal_report("<stdin>", 1, 1, 1, "a\nbc d", &refusal("a\nbc d", 5, 6)),
            "<stdin>:2:4: error: bad\na\nbc d\n   ^"
        );
        let windowed = SendRefusal {
            offset: 2,
            ..refusal("cd", 1, 2)
        };
        assert_eq!(
            refusal_report("<arg>", 1, 1, 1, "abcd", &windowed),
            "<arg>:1:4: error: bad\ncd\n ^"
        );
        let not_text = refusal("", 0, 0);
        assert_eq!(
            refusal_report("<arg>", 1, 1, 1, "x", &not_text),
            "<arg>:1:1: error: bad"
        );
        assert_eq!(
            refusal_report("f.rpat", 3, 2, 9, "1 2", &not_text),
            "f.rpat:3:2: error: bad",
            "a refusal of the whole message is located at its address"
        );
    }

    fn shown(live: &mut Live, event: Event) -> String {
        let mut out = Vec::new();
        live.event(&event, &mut out).expect("write");
        String::from_utf8(out).expect("utf-8")
    }

    #[test]
    fn a_dropped_send_is_named_at_its_line_and_sent_again_on_the_next_save() {
        let mut live = Live::new("s.rpat");
        live.at.insert("/a".to_string(), (3, 4));
        live.sent.insert("/a".to_string(), "1".to_string());
        live.sent.insert("/b".to_string(), "2".to_string());
        live.sent.insert("/gone".to_string(), "3".to_string());
        assert_eq!(
            shown(
                &mut live,
                Event::SendsDropped {
                    addresses: vec!["/a".to_string(), "/gone".to_string()],
                }
            ),
            "s.rpat:3:4: warning: dropped: instrument changed, resend /a\n",
            "only an address with a line is named"
        );
        assert!(!live.sent.contains_key("/a"), "the next save resends it");
        assert!(
            !live.sent.contains_key("/gone"),
            "a line that comes back is resent too"
        );
        assert!(live.sent.contains_key("/b"));
    }

    /// An engine that queues every text but one containing `bad`, which it refuses at that word,
    /// and keeps the address of each send it took. While `down`, nothing answers.
    #[derive(Debug, Default)]
    struct Fake {
        taken: std::sync::Mutex<Vec<String>>,
        down: std::sync::atomic::AtomicBool,
    }

    #[derive(Debug)]
    struct FakeLink(std::sync::Arc<Fake>);

    impl reuben_api::engine::Transport for FakeLink {
        fn round_trip(&self, line: &str, _: Duration) -> io::Result<String> {
            use reuben_api::engine::{Request, Response};
            if self.0.down.load(std::sync::atomic::Ordering::Acquire) {
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            let Ok(Request::Send { messages }) = serde_json::from_str(line) else {
                panic!("not a send: {line}");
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
                    error: "unknown word".to_string(),
                })
                .to_ndjson());
            }
            self.0.taken.lock().unwrap().push(m.address.clone());
            Ok(Response::Sent.to_ndjson())
        }

        fn endpoint(&self) -> &str {
            "fake"
        }
    }

    fn fake() -> (std::sync::Arc<Fake>, Channel) {
        let engine = std::sync::Arc::new(Fake::default());
        let channel = Channel::new(FakeLink(std::sync::Arc::clone(&engine)));
        (engine, channel)
    }

    fn at(line: usize, address: &str, column: usize, text: &str) -> PatternLine {
        PatternLine {
            line,
            address_column: 1,
            column,
            address: address.to_string(),
            text: text.to_string(),
        }
    }

    #[test]
    fn a_save_returns_what_became_of_each_line_it_sent() {
        let (engine, channel) = fake();
        let mut live = Live::new("s.rpat");
        let source = "/a 1\n/b bad 2\nnope\n/c 3\n";
        assert_eq!(
            live.send_changed(source, &channel),
            vec![
                Outcome::Queued {
                    line: at(1, "/a", 4, "1"),
                    fixed: false
                },
                Outcome::Refused {
                    line: at(2, "/b", 4, "bad 2"),
                    refusal: SendRefusal {
                        message: 0,
                        address: "/b".to_string(),
                        text: "bad 2".to_string(),
                        offset: 0,
                        start: 0,
                        end: 3,
                        error: "unknown word".to_string(),
                    },
                },
                Outcome::Malformed {
                    line: 3,
                    column: 1,
                    message: "expected an address starting with `/`, found `nope`".to_string(),
                },
                Outcome::Queued {
                    line: at(4, "/c", 4, "3"),
                    fixed: false
                },
            ]
        );

        let fixed = "/a 1\n/b 2\n/c 3\n";
        assert_eq!(
            live.send_changed(fixed, &channel),
            vec![Outcome::Queued {
                line: at(2, "/b", 4, "2"),
                fixed: true
            }],
            "only the line that changed or was refused is sent again"
        );
        assert_eq!(*engine.taken.lock().unwrap(), ["/a", "/c", "/b"]);
    }

    #[test]
    fn an_engine_that_stops_answering_ends_the_save_and_what_it_missed_goes_next_time() {
        let (engine, channel) = fake();
        let mut live = Live::new("s.rpat");
        engine
            .down
            .store(true, std::sync::atomic::Ordering::Release);
        let outcomes = live.send_changed("/a 1\n/b 2\n", &channel);
        assert!(
            matches!(outcomes.as_slice(), [Outcome::Unanswered(_)]),
            "{outcomes:?}"
        );
        engine
            .down
            .store(false, std::sync::atomic::Ordering::Release);
        assert_eq!(live.send_changed("/a 1\n/b 2\n", &channel).len(), 2);
    }

    #[test]
    fn sending_one_line_sends_it_alone_and_the_next_save_knows() {
        let (engine, channel) = fake();
        let mut live = Live::new("s.rpat");
        let source = "# c\n/a 1\n/b 2\n";
        assert_eq!(
            live.send_line(source, 2, &channel),
            Outcome::Queued {
                line: at(2, "/a", 4, "1"),
                fixed: false
            }
        );
        assert_eq!(
            live.send_line(source, 2, &channel),
            Outcome::Queued {
                line: at(2, "/a", 4, "1"),
                fixed: false
            },
            "a line asked for is sent whether or not it changed"
        );
        assert_eq!(
            live.send_line(source, 1, &channel),
            Outcome::Malformed {
                line: 1,
                column: 1,
                message: "line 1 is a comment, not a send".to_string(),
            }
        );
        assert_eq!(
            live.send_changed(source, &channel),
            vec![Outcome::Queued {
                line: at(3, "/b", 4, "2"),
                fixed: false
            }],
            "the line already sent is not sent again"
        );
        assert_eq!(*engine.taken.lock().unwrap(), ["/a", "/a", "/b"]);

        let refused = live.send_line("/b bad\n", 1, &channel);
        assert!(matches!(refused, Outcome::Refused { .. }), "{refused:?}");
        assert_eq!(
            live.send_changed("/a 1\n/b bad\n", &channel).len(),
            1,
            "a line whose own send was refused goes again on the next save"
        );
    }

    #[test]
    fn after_a_line_send_a_dropped_send_is_named_at_its_line_in_that_text() {
        let (_, channel) = fake();
        let mut live = Live::new("s.rpat");
        live.send_changed("/a 1\n/b 2\n/c 3\n", &channel);
        // A line inserted above them all, then only `/a`'s line sent.
        let moved = "/z 0\n/a 1\n/b 2\n/c 3\n";
        live.send_line(moved, 2, &channel);
        assert_eq!(
            live.hear(&Event::SendsDropped {
                addresses: vec!["/c".to_string()],
            }),
            vec![Notice::Dropped {
                address: "/c".to_string(),
                line: 4,
                column: 4,
            }]
        );
    }

    #[test]
    fn a_dropped_send_is_heard_as_data_at_its_line() {
        let (_, channel) = fake();
        let mut live = Live::new("s.rpat");
        live.send_changed("\n  /a 1\n", &channel);
        assert_eq!(
            live.hear(&Event::SendsDropped {
                addresses: vec!["/a".to_string(), "/gone".to_string()],
            }),
            vec![Notice::Dropped {
                address: "/a".to_string(),
                line: 2,
                column: 6,
            }]
        );
        assert_eq!(
            live.hear(&Event::Opened {
                name: "x".to_string(),
                hash: "h".to_string(),
            }),
            vec![],
            "nothing was sent since the drop, so an open forgets nothing"
        );
    }

    #[test]
    fn a_value_the_engine_let_go_is_sent_again_on_the_next_save() {
        let mut live = Live::new("s.rpat");
        live.sent.insert("/a/in".to_string(), "1".to_string());
        live.sent.insert("/b/in".to_string(), "2".to_string());
        let changed = |reset| Event::Changed {
            hash: "h".to_string(),
            by: reuben_api::engine::ChangedBy::Client,
            reset,
        };
        assert_eq!(
            shown(&mut live, changed(Some(vec!["/a/in".to_string()]))),
            "reuben live: an edit reset /a/in; it is sent on the next save\n"
        );
        assert_eq!(live.sent.keys().collect::<Vec<_>>(), ["/b/in"]);
        shown(
            &mut live,
            Event::Opened {
                name: "x".to_string(),
                hash: "h".to_string(),
            },
        );
        assert!(live.sent.is_empty());
    }

    #[test]
    fn a_live_value_survives_a_move_of_the_open_instrument() {
        let mut live = Live::new("s.rpat");
        live.sent.insert("/a/in".to_string(), "1".to_string());
        let moved = Event::Moved {
            from: "/lib/a.json".to_string(),
            to: "/user/a.json".to_string(),
            hash: "h".to_string(),
        };
        assert_eq!(shown(&mut live, moved), "");
        assert_eq!(live.sent.keys().collect::<Vec<_>>(), ["/a/in"]);
    }

    #[test]
    fn a_close_sends_every_line_again_on_the_next_save() {
        let mut live = Live::new("s.rpat");
        live.sent.insert("/a/in".to_string(), "1".to_string());
        assert_eq!(
            shown(&mut live, Event::Closed),
            "reuben live: the instrument was closed; every line is sent on the next save\n"
        );
        assert!(live.sent.is_empty());
        assert_eq!(live.hear(&Event::Closed), vec![]);
    }
}
