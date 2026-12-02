//! Structural B-Tree operations and encapsulated node storage preserving D-02 and D-03.

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::ops::{ControlFlow, Range};
use triomphe::{AllocError, Arc};

use crate::utf8::floor_in_slice;
use memchr::memchr_iter;

use crate::{CHUNK_CAP, MAX_SLICE_BYTES};

fn count_line_breaks(bytes: &[u8]) -> usize {
    memchr_iter(b'\n', bytes).count()
}

fn split_line_breaks(total: usize, left: &[u8], right: &[u8]) -> (usize, usize) {
    if left.len() <= right.len() {
        let l = count_line_breaks(left);
        (l, total - l)
    } else {
        let r = count_line_breaks(right);
        (total - r, r)
    }
}

fn line_break_to_byte(slice: &[u8], line_idx: usize) -> usize {
    if line_idx == 0 {
        return 0;
    }
    memchr_iter(b'\n', slice)
        .nth(line_idx - 1)
        .map_or(slice.len(), |pos| pos + 1)
}

/// B-Tree node fanout bounds.
const MAX_FANOUT: usize = 32;
const MIN_FANOUT: usize = MAX_FANOUT / 2;

#[derive(Clone, Debug)]
pub struct ByteSlice {
    buf: Arc<Vec<u8>>,
    line_breaks: usize,
    start: u16,
    end: u16,
}

const _: () = assert!(core::mem::size_of::<ByteSlice>() <= 24);

impl ByteSlice {
    fn new(buf: Arc<Vec<u8>>, range: Range<usize>, line_breaks: usize) -> Self {
        Self {
            buf,
            line_breaks,
            start: u16::try_from(range.start).expect("slice start fits in u16"),
            end: u16::try_from(range.end).expect("slice end fits in u16"),
        }
    }

    fn range(&self) -> Range<usize> {
        usize::from(self.start)..usize::from(self.end)
    }

    fn len(&self) -> usize {
        usize::from(self.end - self.start)
    }

    fn bytes(&self) -> &[u8] {
        &self.buf[self.range()]
    }
}

#[derive(Clone, Debug)]
pub struct ChildEntry {
    node: Arc<SliceNode>,
    bytes: usize,
    backing_bytes: usize,
    line_breaks: usize,
}

impl ChildEntry {
    pub(crate) const fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) const fn backing_bytes(&self) -> usize {
        self.backing_bytes
    }

    pub(crate) const fn line_breaks(&self) -> usize {
        self.line_breaks
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.node, &other.node)
    }
}

#[derive(Clone, Debug)]
enum SliceNode {
    Internal { children: Vec<ChildEntry> },
    Leaf { slices: Vec<ByteSlice> },
}

pub fn try_append_slices(
    mut slices: Vec<ByteSlice>,
    bytes: &[u8],
) -> Result<Vec<ByteSlice>, AllocError> {
    let mut start = 0;
    while start < bytes.len() {
        let max_end = (start + MAX_SLICE_BYTES).min(bytes.len());
        let end = if max_end == bytes.len() {
            max_end
        } else {
            let local_end = floor_in_slice(&bytes[start..], max_end - start);
            // A single Unit is at most 4 bytes and MAX_SLICE_BYTES >= 4, so local_end > 0.
            start + local_end.max(1)
        };
        let chunk = &bytes[start..end];
        slices.try_reserve(1).map_err(|_| AllocError)?;
        let mut v = Vec::new();
        let cap = if chunk.len() < CHUNK_CAP {
            (chunk.len() + 128).min(MAX_SLICE_BYTES)
        } else {
            chunk.len()
        };
        v.try_reserve_exact(cap).map_err(|_| AllocError)?;
        v.extend_from_slice(chunk);
        let buf = Arc::try_new(v)?;
        let line_breaks = count_line_breaks(chunk);
        slices.push(ByteSlice::new(buf, 0..chunk.len(), line_breaks));
        start = end;
    }
    Ok(slices)
}

