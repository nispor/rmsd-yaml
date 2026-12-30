// SPDX-License-Identifier: Apache-2.0

use crate::{Error, ErrorKind, YamlPosition};

#[derive(Debug)]
pub(crate) struct YamlScanner<'a> {
    input: &'a str,
    offset: usize,
    pub(crate) next_pos: YamlPosition,
    pub(crate) done_pos: YamlPosition,
    invalid_char: Option<(YamlPosition, char)>,
}

impl<'a> YamlScanner<'a> {
    /// Start scanning at `input`, reporting the first character at
    /// `start_line`. Used when a stream is parsed one document at a time
    /// so positions stay absolute within the stream.
    pub(crate) fn new_at(input: &'a str, start_line: usize) -> Self {
        Self {
            input,
            offset: 0,
            next_pos: if input.is_empty() {
                YamlPosition::EOF
            } else {
                YamlPosition::new(start_line, 1)
            },
            done_pos: if input.is_empty() {
                YamlPosition::EOF
            } else {
                YamlPosition::new(start_line, 0)
            },
            invalid_char: None,
        }
    }

    /// Byte offset of the next character in the original input.
    pub(crate) fn offset(&self) -> usize {
        self.offset
    }

    /// Number of Unicode characters consumed since `start_offset`.
    /// Only scans the consumed slice, so callers avoiding O(n²) work
    /// on large documents must store the offset rather than a char
    /// count of the whole remaining input.
    pub(crate) fn consumed_chars_since_offset(
        &self,
        start_offset: usize,
    ) -> usize {
        self.input[start_offset..self.offset].chars().count()
    }

