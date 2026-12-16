//! Untrusted syntax-definition ingress validation, registry, and lexical byte helpers (`I-19`, `I-30`).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::token::TokenKind;

/// Validation error when constructing a [`SyntaxDef`] at an untrusted boundary (`I-30`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxDefError {
    EmptyName,
    MissingMatcher,
    EmptyLineComment,
    EmptyHeadingPrefix,
    EmptyBlockCommentDelimiter,
    UnreachableNestedBlockComment,
}

impl SyntaxDefError {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::EmptyName => "syntax name must not be empty",
            Self::MissingMatcher => "syntax spec must have at least one extension or filename",
            Self::EmptyLineComment => "line_comment must not be empty",
            Self::EmptyHeadingPrefix => "heading must not be empty",
            Self::EmptyBlockCommentDelimiter => "block_comment delimiters must not be empty",
            Self::UnreachableNestedBlockComment => {
                "nested_block_comments requires that the closer not prefix the opener"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockComment {
    pub(crate) open: String,
    pub(crate) close: String,
    pub(crate) nested: bool,
}

/// Definition of syntax highlighting rules for a language (`I-19`, `I-30`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxDef {
    data: Arc<SyntaxData>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ByteSet([u64; 4]);

impl ByteSet {
    const fn from_bytes(bytes: &[u8]) -> Self {
        let mut bits = [0u64; 4];
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            bits[(b >> 6) as usize] |= 1u64 << (b & 63);
            i += 1;
        }
        Self(bits)
    }

    const fn contains(self, b: u8) -> bool {
        (self.0[(b >> 6) as usize] & (1u64 << (b & 63))) != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyntaxData {
    name: String,
    extensions: Vec<String>,
    filenames: Vec<String>,
    line_comment: Option<String>,
    block_comments: Vec<BlockComment>,
    word_lists: Vec<(TokenKind, Vec<String>)>,
    max_word_bytes: usize,
    case_insensitive: bool,
    ident_extra: ByteSet,
    unicode_ident: bool,
    string_quotes: ByteSet,
    multiline_strings: bool,
    /// When true, `'` only highlights single-character literals (`'a'`, `'\n'`) as strings so
    /// lifetimes and labels (`'a`, `'static`) are not tokenized as strings.
    single_quote_char_only: bool,
    /// When true, `r#"..."#` raw strings are tokenized across lines.
    raw_strings: bool,
    /// A line starting with this prefix in `LexState::Normal` is drawn whole as a keyword without
    /// suppressing normal lexing on non-heading lines (`I-30`).
    heading_prefix: Option<String>,
}

impl SyntaxDef {
    /// Validates and constructs a normalized `SyntaxDef` at an untrusted boundary (`I-30`).
    ///
    /// # Errors
    /// Returns [`SyntaxDefError::EmptyName`] if `name` is blank,
    /// [`SyntaxDefError::MissingMatcher`] if both `extensions` and `filenames` are empty, or
    /// [`SyntaxDefError::EmptyLineComment`] if `line_comment` is `Some("")`.
    pub fn try_new(
        name: impl Into<String>,
        mut extensions: Vec<String>,
        mut filenames: Vec<String>,
        line_comment: Option<String>,
        keywords: Vec<String>,
        types: Vec<String>,
        case_insensitive: bool,
    ) -> Result<Self, SyntaxDefError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(SyntaxDefError::EmptyName);
        }
        normalize_non_empty(&mut extensions, false);
        normalize_non_empty(&mut filenames, false);
        if extensions.is_empty() && filenames.is_empty() {
            return Err(SyntaxDefError::MissingMatcher);
        }
        if line_comment.as_deref() == Some("") {
            return Err(SyntaxDefError::EmptyLineComment);
        }

        let mut word_lists = Vec::new();
        let mut max_word_bytes = 0;
        insert_word_list(
            &mut word_lists,
            &mut max_word_bytes,
            TokenKind::Keyword,
            keywords,
            case_insensitive,
        );
        insert_word_list(
            &mut word_lists,
            &mut max_word_bytes,
            TokenKind::Type,
            types,
            case_insensitive,
        );

        Ok(Self {
            data: Arc::new(SyntaxData {
                name,
                extensions,
                filenames,
                line_comment,
                block_comments: Vec::new(),
                word_lists,
                max_word_bytes,
                case_insensitive,
                ident_extra: ByteSet::default(),
                unicode_ident: false,
                string_quotes: ByteSet::from_bytes(b"\"'`"),
                multiline_strings: false,
                single_quote_char_only: false,
                raw_strings: false,
                heading_prefix: None,
            }),
        })
    }

    /// Creates a validated and normalized `SyntaxDef` (`I-30`).
    ///
    /// # Panics
    /// Panics if validation fails.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        extensions: Vec<String>,
        filenames: Vec<String>,
        line_comment: Option<String>,
        keywords: Vec<String>,
        types: Vec<String>,
        case_insensitive: bool,
    ) -> Self {
        Self::try_new(
            name,
            extensions,
            filenames,
            line_comment,
            keywords,
            types,
            case_insensitive,
        )
        .expect("valid SyntaxDef (I-30)")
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
        !self.data.block_comments.is_empty() || self.data.raw_strings || self.data.multiline_strings
    }

