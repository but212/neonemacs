//! Resumable, state-only lexing for lines that cannot fit in one cache pass.

use crate::Doc;
use crate::def::{
    SyntaxDef, is_escape_hex, is_ident_byte, is_ident_start_byte, short_char_literal_len,
};
use crate::token::LexState;
use core::num::NonZeroUsize;

// D-02: at most 32 entries per node and at least 16 children per non-root internal node.
const SLICE_SEEK_WORK: usize = 32 * (1 + usize::BITS as usize / 4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Probe(usize);

impl Probe {
    const START: Self = Self(0);

    fn prefix(
        &mut self,
        line: &mut Line<'_>,
        pos: usize,
        pattern: &[u8],
    ) -> Result<Option<bool>, ()> {
        if pattern.is_empty()
            || pattern.len() > line.end - pos
            || line.at(pos, self.0)? != Some(pattern[self.0])
        {
            return Ok(Some(false));
        }
        self.0 += 1;
        Ok((self.0 == pattern.len()).then_some(true))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Open(Probe),
    LineComment(Probe),
    Token,
    Ident,
    Number,
    Quote(u8),
    UnicodeChar(usize),
    BlockClose(NonZeroUsize, Probe),
    BlockOpen(NonZeroUsize, Probe),
    RawOpen(u8),
    Raw(u8),
    RawClose { hashes: u8, matched: u8 },
}

impl Mode {
    const NORMAL: Self = Self::Open(Probe::START);

    const fn line_state(self) -> LexState {
        match self {
            Self::BlockClose(depth, _) | Self::BlockOpen(depth, _) => {
                LexState::BlockComment { depth }
            }
            Self::Raw(hashes) | Self::RawClose { hashes, .. } => LexState::RawString { hashes },
            _ => LexState::Normal,
        }
    }
}

struct Line<'a> {
    doc: &'a Doc,
    start: usize,
    end: usize,
    budget: usize,
    slice_start: usize,
    slice: &'a [u8],
}

impl Line<'_> {
    fn at(&mut self, pos: usize, ahead: usize) -> Result<Option<u8>, ()> {
        let Some(offset) = pos.checked_add(ahead).filter(|&offset| offset < self.end) else {
            return Ok(None);
        };
        if let Some(byte) = offset
            .checked_sub(self.slice_start)
            .and_then(|i| self.slice.get(i))
        {
            return Ok(Some(*byte));
        }
        self.budget = self.budget.checked_sub(SLICE_SEEK_WORK).ok_or(())?;
        (self.slice_start, self.slice) =
            self.doc.byte_slice_at(offset).expect("offset within line");
        Ok(Some(self.slice[offset - self.slice_start]))
    }
}

/// Result of advancing a resumable line scan within a work budget (`I-12`, `I-31`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanStep {
    Pending {
        scan: LineStateScan,
        remaining: usize,
    },
    Complete {
        state: LexState,
        remaining: usize,
    },
}

/// An unfinished line. Lookahead probes hold their position across passes and never see the newline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineStateScan {
    pos: usize,
    mode: Mode,
}

impl LineStateScan {
    #[must_use]
    pub const fn new(start: usize, state: LexState) -> Self {
        let mode = match state {
            LexState::Normal => Mode::NORMAL,
            LexState::BlockComment { depth } => Mode::BlockClose(depth, Probe::START),
            LexState::RawString { hashes } => Mode::Raw(hashes),
        };
        Self { pos: start, mode }
    }

    #[must_use]
    pub fn advance(
        mut self,
        doc: &Doc,
        syntax: &SyntaxDef,
        start: usize,
        end: usize,
        budget: usize,
    ) -> ScanStep {
        let mut line = Line {
            doc,
            start,
            end,
            budget,
            slice_start: 0,
            slice: &[],
        };
        while self.pos < end && line.budget != 0 {
            line.budget -= 1;
            // Do not commit a step if it cannot finish its lookahead in this pass.
            let mut next = self;
            if next.step(&mut line, syntax).is_err() {
                break;
            }
            self = next;
        }
        if self.pos == end {
            ScanStep::Complete {
                state: self.mode.line_state(),
                remaining: line.budget,
            }
        } else {
            ScanStep::Pending {
                scan: self,
                remaining: line.budget,
            }
        }
    }

