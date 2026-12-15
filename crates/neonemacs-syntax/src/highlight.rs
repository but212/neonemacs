//! Document (`Doc`) highlighting adapter, scratch buffers, and work-budget policies (`D-01`, `D-05`, `I-31`).

use alloc::vec::Vec;
use core::ops::{ControlFlow, Range};

use crate::Doc;
use crate::def::{SyntaxDef, is_ident_byte};
use crate::lexer::LineLexer;
use crate::token::{LexState, TokenKind, TokenSpan};

/// Longest accepted raw-string opener: `r`, up to 255 hashes, then `"`.
const MAX_RAW_STRING_OPENER_BYTES: usize = u8::MAX as usize + 2;

/// Reusable scratch buffers for single-line syntax highlighting (`I-12` value-passing).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HighlightScratch {
    spans: Vec<TokenSpan>,
    multi_buf: Vec<u8>,
}

impl HighlightScratch {
    /// Creates an empty `HighlightScratch` with no heap allocations.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            spans: Vec::new(),
            multi_buf: Vec::new(),
        }
    }

    /// Returns the run-length encoded token spans from the last `highlight_line_with_scratch` call.
    #[must_use]
    pub fn spans(&self) -> &[TokenSpan] {
        &self.spans
    }

    /// Clears both buffers and shrinks any capacity exceeding `max_bytes`.
    #[must_use]
    pub fn trim_to(mut self, max_bytes: usize) -> Self {
        self.spans.clear();
        self.multi_buf.clear();
        let max_spans = max_bytes / core::mem::size_of::<TokenSpan>().max(1);
        if self.spans.capacity() > max_spans {
            self.spans.shrink_to(max_spans);
        }
        if self.multi_buf.capacity() > max_bytes {
            self.multi_buf.shrink_to(max_bytes);
        }
        self
    }
}

impl SyntaxDef {
    /// Charge the non-resumable lexer for input bytes, delimiter probes, and word lookups.
    #[must_use]
    pub fn tokenization_cost(&self, len: usize) -> usize {
        if self.heading_prefix().is_some() {
            return len;
        }
        // A delimiter longer than the line fails the length check without comparing bytes.
        let fitting_len = |d| if d <= len { d } else { 0 };
        // A fitting delimiter can only be compared where enough bytes remain.
        let probe_work = |d: usize| d.saturating_mul((len - d).saturating_add(1));
        let line_comment = fitting_len(self.line_comment().map_or(0, str::len));
        let comparisons = self.block_comment().map_or(probe_work(line_comment), |rule| {
            let open = fitting_len(rule.open.len());
            let close = fitting_len(rule.close.len());
            let by_delimiter = probe_work(open)
                .saturating_add(probe_work(close))
                .saturating_add(probe_work(line_comment));
            // At each position only the normal or the inside-block probes can run.
            let normal = open.saturating_add(line_comment);
            let inside = close.saturating_add(if rule.nested { open } else { 0 });
            by_delimiter.min(len.saturating_mul(normal.max(inside)))
        });
        // Binary search uses at most ceil(log2(count)) + 1 comparisons for a nonempty list.
        // Each comparison examines at most the identifier's bytes, and identifiers don't overlap.
        let search_steps = |count: usize| {
            let depth = usize::BITS - count.saturating_sub(1).leading_zeros();
            depth as usize + usize::from(count != 0)
        };
        let word_work = len.saturating_mul(
            search_steps(self.keyword_count()) + search_steps(self.type_count()),
        );
        len.saturating_add(comparisons).saturating_add(word_work)
    }

    /// Tokenizes a line preview only when its input and configured comparisons fit the budget.
    /// An empty result lets the renderer draw the text without syntax styling.
    #[must_use]
    pub fn highlight_line_within_budget(
        &self,
        text: &Doc,
        range: Range<usize>,
        start_state: LexState,
        budget: usize,
    ) -> Vec<TokenSpan> {
        highlight_line_impl(Some(self), text, range, start_state, Some(budget)).0
    }

    /// Tokenizes a line preview into `scratch`, reusing its internal buffers across calls.
    #[must_use]
    pub fn highlight_line_with_scratch(
        &self,
        text: &Doc,
        range: Range<usize>,
        start_state: LexState,
        budget: usize,
        mut scratch: HighlightScratch,
    ) -> HighlightScratch {
        let _ = highlight_line_into_buf(
            Some(self),
            text,
            range,
            start_state,
            Some(budget),
            &mut scratch.spans,
            &mut scratch.multi_buf,
        );
        scratch
    }

