//! RFC 3629 UTF-8 unit decoding, local boundary queries, and seam-merge logic (D-01).

use core::ops::Range;

/// Logical minimum unit of text (non-UTF-8 bytes are preserved as `Unit::Raw`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Char(char),
    Raw(u8),
}

impl Unit {
    /// Decodes the leading RFC 3629 UTF-8 unit or raw byte from `bytes`.
    ///
    /// Only RFC 3629 UTF-8 sequences (no overlongs, no surrogates `U+D800..=U+DFFF`,
    /// `<= U+10FFFF`) are decoded as `Unit::Char`; everything else yields `Unit::Raw`.
    #[must_use]
    pub fn decode_prefix(bytes: &[u8]) -> Option<(Self, usize)> {
        let b0 = *bytes.first()?;
        if b0 < 0x80 {
            return Some((Self::Char(b0 as char), 1));
        }
        let ch = bytes[..bytes.len().min(4)]
            .utf8_chunks()
            .next()
            .and_then(|chunk| chunk.valid().chars().next());
        Some(match ch {
            Some(ch) => (Self::Char(ch), ch.len_utf8()),
            None => (Self::Raw(b0), 1),
        })
    }
}

/// Returns `true` if `b` is a UTF-8 continuation byte (`10xxxxxx`).
const fn is_utf8_cont(b: u8) -> bool {
    (b & 0xC0) == 0x80
}

/// Returns the valid UTF-8 scalar and its range if its interior contains `pos`.
pub(crate) fn crossing_scalar(bytes: &[u8], pos: usize) -> Option<(Range<usize>, char)> {
    if !bytes.get(pos).is_some_and(|&b| is_utf8_cont(b)) {
        return None;
    }
    // Only the nearest non-continuation byte can start a scalar spanning `pos`.
    let start = (pos.saturating_sub(3)..pos)
        .rev()
        .find(|&i| !is_utf8_cont(bytes[i]))?;
    let (Unit::Char(ch), len) = Unit::decode_prefix(&bytes[start..])? else {
        return None;
    };
    let end = start + len;
    (pos < end).then_some((start..end, ch))
}

/// Returns the length (`0..=3`) of an incomplete UTF-8 sequence at the end of `bytes`.
#[must_use]
pub(crate) fn trailing_utf8_prefix_len(bytes: &[u8]) -> usize {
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

/// Up to 3 boundary bytes carried without heap allocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Edge3 {
    buf: [u8; 3],
    len: u8,
}

impl Edge3 {
    #[must_use]
    pub(crate) fn from_slice(bytes: &[u8]) -> Self {
        let mut edge = Self::default();
        edge.extend_from_slice(&bytes[..bytes.len().min(edge.buf.len())]);
        edge
    }

    pub(crate) fn extend_from_slice(&mut self, bytes: &[u8]) {
        let start = usize::from(self.len);
        let end = start + bytes.len();
        self.buf[start..end].copy_from_slice(bytes);
        self.len = end as u8;
    }

    #[must_use]
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }
}

/// A scalar crossing one seam. `outside` counts bytes from the original text.
struct EdgeScalar {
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
pub(crate) struct SeamMerge(SeamKind);

enum SeamKind {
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

pub(crate) struct SeamParts {
    pub(crate) original_trim: (usize, usize),
    pub(crate) insert_trim: (usize, usize),
    pub(crate) chars: (Option<char>, Option<char>),
}

impl SeamMerge {
    const NONE: Self = Self(SeamKind::Separate {
        left: None,
        right: None,
    });

    pub(crate) fn is_empty(&self) -> bool {
        matches!(
            self.0,
            SeamKind::Separate {
                left: None,
                right: None
            }
        )
    }

