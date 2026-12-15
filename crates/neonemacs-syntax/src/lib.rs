//! 1-pass lightweight syntax tokenizer for buffer display (§5, I-16, I-30, I-31).
//! Pure `#![no_std]` + `alloc`: no regex, no heap bloat, no external I/O dependencies.

#![forbid(unsafe_code)]
#![no_std]

extern crate alloc;

mod cursor;
mod def;
mod highlight;
mod lexer;
mod line_state;
mod token;

pub use def::{SyntaxDef, SyntaxDefError, SyntaxRegistry};
pub use highlight::{HighlightScratch, highlight_line, highlight_line_with_state};
pub use line_state::{LineStateScan, ScanStep};
pub use token::{LexState, TokenKind, TokenSpan, TokenSpans, token_at};
pub use weave_tree::WeaveTree as Doc;
