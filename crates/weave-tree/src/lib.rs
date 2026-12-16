//! Summarized immutable slice B-Tree (`WeaveTree`) and structural edit (`Replace`).

#![forbid(unsafe_code)]
#![no_std]

extern crate alloc;

mod tree;
mod utf8;

use alloc::vec::Vec;
use core::ops::{ControlFlow, Range};
use triomphe::AllocError;

use self::tree::{
    ByteSlice, ChildEntry, InPlaceEdit, check_entry, count_line_breaks, descend_to_byte,
    entries_eq, join, line_to_byte, split_at, try_append_slices, try_edit_in_place,
    try_from_slices, visit_slices,
};
use self::utf8::{Edge3, SeamMerge, compute_seam_merge, crossing_scalar, trailing_utf8_prefix_len};

pub const CHUNK_CAP: usize = 4096;
/// Maximum size of a single `ByteSlice` (bounds leaf scan and buffer retention).
pub const MAX_SLICE_BYTES: usize = 16 * 1024;
const _: () = assert!(MAX_SLICE_BYTES * 2 <= u16::MAX as usize);

pub use self::utf8::Unit;

/// Pure value-passing immutable text B-Tree with line-break summary.
#[derive(Clone, Debug, Default)]
pub struct WeaveTree {
    pub(crate) root: Option<ChildEntry>,
}

/// Structural edit operation for both core input and undo inverse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replace {
    pub offset: usize,
    pub delete_len: usize,
    pub insert: WeaveTree,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocError {
    /// Attempted to split or query inside a multi-byte `Unit` (D-01).
    InvalidBoundary { offset: usize },
    /// Byte offset, range, or line index exceeds document bounds.
    OutOfBounds {
        offset: usize,
        len: usize,
        total: usize,
    },
    /// The edit would produce too many bytes to represent all document offsets and counts.
    DocumentTooLarge,
}

fn tree_range3(root: Option<&ChildEntry>, range: Range<usize>) -> Edge3 {
    let mut edge = Edge3::default();
    if !range.is_empty()
        && let Some(root) = root
    {
        let _ = visit_slices::<false, _, _>(root, 0, &range, &mut |chunk: &[u8]| {
            edge.extend_from_slice(chunk);
            ControlFlow::<()>::Continue(())
        });
    }
    edge
}

enum InsertSource<'a> {
    Bytes(&'a [u8]),
    Tree(WeaveTree),
}

impl InsertSource<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Bytes(b) => b.len(),
            Self::Tree(d) => d.total_bytes(),
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(b) => Some(b),
            Self::Tree(d) if d.total_bytes() == 0 => Some(&[]),
            Self::Tree(_) => None,
        }
    }

    fn head3(&self) -> Edge3 {
        match self {
            Self::Bytes(b) => Edge3::from_slice(b),
            Self::Tree(d) => tree_range3(d.root.as_ref(), 0..d.total_bytes().min(3)),
        }
    }

    fn tail3(&self) -> Edge3 {
        match self {
            Self::Bytes(b) => Edge3::from_slice(&b[b.len().saturating_sub(3)..]),
            Self::Tree(d) => {
                let total = d.total_bytes();
                tree_range3(d.root.as_ref(), total.saturating_sub(3)..total)
            }
        }
    }

    fn into_trimmed_root(self, trim_left: usize, trim_right: usize) -> Option<ChildEntry> {
        let total = self.len();
        if trim_left + trim_right >= total {
            return None;
        }
        match self {
            Self::Bytes(b) => {
                let sub = &b[trim_left..total - trim_right];
                WeaveTree::from_bytes(sub).root
            }
            Self::Tree(d) => {
                let (_, rest) = split_at(d.root, trim_left);
                split_at(rest, total - trim_right - trim_left).0
            }
        }
    }
}

/// Incrementally collects 16 KiB `ByteSlice`s and builds a `WeaveTree` bottom-up.
#[derive(Debug, Default)]
pub struct WeaveTreeBuilder {
    slices: Vec<ByteSlice>,
    pending: Vec<u8>,
}