    #[must_use]
    pub fn heading_prefix(&self) -> Option<&str> {
        self.data.heading_prefix.as_deref()
    }

    #[must_use]
    pub fn single_quote_char_only(&self) -> bool {
        self.data.single_quote_char_only
    }

    #[must_use]
    pub fn multiline_strings(&self) -> bool {
        self.data.multiline_strings
    }

    pub(crate) fn raw_strings(&self) -> bool {
        self.data.raw_strings
    }

    pub(crate) fn block_comments(&self) -> &[BlockComment] {
        &self.data.block_comments
    }

    pub(crate) fn max_word_bytes(&self) -> usize {
        self.data.max_word_bytes
    }

    /// Appends a block-comment delimiter pair, optionally allowing nested comments.
    ///
    /// # Errors
    /// Returns an error if either delimiter is empty or, with nesting enabled, the closer
    /// prefixes the opener.
    pub fn with_block_comment(
        mut self,
        open: impl Into<String>,
        close: impl Into<String>,
        nested: bool,
    ) -> Result<Self, SyntaxDefError> {
        let (open, close) = (open.into(), close.into());
        if open.is_empty() || close.is_empty() {
            return Err(SyntaxDefError::EmptyBlockCommentDelimiter);
        }
        let open_prefix = if self.data.case_insensitive {
            open.to_ascii_lowercase()
                .starts_with(&close.to_ascii_lowercase())
        } else {
            open.starts_with(&close)
        };
        if nested && open_prefix {
            return Err(SyntaxDefError::UnreachableNestedBlockComment);
        }
        Arc::make_mut(&mut self.data)
            .block_comments
            .push(BlockComment {
                open,
                close,
                nested,
            });
        Ok(self)
    }

    /// Registers an additional word list mapped to any [`TokenKind`].
    #[must_use]
    pub fn with_words(mut self, kind: TokenKind, words: Vec<String>) -> Self {
        let data = Arc::make_mut(&mut self.data);
        insert_word_list(
            &mut data.word_lists,
            &mut data.max_word_bytes,
            kind,
            words,
            data.case_insensitive,
        );
        self
    }

    /// Configures extra ASCII bytes allowed in identifiers (e.g. `b"-"` or `b"$?!"`).
    #[must_use]
    pub fn with_ident_extra(mut self, bytes: &[u8]) -> Self {
        Arc::make_mut(&mut self.data).ident_extra = ByteSet::from_bytes(bytes);
        self
    }

    /// Configures whether non-ASCII UTF-8 bytes (`>= 0x80`) are treated as identifier characters.
    #[must_use]
    pub fn with_unicode_ident(mut self, enabled: bool) -> Self {
        Arc::make_mut(&mut self.data).unicode_ident = enabled;
        self
    }

    /// Configures which ASCII quote bytes start string literals (empty disables quoted strings).
    #[must_use]
    pub fn with_string_quotes(mut self, quotes: &[u8]) -> Self {
        Arc::make_mut(&mut self.data).string_quotes = ByteSet::from_bytes(quotes);
        self
    }

    /// Configures whether unclosed quoted strings continue across line boundaries.
    #[must_use]
    pub fn with_multiline_strings(mut self, enabled: bool) -> Self {
        Arc::make_mut(&mut self.data).multiline_strings = enabled;
        self
    }

