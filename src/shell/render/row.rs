//! Projects one document line into the cells of its visible viewport.

use super::LINE_SCAN_BYTES;
use super::cell::{Cell, CellGlyph, append_combining_mark, glyph};
use crate::core::width::{Metrics, pos_and_column, unit_width};
use crate::core::{Doc, Unit, unit_char};
use neonemacs_syntax::{LexState, SyntaxDef, TokenKind, TokenSpan, TokenSpans};

pub(super) const SYNTAX_PREFIX_BUDGET: usize = 4096;
const LINE_HIGHLIGHT_WORK_BUDGET: usize = 256 * 1024;

/// Writes cells of one line from `left` across `width` columns into `cells`.
/// A line cut at the right edge or by the viewport scan limit shows `$` in the last column (A5).
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(super) fn line_cells_with_scratch(
    cells: &mut [Cell],
    syntax: Option<(&SyntaxDef, LexState)>,
    text: &Doc,
    line: std::ops::Range<usize>,
    left: usize,
    metrics: Metrics,
    marks: &[Option<(usize, usize)>],
    highlight: &mut TokenSpans,
) {
    let (start, end) = (line.start, line.end);
    let width = cells.len();
    let right = left + width;
    let long_line = end - start > SYNTAX_PREFIX_BUDGET;
    let (mut pos, mut col) = if left > 0 && long_line {
        pos_and_column(text, start, left - 1, metrics)
    } else {
        (start, 0)
    };

    let mut heading_style = None;
    // Scratch may still contain the previous row's spans.
    let mut token_spans: &[TokenSpan] = &[];
    if let Some((def, start_state)) = syntax {
        heading_style = def.heading_style_within_budget(
            text,
            start..end,
            start_state,
            LINE_HIGHLIGHT_WORK_BUDGET,
        );
        if heading_style.is_none() {
            let preview_end = if long_line {
                let limit = text.floor_boundary(start.saturating_add(LINE_SCAN_BYTES).min(end));
                let (mut scan_pos, mut scan_col) = (pos, col);
                while scan_pos < limit && scan_col < right {
                    let Some((unit, len)) = text.decode_at(scan_pos) else {
                        break;
                    };
                    scan_col += unit_width(unit, scan_col, metrics);
                    scan_pos += len;
                }
                def.highlight_preview_end(text, scan_pos, limit, end)
            } else {
                end
            };
            (*highlight, _) = def.highlight_line_with_scratch(
                text,
                start..preview_end,
                start_state,
                LINE_HIGHLIGHT_WORK_BUDGET,
                std::mem::take(highlight),
            );
            token_spans = highlight.as_slice();
        }
    }

    let draw_end = text.floor_boundary(pos.saturating_add(LINE_SCAN_BYTES).min(end));
    let mut base_visible = false;
    let mut span_idx = 0usize;
    let mut span_end = 0usize;
    while pos < draw_end {
        let Some((unit, len)) = text.decode_at(pos) else {
            break;
        };
        let width_of_unit = unit_width(unit, col, metrics);
        if col == right && width_of_unit > 0 {
            break;
        }
        if col + width_of_unit <= left {
            base_visible = false;
            col += width_of_unit;
            pos += len;
            continue;
        }
        if width_of_unit == 0 {
            if base_visible {
                append_combining_mark(&mut cells[..col - left], unit_char(unit));
            }
            pos += len;
            continue;
        }

        let style = if let Some(style) = heading_style {
            style
        } else {
            let rel = pos - start;
            while span_idx < token_spans.len() {
                let next_end = span_end + token_spans[span_idx].len().get();
                if next_end <= rel {
                    span_end = next_end;
                    span_idx += 1;
                } else {
                    break;
                }
            }
            token_spans
                .get(span_idx)
                .map_or(TokenKind::Normal, |span| span.kind())
        };
        let reverse = marks
            .iter()
            .flatten()
            .any(|&(from, to)| from <= pos && pos < to);
        if unit == Unit::Char('\t') {
            base_visible = col >= left;
            let tab_end = col + width_of_unit;
            cells[col.max(left) - left..tab_end.min(right) - left].fill(Cell {
                glyph: CellGlyph::SPACE,
                style,
                reverse,
            });
            if tab_end > right {
                break;
            }
        } else if col + width_of_unit > right {
            break;
        } else {
            base_visible = col >= left;
            let (pieces, piece_count) = glyph(unit_char(unit), width_of_unit);
            for (offset, piece) in pieces.into_iter().take(piece_count).enumerate() {
                let cell_col = col + offset;
                if cell_col >= left && cell_col < right {
                    let glyph = if !base_visible && piece.is_empty() {
                        CellGlyph::SPACE
                    } else {
                        piece
                    };
                    cells[cell_col - left] = Cell {
                        glyph,
                        style,
                        reverse,
                    };
                }
            }
        }
        col += width_of_unit;
        pos += len;
    }
    if pos < end && width > 0 {
        let marker = width - 1;
        if cells[marker].glyph.is_empty() {
            let base = cells[..marker]
                .iter()
                .rposition(|cell| !cell.glyph.is_empty())
                .unwrap_or(0);
            for cell in &mut cells[base..marker] {
                cell.glyph = CellGlyph::SPACE;
            }
        }
        cells[marker] = Cell::plain(CellGlyph::from_ascii(b'$'));
    }
}

