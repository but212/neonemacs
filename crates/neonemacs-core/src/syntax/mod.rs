//! 1-pass lightweight syntax tokenizer for buffer display (§5, I-22).
//! Pure: no regex, no heap bloat, no external crate dependencies.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::num::NonZeroUsize;

pub(crate) mod line_state;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TokenKind {
    #[default]
    Normal,
    Keyword,
    Type,
    String,
    Comment,
    Number,
}

/// Reusable scratch buffers for single-line syntax highlighting (`I-18` value-passing).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HighlightScratch {
    tokens: Vec<TokenKind>,
    multi_buf: Vec<u8>,
}

impl HighlightScratch {
    /// Creates an empty `HighlightScratch` with no heap allocations.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tokens: Vec::new(),
            multi_buf: Vec::new(),
        }
    }

    /// Returns the highlighted token kinds from the last `highlight_line_with_scratch` call.
    #[must_use]
    pub fn tokens(&self) -> &[TokenKind] {
        &self.tokens
    }

    /// Clears both buffers and shrinks any capacity exceeding `max_bytes`.
    #[must_use]
    pub fn trim_to(mut self, max_bytes: usize) -> Self {
        self.tokens.clear();
        self.multi_buf.clear();
        let max_tokens = max_bytes / core::mem::size_of::<TokenKind>().max(1);
        if self.tokens.capacity() > max_tokens {
            self.tokens.shrink_to(max_tokens);
        }
        if self.multi_buf.capacity() > max_bytes {
            self.multi_buf.shrink_to(max_bytes);
        }
        self
    }
}