    #[must_use]
    pub fn with_raw_strings(mut self, enabled: bool) -> Self {
        Arc::make_mut(&mut self.data).raw_strings = enabled;
        self
    }

    /// Sets an optional heading prefix, rejecting an empty prefix string.
    ///
    /// # Errors
    /// Returns [`SyntaxDefError::EmptyHeadingPrefix`] when `prefix` is `Some("")`.
    pub fn try_with_heading_prefix(
        mut self,
        prefix: Option<String>,
    ) -> Result<Self, SyntaxDefError> {
        if prefix.as_deref() == Some("") {
            return Err(SyntaxDefError::EmptyHeadingPrefix);
        }
        Arc::make_mut(&mut self.data).heading_prefix = prefix;
        Ok(self)
    }

    #[must_use]
    pub fn with_single_quote_char_only(mut self, enabled: bool) -> Self {
        Arc::make_mut(&mut self.data).single_quote_char_only = enabled;
        self
    }

    pub(crate) fn is_ident_start_byte(&self, b: u8) -> bool {
        b.is_ascii_alphabetic()
            || b == b'_'
            || (self.data.unicode_ident && b >= 0x80)
            || self.data.ident_extra.contains(b)
    }

    pub(crate) fn is_ident_byte(&self, b: u8) -> bool {
        b.is_ascii_alphanumeric()
            || b == b'_'
            || (self.data.unicode_ident && b >= 0x80)
            || self.data.ident_extra.contains(b)
    }

    pub(crate) fn is_string_quote(&self, b: u8) -> bool {
        self.data.string_quotes.contains(b)
    }

    pub(crate) fn byte_eq(&self, a: u8, b: u8) -> bool {
        if self.data.case_insensitive {
            a.eq_ignore_ascii_case(&b)
        } else {
            a == b
        }
    }

    fn contains_word(&self, list: &[String], word: &str) -> bool {
        if self.data.case_insensitive {
            list.binary_search_by(|k| cmp_ignore_ascii_case(k.as_str(), word))
                .is_ok()
        } else {
            list.binary_search_by(|k| k.as_str().cmp(word)).is_ok()
        }
    }

    fn contains_word_of_kind(&self, kind: TokenKind, word: &str) -> bool {
        self.data
            .word_lists
            .iter()
            .find(|(k, _)| *k == kind)
            .is_some_and(|(_, list)| self.contains_word(list, word))
    }

    /// Checks if a word is a keyword using binary search in $O(\log K)$ (`I-30`).
    #[must_use]
    pub fn is_keyword(&self, word: &str) -> bool {
        self.contains_word_of_kind(TokenKind::Keyword, word)
    }

    /// Checks if a word is a type using binary search in $O(\log T)$ (`I-30`).
    #[must_use]
    pub fn is_type(&self, word: &str) -> bool {
        self.contains_word_of_kind(TokenKind::Type, word)
    }

    /// Estimates worst-case work to tokenize a line of `len` bytes for cache-pass budgeting.
    #[must_use]
    pub fn tokenization_cost(&self, len: usize) -> usize {
        let fitting_len = |d| if d <= len { d } else { 0 };
        let probe_work = |d: usize| d.saturating_mul((len - d).saturating_add(1));
        let line_comment = fitting_len(self.line_comment().map_or(0, str::len));
        let mut comparisons = probe_work(line_comment);
        for rule in self.block_comments() {
            let open = fitting_len(rule.open.len());
            let close = fitting_len(rule.close.len());
            comparisons = comparisons
                .saturating_add(probe_work(open))
                .saturating_add(probe_work(close));
        }
        let search_steps = |count: usize| {
            let depth = usize::BITS - count.saturating_sub(1).leading_zeros();
            depth as usize + usize::from(count != 0)
        };
        let word_steps: usize = self
            .data
            .word_lists
            .iter()
            .map(|(_, list)| search_steps(list.len()))
            .sum();
        let word_work = len.saturating_mul(word_steps);
        len.saturating_add(comparisons).saturating_add(word_work)
    }

    /// Classifies `word` against keywords, types, and any custom word lists.
    #[must_use]
    pub fn classify_word(&self, word: &str) -> Option<TokenKind> {
        for (kind, list) in &self.data.word_lists {
            if self.contains_word(list, word) {
                return Some(*kind);
            }
        }
        None
    }
}

