//! How the pattern panel colours its buffer: what sounds is ink, when it sounds is colour.
//!
//! Line by line, as a save reads it: a `#` comment is weak; a send's address is blue and its text
//! goes through the pattern tokenizer; a line that is not a send stays unstyled, since nothing is
//! said about it until a save. A mark underlines its span and its line is laid out a row taller,
//! leaving room beneath it for the mark's message, which is drawn there rather than written into
//! the buffer. The bracket the caret touches is washed with its partner.

use std::collections::BTreeMap;
use std::ops::Range;

use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{self, Color32, FontId, Galley, Rect, Stroke};
use reuben_native::live::{parse_pattern_file, Entry, PatternLine};
use reuben_pattern::{tokens, Class};

use super::model::Mark;
use crate::theme::Scheme;

/// The colour a run of text is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// What sounds, and what is drawn as typed.
    Ink,
    /// Rests and comments.
    Weak,
    /// Structure and addresses.
    Blue,
    /// Modifiers.
    Rust,
}

/// One run of the buffer drawn one way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// Bytes of the buffer.
    pub range: Range<usize>,
    pub role: Role,
    /// Inside a mark's span.
    pub underline: bool,
    /// The bracket the caret touches, or its partner.
    pub wash: bool,
    /// On a marked line, which is laid out with a row of room beneath it for the message.
    pub room: bool,
}

/// The sections that cover `text`, in order. `caret` is a byte of it.
pub fn sections(text: &str, marks: &[Mark], caret: Option<usize>) -> Vec<Section> {
    let sends: BTreeMap<usize, PatternLine> = parse_pattern_file(text)
        .into_iter()
        .filter_map(|entry| match entry {
            Entry::Send(line) => Some((line.line - 1, line)),
            Entry::Malformed { .. } => None,
        })
        .collect();
    let mut base = Vec::new();
    let mut underlined = Vec::new();
    let mut washed = Vec::new();
    let mut roomy = Vec::new();
    let mut start = 0;
    for (at, raw) in text.split('\n').enumerate() {
        let end = start + raw.len();
        let plain = |range: Range<usize>| (range, Role::Ink);
        match sends.get(&at) {
            _ if raw.trim_start().starts_with('#') => base.push((start..end, Role::Weak)),
            Some(send) => {
                let address = start + column_byte(raw, send.address_column);
                let pattern = start + column_byte(raw, send.column);
                let pattern_end = pattern + send.text.len();
                base.push(plain(start..address));
                base.push((address..address + send.address.len(), Role::Blue));
                base.push(plain(address + send.address.len()..pattern));
                for token in tokens(&send.text) {
                    let range = pattern + token.span.start..pattern + token.span.end;
                    base.push((range, role(token.class)));
                }
                base.push(plain(pattern_end..end));
                if let Some(caret) = caret.filter(|c| (pattern..=pattern_end).contains(c)) {
                    let pair = matched(&send.text, caret - pattern);
                    washed.extend(
                        pair.into_iter()
                            .flatten()
                            .map(|r| r.start + pattern..r.end + pattern),
                    );
                }
            }
            None => base.push(plain(start..end)),
        }
        // A mark is a frame behind an edit made this frame, so one that no longer fits is skipped.
        let fits = |m: &&Mark| m.line == at && raw.get(m.span.clone()).is_some();
        for mark in marks.iter().filter(fits) {
            underlined.push(start + mark.span.start..start + mark.span.end);
            roomy.push(start..(end + 1).min(text.len()));
        }
        base.push(plain(end..(end + 1).min(text.len())));
        start = end + 1;
    }
    let mut cuts: Vec<usize> = (underlined.iter().chain(&washed))
        .flat_map(|r| [r.start, r.end])
        .collect();
    cuts.sort_unstable();
    let within = |ranges: &[Range<usize>], r: &Range<usize>| {
        ranges.iter().any(|m| m.start <= r.start && r.end <= m.end)
    };
    let mut out = Vec::new();
    for (range, role) in base.into_iter().filter(|(r, _)| !r.is_empty()) {
        let mut from = range.start;
        let inner = cuts.iter().filter(|&&c| range.start < c && c < range.end);
        for &to in inner.chain([&range.end]) {
            let piece = from..to;
            out.push(Section {
                underline: within(&underlined, &piece),
                wash: within(&washed, &piece),
                room: within(&roomy, &piece),
                range: piece,
                role,
            });
            from = to;
        }
    }
    out
}

fn role(class: Class) -> Role {
    match class {
        Class::Atom | Class::Whitespace | Class::Unknown => Role::Ink,
        Class::Rest => Role::Weak,
        Class::Structure => Role::Blue,
        Class::Modifier => Role::Rust,
    }
}

