//! Structural B-Tree operations and encapsulated node storage preserving D-02 and D-03.

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::ops::{ControlFlow, Range};
use triomphe::{AllocError, Arc};

use crate::utf8::crossing_scalar;
use memchr::memchr_iter;

use crate::{CHUNK_CAP, MAX_SLICE_BYTES};

pub(crate) fn count_line_breaks(bytes: &[u8]) -> usize {
    memchr_iter(b'\n', bytes).count()
}

/// B-Tree node fanout bounds.
const MAX_FANOUT: usize = 32;
const MIN_FANOUT: usize = MAX_FANOUT / 2;

#[derive(Clone, Debug)]
pub(crate) struct ByteSlice {
    buf: Arc<Vec<u8>>,
    line_breaks: u16,
    start: u16,
    end: u16,
}

const _: () = assert!(core::mem::size_of::<ByteSlice>() <= 16);

impl ByteSlice {
    fn new(buf: Arc<Vec<u8>>, range: Range<usize>, line_breaks: u16) -> Self {
        Self {
            buf,
            line_breaks,
            start: u16::try_from(range.start).expect("slice start fits in u16"),
            end: u16::try_from(range.end).expect("slice end fits in u16"),
        }
    }

    fn try_copy(bytes: &[u8]) -> Result<Self, AllocError> {
        let len = bytes.len();
        let cap = if len < CHUNK_CAP {
            (len + 128).min(MAX_SLICE_BYTES)
        } else {
            len
        };
        let mut buf = Vec::new();
        buf.try_reserve_exact(cap).map_err(|_| AllocError)?;
        buf.extend_from_slice(bytes);
        let line_breaks =
            u16::try_from(count_line_breaks(bytes)).expect("slice line breaks fit in u16");
        Ok(Self::new(Arc::try_new(buf)?, 0..len, line_breaks))
    }

    fn len(&self) -> usize {
        usize::from(self.end - self.start)
    }