fn insert_word_list(
    word_lists: &mut Vec<(TokenKind, Vec<String>)>,
    max_word_bytes: &mut usize,
    kind: TokenKind,
    mut words: Vec<String>,
    case_insensitive: bool,
) {
    normalize_non_empty(&mut words, case_insensitive);
    if words.is_empty() {
        return;
    }
    if let Some(max_len) = words.iter().map(String::len).max() {
        *max_word_bytes = (*max_word_bytes).max(max_len);
    }
    if let Some((_, existing)) = word_lists.iter_mut().find(|(k, _)| *k == kind) {
        existing.extend(words);
        normalize_non_empty(existing, case_insensitive);
    } else {
        let insert_at = match kind {
            TokenKind::Keyword => 0,
            TokenKind::Type => usize::from(
                word_lists
                    .first()
                    .is_some_and(|(k, _)| *k == TokenKind::Keyword),
            ),
            _ => word_lists.len(),
        };
        word_lists.insert(insert_at, (kind, words));
    }
}

fn normalize_non_empty(items: &mut Vec<String>, ascii_lowercase: bool) {
    items.retain(|s| !s.is_empty());
    if ascii_lowercase {
        for item in items.iter_mut() {
            item.make_ascii_lowercase();
        }
    }
    items.sort_unstable();
    items.dedup();
}

fn cmp_ignore_ascii_case(a: &str, b: &str) -> core::cmp::Ordering {
    let a_bytes = a.bytes().map(|b| b.to_ascii_lowercase());
    let b_bytes = b.bytes().map(|b| b.to_ascii_lowercase());
    a_bytes.cmp(b_bytes)
}