/// The byte where 1-based character `column` of `raw` starts.
fn column_byte(raw: &str, column: usize) -> usize {
    (raw.char_indices().nth(column - 1)).map_or(raw.len(), |(i, _)| i)
}

/// The bracket of `text` at byte `caret` or just before it, and its partner, if it has one.
fn matched(text: &str, caret: usize) -> Option<[Range<usize>; 2]> {
    let brackets: Vec<Range<usize>> = tokens(text)
        .filter(|t| t.class == Class::Structure && t.span.len() == 1)
        .filter(|t| {
            matches!(
                text.as_bytes()[t.span.start],
                b'[' | b']' | b'<' | b'>' | b'{' | b'}'
            )
        })
        .map(|t| t.span)
        .collect();
    let touched = (brackets.iter())
        .find(|b| b.start == caret)
        .or_else(|| brackets.iter().find(|b| b.end == caret))?;
    let byte = |r: &Range<usize>| text.as_bytes()[r.start];
    let (open, close) = match byte(touched) {
        b'[' | b']' => (b'[', b']'),
        b'<' | b'>' => (b'<', b'>'),
        _ => (b'{', b'}'),
    };
    let same: Vec<&Range<usize>> = brackets
        .iter()
        .filter(|b| [open, close].contains(&byte(b)))
        .collect();
    let at = same.iter().position(|b| *b == touched)?;
    let mut depth = 0i32;
    let partner = if byte(touched) == open {
        same[at..].iter().find(|b| {
            depth += if byte(b) == open { 1 } else { -1 };
            depth == 0
        })
    } else {
        same[..=at].iter().rev().find(|b| {
            depth += if byte(b) == close { 1 } else { -1 };
            depth == 0
        })
    }?;
    Some([touched.clone(), (*partner).clone()])
}

/// `text` laid out in `font`, whose rows are `row_height` tall, as `sections` say, wrapping at
/// `wrap_width`.
pub fn layout_job(
    text: &str,
    sections: &[Section],
    font: FontId,
    row_height: f32,
    wrap_width: f32,
    scheme: &Scheme,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    for section in sections {
        let format = TextFormat {
            font_id: font.clone(),
            // A taller line keeps its glyphs at the top, so the extra row is free beneath them.
            line_height: section.room.then_some(2.0 * row_height),
            color: color(section.role, scheme),
            underline: match section.underline {
                true => Stroke::new(1.5, scheme.pattern.error),
                false => Stroke::NONE,
            },
            background: match section.wash {
                true => scheme.pattern.matched,
                false => Color32::TRANSPARENT,
            },
            ..TextFormat::default()
        };
        job.append(&text[section.range.clone()], 0.0, format);
    }
    job.wrap.max_width = wrap_width;
    job
}

/// Where, in `galley`'s own coordinates, the row of room beneath 0-based `line` is: under the
/// last row that line wraps to. `None` for a line the galley does not have.
pub fn under_line(galley: &Galley, line: usize, row_height: f32) -> Option<Rect> {
    let mut at = 0;
    for row in &galley.rows {
        if at == line && (row.ends_with_newline || std::ptr::eq(row, galley.rows.last()?)) {
            let top = row.pos.y + row_height;
            let width = galley.rect.width().max(row.rect().width());
            return Some(Rect::from_min_size(
                egui::pos2(row.pos.x, top),
                egui::vec2(width, row_height),
            ));
        }
        at += usize::from(row.ends_with_newline);
    }
    None
}