#[cfg(test)]
mod tests {
    use super::super::cell::CELL_GLYPH_BYTES;
    use super::super::test_support::{OLD_SYNTAX_THRESHOLD, huge_doc_with_prefix};
    use super::*;
    use crate::core::Replace;
    use crate::core::width::bytes_width;
    use neonemacs_syntax::{highlight_line, token_at};
    use std::num::NonZeroU8;

    const M8: Metrics = Metrics::new(NonZeroU8::new(8).unwrap(), false);

    fn line_cells_into(
        cells: &mut [Cell],
        syntax: Option<(&SyntaxDef, LexState)>,
        text: &Doc,
        line: std::ops::Range<usize>,
        left: usize,
        metrics: Metrics,
        marks: &[Option<(usize, usize)>],
    ) {
        let mut scratch = TokenSpans::new();
        line_cells_with_scratch(
            cells,
            syntax,
            text,
            line,
            left,
            metrics,
            marks,
            &mut scratch,
        );
    }

    fn cells_of(s: &str, left: usize, width: usize) -> Vec<String> {
        let text = Doc::from_bytes(s.as_bytes());
        let mut cells = vec![Cell::space(); width];
        line_cells_into(
            &mut cells,
            None,
            &text,
            0..text.total_bytes(),
            left,
            M8,
            &[],
        );
        cells
            .into_iter()
            .map(|c| c.glyph.as_str().to_owned())
            .collect()
    }

    fn test_syntax(line_comment: Option<&str>, keywords: &[&str]) -> SyntaxDef {
        SyntaxDef::new(
            "t",
            vec!["t".to_owned()],
            vec![],
            line_comment.map(str::to_owned),
            keywords.iter().map(|&k| k.to_owned()).collect(),
            vec![],
            false,
        )
    }

    #[test]
    fn an_unhighlighted_line_does_not_reuse_styles_from_the_previous_line() {
        let def = test_syntax(None, &["let"]);
        let mut highlight = TokenSpans::new();
        let mut cells = [Cell::space(), Cell::space(), Cell::space()];
        let text = Doc::from_bytes(b"let\nabc");
        line_cells_with_scratch(
            &mut cells,
            Some((&def, LexState::Normal)),
            &text,
            0..3,
            0,
            M8,
            &[],
            &mut highlight,
        );
        assert!(cells.iter().all(|c| c.style == TokenKind::Keyword));

        cells.fill(Cell::space());
        line_cells_with_scratch(&mut cells, None, &text, 4..7, 0, M8, &[], &mut highlight);
        assert_eq!(cells, b"abc".map(|b| Cell::plain(CellGlyph::from_ascii(b))));
    }

    #[test]
    fn combining_mark_joins_previous_cell_or_drops_at_left_edge() {
        assert_eq!(cells_of("e\u{301}x", 0, 4), ["e\u{301}", "x", " ", " "]);
        assert_eq!(cells_of("e\u{301}x", 1, 3), ["x", " ", " "]);
    }

