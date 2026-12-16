//! Incremental per-line `LexState` cache for multi-line syntax highlighting (I-31).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ops::{ControlFlow, Range};
use neonemacs_syntax::{LexState, LineStateScan, ScanStep, SyntaxDef};
use weave_tree::MAX_SLICE_BYTES;

use crate::Doc;

const RENDER_SYNTAX_PREFIX_LINES: usize = 4096;
const SYNTAX_LINE_OVERHEAD: usize = 64;
const SYNTAX_LINE_LOOKAHEAD: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyntaxFrontier {
    next_line: usize,
    state: LexState,
    // A checkpoint can survive pruning even when there is no budget to seek to it yet.
    position: Option<SyntaxLinePosition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyntaxLinePosition {
    start: usize,
    pending: Option<(usize, LineStateScan)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SyntaxCache {
    syntax: SyntaxDef,
    line_ends: Vec<LexState>,
    visible_ends: BTreeMap<usize, LexState>,
    frontier: Option<SyntaxFrontier>,
}

impl SyntaxCache {
    pub(super) fn new(syntax: &SyntaxDef) -> Self {
        Self {
            syntax: syntax.clone(),
            line_ends: Vec::new(),
            visible_ends: BTreeMap::new(),
            frontier: None,
        }
    }

    pub(super) fn matches(&self, syntax: &SyntaxDef) -> bool {
        &self.syntax == syntax
    }

    pub(super) fn start_state(&self, line_before: usize) -> Option<LexState> {
        self.line_ends
            .get(line_before)
            .or_else(|| self.visible_ends.get(&line_before))
            .copied()
    }

    pub(super) fn invalidate_from(&mut self, line: usize) {
        self.line_ends.truncate(line);
        if self
            .visible_ends
            .last_key_value()
            .is_some_and(|(&last, _)| last >= line)
        {
            self.visible_ends.retain(|&end_line, _| end_line < line);
        }
        if let Some(frontier) = &mut self.frontier {
            if line < frontier.next_line {
                self.frontier = None;
            } else if line == frontier.next_line
                && let Some(position) = &mut frontier.position
            {
                position.pending = None;
            }
        }
    }

    pub(super) fn ensure_prefix(&mut self, text: &Doc, through_line: usize) {
        let total_lines = text.total_lines();
        let target = through_line.min(total_lines);
        if target == 0 {
            return;
        }
        let start_line = self.line_ends.len();
        if start_line >= target {
            return;
        }
        let mut state = self.line_ends.last().copied().unwrap_or_default();
        let total = text.total_bytes();
        let mut start = text.line_to_offset(start_line).unwrap_or(total);
        for line in start_line..target {
            let next = text.line_to_offset(line + 1).ok();
            let end = next.map_or(total, |offset| offset - 1);
            state = self.syntax.lex_line_state(text, start..end, state);
            self.line_ends.push(state);
            start = next.unwrap_or(total);
        }
        self.visible_ends.retain(|&line, _| line >= target);
    }

    pub(super) fn prepare_viewport(
        cache_slot: &mut Option<Box<Self>>,
        syntax: &SyntaxDef,
        ranges: &[Range<usize>],
    ) -> Option<Range<usize>> {
        if cache_slot.as_ref().is_some_and(|c| !c.matches(syntax)) {
            *cache_slot = None;
        }
        if let Some(cache) = cache_slot {
            let prefix = cache.line_ends.len();
            let mut misses = ranges.iter().flat_map(|range| {
                (range.start.max(prefix)..range.end)
                    .filter(|line| !cache.visible_ends.contains_key(line))
            });
            let missing = misses
                .next()
                .map(|first| first..misses.next_back().unwrap_or(first) + 1);
            if let Some(missing) = &missing {
                cache.select_frontier_before(missing.start);
            }
            cache
                .visible_ends
                .retain(|&line, _| covers_line(ranges, line));
            missing
        } else {
            let mut non_empty = ranges.iter().filter(|range| !range.is_empty());
            non_empty
                .next()
                .map(|first| first.start..non_empty.next_back().unwrap_or(first).end)
        }
    }

    pub(super) fn extend_viewport(
        cache_slot: &mut Option<Box<Self>>,
        text: &Doc,
        syntax: &SyntaxDef,
        ranges: &[Range<usize>],
        missing: Range<usize>,
        mut budget: usize,
    ) -> usize {
        let cache = cache_slot.get_or_insert_with(|| Box::new(Self::new(syntax)));
        let mut frontier = cache
            .frontier
            .unwrap_or_else(|| SyntaxFrontier::checkpoint(0, LexState::Normal));
        while frontier.next_line < missing.end {
            let line = frontier.next_line;
            let Some(state) = frontier.advance(text, syntax, &mut budget) else {
                break;
            };
            if line == cache.line_ends.len() && line < RENDER_SYNTAX_PREFIX_LINES {
                cache.line_ends.push(state);
            } else if covers_line(ranges, line) {
                cache.visible_ends.insert(line, state);
            }
        }
        cache.frontier = Some(frontier);
        budget
    }

    fn select_frontier_before(&mut self, first_missing: usize) {
        let prefix = self.line_ends.len();
        let (next_line, state) = self
            .visible_ends
            .range(prefix..first_missing)
            .next_back()
            .map_or_else(
                || (prefix, self.line_ends.last().copied().unwrap_or_default()),
                |(&line, &state)| (line + 1, state),
            );
        if !self
            .frontier
            .is_some_and(|f| (next_line..=first_missing).contains(&f.next_line))
        {
            self.frontier = Some(SyntaxFrontier::checkpoint(next_line, state));
        }
    }
}

fn seek_syntax_line(text: &Doc, line: usize, remaining: &mut usize) -> Option<usize> {
    if line != 0 {
        // Tree summaries skip earlier slices; finding the newline can scan one whole slice.
        *remaining = remaining.checked_sub(MAX_SLICE_BYTES)?;
    }
    Some(text.line_to_offset(line).expect("requested line exists"))
}

fn next_syntax_line(text: &Doc, line: usize, start: usize, remaining: &mut usize) -> Option<usize> {
    // The per-line charge covers finding the newline itself, even for an empty line.
    let lookahead = (remaining.checked_sub(SYNTAX_LINE_OVERHEAD)? + 1).min(SYNTAX_LINE_LOOKAHEAD);
    let limit = text.floor_boundary(start.saturating_add(lookahead));
    let mut offset = start;
    let found = text
        .try_for_each_slice(start..limit, |chunk| {
            if let Some(newline) = memchr::memchr(b'\n', chunk) {
                return ControlFlow::Break(offset + newline);
            }
            offset += chunk.len();
            ControlFlow::Continue(())
        })
        .expect("probe is aligned to unit boundaries");
    if let ControlFlow::Break(newline) = found {
        *remaining -= newline - start;
        return Some(newline + 1);
    }
    *remaining -= limit - start;
    // Skip long lines with the index rather than walking their full byte ranges.
    if *remaining < MAX_SLICE_BYTES + SYNTAX_LINE_OVERHEAD {
        return None;
    }
    seek_syntax_line(text, line + 1, remaining)
}

impl SyntaxFrontier {
    const fn checkpoint(next_line: usize, state: LexState) -> Self {
        Self {
            next_line,
            state,
            position: None,
        }
    }

    fn advance(
        &mut self,
        text: &Doc,
        syntax: &SyntaxDef,
        remaining: &mut usize,
    ) -> Option<LexState> {
        let position = match &mut self.position {
            Some(position) => position,
            None => self.position.insert(SyntaxLinePosition {
                start: seek_syntax_line(text, self.next_line, remaining)?,
                pending: None,
            }),
        };
        let start = position.start;
        let (next, scan) = if let Some(pair) = position.pending.take() {
            pair
        } else {
            let next = next_syntax_line(text, self.next_line, start, remaining)?;
            let range = start..next - 1;
            let cost = syntax
                .tokenization_cost(range.len())
                .max(SYNTAX_LINE_OVERHEAD);
            if cost <= *remaining {
                *remaining -= cost;
                let state = syntax.lex_line_state(text, range, self.state);
                *position = SyntaxLinePosition {
                    start: next,
                    pending: None,
                };
                self.next_line += 1;
                self.state = state;
                return Some(state);
            }
            *remaining -= SYNTAX_LINE_OVERHEAD;
            (next, LineStateScan::new(start, self.state))
        };
        let state = match scan.advance(text, syntax, next - 1, *remaining) {
            ScanStep::Pending {
                scan: next_scan,
                remaining: rem,
            } => {
                *remaining = rem;
                position.pending = Some((next, next_scan));
                return None;
            }
            ScanStep::Complete {
                state,
                remaining: rem,
            } => {
                *remaining = rem;
                state
            }
        };
        *position = SyntaxLinePosition {
            start: next,
            pending: None,
        };
        self.next_line += 1;
        self.state = state;
        Some(state)
    }
}

fn covers_line(ranges: &[Range<usize>], line: usize) -> bool {
    ranges
        .get(ranges.partition_point(|range| range.end <= line))
        .is_some_and(|range| range.start <= line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{Buffer, BufferId, BufferPool};
    use crate::eol::Eol;
    use crate::file::Backing;
    use crate::test_support::dummy_syntax;

    #[test]
    fn syntax_cache_recomputes_when_definition_changes() {
        let plain = dummy_syntax("test", "test");
        let comments = plain.clone().with_block_comment("/*", "*/", false).unwrap();
        let b = Buffer::new(
            BufferId(0),
            "notes.test",
            Doc::from_bytes(b"/*\nlet x"),
            Backing::None,
        );
        let b = b.ensure_syntax_cache(&comments, 1);
        assert!(matches!(
            b.syntax_start_state(&comments, 1),
            Some(LexState::BlockComment { .. })
        ));
        assert_eq!(b.syntax_start_state(&plain, 1), None);
        let b = b.ensure_syntax_cache(&plain, 1);
        assert_eq!(b.syntax_start_state(&plain, 1), Some(LexState::Normal));
    }

    #[test]
    fn syntax_warming_budgets_forward_probes_and_indexed_seeks() {
        let syntax = dummy_syntax("test", "test").with_raw_strings(true);
        for (mut bytes, line, budget, expected) in [
            (
                alloc::vec![b'\n'; MAX_SLICE_BYTES],
                4096,
                4096 * SYNTAX_LINE_OVERHEAD,
                (Some(LexState::Normal), 0),
            ),
            (
                alloc::vec![b'x'; SYNTAX_LINE_LOOKAHEAD],
                1,
                4096,
                (None, 4096 - SYNTAX_LINE_LOOKAHEAD),
            ),
        ] {
            bytes.push(b'\n');
            let b = Buffer::new(
                BufferId(0),
                "notes.test",
                Doc::from_bytes(&bytes),
                Backing::None,
            );
            let range = 0..line;
            let ranges = core::slice::from_ref(&range);
            let (b, missing) = b.prepare_syntax_viewport(&syntax, ranges);
            let (b, remaining) =
                b.extend_syntax_viewport(&syntax, ranges, missing.unwrap(), budget);
            assert_eq!((b.syntax_start_state(&syntax, line), remaining), expected);
            if expected.0.is_none() {
                let (b, missing) = b.prepare_syntax_viewport(&syntax, ranges);
                let (b, remaining) = b.extend_syntax_viewport(
                    &syntax,
                    ranges,
                    missing.unwrap(),
                    MAX_SLICE_BYTES + budget,
                );
                assert_eq!(b.syntax_start_state(&syntax, line), Some(LexState::Normal));
                assert_eq!(remaining, budget - 2 * SYNTAX_LINE_LOOKAHEAD);
            }
        }
    }

    #[test]
    fn syntax_checkpoint_survives_a_pass_with_no_budget() {
        let syntax = dummy_syntax("test", "test")
            .with_block_comment("/*", "*/", false)
            .unwrap();
        let near = RENDER_SYNTAX_PREFIX_LINES + 10;
        let far = near + 10;
        let b = Buffer::new(
            BufferId(0),
            "notes.test",
            Doc::from_bytes(&alloc::vec![b'\n'; far + 1]),
            Backing::None,
        )
        .ensure_syntax_cache(&syntax, RENDER_SYNTAX_PREFIX_LINES);
        let ranges = [near..near + 1, far..far + 1];
        let (b, missing) = b.prepare_syntax_viewport(&syntax, &ranges);
        let (b, _) =
            b.extend_syntax_viewport(&syntax, &ranges, missing.unwrap(), MAX_SLICE_BYTES + 2048);
        assert_eq!(
            b.syntax_start_state(&syntax, near + 1),
            Some(LexState::Normal)
        );
        assert_eq!(
            b.syntax_start_state(&syntax, far + 1),
            Some(LexState::Normal)
        );

        let ranges = [near + 1..near + 2, far..far + 1];
        let (b, _) = b.prepare_syntax_viewport(&syntax, &ranges);
        // The scheduler skipped warming this buffer; the old viewport entries are gone.
        assert_eq!(b.syntax_start_state(&syntax, near + 1), None);
        let (b, missing) = b.prepare_syntax_viewport(&syntax, &ranges);
        let (b, _) = b.extend_syntax_viewport(
            &syntax,
            &ranges,
            missing.unwrap(),
            MAX_SLICE_BYTES + SYNTAX_LINE_OVERHEAD,
        );
        assert_eq!(
            b.syntax_start_state(&syntax, near + 2),
            Some(LexState::Normal)
        );
    }

    #[test]
    fn syntax_warming_does_not_spend_budget_past_the_last_missing_end() {
        let syntax = dummy_syntax("test", "test")
            .with_block_comment("/*", "*/", false)
            .unwrap();
        let near = RENDER_SYNTAX_PREFIX_LINES;
        let far = near + 8;
        let b = Buffer::new(
            BufferId(0),
            "notes.test",
            Doc::from_bytes(&alloc::vec![b'\n'; far + 1]),
            Backing::None,
        )
        .ensure_syntax_cache(&syntax, near);
        let distant = far..far + 1;
        let (b, missing) = b.prepare_syntax_viewport(&syntax, core::slice::from_ref(&distant));
        let (b, _) = b.extend_syntax_viewport(
            &syntax,
            core::slice::from_ref(&distant),
            missing.unwrap(),
            MAX_SLICE_BYTES + 1024,
        );
        assert_eq!(
            b.syntax_start_state(&syntax, far + 1),
            Some(LexState::Normal)
        );

        let viewports = [near..near + 1, distant];
        let (b, missing) = b.prepare_syntax_viewport(&syntax, &viewports);
        let (b, left) =
            b.extend_syntax_viewport(&syntax, &viewports, missing.unwrap(), MAX_SLICE_BYTES + 128);
        assert_eq!(
            b.syntax_start_state(&syntax, near + 1),
            Some(LexState::Normal)
        );
        assert_eq!(
            b.syntax_start_state(&syntax, far + 1),
            Some(LexState::Normal)
        );
        assert!(left > 0, "the next buffer should still have some budget");
    }

    #[test]
    fn prepare_syntax_viewport_ignores_empty_ranges_when_uncached() {
        let def = SyntaxDef::new(
            "test",
            alloc::vec!["rs".into()],
            alloc::vec![],
            Some("//".into()),
            alloc::vec!["let".into()],
            alloc::vec![],
            false,
        );
        let buf = BufferPool::new(Eol::Lf)
            .get_by_id(BufferId(0))
            .clone()
            .with_text(Doc::from_bytes(b"a\nb\nc\nd\ne\nf\n"));
        let (buf, missing) = buf.prepare_syntax_viewport(&def, core::slice::from_ref(&(5..5)));
        assert_eq!(missing, None);
        let (buf, missing) = buf.prepare_syntax_viewport(&def, &[0..0, 2..4, 5..5]);
        assert_eq!(missing, Some(2..4));
        let _ = buf;
    }
}