fn try_summarize_node<T>(
    items: Vec<T>,
    metrics: impl Fn(&T) -> (usize, usize, usize),
    wrap: impl FnOnce(Vec<T>) -> SliceNode,
) -> Result<ChildEntry, AllocError> {
    let (bytes, backing_bytes, line_breaks) = recompute_summary(&items, metrics);
    Ok(ChildEntry {
        node: Arc::try_new(wrap(items))?,
        bytes,
        backing_bytes,
        line_breaks,
    })
}

fn try_summarize_leaf(slices: Vec<ByteSlice>) -> Result<ChildEntry, AllocError> {
    try_summarize_node(
        slices,
        |s| (s.len(), s.buf.len(), s.line_breaks),
        |slices| SliceNode::Leaf { slices },
    )
}

fn try_summarize_internal(children: Vec<ChildEntry>) -> Result<ChildEntry, AllocError> {
    try_summarize_node(
        children,
        |c| (c.bytes, c.backing_bytes, c.line_breaks),
        |children| SliceNode::Internal { children },
    )
}

#[must_use]
pub fn summarize_leaf(slices: Vec<ByteSlice>) -> ChildEntry {
    try_summarize_leaf(slices).expect("cannot allocate document leaf")
}

#[must_use]
pub fn summarize_internal(children: Vec<ChildEntry>) -> ChildEntry {
    try_summarize_internal(children).expect("cannot allocate document node")
}

#[must_use]
pub fn entry_height(entry: &ChildEntry) -> usize {
    let mut cur = entry;
    let mut h = 1;
    while let SliceNode::Internal { children } = cur.node.as_ref() {
        h += 1;
        cur = &children[0];
    }
    h
}

fn try_pack_level<T>(
    items: Vec<T>,
    summarize: impl Fn(Vec<T>) -> Result<ChildEntry, AllocError>,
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
        level.push(summarize(group)?);
    }
    Ok(level)
}

pub fn try_from_slices(slices: Vec<ByteSlice>) -> Result<Option<ChildEntry>, AllocError> {
    let mut level = try_pack_level(slices, try_summarize_leaf)?;
    while level.len() > 1 {
        level = try_pack_level(level, try_summarize_internal)?;
    }
    Ok(level.pop())
}

fn from_children_list(mut children: Vec<ChildEntry>) -> Option<ChildEntry> {
    match children.len() {
        0 => None,
        1 => children.pop(),
        _ => Some(summarize_internal(children)),
    }
}

fn non_empty_leaf(slices: Vec<ByteSlice>) -> Option<ChildEntry> {
    if slices.is_empty() {
        None
    } else {
        Some(summarize_leaf(slices))
    }
}

fn can_merge_slices(a: &ByteSlice, b: &ByteSlice) -> bool {
    let combined = a.len() + b.len();
    (Arc::ptr_eq(&a.buf, &b.buf) && a.end == b.start && combined <= MAX_SLICE_BYTES)
        || combined <= CHUNK_CAP
}

fn merge_two_slices(a: ByteSlice, b: &ByteSlice) -> ByteSlice {
    let combined = a.len() + b.len();
    if Arc::ptr_eq(&a.buf, &b.buf) && a.end == b.start && combined <= MAX_SLICE_BYTES {
        return ByteSlice {
            buf: a.buf,
            line_breaks: a.line_breaks + b.line_breaks,
            start: a.start,
            end: b.end,
        };
    }
    let mut buf = Vec::with_capacity(combined);
    buf.extend_from_slice(a.bytes());
    buf.extend_from_slice(b.bytes());
    ByteSlice::new(Arc::new(buf), 0..combined, a.line_breaks + b.line_breaks)
}