    fn step(&mut self, line: &mut Line<'_>, syntax: &SyntaxDef) -> Result<(), ()> {
        let pos = self.pos;
        let rule = syntax.block_comment();
        self.mode = match self.mode {
            Mode::Open(mut probe) => {
                let open = rule.map_or(&[][..], |r| r.open.as_bytes());
                match probe.prefix(line, pos, open)? {
                    Some(true) => {
                        self.pos += open.len();
                        Mode::BlockClose(NonZeroUsize::MIN, Probe::START)
                    }
                    Some(false) => Mode::LineComment(Probe::START),
                    None => Mode::Open(probe),
                }
            }
            Mode::LineComment(mut probe) => {
                let prefix = syntax.line_comment().unwrap_or_default().as_bytes();
                match probe.prefix(line, pos, prefix)? {
                    Some(true) => {
                        self.pos = line.end;
                        Mode::NORMAL
                    }
                    Some(false) => Mode::Token,
                    None => Mode::LineComment(probe),
                }
            }
            Mode::Token => self.token(line, syntax)?,
            Mode::Ident | Mode::Number => {
                let b = line.at(pos, 0)?.expect("position within line");
                if is_ident_byte(b) || (self.mode == Mode::Number && b == b'.') {
                    self.pos += 1;
                    self.mode
                } else {
                    Mode::NORMAL
                }
            }
            Mode::Quote(quote) => {
                self.pos += 1;
                match line.at(pos, 0)? {
                    Some(b'\\') => {
                        self.pos += usize::from(self.pos < line.end);
                        Mode::Quote(quote)
                    }
                    Some(b) if b == quote => Mode::NORMAL,
                    _ => Mode::Quote(quote),
                }
            }
            Mode::UnicodeChar(ahead) => match line.at(pos, ahead)? {
                Some(b) if is_escape_hex(b) => Mode::UnicodeChar(ahead + 1),
                Some(b'}') if line.at(pos, ahead + 1)? == Some(b'\'') => {
                    self.pos += ahead + 2;
                    Mode::NORMAL
                }
                _ => {
                    // Failed character literal: only the opening apostrophe was consumed.
                    self.pos += 1;
                    Mode::Ident
                }
            },
            Mode::BlockClose(depth, mut probe) => {
                let Some(rule) = rule else {
                    self.mode = Mode::NORMAL;
                    return Ok(());
                };
                match probe.prefix(line, pos, rule.close.as_bytes())? {
                    Some(true) => {
                        self.pos += rule.close.len();
                        NonZeroUsize::new(depth.get() - 1)
                            .map_or(Mode::NORMAL, |d| Mode::BlockClose(d, Probe::START))
                    }
                    Some(false) if rule.nested => Mode::BlockOpen(depth, Probe::START),
                    Some(false) => {
                        self.pos += 1;
                        Mode::BlockClose(depth, Probe::START)
                    }
                    None => Mode::BlockClose(depth, probe),
                }
            }
            Mode::BlockOpen(depth, mut probe) => {
                let rule = rule.expect("nested mode requires a block rule");
                match probe.prefix(line, pos, rule.open.as_bytes())? {
                    Some(true) => {
                        self.pos += rule.open.len();
                        Mode::BlockClose(depth.saturating_add(1), Probe::START)
                    }
                    Some(false) => {
                        self.pos += 1;
                        Mode::BlockClose(depth, Probe::START)
                    }
                    None => Mode::BlockOpen(depth, probe),
                }
            }
            Mode::RawOpen(hashes) => match line.at(pos, 1 + usize::from(hashes))? {
                Some(b'#') if hashes < u8::MAX => Mode::RawOpen(hashes + 1),
                Some(b'"') => {
                    self.pos += 2 + usize::from(hashes);
                    Mode::Raw(hashes)
                }
                _ => {
                    self.pos += 1;
                    Mode::Ident
                }
            },
            Mode::Raw(hashes) => {
                if line.at(pos, 0)? == Some(b'"') {
                    Mode::RawClose { hashes, matched: 0 }
                } else {
                    self.pos += 1;
                    Mode::Raw(hashes)
                }
            }
            Mode::RawClose { hashes, matched } => {
                if matched == hashes {
                    self.pos += 1 + usize::from(hashes);
                    Mode::NORMAL
                } else if line.at(pos, 1 + usize::from(matched))? == Some(b'#') {
                    Mode::RawClose {
                        hashes,
                        matched: matched + 1,
                    }
                } else {
                    self.pos += 1;
                    Mode::Raw(hashes)
                }
            }
        };
        Ok(())
    }