fn color(role: Role, scheme: &Scheme) -> Color32 {
    let p = &scheme.pattern;
    match role {
        Role::Ink => p.ink,
        Role::Weak => p.weak,
        Role::Blue => p.structure,
        Role::Rust => p.modifier,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::model::MarkKind;
    use crate::theme;

    /// Each section's text and role, with `_` after the role when it is underlined and `^` when
    /// washed.
    fn shown<'a>(text: &'a str, sections: &[Section]) -> Vec<(&'a str, String)> {
        (sections.iter())
            .map(|s| {
                let mut role = format!("{:?}", s.role);
                if s.underline {
                    role.push('_');
                }
                if s.wash {
                    role.push('^');
                }
                if s.room {
                    role.push('+');
                }
                (&text[s.range.clone()], role)
            })
            .collect()
    }

    fn pairs<'a>(list: &[(&'a str, &str)]) -> Vec<(&'a str, String)> {
        list.iter().map(|(t, r)| (*t, r.to_string())).collect()
    }

    #[test]
    fn a_send_is_an_address_then_its_pattern_by_token() {
        let text = " /a  0*2 [c4 ~] bd \n# x [1]\nnope [1]";
        assert_eq!(
            shown(text, &sections(text, &[], None)),
            pairs(&[
                (" ", "Ink"),
                ("/a", "Blue"),
                ("  ", "Ink"),
                ("0", "Ink"),
                ("*", "Rust"),
                ("2", "Rust"),
                (" ", "Ink"),
                ("[", "Blue"),
                ("c4", "Ink"),
                (" ", "Ink"),
                ("~", "Weak"),
                ("]", "Blue"),
                (" ", "Ink"),
                ("bd", "Ink"),
                (" ", "Ink"),
                ("\n", "Ink"),
                ("# x [1]", "Weak"),
                ("\n", "Ink"),
                ("nope [1]", "Ink"),
            ])
        );
    }

    #[test]
    fn a_mark_underlines_its_span_and_the_caret_washes_a_bracket_pair() {
        let text = "/a <0 [1 2]>\n/b 3";
        let mark = Mark {
            line: 0,
            span: 6..8,
            message: "bad".to_string(),
            kind: MarkKind::Refused,
        };
        // On the `[`, which pairs with the `]` and not the `>`.
        let caret = Some(6);
        assert_eq!(
            shown(text, &sections(text, &[mark], caret)),
            pairs(&[
                ("/a", "Blue+"),
                (" ", "Ink+"),
                ("<", "Blue+"),
                ("0", "Ink+"),
                (" ", "Ink+"),
                ("[", "Blue_^+"),
                ("1", "Ink_+"),
                (" ", "Ink+"),
                ("2", "Ink+"),
                ("]", "Blue^+"),
                (">", "Blue+"),
                ("\n", "Ink+"),
                ("/b", "Blue"),
                (" ", "Ink"),
                ("3", "Ink"),
            ])
        );
        let unmatched = "/a [0 1";
        assert!(
            sections(unmatched, &[], Some(3)).iter().all(|s| !s.wash),
            "an unmatched bracket is not washed"
        );
    }

    #[test]
    fn the_layout_draws_each_role_in_its_theme_colour() {
        let text = "/a 0*2 ~";
        let job = layout_job(
            text,
            &sections(text, &[], None),
            FontId::monospace(12.0),
            14.0,
            100.0,
            &theme::LIGHT,
        );
        // Runs drawn alike are one section of the job.
        let colours: Vec<(&str, Color32)> = (job.sections.iter())
            .map(|s| {
                (
                    &text[s.byte_range.start.0..s.byte_range.end.0],
                    s.format.color,
                )
            })
            .collect();
        assert_eq!(
            colours,
            [
                ("/a", theme::LIGHT.pattern.structure),
                (" 0", theme::LIGHT.pattern.ink),
                ("*2", theme::LIGHT.pattern.modifier),
                (" ", theme::LIGHT.pattern.ink),
                ("~", theme::LIGHT.pattern.weak),
            ]
        );
        assert_eq!(job.text, text);
    }

    #[test]
    fn a_marked_line_in_the_middle_has_its_message_row_beneath_it() {
        let text = "/a 0\n/b 0 [1\n/c 2\n/d 3";
        let mark = Mark {
            line: 1,
            span: 5..6,
            message: "unclosed '['".to_string(),
            kind: MarkKind::Refused,
        };
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let font = FontId::monospace(12.0);
            let row = ui.fonts_mut(|f| f.row_height(&font));
            let lay = |marks: &[Mark]| {
                let job = layout_job(
                    text,
                    &sections(text, marks, None),
                    font.clone(),
                    row,
                    400.0,
                    &theme::LIGHT,
                );
                ui.fonts_mut(|f| f.layout_job(job))
            };
            let (plain, marked) = (lay(&[]), lay(std::slice::from_ref(&mark)));
            let line_top = |galley: &Galley, line: usize| galley.rows[line].pos.y;
            let room = under_line(&marked, 1, row).expect("line 1 is laid out");

            assert_eq!(
                line_top(&marked, 1),
                line_top(&plain, 1),
                "the line itself stays put"
            );
            let glyph_bottom = line_top(&marked, 1) + row;
            assert!(
                room.top() >= glyph_bottom - 0.5,
                "{room:?} is below the line's text"
            );
            assert!(
                room.bottom() <= line_top(&marked, 2) + 0.5,
                "{room:?} ends before the next line"
            );
            assert!(
                line_top(&marked, 2) >= line_top(&plain, 2) + row - 0.5,
                "the lines below move down a row to make the room"
            );
            assert_eq!(
                line_top(&marked, 0),
                line_top(&plain, 0),
                "the lines above stay"
            );
            assert_eq!(under_line(&marked, 9, row), None);
        });
        output.textures_delta.clear();
    }
}
