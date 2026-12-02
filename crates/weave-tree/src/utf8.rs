//! RFC 3629 UTF-8 unit decoding, local boundary queries, and seam-merge logic (D-01).

use core::ops::Range;

use crate::Unit;

/// Returns `true` if `b` is a UTF-8 continuation byte (`10xxxxxx`).
pub const fn is_utf8_cont(b: u8) -> bool {
    (b & 0xC0) == 0x80
}

/// Decodes a single `Unit` at `pos` without checking whether `pos` is a unit boundary.
///
/// Only RFC 3629 UTF-8 sequences (no overlongs, no surrogates `U+D800..=U+DFFF`,
/// `<= U+10FFFF`) are decoded as `Unit::Char`; everything else yields `Unit::Raw`.
#[must_use]
pub fn decode_unit_raw(bytes: &[u8], pos: usize) -> Option<(Unit, usize)> {
    let b0 = *bytes.get(pos)?;
    if b0 < 0x80 {
        return Some((Unit::Char(b0 as char), 1));
    }
    let window = &bytes[pos..bytes.len().min(pos + 4)];
    let chunk = window.utf8_chunks().next()?;
    chunk
        .valid()
        .chars()
        .next()
        .map_or(Some((Unit::Raw(b0), 1)), |ch| {
            Some((Unit::Char(ch), ch.len_utf8()))
        })
}

/// Returns the range of the valid UTF-8 scalar whose interior contains `pos`.
fn crossing_scalar(bytes: &[u8], pos: usize) -> Option<Range<usize>> {
    if !bytes.get(pos).is_some_and(|&b| is_utf8_cont(b)) {
        return None;
    }
    // Only the nearest non-continuation byte can start a scalar spanning `pos`.
    let start = (pos.saturating_sub(3)..pos)
        .rev()
        .find(|&i| !is_utf8_cont(bytes[i]))?;
    let (Unit::Char(_), len) = decode_unit_raw(bytes, start)? else {
        return None;
    };
    let end = start + len;
    (pos < end).then_some(start..end)
}

/// Returns `true` if `pos` is a valid `Unit` boundary within `slice` (which itself
/// starts and ends on valid `Unit` boundaries).
#[must_use]
pub fn is_boundary_in_slice(slice: &[u8], pos: usize) -> bool {
    pos <= slice.len() && crossing_scalar(slice, pos).is_none()
}

/// Decodes the `Unit` starting at `pos` within `slice`, returning `None` if `pos`
/// is out of range or not a valid `Unit` boundary.
#[must_use]
pub fn decode_in_slice(slice: &[u8], pos: usize) -> Option<(Unit, usize)> {
    if pos >= slice.len() || !is_boundary_in_slice(slice, pos) {
        return None;
    }
    decode_unit_raw(slice, pos)
}

#[must_use]
pub fn floor_in_slice(slice: &[u8], pos: usize) -> usize {
    let p = pos.min(slice.len());
    crossing_scalar(slice, p).map_or(p, |r| r.start)
}

#[must_use]
pub fn ceil_in_slice(slice: &[u8], pos: usize) -> usize {
    let p = pos.min(slice.len());
    crossing_scalar(slice, p).map_or(p, |r| r.end)
}

#[must_use]
pub fn prev_in_slice(slice: &[u8], pos: usize) -> usize {
    let p = pos.min(slice.len());
    if p == 0 {
        return 0;
    }
    floor_in_slice(slice, p - 1)
}

#[must_use]
pub fn next_in_slice(slice: &[u8], pos: usize) -> usize {
    let p = pos.min(slice.len());
    if p >= slice.len() {
        return slice.len();
    }
    ceil_in_slice(slice, p + 1)
}

/// Returns the length (`0..=3`) of an incomplete UTF-8 sequence at the end of `bytes`.
#[must_use]
pub fn trailing_utf8_prefix_len(bytes: &[u8]) -> usize {
    let Some(start) = (bytes.len().saturating_sub(3)..bytes.len())
        .rev()
        .find(|&i| !is_utf8_cont(bytes[i]))
    else {
        return 0;
    };
    let suffix = &bytes[start..];
    if core::str::from_utf8(suffix).is_err_and(|err| err.error_len().is_none()) {
        suffix.len()
    } else {
        0
    }
}

