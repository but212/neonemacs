//! Document (`Doc`) highlighting adapter, scratch buffers, and work-budget policies (`D-01`, `D-05`, `I-31`).

use core::num::NonZeroUsize;
use core::ops::Range;

use crate::Doc;
use crate::cursor::SliceCursor;
use crate::def::SyntaxDef;
use crate::lexer::{ScanCursor, TokenEmit};
use crate::token::{LexState, TokenKind, TokenSpans};

impl SyntaxDef {
    /// Pure state-only line scanner: returns the end-of-line [`LexState`] for `range`
    /// starting from `start_state`, without allocating token spans or searching word lists (`I-31`).
    #[must_use]
    pub fn lex_line_state(
        &self,
        doc: &Doc,
        range: Range<usize>,
        start_state: LexState,
    ) -> LexState {
        let total = doc.total_bytes();
        let start = range.start.min(total);
        let end = range.end.min(total);
        if start >= end {
            return start_state;
        }
        if !self.has_multiline_state() {
            return LexState::Normal;
        }
        let (cursor, _) =
            ScanCursor::new(start, start_state).run(doc, self, end, None, false, None);
        cursor.line_state(self)
    }

    /// Tokenizes as far into `range` as `budget` allows into `scratch`, returning `(scratch, end_state)`.
    #[must_use]
    pub fn highlight_line_with_scratch(
        &self,
        text: &Doc,
        range: Range<usize>,
        start_state: LexState,
        budget: usize,
        mut scratch: TokenSpans,
    ) -> (TokenSpans, LexState) {
        let end_state = highlight_line_into_buf(
            Some(self),
            text,
            range,
            start_state,
            Some(budget),
            &mut scratch,
        );
        (scratch, end_state)
    }

    /// Returns `Some(TokenKind::Keyword)` when `start_state == LexState::Normal` and `line`
    /// begins with `heading_prefix`, `Some(TokenKind::Normal)` if the prefix probe exceeds
    /// `budget`, or `None` when normal line lexing should run.
    #[must_use]
    pub fn heading_style_within_budget(
        &self,
        text: &Doc,
        line: Range<usize>,
        start_state: LexState,
        budget: usize,
    ) -> Option<TokenKind> {
        if start_state != LexState::Normal {
            return None;
        }
        let prefix = self.heading_prefix()?.as_bytes();
        let total = text.total_bytes();
        let start = line.start.min(total);
        let end = line
            .start
            .saturating_add(prefix.len())
            .min(line.end)
            .min(total);
        if start >= end {
            return None;
        }
        let range = start..end;
        if range.len() > budget {
            return Some(TokenKind::Normal);
        }
        if range.len() < prefix.len() {
            return None;
        }
        SliceCursor::new(text)
            .with_range_bytes(range, |bytes| {
                bytes.iter().zip(prefix).all(|(&a, &b)| self.byte_eq(a, b))
            })
            .then_some(TokenKind::Keyword)
    }

    /// Extends a visible line prefix to finish a keyword or disambiguate an opener,
    /// clamped to `limit.min(line_end)`.
    #[must_use]
    pub fn highlight_preview_end(
        &self,
        text: &Doc,
        visible_end: usize,
        limit: usize,
        line_end: usize,
    ) -> usize {
        let cap = limit.min(line_end);
        if visible_end >= cap {
            return cap;
        }
        let word_limit = visible_end
            .saturating_add(self.max_word_bytes())
            .min(cap)
            .min(text.total_bytes());
        let mut cursor = SliceCursor::new(text);
        let mut end = visible_end;
        while end < word_limit && self.is_ident_byte(cursor.byte_at(end)) {
            end += 1;
        }
        let block_max = self
            .block_comments()
            .iter()
            .map(|r| r.open.len().max(r.close.len()))
            .max()
            .unwrap_or(0);
        let opener = self.line_comment().map_or(0, str::len).max(block_max);
        end.saturating_add(opener.saturating_sub(1)).min(cap)
    }
}

/// Returns run-length encoded token spans covering `range` after clamping to the document length.
#[must_use]
pub fn highlight_line(syntax: Option<&SyntaxDef>, doc: &Doc, range: Range<usize>) -> TokenSpans {
    highlight_line_with_state(syntax, doc, range, LexState::Normal).0
}

