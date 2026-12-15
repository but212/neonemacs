//! Unified resumable single-line byte-slice lexer (`I-31`).

use core::num::{NonZeroU32, NonZeroUsize};
use core::ops::Range;

use crate::Doc;
use crate::cursor::SliceCursor;
use crate::def::SyntaxDef;
use crate::token::{LexState, TokenKind, TokenSpans};

// D-02: at most 32 entries per node and at least 16 children per non-root internal node.
pub(crate) const SLICE_SEEK_WORK: usize = 32 * (1 + usize::BITS as usize / 4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrefixKind {
    Heading,
    BlockOpen(u32),
    LineComment,
}

impl PrefixKind {
    fn next(self, syntax: &SyntaxDef) -> Option<Self> {
        match self {
            Self::Heading => {
                if syntax.block_comments().is_empty() {
                    Some(Self::LineComment)
                } else {
                    Some(Self::BlockOpen(0))
                }
            }
            Self::BlockOpen(idx) => {
                let next = idx as usize + 1;
                if next < syntax.block_comments().len() {
                    Some(Self::BlockOpen(next as u32))
                } else {
                    Some(Self::LineComment)
                }
            }
            Self::LineComment => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NumberPhase {
    RadixPrefix,
    Digits { has_dot: bool, has_exp: bool },
    ExpSign,
    ExpDigits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Prefix {
        kind: PrefixKind,
        matched: u32,
        after_ident: bool,
    },
    Token {
        after_ident: bool,
    },
    Ident {
        start: usize,
    },
    Number {
        start: usize,
        phase: NumberPhase,
    },
    Quote {
        start: usize,
        quote: u8,
        escaped: bool,
    },
    UnicodeChar {
        start: usize,
        ahead: usize,
        has_hex: bool,
    },
    Block {
        start: usize,
        rule: u32,
        depth: NonZeroU32,
        opening: bool,
        matched: u32,
    },
    RawOpen {
        start: usize,
        hashes: usize,
    },
    Raw {
        start: usize,
        hashes: usize,
    },
    RawClose {
        start: usize,
        hashes: usize,
        matched: usize,
    },
}

impl Mode {
    pub(crate) const fn normal(after_ident: bool) -> Self {
        Self::Prefix {
            kind: PrefixKind::BlockOpen(0),
            matched: 0,
            after_ident,
        }
    }

    pub(crate) fn line_state(self, syntax: &SyntaxDef) -> LexState {
        match self {
            Self::Block { rule, depth, .. } => LexState::BlockComment { rule, depth },
            Self::Raw { hashes, .. } | Self::RawClose { hashes, .. } => {
                LexState::RawString { hashes }
            }
            Self::Quote { quote, .. } if syntax.multiline_strings() => {
                LexState::QuotedString { quote }
            }
            _ => LexState::Normal,
        }
    }

    pub(crate) const fn from_line_state(start: usize, state: LexState) -> Self {
        match state {
            LexState::Normal => Self::Prefix {
                kind: PrefixKind::Heading,
                matched: 0,
                after_ident: false,
            },
            LexState::BlockComment { rule, depth } => Self::Block {
                start,
                rule,
                depth,
                opening: false,
                matched: 0,
            },
            LexState::RawString { hashes } => Self::Raw { start, hashes },
            LexState::QuotedString { quote } => Self::Quote {
                start,
                quote,
                escaped: false,
            },
        }
    }
}

pub(crate) struct Line<'a> {
    pub(crate) cursor: SliceCursor<'a>,
    pub(crate) end: usize,
    pub(crate) budget: Option<usize>,
    pub(crate) charge_slice_seek: bool,
}

impl<'a> Line<'a> {
    pub(crate) const fn new(
        doc: &'a Doc,
        end: usize,
        budget: Option<usize>,
        charge_slice_seek: bool,
    ) -> Self {
        Self {
            cursor: SliceCursor::new(doc),
            end,
            budget,
            charge_slice_seek,
        }
    }

    pub(crate) fn at(&mut self, pos: usize, ahead: usize) -> Result<Option<u8>, ()> {
        let Some(offset) = pos.checked_add(ahead).filter(|&offset| offset < self.end) else {
            return Ok(None);
        };
        if let Some(tail) = self.cursor.cached_slice_from(offset) {
            return Ok(Some(tail[0]));
        }
        if self.charge_slice_seek
            && let Some(ref mut budget) = self.budget
        {
            *budget = budget.checked_sub(SLICE_SEEK_WORK).ok_or(())?;
        }
        Ok(Some(self.cursor.seek_from(offset)[0]))
    }

    fn charge_step(&mut self) -> bool {
        match self.budget {
            Some(0) => false,
            Some(ref mut b) => {
                *b -= 1;
                true
            }
            None => true,
        }
    }

    fn refund_step(&mut self) {
        if let Some(ref mut b) = self.budget {
            *b += 1;
        }
    }
}

pub(crate) struct TokenEmit {
    base: usize,
    emitted_pos: usize,
    spans: TokenSpans,
}

impl TokenEmit {
    pub(crate) fn new(base: usize, mut spans: TokenSpans) -> Self {
        spans.clear();
        Self {
            base,
            emitted_pos: base,
            spans,
        }
    }

    pub(crate) fn into_spans(self) -> TokenSpans {
        self.spans
    }

    fn emit_raw(&mut self, abs_end: usize, kind: TokenKind) {
        let Some(delta) = abs_end
            .checked_sub(self.emitted_pos)
            .and_then(NonZeroUsize::new)
        else {
            return;
        };
        self.spans.push_mut(delta, kind);
        self.emitted_pos = abs_end;
    }

    fn push_span(&mut self, abs_start: usize, abs_end: usize, kind: TokenKind) {
        if abs_start >= abs_end {
            return;
        }
        if abs_start > self.emitted_pos {
            self.emit_raw(abs_start, TokenKind::Normal);
        }
        self.emit_raw(abs_end, kind);
    }

    fn finish_ident(&mut self, cursor: &mut SliceCursor<'_>, syntax: &SyntaxDef, start: usize, end: usize) {
        if start >= end {
            return;
        }
        let kind = cursor.with_range_bytes(start..end, |word_bytes| {
            let word = core::str::from_utf8(word_bytes).unwrap_or("");
            syntax.classify_word(word)
        });
        if let Some(kind) = kind {
            self.push_span(start, end, kind);
        }
    }

    pub(crate) fn flush_tail(
        &mut self,
        scan: &ScanCursor,
        cursor: &mut SliceCursor<'_>,
        syntax: &SyntaxDef,
        line_end: usize,
    ) {
        let end = scan.pos.min(line_end);
        match scan.mode {
            Mode::Ident { start } if scan.pos >= line_end => {
                self.finish_ident(cursor, syntax, start, end);
            }
            Mode::Block { start, .. } => self.push_span(start, end, TokenKind::Comment),
            Mode::Raw { start, .. }
            | Mode::RawClose { start, .. }
            | Mode::Quote { start, .. } => self.push_span(start, end, TokenKind::String),
            Mode::Number { start, .. } => self.push_span(start, end, TokenKind::Number),
            _ => {}
        }
        self.push_span(self.emitted_pos.max(self.base), end, TokenKind::Normal);
    }
}

fn match_prefix(
    matched: &mut u32,
    line: &mut Line<'_>,
    syntax: &SyntaxDef,
    pos: usize,
    pattern: &[u8],
) -> Result<Option<bool>, ()> {
    if pattern.is_empty() || pattern.len() > line.end - pos {
        return Ok(Some(false));
    }
    let idx = *matched as usize;
    let Some(b) = line.at(pos, idx)? else {
        return Ok(Some(false));
    };
    if !syntax.byte_eq(b, pattern[idx]) {
        return Ok(Some(false));
    }
    *matched += 1;
    Ok((idx + 1 == pattern.len()).then_some(true))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScanCursor {
    pos: usize,
    mode: Mode,
}

impl ScanCursor {
    pub(crate) const fn new(start: usize, state: LexState) -> Self {
        Self {
            pos: start,
            mode: Mode::from_line_state(start, state),
        }
    }

    pub(crate) const fn pos(&self) -> usize {
        self.pos
    }

    pub(crate) fn line_state(&self, syntax: &SyntaxDef) -> LexState {
        self.mode.line_state(syntax)
    }

    pub(crate) fn run(
        mut self,
        doc: &Doc,
        syntax: &SyntaxDef,
        range: Range<usize>,
        budget: Option<usize>,
        charge_slice_seek: bool,
        mut sink: Option<&mut TokenEmit>,
    ) -> (Self, usize) {
        let mut line = Line::new(doc, range.end, budget, charge_slice_seek);
        while self.pos < range.end && line.charge_step() {
            let mut next = self;
            if next.step(&mut line, syntax, sink.as_deref_mut()).is_err() {
                line.refund_step();
                break;
            }
            self = next;
        }
        if let Some(sink) = sink {
            sink.flush_tail(&self, &mut line.cursor, syntax, range.end);
        }
        (self, line.budget.unwrap_or(0))
    }

    fn step(
        &mut self,
        line: &mut Line<'_>,
        syntax: &SyntaxDef,
        mut sink: Option<&mut TokenEmit>,
    ) -> Result<(), ()> {
        let pos = self.pos;
        let block_rules = syntax.block_comments();
        self.mode = match self.mode {
            Mode::Prefix {
                mut kind,
                mut matched,
                after_ident,
            } => {
                let pat = loop {
                    let candidate = match kind {
                        PrefixKind::Heading => syntax.heading_prefix(),
                        PrefixKind::BlockOpen(idx) => {
                            block_rules.get(idx as usize).map(|r| r.open.as_str())
                        }
                        PrefixKind::LineComment => syntax.line_comment(),
                    };
                    if let Some(pat) = candidate {
                        break Some(pat.as_bytes());
                    }
                    match kind.next(syntax) {
                        Some(next) => kind = next,
                        None => break None,
                    }
                };
                if let Some(pat) = pat {
                    match match_prefix(&mut matched, line, syntax, pos, pat)? {
                        Some(true) => match kind {
                            PrefixKind::Heading => {
                                self.pos = line.end;
                                if let Some(sink) = sink.as_deref_mut() {
                                    sink.push_span(pos, line.end, TokenKind::Keyword);
                                }
                                Mode::normal(false)
                            }
                            PrefixKind::LineComment => {
                                self.pos = line.end;
                                if let Some(sink) = sink.as_deref_mut() {
                                    sink.push_span(pos, line.end, TokenKind::Comment);
                                }
                                Mode::normal(false)
                            }
                            PrefixKind::BlockOpen(rule) => {
                                self.pos += pat.len();
                                Mode::Block {
                                    start: pos,
                                    rule,
                                    depth: NonZeroU32::MIN,
                                    opening: false,
                                    matched: 0,
                                }
                            }
                        },
                        Some(false) => {
                            kind.next(syntax).map_or(Mode::Token { after_ident }, |next| {
                                Mode::Prefix {
                                    kind: next,
                                    matched: 0,
                                    after_ident,
                                }
                            })
                        }
                        None => Mode::Prefix {
                            kind,
                            matched,
                            after_ident,
                        },
                    }
                } else {
                    self.token(line, syntax, after_ident, sink.as_deref_mut())?
                }
            }
            Mode::Token { after_ident } => {
                self.token(line, syntax, after_ident, sink.as_deref_mut())?
            }
            Mode::Ident { start } => {
                let b = line.at(pos, 0)?.expect("position within line");
                if syntax.is_ident_byte(b) {
                    self.pos += 1;
                    Mode::Ident { start }
                } else {
                    if let Some(sink) = sink.as_deref_mut() {
                        sink.finish_ident(&mut line.cursor, syntax, start, pos);
                    }
                    Mode::normal(false)
                }
            }
            Mode::Number { start, phase } => {
                self.step_number(line, syntax, sink.as_deref_mut(), start, phase)?
            }
            Mode::Quote {
                start,
                quote,
                escaped,
            } => {
                let b = line.at(pos, 0)?.expect("position within line");
                self.pos += 1;
                if escaped {
                    Mode::Quote {
                        start,
                        quote,
                        escaped: false,
                    }
                } else if b == b'\\' {
                    Mode::Quote {
                        start,
                        quote,
                        escaped: true,
                    }
                } else if b == quote {
                    if let Some(sink) = sink.as_deref_mut() {
                        sink.push_span(start, self.pos, TokenKind::String);
                    }
                    Mode::normal(false)
                } else {
                    Mode::Quote {
                        start,
                        quote,
                        escaped: false,
                    }
                }
            }
            Mode::UnicodeChar {
                start,
                ahead,
                has_hex,
            } => match line.at(pos, ahead)? {
                Some(b) if is_escape_hex(b) => Mode::UnicodeChar {
                    start,
                    ahead: ahead + 1,
                    has_hex: has_hex || b.is_ascii_hexdigit(),
                },
                Some(b'}') if has_hex && line.at(pos, ahead + 1)? == Some(b'\'') => {
                    self.pos += ahead + 2;
                    if let Some(sink) = sink.as_deref_mut() {
                        sink.push_span(start, self.pos, TokenKind::String);
                    }
                    Mode::normal(false)
                }
                _ => {
                    self.pos += ahead;
                    if ahead > 4 {
                        Mode::Ident { start: pos + 1 }
                    } else {
                        Mode::normal(false)
                    }
                }
            },
            Mode::Block {
                start,
                rule,
                depth,
                opening,
                mut matched,
            } => {
                if let Some(bc) = block_rules.get(rule as usize) {
                    let pat = if opening { &bc.open } else { &bc.close }.as_bytes();
                    match match_prefix(&mut matched, line, syntax, pos, pat)? {
                        Some(true) if opening => {
                            self.pos += pat.len();
                            Mode::Block {
                                start,
                                rule,
                                depth: depth.saturating_add(1),
                                opening: false,
                                matched: 0,
                            }
                        }
                        Some(true) => {
                            self.pos += pat.len();
                            NonZeroU32::new(depth.get() - 1).map_or_else(
                                || {
                                    if let Some(sink) = sink.as_deref_mut() {
                                        sink.push_span(start, self.pos, TokenKind::Comment);
                                    }
                                    let after =
                                        pat.last().is_some_and(|&b| syntax.is_ident_byte(b));
                                    Mode::normal(after)
                                },
                                |d| Mode::Block {
                                    start,
                                    rule,
                                    depth: d,
                                    opening: false,
                                    matched: 0,
                                },
                            )
                        }
                        Some(false) if !opening && bc.nested => Mode::Block {
                            start,
                            rule,
                            depth,
                            opening: true,
                            matched: 0,
                        },
                        Some(false) => {
                            self.pos += 1;
                            Mode::Block {
                                start,
                                rule,
                                depth,
                                opening: false,
                                matched: 0,
                            }
                        }
                        None => Mode::Block {
                            start,
                            rule,
                            depth,
                            opening,
                            matched,
                        },
                    }
                } else {
                    Mode::normal(false)
                }
            }
            Mode::RawOpen { start, hashes } => match line.at(pos, 1 + hashes)? {
                Some(b'#') => Mode::RawOpen {
                    start,
                    hashes: hashes.saturating_add(1),
                },
                Some(b'"') => {
                    self.pos += 2 + hashes;
                    Mode::Raw { start, hashes }
                }
                _ => {
                    self.pos += 1 + hashes;
                    if hashes == 0 {
                        Mode::Ident { start }
                    } else {
                        Mode::normal(false)
                    }
                }
            },
            Mode::Raw { start, hashes } => {
                if !syntax.raw_strings() {
                    Mode::normal(false)
                } else if line.at(pos, 0)? == Some(b'"') {
                    if hashes == 0 {
                        self.pos += 1;
                        if let Some(sink) = sink.as_deref_mut() {
                            sink.push_span(start, self.pos, TokenKind::String);
                        }
                        Mode::normal(false)
                    } else {
                        Mode::RawClose {
                            start,
                            hashes,
                            matched: 0,
                        }
                    }
                } else {
                    self.pos += 1;
                    Mode::Raw { start, hashes }
                }
            }
            Mode::RawClose {
                start,
                hashes,
                matched,
            } => {
                if !syntax.raw_strings() {
                    Mode::normal(false)
                } else if matched == hashes {
                    self.pos += 1 + hashes;
                    if let Some(sink) = sink.as_deref_mut() {
                        sink.push_span(start, self.pos, TokenKind::String);
                    }
                    Mode::normal(false)
                } else if line.at(pos, 1 + matched)? == Some(b'#') {
                    Mode::RawClose {
                        start,
                        hashes,
                        matched: matched + 1,
                    }
                } else {
                    self.pos += 1 + matched;
                    Mode::Raw { start, hashes }
                }
            }
        };
        Ok(())
    }

    fn step_number(
        &mut self,
        line: &mut Line<'_>,
        syntax: &SyntaxDef,
        mut sink: Option<&mut TokenEmit>,
        start: usize,
        phase: NumberPhase,
    ) -> Result<Mode, ()> {
        let pos = self.pos;
        let Some(b) = line.at(pos, 0)? else {
            return Ok(Mode::normal(false));
        };
        match phase {
            NumberPhase::RadixPrefix => {
                if matches!(b, b'x' | b'X' | b'b' | b'B' | b'o' | b'O') {
                    self.pos += 1;
                    return Ok(Mode::Number {
                        start,
                        phase: NumberPhase::Digits {
                            has_dot: true,
                            has_exp: true,
                        },
                    });
                }
                self.step_number(
                    line,
                    syntax,
                    sink,
                    start,
                    NumberPhase::Digits {
                        has_dot: false,
                        has_exp: false,
                    },
                )
            }
            NumberPhase::Digits { has_dot, has_exp } => {
                if b.is_ascii_hexdigit() || b == b'_' {
                    if !has_exp && matches!(b, b'e' | b'E') {
                        match line.at(pos, 1)? {
                            Some(d) if d.is_ascii_digit() => {
                                self.pos += 1;
                                return Ok(Mode::Number {
                                    start,
                                    phase: NumberPhase::ExpDigits,
                                });
                            }
                            Some(b'+' | b'-')
                                if line.at(pos, 2)?.is_some_and(|d| d.is_ascii_digit()) =>
                            {
                                self.pos += 1;
                                return Ok(Mode::Number {
                                    start,
                                    phase: NumberPhase::ExpSign,
                                });
                            }
                            _ => {}
                        }
                    }
                    if b.is_ascii_digit() || b == b'_' || (has_dot && has_exp && b.is_ascii_hexdigit()) {
                        self.pos += 1;
                        return Ok(Mode::Number {
                            start,
                            phase: NumberPhase::Digits { has_dot, has_exp },
                        });
                    }
                } else if !has_dot
                    && b == b'.'
                    && line.at(pos, 1)?.is_some_and(|d| d.is_ascii_digit())
                {
                    self.pos += 1;
                    return Ok(Mode::Number {
                        start,
                        phase: NumberPhase::Digits {
                            has_dot: true,
                            has_exp,
                        },
                    });
                }
                if let Some(sink) = sink.as_deref_mut() {
                    sink.push_span(start, pos, TokenKind::Number);
                }
                Ok(Mode::normal(false))
            }
            NumberPhase::ExpSign => {
                self.pos += 1;
                Ok(Mode::Number {
                    start,
                    phase: NumberPhase::ExpDigits,
                })
            }
            NumberPhase::ExpDigits => {
                if b.is_ascii_digit() || b == b'_' {
                    self.pos += 1;
                    Ok(Mode::Number {
                        start,
                        phase: NumberPhase::ExpDigits,
                    })
                } else {
                    if let Some(sink) = sink.as_deref_mut() {
                        sink.push_span(start, pos, TokenKind::Number);
                    }
                    Ok(Mode::normal(false))
                }
            }
        }
    }

    fn token(
        &mut self,
        line: &mut Line<'_>,
        syntax: &SyntaxDef,
        after_ident: bool,
        mut sink: Option<&mut TokenEmit>,
    ) -> Result<Mode, ()> {
        let pos = self.pos;
        let b = line.at(pos, 0)?.expect("position within line");
        if b == b'r' && syntax.raw_strings() {
            return Ok(Mode::RawOpen {
                start: pos,
                hashes: 0,
            });
        }
        if b == b'\'' && syntax.is_string_quote(b'\'') && syntax.single_quote_char_only() {
            let mut rest = [0; 5];
            let count = (line.end - pos - 1).min(rest.len());
            for (i, byte) in rest[..count].iter_mut().enumerate() {
                *byte = line.at(pos, i + 1)?.expect("position within line");
            }
            let rest = &rest[..count];
            if rest.starts_with(b"\\u{") {
                return Ok(Mode::UnicodeChar {
                    start: pos,
                    ahead: 4,
                    has_hex: false,
                });
            }
            if let Some(len) = short_char_literal_len(rest) {
                self.pos += len;
                if let Some(sink) = sink.as_deref_mut() {
                    sink.push_span(pos, self.pos, TokenKind::String);
                }
                return Ok(Mode::normal(false));
            }
            self.pos += 1;
            return Ok(Mode::Ident { start: pos + 1 });
        }
        if syntax.is_string_quote(b) {
            self.pos += 1;
            return Ok(Mode::Quote {
                start: pos,
                quote: b,
                escaped: false,
            });
        }
        if b.is_ascii_digit() && !after_ident {
            self.pos += 1;
            let phase = if b == b'0' {
                NumberPhase::RadixPrefix
            } else {
                NumberPhase::Digits {
                    has_dot: false,
                    has_exp: false,
                }
            };
            return Ok(Mode::Number { start: pos, phase });
        }
        if syntax.is_ident_start_byte(b) {
            self.pos += 1;
            return Ok(Mode::Ident { start: pos });
        }
        self.pos += 1;
        Ok(Mode::normal(syntax.is_ident_byte(b)))
    }
}

const fn is_escape_hex(b: u8) -> bool {
    b.is_ascii_hexdigit() || b == b'_'
}

// Length including both quotes, given the bytes following the opening quote.
fn short_char_literal_len(rest: &[u8]) -> Option<usize> {
    let &first = rest.first()?;
    if first == b'\\' {
        return match rest.get(1)? {
            b'x' => {
                let hex_ok = rest.get(2)?.is_ascii_hexdigit() && rest.get(3)?.is_ascii_hexdigit();
                (hex_ok && rest.get(4) == Some(&b'\'')).then_some(6)
            }
            _ => (rest.get(2) == Some(&b'\'')).then_some(4),
        };
    }
    if first == b'\'' {
        return None;
    }
    let prefix = &rest[..rest.len().min(4)];
    let valid = match core::str::from_utf8(prefix) {
        Ok(s) => s,
        Err(e) => core::str::from_utf8(&prefix[..e.valid_up_to()]).ok()?,
    };
    let ch_len = valid.chars().next()?.len_utf8();
    (rest.get(ch_len) == Some(&b'\'')).then_some(ch_len + 2)
}