/// Line-boundary lexer state for multi-line constructs (I-51).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LexState {
    #[default]
    Normal,
    BlockComment {
        depth: NonZeroUsize,
    },
    RawString {
        hashes: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockComment {
    open: String,
    close: String,
    nested: bool,
}

/// Definition of syntax highlighting rules for a language (I-27, I-49).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxDef {
    data: Arc<SyntaxData>,
    /// When true, `'` only highlights single-character literals (`'a'`, `'\n'`) as strings so
    /// lifetimes and labels (`'a`, `'static`) are not tokenized as strings.
    single_quote_char_only: bool,
    /// When true, `r#"..."#` raw strings are tokenized across lines.
    raw_strings: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyntaxData {
    name: String,
    extensions: Vec<String>,
    filenames: Vec<String>,
    line_comment: Option<String>,
    block_comment: Option<BlockComment>,
    keywords: Vec<String>,
    types: Vec<String>,
    max_word_bytes: usize,
    case_insensitive: bool,
    /// A line starting with this prefix is a heading, drawn whole as a keyword. A definition with
    /// a heading prefix does no other highlighting (I-49).
    heading_prefix: Option<String>,
}

impl SyntaxDef {
    /// Longest accepted raw-string opener: `r`, up to 255 hashes, then `"`.
    const MAX_RAW_STRING_OPENER_BYTES: usize = u8::MAX as usize + 2;

    /// Creates a validated and normalized `SyntaxDef` (I-49, I-50).
    ///
    /// # Panics
    /// Panics if `name` is empty or if both `extensions` and `filenames` are empty.
    pub fn new(
        name: impl Into<String>,
        extensions: Vec<String>,
        filenames: Vec<String>,
        line_comment: Option<String>,
        mut keywords: Vec<String>,
        mut types: Vec<String>,
        case_insensitive: bool,
    ) -> Self {
        let name = name.into();
        assert!(!name.trim().is_empty(), "syntax name must not be empty");
        assert!(
            !extensions.is_empty() || !filenames.is_empty(),
            "syntax spec must have at least one extension or filename (I-49)"
        );

        if case_insensitive {
            for k in &mut keywords {
                k.make_ascii_lowercase();
            }
            for t in &mut types {
                t.make_ascii_lowercase();
            }
        }
        keywords.sort_unstable();
        keywords.dedup();
        types.sort_unstable();
        types.dedup();
        let max_word_bytes = keywords
            .iter()
            .chain(&types)
            .map(String::len)
            .max()
            .unwrap_or(0);

        Self {
            data: Arc::new(SyntaxData {
                name,
                extensions,
                filenames,
                line_comment,
                block_comment: None,
                keywords,
                types,
                max_word_bytes,
                case_insensitive,
                heading_prefix: None,
            }),
            single_quote_char_only: false,
            raw_strings: false,
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.data.name
    }

    #[must_use]
    pub fn line_comment(&self) -> Option<&str> {
        self.data.line_comment.as_deref()
    }

    /// Whether a line's highlighting can depend on preceding lines.
    #[must_use]
    pub fn has_multiline_state(&self) -> bool {
        self.data.heading_prefix.is_none()
            && (self.data.block_comment.is_some() || self.raw_strings)
    }

    /// Charge the non-resumable lexer for input bytes, delimiter probes, and word lookups.
    pub(crate) fn tokenization_cost(&self, len: usize) -> usize {
        if self.heading_prefix().is_some() {
            return len;
        }
        // A delimiter longer than the line fails the length check without comparing bytes.
        let fitting_len = |d| if d <= len { d } else { 0 };
        // A fitting delimiter can only be compared where enough bytes remain.
        let probe_work = |d: usize| d.saturating_mul((len - d).saturating_add(1));
        let line_comment = fitting_len(self.line_comment().map_or(0, str::len));
        let comparisons =
            self.data
                .block_comment
                .as_ref()
                .map_or(probe_work(line_comment), |rule| {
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
            search_steps(self.data.keywords.len()) + search_steps(self.data.types.len()),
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
    ) -> Vec<TokenKind> {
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
            &mut scratch.tokens,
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
        if prefix.is_empty() {
            return Some(TokenKind::Keyword);
        }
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
            .saturating_add(self.data.max_word_bytes)
            .min(limit);
        let mut end = visible_end;
        while end < word_limit && text.byte_at(end).is_some_and(is_ident_byte) {
            end += 1;
        }
        let raw_opener = if self.raw_strings {
            Self::MAX_RAW_STRING_OPENER_BYTES
        } else {
            0
        };
        let opener = raw_opener.max(self.line_comment().map_or(0, str::len)).max(
            self.data
                .block_comment
                .as_ref()
                .map_or(0, |rule| rule.open.len()),
        );
        let lookahead = end.saturating_add(opener.saturating_sub(1)).min(line_end);
        (lookahead < limit || (lookahead == limit && limit == line_end)).then_some(lookahead)
    }

    #[must_use]
    pub fn heading_prefix(&self) -> Option<&str> {
        self.data.heading_prefix.as_deref()
    }

    #[must_use]
    pub const fn single_quote_char_only(&self) -> bool {
        self.single_quote_char_only
    }

    /// Sets the block-comment delimiters, optionally allowing nested comments.
    ///
    /// # Errors
    /// Returns an error if either delimiter is empty or, with nesting enabled, the closer
    /// prefixes the opener.
    pub fn with_block_comment(
        mut self,
        open: impl Into<String>,
        close: impl Into<String>,
        nested: bool,
    ) -> Result<Self, String> {
        let (open, close) = (open.into(), close.into());
        if open.is_empty() || close.is_empty() {
            return Err(String::from("block_comment delimiters must not be empty"));
        }
        if nested && open.starts_with(&close) {
            return Err(String::from(
                "nested_block_comments requires that the closer not prefix the opener",
            ));
        }
        Arc::make_mut(&mut self.data).block_comment = Some(BlockComment {
            open,
            close,
            nested,
        });
        Ok(self)
    }

    #[must_use]
    pub const fn with_raw_strings(mut self, enabled: bool) -> Self {
        self.raw_strings = enabled;
        self
    }

    #[must_use]
    pub fn with_heading_prefix(mut self, prefix: Option<String>) -> Self {
        Arc::make_mut(&mut self.data).heading_prefix = prefix;
        self
    }

    #[must_use]
    pub const fn with_single_quote_char_only(mut self, enabled: bool) -> Self {
        self.single_quote_char_only = enabled;
        self
    }

    fn contains_word(&self, list: &[String], word: &str) -> bool {
        if self.data.case_insensitive {
            list.binary_search_by(|k| cmp_ignore_ascii_case(k.as_str(), word))
                .is_ok()
        } else {
            list.binary_search_by(|k| k.as_str().cmp(word)).is_ok()
        }
    }

    /// Checks if a word is a keyword using binary search in $O(\log K)$ (I-50).
    #[must_use]
    pub fn is_keyword(&self, word: &str) -> bool {
        self.contains_word(&self.data.keywords, word)
    }

    /// Checks if a word is a type using binary search in $O(\log T)$ (I-50).
    #[must_use]
    pub fn is_type(&self, word: &str) -> bool {
        self.contains_word(&self.data.types, word)
    }
}

fn cmp_ignore_ascii_case(a: &str, b: &str) -> core::cmp::Ordering {
    let a_bytes = a.bytes().map(|b| b.to_ascii_lowercase());
    let b_bytes = b.bytes().map(|b| b.to_ascii_lowercase());
    a_bytes.cmp(b_bytes)
}

/// Registry storing syntax definitions for languages (I-27).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyntaxRegistry {
    languages: Vec<SyntaxDef>,
}

impl SyntaxRegistry {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            languages: Vec::new(),
        }
    }

    #[must_use]
    pub fn register(mut self, def: SyntaxDef) -> Self {
        if let Some(pos) = self.languages.iter().position(|l| l.name() == def.name()) {
            self.languages[pos] = def;
        } else {
            self.languages.push(def);
        }
        self
    }

    /// Finds the syntax definition matching the file or buffer name.
    /// Priority (I-49): Exact basename match against `filenames` > extension match against `extensions`.
    #[must_use]
    pub fn find_by_filename<'a>(&'a self, name: &str) -> Option<&'a SyntaxDef> {
        let basename = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if basename.is_empty() {
            return None;
        }

        // 1. Exact basename match against filenames
        if let Some(def) = self
            .languages
            .iter()
            .find(|l| l.data.filenames.iter().any(|f| f == basename))
        {
            return Some(def);
        }

        // 2. Extension match
        let ext = basename.rsplit('.').next().unwrap_or("");
        if ext.is_empty() || ext == basename {
            return None;
        }
        self.languages
            .iter()
            .find(|l| l.data.extensions.iter().any(|e| e == ext))
    }
}