    #[test]
    fn long_line_highlighting_covers_visible_tokens_after_combining_marks() {
        let m = M8;
        let def = test_syntax(None, &["let"]);
        for left in [0, 4500] {
            let input = format!("{}a{} let", "x".repeat(left), "\u{0301}".repeat(3000));
            let text = Doc::from_bytes(input.as_bytes());
            let mut cells = vec![Cell::space(); 20];
            line_cells_into(
                &mut cells,
                Some((&def, LexState::Normal)),
                &text,
                0..text.total_bytes(),
                left,
                m,
                &[],
            );
            assert_eq!(cells[0].glyph, format!("a{}", "\u{0301}".repeat(3000)));
            assert_eq!(
                token_at(
                    &highlight_line(Some(&def), &text, 0..input.len()),
                    input.len() - 3
                ),
                Some(TokenKind::Keyword)
            );
            assert!(
                cells[2..5].iter().all(|c| c.style == TokenKind::Keyword),
                "left={left}"
            );
        }
    }

    #[test]
    fn huge_combining_line_bounds_lexer_input_and_cell_glyphs() {
        let m = M8;
        let def = test_syntax(None, &["a"]);
        let mut marks = Doc::from_bytes("\u{0301}".repeat(8192).as_bytes());
        for _ in 0..13 {
            let insert = marks.clone();
            (marks, _) = marks
                .apply(Replace {
                    offset: 0,
                    delete_len: 0,
                    insert,
                })
                .unwrap();
        }
        let (text, _) = marks.replace(0, 0, b"a").unwrap();
        assert!(text.total_bytes() >= OLD_SYNTAX_THRESHOLD);
        let mut cells = vec![Cell::space(); 20];
        line_cells_into(
            &mut cells,
            Some((&def, LexState::Normal)),
            &text,
            0..text.total_bytes(),
            0,
            m,
            &[],
        );
        assert!(cells[0].glyph.starts_with("a\u{0301}"));
        assert!(cells[0].glyph.len() <= CELL_GLYPH_BYTES);
        assert_eq!(cells[0].style, TokenKind::Keyword);
        assert_eq!(cells[19].glyph, "$");
    }

    #[test]
    fn long_line_highlighting_preserves_comment_prefixes_crossing_right_edge() {
        let m = M8;
        for prefix in ["///", "<!--", "※※"] {
            let def = test_syntax(Some(prefix), &[]);
            let block = test_syntax(None, &[])
                .with_block_comment(prefix, "-->", false)
                .unwrap();
            for left in [0, 4500] {
                let input = format!("{}{prefix}{}", " ".repeat(left + 18), "x".repeat(5000));
                let text = Doc::from_bytes(input.as_bytes());
                for (kind, syntax) in [("line", &def), ("block", &block)] {
                    let mut cells = vec![Cell::space(); 20];
                    line_cells_into(
                        &mut cells,
                        Some((syntax, LexState::Normal)),
                        &text,
                        0..text.total_bytes(),
                        left,
                        m,
                        &[],
                    );
                    assert_eq!(
                        cells[18].style,
                        TokenKind::Comment,
                        "prefix={prefix}, left={left}, kind={kind}"
                    );
                    assert_eq!(cells[19].glyph, "$");
                }
            }
        }
    }

    #[test]
    fn long_line_highlighting_does_not_special_case_raw_string_openers_crossing_right_edge() {
        let def = test_syntax(None, &[]).with_raw_strings(true);
        for count in [1, usize::from(u8::MAX)] {
            let hashes = "#".repeat(count);
            let input = format!(
                "{}r{hashes}\"{}\"{hashes}",
                " ".repeat(18),
                "x".repeat(5000)
            );
            let text = Doc::from_bytes(input.as_bytes());
            for (width, expected) in [(20, TokenKind::Normal), (300, TokenKind::String)] {
                let mut cells = vec![Cell::space(); width];
                line_cells_into(
                    &mut cells,
                    Some((&def, LexState::Normal)),
                    &text,
                    0..input.len(),
                    0,
                    M8,
                    &[],
                );
                assert_eq!(cells[18].style, expected, "hashes={count}, width={width}");
            }
        }
    }

