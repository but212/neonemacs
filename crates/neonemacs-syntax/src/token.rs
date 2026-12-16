//! Shared token and lexer-state value types (`I-16`, `I-31`).

use alloc::vec::Vec;
use core::num::{NonZeroU32, NonZeroUsize};
use core::ops::{Deref, Range};

/// Semantic token category for syntax highlighting (`I-16`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[non_exhaustive]
pub enum TokenKind {
    #[default]
    Normal,
    Keyword,
    Type,
    String,
    Comment,
    Number,
    Operator,
    Punctuation,
    Constant,
    Custom(u16),
}

/// Run-length encoded token span with non-zero byte length (translation-invariant).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenSpan {
    len: NonZeroUsize,
    kind: TokenKind,
}

impl TokenSpan {
    /// Returns the non-zero byte length of this span.
    #[must_use]
    pub const fn len(self) -> NonZeroUsize {
        self.len
    }

    /// Returns the [`TokenKind`] of this span.
    #[must_use]
    pub const fn kind(self) -> TokenKind {
        self.kind
    }
}

/// Canonical run-length encoded sequence of [`TokenSpan`]s forming a free monoid under
/// concatenation with adjacent same-kind fusion (`Default` is the empty identity).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TokenSpans {
    spans: Vec<TokenSpan>,
}

impl TokenSpans {
    /// Creates an empty `TokenSpans` (monoid identity) with no heap allocations.
    #[must_use]
    pub const fn new() -> Self {
        Self { spans: Vec::new() }
    }

    /// Returns the underlying canonical span slice.
    #[must_use]
    pub fn as_slice(&self) -> &[TokenSpan] {
        &self.spans
    }

    /// Returns the total byte length covered by all spans.
    #[must_use]
    pub fn total_len(&self) -> usize {
        self.spans
            .iter()
            .fold(0usize, |acc, span| acc.saturating_add(span.len.get()))
    }

    /// Appends a span, fusing with the trailing span if its [`TokenKind`] matches
    /// and the combined length does not overflow `usize`.
    #[must_use]
    pub fn push(mut self, len: NonZeroUsize, kind: TokenKind) -> Self {
        self.push_mut(len, kind);
        self
    }

    /// Concatenates `other` onto `self`, fusing at the boundary if kinds match.
    #[must_use]
    pub fn concat(mut self, other: Self) -> Self {
        for span in other.spans {
            self.push_mut(span.len, span.kind);
        }
        self
    }

    /// Returns the sub-sequence of spans covering byte `range` within `0..self.total_len()`.
    #[must_use]
    pub fn slice(self, range: Range<usize>) -> Self {
        if range.start >= range.end {
            return Self::new();
        }
        let mut out = Self::new();
        let mut cursor = 0usize;
        for span in self.spans {
            let span_end = cursor.saturating_add(span.len.get());
            let overlap_start = cursor.max(range.start);
            let overlap_end = span_end.min(range.end);
            if overlap_start < overlap_end
                && let Some(len) = NonZeroUsize::new(overlap_end - overlap_start)
            {
                out.push_mut(len, span.kind);
            }
            cursor = span_end;
            if cursor >= range.end {
                break;
            }
        }
        out
    }

    /// Splits `self` at byte `offset` into `(prefix, suffix)` preserving `prefix.concat(suffix) == self`.
    #[must_use]
    pub fn split_at(self, offset: usize) -> (Self, Self) {
        let mut left = Self::new();
        let mut right = Self::new();
        let mut cursor = 0usize;
        for span in self.spans {
            let span_end = cursor.saturating_add(span.len.get());
            if span_end <= offset {
                left.push_mut(span.len, span.kind);
            } else if cursor >= offset {
                right.push_mut(span.len, span.kind);
            } else {
                if let Some(l) = NonZeroUsize::new(offset - cursor) {
                    left.push_mut(l, span.kind);
                }
                if let Some(r) = NonZeroUsize::new(span_end - offset) {
                    right.push_mut(r, span.kind);
                }
            }
            cursor = span_end;
        }
        (left, right)
    }

    /// Clears the span buffer and shrinks any capacity exceeding `max_bytes`.
    #[must_use]
    pub fn trim_to(mut self, max_bytes: usize) -> Self {
        self.spans.clear();
        let max_spans = max_bytes / core::mem::size_of::<TokenSpan>();
        if self.spans.capacity() > max_spans {
            self.spans.shrink_to(max_spans);
        }
        self
    }

