//! Literal and mini-regex search over a `Doc` (§9). A match never crosses a
//! newline (A11). Literal search is a pattern made only of literal atoms.

use alloc::borrow::ToOwned;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::{ControlFlow, Range};
use weave_tree::DocError;

use crate::{CHUNK_CAP, Doc, unit_char};

// Edited documents can have slices as small as a byte. Bound the overlap copied at
// each seam by the edit chunk size, not by the maximum size of a loaded slice.
const MAX_LITERAL_OVERLAP_NEEDLE: usize = CHUNK_CAP;

fn scan_doc<T>(
    text: &Doc,
    range: Range<usize>,
    reverse: bool,
    scan: impl FnMut(&[u8]) -> ControlFlow<T>,
) -> Result<Option<T>, DocError> {
    let flow = if reverse {
        text.try_for_each_slice_rev(range, scan)
    } else {
        text.try_for_each_slice(range, scan)
    }?;
    Ok(flow.break_value())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Class {
    Lit(char),
    Any,
    Set { negate: bool, items: Vec<SetItem> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SetItem {
    Char(char),
    Range(char, char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Atom { class: Class, star: bool },
    Bol,
    Eol,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    nodes: Vec<Node>,
    repetition: Repetition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Repetition {
    None,
    Single(usize),
    Multiple,
}

impl Repetition {
    fn of(nodes: &[Node]) -> Self {
        let mut stars = nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| matches!(n, Node::Atom { star: true, .. }).then_some(i));
        match (stars.next(), stars.next()) {
            (None, _) => Self::None,
            (Some(i), None) => Self::Single(i),
            (Some(_), Some(_)) => Self::Multiple,
        }
    }
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn upper(c: char) -> char {
    c.to_uppercase().next().unwrap_or(c)
}

impl SetItem {
    fn contains(&self, c: char) -> bool {
        match *self {
            Self::Char(p) => p == c,
            Self::Range(a, b) => (a..=b).contains(&c),
        }
    }
}

impl Class {
    fn matches(&self, c: char, fold: bool) -> bool {
        #[cfg(test)]
        tests::CLASS_CHECKS.with(|checks| checks.set(checks.get() + 1));
        if c == '\n' {
            return false;
        }
        match self {
            Self::Lit(p) => *p == c || (fold && lower(*p) == lower(c)),
            Self::Any => true,
            Self::Set { negate, items } => {
                let hit = |x| items.iter().any(|it| it.contains(x));
                let found = hit(c) || (fold && (hit(lower(c)) || hit(upper(c))));
                found != *negate
            }
        }
    }
}

impl Pattern {
    /// Every character is literal.
    #[must_use]
    pub fn literal(s: &str) -> Self {
        Self {
            nodes: s
                .chars()
                .map(|c| Node::Atom {
                    class: Class::Lit(c),
                    star: false,
                })
                .collect(),
            repetition: Repetition::None,
        }
    }

    /// Mini regex: `.`, `[...]`, `[^...]`, `*` after an atom, `^`, `$`.
    ///
    /// # Errors
    /// Returns an error message if `s` contains an unclosed character class or invalid syntax.
    pub fn regex(s: &str) -> Result<Self, String> {
        let mut nodes: Vec<Node> = Vec::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '.' => nodes.push(Node::Atom {
                    class: Class::Any,
                    star: false,
                }),
                '^' => nodes.push(Node::Bol),
                '$' => nodes.push(Node::Eol),
                '*' => match nodes.last_mut() {
                    Some(Node::Atom { star, .. }) if !*star => *star = true,
                    _ => return Err("* needs a character before it".to_owned()),
                },
                '[' => {
                    let (class, rest) = parse_set(chars)?;
                    chars = rest;
                    nodes.push(Node::Atom { class, star: false });
                }
                _ => nodes.push(Node::Atom {
                    class: Class::Lit(c),
                    star: false,
                }),
            }
        }
        // X*X* accepts the same spans as X*, and .*X* accepts the same spans as .*
        // because every class excludes newlines. dedup_by passes the later node first.
        nodes.dedup_by(|later, earlier| {
            matches!(later, Node::Atom { star: true, .. })
                && (later == earlier
                    || matches!(
                        earlier,
                        Node::Atom {
                            class: Class::Any,
                            star: true
                        }
                    ))
        });
        let repetition = Repetition::of(&nodes);
        Ok(Self { nodes, repetition })
    }

    /// End of the match that starts at the unit boundary `pos`, if any.
    #[must_use]
    pub fn match_at(&self, text: &Doc, pos: usize, fold: bool) -> Option<usize> {
        if !text.is_boundary(pos) {
            return None;
        }
        self.matcher(text, fold)(0, pos)
    }

    // `skip` is one only when the caller has already consumed the first, unstarred atom.
    fn matcher(&self, text: &Doc, fold: bool) -> impl FnMut(usize, usize) -> Option<usize> {
        let mut repeating = repeating_matcher(text, fold);
        move |skip, pos| {
            let nodes = &self.nodes[skip..];
            match self.repetition {
                Repetition::None => run_greedy(nodes, text, pos, fold),
                Repetition::Single(i) => run_single_star(nodes, i - skip, text, pos, fold),
                Repetition::Multiple => run_greedy(nodes, text, pos, fold)
                    .filter(|&end| match_cannot_extend(nodes, text, end, fold))
                    .or_else(|| repeating(nodes, pos)),
            }
        }
    }
}

fn parse_set(
    mut chars: core::iter::Peekable<core::str::Chars>,
) -> Result<(Class, core::iter::Peekable<core::str::Chars>), String> {
    let negate = chars.peek() == Some(&'^');
    if negate {
        chars.next();
    }
    let mut items = Vec::new();
    loop {
        let c = chars.next().ok_or("unclosed [")?;
        if c == ']' && !items.is_empty() {
            break;
        }
        if chars.peek() == Some(&'-')
            && let Some(end) = chars.clone().nth(1).filter(|&e| e != ']')
        {
            chars.next();
            chars.next();
            items.push(SetItem::Range(c, end));
            continue;
        }
        items.push(SetItem::Char(c));
    }
    // For ASCII lowercase, the set's uppercase check cannot hit and its lowercase
    // check is identical to the literal's. Keep other classes' folding rules intact.
    let class = match (negate, items.as_slice()) {
        (false, [SetItem::Char(c)]) if c.is_ascii_lowercase() => Class::Lit(*c),
        _ => Class::Set { negate, items },
    };
    Ok((class, chars))
}

fn at_bol(text: &Doc, pos: usize) -> bool {
    pos == 0 || text.byte_at(pos - 1) == Some(b'\n')
}

fn at_eol(text: &Doc, pos: usize) -> bool {
    pos == text.total_bytes() || text.byte_at(pos) == Some(b'\n')
}

/// Any longer match must consume the unit at `end`, regardless of how its stars backtrack.
fn match_cannot_extend(nodes: &[Node], text: &Doc, end: usize, fold: bool) -> bool {
    at_eol(text, end)
        || text.decode_at(end).is_some_and(|(unit, _)| {
            let c = unit_char(unit);
            !nodes
                .iter()
                .any(|node| matches!(node, Node::Atom { class, .. } if class.matches(c, fold)))
        })
}

/// Tries each star at its maximum extent without backtracking. Exact for patterns without stars.
fn run_greedy(nodes: &[Node], text: &Doc, mut pos: usize, fold: bool) -> Option<usize> {
    for node in nodes {
        match node {
            Node::Bol if !at_bol(text, pos) => return None,
            Node::Eol if !at_eol(text, pos) => return None,
            Node::Bol | Node::Eol => {}
            Node::Atom { class, star: true } => pos = star_end(class, text, pos, fold),
            Node::Atom { class, star: false } => {
                let (unit, len) = text.decode_at(pos)?;
                if !class.matches(unit_char(unit), fold) {
                    return None;
                }
                pos += len;
            }
        }
    }
    Some(pos)
}

fn star_end(class: &Class, text: &Doc, start: usize, fold: bool) -> usize {
    let mut end = start;
    let _ = text
        .try_for_each_unit(start..text.total_bytes(), |at, unit, len| {
            if !class.matches(unit_char(unit), fold) {
                return ControlFlow::Break(());
            }
            end = at + len;
            ControlFlow::Continue(())
        })
        .expect("star starts at a unit boundary");
    end
}

/// With only one star, try the fixed suffix from the greedy end backwards instead of
/// keeping all partial suffix matches alive throughout a long run.
fn run_single_star(
    nodes: &[Node],
    star: usize,
    text: &Doc,
    pos: usize,
    fold: bool,
) -> Option<usize> {
    let start = run_greedy(&nodes[..star], text, pos, fold)?;
    let Node::Atom { class, .. } = &nodes[star] else {
        unreachable!("compiled star index points to an atom");
    };
    let end = star_end(class, text, start, fold);
    run_star_suffix(&nodes[star + 1..], text, start, end, fold)
}

fn run_star_suffix(
    suffix: &[Node],
    text: &Doc,
    start: usize,
    mut end: usize,
    fold: bool,
) -> Option<usize> {
    loop {
        if let Some(hit) = run_greedy(suffix, text, end, fold) {
            return Some(hit);
        }
        if end == start {
            return None;
        }
        end = text.prev_boundary(end);
    }
}

/// Sparse Thompson NFA matcher. Work buffers are allocated on first use and reused across
/// candidates. Returns the end of the longest match starting at each candidate.
fn repeating_matcher(text: &Doc, fold: bool) -> impl FnMut(&[Node], usize) -> Option<usize> {
    let total = text.total_bytes();
    let mut frontier = Vec::new();
    let mut next = Vec::new();
    let mut seen = Vec::new();
    move |nodes: &[Node], pos| {
        let (frontier, next, seen) = (&mut frontier, &mut next, &mut seen);
        if seen.len() <= nodes.len() {
            seen.resize(nodes.len() + 1, false);
        }
        // Epsilon closure already resets every seen bit it sets; only the frontier can remain.
        frontier.clear();
        let push_state = |states: &mut Vec<usize>, seen: &mut [bool], i: usize| {
            if !seen[i] {
                seen[i] = true;
                states.push(i);
            }
        };
        // Walk only reachable states, then keep just those that can consume a unit.
        let close_frontier = |at, states: &mut Vec<usize>, seen: &mut [bool]| {
            let mut i = 0;
            while i < states.len() {
                let state = states[i];
                let advances = match nodes.get(state) {
                    Some(Node::Bol) => at_bol(text, at),
                    Some(Node::Eol) => at_eol(text, at),
                    Some(Node::Atom { star, .. }) => *star,
                    None => false,
                };
                if advances {
                    push_state(states, seen, state + 1);
                }
                i += 1;
            }
            let accepted = seen[nodes.len()];
            states.retain(|&i| {
                seen[i] = false;
                matches!(nodes.get(i), Some(Node::Atom { .. }))
            });
            accepted
        };

        push_state(frontier, seen, 0);
        let mut last_accept = close_frontier(pos, frontier, seen).then_some(pos);
        if frontier.is_empty() || pos >= total {
            return last_accept;
        }

        let _ = text
            .try_for_each_unit(pos..total, |unit_pos, unit, len| {
                let c = unit_char(unit);
                if c == '\n' {
                    return ControlFlow::Break(());
                }
                for i in frontier.drain(..) {
                    if let Node::Atom { class, star } = &nodes[i]
                        && class.matches(c, fold)
                    {
                        push_state(next, seen, if *star { i } else { i + 1 });
                    }
                }
                let at = unit_pos + len;
                if close_frontier(at, next, seen) {
                    last_accept = Some(at);
                }
                core::mem::swap(frontier, next);
                if frontier.is_empty() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .expect("regex starts at a unit boundary");

        last_accept
    }
}

/// Returns exact UTF-8 needle bytes when `pat` is a non-empty literal pattern that can be
/// matched directly over `Doc` bytes (Latin-1 non-ASCII atoms use the unit matcher).
/// Returns `Some(Vec::new())` if the pattern contains `\n` (which can never match).
fn exact_byte_needle(pat: &Pattern) -> Option<Vec<u8>> {
    if pat.nodes.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(pat.nodes.len());
    for node in &pat.nodes {
        let Node::Atom {
            class: Class::Lit(c),
            star: false,
        } = *node
        else {
            return None;
        };
        if c == '\n' {
            return Some(Vec::new());
        }
        if !c.is_ascii() && c <= '\u{FF}' {
            return None;
        }
        let mut buf = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
    Some(out)
}

/// Knuth–Morris–Pratt for long needles: retain the matched prefix length across slices,
/// rather than copying and rescanning a needle-sized overlap at each seam.
fn find_long_literal(
    text: &Doc,
    needle: &[u8],
    range: Range<usize>,
    from: usize,
    reverse: bool,
) -> Option<(usize, usize)> {
    let len = needle.len();
    let byte = |i| needle[if reverse { len - 1 - i } else { i }];
    let mut prefix = vec![0; len];
    let mut matched = 0;
    for i in 1..len {
        while matched > 0 && byte(i) != byte(matched) {
            matched = prefix[matched - 1];
        }
        matched += usize::from(byte(i) == byte(matched));
        prefix[i] = matched;
    }

    let mut matched = 0;
    let mut cursor = if reverse { range.end } else { range.start };
    let scan = |chunk: &[u8]| {
        let start = if reverse {
            cursor - chunk.len()
        } else {
            cursor
        };
        cursor = if reverse { start } else { start + chunk.len() };
        let skip = if matched != 0 {
            0
        } else if reverse {
            memchr::memrchr(byte(0), chunk).map_or(chunk.len(), |i| chunk.len() - 1 - i)
        } else {
            memchr::memchr(byte(0), chunk).unwrap_or(chunk.len())
        };
        for i in skip..chunk.len() {
            let offset = if reverse { chunk.len() - 1 - i } else { i };
            let b = chunk[offset];
            while matched > 0 && b != byte(matched) {
                matched = prefix[matched - 1];
            }
            matched += usize::from(b == byte(matched));
            if matched == len {
                let pos = start + offset;
                let pos = if reverse { pos } else { pos + 1 - len };
                if (reverse && pos < from) || (!reverse && pos >= from) {
                    return ControlFlow::Break((pos, pos + len));
                }
                matched = prefix[len - 1];
            }
        }
        ControlFlow::Continue(())
    };
    scan_doc(text, range, reverse, scan).ok().flatten()
}

fn find_literal_forward(text: &Doc, needle: &[u8], from: usize) -> Option<(usize, usize)> {
    let total = text.total_bytes();
    if needle.is_empty() || from >= total {
        return None;
    }
    let start = text.ceil_boundary(from);
    if needle.len() > total - start {
        return None;
    }
    if needle.len() > MAX_LITERAL_OVERLAP_NEEDLE {
        return find_long_literal(text, needle, start..total, from, false);
    }
    let finder = memchr::memmem::Finder::new(needle);
    let tail_cap = needle.len() - 1;
    let mut chunk_start = start;
    let mut overlap: Vec<u8> = Vec::with_capacity(tail_cap * 2);

    let flow = text
        .try_for_each_slice(start..total, |chunk| {
            if tail_cap > 0 && !overlap.is_empty() {
                let keep = overlap.len();
                let take = chunk.len().min(tail_cap);
                overlap.extend_from_slice(&chunk[..take]);
                if let Some(off) = finder.find(&overlap) {
                    let pos = chunk_start - keep + off;
                    return ControlFlow::Break((pos, pos + needle.len()));
                }
                overlap.truncate(keep);
            }

            if let Some(off) = finder.find(chunk) {
                let pos = chunk_start + off;
                return ControlFlow::Break((pos, pos + needle.len()));
            }

            if tail_cap > 0 {
                if chunk.len() >= tail_cap {
                    overlap.clear();
                    overlap.extend_from_slice(&chunk[chunk.len() - tail_cap..]);
                } else {
                    let combined = overlap.len() + chunk.len();
                    if combined > tail_cap {
                        overlap.drain(..combined - tail_cap);
                    }
                    overlap.extend_from_slice(chunk);
                }
            }
            chunk_start += chunk.len();
            ControlFlow::Continue(())
        })
        .ok()?;

    flow.break_value()
}

fn find_literal_backward(text: &Doc, needle: &[u8], from: usize) -> Option<(usize, usize)> {
    let total = text.total_bytes();
    let from = from.min(total);
    if needle.is_empty() || needle.len() > total || from == 0 {
        return None;
    }
    let tail_cap = needle.len() - 1;
    let scan_end = text.ceil_boundary(from.saturating_add(tail_cap).min(total));
    if needle.len() > MAX_LITERAL_OVERLAP_NEEDLE {
        return find_long_literal(text, needle, 0..scan_end, from, true);
    }
    let finder = memchr::memmem::FinderRev::new(needle);
    let mut chunk_end = scan_end;
    let mut right_overlap = Vec::with_capacity(tail_cap);
    let mut window = Vec::with_capacity(tail_cap * 2);

    let flow = text
        .try_for_each_slice_rev(0..scan_end, |chunk| {
            let chunk_start = chunk_end - chunk.len();

            if tail_cap > 0 && !right_overlap.is_empty() && chunk_start < from {
                let take_left = chunk.len().min(tail_cap);
                let win_start = chunk_end - take_left;
                window.clear();
                window.extend_from_slice(&chunk[chunk.len() - take_left..]);
                window.extend_from_slice(&right_overlap);
                if win_start < from {
                    let limit = ((from - win_start - 1) + needle.len()).min(window.len());
                    if let Some(off) = finder.rfind(&window[..limit]) {
                        let pos = win_start + off;
                        if pos < from {
                            return ControlFlow::Break((pos, pos + needle.len()));
                        }
                    }
                }
            }

            if chunk_start < from {
                let limit = ((from - chunk_start - 1) + needle.len()).min(chunk.len());
                if let Some(off) = finder.rfind(&chunk[..limit]) {
                    let pos = chunk_start + off;
                    if pos < from {
                        return ControlFlow::Break((pos, pos + needle.len()));
                    }
                }
            }

            if tail_cap > 0 {
                if chunk.len() >= tail_cap {
                    right_overlap.clear();
                    right_overlap.extend_from_slice(&chunk[..tail_cap]);
                } else {
                    let take = right_overlap.len().min(tail_cap - chunk.len());
                    right_overlap.resize(chunk.len() + take, 0);
                    right_overlap.copy_within(..take, chunk.len());
                    right_overlap[..chunk.len()].copy_from_slice(chunk);
                }
            }
            chunk_end = chunk_start;
            ControlFlow::Continue(())
        })
        .ok()?;

    flow.break_value()
}

fn find_bol_forward(text: &Doc, pat: &Pattern, from: usize, fold: bool) -> Option<(usize, usize)> {
    let mut matches = pat.matcher(text, fold);
    if from == 0
        && let Some(end) = matches(0, 0)
    {
        return Some((0, end));
    }
    let total = text.total_bytes();
    let nl_from = text.floor_boundary(from.saturating_sub(1));
    let mut chunk_start = nl_from;
    let flow = text
        .try_for_each_slice(nl_from..total, |chunk| {
            for off in memchr::memchr_iter(b'\n', chunk) {
                let cand = chunk_start + off + 1;
                if cand >= from
                    && let Some(end) = matches(0, cand)
                {
                    return ControlFlow::Break((cand, end));
                }
            }
            chunk_start += chunk.len();
            ControlFlow::Continue(())
        })
        .ok()?;
    flow.break_value()
}

fn find_bol_backward(text: &Doc, pat: &Pattern, from: usize, fold: bool) -> Option<(usize, usize)> {
    if from == 0 {
        return None;
    }
    let mut matches = pat.matcher(text, fold);
    // A newline at `from - 1` would start a match at `from`, so exclude it.
    let scan_end = text.floor_boundary(from - 1);
    let mut chunk_start = scan_end;
    let flow = text
        .try_for_each_slice_rev(0..scan_end, |chunk| {
            chunk_start -= chunk.len();
            for off in memchr::memrchr_iter(b'\n', chunk) {
                let cand = chunk_start + off + 1;
                if let Some(end) = matches(0, cand) {
                    return ControlFlow::Break((cand, end));
                }
            }
            ControlFlow::Continue(())
        })
        .expect("scan_end is a unit boundary");
    match flow {
        ControlFlow::Break(hit) => Some(hit),
        ControlFlow::Continue(()) => matches(0, 0).map(|end| (0, end)),
    }
}

/// First match starting at or after `from`. Returns `(start, end)`.
#[must_use]
pub fn find_forward(text: &Doc, pat: &Pattern, from: usize, fold: bool) -> Option<(usize, usize)> {
    if from > text.total_bytes() {
        return None;
    }
    if !fold && let Some(needle) = exact_byte_needle(pat) {
        return find_literal_forward(text, &needle, from);
    }
    if matches!(pat.nodes.first(), Some(Node::Bol)) {
        return find_bol_forward(text, pat, from, fold);
    }
    let total = text.total_bytes();
    find_by_unit(text, pat, text.ceil_boundary(from)..total, fold, false)
        .or_else(|| pat.match_at(text, total, fold).map(|end| (total, end)))
}

/// Last match starting before `from`. Returns `(start, end)`.
#[must_use]
pub fn find_backward(text: &Doc, pat: &Pattern, from: usize, fold: bool) -> Option<(usize, usize)> {
    let from = from.min(text.total_bytes());
    if !fold && let Some(needle) = exact_byte_needle(pat) {
        return find_literal_backward(text, &needle, from);
    }
    if matches!(pat.nodes.first(), Some(Node::Bol)) {
        return find_bol_backward(text, pat, from, fold);
    }
    // If `from` is inside a unit, that unit's start is still a valid candidate.
    find_by_unit(text, pat, 0..text.ceil_boundary(from), fold, true)
}

fn find_by_unit(
    text: &Doc,
    pat: &Pattern,
    range: Range<usize>,
    fold: bool,
    reverse: bool,
) -> Option<(usize, usize)> {
    let first = pat.nodes.split_first();
    let leading_star = match (pat.repetition, first) {
        (Repetition::Single(0), Some((Node::Atom { class, .. }, suffix))) => Some((class, suffix)),
        _ => None,
    };
    let mut failed_through = None;
    let mut matches = pat.matcher(text, fold);
    let step = |pos, unit, len| {
        let end = if let Some((class, suffix)) = leading_star {
            match failed_through {
                // Consuming even one unit reaches the adjacent candidate, which failed.
                Some(_) if reverse => run_greedy(suffix, text, pos, fold),
                // These starts can only reach suffix positions already ruled out.
                Some(end) if pos <= end => None,
                _ => {
                    let end = star_end(class, text, pos, fold);
                    let hit = run_star_suffix(suffix, text, pos, end, fold);
                    if hit.is_none() {
                        failed_through = Some(end);
                    }
                    hit
                }
            }
        } else {
            match first {
                Some((Node::Atom { class, star: false }, _)) => class
                    .matches(unit_char(unit), fold)
                    .then(|| matches(1, pos + len))
                    .flatten(),
                _ => matches(0, pos),
            }
        };
        end.map_or(ControlFlow::Continue(()), |end| {
            ControlFlow::Break((pos, end))
        })
    };
    let flow = if reverse {
        text.try_for_each_unit_rev(range, step)
    } else {
        text.try_for_each_unit(range, step)
    }
    .expect("search range is aligned");
    match flow {
        ControlFlow::Break(hit) => Some(hit),
        ControlFlow::Continue(()) => None,
    }
}

/// Replacement text for a regex match: `&` is the matched text, `\&` is a literal `&`.
#[must_use]
pub fn expand_replacement(replacement: &str, matched: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'&') => {
                chars.next();
                out.push(b'&');
            }
            '&' => out.extend_from_slice(matched),
            _ => out.extend_from_slice(c.encode_utf8(&mut [0u8; 4]).as_bytes()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::format;
    use core::cell::Cell;

    use super::*;
    use crate::{DocBuilder, MAX_SLICE_BYTES};

    std::thread_local! {
        pub(super) static CLASS_CHECKS: Cell<usize> = const { Cell::new(0) };
    }

    fn text(s: &str) -> Doc {
        Doc::from_bytes(s.as_bytes())
    }

    fn slice_lengths(doc: &Doc, range: Range<usize>) -> Vec<usize> {
        let mut lengths = Vec::new();
        let _ = doc
            .try_for_each_slice(range, |s| {
                lengths.push(s.len());
                ControlFlow::<()>::Continue(())
            })
            .unwrap();
        lengths
    }

    fn text_with_seam(bytes: &[u8], seam: usize) -> Doc {
        // Pad to place the seam at a physical slice boundary, then trim the padding.
        let padding = MAX_SLICE_BYTES - seam;
        let mut padded = alloc::vec![b' '; padding];
        padded.extend_from_slice(bytes);
        let doc = Doc::from_bytes(&padded)
            .slice(padding..padded.len())
            .unwrap();
        assert_eq!(
            slice_lengths(&doc, 0..bytes.len()),
            [seam, bytes.len() - seam]
        );
        doc
    }

    #[test]
    fn literal_fold() {
        let t = text("Hello hello");
        let pat = Pattern::literal("hello");
        assert_eq!(find_forward(&t, &pat, 0, true), Some((0, 5)));
        assert_eq!(find_forward(&t, &pat, 1, true), Some((6, 11)));
        assert_eq!(find_forward(&t, &pat, 0, false), Some((6, 11)));
        assert_eq!(find_backward(&t, &pat, 11, false), Some((6, 11)));
        assert_eq!(find_backward(&t, &pat, 6, true), Some((0, 5)));
        assert_eq!(find_forward(&t, &Pattern::literal("zzz"), 0, true), None);
    }

    #[test]
    fn streamed_unit_candidates_match_reference_across_slices() {
        let doc = text_with_seam(b"B\n\xC9\xC3\x89Ba\n", 5);
        let across = Pattern::regex("éB").unwrap();
        assert_eq!(find_forward(&doc, &across, 0, true), Some((3, 6)));
        let total = doc.total_bytes();
        for query in ["", "éé", "éB", "[^a]a", "b*", "^b", "$", ".$"] {
            let pat = Pattern::regex(query).unwrap();
            for from in 0..=total {
                let hit = |pos| pat.match_at(&doc, pos, true).map(|end| (pos, end));
                assert_eq!(
                    find_forward(&doc, &pat, from, true),
                    (from..=total).find_map(hit),
                    "{query:?} from {from}"
                );
                assert_eq!(
                    find_backward(&doc, &pat, from, true),
                    (0..from).rev().find_map(hit),
                    "{query:?} from {from}"
                );
            }
        }
    }

    #[test]
    fn failed_leading_star_search_bounds_class_checks_for_a_star_b() {
        let pat = Pattern::regex("a*b").unwrap();
        for len in [128, 256] {
            let doc = Doc::from_bytes(&vec![b'a'; len]);
            for (find, from) in [
                (find_forward as fn(_, _, _, _) -> _, 0),
                (find_backward, len),
            ] {
                CLASS_CHECKS.set(0);
                assert_eq!(find(&doc, &pat, from, false), None);
                let checks = CLASS_CHECKS.get();
                assert!(
                    checks <= 2 * len,
                    "{checks} checks for {len} units from {from}"
                );
            }
        }
    }

    #[test]
    fn leading_star_search_agrees_with_independent_candidates() {
        let doc = text_with_seam(b"AA\n\xE9\xC3\xA9Baa\n", 6);
        let total = doc.total_bytes();
        for query in [
            "a*b", "a*", ".*b", "é*b", "[^b]*b", "a*$", "a*^", "a*b$", "a*a",
        ] {
            let pat = Pattern::regex(query).unwrap();
            for fold in [false, true] {
                for from in 0..=total + 1 {
                    let hit = |pos| pat.match_at(&doc, pos, fold).map(|end| (pos, end));
                    assert_eq!(
                        find_forward(&doc, &pat, from, fold),
                        (from..=total).find_map(hit),
                        "forward: {query:?} fold={fold} from={from}"
                    );
                    assert_eq!(
                        find_backward(&doc, &pat, from, fold),
                        (0..from.min(total)).rev().find_map(hit),
                        "backward: {query:?} fold={fold} from={from}"
                    );
                }
            }
        }
    }

    #[test]
    fn regex_dot_class_star_anchors() {
        let t = text("abc\nxyz");
        let m = |re: &str| {
            let pat = Pattern::regex(re).unwrap();
            find_forward(&t, &pat, 0, false)
        };
        assert_eq!(m("a.c"), Some((0, 3)));
        assert_eq!(m("[a-c]*"), Some((0, 3)));
        assert_eq!(m("[^a]"), Some((1, 2)));
        assert_eq!(m("^x"), Some((4, 5)));
        assert_eq!(m("c$"), Some((2, 3)));
        // `.` never crosses the newline.
        assert_eq!(m("c.x"), None);
        assert_eq!(m("ab*c"), Some((0, 3)));
    }

    #[test]
    fn regex_star_backtracks_greedily_across_slices_on_unit_boundaries() {
        let prefix = "a".repeat(MAX_SLICE_BYTES - 2);
        let line = format!("{prefix}éXéXéé\nX");
        let doc = text(&line);
        let pat = Pattern::regex("^.*X").unwrap();
        assert_eq!(pat.match_at(&doc, 0, false), Some(prefix.len() + 6));
        let pat = Pattern::regex("^.*aé").unwrap();
        assert_eq!(pat.match_at(&doc, 0, false), Some(prefix.len() + 2));
        let pat = Pattern::regex("^.*XX").unwrap();
        assert_eq!(pat.match_at(&doc, 0, false), None);
    }

    #[test]
    fn backward_bol_search_across_dense_newlines() {
        let padding = "\n".repeat(2 * MAX_SLICE_BYTES);
        let doc = text(&format!("é{padding}é{padding}"));
        let second = 2 + padding.len();
        let pat = Pattern::regex("^é").unwrap();
        assert_eq!(
            find_backward(&doc, &pat, doc.total_bytes(), false),
            Some((second, second + 2))
        );
        assert_eq!(
            find_backward(&doc, &pat, second + 1, false),
            Some((second, second + 2))
        );
        assert_eq!(find_backward(&doc, &pat, second, false), Some((0, 2)));
        assert_eq!(find_backward(&doc, &pat, 0, false), None);
        let absent = Pattern::regex("^x").unwrap();
        assert_eq!(find_backward(&doc, &absent, doc.total_bytes(), false), None);
    }

    #[test]
    fn empty_matches_require_a_unit_boundary() {
        let doc = text("é");
        let pat = Pattern::regex("x*").unwrap();
        assert_eq!(pat.match_at(&doc, 1, false), None);
        assert_eq!(find_forward(&doc, &pat, 1, false), Some((2, 2)));
    }

    #[test]
    fn regex_fold_applies_to_classes() {
        let t = text("ABC");
        let pat = Pattern::regex("[a-b]*").unwrap();
        assert_eq!(find_forward(&t, &pat, 0, true), Some((0, 2)));
        assert_eq!(find_forward(&t, &pat, 0, false), Some((0, 0)));
    }

    #[test]
    fn regex_errors() {
        assert!(Pattern::regex("[ab").is_err());
        assert!(Pattern::regex("*a").is_err());
    }

    #[test]
    fn replacement_expands_ampersand() {
        assert_eq!(expand_replacement("[&]", b"xy"), b"[xy]");
        assert_eq!(expand_replacement("\\&", b"x"), b"&");
    }

    #[test]
    fn literal_search_preserves_decoded_units_at_every_gap_position() {
        let cases: &[(&[u8], &str)] = &[
            (b"/", "/"),
            ("Ā".as_bytes(), "Ā"),
            ("/Ā".as_bytes(), "/Ā"),
            ("😀".as_bytes(), "😀"),
        ];
        for &(bytes, needle) in cases {
            for gap in 0..=bytes.len() {
                let doc = Doc::from_bytes(bytes);
                if !doc.is_boundary(gap) {
                    continue;
                }
                let t = doc
                    .replace(gap, 0, b"X")
                    .unwrap()
                    .0
                    .replace(gap, 1, b"")
                    .unwrap()
                    .0;
                for pat in [Pattern::literal(needle), Pattern::regex(needle).unwrap()] {
                    for fold in [false, true] {
                        assert_eq!(pat.match_at(&t, 0, fold), Some(bytes.len()));
                        for from in 0..=bytes.len() + 1 {
                            let forward = (from == 0).then_some((0, bytes.len()));
                            let backward = (from > 0).then_some((0, bytes.len()));
                            assert_eq!(
                                find_forward(&t, &pat, from, fold),
                                forward,
                                "forward: bytes={bytes:02x?}, gap={gap}, from={from}, fold={fold}"
                            );
                            assert_eq!(
                                find_backward(&t, &pat, from, fold),
                                backward,
                                "backward: bytes={bytes:02x?}, gap={gap}, from={from}, fold={fold}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn literal_search_matches_unit_search_in_mixed_encodings() {
        for (encoded, needle, unit_pattern) in [
            (&[0xC0, 0xAF][..], "/", "[/]"),
            (&[0xF0, 0x80, 0x84, 0x80][..], "Ā", "[Ā]"),
        ] {
            let bytes = [needle.as_bytes(), encoded, needle.as_bytes()].concat();
            let pat = Pattern::literal(needle);
            let unit_pat = Pattern::regex(unit_pattern).unwrap();
            for gap in 0..=bytes.len() {
                let doc = Doc::from_bytes(&bytes);
                if !doc.is_boundary(gap) {
                    continue;
                }
                let t = doc
                    .replace(gap, 0, b"X")
                    .unwrap()
                    .0
                    .replace(gap, 1, b"")
                    .unwrap()
                    .0;
                for from in 0..=bytes.len() + 1 {
                    assert_eq!(
                        find_forward(&t, &pat, from, false),
                        find_forward(&t, &unit_pat, from, false),
                        "forward: needle={needle}, gap={gap}, from={from}"
                    );
                    assert_eq!(
                        find_backward(&t, &pat, from, false),
                        find_backward(&t, &unit_pat, from, false),
                        "backward: needle={needle}, gap={gap}, from={from}"
                    );
                }
            }
        }
    }

    #[test]
    fn backward_literal_matches_at_each_two_slice_seam() {
        let bytes = "zabcdefabcdef!";
        let needle = "abcdef";
        let pattern = Pattern::literal(needle);
        for seam in 1..bytes.len() {
            let doc = text_with_seam(bytes.as_bytes(), seam);
            for from in 0..=bytes.len() {
                let expected = bytes
                    .match_indices(needle)
                    .filter(|&(start, _)| start < from)
                    .last()
                    .map(|(start, hit)| (start, start + hit.len()));
                assert_eq!(
                    find_backward(&doc, &pattern, from, false),
                    expected,
                    "seam={seam}, from={from}"
                );
            }
        }
    }

    #[test]
    fn backward_literal_carries_overlap_across_three_slices() {
        let start = MAX_SLICE_BYTES - 2;
        let end = start + "abcdef".len();
        let mut left = alloc::vec![b' '; MAX_SLICE_BYTES + 1];
        left[start..].copy_from_slice(b"abc");
        let mut right = alloc::vec![b' '; MAX_SLICE_BYTES];
        right[..3].copy_from_slice(b"def");
        let doc = DocBuilder::new()
            .push_bytes(&left)
            .push_bytes(&right)
            .finish();
        assert_eq!(slice_lengths(&doc, start..end), [2, 1, 3]);

        let pattern = Pattern::literal("abcdef");
        assert_eq!(
            find_backward(&doc, &pattern, start + 1, false),
            Some((start, end))
        );
        assert_eq!(find_backward(&doc, &pattern, start, false), None);
    }

    #[test]
    fn medium_literal_search_across_a_slice_boundary() {
        let mut bytes = alloc::vec![b'a'; 4 * MAX_SLICE_BYTES];
        bytes.push(b'b');
        let doc = Doc::from_bytes(&bytes);
        let total = doc.total_bytes();
        let run = "a".repeat(MAX_LITERAL_OVERLAP_NEEDLE);
        let absent = Pattern::literal(&format!("{run}c"));
        assert_eq!(find_forward(&doc, &absent, 0, false), None);
        assert_eq!(find_backward(&doc, &absent, total, false), None);

        let present = Pattern::literal(&format!("{run}b"));
        let start = total - run.len() - 1;
        assert_eq!(slice_lengths(&doc, start..total), [run.len(), 1]);
        assert_eq!(find_forward(&doc, &present, 0, false), Some((start, total)));
        assert_eq!(
            find_backward(&doc, &present, start + 1, false),
            Some((start, total))
        );
        assert_eq!(find_backward(&doc, &present, start, false), None);
    }

    #[test]
    fn long_literal_crosses_slices_in_both_directions() {
        let run = "a".repeat(2 * MAX_SLICE_BYTES);
        let needle = format!("b{run}b");
        let doc = text(&format!("aa{needle}{run}b"));
        let first = 2;
        let second = first + needle.len() - 1;
        let pat = Pattern::literal(&needle);
        assert_eq!(
            find_forward(&doc, &pat, 0, false),
            Some((first, second + 1))
        );
        assert_eq!(
            find_forward(&doc, &pat, first + 1, false),
            Some((second, doc.total_bytes()))
        );
        assert_eq!(
            find_backward(&doc, &pat, second + 1, false),
            Some((second, doc.total_bytes()))
        );
        assert_eq!(
            find_backward(&doc, &pat, second, false),
            Some((first, second + 1))
        );
        assert_eq!(find_backward(&doc, &pat, first, false), None);
    }

    #[test]
    fn literal_and_bol_search_across_gap_and_edge_cases() {
        // Insert in the middle so a tree seam splits "needle" right across slices.
        let t = Doc::from_bytes(b"aaaneedlebbb\n^line2\nneedleccc");
        let t = t
            .replace(3, 0, b"X")
            .unwrap()
            .0
            .replace(3, 1, b"")
            .unwrap()
            .0;
        let t = t
            .replace(6, 0, b"Y")
            .unwrap()
            .0
            .replace(6, 1, b"")
            .unwrap()
            .0;
        let pat = Pattern::literal("needle");
        assert_eq!(find_forward(&t, &pat, 0, false), Some((3, 9)));
        assert_eq!(find_forward(&t, &pat, 4, false), Some((20, 26)));
        assert_eq!(
            find_backward(&t, &pat, t.total_bytes(), false),
            Some((20, 26))
        );
        // `from` inside the gap-crossing match still finds it backward.
        assert_eq!(find_backward(&t, &pat, 7, false), Some((3, 9)));
        assert_eq!(find_backward(&t, &pat, 4, false), Some((3, 9)));
        assert_eq!(find_backward(&t, &pat, 3, false), None);

        // Newline inside literal never matches.
        assert_eq!(
            find_forward(&t, &Pattern::literal("bbb\n^line2"), 0, false),
            None
        );

        // `^`-anchored search across gap.
        let bol_pat = Pattern::regex("^needle").unwrap();
        assert_eq!(find_forward(&t, &bol_pat, 0, false), Some((20, 26)));
        assert_eq!(
            find_backward(&t, &bol_pat, t.total_bytes(), false),
            Some((20, 26))
        );
        assert_eq!(find_backward(&t, &bol_pat, 21, false), Some((20, 26)));
        assert_eq!(find_backward(&t, &bol_pat, 20, false), None);
    }

    #[test]
    fn literal_forward_from_mid_char_finds_overlapping_seam_match() {
        let pad = "x".repeat(2048);
        let left = format!("{pad}가가");
        let right = format!("가가{pad}");
        let seam = left.len();
        let doc = Doc::from_bytes(left.as_bytes())
            .replace(seam, 0, right.as_bytes())
            .unwrap()
            .0;
        let mut slice_ends = Vec::new();
        let mut acc = 0;
        let _ = doc.try_for_each_slice(0..doc.total_bytes(), |s| {
            acc += s.len();
            slice_ends.push(acc);
            ControlFlow::<()>::Continue(())
        });
        assert!(slice_ends.contains(&seam), "expected slice seam at {seam}");

        let base = pad.len();
        let pat = Pattern::literal("가가가");
        // Mid-char `from = base + 1` must skip the match at `base` and still find `base + 3`.
        assert_eq!(
            find_forward(&doc, &pat, base, false),
            Some((base, base + 9))
        );
        assert_eq!(
            find_forward(&doc, &pat, base + 1, false),
            Some((base + 3, base + 12))
        );
        assert_eq!(find_forward(&doc, &pat, base + 4, false), None);
        assert_eq!(
            find_backward(&doc, &pat, base + 4, false),
            Some((base + 3, base + 12))
        );
        assert_eq!(
            find_backward(&doc, &pat, base + 3, false),
            Some((base, base + 9))
        );
    }

    #[test]
    fn literal_search_with_raw_bytes_matches_unit_search() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0xFF, b'a', 0x80, 0xC0, 0xAF, b'/']);
        bytes.extend_from_slice("Ā".as_bytes());
        bytes.extend_from_slice(&[0xFE, b'a', 0xC4, b'x']);
        let doc = Doc::from_bytes(&bytes);
        for (needle, unit_re) in [("a", "[a]"), ("/", "[/]"), ("Ā", "[Ā]")] {
            let pat = Pattern::literal(needle);
            let unit_pat = Pattern::regex(unit_re).unwrap();
            for from in 0..=bytes.len() + 1 {
                assert_eq!(
                    find_forward(&doc, &pat, from, false),
                    find_forward(&doc, &unit_pat, from, false),
                    "forward needle={needle}, from={from}"
                );
                assert_eq!(
                    find_backward(&doc, &pat, from, false),
                    find_backward(&doc, &unit_pat, from, false),
                    "backward needle={needle}, from={from}"
                );
            }
        }
        assert_eq!(find_forward(&doc, &Pattern::literal("a\n"), 0, false), None);
        assert_eq!(
            find_backward(&doc, &Pattern::literal("a\n"), bytes.len(), false),
            None
        );
    }

    #[test]
    fn folded_literal_with_long_suffix_rejects_at_the_first_mismatch() {
        let doc = Doc::from_bytes(&vec![b'a'; 1 << 18]);
        let pat = Pattern::literal(&format!("Ab{}", "x".repeat(4094)));
        assert_eq!(find_forward(&doc, &pat, 0, true), None);
        assert_eq!(find_backward(&doc, &pat, doc.total_bytes(), true), None);
    }

    #[test]
    fn single_star_uses_greedy_scan_for_a_dense_successful_suffix() {
        let pat = Pattern::regex(&format!("^.*{}", "a".repeat(1024))).unwrap();
        assert_eq!(pat.repetition, Repetition::Single(1));
        let doc = Doc::from_bytes(&vec![b'a'; 1 << 20]);
        assert_eq!(find_forward(&doc, &pat, 0, false), Some((0, 1 << 20)));
    }

    #[test]
    fn dense_stars_accept_a_full_line_greedily() {
        let pat = Pattern::regex(&format!("^{}$", "a*[ab]*".repeat(256))).unwrap();
        let doc = Doc::from_bytes(&vec![b'a'; 1 << 16]);
        let end = doc.total_bytes();
        assert_eq!(pat.repetition, Repetition::Multiple);
        assert_eq!(run_greedy(&pat.nodes, &doc, 0, false), Some(end));
        assert_eq!(find_forward(&doc, &pat, 0, false), Some((0, end)));
    }

    #[test]
    fn dense_stars_stop_greedily_before_an_unmatchable_separator() {
        let pat = Pattern::regex(&format!("^{}", "a*[ab]*".repeat(128))).unwrap();
        let mut bytes = vec![b'a'; 1 << 16];
        let end = bytes.len();
        bytes.push(b'!');
        let doc = Doc::from_bytes(&bytes);
        assert!(!at_eol(&doc, end));
        assert!(match_cannot_extend(&pat.nodes, &doc, end, false));
        assert_eq!(find_forward(&doc, &pat, 0, false), Some((0, end)));

        let doc = text("aB");
        let pat = Pattern::regex("^a*b*").unwrap();
        assert!(match_cannot_extend(&pat.nodes, &doc, 1, false));
        assert!(!match_cannot_extend(&pat.nodes, &doc, 1, true));
    }

    #[test]
    fn multiple_stars_fall_back_when_greedy_consumption_cannot_match() {
        let pat = Pattern::regex("^a*a[ab]*b$").unwrap();
        let doc = text("aaab");
        assert_eq!(run_greedy(&pat.nodes, &doc, 0, false), None);
        assert_eq!(find_forward(&doc, &pat, 0, false), Some((0, 4)));
    }

    #[test]
    fn regex_frontier_stays_sparse_before_a_long_fixed_suffix() {
        let pat = Pattern::regex(&format!("a*.*{}", "b".repeat(4096))).unwrap();
        let doc = Doc::from_bytes(&vec![b'a'; 1 << 20]);
        assert_eq!(pat.match_at(&doc, 0, false), None);
    }

    #[test]
    fn repeating_regex_search_reuses_sparse_frontier_across_mismatches() {
        let suffix = "x".repeat(4096);
        let prefix = "bbb\n".repeat(1 << 15);
        let doc = text(&format!("{prefix}a{suffix}\n{prefix}"));
        let expected = Some((prefix.len(), prefix.len() + 1 + suffix.len()));
        for anchor in ["", "^"] {
            let pat = Pattern::regex(&format!("{anchor}a*b*a{suffix}")).unwrap();
            assert_eq!(pat.repetition, Repetition::Multiple);
            assert_eq!(find_forward(&doc, &pat, 0, false), expected);
            assert_eq!(
                find_backward(&doc, &pat, doc.total_bytes(), false),
                expected
            );
        }
    }

    #[test]
    fn adjacent_identical_stars_compile_to_one_state() {
        let pat = Pattern::regex(&format!("{}$", "a*".repeat(4096))).unwrap();
        assert_eq!(pat.nodes, Pattern::regex("a*$").unwrap().nodes);
        let doc = Doc::from_bytes(&vec![b'a'; 1 << 20]);
        assert_eq!(find_forward(&doc, &pat, 0, false), Some((0, 1 << 20)));
        assert!(Pattern::regex("a*a**").is_err());
    }

    #[test]
    fn adjacent_equivalent_stars_compile_to_one_state() {
        let pat = Pattern::regex(&format!("^{}$", "a*[a]*".repeat(128))).unwrap();
        assert_eq!(pat.nodes, Pattern::regex("^a*$").unwrap().nodes);
        let doc = Doc::from_bytes(&vec![b'a'; 1 << 20]);
        for fold in [false, true] {
            assert_eq!(find_forward(&doc, &pat, 0, fold), Some((0, 1 << 20)));
        }
        assert_eq!(
            Pattern::regex("^[a]$")
                .unwrap()
                .match_at(&text("A"), 0, true),
            Some(1)
        );
        // A singleton uppercase set can match via a Unicode uppercase mapping
        // when the corresponding literal cannot match via lowercase.
        let dotless_i = text("ı");
        assert_eq!(
            Pattern::regex("[I]").unwrap().match_at(&dotless_i, 0, true),
            Some(2)
        );
        assert_eq!(
            Pattern::regex("I").unwrap().match_at(&dotless_i, 0, true),
            None
        );
    }

    #[test]
    fn wildcard_star_absorbs_following_star_states() {
        let pat = Pattern::regex(&format!(".*{}", "a*b*".repeat(128))).unwrap();
        // One consuming state bounds the frontier work per unit independently of the suffix.
        assert_eq!(pat.nodes, Pattern::regex(".*").unwrap().nodes);
        let doc = Doc::from_bytes(&vec![b'a'; 4 << 20]);
        assert_eq!(pat.match_at(&doc, 0, false), Some(4 << 20));

        let pat = Pattern::regex(".*a*b*x$").unwrap();
        assert_eq!(pat.nodes, Pattern::regex(".*x$").unwrap().nodes);
        assert_eq!(pat.match_at(&text("abx\na"), 0, false), Some(3));
        assert_eq!(pat.match_at(&text("abxxa\nx"), 0, false), None);
    }

    #[test]
    fn regex_pathological_star_backtracking_terminates_linearly() {
        let pat = Pattern::regex("a*[ab]*a*[ab]*a*[ab]*a*[ab]*a*[ab]*b").unwrap();
        let doc = Doc::from_bytes(b"a".repeat(40).as_slice());
        assert_eq!(pat.match_at(&doc, 0, false), None);
        assert_eq!(find_forward(&doc, &pat, 0, false), None);
    }
}
