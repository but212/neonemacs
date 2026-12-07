//! Terminal screen cell-grid assembly (§5, §11, A5).
//! `scroll` lives in `neonemacs_core::render`; this module assembles styled cells into a
//! reusable flat grid (`render_windows_into`).

use crate::core::render::Rect;
use crate::core::width::{Metrics, column, pos_and_column, unit_width};
use crate::core::{
    Buffer, Doc, Editor, HighlightScratch, LexState, Mode, Prefix, SyntaxDef, TokenKind, Unit,
    Window, line_at, unit_char,
};
use std::fmt::Write as _;

/// Inline-first UTF-8 cell glyph storage (avoids heap allocation for ASCII/single chars,
/// falling back to `String` only when combining marks exceed 4 UTF-8 bytes).
#[derive(Debug, Clone)]
pub struct CellGlyph(CellGlyphInner);

#[derive(Debug, Clone)]
enum CellGlyphInner {
    Inline { len: u8, buf: [u8; 4] },
    Heap(String),
}

impl CellGlyph {
    pub const SPACE: Self = Self(CellGlyphInner::Inline {
        len: 1,
        buf: [b' ', 0, 0, 0],
    });
    pub const EMPTY: Self = Self(CellGlyphInner::Inline {
        len: 0,
        buf: [0; 4],
    });

    /// Creates a `CellGlyph` from an ASCII byte.
    ///
    /// # Panics
    ///
    /// Panics if `b` is not ASCII.
    #[must_use]
    pub const fn from_ascii(b: u8) -> Self {
        assert!(b.is_ascii(), "CellGlyph::from_ascii requires ASCII byte");
        Self(CellGlyphInner::Inline {
            len: 1,
            buf: [b, 0, 0, 0],
        })
    }

    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // `char::encode_utf8` yields at most 4 bytes.
    pub const fn from_char(c: char) -> Self {
        let mut buf = [0u8; 4];
        let len = c.encode_utf8(&mut buf).len();
        Self(CellGlyphInner::Inline {
            len: len as u8,
            buf,
        })
    }

    /// Returns the glyph as a UTF-8 string slice.
    ///
    /// # Panics
    ///
    /// Panics only if internal inline UTF-8 invariants are violated.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            CellGlyphInner::Inline { len, buf } => {
                std::str::from_utf8(&buf[..usize::from(*len)]).expect("inline glyph is valid UTF-8")
            }
            CellGlyphInner::Heap(s) => s.as_str(),
        }
    }

    /// Appends a character to this glyph.
    ///
    /// # Panics
    ///
    /// Panics only if internal inline UTF-8 invariants are violated.
    #[must_use]
    pub fn push(self, c: char) -> Self {
        let char_len = c.len_utf8();
        match self.0 {
            CellGlyphInner::Inline { len, mut buf } => {
                let cur = usize::from(len);
                if cur + char_len <= 4 {
                    c.encode_utf8(&mut buf[cur..]);
                    Self(CellGlyphInner::Inline {
                        len: u8::try_from(cur + char_len).expect("inline len <= 4"),
                        buf,
                    })
                } else {
                    let mut s = String::with_capacity(cur + char_len);
                    s.push_str(
                        std::str::from_utf8(&buf[..cur]).expect("inline glyph is valid UTF-8"),
                    );
                    s.push(c);
                    Self(CellGlyphInner::Heap(s))
                }
            }
            CellGlyphInner::Heap(mut s) => {
                s.push(c);
                Self(CellGlyphInner::Heap(s))
            }
        }
    }
}

impl std::ops::Deref for CellGlyph {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for CellGlyph {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for CellGlyph {}

impl PartialEq<str> for CellGlyph {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CellGlyph {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for CellGlyph {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl From<&str> for CellGlyph {
    fn from(s: &str) -> Self {
        if s.len() <= 4 {
            let mut buf = [0u8; 4];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            Self(CellGlyphInner::Inline {
                len: u8::try_from(s.len()).expect("inline len <= 4"),
                buf,
            })
        } else {
            Self(CellGlyphInner::Heap(String::from(s)))
        }
    }
}

/// A single terminal cell containing display glyph and syntax style (I-22).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub glyph: CellGlyph,
    pub style: TokenKind,
    /// Drawn in reverse video: the active region or the current search match (I-47).
    pub reverse: bool,
}

impl Cell {
    #[must_use]
    pub const fn plain(glyph: CellGlyph) -> Self {
        Self {
            glyph,
            style: TokenKind::Normal,
            reverse: false,
        }
    }

    #[must_use]
    pub const fn space() -> Self {
        Self::plain(CellGlyph::SPACE)
    }
}

/// Byte ranges drawn in reverse video in the selected window: the active region, and the current
/// search or query-replace match.
fn reversed_ranges(ed: &Editor) -> [Option<(usize, usize)>; 2] {
    let buf = ed.buffer();
    let region = buf.mark().filter(|_| buf.mark_active()).map(|mark| {
        let point = ed.window().point;
        (mark.min(point), mark.max(point))
    });
    let matched = match ed.mode() {
        Mode::Isearch(s) => s.found(),
        Mode::QueryReplace(q) => Some(q.current),
        _ => None,
    };
    [region, matched]
}

/// A screen as a flat row-major cell grid (`cells.len() == cols * rows`, I-60), and the cursor as `(x, y)`.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    cells: Vec<Cell>,
    cols: usize,
    pub(crate) cursor: (usize, usize),
}

#[cfg(test)]
impl Frame {
    /// Returns the row at `y`, or an empty slice if the frame has zero columns.
    ///
    /// # Panics
    /// Panics if a nonzero-width frame has no row at `y`.
    #[must_use]
    pub fn row(&self, y: usize) -> &[Cell] {
        if self.cols == 0 {
            return &[];
        }
        self.cells
            .chunks_exact(self.cols)
            .nth(y)
            .expect("frame row index out of bounds")
    }

