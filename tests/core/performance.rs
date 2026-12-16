//! Performance regression tests for Core transitions (§2, §5, §14).

use std::time::{Duration, Instant};

use neonemacs::core::effect::Event;
use neonemacs::core::render::scroll_with_areas;
use neonemacs::core::{
    Backing, Config, Doc, Edit, Editor, Eol, EolStreamDecoder, Setting, Value, Window,
};
use neonemacs::shell::RecoveryPolicy;
use neonemacs::shell::lua::{self, new_state};
use neonemacs::shell::render::render_windows_into;

use crate::common::handle;

fn open_buffer(ed: Editor, name: &str, bytes: &[u8]) -> Editor {
    let (ed, id) = ed.add_buffer(name, Doc::from_bytes(bytes), Backing::None);
    ed.switch_to(id)
}

#[test]
fn editor_apply_must_not_deep_clone_entire_buffer() {
    let size = 32 * 1024 * 1024;
    let large_bytes = vec![b'a'; size];
    let ed = open_buffer(Editor::default(), "large", &large_bytes);

    let edit = Edit::insert(0, b"x".as_slice());

    // First edit initializes the gap
    let (ed, _) = ed.apply(edit);

    // Second edit must be O(1) in-place without deep-cloning the 32MB buffer.
    // If Editor::apply clones the entire Buffer on each keypress, this will take tens of ms.
    let edit2 = Edit::insert(1, b"y".as_slice());
    let start = Instant::now();
    let (ed, _) = ed.apply(edit2);
    let elapsed = start.elapsed();

    assert_eq!(ed.buffer().text().total_bytes(), size + 2);
    assert!(
        elapsed < Duration::from_millis(5),
        "Subsequent insert took {elapsed:?} (expected < 5ms). Full buffer clone detected in Editor::apply!"
    );
}

#[test]
fn large_file_nth_line_start_and_line_navigation_latency() {
    // 16MB buffer with 100,000 lines (each ~160 bytes)
    let line = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\n";
    let line_len = line.len();
    let num_lines = 100_000;
    let mut data = Vec::with_capacity(line_len * num_lines);
    for _ in 0..num_lines {
        data.extend_from_slice(line.as_bytes());
    }

    let mut text = Doc::from_bytes(&data);
    // Insert text in the middle to split the tree right at the 50,000th line
    let mid_pos = line_len * 50_000;
    (text, _) = text
        .replace(mid_pos, 0, b"# GAP INSERTION POINT #\n")
        .unwrap();

    // Navigating to late lines should not suffer from un-vectorized byte-by-byte looping.
    // In release mode or even debug mode with SIMD slice searching, scanning 50,000 lines is near-instant (< 30ms).
    // With byte-at-a-time loop calling byte_at() millions of times with bounds checking and branches, it degrades drastically.
    let start = Instant::now();
    let pos_80k = text.line_to_offset(79_999).unwrap();
    let elapsed_nth = start.elapsed();

    // Since we inserted 1 line at 50,000, line 80,000 is original line (80,000 - 2) + inserted line len
    let expected_pos_80k = (80_000 - 2) * line_len + b"# GAP INSERTION POINT #\n".len();
    assert_eq!(pos_80k, expected_pos_80k);

    let start = Instant::now();
    let line_idx = text.offset_to_line(pos_80k).unwrap();
    let lstart = text.line_to_offset(line_idx).unwrap();
    let lend = text.line_to_offset(line_idx + 1).unwrap() - 1;
    let elapsed_single = start.elapsed();

    assert_eq!(lstart, pos_80k);
    assert_eq!(lend, pos_80k + line_len - 1);

    // Strict performance assertion: line_to_offset for 80k lines must complete under 60ms (sub-millisecond in release mode)
    assert!(
        elapsed_nth < Duration::from_millis(60),
        "line_to_offset(79_999) took {elapsed_nth:?} (expected < 60ms). Byte-by-byte linear search overhead detected!"
    );
    assert!(
        elapsed_single < Duration::from_millis(1),
        "offset_to_line/line_to_offset took {elapsed_single:?} (expected < 1ms)"
    );
}