    pub(crate) fn parts(&self) -> SeamParts {
        match &self.0 {
            SeamKind::Separate { left, right } => {
                let (left, right) = (left.as_ref(), right.as_ref());
                SeamParts {
                    original_trim: (
                        left.map_or(0, EdgeScalar::outside),
                        right.map_or(0, EdgeScalar::outside),
                    ),
                    insert_trim: (
                        left.map_or(0, EdgeScalar::inside),
                        right.map_or(0, EdgeScalar::inside),
                    ),
                    chars: (left.map(|s| s.ch), right.map(|s| s.ch)),
                }
            }
            SeamKind::Across { ch, left, right } => {
                let (left, right) = (usize::from(*left), usize::from(*right));
                // One scalar consumes the entire insert and is emitted only once.
                SeamParts {
                    original_trim: (left, right),
                    insert_trim: (ch.len_utf8() - left - right, 0),
                    chars: (Some(*ch), None),
                }
            }
        }
    }
}

/// Finds the scalars crossing the edit boundaries from the last/first three
/// bytes of each adjacent segment (or all its bytes if shorter).
///
/// `left_tail` and `insert_tail` lazily return up to 3 bytes via `Edge3`.
// The counts narrowed below are bounded by a single UTF-8 scalar.
#[allow(clippy::cast_possible_truncation)]
#[must_use]
pub(crate) fn compute_seam_merge(
    left_tail: impl FnOnce() -> Edge3,
    insert_head: &Edge3,
    insert_tail: impl FnOnce() -> Edge3,
    right_head: &Edge3,
) -> SeamMerge {
    let insert_head = insert_head.as_slice();
    let right_head = right_head.as_slice();
    // With no insert, there is only one seam: left tail against right head.
    let right_can_merge = right_head.first().is_some_and(|&b| is_utf8_cont(b));
    let left_can_merge = insert_head
        .first()
        .map_or(right_can_merge, |&b| is_utf8_cont(b));
    if !left_can_merge && !right_can_merge {
        return SeamMerge::NONE;
    }

    let mut window = [0u8; 8];
    let left_boundary = if left_can_merge {
        let edge = left_tail();
        let slice = edge.as_slice();
        window[..slice.len()].copy_from_slice(slice);
        slice.len()
    } else {
        0
    };
    let mut right_boundary = left_boundary + insert_head.len();
    let mut end = right_boundary;
    window[left_boundary..right_boundary].copy_from_slice(insert_head);

    // Fewer than three head bytes means the head is the entire insert.
    let short_insert = insert_head.len() < 3;
    if short_insert {
        end += right_head.len();
        window[right_boundary..end].copy_from_slice(right_head);
    }

    let left = if let Some((r, ch)) = crossing_scalar(&window[..end], left_boundary) {
        let outside = (left_boundary - r.start) as u8;
        if r.end > right_boundary {
            return SeamMerge(SeamKind::Across {
                ch,
                left: outside,
                right: (r.end - right_boundary) as u8,
            });
        }
        Some(EdgeScalar { ch, outside })
    } else {
        None
    };

    let right = if right_can_merge {
        if !short_insert {
            let edge = insert_tail();
            let slice = edge.as_slice();
            right_boundary = slice.len();
            window[..right_boundary].copy_from_slice(slice);
            end = right_boundary + right_head.len();
            window[right_boundary..end].copy_from_slice(right_head);
        }
        crossing_scalar(&window[..end], right_boundary).map(|(r, ch)| EdgeScalar {
            ch,
            outside: (r.end - right_boundary) as u8,
        })
    } else {
        None
    };
    SeamMerge(SeamKind::Separate { left, right })
}

#[cfg(test)]
mod tests {
    use super::{Edge3, Unit, compute_seam_merge, trailing_utf8_prefix_len};

    fn edge3(bytes: &[u8]) -> impl FnOnce() -> Edge3 + '_ {
        move || Edge3::from_slice(bytes)
    }

    #[test]
    fn decoding_one_unit_ignores_malformed_bytes_after_it() {
        let bytes = b"\xC3\xA9\xFF";
        assert_eq!(Unit::decode_prefix(bytes), Some((Unit::Char('é'), 2)));
        assert_eq!(Unit::decode_prefix(&bytes[2..]), Some((Unit::Raw(0xFF), 1)));
        assert_eq!(Unit::decode_prefix(&bytes[3..]), None);
    }

    #[test]
    fn short_insert_does_not_read_its_tail() {
        let parts = compute_seam_merge(
            edge3(b"\xF0"),
            &Edge3::from_slice(b"\x9F\x98"),
            || panic!("head is the entire insert"),
            &Edge3::from_slice(b"\x80"),
        )
        .parts();
        assert_eq!(parts.original_trim, (1, 1));
        assert_eq!(parts.insert_trim, (2, 0));
        assert_eq!(parts.chars, (Some('😀'), None));
    }

    #[test]
    fn left_only_merge_does_not_read_a_long_insert_tail() {
        let parts = compute_seam_merge(
            edge3(b"\xC3"),
            &Edge3::from_slice(b"\xA9ab"),
            || panic!("right seam cannot merge"),
            &Edge3::from_slice(b"x"),
        )
        .parts();
        assert_eq!(parts.original_trim, (1, 0));
        assert_eq!(parts.insert_trim, (1, 0));
        assert_eq!(parts.chars, (Some('é'), None));
    }

    #[test]
    fn three_byte_insert_merges_both_seams_independently() {
        let insert = b"\xA9!\xC3";
        let parts = compute_seam_merge(
            edge3(b"ab\xC3"),
            &Edge3::from_slice(insert),
            edge3(insert),
            &Edge3::from_slice(b"\xA9cd"),
        )
        .parts();
        assert_eq!(parts.original_trim, (1, 1));
        assert_eq!(parts.insert_trim, (1, 1));
        assert_eq!(parts.chars, (Some('é'), Some('é')));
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