    #[test]
    fn long_line_highlighting_checks_full_heading_prefix_beyond_right_edge() {
        let m = M8;
        let prefix = format!("{}###", " ".repeat(18));
        let def = test_syntax(None, &[])
            .try_with_heading_prefix(Some(prefix))
            .unwrap();
        for (ending, expected) in [("###", TokenKind::Keyword), ("##!", TokenKind::Normal)] {
            let input = format!("{}{ending}{}", " ".repeat(18), "x".repeat(5000));
            let text = Doc::from_bytes(input.as_bytes());
            let mut cells = vec![Cell::space(); 20];
            line_cells_into(
                &mut cells,
                Some((&def, LexState::Normal)),
                &text,
                0..text.total_bytes(),
                0,
                m,
                &[],
            );
            assert_eq!(
                token_at(&highlight_line(Some(&def), &text, 0..input.len()), 18),
                Some(expected)
            );
            assert!(cells[..19].iter().all(|c| c.style == expected));
        }
    }

    #[test]
    fn heading_prefix_at_the_work_limit_is_styled_but_a_longer_one_is_not() {
        for (len, style) in [
            (LINE_HIGHLIGHT_WORK_BUDGET, TokenKind::Keyword),
            (LINE_HIGHLIGHT_WORK_BUDGET + 1, TokenKind::Normal),
        ] {
            let prefix = "#".repeat(len);
            let doc = Doc::from_bytes(prefix.as_bytes());
            let def = test_syntax(None, &[])
                .try_with_heading_prefix(Some(prefix))
                .unwrap();
            let mut cells = vec![Cell::space(); 4];
            line_cells_into(
                &mut cells,
                Some((&def, LexState::Normal)),
                &doc,
                0..len,
                0,
                M8,
                &[],
            );
            assert_eq!((cells[0].glyph.as_str(), cells[0].style), ("#", style));
        }
    }

    #[test]
    fn long_line_highlighting_finishes_the_visible_token() {
        let m = M8;
        let keyword = "a".repeat(5000);
        let def = test_syntax(None, &[&keyword]);
        for suffix in ["", "b"] {
            let text = Doc::from_bytes(format!("{keyword}{suffix}").as_bytes());
            let mut cells = vec![Cell::space(); 20];
            line_cells_into(
                &mut cells,
                Some((&def, LexState::Normal)),
                &text,
                0..text.total_bytes(),
                0,
                m,
                &[],
            );
            let expected = if suffix.is_empty() {
                TokenKind::Keyword
            } else {
                TokenKind::Normal
            };
            assert!(cells[..19].iter().all(|c| c.style == expected));
        }
    }

    #[test]
    fn scrolled_long_line_preserves_heading_and_line_comment_highlighting() {
        let m = M8;

        let heading_def = SyntaxDef::new(
            "notes",
            vec!["md".to_owned()],
            vec![],
            None,
            vec!["let".to_owned()],
            vec![],
            false,
        )
        .try_with_heading_prefix(Some("#".to_owned()))
        .unwrap();
        let heading = Doc::from_bytes(format!("# {}", "a".repeat(5000)).as_bytes());
        let mut cells = vec![Cell::space(); 10];
        line_cells_into(
            &mut cells,
            Some((&heading_def, LexState::Normal)),
            &heading,
            0..heading.total_bytes(),
            4500,
            m,
            &[],
        );
        assert!(cells[..9].iter().all(|c| c.style == TokenKind::Keyword));

        let non_heading =
            Doc::from_bytes(format!("{}#{}", "a".repeat(2500), "b".repeat(3000)).as_bytes());
        let mut cells = vec![Cell::space(); 10];
        line_cells_into(
            &mut cells,
            Some((&heading_def, LexState::Normal)),
            &non_heading,
            0..non_heading.total_bytes(),
            4500,
            m,
            &[],
        );
        assert!(cells.iter().all(|c| c.style == TokenKind::Normal));

        let rust_def = SyntaxDef::new(
            "rust",
            vec!["rs".to_owned()],
            vec![],
            Some("//".to_owned()),
            vec!["let".to_owned()],
            vec![],
            false,
        );
        let comment = Doc::from_bytes(format!("// {} let x = 1;", "a".repeat(4500)).as_bytes());
        let mut cells = vec![Cell::space(); 10];
        line_cells_into(
            &mut cells,
            Some((&rust_def, LexState::Normal)),
            &comment,
            0..comment.total_bytes(),
            4505,
            m,
            &[],
        );
        assert!(cells[..9].iter().all(|c| c.style == TokenKind::Comment));
    }

