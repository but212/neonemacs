//! Pure document-sized text transformation commands.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::{ControlFlow, Range};

use crate::width::{column, unit_width};
use crate::{
    Doc, DocBuilder, Edit, Editor, Unit, doc_range_bytes, line_end, line_start,
};
use neonemacs_syntax::SyntaxDef;

// Lua's %s in the bundled text commands: ASCII space and the five ASCII whitespace controls.
const fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t'..=b'\r')
}

fn skip_while(doc: &Doc, range: Range<usize>, predicate: fn(u8) -> bool) -> usize {
    let mut pos = range.start;
    let _ = doc
        .try_for_each_slice(range, |chunk| {
            let count = chunk.iter().copied().take_while(|&b| predicate(b)).count();
            pos += count;
            if count == chunk.len() {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        })
        .expect("line range is on unit boundaries");
    pos
}

fn paragraph(doc: &Doc, point: usize) -> Option<Range<usize>> {
    let mut start = line_start(doc, point);
    let mut end = line_end(doc, point);
    if skip_while(doc, start..end, space) == end {
        return None;
    }
    while start > 0 {
        let prev = line_start(doc, start - 1);
        if skip_while(doc, prev..start - 1, space) == start - 1 {
            break;
        }
        start = prev;
    }
    while end < doc.total_bytes() {
        let next = line_end(doc, end + 1);
        if skip_while(doc, end + 1..next, space) == next {
            break;
        }
        end = next;
    }
    Some(start..end)
}

fn push_range(mut builder: DocBuilder, doc: &Doc, range: Range<usize>) -> DocBuilder {
    let _ = doc
        .try_for_each_slice(range, |chunk| {
            builder = core::mem::take(&mut builder).push_bytes(chunk);
            ControlFlow::<()>::Continue(())
        })
        .expect("copied range is on unit boundaries");
    builder
}

// Bound amplification from repeating an indent or a comment prefix.
const MAX_TEXT_EDIT_GROWTH_BYTES: usize = 16 * 1024 * 1024;

fn fill_with_growth_limit(ed: Editor, growth_limit: usize) -> Editor {
    let doc = ed.buffer().text();
    let Some(range) = paragraph(doc, ed.window().point) else {
        return ed;
    };
    if ed.buffer().view_only() {
        return ed.set_message("Buffer is read-only");
    }
    let metrics = ed.config().metrics();
    let fill = usize::from(ed.config().fill_column());
    let indent_end = skip_while(doc, range.start..line_end(doc, range.start), |b| {
        matches!(b, b' ' | b'\t')
    });
    let indent = range.start..indent_end;
    let indent_width = column(doc, indent_end, metrics);
    let mut remaining = range.len().saturating_add(growth_limit) - indent.len();
    let mut builder = push_range(DocBuilder::new(), doc, indent.clone());
    let mut line_width = indent_width;
    let mut line_has_word = false;
    let mut word_start = None;
    let mut word_width = 0;
    let mut emit = |start, end, width| {
        let wrap = line_has_word && line_width.saturating_add(1).saturating_add(width) > fill;
        let separator = usize::from(line_has_word);
        let indent_bytes = if wrap { indent.len() } else { 0 };
        let Some(left) = remaining
            .checked_sub(separator)
            .and_then(|n| n.checked_sub(indent_bytes))
            .and_then(|n| n.checked_sub(end - start))
        else {
            return ControlFlow::Break(());
        };
        remaining = left;
        let mut out = core::mem::take(&mut builder);
        if wrap {
            out = out.push_bytes(b"\n");
            out = push_range(out, doc, indent.clone());
            line_width = indent_width;
        } else if line_has_word {
            out = out.push_bytes(b" ");
            line_width += 1;
        }
        builder = push_range(out, doc, start..end);
        line_width += width;
        line_has_word = true;
        ControlFlow::Continue(())
    };
    let flow = doc
        .try_for_each_unit(indent_end..range.end, |pos, unit, _| {
            if matches!(unit, Unit::Char(c) if c.is_ascii() && space(c as u8)) {
                if let Some(start) = word_start.take() {
                    emit(start, pos, word_width)?;
                    word_width = 0;
                }
            } else {
                word_start.get_or_insert(pos);
                word_width += unit_width(unit, word_width, metrics);
            }
            ControlFlow::<()>::Continue(())
        })
        .expect("paragraph range is on unit boundaries");
    if flow.is_break()
        || word_start.is_some_and(|start| emit(start, range.end, word_width).is_break())
    {
        return ed.set_message("Cannot fill paragraph: output growth limit exceeded");
    }
    let text = builder.finish();
    let (ed, applied) = ed.apply(Edit::replace(range.start, range.len(), text));
    if applied.is_some() {
        ed.move_point(range.start)
    } else {
        ed
    }
}

fn visit_comment_sites(
    doc: &Doc,
    range: Range<usize>,
    prefix: &str,
    include_blank: bool,
    mut visit: impl FnMut(usize, usize) -> ControlFlow<&'static str>,
) -> ControlFlow<&'static str> {
    let mut record_line = |at: Option<usize>, end: usize| {
        let Some(at) = at.or_else(|| include_blank.then_some(end)) else {
            return ControlFlow::Continue(());
        };
        let remove = if prefix.len() <= end - at
            && prefix
                .bytes()
                .enumerate()
                .all(|(i, b)| doc.byte_at(at + i) == Some(b))
        {
            let after = at + prefix.len();
            prefix.len() + usize::from(after < end && doc.byte_at(after) == Some(b' '))
        } else {
            0
        };
        visit(at, remove)
    };
    let mut pos = range.end;
    let mut end = range.end;
    let mut at = None;
    // The rightmost fragment of each slice continues the current line. Only a
    // newline completes it, including when an adjacent fragment is empty.
    doc.try_for_each_slice_rev(range, |chunk| {
        for (i, bytes) in chunk.rsplit(|&b| b == b'\n').enumerate() {
            if i != 0 {
                record_line(at.take(), end)?;
                pos -= 1;
                end = pos;
            }
            pos -= bytes.len();
            if let Some(i) = bytes.iter().position(|&b| !space(b)) {
                at = Some(pos + i);
            }
        }
        ControlFlow::Continue(())
    })
    .expect("comment range is on unit boundaries")?;
    record_line(at, end)
}