/// Result of pre-mutation UTF-8 seam analysis around an edit site (D-01).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeamMerge {
    left_merged: [u8; 4],
    right_merged: [u8; 4],
    pub(crate) k_left: u8,
    pub(crate) k_right: u8,
    pub(crate) abs_insert_left: u8,
    pub(crate) abs_insert_right: u8,
    left_merged_len: u8,
    right_merged_len: u8,
}

impl SeamMerge {
    pub(crate) fn is_empty(&self) -> bool {
        self.k_left == 0 && self.k_right == 0
    }

    pub(crate) fn left_bytes(&self) -> &[u8] {
        &self.left_merged[..usize::from(self.left_merged_len)]
    }

    pub(crate) fn right_bytes(&self) -> &[u8] {
        &self.right_merged[..usize::from(self.right_merged_len)]
    }
}

/// Finds the scalars crossing the edit boundaries from the last/first three
/// bytes of each adjacent segment (or all its bytes if shorter).
// All counts cast below come from a single UTF-8 scalar and are at most four.
#[allow(clippy::cast_possible_truncation)]
#[must_use]
pub fn compute_seam_merge(
    left_tail: &[u8],
    insert_head: &[u8],
    insert_tail: &[u8],
    insert_total: usize,
    right_head: &[u8],
) -> SeamMerge {
    let mut seam = SeamMerge::default();
    let mut window = [0u8; 8];
    let left_boundary = left_tail.len();
    let mut right_boundary = left_boundary + insert_head.len();
    let mut end = right_boundary;
    window[..left_boundary].copy_from_slice(left_tail);
    window[left_boundary..right_boundary].copy_from_slice(insert_head);

    // Only a short insert can be contained in a scalar that crosses both seams.
    let short_insert = insert_total <= 2;
    if short_insert {
        end += right_head.len();
        window[right_boundary..end].copy_from_slice(right_head);
    }
    if let Some(r) = crossing_scalar(&window[..end], left_boundary) {
        seam.k_left = (left_boundary - r.start) as u8;
        seam.abs_insert_left = (r.end.min(right_boundary) - left_boundary) as u8;
        seam.left_merged_len = r.len() as u8;
        seam.left_merged[..r.len()].copy_from_slice(&window[r.clone()]);
        if r.end > right_boundary {
            seam.k_right = (r.end - right_boundary) as u8;
            return seam;
        }
    }

    if !short_insert {
        right_boundary = insert_tail.len();
        end = right_boundary + right_head.len();
        window[..right_boundary].copy_from_slice(insert_tail);
        window[right_boundary..end].copy_from_slice(right_head);
    }
    if let Some(r) = crossing_scalar(&window[..end], right_boundary) {
        seam.k_right = (r.end - right_boundary) as u8;
        seam.abs_insert_right = (right_boundary - r.start) as u8;
        seam.right_merged_len = r.len() as u8;
        seam.right_merged[..r.len()].copy_from_slice(&window[r]);
    }
    seam
}

#[cfg(test)]
mod tests {
    use super::trailing_utf8_prefix_len;

    #[test]
    fn trailing_prefix_must_admit_a_valid_completion() {
        for bytes in [
            b"\xE0\x80", // Overlong three-byte sequence.
            b"\xED\xA0", // Surrogate.
            b"\xF0\x80", // Overlong four-byte sequence.
            b"\xF4\x90", // Above U+10FFFF.
            b"\xC3\xA9", // Already complete.
        ] {
            assert_eq!(trailing_utf8_prefix_len(bytes), 0);
        }
        assert_eq!(trailing_utf8_prefix_len(b"\x80\xC3"), 1);
        assert_eq!(trailing_utf8_prefix_len(b"\xE0\xA0"), 2);
        assert_eq!(trailing_utf8_prefix_len(b"\xF4\x8F\xBF"), 3);
    }
}
