//! Untrusted syntax-definition ingress validation, registry, and lexical byte helpers (`I-19`, `I-30`).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// Validation error when constructing a [`SyntaxDef`] at an untrusted boundary (`I-30`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxDefError {
    EmptyName,
    MissingMatcher,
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

/// Definition of syntax highlighting rules for a language (I-19, I-30).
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
    /// a heading prefix does no other highlighting (I-30).
    heading_prefix: Option<String>,
}

impl SyntaxDef {
    /// Validates and constructs a normalized `SyntaxDef` at an untrusted boundary (`I-30`).
    ///
    /// # Errors
    /// Returns [`SyntaxDefError::EmptyName`] if `name` is blank, or
    /// [`SyntaxDefError::MissingMatcher`] if both `extensions` and `filenames` are empty.
    pub fn try_new(
        name: impl Into<String>,
        extensions: Vec<String>,
        filenames: Vec<String>,
        line_comment: Option<String>,
        mut keywords: Vec<String>,
        mut types: Vec<String>,
        case_insensitive: bool,
    ) -> Result<Self, SyntaxDefError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(SyntaxDefError::EmptyName);
        }
        if extensions.is_empty() && filenames.is_empty() {
            return Err(SyntaxDefError::MissingMatcher);
        }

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

        Ok(Self {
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
        })
    }

    /// Creates a validated and normalized `SyntaxDef` (I-30).
    ///
    /// # Panics
    /// Panics if `name` is empty or if both `extensions` and `filenames` are empty.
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
        self.data.heading_prefix.is_none()
            && (self.data.block_comment.is_some() || self.raw_strings)
    }

    #[must_use]
    pub fn heading_prefix(&self) -> Option<&str> {
        self.data.heading_prefix.as_deref()
    }

    #[must_use]
    pub const fn single_quote_char_only(&self) -> bool {
        self.single_quote_char_only
    }

    pub(crate) const fn raw_strings(&self) -> bool {
        self.raw_strings
    }

    pub(crate) fn block_comment(&self) -> Option<&BlockComment> {
        self.data.block_comment.as_ref()
    }

    pub(crate) fn max_word_bytes(&self) -> usize {
        self.data.max_word_bytes
    }

    pub(crate) fn keyword_count(&self) -> usize {
        self.data.keywords.len()
    }

    pub(crate) fn type_count(&self) -> usize {
        self.data.types.len()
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
    ) -> Result<Self, SyntaxDefError> {
        let (open, close) = (open.into(), close.into());
        if open.is_empty() || close.is_empty() {
            return Err(SyntaxDefError::EmptyBlockCommentDelimiter);
        }
        if nested && open.starts_with(&close) {
            return Err(SyntaxDefError::UnreachableNestedBlockComment);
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
    pub fn with_heading_prefix(self, prefix: Option<String>) -> Self {
        self.try_with_heading_prefix(prefix)
            .expect("valid heading prefix")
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

    /// Checks if a word is a keyword using binary search in $O(\log K)$ (I-30).
    #[must_use]
    pub fn is_keyword(&self, word: &str) -> bool {
        self.contains_word(&self.data.keywords, word)
    }

    /// Checks if a word is a type using binary search in $O(\log T)$ (I-30).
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

/// Registry storing syntax definitions for languages (I-19).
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
    /// Priority (I-30): Exact basename match against `filenames` > extension match against `extensions`.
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

pub(crate) const fn is_escape_hex(b: u8) -> bool {
    b.is_ascii_hexdigit() || b == b'_'
}

// Length including both quotes, given the bytes following the opening quote.
pub(crate) fn short_char_literal_len(rest: &[u8]) -> Option<usize> {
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

pub(crate) const fn is_ident_start_byte(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

pub(crate) const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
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
        let def_c = syntax_with("c", "c", Some("//"), &[], &[]);
        let reg = SyntaxRegistry::new().register(def_c).register(def_special);
        assert_eq!(lang(&reg, "config.c"), Some("special"));
        assert_eq!(lang(&reg, "src/config.c"), Some("special"));
        assert_eq!(lang(&reg, "other.c"), Some("c"));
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
    fn try_new_rejects_empty_extension_and_filename_and_empty_name() {
        assert_eq!(
            SyntaxDef::try_new(
                "invalid",
                Vec::new(),
                Vec::new(),
                None,
                Vec::new(),
                Vec::new(),
                false,
            ),
            Err(SyntaxDefError::MissingMatcher)
        );
        assert_eq!(
            SyntaxDef::try_new(
                "   ",
                vec!["txt".to_string()],
                Vec::new(),
                None,
                Vec::new(),
                Vec::new(),
                false,
            ),
            Err(SyntaxDefError::EmptyName)
        );
        assert_eq!(
            syntax_with("notes", "md", None, &["let"], &[])
                .try_with_heading_prefix(Some(String::new())),
            Err(SyntaxDefError::EmptyHeadingPrefix)
        );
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
}