fn comment_with_growth_limit(ed: Editor, growth_limit: usize) -> Editor {
    let Some(prefix) = ed
        .syntax_registry()
        .find_by_filename(ed.buffer().name())
        .and_then(SyntaxDef::line_comment)
        .filter(|s| !s.is_empty())
    else {
        return ed.set_message("No comment syntax defined for buffer");
    };
    let doc = ed.buffer().text();
    let point = ed.window().point;
    let region = ed
        .buffer()
        .mark()
        .filter(|&mark| ed.buffer().mark_active() && mark != point);
    let (first, last) = region.map_or((point, point), |mark| {
        let hi = mark.max(point);
        // The line at the far endpoint is excluded if only its start is selected.
        (mark.min(point), hi - usize::from(line_start(doc, hi) == hi))
    });
    let range = line_start(doc, first)..line_end(doc, last);
    let include_blank = region.is_none();
    let max_lines = growth_limit / (prefix.len() + 1);
    let mut count = 0usize;
    let mut uncomment = true;
    let preflight = visit_comment_sites(doc, range.clone(), prefix, include_blank, |_, remove| {
        if ed.buffer().view_only() {
            return ControlFlow::Break("Buffer is read-only");
        }
        count += 1;
        uncomment &= remove != 0;
        if !uncomment && count > max_lines {
            return ControlFlow::Break("Cannot comment region: output growth limit exceeded");
        }
        ControlFlow::Continue(())
    });
    if let ControlFlow::Break(message) = preflight {
        return ed.set_message(message);
    }
    if count == 0 {
        return ed;
    }
    let insert = if uncomment {
        Doc::default()
    } else {
        Doc::from_bytes(format!("{prefix} ").as_bytes())
    };
    // Scan the original text backwards so earlier offsets stay valid. Publish only if
    // every edit succeeds, using the normal anchor and undo pipeline.
    let mut staged = Some(ed.clone());
    let applied = visit_comment_sites(doc, range, prefix, include_blank, |at, remove| {
        let delete_len = if uncomment { remove } else { 0 };
        let edit = Edit::replace(at, delete_len, insert.clone());
        let (next, applied) = staged.take().unwrap().apply(edit);
        if applied.is_none() {
            return ControlFlow::Break("Cannot edit comment region");
        }
        staged = Some(next);
        ControlFlow::Continue(())
    });
    match applied {
        ControlFlow::Continue(()) => staged.unwrap(),
        ControlFlow::Break(message) => ed.set_message(message),
    }
}