use core::ops::{ControlFlow, Range};

use crate::Doc;

/// Returns one token per byte of `range` after clamping to the document length.
///
/// Reads complete units at the range edges without returning their extra tokens.
/// The lexer borrows the input bytes when they reside within a single `ByteSlice`.
#[must_use]
pub fn highlight_line(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
) -> Vec<TokenKind> {
    highlight_line_with_state(syntax, doc, range, LexState::Normal).0
}

/// Pure state-transition line highlighter: tokenizes `range` starting from `start_state`
/// and returns `(tokens, end_state)` (I-51).
#[must_use]
pub fn highlight_line_with_state(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
) -> (Vec<TokenKind>, LexState) {
    highlight_line_impl(syntax, doc, range, start_state, None)
}

fn highlight_line_impl(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
    budget: Option<usize>,
) -> (Vec<TokenKind>, LexState) {
    let mut tokens = Vec::new();
    let mut multi_buf = Vec::new();
    let end_state = highlight_line_into_buf(
        syntax,
        doc,
        range,
        start_state,
        budget,
        &mut tokens,
        &mut multi_buf,
    );
    (tokens, end_state)
}

fn highlight_line_into_buf(
    syntax: Option<&SyntaxDef>,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
    budget: Option<usize>,
    tokens: &mut Vec<TokenKind>,
    multi_buf: &mut Vec<u8>,
) -> LexState {
    let total = doc.total_bytes();
    let start = range.start.min(total);
    let end = range.end.min(total);
    if start >= end {
        tokens.clear();
        return start_state;
    }
    let len = end - start;
    let Some(syntax) = syntax else {
        tokens.clear();
        tokens.resize(len, TokenKind::Normal);
        return LexState::Normal;
    };

    let aligned_start = doc.floor_boundary(start);
    let aligned = aligned_start..doc.ceil_boundary(end);
    if budget.is_some_and(|limit| syntax.tokenization_cost(aligned.len()) > limit) {
        tokens.clear();
        return start_state;
    }
    let end_state = highlight_aligned_into(syntax, doc, aligned, start_state, tokens, multi_buf);
    if start != aligned_start {
        let skip = start - aligned_start;
        tokens.copy_within(skip..skip + len, 0);
    }
    tokens.truncate(len);
    end_state
}

