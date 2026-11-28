//! A lexical pass over mini-notation text, for highlighting it as it is typed.
//!
//! It is total where [`parse`](crate::parse) is not: text is invalid on most keystrokes, and
//! `parse` then returns no [`Ast`](crate::Ast) to colour. Every byte lands in exactly one token,
//! and nothing is allocated.

use core::ops::Range;

/// What a [`Token`]'s text is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    /// A number (`3`, `-1.5`, `4%3`) or a valid note name (`c4`, `eb3`, `f#2`, `c-1`).
    Atom,
    /// `~`, `-` not followed by a digit, or `_`.
    Rest,
    /// `[ ] < > { }`, `,` outside a euclid group, `|`, `.` and `..`.
    Structure,
    /// `* / ! @ ?` and the number written straight after one, `%` after `}` and its number, and
    /// every part of a euclid group `(3,8,2)` but the whitespace in it.
    Modifier,
    /// Spaces, tabs, line ends.
    Whitespace,
    /// Anything else: a word that is not a note name, `"`, `:`, a stray `)`, non-ASCII.
    Unknown,
}

/// One run of source text and its [`Class`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Token {
    pub class: Class,
    /// Byte range in the source, on `char` boundaries.
    pub span: Range<usize>,
}

/// The tokens of `src`, in order: their spans are contiguous and cover it.
pub fn tokens(src: &str) -> Tokens<'_> {
    Tokens {
        src,
        pos: 0,
        after_modifier: false,
        in_euclid: false,
    }
}

/// The iterator [`tokens`] returns.
///
/// Its state is two flags and no stack, so it never allocates: whether the last token was a
/// modifier operator, which makes a number straight after it the operator's argument, and whether
/// a euclid group is open, which makes a `,` its separator rather than a stack.
#[derive(Clone, Debug)]
pub struct Tokens<'a> {
    src: &'a str,
    pos: usize,
    after_modifier: bool,
    in_euclid: bool,
}

impl Tokens<'_> {
    fn at(&self, i: usize) -> Option<u8> {
        self.src.as_bytes().get(i).copied()
    }

    fn digit_at(&self, i: usize) -> bool {
        self.at(i).is_some_and(|b| b.is_ascii_digit())
    }

    fn digits_from(&self, mut i: usize) -> usize {
        while self.digit_at(i) {
            i += 1;
        }
        i
    }

    /// The end of the number starting at `i`, read as the parser reads one: an optional `-`,
    /// digits, an optional `.digits`, then an optional `%` ratio of the same shape.
    fn number_from(&self, i: usize) -> usize {
        let decimal = |i: usize| {
            let i = self.digits_from(i + usize::from(self.at(i) == Some(b'-')));
            match self.at(i) == Some(b'.') && self.digit_at(i + 1) {
                true => self.digits_from(i + 1),
                false => i,
            }
        };
        let end = decimal(i);
        match self.at(end) == Some(b'%') && self.digit_at(end + 1) {
            true => decimal(end + 1),
            false => end,
        }
    }

    /// The class and end of the word starting at `i`: an atom if it is a note name in the MIDI
    /// range, taking a `-1` octave straight after a name that writes no octave of its own.
    fn word_from(&self, i: usize) -> (Class, usize) {
        let bytes = self.src.as_bytes();
        let mut end = i;
        while self.at(end).is_some_and(crate::parse::is_word_byte) {
            end += 1;
        }
        let Some((pitch, octave)) = crate::parse::note_word(&bytes[i..end]) else {
            return (Class::Unknown, end);
        };
        let octave = match octave {
            Some(octave) => octave,
            None if self.at(end) == Some(b'-') && self.at(end + 1) == Some(b'1') => {
                end += 2;
                -1
            }
            None => crate::parse::DEFAULT_OCTAVE,
        };
        match crate::parse::midi(pitch, octave) {
            Some(_) => (Class::Atom, end),
            None => (Class::Unknown, end),
        }
    }
}

impl Iterator for Tokens<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        let start = self.pos;
        let b = self.at(start)?;
        let after_modifier = core::mem::take(&mut self.after_modifier);
        let number_class = match after_modifier || self.in_euclid {
            true => Class::Modifier,
            false => Class::Atom,
        };
        let (class, end) = match b {
            b' ' | b'\t' | b'\n' | b'\r' => {
                let mut end = start;
                while matches!(self.at(end), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                    end += 1;
                }
                (Class::Whitespace, end)
            }
            b'0'..=b'9' => (number_class, self.number_from(start)),
            b'-' if self.digit_at(start + 1) => (number_class, self.number_from(start)),
            b'~' | b'-' | b'_' => (Class::Rest, start + 1),
            b',' if self.in_euclid => (Class::Modifier, start + 1),
            b'[' | b']' | b'<' | b'>' | b'{' | b'}' | b',' | b'|' => (Class::Structure, start + 1),
            b'.' if self.at(start + 1) == Some(b'.') => (Class::Structure, start + 2),
            b'.' => (Class::Structure, start + 1),
            b'*' | b'/' | b'!' | b'@' | b'?' => {
                self.after_modifier = true;
                (Class::Modifier, start + 1)
            }
            b'%' if start > 0 && self.at(start - 1) == Some(b'}') => {
                self.after_modifier = true;
                (Class::Modifier, start + 1)
            }
            b'(' => (Class::Modifier, start + 1),
            b')' if self.in_euclid => (Class::Modifier, start + 1),
            b'a'..=b'z' | b'A'..=b'Z' => self.word_from(start),
            _ => {
                let len = self.src[start..].chars().next().map_or(1, char::len_utf8);
                (Class::Unknown, start + len)
            }
        };
        self.in_euclid = match b {
            b'(' => true,
            b')' => false,
            b' ' | b'\t' | b'\n' | b'\r' | b',' | b'0'..=b'9' => self.in_euclid,
            b'-' => self.in_euclid && self.digit_at(start + 1),
            _ => false,
        };
        self.pos = end;
        Some(Token {
            class,
            span: start..end,
        })
    }
}