    pub(crate) fn remains(&self) -> &'a str {
        &self.input[self.offset..]
    }

    pub(crate) fn peek_char(&self) -> Option<char> {
        self.remains().chars().next()
    }

    pub(crate) fn peek_till_linebreak_or_space(&self) -> &str {
        let remains = self.remains();
        let len = remains
            .as_bytes()
            .iter()
            .position(|b| matches!(b, b'\r' | b'\n' | b' '))
            .unwrap_or(remains.len());
        &remains[..len]
    }

    pub(crate) fn peek_till_linebreak(&self) -> &str {
        let remains = self.remains();
        let len = remains
            .as_bytes()
            .iter()
            .position(|b| matches!(b, b'\r' | b'\n'))
            .unwrap_or(remains.len());
        &remains[..len]
    }

    pub(crate) fn peek_line(&self) -> Option<&'a str> {
        let remains = self.remains();
        if remains.is_empty() {
            return None;
        }
        let len = remains
            .as_bytes()
            .iter()
            .position(|b| matches!(b, b'\r' | b'\n'))
            .unwrap_or(remains.len());
        Some(&remains[..len])
    }

    pub(crate) fn next_line(&mut self) -> Option<&'a str> {
        let ret = self.peek_line();
        log::trace!("next line {:?}", ret);
        self.advance_till_linebreak();
        ret
    }

    /// Advance character counts
    pub(crate) fn advance(&mut self, count: usize) {
        for _ in 0..count {
            self.next_char();
        }
    }

    fn advance_ascii_run(&mut self, run: usize) {
        debug_assert!(run > 0);
        let last_column = self.next_pos.column + run - 1;
        self.done_pos = YamlPosition::new(self.next_pos.line, last_column);
        self.next_pos = if self.offset + run < self.input.len() {
            YamlPosition::new(self.next_pos.line, last_column + 1)
        } else {
            self.done_pos
        };
        self.offset += run;
    }

    /// Consume and return the longest prefix of printable ASCII bytes
    /// matching `predicate` on the current line.
    pub(crate) fn take_ascii_run(
        &mut self,
        mut predicate: impl FnMut(u8) -> bool,
    ) -> &'a str {
        let start = self.offset;
        let mut end = start;
        for &b in self.input.as_bytes()[start..].iter() {
            if !(b == b'\t' || (0x20..=0x7e).contains(&b)) || !predicate(b) {
                break;
            }
            end += 1;
        }
        let run = end - start;
        if run > 0 {
            self.advance_ascii_run(run);
        }
        &self.input[start..end]
    }

    /// Advance byte counts
    pub(crate) fn advance_offset(&mut self, offset: usize) {
        // Clamp to the remaining input: an `offset` past the end (e.g.
        // consuming a trailing `--- ` marker that reaches EOF exactly)
        // must still advance to EOF instead of leaving the scanner
        // stuck, which would loop forever pushing events.
        let end_offset = self.offset + offset.min(self.remains().len());
        if !self.input.is_char_boundary(end_offset) {
            while self.offset < end_offset {
                if self.next_char().is_none() {
                    return;
                }
            }
            return;
        }
        while self.offset < end_offset {
            // Fast path for a run of printable ASCII on the current
            // line: skip the slice and update the position once.
            let bytes = self.input.as_bytes();
            let mut run = 0usize;
            while self.offset + run < end_offset {
                let b = bytes[self.offset + run];
                if b == b'\n'
                    || b == b'\r'
                    || !(b == b'\t' || (0x20..=0x7e).contains(&b))
                {
                    break;
                }
                run += 1;
            }
            if run > 0 {
                self.advance_ascii_run(run);
                continue;
            }
            if self.next_char().is_none() {
                break;
            }
        }
    }

    pub(crate) fn advance_till_linebreak(&mut self) {
        self.advance_offset(self.peek_till_linebreak().len());
        let c = self.next_char();
        // A `\r\n` pair is a single line break: also consume the `\n`.
        if c == Some('\r') && self.peek_char() == Some('\n') {
            self.next_char();
        }
    }

    pub(crate) fn advance_till_linebreak_or_space(&mut self) {
        self.advance_offset(self.peek_till_linebreak_or_space().len());
        self.next_char();
    }

    pub(crate) fn advance_till_non_space(&mut self) {
        while let Some(next_char) = self.peek_char()
            && next_char == ' '
        {
            self.next_char();
        }
    }

    pub(crate) fn advance_if_starts_with(&mut self, prefix: &str) -> bool {
        if self.remains().starts_with(prefix) {
            for _ in 0..prefix.chars().count() {
                self.next_char();
            }
            true
        } else {
            false
        }
    }

    pub(crate) fn next_char(&mut self) -> Option<char> {
        let c = self.remains().chars().next()?;
        self.offset += c.len_utf8();
        log::trace!("next char {:?}", c);
        if self.invalid_char.is_none() && !is_yaml_printable(c) {
            self.invalid_char = Some((self.next_pos, c));
        }
        // Windows use `\r\n` for single line break, so we should not increase
        // line number if found `\r` and next one is `\n`.
        if c == '\n' || (c == '\r' && self.peek_char() != Some('\n')) {
            self.done_pos = self.next_pos;
            self.next_pos.next_line();
        } else if !self.remains().is_empty() {
            self.done_pos = self.next_pos;
            self.next_pos.next_column();
        } else {
            self.done_pos = self.next_pos;
        }

        Some(c)
    }

    pub(crate) fn take_invalid_char_error(&mut self) -> Result<(), Error> {
        let Some((pos, c)) = self.invalid_char.take() else {
            return Ok(());
        };
        Err(Error::new(
            ErrorKind::InvalidCharacter,
            format!(
                "Raw character U+{:04X} is not allowed in a YAML stream; use \
                 an escape sequence",
                c as u32
            ),
            pos,
            pos,
        ))
    }

    /// Skip spaces, line breaks and comments. Used within flow
    /// collections where indentation is not significant.
    ///
    /// YAML 1.2.2 SPEC, 7.4. Flow Collection Styles:
    ///     Flow collection styles allow flow scalar content to span
    ///     multiple lines, with line breaks folded and comments
    ///     ignored.
    pub(crate) fn skip_flow_separation(&mut self) {
        while let Some(c) = self.peek_char() {
            match c {
                ' ' | '\t' | '\n' | '\r' => {
                    self.next_char();
                }
                '#' => {
                    self.advance_till_linebreak();
                }
                _ => break,
            }
        }
    }

    /// Consume comment or line break or both.
    /// Raise Error if not followed by comment or line break.
    pub(crate) fn expect_comment_or_line_break(&mut self) -> Result<(), Error> {
        let mut saw_space = false;
        while let Some(c) = self.next_char() {
            match c {
                '\r' | '\n' => {
                    // A `\r\n` pair is a single line break.
                    if c == '\r' && self.peek_char() == Some('\n') {
                        self.next_char();
                    }
                    break;
                }
                ' ' | '\t' => {
                    // Comment separation includes tabs (YAML 1.2.2
                    // SPEC, `s-separate-in-line` / `s-b-comment`).
                    saw_space = true;
                    continue;
                }
                '#' if saw_space => {
                    // The comment consumes the rest of the line,
                    // including the line break.
                    self.advance_till_linebreak();
                    break;
                }
                '#' => {
                    // YAML 1.2.2 SPEC, 8.1.1: a comment in a block
                    // scalar header must be preceded by separation
                    // spaces.
                    return Err(Error::new(
                        ErrorKind::ExpectingCommentOrLineBreak,
                        "A comment after a block scalar indicator must be \
                         preceded by a space"
                            .to_string(),
                        self.done_pos,
                        self.done_pos,
                    ));
                }
                c => {
                    return Err(Error::new(
                        ErrorKind::ExpectingCommentOrLineBreak,
                        format!("Got {c}, but expecting comment or line break"),
                        self.done_pos,
                        self.done_pos,
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Whether `c` belongs to YAML's printable character set (YAML 1.2.2
/// SPEC, production [1] `c-printable`).
fn is_yaml_printable(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\r'
            | '\u{20}'..='\u{7E}'
            | '\u{85}'
            | '\u{A0}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}
