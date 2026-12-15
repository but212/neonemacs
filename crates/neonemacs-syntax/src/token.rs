//! Shared token and lexer-state value types (`I-16`, `I-31`).

use core::num::NonZeroUsize;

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

/// Run-length encoded token span over a line range (`end` is an exclusive byte offset from range start).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenSpan {
    pub end: usize,
    pub kind: TokenKind,
}

/// Returns the [`TokenKind`] at byte `offset` within `spans`, or [`TokenKind::Normal`] if out of range.
#[must_use]
pub fn token_at(spans: &[TokenSpan], offset: usize) -> TokenKind {
    spans
        .get(spans.partition_point(|span| span.end <= offset))
        .map_or(TokenKind::Normal, |span| span.kind)
}

/// Line-boundary lexer state for multi-line constructs (I-31).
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