fn edge_slice(entry: &ChildEntry, from_right: bool) -> &ByteSlice {
    let mut cur = entry;
    loop {
        match cur.node.as_ref() {
            SliceNode::Leaf { slices } => {
                return if from_right {
                    slices.last().expect("non-empty leaf")
                } else {
                    &slices[0]
                };
            }
            SliceNode::Internal { children } => {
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
    summarize: impl Fn(Vec<T>) -> ChildEntry,
) -> Vec<ChildEntry> {
    if items.len() <= MAX_FANOUT {
        vec![summarize(items)]
    } else {
        let mid = items.len() / 2;
        let right = items.split_off(mid);
        vec![summarize(items), summarize(right)]
    }
}

fn join_at_height<const MERGE_EDGE: bool>(
    l: ChildEntry,
    r: ChildEntry,
    hl: usize,
    hr: usize,
) -> Vec<ChildEntry> {
    match hl.cmp(&hr) {
        Ordering::Equal => match (l.node.as_ref(), r.node.as_ref()) {
            (SliceNode::Leaf { slices: ls }, SliceNode::Leaf { slices: rs }) => {
                let mut all = Vec::with_capacity(ls.len() + rs.len());
                if MERGE_EDGE {
                    let (last, left) = ls.split_last().expect("non-empty leaf");
                    let (first, right) = rs.split_first().expect("non-empty leaf");
                    all.extend_from_slice(left);
                    all.push(merge_two_slices(last.clone(), first));
                    all.extend_from_slice(right);
                } else {
                    all.extend_from_slice(ls);
                    all.extend_from_slice(rs);
                }
                split_or_single(all, summarize_leaf)
            }
            (SliceNode::Internal { children: lc }, SliceNode::Internal { children: rc }) => {
                let mut all = Vec::with_capacity(lc.len() + rc.len());
                if MERGE_EDGE {
                    let (last, left) = lc.split_last().expect("non-empty internal");
                    let (first, right) = rc.split_first().expect("non-empty internal");
                    all.extend_from_slice(left);
                    all.extend(join_at_height::<true>(
                        last.clone(),
                        first.clone(),
                        hl - 1,
                        hr - 1,
                    ));
                    all.extend_from_slice(right);
                } else {
                    all.extend_from_slice(lc);
                    all.extend_from_slice(rc);
                }
                split_or_single(all, summarize_internal)
            }
            _ => unreachable!("hl == hr guarantees matching node variants"),
        },
        Ordering::Greater => {
            let SliceNode::Internal { children } = l.node.as_ref() else {
                unreachable!("hl > hr guarantees internal node");
            };
            let mut all = children.clone();
            let last = all.pop().expect("non-empty internal");
            all.extend(join_at_height::<MERGE_EDGE>(last, r, hl - 1, hr));
            split_or_single(all, summarize_internal)
        }
        Ordering::Less => {
            let SliceNode::Internal { children } = r.node.as_ref() else {
                unreachable!("hl < hr guarantees internal node");
            };
            let (first, rest) = children.split_first().expect("non-empty internal");
            let mid = join_at_height::<MERGE_EDGE>(l, first.clone(), hl, hr - 1);
            let mut all = Vec::with_capacity(mid.len() + rest.len());
            all.extend(mid);
            all.extend_from_slice(rest);
            split_or_single(all, summarize_internal)
        }
    }
}

#[must_use]
pub fn join(left: Option<ChildEntry>, right: Option<ChildEntry>) -> Option<ChildEntry> {
    let (l, r) = match (left, right) {
        (Some(l), Some(r)) => (l, r),
        (l, None) => return l,
        (None, r) => return r,
    };
    let hl = entry_height(&l);
    let hr = entry_height(&r);
    let entries = if can_merge_slices(edge_slice(&l, true), edge_slice(&r, false)) {
        // The seam loses at most one item at each level. Once either side is a
        // non-root, its fanout plus the other side's >= 1 items covers that loss.
        join_at_height::<true>(l, r, hl, hr)
    } else {
        join_at_height::<false>(l, r, hl, hr)
    };
    from_children_list(entries)
}

fn split_byte_slice(slice: &ByteSlice, local: usize) -> (ByteSlice, ByteSlice) {
    let start = usize::from(slice.start);
    let end = usize::from(slice.end);
    let split_pt = start + local;
    let left_range = start..split_pt;
    let right_range = split_pt..end;
    let (ls, rs) = split_line_breaks(
        slice.line_breaks,
        &slice.buf[left_range.clone()],
        &slice.buf[right_range.clone()],
    );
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
            carry = match carry {
                None => {
                    let len = level_children.len();
                    from_children_list(level_children).map(|e| {
                        let h = if len == 1 { child_h } else { child_h + 1 };
                        (e, h)
                    })
                }
                Some((c, ch)) => {
                    let combined = if is_left {
                        let last = level_children.pop().expect("non-empty level_children");
                        let joined = join_at_height::<false>(last, c, child_h, ch);
                        level_children.extend(joined);
                        level_children
                    } else {
                        let first = level_children.remove(0);
                        let mut joined = join_at_height::<false>(c, first, ch, child_h);
                        joined.extend(level_children);
                        joined
                    };
                    let len = combined.len();
                    let e = from_children_list(combined).expect("non-empty combined");
                    let h = if len == 1 { child_h } else { child_h + 1 };
                    Some((e, h))
                }
            };
        }
        child_h += 1;
    }
    carry.map(|(e, _)| e)
}

#[must_use]
pub fn split_at(root: Option<ChildEntry>, pos: usize) -> (Option<ChildEntry>, Option<ChildEntry>) {
    let Some(entry) = root else {
        return (None, None);
    };
    if pos == 0 {
        return (None, Some(entry));
    }
    if pos >= entry.bytes {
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
            SliceNode::Leaf { slices } => {
                let mut acc = 0usize;
                for (idx, slice) in slices.iter().enumerate() {
                    let len = slice.len();
                    if rem == acc {
                        left_leaf = non_empty_leaf(slices[..idx].to_vec());
                        right_leaf = non_empty_leaf(slices[idx..].to_vec());
                        break;
                    }
                    if rem < acc + len {
                        let (ls, rs) = split_byte_slice(slice, rem - acc);
                        let mut left = slices[..idx].to_vec();
                        left.push(ls);
                        let mut right = Vec::with_capacity(slices.len() - idx);
                        right.push(rs);
                        right.extend_from_slice(&slices[idx + 1..]);
                        left_leaf = non_empty_leaf(left);
                        right_leaf = non_empty_leaf(right);
                        break;
                    }
                    acc += len;
                }
                break;
            }
            SliceNode::Internal { children } => {
                let mut acc = 0usize;
                let mut next_child = None;
                for (idx, child) in children.iter().enumerate() {
                    if rem == acc {
                        left_levels.push(children[..idx].to_vec());
                        right_levels.push(children[idx..].to_vec());
                        start_child_h = entry_height(child);
                        break;
                    }
                    if rem < acc + child.bytes {
                        left_levels.push(children[..idx].to_vec());
                        right_levels.push(children[idx + 1..].to_vec());
                        rem -= acc;
                        next_child = Some(child.clone());
                        break;
                    }
                    acc += child.bytes;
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

fn recompute_summary<T>(
    items: &[T],
    metrics: impl Fn(&T) -> (usize, usize, usize),
) -> (usize, usize, usize) {
    let mut bytes = 0usize;
    let mut backing_bytes = 0usize;
    let mut line_breaks = 0usize;
    for item in items {
        let (b, bb, s) = metrics(item);
        bytes += b;
        backing_bytes = backing_bytes.saturating_add(bb);
        line_breaks += s;
    }
    (bytes, backing_bytes, line_breaks)
}

fn mutate_vec_item<T, R>(
    mut items: Vec<T>,
    offset: usize,
    inclusive_end: bool,
    item_len: impl Fn(&T) -> usize,
    f: impl FnOnce(T, usize) -> Result<(T, R), T>,
) -> Result<(Vec<T>, R), Vec<T>> {
    let mut acc = 0usize;
    let Some(target_idx) = items.iter().position(|item| {
        let len = item_len(item);
        let hit = if inclusive_end {
            offset <= acc + len
        } else {
            offset < acc + len
        };
        if !hit {
            acc += len;
        }
        hit
    }) else {
        return Err(items);
    };
    let item = items.remove(target_idx);
    match f(item, offset - acc) {
        Ok((updated, out)) => {
            items.insert(target_idx, updated);
            Ok((items, out))
        }
        Err(orig) => {
            items.insert(target_idx, orig);
            Err(items)
        }
    }
}

fn mutate_internal_child<R>(
    mut entry: ChildEntry,
    offset: usize,
    inclusive_end: bool,
    f: impl FnOnce(ChildEntry, usize) -> Result<(ChildEntry, R), ChildEntry>,
) -> Result<(ChildEntry, R), ChildEntry> {
    let Some(SliceNode::Internal { children }) = Arc::get_mut(&mut entry.node) else {
        return Err(entry);
    };
    let taken = core::mem::take(children);
    match mutate_vec_item(taken, offset, inclusive_end, |c| c.bytes, f) {
        Ok((updated, out)) => {
            *children = updated;
            let (total_bytes, total_backing, total_breaks) =
                recompute_summary(children, |c| (c.bytes, c.backing_bytes, c.line_breaks));
            entry.bytes = total_bytes;
            entry.backing_bytes = total_backing;
            entry.line_breaks = total_breaks;
            Ok((entry, out))
        }
        Err(orig) => {
            *children = orig;
            Err(entry)
        }
    }
}

fn with_refreshed_leaf_entry(mut entry: ChildEntry) -> ChildEntry {
    if let SliceNode::Leaf { slices } = entry.node.as_ref() {
        let (total_bytes, total_backing, total_breaks) =
            recompute_summary(slices, |s| (s.len(), s.buf.len(), s.line_breaks));
        entry.bytes = total_bytes;
        entry.backing_bytes = total_backing;
        entry.line_breaks = total_breaks;
    }
    entry
}

fn mutate_leaf_slice<R>(
    mut entry: ChildEntry,
    offset: usize,
    inclusive_end: bool,
    f: impl FnOnce(ByteSlice, usize) -> Result<(ByteSlice, R), ByteSlice>,
) -> Result<(ChildEntry, R), ChildEntry> {
    let Some(SliceNode::Leaf { slices }) = Arc::get_mut(&mut entry.node) else {
        return Err(entry);
    };
    let taken = core::mem::take(slices);
    match mutate_vec_item(taken, offset, inclusive_end, ByteSlice::len, f) {
        Ok((updated, out)) => {
            *slices = updated;
            Ok((with_refreshed_leaf_entry(entry), out))
        }
        Err(orig) => {
            *slices = orig;
            Err(entry)
        }
    }
}

pub fn try_insert_in_place(
    entry: ChildEntry,
    offset: usize,
    bytes: &[u8],
) -> Result<ChildEntry, ChildEntry> {
    if matches!(entry.node.as_ref(), SliceNode::Internal { .. }) {
        return mutate_internal_child(entry, offset, true, |child, local_off| {
            try_insert_in_place(child, local_off, bytes).map(|updated| (updated, ()))
        })
        .map(|(updated, ())| updated);
    }
    mutate_leaf_slice(entry, offset, true, |mut slice, local| {
        if local == slice.len()
            && usize::from(slice.end) + bytes.len() <= MAX_SLICE_BYTES
            && let Some(buf) = Arc::get_mut(&mut slice.buf)
        {
            buf.truncate(usize::from(slice.end));
            buf.extend_from_slice(bytes);
            slice.end += u16::try_from(bytes.len()).expect("slice end fits in u16");
            slice.line_breaks += count_line_breaks(bytes);
            Ok((slice, ()))
        } else {
            Err(slice)
        }
    })
    .map(|(updated, ())| updated)
}

pub fn try_delete_in_place(
    entry: ChildEntry,
    offset: usize,
    delete_len: usize,
) -> Result<(ChildEntry, Vec<u8>), ChildEntry> {
    if matches!(entry.node.as_ref(), SliceNode::Internal { .. }) {
        return mutate_internal_child(entry, offset, false, |child, local_off| {
            try_delete_in_place(child, local_off, delete_len)
        });
    }
    mutate_leaf_slice(entry, offset, false, |mut slice, local_start| {
        let len = slice.len();
        let local_end = local_start + delete_len;
        if local_end <= len && delete_len < len && (local_end == len || local_start == 0) {
            let start = usize::from(slice.start);
            let end = usize::from(slice.end);
            let abs_start = start + local_start;
            let abs_end = start + local_end;
            let deleted = slice.buf[abs_start..abs_end].to_vec();
            let delta = u16::try_from(delete_len).expect("delete_len fits in u16");
            if local_end == len {
                let kept_range = start..abs_start;
                let (kept_s, _) =
                    split_line_breaks(slice.line_breaks, &slice.buf[kept_range], &deleted);
                slice.end -= delta;
                if let Some(buf) = Arc::get_mut(&mut slice.buf) {
                    buf.truncate(usize::from(slice.end));
                }
                slice.line_breaks = kept_s;
            } else {
                let kept_range = abs_end..end;
                let (_, kept_s) =
                    split_line_breaks(slice.line_breaks, &deleted, &slice.buf[kept_range]);
                slice.start += delta;
                slice.line_breaks = kept_s;
            }
            Ok((slice, deleted))
        } else {
            Err(slice)
        }
    })
}

fn descend_to_byte(root: &ChildEntry, offset: usize) -> (&ByteSlice, usize, usize) {
    let mut cur = root;
    let mut rem = offset;
    let mut base = 0usize;
    let mut metric_acc = 0usize;
    loop {
        match cur.node.as_ref() {
            SliceNode::Internal { children } => {
                for child in children {
                    if rem < child.bytes {
                        cur = child;
                        break;
                    }
                    rem -= child.bytes;
                    base += child.bytes;
                    metric_acc += child.line_breaks;
                }
            }
            SliceNode::Leaf { slices } => {
                for slice in slices {
                    let len = slice.len();
                    if rem < len {
                        return (slice, base, metric_acc);
                    }
                    rem -= len;
                    base += len;
                    metric_acc += slice.line_breaks;
                }
                unreachable!("offset < total_bytes");
            }
        }
    }
}

pub fn locate_slice_bytes(root: &ChildEntry, offset: usize) -> (&[u8], usize) {
    let (slice, base, _) = descend_to_byte(root, offset);
    (slice.bytes(), base)
}

pub fn line_to_byte(root: &ChildEntry, pos: usize) -> usize {
    let mut cur = root;
    let mut rem = pos;
    let mut byte_acc = 0usize;
    loop {
        match cur.node.as_ref() {
            SliceNode::Internal { children } => {
                for child in children {
                    let cm = child.line_breaks;
                    if rem <= cm {
                        cur = child;
                        break;
                    }
                    rem -= cm;
                    byte_acc += child.bytes;
                }
            }
            SliceNode::Leaf { slices } => {
                for slice in slices {
                    let sm = slice.line_breaks;
                    if rem <= sm {
                        return byte_acc + line_break_to_byte(slice.bytes(), rem);
                    }
                    rem -= sm;
                    byte_acc += slice.len();
                }
                unreachable!("line_breaks invariant guarantees match");
            }
        }
    }
}

pub fn byte_to_line(root: &ChildEntry, offset: usize) -> usize {
    let (slice, slice_start, metric_acc) = descend_to_byte(root, offset);
    metric_acc + count_line_breaks(&slice.bytes()[..offset - slice_start])
}

fn visit_dir_items<const REV: bool, T, B>(
    items: &[T],
    base: usize,
    total_bytes: usize,
    range: &Range<usize>,
    item_len: impl Fn(&T) -> usize,
    mut visit: impl FnMut(&T, usize, usize) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if REV {
        let mut cur_end = base + total_bytes;
        for item in items.iter().rev() {
            let item_start = cur_end - item_len(item);
            if cur_end > range.start && item_start < range.end {
                visit(item, item_start, cur_end)?;
            }
            cur_end = item_start;
            if cur_end <= range.start {
                break;
            }
        }
    } else {
        let mut cur_base = base;
        for item in items {
            let item_end = cur_base + item_len(item);
            if item_end > range.start && cur_base < range.end {
                visit(item, cur_base, item_end)?;
            }
            cur_base = item_end;
            if cur_base >= range.end {
                break;
            }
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
        SliceNode::Internal { children } => visit_dir_items::<REV, _, B>(
            children,
            base,
            entry.bytes,
            range,
            |c| c.bytes,
            |child, child_start, _| visit_slices::<REV, B, F>(child, child_start, range, f),
        ),
        SliceNode::Leaf { slices } => visit_dir_items::<REV, _, B>(
            slices,
            base,
            entry.bytes,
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

fn assert_entry_totals(entry: &ChildEntry, bytes: usize, backing: usize, line_breaks: usize) {
    assert_eq!(entry.bytes, bytes);
    assert_eq!(entry.backing_bytes, backing);
    assert_eq!(entry.line_breaks, line_breaks);
}

pub fn check_entry(entry: &ChildEntry, is_root: bool) -> usize {
    let min_fanout = if is_root { 1 } else { MIN_FANOUT };
    match entry.node.as_ref() {
        SliceNode::Leaf { slices } => {
            assert!((min_fanout..=MAX_FANOUT).contains(&slices.len()));
            let mut sum_bytes = 0usize;
            let mut sum_backing = 0usize;
            let mut sum_breaks = 0usize;
            for slice in slices {
                let len = slice.len();
                assert!(len > 0);
                assert!(len <= MAX_SLICE_BYTES);
                let raw = slice.bytes();
                assert_eq!(slice.line_breaks, count_line_breaks(raw));
                sum_bytes += len;
                sum_backing = sum_backing.saturating_add(slice.buf.len());
                sum_breaks += slice.line_breaks;
            }
            assert_entry_totals(entry, sum_bytes, sum_backing, sum_breaks);
            1
        }
        SliceNode::Internal { children } => {
            let min_internal = if is_root { 2 } else { MIN_FANOUT };
            assert!((min_internal..=MAX_FANOUT).contains(&children.len()));
            let mut expected_depth = None;
            let mut sum_bytes = 0usize;
            let mut sum_backing = 0usize;
            let mut sum_breaks = 0usize;
            for child in children {
                let d = check_entry(child, false);
                match expected_depth {
                    None => expected_depth = Some(d),
                    Some(ed) => assert_eq!(d, ed, "D-02 uniform leaf depth violated"),
                }
                sum_bytes += child.bytes;
                sum_backing = sum_backing.saturating_add(child.backing_bytes);
                sum_breaks += child.line_breaks;
            }
            assert_entry_totals(entry, sum_bytes, sum_backing, sum_breaks);
            expected_depth.expect("non-empty internal") + 1
        }
    }
}

#[derive(Clone, Debug)]
enum CursorFrame<'a> {
    Internal {
        children: &'a [ChildEntry],
        idx: usize,
    },
    Leaf {
        slices: &'a [ByteSlice],
        idx: usize,
        in_slice: usize,
    },
}

fn push_leftmost<'a>(
    mut stack: Vec<CursorFrame<'a>>,
    entry: &'a ChildEntry,
) -> Vec<CursorFrame<'a>> {
    let mut cur = entry;
    loop {
        match cur.node.as_ref() {
            SliceNode::Internal { children } => {
                stack.push(CursorFrame::Internal { children, idx: 0 });
                cur = &children[0];
            }
            SliceNode::Leaf { slices } => {
                stack.push(CursorFrame::Leaf {
                    slices,
                    idx: 0,
                    in_slice: 0,
                });
                return stack;
            }
        }
    }
}

fn advance_internal_past(mut stack: Vec<CursorFrame<'_>>) -> Vec<CursorFrame<'_>> {
    while let Some(CursorFrame::Internal { children, idx }) = stack.last_mut() {
        *idx += 1;
        if let Some(next) = children.get(*idx) {
            return push_leftmost(stack, next);
        }
        stack.pop();
    }
    stack
}

fn advance_eq_cursor(
    mut stack: Vec<CursorFrame<'_>>,
    bytes_consumed: usize,
) -> Vec<CursorFrame<'_>> {
    let Some(CursorFrame::Leaf {
        slices,
        idx,
        in_slice,
        ..
    }) = stack.last_mut()
    else {
        return stack;
    };
    *in_slice += bytes_consumed;
    if *in_slice < slices[*idx].len() {
        return stack;
    }
    *idx += 1;
    *in_slice = 0;
    if *idx < slices.len() {
        return stack;
    }
    stack.pop();
    advance_internal_past(stack)
}

// Both cursors have consumed the same number of bytes. Walk up from the leaf
// while both are still at the start of the candidate subtree.
fn shared_subtree_frames(sa: &[CursorFrame<'_>], sb: &[CursorFrame<'_>]) -> usize {
    let at_leaf_start = |frame: Option<&CursorFrame<'_>>| {
        matches!(
            frame,
            Some(CursorFrame::Leaf {
                idx: 0,
                in_slice: 0,
                ..
            })
        )
    };
    if !at_leaf_start(sa.last()) || !at_leaf_start(sb.last()) {
        return 0;
    }
    let mut frames = 0;
    for (depth, (a, b)) in sa.iter().rev().zip(sb.iter().rev()).enumerate().skip(1) {
        let (
            CursorFrame::Internal {
                children: ca,
                idx: ia,
            },
            CursorFrame::Internal {
                children: cb,
                idx: ib,
            },
        ) = (a, b)
        else {
            break;
        };
        if ca[*ia].ptr_eq(&cb[*ib]) {
            frames = depth;
        }
        if *ia != 0 || *ib != 0 {
            break;
        }
    }
    frames
}

pub fn entries_eq(a: &ChildEntry, b: &ChildEntry) -> bool {
    let mut sa = push_leftmost(Vec::new(), a);
    let mut sb = push_leftmost(Vec::new(), b);

    loop {
        if sa.is_empty() && sb.is_empty() {
            return true;
        }
        if sa.is_empty() || sb.is_empty() {
            return false;
        }
        let skip = shared_subtree_frames(&sa, &sb);
        if skip > 0 {
            sa.truncate(sa.len() - skip);
            sb.truncate(sb.len() - skip);
            sa = advance_internal_past(sa);
            sb = advance_internal_past(sb);
            continue;
        }
        let (
            Some(CursorFrame::Leaf {
                slices: la,
                idx: ia,
                in_slice: oa,
                ..
            }),
            Some(CursorFrame::Leaf {
                slices: lb,
                idx: ib,
                in_slice: ob,
                ..
            }),
        ) = (sa.last(), sb.last())
        else {
            return false;
        };
        let slice_a = &la[*ia];
        let slice_b = &lb[*ib];
        let rem_a = slice_a.len() - *oa;
        let rem_b = slice_b.len() - *ob;
        let take = rem_a.min(rem_b);
        let bytes_a = &slice_a.bytes()[*oa..*oa + take];
        let bytes_b = &slice_b.bytes()[*ob..*ob + take];
        if bytes_a != bytes_b {
            return false;
        }
        sa = advance_eq_cursor(sa, take);
        sb = advance_eq_cursor(sb, take);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repeated_slice(count: usize, byte: u8) -> ChildEntry {
        let slice = ByteSlice::new(Arc::new(vec![byte]), 0..1, usize::from(byte == b'\n'));
        try_from_slices(vec![slice; count]).unwrap().unwrap()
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
            assert_eq!(joined.bytes, left_count + right_count);
            assert_eq!(joined.line_breaks, left_count);
            let (seam, base) = locate_slice_bytes(&joined, left_count - 1);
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
        let root = summarize_leaf(vec![ByteSlice::new(buf.clone(), 0..len, 0)]);
        let (left, right) = split_at(Some(root), len / 2);
        let joined = join(left, right).unwrap();
        let edge = edge_slice(&joined, false);
        assert!(Arc::ptr_eq(&edge.buf, &buf));
        assert_eq!(edge.range(), 0..len);
        check_entry(&joined, true);
    }

    #[test]
    fn equality_skips_a_shared_internal_node_but_still_compares_the_rest() {
        let original = repeated_slice(MAX_FANOUT.pow(2) + 1, b'a');
        let SliceNode::Internal { children } = original.node.as_ref() else {
            panic!("expected internal root");
        };
        let equal = summarize_internal(children.clone());
        let mut changed_children = children.clone();
        let last = changed_children.last_mut().unwrap();
        *last = repeated_slice(last.bytes, b'b');
        let changed = summarize_internal(changed_children);
        assert_eq!(check_entry(&changed, true), 3);

        let a = push_leftmost(Vec::new(), &original);
        let b = push_leftmost(Vec::new(), &changed);
        assert_eq!(shared_subtree_frames(&a, &b), 2);
        assert!(entries_eq(&original, &equal));
        assert!(!entries_eq(&original, &changed));
    }
}