impl WeaveTreeBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `bytes` into the builder.
    ///
    /// # Panics
    /// Panics if slice allocation fails.
    #[must_use]
    pub fn push_bytes(self, bytes: &[u8]) -> Self {
        self.try_push_bytes(bytes)
            .expect("cannot allocate document slices")
    }

    /// Fallibly appends `bytes` into the builder.
    ///
    /// # Errors
    /// Returns `AllocError` if slice or buffer allocation fails.
    pub fn try_push_bytes(mut self, mut bytes: &[u8]) -> Result<Self, AllocError> {
        while !bytes.is_empty() {
            if self.pending.is_empty() && bytes.len() >= MAX_SLICE_BYTES {
                let keep = trailing_utf8_prefix_len(bytes);
                let emit_len = bytes.len() - keep;
                self.slices = try_append_slices(self.slices, &bytes[..emit_len])?;
                bytes = &bytes[emit_len..];
                if bytes.is_empty() {
                    break;
                }
            }
            let space = MAX_SLICE_BYTES - self.pending.len();
            let take = bytes.len().min(space);
            let flush = take == space;
            // An incomplete suffix is at most three bytes. Leave it in the input
            // when possible so flushing empties pending and direct slicing resumes.
            let cut = if flush && take >= 4 {
                take - trailing_utf8_prefix_len(&bytes[..take])
            } else {
                take
            };
            self.pending.try_reserve(cut).map_err(|_| AllocError)?;
            self.pending.extend_from_slice(&bytes[..cut]);
            bytes = &bytes[cut..];
            if flush {
                let keep = if take < 4 {
                    trailing_utf8_prefix_len(&self.pending)
                } else {
                    0
                };
                let emit_len = self.pending.len() - keep;
                self.slices = try_append_slices(self.slices, &self.pending[..emit_len])?;
                self.pending.copy_within(emit_len.., 0);
                self.pending.truncate(keep);
            }
        }
        Ok(self)
    }

    /// Finalizes the builder into a `WeaveTree`.
    ///
    /// # Panics
    /// Panics if tree allocation fails.
    #[must_use]
    pub fn finish(self) -> WeaveTree {
        self.try_finish().expect("cannot allocate document tree")
    }

    /// Fallibly finalizes the builder into a `WeaveTree`.
    ///
    /// # Errors
    /// Returns `AllocError` if tree allocation fails.
    pub fn try_finish(self) -> Result<WeaveTree, AllocError> {
        let slices = if self.pending.is_empty() {
            self.slices
        } else {
            try_append_slices(self.slices, &self.pending)?
        };
        Ok(WeaveTree {
            root: try_from_slices(slices)?,
        })
    }
}