    fn token(&mut self, line: &mut Line<'_>, syntax: &SyntaxDef) -> Result<Mode, ()> {
        let pos = self.pos;
        let b = line.at(pos, 0)?.expect("position within line");
        if b == b'r' && syntax.raw_strings() {
            return Ok(Mode::RawOpen(0));
        }
        if b == b'\'' && syntax.single_quote_char_only() {
            let mut rest = [0; 5];
            let count = (line.end - pos - 1).min(rest.len());
            for (i, byte) in rest[..count].iter_mut().enumerate() {
                *byte = line.at(pos, i + 1)?.expect("position within line");
            }
            let rest = &rest[..count];
            if rest.starts_with(b"\\u{") {
                return Ok(Mode::UnicodeChar(4));
            }
            if let Some(len) = short_char_literal_len(rest) {
                self.pos += len;
                return Ok(Mode::NORMAL);
            }
            self.pos += 1;
            return Ok(Mode::Ident);
        }
        self.pos += 1;
        Ok(match b {
            b'"' | b'\'' | b'`' => Mode::Quote(b),
            b if b.is_ascii_digit()
                && (pos == line.start
                    || !is_ident_byte(line.at(pos - 1, 0)?.unwrap_or_default())) =>
            {
                Mode::Number
            }
            b if is_ident_start_byte(b) => Mode::Ident,
            _ => Mode::NORMAL,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlight_line_with_state;
    use alloc::{format, vec};

    fn dummy_syntax(name: &str, ext: &str) -> SyntaxDef {
        SyntaxDef::new(name, vec![ext.into()], vec![], None, vec![], vec![], false)
    }

    #[test]
    fn fragmented_line_charges_indexed_reads_and_resumes() {
        let syntax = dummy_syntax("test", "test").with_raw_strings(true);
        let mut bytes = vec![b'x'; 2 * weave_tree::MAX_SLICE_BYTES];
        bytes.push(b'"');
        let doc = Doc::from_bytes(&bytes);
        let state = LexState::RawString { hashes: 0 };
        let scan = LineStateScan::new(0, state);
        // One step per x and two for the closing quote, but no room for indexed reads.
        let steps = bytes.len() + 1;
        let ScanStep::Pending { scan, .. } = scan.advance(&doc, &syntax, 0, bytes.len(), steps)
        else {
            panic!("expected pending scan");
        };
        assert!(matches!(
            scan.advance(&doc, &syntax, 0, bytes.len(), steps),
            ScanStep::Complete {
                state: LexState::Normal,
                ..
            }
        ));

        let mut slices = 0;
        let _ = doc
            .try_for_each_slice(0..bytes.len(), |_| {
                slices += 1;
                core::ops::ControlFlow::<()>::Continue(())
            })
            .unwrap();
        assert!(slices > 1);
        let budget = steps + slices * SLICE_SEEK_WORK;
        let scan = LineStateScan::new(0, state);
        assert_eq!(
            scan.advance(&doc, &syntax, 0, bytes.len(), budget),
            ScanStep::Complete {
                state: LexState::Normal,
                remaining: 0,
            }
        );
    }

    #[test]
    fn raw_closer_can_pause_before_a_slice_lookup() {
        let syntax = dummy_syntax("test", "test").with_raw_strings(true);
        let start = weave_tree::MAX_SLICE_BYTES - 2;
        let mut bytes = vec![b'\n'; start];
        bytes.extend_from_slice(b"\"##");
        let doc = Doc::from_bytes(&bytes);
        let scan = LineStateScan::new(start, LexState::RawString { hashes: 2 });
        let ScanStep::Pending { scan, .. } =
            scan.advance(&doc, &syntax, start, bytes.len(), SLICE_SEEK_WORK + 3)
        else {
            panic!("expected pending scan");
        };
        assert!(matches!(
            scan.advance(&doc, &syntax, start, bytes.len(), SLICE_SEEK_WORK + 2),
            ScanStep::Complete {
                state: LexState::Normal,
                ..
            }
        ));
    }

    #[test]
    fn resumed_state_matches_the_tokenizer_at_every_budget_boundary() {
        let syntax = SyntaxDef::new(
            "rust",
            vec!["rs".into()],
            vec![],
            Some("//".into()),
            vec![],
            vec![],
            false,
        )
        .with_block_comment("/*", "*/", true)
        .unwrap()
        .with_single_quote_char_only(true)
        .with_raw_strings(true);
        let fragments = [
            "",
            "/*",
            "*/",
            "//",
            "/",
            "*",
            "r#\"",
            "r##\"",
            "\"#",
            "\"##",
            "r",
            "#",
            "1.",
            "identifier",
            "\"\\\"",
            "`/*`",
            "'a'",
            "'한'",
            "'\\x31'",
            "'\\u{0_f}'",
            "'\\u{bad",
            "'lifetime",
            "'",
            "}",
            "é",
        ];
        for first in fragments {
            for second in fragments {
                // A nonzero line start is significant for number recognition.
                let bytes = format!("n\n{first}{second}");
                let doc = Doc::from_bytes(bytes.as_bytes());
                let end = doc.total_bytes();
                for state in [
                    LexState::Normal,
                    LexState::BlockComment {
                        depth: NonZeroUsize::MIN,
                    },
                    LexState::RawString { hashes: 2 },
                ] {
                    let want = highlight_line_with_state(Some(&syntax), &doc, 2..end, state).1;
                    for allowance in [1, 3, 7] {
                        let mut scan = LineStateScan::new(2, state);
                        let mut got = None;
                        for _ in 0..=(bytes.len() + 1) * 8 {
                            match scan.advance(&doc, &syntax, 2, end, SLICE_SEEK_WORK + allowance) {
                                ScanStep::Pending { scan: next, .. } => scan = next,
                                ScanStep::Complete { state, .. } => {
                                    got = Some(state);
                                    break;
                                }
                            }
                        }
                        assert_eq!(got, Some(want), "{bytes:?}, {state:?}, {allowance}");
                    }
                }
            }
        }
    }
}