const fn is_word_unit(unit: Unit) -> bool {
    let Unit::Char(ch) = unit else { return false };
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric() || ch == '_';
    }
    !matches!(
        ch as u32,
        0x0080..=0x00BF | 0x00D7 | 0x00F7 | 0x2000..=0x206F | 0x2190..=0x27BF
            | 0x3000..=0x303F | 0xFF01..=0xFF0F | 0xFF1A..=0xFF20 | 0xFF3B..=0xFF40
            | 0xFF5B..=0xFF65
    )
}

/// Finds the next word, stopping at its far edge.
///
/// # Panics
///
/// Panics only if internal `Doc` unit-boundary invariants are violated.
#[must_use]
pub fn word_range(doc: &Doc, pos: usize, backward: bool) -> Option<(usize, usize)> {
    let pos = doc.floor_boundary(pos);
    let mut word = None;
    let visit = |at, unit, len| {
        if is_word_unit(unit) {
            let end = at + len;
            word = Some(match word {
                None => (at, end),
                Some((_, last)) if backward => (at, last),
                Some((first, _)) => (first, end),
            });
        } else if word.is_some() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    };
    let _ = if backward {
        doc.try_for_each_unit_rev(0..pos, visit)
    } else {
        doc.try_for_each_unit(pos..doc.total_bytes(), visit)
    }
    .expect("word scan range is on unit boundaries");
    word
}

#[derive(Clone, Copy)]
enum CaseMode {
    Up,
    Down,
    Cap,
}

/// Converts valid UTF-8 word bytes according to `mode`.
fn convert_utf8_case(mode: CaseMode, bytes: &[u8]) -> Vec<u8> {
    let valid = core::str::from_utf8(bytes).expect("word_range yields only Unit::Char");
    match mode {
        CaseMode::Up => valid.to_uppercase().into_bytes(),
        CaseMode::Down => valid.to_lowercase().into_bytes(),
        CaseMode::Cap => {
            let mut out = String::with_capacity(valid.len());
            let mut chars = valid.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
            }
            for ch in chars {
                out.extend(ch.to_lowercase());
            }
            out.into_bytes()
        }
    }
}

fn transform_word_case(ed: Editor, mode: CaseMode) -> Editor {
    let doc = ed.buffer().text();
    let Some((start, end)) = word_range(doc, ed.window().point, false) else {
        return ed;
    };
    let bytes = doc_range_bytes(doc, start..end);
    let converted = convert_utf8_case(mode, &bytes);
    if bytes == converted {
        return ed.move_point(end);
    }
    let (ed, applied) = ed.replace_range(start, end, &converted);
    if applied {
        ed.move_point(start + converted.len())
    } else {
        ed
    }
}

pub fn upcase_word(ed: Editor) -> Editor {
    transform_word_case(ed, CaseMode::Up)
}

pub fn downcase_word(ed: Editor) -> Editor {
    transform_word_case(ed, CaseMode::Down)
}

pub fn capitalize_word(ed: Editor) -> Editor {
    transform_word_case(ed, CaseMode::Cap)
}

pub fn fill_paragraph_cmd(ed: Editor) -> Editor {
    fill_with_growth_limit(ed, MAX_TEXT_EDIT_GROWTH_BYTES)
}

