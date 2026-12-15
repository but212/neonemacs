//! Pure state-transition single-line byte-slice lexer (`I-31`).

use alloc::vec::Vec;
use core::num::NonZeroUsize;

use crate::def::{
    SyntaxDef, is_escape_hex, is_ident_byte, is_ident_start_byte, short_char_literal_len,
};
use crate::token::{LexState, TokenKind, TokenSpan};

/// Pure state-transition single-line lexer (I-31).
pub(crate) struct LineLexer<'a> {
    bytes: &'a [u8],
    syntax: &'a SyntaxDef,
    out: Vec<TokenSpan>,
    emitted_pos: usize,
    pos: usize,
    state: LexState,
    comment_bytes: Option<&'a [u8]>,
}

impl<'a> LineLexer<'a> {
    pub(crate) fn new_with_buf(
        syntax: &'a SyntaxDef,
        bytes: &'a [u8],
        state: LexState,
        mut out: Vec<TokenSpan>,
    ) -> Self {
        out.clear();
        let comment_bytes = syntax
            .line_comment()
            .filter(|p| !p.is_empty())
            .map(str::as_bytes);
        Self {
            bytes,
            syntax,
            out,
            emitted_pos: 0,
            pos: 0,
            state,
            comment_bytes,
        }
    }

    fn emit_raw(&mut self, end: usize, kind: TokenKind) {
        if end <= self.emitted_pos {
            return;
        }
        if let Some(last) = self.out.last_mut()
            && last.kind == kind
        {
            last.end = end;
        } else {
            self.out.push(TokenSpan { end, kind });
        }
        self.emitted_pos = end;
    }

    fn push_span(&mut self, start: usize, end: usize, kind: TokenKind) {
        if start >= end {
            return;
        }
        if start > self.emitted_pos {
            self.emit_raw(start, TokenKind::Normal);
        }
        self.emit_raw(end, kind);
    }

    pub(crate) fn tokenize(mut self) -> (Vec<TokenSpan>, LexState) {
        let n = self.bytes.len();
        while self.pos < n {
            match self.state {
                LexState::BlockComment { depth } => {
                    self = self.continue_block_comment(depth);
                    continue;
                }
                LexState::RawString { hashes } => {
                    self = self.continue_raw_string(hashes);
                    continue;
                }
                LexState::Normal => {}
            }
            let (next, entered_block) = self.start_block_comment();
            self = next;
            if entered_block {
                continue;
            }
            let (next, done) = self.consume_comment();
            self = next;
            if done {
                break;
            }
            let (next, started_raw) = self.start_raw_string();
            self = next;
            if started_raw {
                continue;
            }
            let (next, matched_str) = self.consume_string();
            self = next;
            if matched_str {
                continue;
            }
            let (next, matched_num) = self.consume_number();
            self = next;
            if matched_num {
                continue;
            }
            let (next, matched_ident) = self.consume_ident();
            self = next;
            if matched_ident {
                continue;
            }
            self.pos += 1;
        }
        if self.emitted_pos < n {
            self.emit_raw(n, TokenKind::Normal);
        }
        (self.out, self.state)
    }

    fn start_block_comment(mut self) -> (Self, bool) {
        let Some(rule) = self.syntax.block_comment() else {
            return (self, false);
        };
        let open = rule.open.as_bytes();
        if self.bytes[self.pos..].starts_with(open) {
            let start = self.pos;
            let end = start + open.len();
            self.push_span(start, end, TokenKind::Comment);
            self.pos = end;
            self.state = LexState::BlockComment {
                depth: NonZeroUsize::MIN,
            };
            (self, true)
        } else {
            (self, false)
        }
    }

    fn continue_block_comment(mut self, depth: NonZeroUsize) -> Self {
        let Some(rule) = self.syntax.block_comment() else {
            self.state = LexState::Normal;
            return self;
        };
        let (open, close) = (rule.open.as_bytes(), rule.close.as_bytes());
        let start = self.pos;
        let mut depth = depth.get();
        while self.pos < self.bytes.len() && depth > 0 {
            let rest = &self.bytes[self.pos..];
            if rest.starts_with(close) {
                self.pos += close.len();
                depth -= 1;
            } else if rule.nested && rest.starts_with(open) {
                self.pos += open.len();
                depth = depth.saturating_add(1);
            } else {
                self.pos += 1;
            }
        }
        self.push_span(start, self.pos, TokenKind::Comment);
        self.state = NonZeroUsize::new(depth)
            .map_or(LexState::Normal, |depth| LexState::BlockComment { depth });
        self
    }

