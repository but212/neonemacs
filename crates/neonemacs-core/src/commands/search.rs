//! Search and query-replace command entry points (§9).

use crate::editor::{Direction, Editor, Isearch, MatchKind, Mode, QueryReplace, SearchProgress};
use crate::search::{self, Pattern};
use alloc::borrow::ToOwned;
use alloc::string::String;

pub fn start_isearch(ed: Editor, direction: Direction, kind: MatchKind) -> Editor {
    let origin = ed.window().point;
    ed.set_mode(Mode::Isearch(Isearch {
        direction,
        kind,
        text: String::new(),
        origin,
        progress: SearchProgress::Anchor(origin),
    }))
    .set_message("I-search: ")
}

pub(crate) fn compile_pattern(kind: MatchKind, text: &str) -> Result<Pattern, String> {
    match kind {
        MatchKind::Regex => Pattern::regex(text),
        MatchKind::Literal => Ok(Pattern::literal(text)),
    }
}

/// Starts a query-replace session from point. Reports a bad regexp, empty pattern, or read-only
/// buffer in the echo area.
pub fn start_query_replace(
    ed: Editor,
    pattern: &str,
    replacement: &str,
    kind: MatchKind,
) -> Editor {
    // Reject read-only buffers before starting the session (I-05).
    if ed.buffer().view_only() {
        return ed.set_message("Buffer is read-only");
    }
    if pattern.is_empty() {
        return ed.set_message("empty pattern");
    }
    let pattern = match compile_pattern(kind, pattern) {
        Ok(p) => p,
        Err(e) => return ed.set_message(e),
    };
    let fold = ed.config().case_fold_search();
    let from = ed.window().point;
    let Some(current) = search::find_forward(ed.buffer().text(), &pattern, from, fold) else {
        return ed.set_message("No match");
    };
    let q = QueryReplace {
        pattern,
        replacement: replacement.to_owned(),
        kind,
        fold,
        current,
        count: 0,
    };
    ed.move_point(current.1)
        .set_mode(Mode::QueryReplace(q))
        .set_message("Query replacing from point (y, n, !, q)")
}