/// Pure state-transition line highlighter: tokenizes `range` starting from `start_state`
/// and returns `(spans, end_state)` (`I-31`).
#[must_use]
pub fn highlight_line_with_state(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
) -> (TokenSpans, LexState) {
    let mut spans = TokenSpans::new();
    let end_state = highlight_line_into_buf(syntax, doc, range, start_state, None, &mut spans);
    (spans, end_state)
}

fn highlight_line_into_buf(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
    budget: Option<usize>,
    spans: &mut TokenSpans,
) -> LexState {
    let total = doc.total_bytes();
    let start = range.start.min(total);
    let end = range.end.min(total);
    if start >= end {
        spans.clear();
        return start_state;
    }
    let Some(syntax) = syntax else {
        return fill_uniform_spans(spans, end - start, TokenKind::Normal);
    };
    if budget == Some(0) {
        spans.clear();
        return start_state;
    }
    let buf = core::mem::take(spans);
    let mut sink = TokenEmit::new(start, buf);
    let (cursor, _) =
        ScanCursor::new(start, start_state).run(doc, syntax, end, budget, false, Some(&mut sink));
    *spans = sink.into_spans();
    cursor.line_state(syntax)
}

fn fill_uniform_spans(spans: &mut TokenSpans, len: usize, kind: TokenKind) -> LexState {
    spans.clear();
    if let Some(len) = NonZeroUsize::new(len) {
        spans.push_mut(len, kind);
    }
    LexState::Normal
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;
    use crate::def::SyntaxRegistry;
    use crate::token::TokenSpan;

    fn expand(spans: &[TokenSpan]) -> Vec<TokenKind> {
        let mut out = Vec::new();
        for &span in spans {
            out.resize(out.len() + span.len().get(), span.kind());
        }
        out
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

    fn heading_def(name: &str, prefix: Option<&str>) -> SyntaxDef {
        SyntaxDef::new(
            name,
            vec!["md".to_string()],
            Vec::new(),
            None,
            vec!["let".to_string()],
            Vec::new(),
            false,
        )
        .try_with_heading_prefix(prefix.map(str::to_owned))
        .unwrap()
    }

    #[test]
    fn registry_highlight_custom_lang() {
        let def = syntax_with("custom", "xyz", Some("#"), &["hello", "world"], &[]);
        let reg = SyntaxRegistry::new().register(def);
        let syntax = reg.find_by_filename("x.xyz");
        let line = "hello 123; # comment";
        let tokens = expand(&highlight_line(
            syntax,
            &Doc::from_bytes(line.as_bytes()),
            0..line.len(),
        ));
        assert_eq!(tokens[0], TokenKind::Keyword);
        assert_eq!(tokens[6], TokenKind::Number);
        assert_eq!(tokens[11], TokenKind::Comment);
    }

    #[test]
    fn highlight_returns_only_requested_bytes_inside_utf8_units() {
        let doc = Doc::from_bytes("é".as_bytes());
        assert_eq!(
            expand(&highlight_line(None, &doc, 1..2)),
            [TokenKind::Normal]
        );

        let def = heading_def("notes", None);
        let doc = Doc::from_bytes("é\"x\"".as_bytes());
        let all = expand(&highlight_line(Some(&def), &doc, 0..doc.total_bytes()));
        for range in [0..1, 1..4, 1..9] {
            assert_eq!(
                expand(&highlight_line(Some(&def), &doc, range.clone())),
                all[range.start..range.end.min(doc.total_bytes())]
            );
        }
    }

    #[test]
    fn budget_tokenizes_prefix_and_zero_budget_is_empty() {
        let def = syntax_with("notes", "md", None, &["let"], &[]);
        let doc = Doc::from_bytes(b"let x = 1");
        assert!(
            def.highlight_line_with_scratch(&doc, 0..9, LexState::Normal, 0, TokenSpans::new())
                .0
                .is_empty()
        );
        // 4 steps: 'l', 'e', 't', and ' ' finishes the "let" identifier.
        let (prefix, _) =
            def.highlight_line_with_scratch(&doc, 0..9, LexState::Normal, 4, TokenSpans::new());
        assert_eq!(prefix.total_len(), 3);
        assert_eq!(expand(&prefix), [TokenKind::Keyword; 3]);
    }

    #[test]
    fn lex_line_state_matches_highlighter_and_preserves_empty_range_state() {
        let rust = syntax_with("rust", "rs", Some("//"), &["let"], &[])
            .with_block_comment("/*", "*/", true)
            .unwrap()
            .with_raw_strings(true);
        let doc = Doc::from_bytes(b"/* outer /* inner\n*/ still\n*/ r#\"raw\nend\"# let");
        let mut state = LexState::Normal;
        for range in [0..17, 18..26, 27..36, 37..46] {
            let expected = highlight_line_with_state(Some(&rust), &doc, range.clone(), state).1;
            let got = rust.lex_line_state(&doc, range, state);
            assert_eq!(got, expected);
            state = got;
        }
        assert_eq!(state, LexState::Normal);

        let carried = LexState::RawString { hashes: 2 };
        assert_eq!(rust.lex_line_state(&doc, 5..5, carried), carried);
        assert_eq!(rust.lex_line_state(&doc, 999..1000, carried), carried);

        let plain = syntax_with("plain", "txt", None, &["let"], &[]);
        assert_eq!(plain.lex_line_state(&doc, 0..5, carried), LexState::Normal);
    }

    #[test]
    fn preview_clamps_to_scan_limit_and_line_end() {
        let def = syntax_with("preview-limit", "test", None, &["let"], &[]);
        let text = Doc::from_bytes(b"let example");
        let end = text.total_bytes();
        assert_eq!(def.highlight_preview_end(&text, 4, 4, end), 4);
        assert_eq!(def.highlight_preview_end(&text, 5, 4, end), 4);
        assert_eq!(def.highlight_preview_end(&text, end, end, end), end);
    }

    #[test]
    fn heading_prefix_and_case_insensitive_comment_work_uniformly() {
        let def = heading_def("notes", Some("#"));
        let doc = Doc::from_bytes(b"# let x");
        let tokens = expand(&highlight_line(Some(&def), &doc, 0..doc.total_bytes()));
        assert!(tokens.iter().all(|&t| t == TokenKind::Keyword));

        let sql = SyntaxDef::new(
            "sql",
            vec!["sql".into()],
            vec![],
            Some("REM ".into()),
            vec!["SELECT".into()],
            vec![],
            true,
        );
        let doc2 = Doc::from_bytes(b"rem comment");
        let tokens2 = expand(&highlight_line(Some(&sql), &doc2, 0..doc2.total_bytes()));
        assert!(tokens2.iter().all(|&t| t == TokenKind::Comment));
    }

    #[test]
    fn custom_ident_extra_numbers_and_quotes_work() {
        let lisp = SyntaxDef::new(
            "lisp",
            vec!["el".into()],
            vec![],
            Some(";".into()),
            vec!["defun".into(), "let-values".into()],
            vec![],
            false,
        )
        .with_ident_extra(b"-?!")
        .with_string_quotes(b"\"");

        let line = b"(defun 'sym let-values 1.5e-3 1..2 \"hi\")";
        let doc = Doc::from_bytes(line);
        let spans = highlight_line(Some(&lisp), &doc, 0..line.len());
        let tokens = expand(&spans);
        assert_eq!(tokens[1], TokenKind::Keyword); // defun
        assert_eq!(tokens[7], TokenKind::Normal); // 'sym not a string!
        assert_eq!(tokens[12], TokenKind::Keyword); // let-values
        assert_eq!(tokens[23], TokenKind::Number); // 1.5e-3
        assert_eq!(tokens[28], TokenKind::Number); // '3'
        assert_eq!(tokens[30], TokenKind::Number); // '1'
        assert_eq!(tokens[31], TokenKind::Normal); // '.'
        assert_eq!(tokens[33], TokenKind::Number); // '2'
        assert_eq!(tokens[35], TokenKind::String); // "hi"
    }
}
