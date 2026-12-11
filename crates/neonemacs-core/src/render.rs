//! Viewport scrolling and window rectangle layout (§5, §11, A5).
//! `scroll` adjusts each window's `top` and `left_col` so point stays visible, and warms
//! multi-line syntax state caches for the visible viewport.

use crate::editor::{Dir, Editor, Layout, Window};
use crate::width::{Metrics, column};
use crate::{Doc, line_at};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// Former document-size cutoff (100 MiB). Rendering no longer uses it.
#[deprecated(note = "syntax highlighting is budgeted per viewport, not by document size")]
pub const HUGE_FILE_SYNTAX_BYTES: usize = 100 << 20;

const SYNTAX_CACHE_BUDGET: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    /// Text rows, excluding the modeline.
    #[must_use]
    pub const fn text_height(self) -> usize {
        self.h.saturating_sub(1)
    }
}

fn collect_windows(
    layout: &Layout,
    rect: Rect,
    mut out: Vec<(Window, Rect)>,
) -> Vec<(Window, Rect)> {
    match layout {
        Layout::Leaf(window) => {
            out.push((*window, rect));
            out
        }
        Layout::Split { dir, first, second } => {
            let (first_rect, second_rect) = match dir {
                Dir::Below => {
                    let top = rect.h.div_ceil(2);
                    (
                        Rect { h: top, ..rect },
                        Rect {
                            y: rect.y + top,
                            h: rect.h - top,
                            ..rect
                        },
                    )
                }
                Dir::Right => {
                    let left = rect.w.div_ceil(2);
                    (
                        Rect { w: left, ..rect },
                        Rect {
                            x: rect.x + left,
                            w: rect.w - left,
                            ..rect
                        },
                    )
                }
            };
            let out = collect_windows(first, first_rect, out);
            collect_windows(second, second_rect, out)
        }
    }
}

/// Windows paired with their screen areas, in layout order. The last row is the echo area.
#[must_use]
pub fn windows_with_areas(ed: &Editor, cols: usize, rows: usize) -> Vec<(Window, Rect)> {
    let body = Rect {
        x: 0,
        y: 0,
        w: cols,
        h: rows.saturating_sub(1),
    };
    collect_windows(ed.windows().layout(), body, Vec::new())
}

/// Scrolls the editor and returns its updated windows paired with the areas used for scrolling.
#[must_use]
pub fn scroll_with_areas(ed: Editor, cols: usize, rows: usize) -> (Editor, Vec<(Window, Rect)>) {
    let m = ed.config().metrics();
    let highlight_on = ed.config().syntax_highlight();
    let mut scrolled = windows_with_areas(&ed, cols, rows);
    for (window, area) in &mut scrolled {
        *window = scroll_window(ed.buffer_by_id(window.buffer).text(), *window, *area, m);
    }
    let mut ed = ed.with_windows(|win| win.replace_windows(scrolled.iter().map(|&(w, _)| w)));
    if highlight_on {
        let mut requests = BTreeMap::new();
        for &(w, area) in &scrolled {
            let height = area.text_height();
            if area.w == 0 || height == 0 {
                continue;
            }
            let buf = ed.buffer_by_id(w.buffer);
            if let Some(def) = ed.syntax_registry().find_by_filename(buf.name())
                && def.has_multiline_state()
            {
                let text = buf.text();
                let first_line = line_at(text, w.top);
                let last_line = first_line
                    .saturating_add(height - 1)
                    .min(text.total_lines() - 1);
                // Each visible line after line zero needs the end state of its predecessor.
                let ranges = &mut requests
                    .entry(w.buffer)
                    .or_insert_with(|| (def.clone(), Vec::new()))
                    .1;
                if last_line > 0 {
                    ranges.push(first_line.saturating_sub(1)..last_line);
                }
            }
        }
        ed = ed.warm_syntax_caches(requests, SYNTAX_CACHE_BUDGET);
    }
    (ed, scrolled)
}