    fn start_raw_string(mut self) -> (Self, bool) {
        if !self.syntax.raw_strings() || self.bytes[self.pos] != b'r' {
            return (self, false);
        }
        let mut j = self.pos + 1;
        let n = self.bytes.len();
        let mut hashes: usize = 0;
        while j < n && self.bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < n
            && self.bytes[j] == b'"'
            && let Ok(hashes) = u8::try_from(hashes)
        {
            let start = self.pos;
            let end = j + 1;
            self.push_span(start, end, TokenKind::String);
            self.pos = end;
            self.state = LexState::RawString { hashes };
            (self, true)
        } else {
            (self, false)
        }
    }

    fn continue_raw_string(mut self, hashes: u8) -> Self {
        let n = self.bytes.len();
        let needed = usize::from(hashes);
        let start = self.pos;
        let mut j = self.pos;
        while j < n {
            let Some(rel) = memchr::memchr(b'"', &self.bytes[j..]) else {
                break;
            };
            let quote_at = j + rel;
            let after_quote = quote_at + 1;
            if after_quote + needed <= n
                && self.bytes[after_quote..after_quote + needed]
                    .iter()
                    .all(|&b| b == b'#')
            {
                let end = after_quote + needed;
                self.push_span(start, end, TokenKind::String);
                self.pos = end;
                self.state = LexState::Normal;
                return self;
            }
            j = after_quote;
        }
        self.push_span(start, n, TokenKind::String);
        self.pos = n;
        self
    }

    fn consume_comment(mut self) -> (Self, bool) {
        if let Some(prefix) = self.comment_bytes
            && self.bytes[self.pos..].starts_with(prefix)
        {
            let start = self.pos;
            self.push_span(start, self.bytes.len(), TokenKind::Comment);
            (self, true)
        } else {
            (self, false)
        }
    }

    fn consume_string(mut self) -> (Self, bool) {
        let b = self.bytes[self.pos];
        if b != b'"' && b != b'\'' && b != b'`' {
            return (self, false);
        }
        if b == b'\'' && self.syntax.single_quote_char_only() {
            return self.consume_single_quote_char_or_lifetime();
        }
        let quote = b;
        let start = self.pos;
        let mut j = self.pos + 1;
        let n = self.bytes.len();
        while j < n {
            let Some(offset) = memchr::memchr2(quote, b'\\', &self.bytes[j..]) else {
                j = n;
                break;
            };
            j += offset;
            if self.bytes[j] == b'\\' {
                j = (j + 2).min(n);
            } else {
                j += 1;
                break;
            }
        }
        self.push_span(start, j, TokenKind::String);
        self.pos = j;
        (self, true)
    }

    fn consume_single_quote_char_or_lifetime(mut self) -> (Self, bool) {
        if let Some(end) = self.char_literal_end() {
            let start = self.pos;
            self.push_span(start, end, TokenKind::String);
            self.pos = end;
            return (self, true);
        }
        // Not a char literal: consume `'` and any attached lifetime/label identifier as Normal
        // so `'static` is not highlighted as a keyword.
        self.pos += 1;
        let n = self.bytes.len();
        while self.pos < n && is_ident_byte(self.bytes[self.pos]) {
            self.pos += 1;
        }
        (self, true)
    }

    fn char_literal_end(&self) -> Option<usize> {
        let rest = &self.bytes[self.pos + 1..];
        if let Some(hex) = rest.strip_prefix(b"\\u{") {
            let k = hex.iter().take_while(|b| is_escape_hex(**b)).count();
            return hex[k..].starts_with(b"}'").then_some(self.pos + k + 6);
        }
        short_char_literal_len(rest).map(|len| self.pos + len)
    }

    fn consume_number(mut self) -> (Self, bool) {
        let b = self.bytes[self.pos];
        if !b.is_ascii_digit() || (self.pos > 0 && is_ident_byte(self.bytes[self.pos - 1])) {
            return (self, false);
        }
        let start = self.pos;
        let mut j = self.pos;
        let n = self.bytes.len();
        while j < n
            && (self.bytes[j].is_ascii_alphanumeric()
                || self.bytes[j] == b'_'
                || self.bytes[j] == b'.')
        {
            j += 1;
        }
        self.push_span(start, j, TokenKind::Number);
        self.pos = j;
        (self, true)
    }