    #[test]
    fn comment_preview_uses_the_same_line_budget_in_a_large_document() {
        let rust_def = SyntaxDef::new(
            "rust",
            vec!["rs".to_owned()],
            vec![],
            Some("//".to_owned()),
            vec!["let".to_owned()],
            vec![],
            false,
        );
        for (padding, style) in [
            (0, TokenKind::Comment),
            (SYNTAX_PREFIX_BUDGET + 2, TokenKind::Comment),
            (LINE_SCAN_BYTES, TokenKind::Normal),
        ] {
            let line = format!("// {}let x = 1;\n", " ".repeat(padding));
            for doc in [
                Doc::from_bytes(line.as_bytes()),
                huge_doc_with_prefix(line.as_bytes()),
            ] {
                let mut cells = vec![Cell::space(); 10];
                line_cells_into(
                    &mut cells,
                    Some((&rust_def, LexState::Normal)),
                    &doc,
                    0..line.len() - 1,
                    3 + padding,
                    M8,
                    &[],
                );
                assert_eq!(cells[0].glyph, "l");
                assert_eq!(cells[0].style, style);
            }
        }
    }

    #[test]
    fn huge_file_heading_prefix_checks_line_start_when_scrolled() {
        let m = M8;
        let heading_def = SyntaxDef::new(
            "notes",
            vec!["md".to_owned()],
            vec![],
            None,
            vec![],
            vec![],
            false,
        )
        .try_with_heading_prefix(Some("#".to_owned()))
        .unwrap();

        let non_heading_line = b"abc#def\n";
        let non_heading = huge_doc_with_prefix(non_heading_line);
        let mut cells = vec![Cell::space(); 10];
        line_cells_into(
            &mut cells,
            Some((&heading_def, LexState::Normal)),
            &non_heading,
            0..non_heading_line.len() - 1,
            4,
            m,
            &[],
        );
        assert!(cells.iter().all(|c| c.style == TokenKind::Normal));

        let heading_line = b"# heading\n";
        let heading = huge_doc_with_prefix(heading_line);
        let mut cells = vec![Cell::space(); 10];
        line_cells_into(
            &mut cells,
            Some((&heading_def, LexState::Normal)),
            &heading,
            0..heading_line.len() - 1,
            2,
            m,
            &[],
        );
        assert!(cells[..7].iter().all(|c| c.style == TokenKind::Keyword));
    }

    #[test]
    fn huge_file_single_line_identifier_stays_viewport_bounded() {
        let m = M8;
        let rust_def = SyntaxDef::new(
            "rust",
            vec!["rs".to_owned()],
            vec![],
            Some("//".to_owned()),
            vec!["let".to_owned()],
            vec!["usize".to_owned()],
            false,
        );
        let huge = huge_doc_with_prefix(b"");
        let mut cells = vec![Cell::space(); 80];
        line_cells_into(
            &mut cells,
            Some((&rust_def, LexState::Normal)),
            &huge,
            0..huge.total_bytes(),
            0,
            m,
            &[],
        );
        assert_eq!(cells.len(), 80);
        assert!(
            cells[..79]
                .iter()
                .all(|c| c.glyph == "x" && c.style == TokenKind::Normal)
        );
        assert_eq!(cells[79].glyph, "$");
    }

    #[test]
    fn wide_character_viewport_clipping_at_both_edges() {
        let right_clipped = cells_of("a가b", 0, 3);
        assert_eq!(right_clipped, ["a", " ", "$"]);
        assert_eq!(bytes_width(right_clipped.concat().as_bytes(), M8), 3);

        let left_clipped = cells_of("가b", 1, 3);
        assert_eq!(left_clipped, [" ", "b", " "]);
        assert_eq!(bytes_width(left_clipped.concat().as_bytes(), M8), 3);
    }