impl WeaveTree {
    /// Constructs a `WeaveTree` from a raw byte slice (`root: None` if empty).
    ///
    /// # Panics
    /// Panics if tree allocation fails.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let slices = try_append_slices(Vec::new(), bytes).expect("cannot allocate document tree");
        Self {
            root: try_from_slices(slices).expect("cannot allocate document tree"),
        }
    }

    /// Pure structural transition: consumes `self` and returns `(next_tree, inverse_edit)`.
    ///
    /// # Errors
    /// Returns `(self, DocError)` if the edit range is out of bounds, crosses a `Unit`
    /// boundary, or exceeds document size limits.
    pub fn apply(self, edit: Replace) -> Result<(Self, Replace), (Self, DocError)> {
        self.apply_inner(
            edit.offset,
            edit.delete_len,
            InsertSource::Tree(edit.insert),
        )
    }

    /// Byte-slice adapter sharing the same transition engine as `apply`.
    ///
    /// # Errors
    /// Returns `(self, DocError)` if the edit range is out of bounds, crosses a `Unit`
    /// boundary, or exceeds document size limits.
    pub fn replace(
        self,
        offset: usize,
        delete_len: usize,
        insert: &[u8],
    ) -> Result<(Self, Replace), (Self, DocError)> {
        self.apply_inner(offset, delete_len, InsertSource::Bytes(insert))
    }

    fn apply_inner(
        self,
        offset: usize,
        delete_len: usize,
        insert: InsertSource<'_>,
    ) -> Result<(Self, Replace), (Self, DocError)> {
        let total = self.total_bytes();
        let Some(end) = offset.checked_add(delete_len) else {
            return Err((
                self,
                DocError::OutOfBounds {
                    offset,
                    len: delete_len,
                    total,
                },
            ));
        };
        if let Err(err) = self.validate_range(&(offset..end)) {
            return Err((self, err));
        }

        let insert_len = insert.len();
        if insert_len >= usize::MAX - (total - delete_len) {
            return Err((self, DocError::DocumentTooLarge));
        }
        if delete_len == 0 && insert_len == 0 {
            return Ok((
                self,
                Replace {
                    offset,
                    delete_len: 0,
                    insert: Self::default(),
                },
            ));
        }

        let right_head = tree_range3(self.root.as_ref(), end..total.min(end.saturating_add(3)));
        let insert_head = insert.head3();
        let seam = compute_seam_merge(
            || tree_range3(self.root.as_ref(), offset.saturating_sub(3)..offset),
            &insert_head,
            || insert.tail3(),
            &right_head,
        );

        let mut tree = self;
        if seam.is_none()
            && let Some(root) = tree.root.as_mut()
            && let Some(bytes) = insert.as_bytes()
            && let InPlaceEdit::Applied { inverse_root } =
                try_edit_in_place(root, offset, delete_len, bytes)
        {
            return Ok((
                tree,
                Replace {
                    offset,
                    delete_len: insert_len,
                    insert: Self { root: inverse_root },
                },
            ));
        }

        Ok(tree.apply_cow(offset, delete_len, insert, seam))
    }

    fn apply_cow(
        self,
        offset: usize,
        delete_len: usize,
        insert: InsertSource<'_>,
        seam: Option<SeamMerge>,
    ) -> (Self, Replace) {
        let insert_len = insert.len();
        let (k_left, k_right) = seam.map_or((0, 0), |s| {
            (
                usize::from(s.original_trim.0),
                usize::from(s.original_trim.1),
            )
        });
        let start = offset - k_left;
        let (left_root, rest) = split_at(self.root, start);
        let (inverse_insert, right_root) = if seam.is_none() {
            split_at(rest, delete_len)
        } else {
            // Coalesce small seam fragments before the inverse is charged to undo.
            let (left_seam, rest) = split_at(rest, k_left);
            let (deleted, rest) = split_at(rest, delete_len);
            let (right_seam, right_root) = split_at(rest, k_right);
            (join(left_seam, join(deleted, right_seam)), right_root)
        };
        let char_root = |ch: char| Self::from_bytes(ch.encode_utf8(&mut [0u8; 4]).as_bytes()).root;
        let (trim_left, trim_right) = seam.map_or((0, 0), |s| {
            (usize::from(s.insert_trim.0), usize::from(s.insert_trim.1))
        });
        let (left_char, right_char) = seam.map_or((None, None), |s| s.chars);
        let mid_root = join(
            left_char.and_then(char_root),
            join(
                insert.into_trimmed_root(trim_left, trim_right),
                right_char.and_then(char_root),
            ),
        );

        (
            Self {
                root: join(left_root, join(mid_root, right_root)),
            },
            Replace {
                offset: start,
                delete_len: insert_len + k_left + k_right,
                insert: Self {
                    root: inverse_insert,
                },
            },
        )
    }

    fn validate_range(&self, range: &Range<usize>) -> Result<(), DocError> {
        let total = self.total_bytes();
        if range.start > range.end || range.end > total {
            return Err(DocError::OutOfBounds {
                offset: range.start,
                len: range.end.saturating_sub(range.start),
                total,
            });
        }
        if !self.is_boundary(range.start) {
            return Err(DocError::InvalidBoundary {
                offset: range.start,
            });
        }
        if range.start != range.end && !self.is_boundary(range.end) {
            return Err(DocError::InvalidBoundary { offset: range.end });
        }
        Ok(())
    }

    /// Extracts a `CoW` subdocument in $O(\log P)$ worst-case time for $P$ slices.
    ///
    /// # Errors
    /// Returns `DocError` if `range` is out of bounds or not aligned to `Unit` boundaries.
    pub fn slice(&self, range: Range<usize>) -> Result<Self, DocError> {
        self.validate_range(&range)?;
        if range.is_empty() {
            return Ok(Self::default());
        }
        let (_, rest) = split_at(self.root.clone(), range.start);
        let (mid, _) = split_at(rest, range.end - range.start);
        Ok(Self { root: mid })
    }

    /// Total 1-based line count (`1` when empty).
    #[must_use]
    pub fn total_lines(&self) -> usize {
        1 + self.root.as_ref().map_or(0, |r| r.summary().line_breaks)
    }

    /// Maps a 0-based line index to its starting byte offset.
    ///
    /// # Errors
    /// Returns `DocError::OutOfBounds` if `line` is past the last line.
    pub fn line_to_offset(&self, line: usize) -> Result<usize, DocError> {
        if line == 0 {
            return Ok(0);
        }
        match &self.root {
            Some(root) if line <= root.summary().line_breaks => Ok(line_to_byte(root, line)),
            _ => Err(DocError::OutOfBounds {
                offset: line,
                len: 0,
                total: self.total_lines() - 1,
            }),
        }
    }

    /// Maps a valid `Unit`-boundary byte offset to its 0-based line index.
    ///
    /// # Errors
    /// Returns `DocError` if `offset` is out of bounds or not a `Unit` boundary.
    pub fn offset_to_line(&self, offset: usize) -> Result<usize, DocError> {
        let total = self.total_bytes();
        if offset > total {
            return Err(DocError::OutOfBounds {
                offset,
                len: 0,
                total,
            });
        }
        if offset == 0 {
            return Ok(0);
        }
        let root = self.root.as_ref().expect("positive offset within document");
        if offset == total {
            return Ok(root.summary().line_breaks);
        }
        let (slice, slice_start, preceding_breaks) = descend_to_byte(root, offset);
        let local = offset - slice_start;
        if crossing_scalar(slice, local).is_some() {
            return Err(DocError::InvalidBoundary { offset });
        }
        Ok(preceding_breaks + count_line_breaks(&slice[..local]))
    }

    /// Zero-copy forward `Unit` streaming over `range` (`D-01` / `D-05` compatible).
    ///
    /// # Errors
    /// Returns `DocError` if `range` is out of bounds or not aligned to `Unit` boundaries.
    pub fn try_for_each_unit<B>(
        &self,
        range: Range<usize>,
        mut f: impl FnMut(usize, Unit, usize) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>, DocError> {
        let mut cursor = range.start;
        self.try_for_each_slice(range, |chunk| {
            let mut i = 0;
            while let Some((unit, len)) = Unit::decode_prefix(&chunk[i..]) {
                if let ControlFlow::Break(b) = f(cursor + i, unit, len) {
                    return ControlFlow::Break(b);
                }
                i += len;
            }
            cursor += chunk.len();
            ControlFlow::Continue(())
        })
    }

    /// Zero-copy reverse `Unit` streaming over `range` (`D-01` / `D-05` compatible).
    ///
    /// # Errors
    /// Returns `DocError` if `range` is out of bounds or not aligned to `Unit` boundaries.
    pub fn try_for_each_unit_rev<B>(
        &self,
        range: Range<usize>,
        mut f: impl FnMut(usize, Unit, usize) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>, DocError> {
        let mut cursor = range.end;
        self.try_for_each_slice_rev(range, |chunk| {
            let base = cursor - chunk.len();
            cursor = base;
            let mut i = chunk.len();
            while i > 0 {
                let p = i - 1;
                let (start, unit, len) = if let Some((scalar, ch)) = crossing_scalar(chunk, p) {
                    (scalar.start, Unit::Char(ch), scalar.len())
                } else {
                    let byte = chunk[p];
                    let unit = if byte.is_ascii() {
                        Unit::Char(char::from(byte))
                    } else {
                        Unit::Raw(byte)
                    };
                    (p, unit, 1)
                };
                i = start;
                if let ControlFlow::Break(b) = f(base + i, unit, len) {
                    return ControlFlow::Break(b);
                }
            }
            ControlFlow::Continue(())
        })
    }

    /// Zero-copy forward streaming over `range` (`ControlFlow`-based, `D-05` compatible).
    ///
    /// # Errors
    /// Returns `DocError` if `range` is out of bounds or not aligned to `Unit` boundaries.
    pub fn try_for_each_slice<B>(
        &self,
        range: Range<usize>,
        f: impl FnMut(&[u8]) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>, DocError> {
        self.for_each_slice_dir::<false, B>(range, f)
    }

    /// Zero-copy reverse streaming over `range` (`ControlFlow`-based, `D-05` compatible).
    ///
    /// # Errors
    /// Returns `DocError` if `range` is out of bounds or not aligned to `Unit` boundaries.
    pub fn try_for_each_slice_rev<B>(
        &self,
        range: Range<usize>,
        f: impl FnMut(&[u8]) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>, DocError> {
        self.for_each_slice_dir::<true, B>(range, f)
    }

    fn for_each_slice_dir<const REV: bool, B>(
        &self,
        range: Range<usize>,
        mut f: impl FnMut(&[u8]) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>, DocError> {
        self.validate_range(&range)?;
        if range.is_empty() {
            return Ok(ControlFlow::Continue(()));
        }
        let root = self.root.as_ref().expect("root for nonempty range");
        Ok(visit_slices::<REV, B, _>(root, 0, &range, &mut f))
    }

    fn snap_boundary<const CEIL: bool>(&self, offset: usize) -> usize {
        let total = self.total_bytes();
        let p = offset.min(total);
        if p == 0 || p == total {
            return p;
        }
        let (slice, slice_start) = self.locate_slice(p);
        let local = p - slice_start;
        slice_start
            + crossing_scalar(slice, local)
                .map_or(local, |(r, _)| if CEIL { r.end } else { r.start })
    }

    #[must_use]
    pub fn floor_boundary(&self, offset: usize) -> usize {
        self.snap_boundary::<false>(offset)
    }

    #[must_use]
    pub fn ceil_boundary(&self, offset: usize) -> usize {
        self.snap_boundary::<true>(offset)
    }

    #[must_use]
    pub fn prev_boundary(&self, offset: usize) -> usize {
        offset
            .min(self.total_bytes())
            .checked_sub(1)
            .map_or(0, |p| self.floor_boundary(p))
    }

    #[must_use]
    pub fn next_boundary(&self, offset: usize) -> usize {
        self.ceil_boundary(offset.saturating_add(1))
    }

    #[must_use]
    pub fn decode_at(&self, offset: usize) -> Option<(Unit, usize)> {
        if offset >= self.total_bytes() {
            return None;
        }
        let (slice, slice_start) = self.locate_slice(offset);
        let pos = offset - slice_start;
        if crossing_scalar(slice, pos).is_some() {
            return None;
        }
        Unit::decode_prefix(&slice[pos..])
    }

    #[must_use]
    pub fn byte_at(&self, offset: usize) -> Option<u8> {
        let (start, bytes) = self.byte_slice_at(offset)?;
        Some(bytes[offset - start])
    }

    /// Borrows the storage slice containing a raw byte offset, with its document start.
    /// Returns `None` at or beyond EOF. The offset need not be a unit boundary.
    #[must_use]
    pub fn byte_slice_at(&self, offset: usize) -> Option<(usize, &[u8])> {
        if offset >= self.total_bytes() {
            return None;
        }
        let (bytes, start) = self.locate_slice(offset);
        Some((start, bytes))
    }

    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.root.as_ref().map_or(0, |r| r.summary().bytes)
    }

    /// Saturating sum of backing buffer lengths (`Vec::len()`) per slice, counting shared
    /// buffers per reference and excluding unused capacity.
    #[must_use]
    pub fn backing_bytes(&self) -> usize {
        self.root.as_ref().map_or(0, |r| r.summary().backing_bytes)
    }

    #[must_use]
    pub fn is_boundary(&self, offset: usize) -> bool {
        let total = self.total_bytes();
        if offset > total {
            return false;
        }
        if offset == 0 || offset == total {
            return true;
        }
        let (slice, slice_start) = self.locate_slice(offset);
        crossing_scalar(slice, offset - slice_start).is_none()
    }

    /// Tests in constant time whether the trees share a root or are both empty.
    /// Trees with different roots can still contain equal text.
    #[must_use]
    pub fn has_same_root(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (None, None) => true,
            (Some(a), Some(b)) => a.ptr_eq(b),
            _ => false,
        }
    }

    fn locate_slice(&self, offset: usize) -> (&[u8], usize) {
        let root = self.root.as_ref().expect("offset < total_bytes");
        let (slice, base, _) = descend_to_byte(root, offset);
        (slice, base)
    }

    /// Verifies all structural invariants (`D-01`, `D-02`, `D-03`, `S-01`).
    #[doc(hidden)]
    pub fn assert_invariants(&self) {
        let Some(root) = &self.root else {
            return;
        };
        let depth = check_entry(root, true);
        assert!(depth >= 1);
        let mut prev_tail = [0u8; 3];
        let mut prev_tail_len = 0usize;
        let _ = visit_slices::<false, _, _>(
            root,
            0,
            &(0..root.summary().bytes),
            &mut |chunk: &[u8]| {
                if prev_tail_len > 0 {
                    let mut seam = [0u8; 6];
                    let head_len = chunk.len().min(3);
                    seam[..prev_tail_len].copy_from_slice(&prev_tail[..prev_tail_len]);
                    seam[prev_tail_len..prev_tail_len + head_len]
                        .copy_from_slice(&chunk[..head_len]);
                    assert!(
                        crossing_scalar(&seam[..prev_tail_len + head_len], prev_tail_len).is_none(),
                        "D-01 violated: Unit::Char split across ByteSlice boundary"
                    );
                }
                if chunk.len() >= 3 {
                    prev_tail.copy_from_slice(&chunk[chunk.len() - 3..]);
                    prev_tail_len = 3;
                } else {
                    let total = prev_tail_len + chunk.len();
                    let mut combined = [0u8; 5];
                    combined[..prev_tail_len].copy_from_slice(&prev_tail[..prev_tail_len]);
                    combined[prev_tail_len..total].copy_from_slice(chunk);
                    let keep = total.min(3);
                    prev_tail[..keep].copy_from_slice(&combined[total - keep..total]);
                    prev_tail_len = keep;
                }
                ControlFlow::<()>::Continue(())
            },
        );
    }
}

impl PartialEq for WeaveTree {
    fn eq(&self, other: &Self) -> bool {
        if self.has_same_root(other) {
            return true;
        }
        if self.total_bytes() != other.total_bytes() {
            return false;
        }
        let (Some(a), Some(b)) = (&self.root, &other.root) else {
            return false;
        };
        entries_eq(a, b)
    }
}

impl Eq for WeaveTree {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_identity_distinguishes_sharing_from_equal_contents() {
        let empty = WeaveTree::default();
        let tree = WeaveTree::from_bytes(b"text");
        let equal = WeaveTree::from_bytes(b"text");

        assert!(empty.has_same_root(&WeaveTree::default()));
        assert!(!empty.has_same_root(&tree));
        assert!(tree.has_same_root(&tree.clone()));
        assert_eq!(tree, equal);
        assert!(!tree.has_same_root(&equal));
    }

    #[test]
    fn builder_resumes_direct_slicing_after_a_split_utf8_unit() {
        let read_size = 4 * MAX_SLICE_BYTES;
        let text = "가".repeat((2 * read_size + 1) / 3);
        let (first, second) = text.as_bytes().split_at(read_size);
        let builder = WeaveTreeBuilder::new().push_bytes(first);
        assert_eq!(builder.pending.len(), 1);

        let builder = builder.push_bytes(second);
        assert!(builder.pending.is_empty());
        let tree = builder.finish();
        tree.assert_invariants();
        assert_eq!(tree, WeaveTree::from_bytes(text.as_bytes()));
    }
}