fn highlight_aligned_into(
    syntax: &SyntaxDef,
    doc: &Doc,
    range: Range<usize>,
    start_state: LexState,
    tokens: &mut Vec<TokenKind>,
    multi_buf: &mut Vec<u8>,
) -> LexState {
    if let Some(prefix) = syntax.heading_prefix() {
        tokens.clear();
        tokens.resize(range.len(), heading_style(doc, range, prefix.as_bytes()));
        return LexState::Normal;
    }
    let len = range.len();

    let mut single_slice_state: Option<LexState> = None;
    multi_buf.clear();
    let _ = doc.try_for_each_slice(range, |chunk| {
        if multi_buf.is_empty() && chunk.len() == len {
            let buf = core::mem::take(tokens);
            let (out, state) = LineLexer::new_with_buf(syntax, chunk, start_state, buf).tokenize();
            *tokens = out;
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
        let buf = core::mem::take(tokens);
        let (out, state) = LineLexer::new_with_buf(syntax, multi_buf, start_state, buf).tokenize();
        *tokens = out;
        state
    })
}

/// Pure state-transition single-line lexer (I-51).
struct LineLexer<'a> {
    bytes: &'a [u8],
    syntax: &'a SyntaxDef,
    out: Vec<TokenKind>,
    pos: usize,
    state: LexState,
    comment_bytes: Option<&'a [u8]>,
}

impl<'a> LineLexer<'a> {
    fn new_with_buf(
        syntax: &'a SyntaxDef,
        bytes: &'a [u8],
        state: LexState,
        mut out: Vec<TokenKind>,
    ) -> Self {
        out.clear();
        out.resize(bytes.len(), TokenKind::Normal);
        let comment_bytes = syntax
            .line_comment()
            .filter(|p| !p.is_empty())
            .map(str::as_bytes);
        Self {
            bytes,
            syntax,
            out,
            pos: 0,
            state,
            comment_bytes,
        }
    }

    fn tokenize(mut self) -> (Vec<TokenKind>, LexState) {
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
        (self.out, self.state)
    }