pub fn comment_dwim_cmd(ed: Editor) -> Editor {
    comment_with_growth_limit(ed, MAX_TEXT_EDIT_GROWTH_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::run_named;
    use crate::effect::Effect;
    use crate::{Config, MAX_SLICE_BYTES, Setting, Value};
    use alloc::borrow::ToOwned;
    use alloc::vec;

    #[test]
    fn text_builtins_edit_text_and_preserve_pending_effects() {
        let syntax = SyntaxDef::new(
            "demo",
            vec!["demo".to_owned()],
            vec![],
            Some("//".to_owned()),
            vec![],
            vec![],
            false,
        );
        let base = Editor::default()
            .with_syntax_registry(|reg| reg.register(syntax))
            .with_current_buffer(|b| b.set_name("sample.demo"));
        let pending = [
            Effect::ReloadInit,
            Effect::RunLua {
                name: "pending".into(),
            },
        ];
        for (name, input, expected) in [
            ("upcase-word", "ß", "SS"),
            ("downcase-word", "ΟΣ", "ος"),
            ("capitalize-word", "hELLO", "Hello"),
            ("fill-paragraph", "a  b\nc", "a b c"),
            ("comment-dwim", "a", "// a"),
        ] {
            let ed = base.clone().insert_at(0, input.as_bytes()).move_point(0);
            let (ed, effects) = run_named(ed, name, pending.to_vec());
            assert_eq!(
                ed.buffer().text(),
                &Doc::from_bytes(expected.as_bytes()),
                "{name}"
            );
            assert_eq!(effects, pending, "{name}");
        }
    }

    #[test]
    fn fill_batches_short_words_into_document_sized_slices() {
        let line = "a ".repeat(35);
        let input = line.repeat(1 << 14);
        let ed = Editor::default()
            .insert_at(0, input.as_bytes())
            .move_point(0);
        let ed = fill_with_growth_limit(ed, 0);
        let doc = ed.buffer().text();
        let expected = (line.trim_end().to_owned() + "\n").repeat(1 << 14);
        assert_eq!(*doc, Doc::from_bytes(expected.trim_end().as_bytes()));

        let mut slices = 0;
        let _ = doc.try_for_each_slice(0..doc.total_bytes(), |_| {
            slices += 1;
            ControlFlow::<()>::Continue(())
        });
        assert_eq!(slices, doc.total_bytes().div_ceil(MAX_SLICE_BYTES));
    }

    #[test]
    fn fill_batch_boundary_preserves_utf8_and_raw_bytes() {
        let mut input = vec![b'a'; MAX_SLICE_BYTES - 1];
        input.extend_from_slice("한".as_bytes());
        input.push(0xff);
        let ed = Editor::default().insert_at(0, &input).move_point(0);
        let ed = fill_with_growth_limit(ed, 0);
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(&input));
    }

    #[test]
    fn comment_sites_cross_slice_boundaries_in_reverse_order() {
        let indent = " ".repeat(2 * MAX_SLICE_BYTES);
        let doc = Doc::from_bytes(format!("first\n\n{indent}// last\n").as_bytes());
        let mut sites = Vec::new();
        let flow = visit_comment_sites(&doc, 0..doc.total_bytes(), "//", false, |at, remove| {
            sites.push((at, remove));
            ControlFlow::Continue(())
        });
        assert_eq!(flow, ControlFlow::Continue(()));
        assert_eq!(sites, [("first\n\n".len() + indent.len(), 3), (0, 0)]);
    }

    #[test]
    fn comment_checks_growth_before_publishing_and_always_allows_uncomment() {
        let syntax = SyntaxDef::new(
            "demo",
            vec!["demo".to_owned()],
            vec![],
            Some("//".to_owned()),
            vec![],
            vec![],
            false,
        );
        let ed = Editor::default()
            .with_syntax_registry(|reg| reg.register(syntax))
            .with_current_buffer(|b| b.set_name("sample.demo"))
            .insert_at(0, b"a\nb")
            .with_current_buffer(|b| b.set_mark(Some(0)))
            .move_point(3)
            .boundary();
        let rejected = comment_with_growth_limit(ed.clone(), 5);
        assert_eq!(rejected.buffer(), ed.buffer());
        assert_eq!(rejected.window(), ed.window());
        assert!(rejected.message().contains("output growth limit exceeded"));

        let accepted = comment_with_growth_limit(ed, 6);
        assert_eq!(accepted.buffer().text(), &Doc::from_bytes(b"// a\n// b"));
        let accepted = accepted.with_current_buffer(|b| b.set_mark(Some(0)));
        assert_eq!(
            comment_with_growth_limit(accepted, 0).buffer().text(),
            &Doc::from_bytes(b"a\nb")
        );
    }

    #[test]
    fn fill_checks_growth_before_publishing_any_edit() {
        let config = Config::default()
            .set(Setting::FillColumn, Value::Int(4))
            .unwrap();
        let ed = Editor::new(config).insert_at(0, b"    a b c").boundary();
        let rejected = fill_with_growth_limit(ed.clone(), 7);
        assert_eq!(rejected.buffer(), ed.buffer());
        assert_eq!(rejected.window(), ed.window());
        assert!(rejected.message().contains("output growth limit exceeded"));

        let accepted = fill_with_growth_limit(ed, 8);
        assert_eq!(
            accepted.buffer().text(),
            &Doc::from_bytes(b"    a\n    b\n    c")
        );
    }
}