    #[must_use]
    fn row_strings(&self) -> Vec<String> {
        self.cells
            .chunks_exact(self.cols.max(1))
            .map(|row| row.iter().map(|c| c.glyph.as_str()).collect::<String>())
            .collect()
    }
}

/// Builds the screen into a new `Frame`. Pure: call `core::render::scroll_with_areas` first to bring point into view.
#[cfg(test)]
#[must_use]
pub(crate) fn frame(ed: &Editor, cols: usize, rows: usize) -> Frame {
    let mut cells = Vec::new();
    let cursor = render_windows_into(
        ed,
        cols,
        rows,
        crate::core::render::windows_with_areas(ed, cols, rows),
        &mut cells,
    );
    Frame {
        cells,
        cols,
        cursor,
    }
}

/// Reusable per-frame scratch buffers for terminal cell-grid assembly.
#[derive(Debug, Default)]
pub struct RenderScratch {
    highlight: HighlightScratch,
    status_buf: String,
}

impl RenderScratch {
    /// Creates an empty `RenderScratch` with no heap allocations.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            highlight: HighlightScratch::new(),
            status_buf: String::new(),
        }
    }

    /// Clears scratch buffers and shrinks capacity exceeding `LINE_SCAN_BYTES` (64 KiB)
    /// so long-running sessions keep bounded RSS.
    pub fn trim_to_cap(&mut self) {
        self.status_buf.clear();
        if self.status_buf.capacity() > LINE_SCAN_BYTES {
            self.status_buf.shrink_to(LINE_SCAN_BYTES);
        }
        let highlight = std::mem::take(&mut self.highlight);
        self.highlight = highlight.trim_to(LINE_SCAN_BYTES);
    }
}

/// Renders `windows` into `grid` in-place (`grid.len() == cols * rows`), returning the cursor `(x, y)`.
/// Reuses `grid`'s allocation when `cols * rows` is unchanged.
pub fn render_windows_into(
    ed: &Editor,
    cols: usize,
    rows: usize,
    windows: Vec<(Window, Rect)>,
    grid: &mut Vec<Cell>,
) -> (usize, usize) {
    let mut scratch = RenderScratch::new();
    render_windows_with_scratch(ed, cols, rows, windows, grid, &mut scratch)
}

/// Renders `windows` into `grid` in-place while reusing `scratch` across lines and frames.
pub fn render_windows_with_scratch(
    ed: &Editor,
    cols: usize,
    rows: usize,
    windows: Vec<(Window, Rect)>,
    grid: &mut Vec<Cell>,
    scratch: &mut RenderScratch,
) -> (usize, usize) {
    let len = cols * rows;
    if grid.len() == len {
        grid.fill(Cell::space());
    } else {
        grid.clear();
        grid.resize(len, Cell::space());
    }

    let m = ed.config().metrics();
    let mut cursor = (0, 0);
    let reversed = reversed_ranges(ed);

    for (i, (w, area)) in windows.into_iter().enumerate() {
        let buf = ed.buffer_by_id(w.buffer);
        let syntax = ed
            .config()
            .syntax_highlight()
            .then(|| ed.syntax_registry().find_by_filename(buf.name()))
            .flatten();
        let marks = if i == ed.windows().selected() {
            reversed.as_slice()
        } else {
            &[]
        };
        let point = w.point.min(buf.text().total_bytes());
        let point_col = column(buf.text(), point, m);
        let (row, col) = window_cells_into(
            grid,
            cols,
            rows,
            syntax,
            buf,
            &w,
            area,
            m,
            marks,
            point_col,
            &mut scratch.highlight,
        );
        let status_row = area.y + area.h.saturating_sub(1);
        if status_row < rows && area.x < cols {
            let max_w = area.w.min(cols - area.x);
            let start = status_row * cols + area.x;
            write_status_text_into(
                buf,
                w.point,
                point_col,
                area.w,
                m,
                &mut scratch.status_buf,
            );
            fit_into(grid, start, max_w, &scratch.status_buf, '-', m);
        }
        if i == ed.windows().selected() {
            cursor = (area.x + col, area.y + row);
        }
    }

    if rows > 0 && cols > 0 {
        let message = if let Some(p) = ed.echoed_prompt() {
            let width = p.cursor_width(m);
            let want = (width + 1).saturating_sub(cols);
            let (rest, skipped) = skip_cells(ed.message(), want, m);
            let x = width.saturating_sub(skipped);
            cursor = (x.min(cols.saturating_sub(1)), rows - 1);
            rest
        } else {
            match ed.mode() {
                Mode::Normal {
                    prefix: Prefix::CtlX,
                } if ed.config().echo_prefix() => "C-x-",
                Mode::Normal {
                    prefix: Prefix::Meta,
                } if ed.config().echo_prefix() => "ESC-",
                _ => ed.message(),
            }
        };
        let start = (rows - 1) * cols;
        fit_into(grid, start, cols, message, ' ', m);
    }

    scratch.trim_to_cap();
    cursor
}

/// Writes the text area of one window into `grid` and returns `(row, col)`.
#[allow(clippy::too_many_arguments)]
fn window_cells_into(
    grid: &mut [Cell],
    grid_cols: usize,
    grid_rows: usize,
    syntax: Option<&SyntaxDef>,
    buf: &Buffer,
    window: &Window,
    area: Rect,
    metrics: Metrics,
    marks: &[Option<(usize, usize)>],
    point_col: usize,
    highlight: &mut HighlightScratch,
) -> (usize, usize) {
    let text = buf.text();
    let height = area.text_height();
    let total = text.total_bytes();
    let total_lines = text.total_lines();
    let point = window.point.min(total);
    let mut cursor = (0, 0);
    let first_line = line_at(text, window.top);
    let mut start = text.line_to_offset(first_line).expect("line exists");
    for (drawn_rows, line) in (first_line..total_lines).take(height).enumerate() {
        let next = if line + 1 < total_lines {
            Some(text.line_to_offset(line + 1).expect("next line exists"))
        } else {
            None
        };
        let end = next.map_or(total, |offset| offset - 1);
        if start <= point && point <= end {
            cursor = (drawn_rows, point_col.saturating_sub(window.left_col));
        }
        let target_row = area.y + drawn_rows;
        if target_row < grid_rows && area.x < grid_cols {
            let max_w = area.w.min(grid_cols - area.x);
            let row_start = target_row * grid_cols + area.x;
            let line_syntax = syntax.and_then(|def| {
                let state = if def.has_multiline_state() {
                    buf.syntax_start_state(def, line)?
                } else {
                    LexState::Normal
                };
                Some((def, state))
            });
            line_cells_with_scratch(
                &mut grid[row_start..row_start + max_w],
                line_syntax,
                text,
                start..end,
                window.left_col,
                metrics,
                marks,
                highlight,
            );
        }
        start = next.unwrap_or(total);
    }
    cursor
}

const SYNTAX_PREFIX_BUDGET: usize = 4096;
const LINE_SCAN_BYTES: usize = 64 * 1024;
const LINE_HIGHLIGHT_WORK_BUDGET: usize = 256 * 1024;
const CELL_GLYPH_BYTES: usize = 8 * 1024;

/// Attaches a zero-width mark to the last base glyph, skipping wide-glyph continuation cells.
fn append_combining_mark(cells: &mut [Cell], mark: char) {
    if let Some(cell) = cells.iter_mut().rfind(|cell| !cell.glyph.is_empty())
        && cell.glyph.len() + mark.len_utf8() <= CELL_GLYPH_BYTES
    {
        let base = std::mem::replace(&mut cell.glyph, CellGlyph::EMPTY);
        cell.glyph = base.push(mark);
    }
}

#[cfg(test)]
fn line_cells_into(
    cells: &mut [Cell],
    syntax: Option<(&SyntaxDef, LexState)>,
    text: &Doc,
    line: std::ops::Range<usize>,
    left: usize,
    metrics: Metrics,
    marks: &[Option<(usize, usize)>],
) {
    let mut scratch = HighlightScratch::new();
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

/// Writes cells of one line from `left` across `width` columns into `cells`.
/// A line cut at the right edge or by the viewport scan limit shows `$` in the last column (A5).
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn line_cells_with_scratch(
    cells: &mut [Cell],
    syntax: Option<(&SyntaxDef, LexState)>,
    text: &Doc,
    line: std::ops::Range<usize>,
    left: usize,
    metrics: Metrics,
    marks: &[Option<(usize, usize)>],
    highlight: &mut HighlightScratch,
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

    let heading_style = syntax.and_then(|(def, _)| {
        def.heading_style_within_budget(text, start..end, LINE_HIGHLIGHT_WORK_BUDGET)
    });
    let has_tokens = if let Some((def, start_state)) = syntax
        && heading_style.is_none()
    {
        let scan_end = if long_line {
            let limit = text.floor_boundary(start.saturating_add(LINE_SCAN_BYTES).min(end));
            let (mut cap_end, mut scan_col) = (pos, col);
            while cap_end < limit && scan_col < right {
                let Some((unit, len)) = text.decode_at(cap_end) else {
                    break;
                };
                scan_col += unit_width(unit, scan_col, metrics);
                cap_end += len;
            }
            def.highlight_preview_end(text, cap_end, limit, end)
        } else {
            Some(end)
        };
        if let Some(end) = scan_end {
            let scratch = std::mem::take(highlight);
            *highlight = def.highlight_line_with_scratch(
                text,
                start..end,
                start_state,
                LINE_HIGHLIGHT_WORK_BUDGET,
                scratch,
            );
            true
        } else {
            false
        }
    } else {
        false
    };
    let token_kinds = if has_tokens { highlight.tokens() } else { &[] };

    let draw_end = text.floor_boundary(pos.saturating_add(LINE_SCAN_BYTES).min(end));
    let mut base_visible = false;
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
        let style = heading_style.unwrap_or_else(|| {
            token_kinds
                .get(pos - start)
                .copied()
                .unwrap_or(TokenKind::Normal)
        });
        let reverse = marks
            .iter()
            .flatten()
            .any(|&(from, to)| from <= pos && pos < to);
        if width_of_unit == 0 {
            if base_visible {
                append_combining_mark(&mut cells[..col - left], unit_char(unit));
            }
        } else if unit == Unit::Char('\t') {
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

/// Up to 3 cells for one character without heap allocation: control characters as `^X`,
/// C1 as `\HH`, tabs as spaces, and wide characters followed by `CellGlyph::EMPTY`.
fn glyph(c: char, w: usize) -> ([CellGlyph; 3], usize) {
    if c == '\t' {
        return ([CellGlyph::SPACE, CellGlyph::SPACE, CellGlyph::SPACE], w);
    }
    if let Ok(b) = u8::try_from(c)
        && b < 0x20
    {
        return (
            [
                CellGlyph::from_ascii(b'^'),
                CellGlyph::from_ascii(b + 64),
                CellGlyph::EMPTY,
            ],
            2,
        );
    }
    let code = c as u32;
    if code == 0x7F {
        return (
            [
                CellGlyph::from_ascii(b'^'),
                CellGlyph::from_ascii(b'?'),
                CellGlyph::EMPTY,
            ],
            2,
        );
    }
    if (0x80..=0x9F).contains(&code) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let b = code as usize;
        return (
            [
                CellGlyph::from_ascii(b'\\'),
                CellGlyph::from_ascii(HEX[b >> 4]),
                CellGlyph::from_ascii(HEX[b & 0xF]),
            ],
            3,
        );
    }
    (
        [CellGlyph::from_char(c), CellGlyph::EMPTY, CellGlyph::EMPTY],
        w.min(3),
    )
}

#[cfg(test)]
fn status_text_with_col(
    buf: &Buffer,
    point: usize,
    display_col: usize,
    width: usize,
    m: Metrics,
) -> String {
    let mut out = String::new();
    write_status_text_into(buf, point, display_col, width, m, &mut out);
    out
}

fn write_status_text_into(
    buf: &Buffer,
    point: usize,
    display_col: usize,
    width: usize,
    m: Metrics,
    out: &mut String,
) {
    let mark = if buf.modified() { "**" } else { "--" };
    let view = if buf.view_only() { " (view)" } else { "" };
    let percent = (point as u128 * 100)
        .checked_div(buf.text().total_bytes() as u128)
        .unwrap_or(100);
    let text = buf.text();
    let line = line_at(text, point) + 1;
    let col = display_col + 1;
    let name = buf.name();
    let eol = buf.eol().label();

    out.clear();
    let _ = write!(out, "-{mark}-  {name}{view}  {eol}  {line}:{col}  {percent}%");
    // The modeline uses fixed-width control glyphs, not document tab stops.
    if out.chars().map(|c| m.char(c)).sum::<usize>() <= width {
        return;
    }
    out.clear();
    let _ = write!(out, "-{mark}-  {name}{view}  {line}:{col}  {percent}%");
    if out.chars().map(|c| m.char(c)).sum::<usize>() <= width {
        return;
    }
    out.clear();
    let _ = write!(out, "-{mark}-  {name}{view}  {line}:{col}");
}

/// Drops leading characters until at least `cells` display columns are gone. Returns the rest and the columns dropped.
fn skip_cells(s: &str, cells: usize, m: Metrics) -> (&str, usize) {
    let mut skipped = 0;
    for (i, c) in s.char_indices() {
        if skipped >= cells {
            return (&s[i..], skipped);
        }
        skipped += m.char(c);
    }
    ("", skipped)
}

/// Fits `s` into `width` cells at `grid[start..start + width]`, padding with `fill`.
fn fit_into(grid: &mut [Cell], start: usize, width: usize, s: &str, fill: char, m: Metrics) {
    let out = &mut grid[start..start + width];
    let mut col = 0;
    for c in s.chars() {
        let w = m.char(c);
        if w == 0 {
            append_combining_mark(&mut out[..col], c);
            continue;
        }
        if col + w > width {
            break;
        }
        let (pieces, piece_count) = glyph(c, w);
        for (offset, piece) in pieces.into_iter().take(piece_count).enumerate() {
            out[col + offset] = Cell::plain(piece);
        }
        col += w;
    }
    out[col..].fill(Cell::plain(CellGlyph::from_char(fill)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::effect::Event;
    use crate::core::render::scroll_with_areas;
    use crate::core::width::bytes_width;
    use crate::core::{
        Backing, Code, Config, DocBuilder, Eol, Key, MAX_SLICE_BYTES, Replace, Setting, Value,
        highlight_line, parse_key, step,
    };
    use crate::shell::{RecoveryPolicy, lua, perform_all};
    use std::num::NonZeroU8;

    const M8: Metrics = Metrics::new(NonZeroU8::new(8).unwrap(), false);
    const OLD_SYNTAX_THRESHOLD: usize = 100 << 20;

    fn set_mark(ed: Editor) -> Editor {
        let point = ed.window().point;
        ed.with_current_buffer(|b| b.set_mark(Some(point)))
    }

    fn bootstrapped() -> Editor {
        let lua = lua::new_state().unwrap();
        lua::bootstrap(
            Editor::new(Config::default()),
            &lua,
            &RecoveryPolicy::Disabled,
        )
    }

    fn screen(text: &str, point: usize, cols: usize, rows: usize) -> Frame {
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(text.as_bytes())))
            .with_window(|w| Window { point, ..w });
        let (ed, _) = scroll_with_areas(ed, cols, rows);
        frame(&ed, cols, rows)
    }

    fn screen_rows(text: &str, point: usize, cols: usize, rows: usize) -> Vec<String> {
        screen(text, point, cols, rows).row_strings()
    }

    fn reversed(frame: &Frame, row: usize) -> Vec<bool> {
        frame.row(row).iter().map(|c| c.reverse).collect()
    }

    fn drawn(ed: Editor, cols: usize, rows: usize) -> Frame {
        frame(&scroll_with_areas(ed, cols, rows).0, cols, rows)
    }

    #[test]
    #[should_panic(expected = "frame row index out of bounds")]
    fn frame_row_rejects_an_index_that_would_wrap_to_zero() {
        let f = frame(&Editor::default(), 4, 4);
        let _ = f.row(1usize << (usize::BITS - 2));
    }

    #[test]
    fn the_active_region_is_reversed_and_only_it() {
        let ed = set_mark(
            Editor::new(Config::default())
                .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"abc def"))),
        );
        let ed = ed.with_window(|w| Window { point: 4, ..w });
        let f = drawn(ed.clone(), 10, 4);
        let want: Vec<bool> = (0..10).map(|i| (0..4).contains(&i)).collect();
        assert_eq!(reversed(&f, 0), want);

        let ed = ed
            .with_current_buffer(|b| b.set_mark(Some(4)))
            .with_window(|w| Window { point: 0, ..w });
        assert_eq!(reversed(&drawn(ed, 10, 4), 0), want);
    }

