//! Resumable, state-only lexing backed by the unified [`ScanCursor`] (`I-31`).

use crate::Doc;
use crate::def::SyntaxDef;
use crate::lexer::ScanCursor;
use crate::token::LexState;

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
    cursor: ScanCursor,
}

impl LineStateScan {
    #[must_use]
    pub const fn new(start: usize, state: LexState) -> Self {
        Self {
            cursor: ScanCursor::new(start, state),
        }
    }

    #[must_use]
    pub fn advance(mut self, doc: &Doc, syntax: &SyntaxDef, end: usize, budget: usize) -> ScanStep {
        let mut cursor = self.cursor;
        if cursor.pos() >= end {
            return ScanStep::Complete {
                state: cursor.line_state(syntax),
                remaining: budget,
            };
        }
        if !syntax.has_multiline_state() {
            return ScanStep::Complete {
                state: LexState::Normal,
                remaining: budget,
            };
        }
        let (next, remaining) = cursor.run(doc, syntax, end, Some(budget), true, None);
        cursor = next;
        if cursor.pos() >= end {
            ScanStep::Complete {
                state: cursor.line_state(syntax),
                remaining,
            }
        } else {
            self.cursor = cursor;
            ScanStep::Pending {
                scan: self,
                remaining,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlight_line_with_state;
    use crate::lexer::SLICE_SEEK_WORK;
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
        let steps = bytes.len();
        let ScanStep::Pending { scan, .. } = scan.advance(&doc, &syntax, bytes.len(), steps) else {
            panic!("expected pending scan");
        };
        assert!(matches!(
            scan.advance(&doc, &syntax, bytes.len(), steps),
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
            scan.advance(&doc, &syntax, bytes.len(), budget),
            ScanStep::Complete {
                state: LexState::Normal,
                remaining: 0,
            }
        );
    }

    #[test]
    fn inverted_range_completes_without_hanging() {
        let syntax = dummy_syntax("test", "test").with_raw_strings(true);
        let doc = Doc::from_bytes(b"hello");
        let scan = LineStateScan::new(3, LexState::RawString { hashes: 1 });
        assert_eq!(
            scan.advance(&doc, &syntax, 2, 100),
            ScanStep::Complete {
                state: LexState::RawString { hashes: 1 },
                remaining: 100,
            }
        );
    }

    #[test]
    fn resumed_state_matches_the_tokenizer_at_every_budget_boundary() {
        let syntax = dummy_syntax("rust", "rs")
            .with_block_comment("/*", "*/", true)
            .unwrap()
            .with_raw_strings(true)
            .with_single_quote_char_only(true);
        let line = br##"/* nested /* inner */ still */ r#"raw "# "str" 'a' '\u{1f600}' 'life 123"##;
        let doc = Doc::from_bytes(line);
        let (_, expected) =
            highlight_line_with_state(Some(&syntax), &doc, 0..line.len(), LexState::Normal);

        for step_budget in (SLICE_SEEK_WORK + 1)..=(SLICE_SEEK_WORK + 8) {
            let mut scan = LineStateScan::new(0, LexState::Normal);
            let final_state = loop {
                match scan.advance(&doc, &syntax, line.len(), step_budget) {
                    ScanStep::Pending { scan: next, .. } => scan = next,
                    ScanStep::Complete { state, .. } => break state,
                }
            };
            assert_eq!(
                final_state, expected,
                "mismatch at step_budget={step_budget}"
            );
        }
    }

    #[test]
    fn multiline_string_state_resumes_across_lines() {
        let syntax = dummy_syntax("py", "py").with_multiline_strings(true);
        let doc = Doc::from_bytes(br#""hello"#);
        let step = LineStateScan::new(0, LexState::Normal).advance(
            &doc,
            &syntax,
            6,
            SLICE_SEEK_WORK + 100,
        );
        assert_eq!(
            step,
            ScanStep::Complete {
                state: LexState::QuotedString { quote: b'"' },
                remaining: 100 - 6,
            }
        );
        let doc2 = Doc::from_bytes(br#"world""#);
        let step2 = LineStateScan::new(0, LexState::QuotedString { quote: b'"' }).advance(
            &doc2,
            &syntax,
            6,
            SLICE_SEEK_WORK + 100,
        );
        assert_eq!(
            step2,
            ScanStep::Complete {
                state: LexState::Normal,
                remaining: 100 - 6,
            }
        );
    }

    #[test]
    fn multiple_block_comment_rules_track_rule_index() {
        let syntax = dummy_syntax("ml", "ml")
            .with_block_comment("/*", "*/", false)
            .unwrap()
            .with_block_comment("(*", "*)", true)
            .unwrap();
        let doc = Doc::from_bytes(b"(* outer (* inner *)");
        let step = LineStateScan::new(0, LexState::Normal).advance(
            &doc,
            &syntax,
            20,
            SLICE_SEEK_WORK + 100,
        );
        assert!(matches!(
            step,
            ScanStep::Complete {
                state: LexState::BlockComment { rule: 1, depth },
                ..
            } if depth.get() == 1
        ));
        let msg = format!("{step:?}");
        assert!(msg.contains("BlockComment"));
        assert!(core::mem::size_of::<LineStateScan>() < 64);
        assert!(core::mem::size_of::<ScanStep>() < 64);
    }

    #[test]
    fn heading_prefix_with_multiline_state_terminates_under_minimal_budget() {
        let run_bounded = |syntax: &SyntaxDef, bytes: &[u8]| {
            let doc = Doc::from_bytes(bytes);
            let mut scan = LineStateScan::new(0, LexState::Normal);
            for _ in 0..=(bytes.len() + 1) * 4 {
                match scan.advance(&doc, syntax, bytes.len(), SLICE_SEEK_WORK + 1) {
                    ScanStep::Pending { scan: next, .. } => scan = next,
                    ScanStep::Complete { state, .. } => return state,
                }
            }
            panic!(
                "scan did not terminate for {:?}",
                core::str::from_utf8(bytes)
            );
        };

        let multi_heading = dummy_syntax("md", "md")
            .try_with_heading_prefix(Some("##".into()))
            .unwrap()
            .with_block_comment("<!--", "-->", false)
            .unwrap();
        assert_eq!(run_bounded(&multi_heading, b"## heading"), LexState::Normal);

        let block_after_heading = dummy_syntax("md", "md")
            .try_with_heading_prefix(Some("#".into()))
            .unwrap()
            .with_block_comment("<!--", "-->", false)
            .unwrap();
        assert_eq!(
            run_bounded(&block_after_heading, b"<!-- unclosed"),
            LexState::BlockComment {
                rule: 0,
                depth: core::num::NonZeroU32::MIN,
            }
        );
    }
}