/// Registry storing syntax definitions in explicit registration order (`I-19`).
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

    /// Registers a syntax definition, replacing any existing entry with the same name
    /// in place or appending at the end.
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
    /// Priority (`I-30`): Exact basename match against `filenames` > extension match against
    /// `extensions` (longest compound extension first), breaking ties by registration order.
    #[must_use]
    pub fn find_by_filename<'a>(&'a self, name: &str) -> Option<&'a SyntaxDef> {
        let basename = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if basename.is_empty() {
            return None;
        }

        // 1. Exact basename match against filenames
        if let Some(def) = self.languages.iter().find(|l| {
            l.data
                .filenames
                .binary_search_by(|f| f.as_str().cmp(basename))
                .is_ok()
        }) {
            return Some(def);
        }

        // 2. Extension match (longest compound extension first)
        for (dot_idx, _) in basename.match_indices('.') {
            let ext = &basename[dot_idx + 1..];
            if !ext.is_empty()
                && let Some(def) = self.languages.iter().find(|l| {
                    l.data
                        .extensions
                        .binary_search_by(|e| e.as_str().cmp(ext))
                        .is_ok()
                })
            {
                return Some(def);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;

    use super::*;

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

    fn lang<'a>(reg: &'a SyntaxRegistry, name: &str) -> Option<&'a str> {
        reg.find_by_filename(name).map(SyntaxDef::name)
    }

    #[test]
    fn registry_detect_lang() {
        let reg = SyntaxRegistry::new().register(syntax_with(
            "rust",
            "rs",
            Some("//"),
            &["fn", "let"],
            &[],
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
        assert_eq!(lang(&reg, "dir/GNUmakefile"), Some("makefile"));
        assert_eq!(lang(&reg, "makefile.txt"), None);
    }

    #[test]
    fn filename_precedence_over_extension() {
        let reg = SyntaxRegistry::new()
            .register(syntax_with("text", "txt", None, &[], &[]))
            .register(SyntaxDef::new(
                "cmake",
                Vec::new(),
                vec!["CMakeLists.txt".to_string()],
                Some("#".to_string()),
                Vec::new(),
                Vec::new(),
                false,
            ));
        assert_eq!(lang(&reg, "CMakeLists.txt"), Some("cmake"));
        assert_eq!(lang(&reg, "notes.txt"), Some("text"));
    }

    #[test]
    fn find_by_filename_matches_compound_extensions() {
        let reg = SyntaxRegistry::new()
            .register(syntax_with("gz", "gz", None, &[], &[]))
            .register(syntax_with("tarball", "tar.gz", None, &[], &[]));
        assert_eq!(lang(&reg, "archive.tar.gz"), Some("tarball"));
        assert_eq!(lang(&reg, "notes.gz"), Some("gz"));
    }

    #[test]
    fn syntax_def_keyword_binary_search_and_dedup() {
        let def = syntax_with(
            "rust",
            "rs",
            None,
            &["let", "fn", "let", "async"],
            &["u32", "String", "u32"],
        )
        .with_words(
            TokenKind::Constant,
            vec!["true".to_string(), "false".to_string()],
        );
        assert_eq!(def.classify_word("fn"), Some(TokenKind::Keyword));
        assert_eq!(def.classify_word("String"), Some(TokenKind::Type));
        assert_eq!(def.classify_word("true"), Some(TokenKind::Constant));
        assert_eq!(def.classify_word("foo"), None);
    }

    #[test]
    fn with_words_merges_keyword_and_type_consistently_with_precedence() {
        let def = syntax_with("rust", "rs", None, &["fn"], &["u32"])
            .with_words(TokenKind::Constant, vec!["shared".to_string()])
            .with_words(
                TokenKind::Keyword,
                vec!["async".to_string(), "shared".to_string()],
            )
            .with_words(
                TokenKind::Type,
                vec!["String".to_string(), "shared".to_string()],
            );

        assert!(def.is_keyword("fn"));
        assert!(def.is_keyword("async"));
        assert!(def.is_keyword("shared"));
        assert_eq!(def.classify_word("async"), Some(TokenKind::Keyword));
        assert_eq!(def.classify_word("shared"), Some(TokenKind::Keyword));

        assert!(def.is_type("u32"));
        assert!(def.is_type("String"));
        assert_eq!(def.classify_word("String"), Some(TokenKind::Type));

        // Keyword > Type > custom precedence holds even when added after custom words.
        let type_over_custom = syntax_with("demo", "demo", None, &[], &[])
            .with_words(TokenKind::Constant, vec!["both".to_string()])
            .with_words(TokenKind::Type, vec!["both".to_string()]);
        assert!(type_over_custom.is_type("both"));
        assert_eq!(
            type_over_custom.classify_word("both"),
            Some(TokenKind::Type)
        );
    }

    #[test]
    fn try_new_rejects_empty_matchers_name_and_line_comment() {
        assert_eq!(
            SyntaxDef::try_new(" ", vec!["rs".into()], vec![], None, vec![], vec![], false),
            Err(SyntaxDefError::EmptyName)
        );
        assert_eq!(
            SyntaxDef::try_new("rust", vec![], vec![], None, vec![], vec![], false),
            Err(SyntaxDefError::MissingMatcher)
        );
        assert_eq!(
            SyntaxDef::try_new(
                "rust",
                vec!["rs".into()],
                vec![],
                Some(String::new()),
                vec![],
                vec![],
                false
            ),
            Err(SyntaxDefError::EmptyLineComment)
        );
    }

    #[test]
    fn registry_preserves_registration_order_and_replaces_same_name() {
        let reg = SyntaxRegistry::new()
            .register(syntax_with("zeta", "shared", None, &[], &[]))
            .register(syntax_with("alpha", "shared", None, &[], &[]));
        assert_eq!(lang(&reg, "file.shared"), Some("zeta"));

        let reg = reg.register(syntax_with("zeta", "other", None, &[], &[]));
        assert_eq!(lang(&reg, "file.shared"), Some("alpha"));
        assert_eq!(lang(&reg, "file.other"), Some("zeta"));
    }

    #[test]
    fn block_comment_rejects_empty_delimiters_and_unreachable_nesting() {
        let base = syntax_with("c", "c", None, &[], &[]);
        assert_eq!(
            base.clone().with_block_comment("", "*/", false),
            Err(SyntaxDefError::EmptyBlockCommentDelimiter)
        );
        assert_eq!(
            base.clone().with_block_comment("/*", "", false),
            Err(SyntaxDefError::EmptyBlockCommentDelimiter)
        );
        assert_eq!(
            base.clone().with_block_comment("!", "!", true),
            Err(SyntaxDefError::UnreachableNestedBlockComment)
        );
        let multi = base
            .with_block_comment("/*", "*/", true)
            .unwrap()
            .with_block_comment("(*", "*)", false)
            .unwrap();
        assert_eq!(multi.block_comments().len(), 2);
    }
}
