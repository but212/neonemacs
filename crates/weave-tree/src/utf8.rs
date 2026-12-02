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
    let tail = bytes.get(pos..)?;
    let b0 = *tail.first()?;
    if b0 < 0x80 {
        return Some((Unit::Char(b0 as char), 1));
    }
    let ch = tail[..tail.len().min(4)]
        .utf8_chunks()
        .next()
        .and_then(|chunk| chunk.valid().chars().next());
    Some(match ch {
        Some(ch) => (Unit::Char(ch), ch.len_utf8()),
        None => (Unit::Raw(b0), 1),
    })
}

/// Returns the valid UTF-8 scalar and its range if its interior contains `pos`.
fn crossing_scalar(bytes: &[u8], pos: usize) -> Option<(Range<usize>, char)> {
    if !bytes.get(pos).is_some_and(|&b| is_utf8_cont(b)) {
        return None;
    }
    // Only the nearest non-continuation byte can start a scalar spanning `pos`.
    let start = (pos.saturating_sub(3)..pos)
        .rev()
        .find(|&i| !is_utf8_cont(bytes[i]))?;
    let (Unit::Char(ch), len) = decode_unit_raw(bytes, start)? else {
        return None;
    };
    let end = start + len;
    (pos < end).then_some((start..end, ch))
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
    crossing_scalar(slice, p).map_or(p, |(r, _)| r.start)
}

#[must_use]
pub fn ceil_in_slice(slice: &[u8], pos: usize) -> usize {
    let p = pos.min(slice.len());
    crossing_scalar(slice, p).map_or(p, |(r, _)| r.end)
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

/// A scalar that crosses one seam. `outside` counts bytes from the original text.
pub(crate) struct EdgeScalar {
    ch: char,
    outside: u8,
}

impl EdgeScalar {
    fn outside(&self) -> usize {
        usize::from(self.outside)
    }

    fn inside(&self) -> usize {
        self.ch.len_utf8() - self.outside()
    }
}

/// Result of pre-mutation UTF-8 seam analysis around an edit site (D-01).
pub(crate) enum SeamMerge {
    Separate {
        left: Option<EdgeScalar>,
        right: Option<EdgeScalar>,
    },
    Across {
        ch: char,
        left: u8,
        right: u8,
    },
}

impl SeamMerge {
    pub(crate) const NONE: Self = Self::Separate {
        left: None,
        right: None,
    };

    pub(crate) fn is_empty(&self) -> bool {
        matches!(
            self,
            Self::Separate {
                left: None,
                right: None
            }
        )
    }

    pub(crate) fn original_trim(&self) -> (usize, usize) {
        match self {
            Self::Separate { left, right } => (
                left.as_ref().map_or(0, EdgeScalar::outside),
                right.as_ref().map_or(0, EdgeScalar::outside),
            ),
            Self::Across { left, right, .. } => (usize::from(*left), usize::from(*right)),
        }
    }

    pub(crate) fn insert_trim(&self) -> (usize, usize) {
        match self {
            Self::Separate { left, right } => (
                left.as_ref().map_or(0, EdgeScalar::inside),
                right.as_ref().map_or(0, EdgeScalar::inside),
            ),
            // A single scalar consumes the entire insert; emit it on the left only.
            Self::Across { ch, left, right } => {
                (ch.len_utf8() - usize::from(*left) - usize::from(*right), 0)
            }
        }
    }

    pub(crate) fn chars(&self) -> (Option<char>, Option<char>) {
        match self {
            Self::Separate { left, right } => (
                left.as_ref().map(|scalar| scalar.ch),
                right.as_ref().map(|scalar| scalar.ch),
            ),
            Self::Across { ch, .. } => (Some(*ch), None),
        }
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
    insert_tail: impl FnOnce() -> ([u8; 3], usize),
    insert_total: usize,
    right_head: &[u8],
) -> SeamMerge {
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
    let left = if let Some((r, ch)) = crossing_scalar(&window[..end], left_boundary) {
        let outside = (left_boundary - r.start) as u8;
        if r.end > right_boundary {
            return SeamMerge::Across {
                ch,
                left: outside,
                right: (r.end - right_boundary) as u8,
            };
        }
        Some(EdgeScalar { ch, outside })
    } else {
        None
    };

    if !right_head.first().is_some_and(|&b| is_utf8_cont(b)) {
        return SeamMerge::Separate { left, right: None };
    }
    if !short_insert {
        let (tail, tail_len) = insert_tail();
        right_boundary = tail_len;
        end = right_boundary + right_head.len();
        window[..right_boundary].copy_from_slice(&tail[..tail_len]);
        window[right_boundary..end].copy_from_slice(right_head);
    }
    let right = crossing_scalar(&window[..end], right_boundary).map(|(r, ch)| EdgeScalar {
        ch,
        outside: (r.end - right_boundary) as u8,
    });
    SeamMerge::Separate { left, right }
}

#[cfg(test)]
mod tests {
    use super::{Unit, compute_seam_merge, decode_unit_raw, trailing_utf8_prefix_len};

    #[test]
    fn decoding_one_unit_ignores_malformed_bytes_after_it() {
        let bytes = b"\xC3\xA9\xFF";
        assert_eq!(decode_unit_raw(bytes, 0), Some((Unit::Char('é'), 2)));
        assert_eq!(decode_unit_raw(bytes, 2), Some((Unit::Raw(0xFF), 1)));
        assert_eq!(decode_unit_raw(bytes, 3), None);
    }

    #[test]
    fn short_insert_does_not_read_its_tail() {
        let seam = compute_seam_merge(
            b"\xF0",
            b"\x9F\x98",
            || panic!("head is the entire insert"),
            2,
            b"\x80",
        );
        assert_eq!(seam.original_trim(), (1, 1));
        assert_eq!(seam.insert_trim(), (2, 0));
        assert_eq!(seam.chars(), (Some('😀'), None));
    }

    #[test]
    fn left_only_merge_does_not_read_a_long_insert_tail() {
        let seam = compute_seam_merge(
            b"\xC3",
            b"\xA9ab",
            || panic!("right seam cannot merge"),
            3,
            b"x",
        );
        assert_eq!(seam.original_trim(), (1, 0));
        assert_eq!(seam.insert_trim(), (1, 0));
        assert_eq!(seam.chars(), (Some('é'), None));
    }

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