    /// Returns the uniform style for a heading-only definition, or `None` for other definitions.
    /// A prefix probe that exceeds the budget produces `Normal` without scanning the line.
    #[must_use]
    pub fn heading_style_within_budget(
        &self,
        text: &Doc,
        line: Range<usize>,
        budget: usize,
    ) -> Option<TokenKind> {
        let prefix = self.heading_prefix()?.as_bytes();
        let total = text.total_bytes();
        let start = line.start.min(total);
        let end = line
            .start
            .saturating_add(prefix.len())
            .min(line.end)
            .min(total);
        if start >= end {
            return Some(TokenKind::Normal);
        }
        let range = text.floor_boundary(start)..text.ceil_boundary(end);
        Some(if range.len() <= budget {
            heading_style(text, range, prefix)
        } else {
            TokenKind::Normal
        })
    }

    /// Extends a visible line prefix to finish a keyword or disambiguate an opener.
    /// Returns `None` if that requires reaching the scan limit before the physical line end.
    #[must_use]
    pub fn highlight_preview_end(
        &self,
        text: &Doc,
        visible_end: usize,
        limit: usize,
        line_end: usize,
    ) -> Option<usize> {
        if visible_end >= limit {
            return (line_end <= limit).then_some(line_end);
        }
        let word_limit = visible_end
            .saturating_add(self.max_word_bytes())
            .min(limit);
        let mut end = visible_end;
        while end < word_limit && text.byte_at(end).is_some_and(is_ident_byte) {
            end += 1;
        }
        let raw_opener = if self.raw_strings() {
            MAX_RAW_STRING_OPENER_BYTES
        } else {
            0
        };
        let opener = raw_opener
            .max(self.line_comment().map_or(0, str::len))
            .max(self.block_comment().map_or(0, |rule| rule.open.len()));
        let lookahead = end.saturating_add(opener.saturating_sub(1)).min(line_end);
        (lookahead < limit || (lookahead == limit && limit == line_end)).then_some(lookahead)
    }
}

/// Returns run-length encoded token spans covering `range` after clamping to the document length.
///
/// Reads complete units at the range edges without returning their extra bytes.
/// The lexer borrows the input bytes when they reside within a single `ByteSlice`.
#[must_use]
pub fn highlight_line(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
) -> Vec<TokenSpan> {
    highlight_line_with_state(syntax, doc, range, LexState::Normal).0
}

/// Pure state-transition line highlighter: tokenizes `range` starting from `start_state`
/// and returns `(spans, end_state)` (I-31).
#[must_use]
pub fn highlight_line_with_state(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
) -> (Vec<TokenSpan>, LexState) {
    highlight_line_impl(syntax, doc, range, start_state, None)
}

fn highlight_line_impl(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
    budget: Option<usize>,
) -> (Vec<TokenSpan>, LexState) {
    let mut spans = Vec::new();
    let mut multi_buf = Vec::new();
    let end_state = highlight_line_into_buf(
        syntax,
        doc,
        range,
        start_state,
        budget,
        &mut spans,
        &mut multi_buf,
    );
    (spans, end_state)
}

fn highlight_line_into_buf(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
    budget: Option<usize>,
    spans: &mut Vec<TokenSpan>,
    multi_buf: &mut Vec<u8>,
) -> LexState {
    let total = doc.total_bytes();
    let start = range.start.min(total);
    let end = range.end.min(total);
    if start >= end {
        spans.clear();
        return start_state;
    }
    let len = end - start;
    let Some(syntax) = syntax else {
        spans.clear();
        spans.push(TokenSpan {
            end: len,
            kind: TokenKind::Normal,
        });
        return LexState::Normal;
    };

    let aligned_start = doc.floor_boundary(start);
    let aligned = aligned_start..doc.ceil_boundary(end);
    if budget.is_some_and(|limit| syntax.tokenization_cost(aligned.len()) > limit) {
        spans.clear();
        return start_state;
    }
    let end_state = highlight_aligned_into(syntax, doc, aligned, start_state, spans, multi_buf);
    clip_spans(spans, start - aligned_start, len);
    end_state
}

fn clip_spans(spans: &mut Vec<TokenSpan>, skip: usize, len: usize) {
    if len == 0 {
        spans.clear();
        return;
    }
    let mut write_idx = 0;
    for read_idx in 0..spans.len() {
        let span = spans[read_idx];
        if span.end <= skip {
            continue;
        }
        let end = (span.end - skip).min(len);
        spans[write_idx] = TokenSpan {
            end,
            kind: span.kind,
        };
        write_idx += 1;
        if end == len {
            break;
        }
    }
    spans.truncate(write_idx);
}