    #[test]
    fn an_inactive_mark_shows_nothing() {
        let ed = set_mark(
            Editor::new(Config::default())
                .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"abc def"))),
        );
        let (ed, fx) = step(ed, Event::Key(Key::ctrl('g')));
        let ed = perform_all(ed, None, fx, &RecoveryPolicy::Disabled);
        let f = drawn(ed, 10, 4);
        assert!(f.cells.iter().all(|c| !c.reverse));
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

    #[test]
    fn viewport_streams_lines_across_slices_through_the_last_line() {
        let doc = DocBuilder::new()
            .push_bytes(&vec![b'\n'; MAX_SLICE_BYTES - 1])
            .push_bytes(b"abc")
            .push_bytes(b"def\n\nlast")
            .finish();
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(doc))
            .with_window(|w| Window {
                top: MAX_SLICE_BYTES - 1,
                point: MAX_SLICE_BYTES - 1 + b"abcdef\n\nla".len(),
                ..w
            });
        let f = frame(&ed, 8, 6);
        assert_eq!(
            &f.row_strings()[..4],
            ["abcdef  ", "        ", "last    ", "        "]
        );
        assert_eq!(f.cursor, (2, 2));
    }

    #[test]
    fn combining_mark_joins_previous_cell_or_drops_at_left_edge() {
        assert_eq!(cells_of("e\u{301}x", 0, 4), ["e\u{301}", "x", " ", " "]);
        assert_eq!(cells_of("e\u{301}x", 1, 3), ["x", " ", " "]);
    }

    #[test]
    fn a_region_over_wide_hangul_reverses_both_cells_of_each_glyph() {
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| {
                b.with_text(Doc::from_bytes("가나다".as_bytes()))
                    .set_mark(Some(3))
            })
            .with_window(|w| Window { point: 6, ..w });
        let f = drawn(ed, 10, 4);
        let want: Vec<bool> = (0..10).map(|i| (2..4).contains(&i)).collect();
        assert_eq!(reversed(&f, 0), want);
    }

    #[test]
    fn only_the_selected_window_shows_the_region() {
        let ed =
            set_mark(bootstrapped().with_current_buffer(|b| b.with_text(Doc::from_bytes(b"abc"))))
                .with_window(|w| Window { point: 2, ..w });
        let (ed, fx) = step(ed, Event::Key(Key::ctrl('x')));
        let ed = perform_all(ed, None, fx, &RecoveryPolicy::Disabled);
        let (ed, fx) = step(ed, Event::Key(Key::plain(Code::Char('2'))));
        let ed = perform_all(ed, None, fx, &RecoveryPolicy::Disabled);
        let f = drawn(ed, 10, 8);
        let with_region = (0..8)
            .filter(|&r| f.row(r).iter().any(|c| c.reverse))
            .count();
        assert_eq!(with_region, 1);
    }

    #[test]
    fn the_current_search_match_is_reversed() {
        let mut ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"abc def")));
        for key in [
            Key::ctrl('s'),
            Key::plain(Code::Char('d')),
            Key::plain(Code::Char('e')),
        ] {
            let (next, fx) = step(ed, Event::Key(key));
            ed = perform_all(next, None, fx, &RecoveryPolicy::Disabled);
        }
        let f = drawn(ed, 10, 4);
        let want: Vec<bool> = (0..10).map(|i| (4..6).contains(&i)).collect();
        assert_eq!(reversed(&f, 0), want);
    }

    #[test]
    fn active_region_and_search_match_are_both_reversed() {
        let mut ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"abc def")));
        for key in [
            Key::ctrl('s'),
            Key::plain(Code::Char('d')),
            Key::plain(Code::Char('e')),
        ] {
            let (next, fx) = step(ed, Event::Key(key));
            ed = perform_all(next, None, fx, &RecoveryPolicy::Disabled);
        }
        let ed = ed
            .with_current_buffer(|b| b.set_mark(Some(0)))
            .with_window(|w| Window { point: 2, ..w });
        let want: Vec<bool> = (0..10).map(|i| i < 2 || (4..6).contains(&i)).collect();
        assert_eq!(reversed(&drawn(ed, 10, 4), 0), want);
    }

    #[test]
    fn the_query_replace_match_is_reversed() {
        let mut ed =
            bootstrapped().with_current_buffer(|b| b.with_text(Doc::from_bytes(b"abc def")));
        for key in [
            parse_key("M-%").unwrap(),
            Key::plain(Code::Char('d')),
            Key::plain(Code::Char('e')),
            Key::plain(Code::Char('f')),
            Key::plain(Code::Enter),
            Key::plain(Code::Char('x')),
            Key::plain(Code::Enter),
        ] {
            let (next, fx) = step(ed, Event::Key(key));
            ed = perform_all(next, None, fx, &RecoveryPolicy::Disabled);
        }
        let want: Vec<bool> = (0..10).map(|i| (4..7).contains(&i)).collect();
        assert_eq!(reversed(&drawn(ed, 10, 4), 0), want);
    }

    #[test]
    fn echo_prefix_pending_keys_and_toggle_behavior() {
        let echo = |ed: Editor| drawn(ed, 12, 4).row_strings()[3].trim_end().to_owned();
        let send = |mut ed: Editor, seq: &str| {
            for token in seq.split_whitespace() {
                let (next, fx) = step(ed, Event::Key(parse_key(token).unwrap()));
                ed = perform_all(next, None, fx, &RecoveryPolicy::Disabled);
            }
            ed
        };

        let off = Editor::new(
            Config::default()
                .set(Setting::EchoPrefix, Value::Bool(false))
                .unwrap(),
        )
        .set_message("Wrote f");
        assert_eq!(echo(send(off.clone(), "C-x")), "Wrote f");
        assert_eq!(echo(send(off, "ESC")), "Wrote f");

        let on = Editor::new(Config::default()).set_message("Wrote f");
        assert_eq!(echo(on.clone()), "Wrote f");
        assert_eq!(echo(send(on.clone(), "C-x")), "C-x-");
        assert_eq!(echo(send(on.clone(), "ESC")), "ESC-");
        assert_eq!(echo(send(on, "C-x C-g")), "Quit");
    }

    #[test]
    fn syntax_highlight_off_draws_every_cell_plain() {
        let styled = |highlight: bool| {
            let config = Config::default()
                .set(Setting::SyntaxHighlight, Value::Bool(highlight))
                .unwrap();
            let ed = Editor::new(config).with_syntax_registry(|reg| {
                reg.register(SyntaxDef::new(
                    "t",
                    vec!["t".to_owned()],
                    vec![],
                    None,
                    vec!["let".to_owned()],
                    vec![],
                    false,
                ))
            });
            let (ed, id) = ed.add_buffer("a.t", Doc::from_bytes(b"let x"), Backing::None);
            let ed = ed.with_window(|w| Window {
                buffer: id,
                point: 0,
                ..w
            });
            drawn(ed, 10, 4)
                .row(0)
                .iter()
                .any(|c| c.style != TokenKind::Normal)
        };
        assert!(styled(true));
        assert!(!styled(false));
    }

    #[test]
    fn frame_hangul_and_tab() {
        let r = screen_rows("가나\na\tb", 0, 10, 4);
        assert_eq!(r[0], format!("가나{}", " ".repeat(6)));
        assert_eq!(r[1], "a       b ");
    }

    #[test]
    fn right_edge_overflow_clips_wide_and_long_lines_with_dollar() {
        assert_eq!(screen_rows("abcd가", 0, 5, 3)[0], "abcd$");
        assert_eq!(screen_rows("가", 0, 1, 3)[0], "$");
        assert_eq!(screen_rows("abcdefghijklmnop", 0, 10, 3)[0], "abcdefghi$");
    }

    #[test]
    fn frame_control_and_c1_glyphs() {
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(&[0x01, b'x', 0x85])));
        let ed = scroll_with_areas(ed, 10, 3).0;
        let f = frame(&ed, 10, 3);
        assert_eq!(f.row_strings()[0], "^Ax\\85    ");
    }

    #[test]
    fn frame_status_line_shows_name_state_and_percent() {
        let ed = Editor::new(Config::default()).with_current_buffer(|b| {
            b.with_text(Doc::from_bytes(b"abc"))
                .mark_modified()
                .set_view_only(true)
                .set_name("f.txt")
        });
        let ed = scroll_with_areas(ed, 40, 3).0;
        let f = frame(&ed, 40, 3);
        let r = f.row_strings();
        assert!(r[1].starts_with("-**-  f.txt (view)  LF  1:1  0%"));
        assert!(r[1].ends_with('-'));
    }

    fn status_editor(eol: Eol) -> Editor {
        let config = Config::default()
            .set(
                crate::core::Setting::DefaultEol,
                crate::core::Value::Str(eol.label().to_ascii_lowercase()),
            )
            .unwrap();
        Editor::new(config)
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"abc")).set_name("f.txt"))
    }

    #[test]
    fn status_line_shows_eol_and_drops_segments_by_width() {
        let cases = [
            (Eol::Crlf, 26, "----  f.txt  CRLF  1:1  0%".to_owned()),
            (Eol::Lf, 24, "----  f.txt  LF  1:1  0%".to_owned()),
            (Eol::Crlf, 25, format!("{:-<25}", "----  f.txt  1:1  0%")),
            (Eol::Crlf, 19, format!("{:-<19}", "----  f.txt  1:1")),
        ];
        for (eol, width, expected) in cases {
            let ed = scroll_with_areas(status_editor(eol), width, 3).0;
            assert_eq!(frame(&ed, width, 3).row_strings()[1], expected);
        }
    }

    #[test]
    fn status_line_position_counts_lines_and_display_columns() {
        let text = Doc::from_bytes("a\n가\tb".as_bytes());
        let ed = Editor::new(Config::default()).with_current_buffer(|b| b.with_text(text));
        let buf = ed.buffer();
        let end = buf.text().total_bytes();
        let end_col = column(buf.text(), end, M8);
        assert!(status_text_with_col(buf, end, end_col, 60, M8).contains("  2:10  "));
        assert!(
            status_text_with_col(buf, 0, column(buf.text(), 0, M8), 60, M8).contains("  1:1  ")
        );
        assert!(status_text_with_col(buf, end + 99, end_col, 60, M8).contains("  2:10  "));
    }

    #[test]
    fn frame_cursor_and_scroll_follow_point() {
        let f = screen("가b", 3, 10, 4);
        assert_eq!(f.cursor, (2, 0));

        let r = screen_rows("1\n2\n3\n4\n5", 8, 10, 4);
        assert_eq!(r[0], "5         ");
    }

    #[test]
    fn status_line_large_point_percentage_calculation() {
        let text = Doc::from_bytes(b"hello world");
        let ed = Editor::new(Config::default()).with_current_buffer(|b| b.with_text(text));
        let s = status_text_with_col(ed.buffer(), 5, column(ed.buffer().text(), 5, M8), 40, M8);
        assert!(s.contains("45%"));
    }

    #[test]
    fn custom_prompt_owns_the_echo_cursor_until_a_notice() {
        use crate::core::{Prompt, Purpose};

        let mut prompt = Prompt::new("Custom: ", Purpose::FindFile);
        prompt.before.push('a');
        prompt.after.push('b');
        let ed = Editor::default().with_prompt(prompt, None);
        let rendered = frame(&ed, 40, 4);
        assert!(rendered.row_strings()[3].starts_with("Custom: ab"));
        assert_eq!(rendered.cursor, (9, 3));

        let ed = ed.set_message("Custom: ab");
        assert_eq!(frame(&ed, 40, 4).cursor, (0, 0));
        let (ed, fx) = step(ed, Event::Key(Key::plain(Code::Char('x'))));
        assert!(fx.is_empty());
        let rendered = frame(&ed, 40, 4);
        assert!(rendered.row_strings()[3].starts_with("Custom: axb"));
        assert_eq!(rendered.cursor, (10, 3));
    }

    #[test]
    fn prompt_cursor_scroll_and_note_message_behavior() {
        let open_find_file = || {
            let mut ed = Editor::new(Config::default());
            for key in [Key::ctrl('x'), Key::ctrl('f')] {
                let (next, fx) = step(ed, Event::Key(key));
                ed = perform_all(next, None, fx, &RecoveryPolicy::Disabled);
            }
            ed
        };

        let mut ed = open_find_file();
        for c in ['가', 'a'] {
            let (next, fx) = step(ed, Event::Key(Key::plain(Code::Char(c))));
            ed = perform_all(next, None, fx, &RecoveryPolicy::Disabled);
        }
        assert_eq!(frame(&ed, 40, 4).cursor, (14, 3));

        let mut ed = open_find_file();
        for _ in 0..30 {
            let (next, fx) = step(ed, Event::Key(Key::plain(Code::Char('x'))));
            ed = perform_all(next, None, fx, &RecoveryPolicy::Disabled);
        }
        let f = frame(&ed, 20, 4);
        assert_eq!(f.cursor, (19, 3));
        let echo = f.row_strings()[3].clone();
        assert!(echo.starts_with(&"x".repeat(19)), "{echo}");

        let ed = open_find_file().set_message("No match");
        assert_eq!(frame(&ed, 40, 4).cursor, (0, 0));

        let ed = open_find_file();
        let same_text = ed.message().to_owned();
        let ed = ed.set_message(same_text);
        assert_eq!(frame(&ed, 40, 4).cursor, (0, 0));
        let (ed, fx) = step(ed, Event::Key(Key::plain(Code::Char('a'))));
        assert!(fx.is_empty());
        assert_eq!(frame(&ed, 40, 4).cursor, (12, 3));
    }

    #[test]
    fn long_line_highlighting_covers_visible_tokens_after_combining_marks() {
        let m = M8;
        let def = SyntaxDef::new(
            "t",
            vec!["t".to_owned()],
            vec![],
            None,
            vec!["let".to_owned()],
            vec![],
            false,
        );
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
                highlight_line(Some(&def), &text, 0..input.len())[input.len() - 3],
                TokenKind::Keyword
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
        let def = SyntaxDef::new(
            "t",
            vec!["t".to_owned()],
            vec![],
            None,
            vec!["a".to_owned()],
            vec![],
            false,
        );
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
        assert_eq!(cells[0].style, TokenKind::Normal);
        assert_eq!(cells[19].glyph, "$");
    }

    #[test]
    fn long_line_highlighting_preserves_comment_prefixes_crossing_right_edge() {
        let m = M8;
        for prefix in ["///", "<!--", "※※"] {
            let def = SyntaxDef::new(
                "t",
                vec!["t".to_owned()],
                vec![],
                Some(prefix.to_owned()),
                vec![],
                vec![],
                false,
            );
            let block = SyntaxDef::new(
                "t",
                vec!["t".to_owned()],
                vec![],
                None,
                vec![],
                vec![],
                false,
            )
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
    fn long_line_highlighting_preserves_raw_string_openers_crossing_right_edge() {
        let def = SyntaxDef::new(
            "t",
            vec!["t".to_owned()],
            vec![],
            None,
            vec![],
            vec![],
            false,
        )
        .with_raw_strings(true);
        for count in [1, usize::from(u8::MAX)] {
            let hashes = "#".repeat(count);
            let input = format!(
                "{}r{hashes}\"{}\"{hashes}",
                " ".repeat(18),
                "x".repeat(5000)
            );
            let text = Doc::from_bytes(input.as_bytes());
            for width in [20, 300] {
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
                assert_eq!(
                    cells[18].style,
                    TokenKind::String,
                    "hashes={count}, width={width}"
                );
            }
        }
    }

    #[test]
    fn long_line_highlighting_checks_full_heading_prefix_beyond_right_edge() {
        let m = M8;
        let prefix = format!("{}###", " ".repeat(18));
        let def = SyntaxDef::new(
            "t",
            vec!["t".to_owned()],
            vec![],
            None,
            vec![],
            vec![],
            false,
        )
        .with_heading_prefix(Some(prefix));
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
                highlight_line(Some(&def), &text, 0..input.len())[18],
                expected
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
            let def = SyntaxDef::new(
                "t",
                vec!["t".to_owned()],
                vec![],
                None,
                vec![],
                vec![],
                false,
            )
            .with_heading_prefix(Some(prefix));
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
        let def = SyntaxDef::new(
            "t",
            vec!["t".to_owned()],
            vec![],
            None,
            vec![keyword.clone()],
            vec![],
            false,
        );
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
        .with_heading_prefix(Some("#".to_owned()));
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

    fn huge_doc_with_prefix(prefix: &[u8]) -> Doc {
        let mut huge = Doc::from_bytes(&vec![b'x'; 16 * 1024]);
        for _ in 0..13 {
            let dup = huge.clone();
            huge = huge
                .apply(Replace {
                    offset: 0,
                    delete_len: 0,
                    insert: dup,
                })
                .unwrap()
                .0;
        }
        assert!(huge.total_bytes() >= OLD_SYNTAX_THRESHOLD);
        if prefix.is_empty() {
            huge
        } else {
            huge.apply(Replace {
                offset: 0,
                delete_len: 0,
                insert: Doc::from_bytes(prefix),
            })
            .unwrap()
            .0
        }
    }

    #[test]
    fn viewport_draws_lines_after_a_large_terminated_line() {
        let doc = huge_doc_with_prefix(b"");
        let doc = doc
            .clone()
            .replace(doc.total_bytes(), 0, b"\n\nlast")
            .unwrap()
            .0;
        let ed = Editor::new(Config::default()).with_current_buffer(|b| b.with_text(doc));
        let rows = frame(&ed, 8, 5).row_strings();
        assert_eq!(&rows[..3], ["xxxxxxx$", "        ", "last    "]);
    }

    fn multiline_viewport_editor(doc: Doc, first_visible: usize) -> Editor {
        let def = SyntaxDef::new(
            "demo",
            vec!["demo".to_owned()],
            vec![],
            Some("//".to_owned()),
            vec!["let".to_owned()],
            vec![],
            false,
        )
        .with_block_comment("/*", "*/", false)
        .unwrap();
        Editor::default()
            .with_syntax_registry(|reg| reg.register(def))
            .with_current_buffer(|b| b.set_name("test.demo").with_text(doc))
            .move_point(first_visible)
    }

    #[test]
    fn crossing_the_old_file_size_threshold_preserves_multiline_styles() {
        let prefix = b"/*\nlet x = 1;\n";
        let huge = huge_doc_with_prefix(prefix);
        let below = huge.slice(0..OLD_SYNTAX_THRESHOLD - 1).unwrap();
        let at = huge.slice(0..OLD_SYNTAX_THRESHOLD).unwrap();
        let small_view = drawn(multiline_viewport_editor(below, 3), 20, 3);
        let large_view = drawn(multiline_viewport_editor(at, 3), 20, 3);
        assert_eq!(small_view.row(0)[0].style, TokenKind::Comment);
        assert_eq!(large_view.row(0), small_view.row(0));
    }

    #[test]
    fn long_preceding_line_resumes_without_guessing_its_state() {
        for (prefix, style) in [("// ", TokenKind::Keyword), ("/*", TokenKind::Comment)] {
            let preceding = format!("{prefix}{}\n", "x".repeat(512 * 1024));
            let doc = Doc::from_bytes(format!("{preceding}let x = 1;").as_bytes());
            let (mut ed, _) =
                scroll_with_areas(multiline_viewport_editor(doc, preceding.len()), 20, 3);
            let view = frame(&ed, 20, 3);
            assert_eq!(view.row(0)[0].glyph, "l");
            if style == TokenKind::Comment {
                assert_eq!(view.row(0)[0].style, TokenKind::Normal);
            }
            for _ in 0..6 {
                (ed, _) = scroll_with_areas(ed, 20, 3);
            }
            assert_eq!(frame(&ed, 20, 3).row(0)[0].style, style);
        }
    }

    #[test]
    fn visible_line_omits_tokens_when_delimiter_work_exceeds_budget() {
        let left = SYNTAX_PREFIX_BUDGET + 2048;
        let line = format!("{}let x = 1;", "!".repeat(left));
        for (open, style) in [
            ("/*".to_owned(), TokenKind::Keyword),
            (format!("{}?", "!".repeat(1024)), TokenKind::Normal),
        ] {
            let def = SyntaxDef::new(
                "demo",
                vec!["demo".to_owned()],
                vec![],
                None,
                vec!["let".to_owned()],
                vec![],
                false,
            )
            .with_block_comment(open, "*/", false)
            .unwrap();
            let ed = Editor::default()
                .with_syntax_registry(|reg| reg.register(def))
                .with_current_buffer(|b| {
                    b.set_name("test.demo")
                        .with_text(Doc::from_bytes(line.as_bytes()))
                })
                .move_point(left)
                .with_window(|w| Window {
                    left_col: left,
                    ..w
                });
            let view = drawn(ed, 20, 3);
            assert_eq!(view.row(0)[0].glyph, "l");
            assert_eq!(view.cursor, (0, 0));
            assert_eq!(view.row(0)[0].style, style);
        }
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
        .with_heading_prefix(Some("#".to_owned()));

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
    fn cell_glyph_from_ascii_accepts_ascii() {
        assert_eq!(CellGlyph::from_ascii(b'A').as_str(), "A");
    }

    #[test]
    #[should_panic(expected = "CellGlyph::from_ascii requires ASCII byte")]
    fn cell_glyph_from_ascii_rejects_non_ascii() {
        let _ = CellGlyph::from_ascii(0x80);
    }

    #[test]
    fn fit_into_escapes_ansi_osc52_del_and_tab_in_echo_and_buffer_names() {
        for (payload, expected) in [
            ("\x1b[31mred\x1b[0m", "^[[31mred^[[0m"),
            ("\x1b]52;c;SGVsbG8=\x07", "^[]52;c;SGVsbG8=^G"),
            ("\u{9d}52;c;SGVsbG8=\u{9c}", "\\9D52;c;SGVsbG8=\\9C"),
            ("a\tb\x7f", "a  b^?"),
        ] {
            let ed = Editor::new(Config::default())
                .with_current_buffer(|b| b.set_name(payload))
                .set_message(payload);
            let f = frame(&ed, 48, 3);
            let rows = f.row_strings();
            assert!(
                !rows[1].chars().any(char::is_control),
                "status: {:?}",
                rows[1]
            );
            assert!(
                !rows[2].chars().any(char::is_control),
                "echo: {:?}",
                rows[2]
            );
            assert!(
                rows[1].starts_with(&format!("----  {expected}")),
                "status row {:?} missing {expected}",
                rows[1]
            );
            assert!(
                rows[2].starts_with(expected),
                "echo row {:?} missing {expected}",
                rows[2]
            );
            assert_eq!(bytes_width(rows[1].as_bytes(), M8), 48);
            assert_eq!(bytes_width(rows[2].as_bytes(), M8), 48);
        }
    }

    #[test]
    fn modeline_keeps_fields_when_fixed_width_tab_leaves_room() {
        let ed = Editor::new(Config::default()).with_current_buffer(|b| b.set_name("ab\tc"));
        let f = frame(&ed, 26, 3);
        assert_eq!(f.row_strings()[1], "----  ab  c  LF  1:1  100%");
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

        let ed = Editor::new(Config::default()).set_message("가\u{0301}x");
        let f = frame(&ed, 6, 3);
        assert_eq!(f.row(2)[0].glyph, "가\u{0301}");
        assert_eq!(f.row(2)[1].glyph, "");
        assert_eq!(f.row(2)[2].glyph, "x");
    }

    #[test]
    fn render_windows_with_scratch_matches_render_windows_into_and_trims_to_cap() {
        use crate::core::SyntaxDef;
        use crate::core::render::scroll_with_areas;

        let def = SyntaxDef::new(
            "rust",
            vec![],
            vec!["*scratch*".into()],
            Some("//".into()),
            vec!["let".into(), "fn".into()],
            vec!["usize".into()],
            false,
        );
        let code = "fn main() {\n    let x: usize = 1; // ok\n}\n";
        let ed = Editor::new(Config::default())
            .with_syntax_registry(|reg| reg.register(def))
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(code.as_bytes())));
        let (ed, windows) = scroll_with_areas(ed, 40, 6);

        let mut expected_grid = Vec::new();
        let expected_cursor = render_windows_into(&ed, 40, 6, windows.clone(), &mut expected_grid);

        let mut scratch = RenderScratch::new();
        let mut actual_grid = Vec::new();
        let actual_cursor =
            render_windows_with_scratch(&ed, 40, 6, windows, &mut actual_grid, &mut scratch);

        assert_eq!(actual_cursor, expected_cursor);
        assert_eq!(actual_grid, expected_grid);

        // Oversized status buffer is trimmed down to LINE_SCAN_BYTES on trim_to_cap.
        scratch.status_buf.reserve(LINE_SCAN_BYTES * 2);
        assert!(scratch.status_buf.capacity() > LINE_SCAN_BYTES);
        scratch.trim_to_cap();
        assert!(scratch.status_buf.is_empty());
        assert!(scratch.status_buf.capacity() <= LINE_SCAN_BYTES);
    }
}