    #[test]
    fn three_column_glyph_is_cleared_completely_when_clipped() {
        let right = cells_of("\u{17D8}x", 0, 3);
        assert_eq!(right, [" ", " ", "$"]);
        assert_eq!(bytes_width(right.concat().as_bytes(), M8), 3);

        let left = cells_of("\u{17D8}x", 1, 3);
        assert_eq!(left, [" ", " ", "x"]);
        assert_eq!(bytes_width(left.concat().as_bytes(), M8), 3);
    }

    #[test]
    fn tab_expands_into_cells_and_preserves_reverse_when_partially_clipped() {
        let text = Doc::from_bytes(b"\tx");
        let mut full = vec![Cell::space(); 10];
        line_cells_into(
            &mut full,
            None,
            &text,
            0..text.total_bytes(),
            0,
            M8,
            &[Some((0, 2))],
        );
        assert_eq!(
            full.iter().map(|c| c.glyph.as_str()).collect::<Vec<&str>>(),
            [" ", " ", " ", " ", " ", " ", " ", " ", "x", " "]
        );
        assert_eq!(
            full.iter().map(|c| c.reverse).collect::<Vec<bool>>(),
            [true, true, true, true, true, true, true, true, true, false]
        );

        let mut clipped = vec![Cell::space(); 6];
        line_cells_into(
            &mut clipped,
            None,
            &text,
            0..text.total_bytes(),
            4,
            M8,
            &[Some((0, 2))],
        );
        assert_eq!(
            clipped
                .iter()
                .map(|c| c.glyph.as_str())
                .collect::<Vec<&str>>(),
            [" ", " ", " ", " ", "x", " "]
        );
        assert_eq!(
            clipped.iter().map(|c| c.reverse).collect::<Vec<bool>>(),
            [true, true, true, true, true, false]
        );

        let mut clipped_both = vec![Cell::space(); 3];
        line_cells_into(
            &mut clipped_both,
            None,
            &text,
            0..text.total_bytes(),
            2,
            M8,
            &[Some((0, 2))],
        );
        assert_eq!(
            clipped_both
                .iter()
                .map(|c| c.glyph.as_str())
                .collect::<Vec<&str>>(),
            [" ", " ", "$"]
        );
        assert_eq!(
            clipped_both
                .iter()
                .map(|c| c.reverse)
                .collect::<Vec<bool>>(),
            [true, true, false]
        );
    }

    #[test]
    fn combining_marks_and_jamo_attach_to_wide_base_or_drop_when_clipped() {
        assert_eq!(cells_of("가\u{0301}", 0, 3), ["가\u{0301}", "", " "]);
        assert_eq!(cells_of("a가\u{0301}", 0, 3), ["a", "가\u{0301}", ""]);
        assert_eq!(cells_of("a가\u{0301}x", 0, 3), ["a", " ", "$"]);
        assert_eq!(cells_of("가\u{0301}x", 1, 3), [" ", "x", " "]);

        assert_eq!(
            cells_of("\u{1112}\u{1161}\u{11AB}", 0, 3),
            ["\u{1112}\u{1161}\u{11AB}", "", " "]
        );
        assert_eq!(cells_of("\u{1112}\u{1161}\u{11AB}x", 1, 3), [" ", "x", " "]);
    }

    #[test]
    fn heading_prefix_still_highlights_non_heading_lines() {
        let def = test_syntax(None, &["let"])
            .try_with_heading_prefix(Some("#".to_owned()))
            .unwrap();
        let text = Doc::from_bytes(b"let x = 1");
        let mut cells = vec![Cell::space(); 10];
        line_cells_into(
            &mut cells,
            Some((&def, LexState::Normal)),
            &text,
            0..text.total_bytes(),
            0,
            M8,
            &[],
        );
        assert!(cells[..3].iter().all(|c| c.style == TokenKind::Keyword));
        assert_eq!(cells[8].style, TokenKind::Number);
    }
}