    fn consume_ident(mut self) -> (Self, bool) {
        let b = self.bytes[self.pos];
        if !is_ident_start_byte(b) {
            return (self, false);
        }
        let start = self.pos;
        let n = self.bytes.len();
        while self.pos < n && is_ident_byte(self.bytes[self.pos]) {
            self.pos += 1;
        }
        let word_bytes = &self.bytes[start..self.pos];
        let word = core::str::from_utf8(word_bytes).unwrap_or("");
        let target_kind = if self.syntax.is_keyword(word) {
            Some(TokenKind::Keyword)
        } else if self.syntax.is_type(word) {
            Some(TokenKind::Type)
        } else {
            None
        };
        if let Some(kind) = target_kind {
            self.push_span(start, self.pos, kind);
        }
        (self, true)
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;

    use super::*;

    fn expand(spans: &[TokenSpan]) -> Vec<TokenKind> {
        let mut out = Vec::new();
        let mut prev = 0;
        for span in spans {
            assert!(span.end > prev, "spans must strictly advance: {spans:?}");
            out.resize(span.end, span.kind);
            prev = span.end;
        }
        out
    }

    fn lex(def: &SyntaxDef, bytes: &[u8], state: LexState) -> (Vec<TokenSpan>, LexState) {
        LineLexer::new_with_buf(def, bytes, state, Vec::new()).tokenize()
    }

    fn syntax_with(
        name: &str,
        ext: &str,
        line_comment: Option<&str>,
        keywords: &[&str],
        types: &[&str],
    ) -> SyntaxDef {
        SyntaxDef::new(
            name,
            vec![ext.to_string()],
            Vec::new(),
            line_comment.map(str::to_string),
            keywords.iter().map(|s| (*s).to_string()).collect(),
            types.iter().map(|s| (*s).to_string()).collect(),
            false,
        )
    }

    #[test]
    fn tokenize_keywords_and_types() {
        let def = syntax_with("rust", "rs", Some("//"), &["let", "mut"], &["i32", "String"]);
        let line = "let mut x: i32 = 42;";
        let (spans, _) = lex(&def, line.as_bytes(), LexState::Normal);
        let tokens = expand(&spans);
        assert_eq!(tokens[0], TokenKind::Keyword);
        assert_eq!(tokens[2], TokenKind::Keyword);
        assert_eq!(tokens[4], TokenKind::Keyword);
        let i32_idx = line.find("i32").unwrap();
        assert_eq!(tokens[i32_idx], TokenKind::Type);
        assert_eq!(tokens[i32_idx + 2], TokenKind::Type);
        let num_idx = line.find("42").unwrap();
        assert_eq!(tokens[num_idx], TokenKind::Number);
    }

    #[test]
    fn tokenize_case_insensitive() {
        let def = SyntaxDef::new(
            "sql",
            vec!["sql".to_string()],
            Vec::new(),
            Some("--".to_string()),
            vec!["select".to_string(), "where".to_string()],
            vec!["int".to_string(), "varchar".to_string()],
            true,
        );
        let line = "SELECT col FROM t WHERE id: INT;";
        let tokens = expand(&lex(&def, line.as_bytes(), LexState::Normal).0);
        assert_eq!(tokens[0], TokenKind::Keyword);
        assert_eq!(tokens[5], TokenKind::Keyword);
        let where_idx = line.find("WHERE").unwrap();
        assert_eq!(tokens[where_idx], TokenKind::Keyword);
        let int_idx = line.find("INT").unwrap();
        assert_eq!(tokens[int_idx], TokenKind::Type);
    }

    #[test]
    fn tokenize_string_and_number() {
        let def = syntax_with("rust", "rs", Some("//"), &[], &[]);
        let line = "let s = \"hello 123\"; let n = 42;";
        let tokens = expand(&lex(&def, line.as_bytes(), LexState::Normal).0);
        let str_start = line.find('"').unwrap();
        let str_end = line.rfind('"').unwrap();
        assert_eq!(tokens[str_start], TokenKind::String);
        assert_eq!(tokens[str_end], TokenKind::String);
        let num_start = line.find("42").unwrap();
        assert_eq!(tokens[num_start], TokenKind::Number);
        assert_eq!(tokens[num_start + 1], TokenKind::Number);
    }

    #[test]
    fn single_quote_char_only_preserves_lifetimes_and_char_literals() {
        let def = SyntaxDef::new(
            "rust",
            vec!["rs".to_string()],
            Vec::new(),
            Some("//".to_string()),
            vec!["fn".to_string(), "static".to_string(), "loop".to_string()],
            vec!["Vec".to_string()],
            false,
        )
        .with_single_quote_char_only(true);

        let line = "fn f<'a, 'static>(x: &'a Vec<u8>, c: char) { 'outer: loop {} }";
        let tokens = expand(&lex(&def, line.as_bytes(), LexState::Normal).0);

        let vec_pos = line.find("Vec").unwrap();
        assert_eq!(&tokens[vec_pos..vec_pos + 3], &[TokenKind::Type; 3]);

        let static_pos = line.find("'static").unwrap();
        assert_eq!(&tokens[static_pos..static_pos + 7], &[TokenKind::Normal; 7]);

        let loop_pos = line.find("loop").unwrap();
        assert_eq!(&tokens[loop_pos..loop_pos + 4], &[TokenKind::Keyword; 4]);

        let chars = "'a' '가' '\\n' '\\'' '\\x7f' '\\u{10FFFF}'";
        let char_tokens = expand(&lex(&def, chars.as_bytes(), LexState::Normal).0);
        for (i, &b) in chars.as_bytes().iter().enumerate() {
            let expected = if b == b' ' {
                TokenKind::Normal
            } else {
                TokenKind::String
            };
            assert_eq!(char_tokens[i], expected, "mismatch at byte {i} ({b:?})");
        }

        let with_invalid_tail = b"'a' \xff";
        let invalid_tail_tokens = expand(&lex(&def, with_invalid_tail, LexState::Normal).0);
        assert_eq!(
            invalid_tail_tokens,
            [
                TokenKind::String,
                TokenKind::String,
                TokenKind::String,
                TokenKind::Normal,
                TokenKind::Normal,
            ]
        );
    }

    #[test]
    fn multiline_block_comment_and_raw_string_transitions() {
        let def = SyntaxDef::new(
            "rust",
            vec!["rs".to_string()],
            Vec::new(),
            Some("//".to_string()),
            vec!["let".to_string()],
            Vec::new(),
            false,
        )
        .with_block_comment("/*", "*/", false)
        .unwrap()
        .with_raw_strings(true);

        let l1 = "let /* open";
        let (spans1, s1) = lex(&def, l1.as_bytes(), LexState::Normal);
        let t1 = expand(&spans1);
        assert_eq!(t1[0], TokenKind::Keyword);
        assert_eq!(t1[4], TokenKind::Comment);
        assert_eq!(
            s1,
            LexState::BlockComment {
                depth: NonZeroUsize::MIN
            }
        );

        let l2 = "still comment */ let x";
        let (spans2, s2) = lex(&def, l2.as_bytes(), s1);
        let t2 = expand(&spans2);
        assert_eq!(t2[0], TokenKind::Comment);
        assert_eq!(t2[15], TokenKind::Comment);
        assert_eq!(t2[17], TokenKind::Keyword);
        assert_eq!(s2, LexState::Normal);

        let r1 = "let s = r#\"multi";
        let (spans_r1, sr1) = lex(&def, r1.as_bytes(), LexState::Normal);
        let tr1 = expand(&spans_r1);
        assert_eq!(tr1[8], TokenKind::String);
        assert_eq!(sr1, LexState::RawString { hashes: 1 });

        let r2 = "line \"#; let y";
        let (spans_r2, sr2) = lex(&def, r2.as_bytes(), sr1);
        let tr2 = expand(&spans_r2);
        assert_eq!(tr2[0], TokenKind::String);
        assert_eq!(tr2[6], TokenKind::String);
        assert_eq!(tr2[9], TokenKind::Keyword);
        assert_eq!(sr2, LexState::Normal);
    }

    #[test]
    fn continue_block_comment_without_spec_resets_to_normal() {
        let def = SyntaxDef::new(
            "plain",
            vec!["txt".to_string()],
            Vec::new(),
            None,
            vec!["let".to_string()],
            Vec::new(),
            false,
        );
        let line = "let x = 1; */";
        let (spans, state) = lex(
            &def,
            line.as_bytes(),
            LexState::BlockComment {
                depth: NonZeroUsize::MIN,
            },
        );
        assert_eq!(state, LexState::Normal);
        assert_eq!(expand(&spans)[0], TokenKind::Keyword);
    }
}