    fn start_block_comment(mut self) -> (Self, bool) {
        let Some(rule) = &self.syntax.data.block_comment else {
            return (self, false);
        };
        let open = rule.open.as_bytes();
        if self.bytes[self.pos..].starts_with(open) {
            let end = self.pos + open.len();
            self.out[self.pos..end].fill(TokenKind::Comment);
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
        let Some(rule) = &self.syntax.data.block_comment else {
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
        self.out[start..self.pos].fill(TokenKind::Comment);
        self.state = NonZeroUsize::new(depth)
            .map_or(LexState::Normal, |depth| LexState::BlockComment { depth });
        self
    }

    fn start_raw_string(mut self) -> (Self, bool) {
        if !self.syntax.raw_strings || self.bytes[self.pos] != b'r' {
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
            let end = j + 1;
            self.out[self.pos..end].fill(TokenKind::String);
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
                self.out[self.pos..end].fill(TokenKind::String);
                self.pos = end;
                self.state = LexState::Normal;
                return self;
            }
            j = after_quote;
        }
        self.out[self.pos..].fill(TokenKind::String);
        self.pos = n;
        self
    }

    fn consume_comment(mut self) -> (Self, bool) {
        if let Some(prefix) = self.comment_bytes
            && self.bytes[self.pos..].starts_with(prefix)
        {
            self.out[self.pos..].fill(TokenKind::Comment);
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
        if b == b'\'' && self.syntax.single_quote_char_only {
            return self.consume_single_quote_char_or_lifetime();
        }
        let quote = b;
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
        self.out[self.pos..j].fill(TokenKind::String);
        self.pos = j;
        (self, true)
    }

    fn consume_single_quote_char_or_lifetime(mut self) -> (Self, bool) {
        if let Some(end) = self.char_literal_end() {
            self.out[self.pos..end].fill(TokenKind::String);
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
        let mut j = self.pos;
        let n = self.bytes.len();
        while j < n
            && (self.bytes[j].is_ascii_alphanumeric()
                || self.bytes[j] == b'_'
                || self.bytes[j] == b'.')
        {
            self.out[j] = TokenKind::Number;
            j += 1;
        }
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
            self.out[start..self.pos].fill(kind);
        }
        (self, true)
    }
}

fn heading_style(doc: &Doc, range: Range<usize>, prefix: &[u8]) -> TokenKind {
    let mut matched = 0usize;
    let mut is_heading = prefix.is_empty();
    if !is_heading && range.len() >= prefix.len() {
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

const fn is_ident_start_byte(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;

    use super::*;
    use alloc::borrow::ToOwned;

    /// The language name that `name` (a file or buffer name) resolves to (I-49).
    fn lang<'a>(reg: &'a SyntaxRegistry, name: &str) -> Option<&'a str> {
        reg.find_by_filename(name).map(SyntaxDef::name)
    }

    #[test]
    fn registry_detect_lang() {
        let reg = SyntaxRegistry::new().register(SyntaxDef::new(
            "rust",
            vec!["rs".to_string()],
            Vec::new(),
            Some("//".to_string()),
            vec!["fn".to_string(), "let".to_string()],
            Vec::new(),
            false,
        ));
        assert_eq!(lang(&reg, "main.rs"), Some("rust"));
        assert_eq!(lang(&reg, "src/lib.rs"), Some("rust"));
        assert_eq!(lang(&reg, "test.py"), None);
    }

    #[test]
    fn detect_lang_by_exact_filename() {
        let reg = SyntaxRegistry::new().register(SyntaxDef::new(
            "makefile",
            Vec::new(),
            vec!["Makefile".to_string(), "GNUmakefile".to_string()],
            Some("#".to_string()),
            Vec::new(),
            Vec::new(),
            false,
        ));
        assert_eq!(lang(&reg, "Makefile"), Some("makefile"));
        assert_eq!(lang(&reg, "src/Makefile"), Some("makefile"));
        assert_eq!(lang(&reg, "nested/dir/GNUmakefile"), Some("makefile"));
        assert_eq!(lang(&reg, "Makefile.bak"), None);
    }

    #[test]
    fn filename_precedence_over_extension() {
        let def_special = SyntaxDef::new(
            "special",
            Vec::new(),
            vec!["config.c".to_string()],
            Some("//".to_string()),
            Vec::new(),
            Vec::new(),
            false,
        );
        let def_c = SyntaxDef::new(
            "c",
            vec!["c".to_string()],
            Vec::new(),
            Some("//".to_string()),
            Vec::new(),
            Vec::new(),
            false,
        );
        let reg = SyntaxRegistry::new().register(def_c).register(def_special);
        assert_eq!(lang(&reg, "config.c"), Some("special"));
        assert_eq!(lang(&reg, "src/config.c"), Some("special"));
        assert_eq!(lang(&reg, "other.c"), Some("c"));
    }

    #[test]
    fn tokenize_keywords_and_types() {
        let def = SyntaxDef::new(
            "rust",
            vec!["rs".to_string()],
            Vec::new(),
            Some("//".to_string()),
            vec!["let".to_string(), "mut".to_string()],
            vec!["i32".to_string(), "String".to_string()],
            false,
        );
        let line = "let mut x: i32 = 42;";
        let tokens = highlight_line(Some(&def), &Doc::from_bytes(line.as_bytes()), 0..line.len());
        // "let" -> Keyword
        assert_eq!(tokens[0], TokenKind::Keyword);
        assert_eq!(tokens[2], TokenKind::Keyword);
        // "mut" -> Keyword
        assert_eq!(tokens[4], TokenKind::Keyword);
        // "i32" -> Type
        let i32_idx = line.find("i32").unwrap();
        assert_eq!(tokens[i32_idx], TokenKind::Type);
        assert_eq!(tokens[i32_idx + 2], TokenKind::Type);
        // 42 -> Number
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
        let tokens = highlight_line(Some(&def), &Doc::from_bytes(line.as_bytes()), 0..line.len());
        // "SELECT" -> Keyword
        assert_eq!(tokens[0], TokenKind::Keyword);
        assert_eq!(tokens[5], TokenKind::Keyword);
        // "WHERE" -> Keyword
        let where_idx = line.find("WHERE").unwrap();
        assert_eq!(tokens[where_idx], TokenKind::Keyword);
        // "INT" -> Type
        let int_idx = line.find("INT").unwrap();
        assert_eq!(tokens[int_idx], TokenKind::Type);
    }

    #[test]
    fn registry_highlight_custom_lang() {
        let def = SyntaxDef::new(
            "custom",
            vec!["xyz".to_string()],
            Vec::new(),
            Some("#".to_string()),
            vec!["hello".to_string(), "world".to_string()],
            Vec::new(),
            false,
        );
        let reg = SyntaxRegistry::new().register(def);
        let syntax = reg.find_by_filename("x.xyz");
        let line = "hello 123; # comment";
        let tokens = highlight_line(syntax, &Doc::from_bytes(line.as_bytes()), 0..line.len());
        assert_eq!(tokens[0], TokenKind::Keyword); // "hello"
        assert_eq!(tokens[6], TokenKind::Number); // "123"
        assert_eq!(tokens[11], TokenKind::Comment); // "# comment"
    }

    #[test]
    fn syntax_def_keyword_binary_search_and_dedup() {
        let def = SyntaxDef::new(
            "test",
            vec!["t".to_string()],
            Vec::new(),
            None,
            vec![
                "zebra".to_string(),
                "apple".to_string(),
                "apple".to_string(),
                "middle".to_string(),
            ],
            Vec::new(),
            false,
        );
        assert_eq!(def.data.keywords, vec!["apple", "middle", "zebra"]);
        let cloned = def.clone();
        assert!(Arc::ptr_eq(&cloned.data, &def.data));
        assert!(def.is_keyword("apple"));
        assert!(def.is_keyword("middle"));
        assert!(def.is_keyword("zebra"));
        assert!(!def.is_keyword("banana"));
    }

    #[test]
    fn tokenize_string_and_number() {
        let def = SyntaxDef::new(
            "rust",
            vec!["rs".to_string()],
            Vec::new(),
            Some("//".to_string()),
            Vec::new(),
            Vec::new(),
            false,
        );
        let line = "let s = \"hello 123\"; let n = 42;";
        let tokens = highlight_line(Some(&def), &Doc::from_bytes(line.as_bytes()), 0..line.len());
        let str_start = line.find('"').unwrap();
        let str_end = line.rfind('"').unwrap();
        assert_eq!(tokens[str_start], TokenKind::String);
        assert_eq!(tokens[str_end], TokenKind::String);
        // 42 -> Number
        let num_start = line.find("42").unwrap();
        assert_eq!(tokens[num_start], TokenKind::Number);
        assert_eq!(tokens[num_start + 1], TokenKind::Number);
    }

    #[test]
    fn highlight_returns_only_requested_bytes_inside_utf8_units() {
        let doc = Doc::from_bytes("é".as_bytes());
        assert_eq!(highlight_line(None, &doc, 1..2), [TokenKind::Normal]);

        let def = heading_def("notes", None);
        let doc = Doc::from_bytes("é\"x\"".as_bytes());
        let all = highlight_line(Some(&def), &doc, 0..doc.total_bytes());
        for range in [0..1, 1..4, 1..9] {
            assert_eq!(
                highlight_line(Some(&def), &doc, range.clone()),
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
            def.highlight_line_within_budget(&doc, 1..2, LexState::Normal, 3),
            [TokenKind::Keyword]
        );
    }

    #[test]
    fn preview_stops_at_the_scan_limit_unless_it_is_the_line_end() {
        let def = SyntaxDef::new(
            "preview-limit",
            vec!["test".into()],
            vec![],
            None,
            vec!["let".into()],
            vec![],
            false,
        );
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
            (vec!["let".into()], vec!["LongWord".into()]),
            (vec!["LongWord".into()], vec!["let".into()]),
        ] {
            let def = SyntaxDef::new(
                "test",
                vec!["test".into()],
                vec![],
                None,
                keywords,
                types,
                false,
            );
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
        let syntax = |line_comment| {
            SyntaxDef::new(
                "demo",
                vec!["demo".into()],
                vec![],
                line_comment,
                vec!["let".into()],
                vec![],
                false,
            )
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
                let preview = def.highlight_line_within_budget(
                    &doc,
                    0..line.len(),
                    LexState::Normal,
                    256 * 1024,
                );
                assert_eq!(preview.first(), Some(&TokenKind::Keyword), "{kind}, {len}");
            }
        }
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
    fn heading_prefix_colors_the_whole_line_and_nothing_else() {
        let def = heading_def("notes", Some("#"));
        let heading = highlight_line(Some(&def), &Doc::from_bytes(b"# let"), 0..5);
        assert!(heading.iter().all(|t| *t == TokenKind::Keyword));
        let other = highlight_line(Some(&def), &Doc::from_bytes(b"x # let"), 0..7);
        assert!(other.iter().all(|t| *t == TokenKind::Normal));
    }

    #[test]
    fn a_syntax_named_markdown_has_no_special_case_without_heading_prefix() {
        let def = heading_def("markdown", None);
        let heading = highlight_line(Some(&def), &Doc::from_bytes(b"# x"), 0..3);
        assert!(heading.iter().all(|t| *t == TokenKind::Normal));
        let kw = highlight_line(Some(&def), &Doc::from_bytes(b"let"), 0..3);
        assert!(kw.iter().all(|t| *t == TokenKind::Keyword));
    }

    #[test]
    #[should_panic(expected = "at least one extension or filename")]
    fn new_rejects_empty_extension_and_filename() {
        SyntaxDef::new(
            "invalid",
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        );
    }

    #[test]
    fn empty_or_inverted_range_inside_multibyte_char_returns_empty() {
        let def = heading_def("notes", Some("#"));
        let doc = Doc::from_bytes("가".as_bytes());
        assert_eq!(highlight_line(None, &doc, 1..1), [] as [TokenKind; 0]);
        assert_eq!(highlight_line(Some(&def), &doc, 1..1), [] as [TokenKind; 0]);
        assert_eq!(
            highlight_line(None, &doc, Range { start: 2, end: 1 }),
            [] as [TokenKind; 0]
        );
        assert_eq!(
            highlight_line(Some(&def), &doc, Range { start: 2, end: 1 }),
            [] as [TokenKind; 0]
        );
    }

    #[test]
    #[should_panic(expected = "syntax name must not be empty")]
    fn new_rejects_empty_name() {
        SyntaxDef::new(
            "   ",
            vec!["txt".to_string()],
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        );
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
        let tokens = highlight_line(Some(&def), &Doc::from_bytes(line.as_bytes()), 0..line.len());

        let vec_pos = line.find("Vec").unwrap();
        assert_eq!(&tokens[vec_pos..vec_pos + 3], &[TokenKind::Type; 3]);

        let static_pos = line.find("'static").unwrap();
        assert_eq!(&tokens[static_pos..static_pos + 7], &[TokenKind::Normal; 7]);

        let loop_pos = line.find("loop").unwrap();
        assert_eq!(&tokens[loop_pos..loop_pos + 4], &[TokenKind::Keyword; 4]);

        let chars = "'a' '가' '\\n' '\\'' '\\x7f' '\\u{10FFFF}'";
        let char_tokens = highlight_line(
            Some(&def),
            &Doc::from_bytes(chars.as_bytes()),
            0..chars.len(),
        );
        for (i, &b) in chars.as_bytes().iter().enumerate() {
            let expected = if b == b' ' {
                TokenKind::Normal
            } else {
                TokenKind::String
            };
            assert_eq!(char_tokens[i], expected, "mismatch at byte {i} ({b:?})");
        }

        let with_invalid_tail = b"'a' \xff";
        let invalid_tail_tokens = highlight_line(
            Some(&def),
            &Doc::from_bytes(with_invalid_tail),
            0..with_invalid_tail.len(),
        );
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
        let (t1, s1) = highlight_line_with_state(
            Some(&def),
            &Doc::from_bytes(l1.as_bytes()),
            0..l1.len(),
            LexState::Normal,
        );
        assert_eq!(t1[0], TokenKind::Keyword);
        assert_eq!(t1[4], TokenKind::Comment);
        assert_eq!(
            s1,
            LexState::BlockComment {
                depth: NonZeroUsize::MIN
            }
        );

        let l2 = "still comment */ let x";
        let (t2, s2) =
            highlight_line_with_state(Some(&def), &Doc::from_bytes(l2.as_bytes()), 0..l2.len(), s1);
        assert_eq!(t2[0], TokenKind::Comment);
        assert_eq!(t2[15], TokenKind::Comment); // '/' of '*/'
        assert_eq!(t2[17], TokenKind::Keyword); // 'let'
        assert_eq!(s2, LexState::Normal);

        let r1 = "let s = r#\"multi";
        let (tr1, sr1) = highlight_line_with_state(
            Some(&def),
            &Doc::from_bytes(r1.as_bytes()),
            0..r1.len(),
            LexState::Normal,
        );
        assert_eq!(tr1[8], TokenKind::String);
        assert_eq!(sr1, LexState::RawString { hashes: 1 });

        let r2 = "line \"#; let y";
        let (tr2, sr2) = highlight_line_with_state(
            Some(&def),
            &Doc::from_bytes(r2.as_bytes()),
            0..r2.len(),
            sr1,
        );
        assert_eq!(tr2[0], TokenKind::String);
        assert_eq!(tr2[6], TokenKind::String); // '#' of '"#'
        assert_eq!(tr2[9], TokenKind::Keyword); // 'let'
        assert_eq!(sr2, LexState::Normal);
    }

    #[test]
    fn block_comment_rejects_empty_delimiters_and_unreachable_nesting() {
        let def = SyntaxDef::new(
            "demo",
            vec!["demo".to_string()],
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        );
        for nested in [false, true] {
            for (open, close) in [("", "!"), ("!", "")] {
                assert!(def.clone().with_block_comment(open, close, nested).is_err());
            }
        }
        for (open, close) in [("!", "!"), ("/*", "/")] {
            assert!(def.clone().with_block_comment(open, close, true).is_err());
        }
        assert!(def.clone().with_block_comment("!", "!", false).is_ok());
        assert!(def.with_block_comment("/*", "*/", true).is_ok());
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
        let (tokens, state) = highlight_line_with_state(
            Some(&def),
            &Doc::from_bytes(line.as_bytes()),
            0..line.len(),
            LexState::BlockComment {
                depth: NonZeroUsize::MIN,
            },
        );
        assert_eq!(state, LexState::Normal);
        assert_eq!(tokens[0], TokenKind::Keyword);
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
        // Build a multi-slice Doc to exercise multi_buf reuse as well.
        let half = long_line.len() / 2;
        let doc_multi = Doc::from_bytes(&long_line.as_bytes()[..half])
            .apply(crate::Replace {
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
        assert_eq!(scratch.tokens(), expected_long.as_slice());
        let cap_after_long = scratch.tokens.capacity();
        assert!(cap_after_long >= long_line.len());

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
        assert_eq!(scratch.tokens(), expected_short.as_slice());
        assert_eq!(scratch.tokens.capacity(), cap_after_long);

        // Over-budget clears tokens without losing capacity.
        scratch = def.highlight_line_with_scratch(
            &doc_multi,
            0..long_line.len(),
            LexState::Normal,
            1,
            scratch,
        );
        assert!(scratch.tokens().is_empty());

        // trim_to shrinks oversized buffers down to cap.
        scratch = scratch.trim_to(8);
        assert!(scratch.tokens().is_empty());
        assert!(scratch.tokens.capacity() <= 8);
        assert!(scratch.multi_buf.capacity() <= 8);
    }
}
