//! Viewport scrolling and window rectangle layout (§5, §11, A5).
//! `scroll` adjusts each window's `top` and `left_col` so point stays visible, and warms
//! multi-line syntax state caches for the visible viewport.

use crate::editor::{Dir, Editor, Layout, Window};
use crate::width::{Metrics, column};
use crate::{Doc, line_at};
use alloc::vec::Vec;

pub const HUGE_FILE_SYNTAX_BYTES: usize = 100 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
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
        for &(w, area) in &scrolled {
            let buf = ed.buffer_by_id(w.buffer);
            let huge = buf.text().total_bytes() >= HUGE_FILE_SYNTAX_BYTES;
            let syntax = ed.syntax_registry().find_by_filename(buf.name()).cloned();
            if !huge
                && let Some(def) = syntax
                && def.has_multiline_state()
            {
                let first_line = line_at(buf.text(), w.top);
                let through = first_line.saturating_add(area.h.saturating_sub(1));
                ed = ed.ensure_syntax_cache(w.buffer, &def, through);
            }
        }
    }
    (ed, scrolled)
}

fn scroll_window(text: &Doc, mut w: Window, area: Rect, m: Metrics) -> Window {
    let height = area.h.saturating_sub(1).max(1);
    w.height = u32::try_from(height).unwrap_or(u32::MAX);
    let width = area.w.max(1);
    let total = text.total_bytes();
    let p = text.floor_boundary(w.point.min(total));
    let p_line = text.offset_to_line(p).expect("floor_boundary is valid");
    let top_line = line_at(text, w.top);
    if p < w.top || p_line.saturating_sub(top_line) >= height {
        w.top = text.line_to_offset(p_line).expect("p_line < total_lines");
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
