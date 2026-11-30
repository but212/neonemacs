//! Document-sized operations for bundled Lua commands. Only the command call crosses into Lua.

use crate::core::width::unit_width;
use crate::core::{
    Doc, DocBuilder, Edit, Editor, MAX_SLICE_BYTES, SyntaxDef, Unit, line_end, line_start,
};
use std::ops::{ControlFlow, Range};

// Lua's %s in the bundled text commands: ASCII space and the five ASCII whitespace controls.
fn space(byte: u8) -> bool {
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

// Batch words and separators so DocBuilder doesn't allocate a leaf for every fragment.
struct FillOutput {
    builder: DocBuilder,
    pending: Vec<u8>,
}

impl FillOutput {
    fn push(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let take = bytes.len().min(MAX_SLICE_BYTES - self.pending.len());
            let (head, tail) = bytes.split_at(take);
            self.pending.extend_from_slice(head);
            if self.pending.len() == MAX_SLICE_BYTES {
                self.builder = std::mem::take(&mut self.builder).push_bytes(&self.pending);
                self.pending.clear();
            }
            bytes = tail;
        }
    }

    fn copy(&mut self, doc: &Doc, range: Range<usize>) {
        let _ = doc
            .try_for_each_slice(range, |chunk| {
                self.push(chunk);
                ControlFlow::<()>::Continue(())
            })
            .expect("copied range is on unit boundaries");
    }

    fn finish(self) -> Doc {
        self.builder.push_bytes(&self.pending).finish()
    }
}

// Bound amplification from repeating an indent or a comment prefix.
const MAX_TEXT_EDIT_GROWTH_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn fill_paragraph(ed: Editor) -> Editor {
    fill_with_growth_limit(ed, MAX_TEXT_EDIT_GROWTH_BYTES)
}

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
    let indent_width = crate::core::width::column(doc, indent_end, metrics);
    let mut remaining = range.len().saturating_add(growth_limit) - indent.len();
    let mut output = FillOutput {
        builder: DocBuilder::new(),
        pending: Vec::with_capacity(MAX_SLICE_BYTES),
    };
    output.copy(doc, indent.clone());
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
        if wrap {
            output.push(b"\n");
            output.copy(doc, indent.clone());
            line_width = indent_width;
        } else if line_has_word {
            output.push(b" ");
            line_width += 1;
        }
        output.copy(doc, start..end);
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
    let text = output.finish();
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

pub(super) fn comment_dwim(ed: Editor) -> Editor {
    comment_with_growth_limit(ed, MAX_TEXT_EDIT_GROWTH_BYTES)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Config, Setting, Value};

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
        let indent = " ".repeat(2 * crate::core::MAX_SLICE_BYTES);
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