    pub(crate) fn clear(&mut self) {
        self.spans.clear();
    }

    pub(crate) fn push_mut(&mut self, len: NonZeroUsize, kind: TokenKind) {
        if let Some(last) = self.spans.last_mut()
            && last.kind == kind
            && let Some(merged) = last.len.checked_add(len.get())
        {
            last.len = merged;
        } else {
            self.spans.push(TokenSpan { len, kind });
        }
    }
}

impl Deref for TokenSpans {
    type Target = [TokenSpan];

    fn deref(&self) -> &[TokenSpan] {
        &self.spans
    }
}

/// Returns the [`TokenKind`] at byte `offset` within `spans`, or `None` if out of range.
#[must_use]
pub fn token_at(spans: &[TokenSpan], offset: usize) -> Option<TokenKind> {
    let mut cursor = 0usize;
    for &span in spans {
        let next = cursor.saturating_add(span.len().get());
        if offset < next {
            return Some(span.kind());
        }
        cursor = next;
    }
    None
}

/// Line-boundary lexer state for multi-line constructs (`I-31`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum LexState {
    #[default]
    Normal,
    BlockComment {
        rule: u32,
        depth: NonZeroU32,
    },
    RawString {
        hashes: usize,
    },
    QuotedString {
        quote: u8,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_spans_form_a_free_monoid_with_rle_fusion() {
        let len3 = NonZeroUsize::new(3).unwrap();
        let len2 = NonZeroUsize::new(2).unwrap();
        let left = TokenSpans::new()
            .push(len3, TokenKind::Keyword)
            .push(len2, TokenKind::Normal);
        let right = TokenSpans::new()
            .push(len2, TokenKind::Normal)
            .push(len3, TokenKind::Number);

        let combined = left.clone().concat(right);
        assert_eq!(combined.total_len(), 10);
        assert_eq!(combined.as_slice().len(), 3);
        assert_eq!(combined.as_slice()[0].len(), len3);
        assert_eq!(combined.as_slice()[1].len().get(), 4);
        assert_eq!(combined.as_slice()[2].len(), len3);

        // Empty TokenSpans is the monoid identity.
        assert_eq!(TokenSpans::default().concat(left.clone()), left);
        assert_eq!(left.clone().concat(TokenSpans::default()), left);
    }

    #[test]
    fn token_spans_split_and_slice_preserve_monoid_laws() {
        let spans = TokenSpans::new()
            .push(NonZeroUsize::new(3).unwrap(), TokenKind::Keyword)
            .push(NonZeroUsize::new(4).unwrap(), TokenKind::Custom(7))
            .push(NonZeroUsize::new(2).unwrap(), TokenKind::Operator);

        let (left, right) = spans.clone().split_at(5);
        assert_eq!(left.total_len(), 5);
        assert_eq!(right.total_len(), 4);
        assert_eq!(left.concat(right), spans);

        let sliced = spans.slice(2..6);
        assert_eq!(sliced.total_len(), 4);
        assert_eq!(token_at(&sliced, 0), Some(TokenKind::Keyword));
        assert_eq!(token_at(&sliced, 1), Some(TokenKind::Custom(7)));
    }

    #[test]
    fn token_at_distinguishes_normal_from_out_of_range() {
        let spans = TokenSpans::new()
            .push(NonZeroUsize::new(2).unwrap(), TokenKind::Normal)
            .push(NonZeroUsize::new(3).unwrap(), TokenKind::Keyword);
        assert_eq!(token_at(spans.as_slice(), 0), Some(TokenKind::Normal));
        assert_eq!(token_at(spans.as_slice(), 2), Some(TokenKind::Keyword));
        assert_eq!(token_at(spans.as_slice(), 5), None);
        assert_eq!(token_at(&[], 0), None);
    }

    #[test]
    fn lex_state_supports_unbounded_raw_string_hashes_and_quoted_strings() {
        let big = LexState::RawString { hashes: 300 };
        let quoted = LexState::QuotedString { quote: b'"' };
        assert_ne!(big, LexState::Normal);
        assert_ne!(quoted, LexState::Normal);
        assert!(core::mem::size_of::<LexState>() <= 16);
    }
}