fn highlight_aligned_into(
    syntax: &SyntaxDef,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
    spans: &mut Vec<TokenSpan>,
    multi_buf: &mut Vec<u8>,
) -> LexState {
    if let Some(prefix) = syntax.heading_prefix() {
        spans.clear();
        spans.push(TokenSpan {
            end: range.len(),
            kind: heading_style(doc, range, prefix.as_bytes()),
        });
        return LexState::Normal;
    }
    let len = range.len();

    let mut single_slice_state: Option<LexState> = None;
    multi_buf.clear();
    let _ = doc.try_for_each_slice(range, |chunk| {
        if multi_buf.is_empty() && chunk.len() == len {
            let buf = core::mem::take(spans);
            let (out, state) = LineLexer::new_with_buf(syntax, chunk, start_state, buf).tokenize();
            *spans = out;
            single_slice_state = Some(state);
            return ControlFlow::Break(());
        }
        if multi_buf.is_empty() {
            multi_buf.reserve(len);
        }
        multi_buf.extend_from_slice(chunk);
        ControlFlow::Continue(())
    });

    single_slice_state.unwrap_or_else(|| {
        let buf = core::mem::take(spans);
        let (out, state) = LineLexer::new_with_buf(syntax, multi_buf, start_state, buf).tokenize();
        *spans = out;
        state
    })
}