#[test]
fn lua_comment_dwim_100_lines_on_32mb_buffer_is_fast() {
    let lua = new_state().unwrap();
    let ed = lua::bootstrap(Editor::default(), &lua, &RecoveryPolicy::Disabled);

    // Create 32MB buffer with ~100 lines at start
    let mut data = Vec::with_capacity(32 * 1024 * 1024);
    for _ in 0..100 {
        data.extend_from_slice(b"let x = 42;\n");
    }
    // Pad to 32MB
    let pad = (32 * 1024 * 1024) - data.len();
    data.resize(data.len() + pad, b' ');

    let ed = open_buffer(ed, "test.rs", &data);

    // Mark region covering first 100 lines (from 0 to 1200)
    let ed = ed.with_current_buffer(|b| b.set_mark(Some(1200)));
    let ed = ed.with_window(|w| Window { point: 0, ..w });

    let start = Instant::now();
    let ed = handle(ed, Some(&lua), Event::Run("comment-dwim".to_owned()));
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(100),
        "comment-dwim on 100 lines of 32MB buffer took {elapsed:?} (expected < 100ms). Full Editor clone in mutate_editor detected!"
    );
    // Verify first line commented
    assert_eq!(
        ed.buffer().text().slice(0..15).unwrap(),
        Doc::from_bytes(b"// let x = 42;\n")
    );
}

#[test]
fn oversized_closed_undo_group_is_evicted_on_boundary() {
    let config = Config::default()
        .set(Setting::UndoLimit, Value::Int(4096))
        .unwrap();
    let large = vec![b'a'; 16 * 1024];
    let ed = open_buffer(Editor::new(config), "undo-limit", &large);

    let (ed, _) = ed.apply(Edit::delete(0, 8192));
    let ed = ed.end_command();

    let ed = handle(ed, None, Event::Run("undo".to_owned()));
    assert_eq!(ed.message(), "No further undo information");
    assert_eq!(ed.buffer().text().total_bytes(), 8192);
}

#[test]
fn ultra_long_single_line_scroll_and_frame_stay_bounded() {
    let size = 10 * 1024 * 1024;
    let line = vec![b'x'; size];
    let ed = open_buffer(Editor::default(), "long-line", &line);
    let mut grid = Vec::new();
    let mut assert_frame_within = |ed: Editor, point: usize, limit_ms: u64, label: &str| {
        let ed = ed.move_point(point);
        let start = Instant::now();
        let (ed, windows) = scroll_with_areas(ed, 120, 40);
        let cursor = render_windows_into(&ed, 120, 40, windows, &mut grid);
        let elapsed = start.elapsed();
        assert_eq!(grid.len(), 120 * 40);
        assert!(cursor.0 < 120 && cursor.1 < 40);
        assert!(
            elapsed < Duration::from_millis(limit_ms),
            "{label} took {elapsed:?} (expected < {limit_ms}ms)"
        );
        ed
    };

    // 1. Near line start: must not copy or highlight the 10MB tail.
    let ed = assert_frame_within(ed, 200, 60, "scroll + frame near start of 10MB single line");
    // 2. Scrolled 5MB horizontally into the 10MB single line: must skip off-screen glyph allocations.
    assert_frame_within(
        ed,
        size / 2,
        150,
        "scroll + frame at 5MB offset of 10MB single line",
    );
}

#[test]
fn large_eol_stream_decoder_is_simd_chunked() {
    let line = b"abcdefghijklmnopqrstuvwxyz0123456789\r\n";
    let mut raw = Vec::with_capacity(line.len() * 200_000);
    for _ in 0..200_000 {
        raw.extend_from_slice(line);
    }
    let start = Instant::now();
    let mut decoder = EolStreamDecoder::new();
    for chunk in raw.chunks(64 * 1024) {
        decoder = decoder.try_push_chunk(chunk).unwrap();
    }
    let (doc, eol) = decoder.try_finish().unwrap();
    let elapsed_decode = start.elapsed();
    assert_eq!(eol, Some(Eol::Crlf));
    assert_eq!(doc.total_bytes(), (line.len() - 1) * 200_000);
    // Timing budgets apply only to optimized builds; debug builds still check correctness.
    if !cfg!(debug_assertions) {
        assert!(
            elapsed_decode < Duration::from_millis(120),
            "EolStreamDecoder on 7.6MB CRLF took {elapsed_decode:?} (expected < 120ms)"
        );
    }
}