    fn bytes(&self) -> &[u8] {
        &self.buf[usize::from(self.start)..usize::from(self.end)]
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChildEntry {
    node: Arc<SliceNode>,
    summary: Summary,
}

impl ChildEntry {
    fn try_new(node: SliceNode) -> Result<Self, AllocError> {
        let summary = node.summary();
        Ok(Self {
            node: Arc::try_new(node)?,
            summary,
        })
    }

    #[must_use]
    fn new(node: SliceNode) -> Self {
        Self::try_new(node).expect("cannot allocate tree node")
    }

    pub(crate) const fn summary(&self) -> Summary {
        self.summary
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.node, &other.node)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) bytes: usize,
    pub(crate) backing_bytes: usize,
    pub(crate) line_breaks: usize,
}

#[derive(Clone, Debug)]
enum SliceNode {
    Internal(Vec<ChildEntry>),
    Leaf(Vec<ByteSlice>),
}

impl SliceNode {
    fn summary(&self) -> Summary {
        let (mut bytes, mut backing_bytes, mut line_breaks) = (0usize, 0usize, 0usize);
        match self {
            Self::Internal(children) => {
                for c in children {
                    bytes += c.summary.bytes;
                    backing_bytes = backing_bytes.saturating_add(c.summary.backing_bytes);
                    line_breaks += c.summary.line_breaks;
                }
            }
            Self::Leaf(slices) => {
                for s in slices {
                    bytes += s.len();
                    backing_bytes = backing_bytes.saturating_add(s.buf.len());
                    line_breaks += usize::from(s.line_breaks);
                }
            }
        }
        Summary {
            bytes,
            backing_bytes,
            line_breaks,
        }
    }
}

pub(crate) fn try_append_slices(
    mut slices: Vec<ByteSlice>,
    bytes: &[u8],
) -> Result<Vec<ByteSlice>, AllocError> {
    let mut start = 0;
    while start < bytes.len() {
        let max_end = (start + MAX_SLICE_BYTES).min(bytes.len());
        let end = if max_end == bytes.len() {
            max_end
        } else {
            let target = max_end - start;
            let local_end =
                crossing_scalar(&bytes[start..], target).map_or(target, |(r, _)| r.start);
            // A single Unit is at most 4 bytes and MAX_SLICE_BYTES >= 4, so local_end > 0.
            start + local_end.max(1)
        };
        let chunk = &bytes[start..end];
        slices.try_reserve(1).map_err(|_| AllocError)?;
        slices.push(ByteSlice::try_copy(chunk)?);
        start = end;
    }
    Ok(slices)
}

pub(crate) fn try_from_slices(slices: Vec<ByteSlice>) -> Result<Option<ChildEntry>, AllocError> {
    fn try_pack_level<T>(
        items: Vec<T>,
        wrap: impl Fn(Vec<T>) -> SliceNode,
    ) -> Result<Vec<ChildEntry>, AllocError> {
        let mut items = items.into_iter();
        let mut level = Vec::new();
        level
            .try_reserve_exact(items.len().div_ceil(MAX_FANOUT))
            .map_err(|_| AllocError)?;
        while items.len() > 0 {
            let remaining = items.len();
            let size = if (MAX_FANOUT + 1..MAX_FANOUT + MIN_FANOUT).contains(&remaining) {
                remaining / 2
            } else {
                remaining.min(MAX_FANOUT)
            };
            let mut group = Vec::new();
            group.try_reserve_exact(size).map_err(|_| AllocError)?;
            group.extend(items.by_ref().take(size));
            level.push(ChildEntry::try_new(wrap(group))?);
        }
        Ok(level)
    }

    let mut level = try_pack_level(slices, SliceNode::Leaf)?;
    while level.len() > 1 {
        level = try_pack_level(level, SliceNode::Internal)?;
    }
    Ok(level.pop())
}

fn try_merge_slices(a: &ByteSlice, b: &ByteSlice) -> Option<ByteSlice> {
    let combined = a.len() + b.len();
    if Arc::ptr_eq(&a.buf, &b.buf) && a.end == b.start && combined <= MAX_SLICE_BYTES {
        return Some(ByteSlice {
            buf: Arc::clone(&a.buf),
            line_breaks: a.line_breaks + b.line_breaks,
            start: a.start,
            end: b.end,
        });
    }
    if combined <= CHUNK_CAP {
        let mut buf = Vec::with_capacity(combined);
        buf.extend_from_slice(a.bytes());
        buf.extend_from_slice(b.bytes());
        return Some(ByteSlice::new(
            Arc::new(buf),
            0..combined,
            a.line_breaks + b.line_breaks,
        ));
    }
    None
}

fn edge_slice(entry: &ChildEntry, from_right: bool) -> (&ByteSlice, usize) {
    let mut cur = entry;
    let mut h = 1;
    loop {
        match cur.node.as_ref() {
            SliceNode::Leaf(slices) => {
                let slice = if from_right {
                    slices.last().expect("non-empty leaf")
                } else {
                    &slices[0]
                };
                return (slice, h);
            }
            SliceNode::Internal(children) => {
                h += 1;
                cur = if from_right {
                    children.last().expect("non-empty internal")
                } else {
                    &children[0]
                };
            }
        }
    }
}

fn split_or_single<T>(
    mut items: Vec<T>,
    wrap: impl Fn(Vec<T>) -> SliceNode,
) -> (ChildEntry, Option<ChildEntry>) {
    if items.len() <= MAX_FANOUT {
        (ChildEntry::new(wrap(items)), None)
    } else {
        let mid = items.len() / 2;
        let right = items.split_off(mid);
        (
            ChildEntry::new(wrap(items)),
            Some(ChildEntry::new(wrap(right))),
        )
    }
}

fn join_at_height(
    l: ChildEntry,
    r: ChildEntry,
    hl: usize,
    hr: usize,
    mut merged: Option<ByteSlice>,
) -> (ChildEntry, Option<ChildEntry>) {
    match hl.cmp(&hr) {
        Ordering::Equal => match (l.node.as_ref(), r.node.as_ref()) {
            (SliceNode::Leaf(ls), SliceNode::Leaf(rs)) => {
                let mut all = Vec::with_capacity(ls.len() + rs.len());
                if let Some(merged_slice) = merged.take() {
                    let (_, left) = ls.split_last().expect("non-empty leaf");
                    let (_, right) = rs.split_first().expect("non-empty leaf");
                    all.extend_from_slice(left);
                    all.push(merged_slice);
                    all.extend_from_slice(right);
                } else {
                    all.extend_from_slice(ls);
                    all.extend_from_slice(rs);
                }
                split_or_single(all, SliceNode::Leaf)
            }
            (SliceNode::Internal(lc), SliceNode::Internal(rc)) => {
                let mut all = Vec::with_capacity(lc.len() + rc.len());
                if merged.is_some() {
                    let (last, left) = lc.split_last().expect("non-empty internal");
                    let (first, right) = rc.split_first().expect("non-empty internal");
                    all.extend_from_slice(left);
                    let (j_first, j_second) =
                        join_at_height(last.clone(), first.clone(), hl - 1, hr - 1, merged);
                    all.push(j_first);
                    all.extend(j_second);
                    all.extend_from_slice(right);
                } else {
                    all.extend_from_slice(lc);
                    all.extend_from_slice(rc);
                }
                split_or_single(all, SliceNode::Internal)
            }
            _ => unreachable!("hl == hr guarantees matching node variants"),
        },
        Ordering::Greater => {
            let SliceNode::Internal(children) = l.node.as_ref() else {
                unreachable!("hl > hr guarantees internal node");
            };
            let mut all = children.clone();
            let last = all.pop().expect("non-empty internal");
            let (first, second) = join_at_height(last, r, hl - 1, hr, merged);
            all.push(first);
            all.extend(second);
            split_or_single(all, SliceNode::Internal)
        }
        Ordering::Less => {
            let SliceNode::Internal(children) = r.node.as_ref() else {
                unreachable!("hl < hr guarantees internal node");
            };
            let (first, rest) = children.split_first().expect("non-empty internal");
            let (j_first, j_second) = join_at_height(l, first.clone(), hl, hr - 1, merged);
            let mut all = Vec::with_capacity(rest.len() + 1 + usize::from(j_second.is_some()));
            all.push(j_first);
            all.extend(j_second);
            all.extend_from_slice(rest);
            split_or_single(all, SliceNode::Internal)
        }
    }
}

#[must_use]
pub(crate) fn join(left: Option<ChildEntry>, right: Option<ChildEntry>) -> Option<ChildEntry> {
    let (l, r) = match (left, right) {
        (Some(l), Some(r)) => (l, r),
        (l, None) => return l,
        (None, r) => return r,
    };
    let (ls, hl) = edge_slice(&l, true);
    let (rs, hr) = edge_slice(&r, false);
    let merged = try_merge_slices(ls, rs);
    // Merging the seam loses at most one item per level. Once either side is a
    // non-root, its fanout plus the other side's >= 1 items covers that loss.
    let (first, second) = join_at_height(l, r, hl, hr, merged);
    Some(match second {
        None => first,
        Some(second) => ChildEntry::new(SliceNode::Internal(vec![first, second])),
    })
}

fn split_byte_slice(slice: &ByteSlice, local: usize) -> (ByteSlice, ByteSlice) {
    let start = usize::from(slice.start);
    let end = usize::from(slice.end);
    let split_pt = start + local;
    let left_range = start..split_pt;
    let right_range = split_pt..end;
    let left_bytes = &slice.buf[left_range.clone()];
    let right_bytes = &slice.buf[right_range.clone()];
    let (ls, rs) = if left_bytes.len() <= right_bytes.len() {
        let l = u16::try_from(count_line_breaks(left_bytes)).expect("slice line breaks fit in u16");
        (l, slice.line_breaks - l)
    } else {
        let r =
            u16::try_from(count_line_breaks(right_bytes)).expect("slice line breaks fit in u16");
        (slice.line_breaks - r, r)
    };
    (
        ByteSlice::new(Arc::clone(&slice.buf), left_range, ls),
        ByteSlice::new(Arc::clone(&slice.buf), right_range, rs),
    )
}

fn assemble_split_side(
    mut levels: Vec<Vec<ChildEntry>>,
    leaf: Option<ChildEntry>,
    start_child_h: usize,
    is_left: bool,
) -> Option<ChildEntry> {
    let mut carry: Option<(ChildEntry, usize)> = leaf.map(|e| (e, 1));
    let mut child_h = start_child_h;
    while let Some(mut level_children) = levels.pop() {
        if !level_children.is_empty() {
            if let Some((c, ch)) = carry {
                if is_left {
                    let last = level_children.pop().expect("non-empty level_children");
                    let (first, second) = join_at_height(last, c, child_h, ch, None);
                    level_children.push(first);
                    level_children.extend(second);
                } else {
                    let (first, second) =
                        join_at_height(c, level_children[0].clone(), ch, child_h, None);
                    level_children[0] = first;
                    if let Some(second) = second {
                        level_children.insert(1, second);
                    }
                }
            }
            let (e, h) = if level_children.len() == 1 {
                (level_children.pop().expect("len == 1"), child_h)
            } else {
                (
                    ChildEntry::new(SliceNode::Internal(level_children)),
                    child_h + 1,
                )
            };
            carry = Some((e, h));
        }
        child_h += 1;
    }
    carry.map(|(e, _)| e)
}

#[must_use]
pub(crate) fn split_at(
    root: Option<ChildEntry>,
    pos: usize,
) -> (Option<ChildEntry>, Option<ChildEntry>) {
    let Some(entry) = root else {
        return (None, None);
    };
    if pos == 0 {
        return (None, Some(entry));
    }
    if pos >= entry.summary.bytes {
        return (Some(entry), None);
    }

    let mut cur = entry;
    let mut rem = pos;
    let mut left_levels: Vec<Vec<ChildEntry>> = Vec::new();
    let mut right_levels: Vec<Vec<ChildEntry>> = Vec::new();
    let mut left_leaf: Option<ChildEntry> = None;
    let mut right_leaf: Option<ChildEntry> = None;
    let mut start_child_h = 1usize;

    loop {
        match cur.node.as_ref() {
            SliceNode::Leaf(slices) => {
                let mut acc = 0usize;
                for (idx, slice) in slices.iter().enumerate() {
                    let len = slice.len();
                    if rem == acc {
                        // Exact child boundaries stop before descent, so rem > 0 here.
                        left_leaf = Some(ChildEntry::new(SliceNode::Leaf(slices[..idx].to_vec())));
                        right_leaf = Some(ChildEntry::new(SliceNode::Leaf(slices[idx..].to_vec())));
                        break;
                    }
                    if rem < acc + len {
                        let (ls, rs) = split_byte_slice(slice, rem - acc);
                        let mut left = slices[..idx].to_vec();
                        left.push(ls);
                        let mut right = Vec::with_capacity(slices.len() - idx);
                        right.push(rs);
                        right.extend_from_slice(&slices[idx + 1..]);
                        left_leaf = Some(ChildEntry::new(SliceNode::Leaf(left)));
                        right_leaf = Some(ChildEntry::new(SliceNode::Leaf(right)));
                        break;
                    }
                    acc += len;
                }
                break;
            }
            SliceNode::Internal(children) => {
                let mut acc = 0usize;
                let mut next_child = None;
                for (idx, child) in children.iter().enumerate() {
                    if rem == acc {
                        left_levels.push(children[..idx].to_vec());
                        right_levels.push(children[idx..].to_vec());
                        start_child_h = edge_slice(child, false).1;
                        break;
                    }
                    if rem < acc + child.summary.bytes {
                        left_levels.push(children[..idx].to_vec());
                        right_levels.push(children[idx + 1..].to_vec());
                        rem -= acc;
                        next_child = Some(child.clone());
                        break;
                    }
                    acc += child.summary.bytes;
                }
                match next_child {
                    Some(c) => cur = c,
                    None => break,
                }
            }
        }
    }

    (
        assemble_split_side(left_levels, left_leaf, start_child_h, true),
        assemble_split_side(right_levels, right_leaf, start_child_h, false),
    )
}

pub(super) enum InPlaceEdit {
    Fallback,
    Applied { inverse_root: Option<ChildEntry> },
}

pub(crate) fn try_edit_in_place(
    entry: &mut ChildEntry,
    offset: usize,
    delete_len: usize,
    insert: &[u8],
) -> InPlaceEdit {
    fn mutate_item<T, R>(
        items: &mut [T],
        mut offset: usize,
        inclusive_end: bool,
        item_len: impl Fn(&T) -> usize,
        edit: impl FnOnce(&mut T, usize) -> Option<R>,
    ) -> Option<R> {
        for item in items {
            let len = item_len(item);
            if offset < len || (inclusive_end && offset == len) {
                return edit(item, offset);
            }
            offset -= len;
        }
        None
    }

    // An edit returning None must leave its slice unchanged.
    fn mutate_slice<R>(
        entry: &mut ChildEntry,
        offset: usize,
        inclusive_end: bool,
        edit: impl FnOnce(&mut ByteSlice, usize) -> Option<R>,
    ) -> Option<R> {
        let node = Arc::get_mut(&mut entry.node)?;
        let out = match node {
            SliceNode::Internal(children) => mutate_item(
                children,
                offset,
                inclusive_end,
                |child| child.summary.bytes,
                |child, local| mutate_slice(child, local, inclusive_end, edit),
            ),
            SliceNode::Leaf(slices) => {
                mutate_item(slices, offset, inclusive_end, ByteSlice::len, edit)
            }
        }?;
        entry.summary = node.summary();
        Some(out)
    }

    if delete_len == 0 && insert.len() <= 1024 {
        mutate_slice(entry, offset, true, |slice, local| {
            if local == slice.len()
                && usize::from(slice.end) + insert.len() <= MAX_SLICE_BYTES
                && let Some(buf) = Arc::get_mut(&mut slice.buf)
            {
                buf.truncate(usize::from(slice.end));
                buf.extend_from_slice(insert);
                slice.end += u16::try_from(insert.len()).expect("slice end fits in u16");
                slice.line_breaks += u16::try_from(count_line_breaks(insert))
                    .expect("insert line breaks fit in u16");
                Some(())
            } else {
                None
            }
        })
        .map_or(InPlaceEdit::Fallback, |()| InPlaceEdit::Applied {
            inverse_root: None,
        })
    } else if delete_len > 0 && delete_len <= 1024 && insert.is_empty() {
        mutate_slice(entry, offset, false, |slice, local_start| {
            let len = slice.len();
            let local_end = local_start + delete_len;
            if local_end > len || delete_len >= len || (local_end != len && local_start != 0) {
                return None;
            }
            let start = usize::from(slice.start);
            let deleted = ByteSlice::try_copy(&slice.buf[start + local_start..start + local_end])
                .expect("cannot allocate deleted slice");
            let removed_breaks = deleted.line_breaks;
            let inverse = ChildEntry::new(SliceNode::Leaf(vec![deleted]));
            let delta = u16::try_from(delete_len).expect("delete_len fits in u16");
            if local_end == len {
                slice.end -= delta;
                if let Some(buf) = Arc::get_mut(&mut slice.buf) {
                    buf.truncate(usize::from(slice.end));
                }
            } else {
                slice.start += delta;
            }
            slice.line_breaks -= removed_breaks;
            Some(inverse)
        })
        .map_or(InPlaceEdit::Fallback, |inverse| InPlaceEdit::Applied {
            inverse_root: Some(inverse),
        })
    } else {
        InPlaceEdit::Fallback
    }
}

pub(crate) fn descend_to_byte(root: &ChildEntry, offset: usize) -> (&[u8], usize, usize) {
    let mut cur = root;
    let mut rem = offset;
    let mut base = 0usize;
    let mut metric_acc = 0usize;
    loop {
        match cur.node.as_ref() {
            SliceNode::Internal(children) => {
                for child in children {
                    if rem < child.summary.bytes {
                        cur = child;
                        break;
                    }
                    rem -= child.summary.bytes;
                    base += child.summary.bytes;
                    metric_acc += child.summary.line_breaks;
                }
            }
            SliceNode::Leaf(slices) => {
                for slice in slices {
                    let len = slice.len();
                    if rem < len {
                        return (slice.bytes(), base, metric_acc);
                    }
                    rem -= len;
                    base += len;
                    metric_acc += usize::from(slice.line_breaks);
                }
                unreachable!("offset < total_bytes");
            }
        }
    }
}

pub(crate) fn line_to_byte(root: &ChildEntry, pos: usize) -> usize {
    debug_assert!(pos > 0);
    let mut cur = root;
    let mut rem = pos;
    let mut byte_acc = 0usize;
    loop {
        match cur.node.as_ref() {
            SliceNode::Internal(children) => {
                for child in children {
                    let cm = child.summary.line_breaks;
                    if rem <= cm {
                        cur = child;
                        break;
                    }
                    rem -= cm;
                    byte_acc += child.summary.bytes;
                }
            }
            SliceNode::Leaf(slices) => {
                for slice in slices {
                    let sm = usize::from(slice.line_breaks);
                    if rem <= sm {
                        let newline = memchr_iter(b'\n', slice.bytes())
                            .nth(rem - 1)
                            .expect("D-03 line break count must match slice bytes");
                        return byte_acc + newline + 1;
                    }
                    rem -= sm;
                    byte_acc += slice.len();
                }
                unreachable!("line_breaks invariant guarantees match");
            }
        }
    }
}

fn visit_dir_items<const REV: bool, T, B>(
    items: &[T],
    base: usize,
    total_bytes: usize,
    range: &Range<usize>,
    item_len: impl Fn(&T) -> usize,
    mut visit: impl FnMut(&T, usize, usize) -> ControlFlow<B>,
) -> ControlFlow<B> {
    let mut cursor = if REV { base + total_bytes } else { base };
    for i in 0..items.len() {
        let item = if REV {
            &items[items.len() - 1 - i]
        } else {
            &items[i]
        };
        let len = item_len(item);
        let (item_start, item_end) = if REV {
            (cursor - len, cursor)
        } else {
            (cursor, cursor + len)
        };
        if item_end > range.start && item_start < range.end {
            visit(item, item_start, item_end)?;
        }
        cursor = if REV { item_start } else { item_end };
        if if REV {
            cursor <= range.start
        } else {
            cursor >= range.end
        } {
            break;
        }
    }
    ControlFlow::Continue(())
}

pub(super) fn visit_slices<const REV: bool, B, F: FnMut(&[u8]) -> ControlFlow<B>>(
    entry: &ChildEntry,
    base: usize,
    range: &Range<usize>,
    f: &mut F,
) -> ControlFlow<B> {
    match entry.node.as_ref() {
        SliceNode::Internal(children) => visit_dir_items::<REV, _, B>(
            children,
            base,
            entry.summary.bytes,
            range,
            |c| c.summary.bytes,
            |child, child_start, _| visit_slices::<REV, B, F>(child, child_start, range, f),
        ),
        SliceNode::Leaf(slices) => visit_dir_items::<REV, _, B>(
            slices,
            base,
            entry.summary.bytes,
            range,
            ByteSlice::len,
            |slice, slice_start, slice_end| {
                let lo = range.start.saturating_sub(slice_start);
                let hi = (range.end - slice_start).min(slice_end - slice_start);
                f(&slice.bytes()[lo..hi])
            },
        ),
    }
}

pub(crate) fn check_entry(entry: &ChildEntry, is_root: bool) -> usize {
    let min_fanout = if is_root { 1 } else { MIN_FANOUT };
    // Recount independently of the summary used to construct and edit nodes.
    let mut expected = Summary {
        bytes: 0,
        backing_bytes: 0,
        line_breaks: 0,
    };
    let depth = match entry.node.as_ref() {
        SliceNode::Leaf(slices) => {
            assert!((min_fanout..=MAX_FANOUT).contains(&slices.len()));
            for slice in slices {
                let len = slice.len();
                assert!(len > 0);
                assert!(len <= MAX_SLICE_BYTES);
                let line_breaks = count_line_breaks(slice.bytes());
                assert_eq!(usize::from(slice.line_breaks), line_breaks);
                expected.bytes += len;
                expected.backing_bytes = expected.backing_bytes.saturating_add(slice.buf.len());
                expected.line_breaks += line_breaks;
            }
            1
        }
        SliceNode::Internal(children) => {
            let min_internal = if is_root { 2 } else { MIN_FANOUT };
            assert!((min_internal..=MAX_FANOUT).contains(&children.len()));
            let mut expected_depth = None;
            for child in children {
                let d = check_entry(child, false);
                match expected_depth {
                    None => expected_depth = Some(d),
                    Some(ed) => assert_eq!(d, ed, "D-02 uniform leaf depth violated"),
                }
                expected.bytes += child.summary.bytes;
                expected.backing_bytes = expected
                    .backing_bytes
                    .saturating_add(child.summary.backing_bytes);
                expected.line_breaks += child.summary.line_breaks;
            }
            expected_depth.expect("non-empty internal") + 1
        }
    };
    assert_eq!(entry.summary, expected);
    depth
}

struct EqCursor<'a> {
    ancestors: Vec<(&'a [ChildEntry], usize)>,
    leaf: Option<(&'a [ByteSlice], usize, usize)>,
}

impl<'a> EqCursor<'a> {
    fn new(entry: &'a ChildEntry) -> Self {
        let mut cursor = Self {
            ancestors: Vec::new(),
            leaf: None,
        };
        cursor.push_leftmost(entry);
        cursor
    }

    fn push_leftmost(&mut self, mut cur: &'a ChildEntry) {
        loop {
            match cur.node.as_ref() {
                SliceNode::Internal(children) => {
                    self.ancestors.push((children, 0));
                    cur = &children[0];
                }
                SliceNode::Leaf(slices) => {
                    self.leaf = Some((slices, 0, 0));
                    return;
                }
            }
        }
    }

    fn advance_internal_past(&mut self) {
        while let Some((children, idx)) = self.ancestors.last_mut() {
            *idx += 1;
            if let Some(next) = children.get(*idx) {
                self.push_leftmost(next);
                return;
            }
            self.ancestors.pop();
        }
        self.leaf = None;
    }

    fn advance(&mut self, bytes_consumed: usize) {
        let Some((slices, idx, in_slice)) = &mut self.leaf else {
            return;
        };
        *in_slice += bytes_consumed;
        if *in_slice < slices[*idx].len() {
            return;
        }
        *idx += 1;
        *in_slice = 0;
        if *idx < slices.len() {
            return;
        }
        self.advance_internal_past();
    }

    // Both cursors have consumed the same number of bytes. Walk up from the leaf
    // while both are still at the start of the candidate subtree and skip any shared node.
    fn try_skip_shared(&mut self, other: &mut Self) -> bool {
        let (Some((_, 0, 0)), Some((_, 0, 0))) = (self.leaf, other.leaf) else {
            return false;
        };
        let mut skip = None;
        for (depth, ((ca, ia), (cb, ib))) in self
            .ancestors
            .iter()
            .rev()
            .zip(other.ancestors.iter().rev())
            .enumerate()
        {
            if ca[*ia].ptr_eq(&cb[*ib]) {
                skip = Some(depth);
            }
            if *ia != 0 || *ib != 0 {
                break;
            }
        }
        let Some(skip) = skip else {
            return false;
        };
        self.ancestors.truncate(self.ancestors.len() - skip);
        other.ancestors.truncate(other.ancestors.len() - skip);
        self.advance_internal_past();
        other.advance_internal_past();
        true
    }
}

pub(crate) fn entries_eq(a: &ChildEntry, b: &ChildEntry) -> bool {
    let mut ca = EqCursor::new(a);
    let mut cb = EqCursor::new(b);

    loop {
        let (Some((la, ia, oa)), Some((lb, ib, ob))) = (ca.leaf, cb.leaf) else {
            return ca.leaf.is_none() && cb.leaf.is_none();
        };
        if ca.try_skip_shared(&mut cb) {
            continue;
        }
        let slice_a = &la[ia];
        let slice_b = &lb[ib];
        let rem_a = slice_a.len() - oa;
        let rem_b = slice_b.len() - ob;
        let take = rem_a.min(rem_b);
        if slice_a.bytes()[oa..oa + take] != slice_b.bytes()[ob..ob + take] {
            return false;
        }
        ca.advance(take);
        cb.advance(take);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repeated_slice(count: usize, byte: u8) -> ChildEntry {
        let slice = ByteSlice::new(Arc::new(vec![byte]), 0..1, u16::from(byte == b'\n'));
        try_from_slices(vec![slice; count]).unwrap().unwrap()
    }

    #[test]
    fn refused_in_place_edits_keep_the_original_tree() {
        let slice = ByteSlice::new(Arc::new(b"x\n".to_vec()), 0..2, 1);
        let make_root = || {
            try_from_slices(vec![slice.clone(); MAX_FANOUT + 1])
                .unwrap()
                .unwrap()
        };
        let original = make_root();
        let mut root = make_root();
        assert!(matches!(
            try_edit_in_place(&mut root, 1, 0, b"z"),
            InPlaceEdit::Fallback
        ));
        assert!(matches!(
            try_edit_in_place(&mut root, 1, 2, b""),
            InPlaceEdit::Fallback
        ));
        assert_eq!(check_entry(&root, true), 2);
        assert!(entries_eq(&root, &original));
    }

    #[test]
    fn in_place_edits_choose_the_correct_side_of_a_child_boundary() {
        let slices = (0..=MAX_FANOUT)
            .map(|_| ByteSlice::new(Arc::new(b"x\n".to_vec()), 0..2, 1))
            .collect();
        let mut root = try_from_slices(slices).unwrap().unwrap();
        let SliceNode::Internal(children) = root.node.as_ref() else {
            panic!("expected internal root");
        };
        let boundary = children[0].summary.bytes;

        assert!(matches!(
            try_edit_in_place(&mut root, boundary, 0, b"z"),
            InPlaceEdit::Applied { inverse_root: None }
        ));
        let (slice, base, _) = descend_to_byte(&root, boundary);
        assert_eq!((slice, base), (&b"x\nz"[..], boundary - 2));
        let InPlaceEdit::Applied {
            inverse_root: Some(deleted),
        } = try_edit_in_place(&mut root, boundary + 1, 1, b"")
        else {
            panic!("expected an in-place deletion with an inverse root");
        };
        let (slice, base, _) = descend_to_byte(&deleted, 0);
        assert_eq!((slice, base), (&b"x"[..], 0));
        check_entry(&deleted, true);
        let (slice, base, _) = descend_to_byte(&root, boundary + 1);
        assert_eq!((slice, base), (&b"\n"[..], boundary + 1));
        check_entry(&root, true);
    }

    #[test]
    fn join_and_split_across_confirmed_heights() {
        let height_three = MAX_FANOUT.pow(2) + 1;
        let height_four = MAX_FANOUT.pow(3) + 1;
        for (left_count, left_height, right_count, right_height) in [
            (1, 1, height_three, 3),
            (height_three, 3, 1, 1),
            (height_three, 3, MAX_FANOUT + 1, 2),
            (height_three, 3, height_three, 3),
            (height_four, 4, height_three, 3),
            (height_four, 4, height_four, 4),
        ] {
            let left = repeated_slice(left_count, b'\n');
            let right = repeated_slice(right_count, b'x');
            assert_eq!(check_entry(&left, true), left_height);
            assert_eq!(check_entry(&right, true), right_height);

            let joined = join(Some(left.clone()), Some(right.clone())).unwrap();
            check_entry(&joined, true);
            assert_eq!(joined.summary.bytes, left_count + right_count);
            assert_eq!(joined.summary.line_breaks, left_count);
            let (seam, base, _) = descend_to_byte(&joined, left_count - 1);
            assert_eq!((seam, base), (&b"\nx"[..], left_count - 1));

            let (split_left, split_right) = split_at(Some(joined), left_count);
            let split_left = split_left.unwrap();
            let split_right = split_right.unwrap();
            check_entry(&split_left, true);
            check_entry(&split_right, true);
            assert!(entries_eq(&split_left, &left));
            assert!(entries_eq(&split_right, &right));
        }
    }

    #[test]
    fn join_reuses_contiguous_backing_above_the_copy_limit() {
        let len = CHUNK_CAP + 1;
        let buf = Arc::new(vec![b'x'; len]);
        let root = ChildEntry::new(SliceNode::Leaf(vec![ByteSlice::new(
            buf.clone(),
            0..len,
            0,
        )]));
        let (left, right) = split_at(Some(root), len / 2);
        let joined = join(left, right).unwrap();
        let (edge, _) = edge_slice(&joined, false);
        assert!(Arc::ptr_eq(&edge.buf, &buf));
        assert_eq!(usize::from(edge.start)..usize::from(edge.end), 0..len);
        check_entry(&joined, true);
    }

    #[test]
    fn equality_skips_a_shared_internal_node_but_still_compares_the_rest() {
        let original = repeated_slice(MAX_FANOUT.pow(2) + 1, b'a');
        let SliceNode::Internal(children) = original.node.as_ref() else {
            panic!("expected internal root");
        };
        let equal = ChildEntry::new(SliceNode::Internal(children.clone()));
        let mut changed_children = children.clone();
        let last = changed_children.last_mut().unwrap();
        *last = repeated_slice(last.summary.bytes, b'b');
        let changed = ChildEntry::new(SliceNode::Internal(changed_children));
        assert_eq!(check_entry(&changed, true), 3);

        let mut a = EqCursor::new(&original);
        let mut b = EqCursor::new(&changed);
        assert!(a.try_skip_shared(&mut b));
        for (cursor, expected_byte) in [(a, b'a'), (b, b'b')] {
            assert_eq!(cursor.ancestors[0].1, children.len() - 1);
            assert!(cursor.ancestors[1..].iter().all(|(_, index)| *index == 0));
            let (slices, 0, 0) = cursor.leaf.unwrap() else {
                panic!("expected the first byte of the unshared subtree");
            };
            assert_eq!(slices[0].bytes(), &[expected_byte]);
        }
        assert!(entries_eq(&original, &equal));
        assert!(!entries_eq(&original, &changed));
    }
}