fn scroll_window(text: &Doc, mut w: Window, area: Rect, m: Metrics) -> Window {
    let height = area.text_height();
    w.height = u32::try_from(height).unwrap_or(u32::MAX);
    let width = area.w.max(1);
    let total = text.total_bytes();
    let p = text.floor_boundary(w.point.min(total));
    let p_line = text.offset_to_line(p).expect("floor_boundary is valid");
    let top_line = line_at(text, w.top);
    let visible_rows = height.max(1);
    if p < w.top {
        w.top = text.line_to_offset(p_line).expect("p_line < total_lines");
    } else if p_line.saturating_sub(top_line) >= visible_rows {
        let new_top_line = p_line.saturating_sub(visible_rows - 1);
        w.top = text
            .line_to_offset(new_top_line)
            .expect("new_top_line < total_lines");
    }
    let col = column(text, p, m);
    if col < w.left_col {
        w.left_col = col;
    } else if col >= w.left_col + width {
        w.left_col = col + 1 - width;
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::syntax::{LexState, SyntaxDef};
    use alloc::vec;

    fn multiline_editor(doc: Doc) -> (Editor, SyntaxDef) {
        let def = SyntaxDef::new(
            "test",
            vec!["test".into()],
            vec![],
            None,
            vec![],
            vec![],
            false,
        )
        .with_block_comment("/*", "*/", false)
        .unwrap();
        let ed = Editor::default()
            .with_syntax_registry(|registry| registry.register(def.clone()))
            .with_current_buffer(|b| b.set_name("buffer.test").with_text(doc));
        (ed, def)
    }

    #[test]
    fn zero_body_rows_keep_the_scroll_clamp_without_recording_a_phantom_row() {
        let ed = Editor::default()
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"abc\ndef")))
            .move_point(4);
        let (ed, _) = scroll_with_areas(ed, 20, 2);
        assert_eq!((ed.window().height, ed.window().top), (0, 4));
        let (ed, _) = scroll_with_areas(ed, 20, 3);
        assert_eq!((ed.window().height, ed.window().top), (1, 4));
    }

    #[test]
    fn windows_without_text_cells_do_not_warm_syntax() {
        let (ed, def) = multiline_editor(Doc::from_bytes(b"/*\nx"));
        let ed = ed.move_point(3);
        for (cols, rows) in [(0, 6), (20, 2)] {
            let (ed, _) = scroll_with_areas(ed.clone(), cols, rows);
            assert_eq!(ed.buffer().syntax_start_state(&def, 1), None);
        }
    }

    #[test]
    fn split_windows_share_a_syntax_budget_even_for_empty_lines() {
        let (ed, def) = multiline_editor(Doc::from_bytes(&vec![b'\n'; 4098]));
        let ed = ed
            .move_point(4097)
            .with_windows(|wm| wm.split(Dir::Right))
            .with_window(|w| Window { point: 4096, ..w });
        let (ed, _) = scroll_with_areas(ed, 20, 3);
        assert_eq!(
            ed.buffer().syntax_start_state(&def, 4096),
            Some(LexState::Normal)
        );
        assert_eq!(ed.buffer().syntax_start_state(&def, 4097), None);
        let (ed, _) = scroll_with_areas(ed, 20, 3);
        assert_eq!(
            ed.buffer().syntax_start_state(&def, 4097),
            Some(LexState::Normal)
        );
    }

    #[test]
    fn rendering_far_from_the_start_only_retains_visible_context_and_a_small_prefix() {
        let end = 4100;
        let (ed, def) = multiline_editor(Doc::from_bytes(&vec![b'\n'; end]));
        let ed = ed.move_point(end);
        let ed = (0..2).fold(ed, |ed, _| scroll_with_areas(ed, 20, 3).0);
        assert_eq!(
            ed.buffer().syntax_start_state(&def, end),
            Some(LexState::Normal)
        );
        assert_eq!(ed.buffer().syntax_start_state(&def, end - 1), None);
        assert!(ed.buffer().syntax_line_ends(&def).len() <= 4096);

        let earlier = end - 2;
        let ed = scroll_with_areas(ed.move_point(earlier), 20, 3).0;
        assert_eq!(
            ed.buffer().syntax_start_state(&def, earlier),
            Some(LexState::Normal)
        );
        assert_eq!(ed.buffer().syntax_start_state(&def, end), None);

        let ed = ed.insert_at(earlier - 1, b"/*").move_point(end + 2);
        let ed = scroll_with_areas(ed, 20, 3).0;
        assert!(matches!(
            ed.buffer().syntax_start_state(&def, end),
            Some(LexState::BlockComment { .. })
        ));
    }

    #[test]
    fn advancing_one_split_reuses_its_previous_syntax_checkpoint() {
        let mut bytes = b"/*\n".to_vec();
        bytes.extend_from_slice(&b"x\n".repeat(24_000));
        let (ed, def) = multiline_editor(Doc::from_bytes(&bytes));
        let (near, far) = (12_000, 20_000);
        let offset = |line| 2 * line + 1;
        let ed = ed
            .move_point(offset(far))
            .with_windows(|wm| wm.split(Dir::Right))
            .with_window(|w| Window {
                point: offset(near),
                top: offset(near),
                ..w
            });
        let ed = (0..7).fold(ed, |ed, _| scroll_with_areas(ed, 40, 3).0);
        let block = Some(LexState::BlockComment {
            depth: core::num::NonZeroUsize::MIN,
        });
        assert_eq!(ed.buffer().syntax_start_state(&def, near), block);
        assert_eq!(ed.buffer().syntax_start_state(&def, far), block);

        let (ed, _) = scroll_with_areas(ed.move_point(offset(near + 1)), 40, 3);
        assert_eq!(ed.buffer().syntax_start_state(&def, near + 1), block);
        assert_eq!(ed.buffer().syntax_start_state(&def, near), None);
        assert_eq!(ed.buffer().syntax_start_state(&def, far), block);
    }

    #[test]
    fn editing_one_visible_buffer_cannot_starve_another_buffers_syntax() {
        let mut bytes = vec![b'x'; SYNTAX_CACHE_BUDGET + 4];
        bytes[..2].copy_from_slice(b"/*");
        let second = bytes.len() + 1;
        bytes.extend_from_slice(b"\na");
        let (ed, def) = multiline_editor(Doc::from_bytes(&bytes));
        let ed = ed.move_point(second);
        let (ed, other) = ed.add_buffer(
            "other.test",
            Doc::from_bytes(b"/*\nb"),
            crate::Backing::None,
        );
        let ed = ed.with_windows(|wm| {
            let wm = wm.split(Dir::Right);
            let right = *wm.layout().leaf(1);
            wm.set_leaf(
                1,
                Window {
                    buffer: other,
                    point: 3,
                    top: 3,
                    ..right
                },
            )
        });
        // Edit the unfinished first line so its scanner restarts on both passes.
        let ed = (0..2).fold(ed, |ed, _| {
            scroll_with_areas(ed.insert_at(2, b"z"), 40, 3).0
        });
        assert_eq!(ed.buffer().syntax_start_state(&def, 1), None);
        assert!(matches!(
            ed.buffer_by_id(other).syntax_start_state(&def, 1),
            Some(LexState::BlockComment { .. })
        ));
    }

    #[test]
    fn expensive_delimiter_probes_yield_even_on_a_short_line() {
        use alloc::format;

        let line = "!".repeat(2048);
        let doc = Doc::from_bytes(format!("{line}\nlet x = 1;").as_bytes());
        let (ed, def) = multiline_editor(doc);
        let def = def
            .with_block_comment(format!("{}?", "!".repeat(1024)), "*/", false)
            .unwrap();
        let ed = ed
            .with_syntax_registry(|registry| registry.register(def.clone()))
            .move_point(line.len() + 1);
        let (ed, _) = scroll_with_areas(ed, 20, 3);
        assert_eq!(ed.buffer().syntax_start_state(&def, 1), None);
        let ed = (0..8).fold(ed, |ed, _| scroll_with_areas(ed, 20, 3).0);
        assert_eq!(
            ed.buffer().syntax_start_state(&def, 1),
            Some(LexState::Normal)
        );
    }

    #[test]
    fn expensive_dictionary_lookups_use_the_resumable_cache_path_and_skip_preview() {
        use alloc::format;

        let word = "a".repeat(255);
        let words: Vec<_> = (0..1024).map(|n| format!("{word}{n:04}")).collect();
        let line = format!("{word} ").repeat(SYNTAX_CACHE_BUDGET / 256);
        let doc = Doc::from_bytes(format!("{line}\na").as_bytes());
        let def = SyntaxDef::new(
            "test",
            vec!["test".into()],
            vec![],
            None,
            words.clone(),
            words,
            true,
        )
        .with_raw_strings(true);
        let preview = def.highlight_line_within_budget(
            &doc,
            0..line.len(),
            LexState::Normal,
            SYNTAX_CACHE_BUDGET,
        );
        let (ed, _) = multiline_editor(doc);
        let ed = ed
            .with_syntax_registry(|registry| registry.register(def.clone()))
            .move_point(line.len() + 1);
        let (ed, _) = scroll_with_areas(ed, 20, 3);
        assert_eq!(
            (preview.is_empty(), ed.buffer().syntax_start_state(&def, 1)),
            (true, None)
        );
        let (ed, _) = scroll_with_areas(ed, 20, 3);
        assert_eq!(
            ed.buffer().syntax_start_state(&def, 1),
            Some(LexState::Normal)
        );
    }

    #[test]
    fn editing_after_a_pending_line_preserves_its_scanner() {
        let mut bytes = vec![b'x'; SYNTAX_CACHE_BUDGET + 4];
        bytes[..2].copy_from_slice(b"/*");
        let second = bytes.len() + 1;
        bytes.extend_from_slice(b"\nlet x = 1;");
        let (ed, def) = multiline_editor(Doc::from_bytes(&bytes));
        let (ed, _) = scroll_with_areas(ed.move_point(second).insert_at(second, b"z"), 20, 3);
        assert_eq!(ed.buffer().syntax_start_state(&def, 1), None);
        let (ed, _) = scroll_with_areas(ed.insert_at(second, b"z"), 20, 3);
        assert_eq!(
            ed.buffer().syntax_start_state(&def, 1),
            Some(LexState::BlockComment {
                depth: core::num::NonZeroUsize::MIN
            })
        );
    }

    #[test]
    fn editing_a_pending_line_invalidates_its_scanner() {
        let mut bytes = vec![b'x'; SYNTAX_CACHE_BUDGET + 4];
        bytes[..2].copy_from_slice(b"/*");
        let second = bytes.len() + 1;
        bytes.extend_from_slice(b"\nlet x = 1;");
        let (ed, def) = multiline_editor(Doc::from_bytes(&bytes));
        let (ed, _) = scroll_with_areas(ed.move_point(second), 20, 3);
        assert_eq!(ed.buffer().syntax_start_state(&def, 1), None);
        // This closer is before the saved position inside the unfinished line.
        let ed = ed.insert_at(2, b"*/").move_point(second + 2);
        let ed = (0..6).fold(ed, |ed, _| scroll_with_areas(ed, 20, 3).0);
        assert_eq!(
            ed.buffer().syntax_start_state(&def, 1),
            Some(LexState::Normal)
        );
    }

    #[test]
    fn windows_keep_their_areas_in_nested_odd_sized_splits() {
        let ed = Editor::new(Config::default())
            .with_windows(|wm| wm.split(Dir::Right).split(Dir::Below));
        let expected = [
            Rect {
                x: 0,
                y: 0,
                w: 6,
                h: 4,
            },
            Rect {
                x: 0,
                y: 4,
                w: 6,
                h: 3,
            },
            Rect {
                x: 6,
                y: 0,
                w: 5,
                h: 7,
            },
        ];
        let (ed, windows) = scroll_with_areas(ed, 11, 8);
        assert_eq!(windows, windows_with_areas(&ed, 11, 8));
        assert_eq!(windows.len(), expected.len());
        for ((window, area), expected_area) in windows.into_iter().zip(expected) {
            assert_eq!(area, expected_area);
            assert_eq!(window.height as usize, area.h - 1);
        }
    }

    #[test]
    fn shortening_buffer_keeps_viewport_top_at_a_line_start() {
        let ed = Editor::default()
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"abc\ndef")))
            .with_window(|w| Window {
                point: 7,
                top: 4,
                ..w
            });
        let ed = ed.with_current_buffer(|b| b.with_text(Doc::from_bytes(b"xyz")));
        let (ed, _) = scroll_with_areas(ed, 20, 6);
        assert_eq!((ed.window().point, ed.window().top), (3, 0));
    }

    #[test]
    fn scroll_records_body_height_per_window() {
        let ed = Editor::new(Config::default());
        assert_eq!(ed.window().height, 0);
        let ed = scroll_with_areas(ed, 20, 6).0;
        assert_eq!(ed.window().height, 4);
        let ed = scroll_with_areas(ed.with_windows(|wm| wm.split(Dir::Below)), 20, 10).0;
        assert!(ed.windows().windows().iter().all(|w| w.height >= 1));
    }
}