fn heading_style(doc: &Doc, range: Range<usize>, prefix: &[u8]) -> TokenKind {
    let mut matched = 0usize;
    let mut is_heading = false;
    if range.len() >= prefix.len() {
        let _ = doc.try_for_each_slice(range, |chunk| {
            let need = prefix.len() - matched;
            let take = chunk.len().min(need);
            if chunk[..take] != prefix[matched..matched + take] {
                return ControlFlow::Break(());
            }
            matched += take;
            if matched == prefix.len() {
                is_heading = true;
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
    }
    if is_heading {
        TokenKind::Keyword
    } else {
        TokenKind::Normal
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::{String, ToString};
    use alloc::vec;

    use super::*;
    use crate::def::SyntaxRegistry;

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
        .with_heading_prefix(prefix.map(str::to_owned))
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
    fn budget_charges_complete_utf8_units_but_returns_only_requested_bytes() {
        let def = heading_def("notes", Some("가"));
        let doc = Doc::from_bytes("가".as_bytes());
        assert!(
            def.highlight_line_within_budget(&doc, 1..2, LexState::Normal, 2)
                .is_empty()
        );
        assert_eq!(
            expand(&def.highlight_line_within_budget(&doc, 1..2, LexState::Normal, 3)),
            [TokenKind::Keyword]
        );
    }

    #[test]
    fn preview_stops_at_the_scan_limit_unless_it_is_the_line_end() {
        let def = syntax_with("preview-limit", "test", None, &["let"], &[]);
        let text = Doc::from_bytes(b"let example");
        let end = text.total_bytes();
        assert_eq!(def.highlight_preview_end(&text, 4, 4, end), None);
        assert_eq!(def.highlight_preview_end(&text, 5, 4, end), None);
        assert_eq!(def.highlight_preview_end(&text, end, end, end), Some(end));
    }

    #[test]
    fn preview_finishes_a_word_from_either_dictionary() {
        let text = Doc::from_bytes(b"LongWord rest");
        for (keywords, types) in [
            (&["let"][..], &["LongWord"][..]),
            (&["LongWord"][..], &["let"][..]),
        ] {
            let def = syntax_with("test", "test", None, keywords, types);
            assert_eq!(
                def.highlight_preview_end(&text, 2, 10, text.total_bytes()),
                Some(8)
            );
        }
    }

    #[test]
    fn delimiters_that_fit_at_most_once_do_not_suppress_keywords() {
        let mut line = [b' '; 512];
        line[..3].copy_from_slice(b"let");
        let doc = Doc::from_bytes(&line);
        let syntax = |line_comment: Option<String>| {
            syntax_with("demo", "demo", line_comment.as_deref(), &["let"], &[])
        };
        for len in [line.len(), line.len() + 1] {
            let long = "#".repeat(len);
            for (kind, def) in [
                ("line comment", syntax(Some(long.clone()))),
                (
                    "block opener",
                    syntax(None)
                        .with_block_comment(long.as_str(), "*/", true)
                        .unwrap(),
                ),
                (
                    "block closer",
                    syntax(None)
                        .with_block_comment("/*", long.as_str(), false)
                        .unwrap(),
                ),
            ] {
                let preview = expand(&def.highlight_line_within_budget(
                    &doc,
                    0..line.len(),
                    LexState::Normal,
                    256 * 1024,
                ));
                assert_eq!(preview.first(), Some(&TokenKind::Keyword), "{kind}, {len}");
            }
        }
    }

    #[test]
    fn heading_prefix_colors_the_whole_line_and_nothing_else() {
        let def = heading_def("notes", Some("#"));
        let heading = expand(&highlight_line(Some(&def), &Doc::from_bytes(b"# let"), 0..5));
        assert!(heading.iter().all(|t| *t == TokenKind::Keyword));
        let other = expand(&highlight_line(
            Some(&def),
            &Doc::from_bytes(b"x # let"),
            0..7,
        ));
        assert!(other.iter().all(|t| *t == TokenKind::Normal));
    }

    #[test]
    fn a_syntax_named_markdown_has_no_special_case_without_heading_prefix() {
        let def = heading_def("markdown", None);
        let heading = expand(&highlight_line(Some(&def), &Doc::from_bytes(b"# x"), 0..3));
        assert!(heading.iter().all(|t| *t == TokenKind::Normal));
        let kw = expand(&highlight_line(Some(&def), &Doc::from_bytes(b"let"), 0..3));
        assert!(kw.iter().all(|t| *t == TokenKind::Keyword));
    }

    #[test]
    fn empty_or_inverted_range_inside_multibyte_char_returns_empty() {
        let def = heading_def("notes", Some("#"));
        let doc = Doc::from_bytes("가".as_bytes());
        assert!(highlight_line(None, &doc, 1..1).is_empty());
        assert!(highlight_line(Some(&def), &doc, 1..1).is_empty());
        assert!(highlight_line(None, &doc, Range { start: 2, end: 1 }).is_empty());
        assert!(highlight_line(Some(&def), &doc, Range { start: 2, end: 1 }).is_empty());
    }

    #[test]
    fn highlight_line_with_scratch_matches_within_budget_and_reuses_capacity() {
        let def = SyntaxDef::new(
            "rust",
            vec!["rs".to_string()],
            Vec::new(),
            Some("//".to_string()),
            vec!["let".to_string(), "fn".to_string()],
            vec!["usize".to_string()],
            false,
        );
        let long_line = "let x: usize = 42; // trailing comment";
        let short_line = "fn main() {}";
        let half = long_line.len() / 2;
        let doc_multi = Doc::from_bytes(&long_line.as_bytes()[..half])
            .apply(weave_tree::Replace {
                offset: half,
                delete_len: 0,
                insert: Doc::from_bytes(&long_line.as_bytes()[half..]),
            })
            .expect("valid insert")
            .0;

        let expected_long = def.highlight_line_within_budget(
            &doc_multi,
            0..long_line.len(),
            LexState::Normal,
            4096,
        );
        let mut scratch = HighlightScratch::new();
        scratch = def.highlight_line_with_scratch(
            &doc_multi,
            0..long_line.len(),
            LexState::Normal,
            4096,
            scratch,
        );
        assert_eq!(scratch.spans(), expected_long.as_slice());
        assert!(scratch.spans().len() < long_line.len());
        let cap_after_long = scratch.spans.capacity();
        assert!(cap_after_long >= expected_long.len());

        let doc_short = Doc::from_bytes(short_line.as_bytes());
        let expected_short = def.highlight_line_within_budget(
            &doc_short,
            0..short_line.len(),
            LexState::Normal,
            4096,
        );
        scratch = def.highlight_line_with_scratch(
            &doc_short,
            0..short_line.len(),
            LexState::Normal,
            4096,
            scratch,
        );
        assert_eq!(scratch.spans(), expected_short.as_slice());
        assert_eq!(scratch.spans.capacity(), cap_after_long);

        // Over-budget clears spans without losing capacity.
        scratch = def.highlight_line_with_scratch(
            &doc_multi,
            0..long_line.len(),
            LexState::Normal,
            1,
            scratch,
        );
        assert!(scratch.spans().is_empty());

        // trim_to shrinks oversized buffers down to cap.
        scratch = scratch.trim_to(16);
        assert!(scratch.spans().is_empty());
        assert!(scratch.spans.capacity() <= 1);
        assert!(scratch.multi_buf.capacity() <= 16);
    }
}
