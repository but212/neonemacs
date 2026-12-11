//! Shared cell representation and glyph encoding for document and interface rows.

use crate::core::TokenKind;

/// Inline-first UTF-8 cell glyph storage (avoids heap allocation for ASCII/single chars,
/// falling back to `String` only when combining marks exceed 4 UTF-8 bytes).
#[derive(Debug, Clone)]
pub struct CellGlyph(CellGlyphInner);

#[derive(Debug, Clone)]
enum CellGlyphInner {
    Inline { len: u8, buf: [u8; 4] },
    Heap(String),
}

impl CellGlyph {
    pub const SPACE: Self = Self(CellGlyphInner::Inline {
        len: 1,
        buf: [b' ', 0, 0, 0],
    });
    pub const EMPTY: Self = Self(CellGlyphInner::Inline {
        len: 0,
        buf: [0; 4],
    });

    /// Creates a `CellGlyph` from an ASCII byte.
    ///
    /// # Panics
    ///
    /// Panics if `b` is not ASCII.
    #[must_use]
    pub const fn from_ascii(b: u8) -> Self {
        assert!(b.is_ascii(), "CellGlyph::from_ascii requires ASCII byte");
        Self(CellGlyphInner::Inline {
            len: 1,
            buf: [b, 0, 0, 0],
        })
    }

    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // `char::encode_utf8` yields at most 4 bytes.
    pub const fn from_char(c: char) -> Self {
        let mut buf = [0u8; 4];
        let len = c.encode_utf8(&mut buf).len();
        Self(CellGlyphInner::Inline {
            len: len as u8,
            buf,
        })
    }

    /// Returns the glyph as a UTF-8 string slice.
    ///
    /// # Panics
    ///
    /// Panics only if internal inline UTF-8 invariants are violated.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            CellGlyphInner::Inline { len, buf } => {
                std::str::from_utf8(&buf[..usize::from(*len)]).expect("inline glyph is valid UTF-8")
            }
            CellGlyphInner::Heap(s) => s.as_str(),
        }
    }

    /// Appends a character to this glyph.
    ///
    /// # Panics
    ///
    /// Panics only if internal inline UTF-8 invariants are violated.
    #[must_use]
    pub fn push(self, c: char) -> Self {
        let char_len = c.len_utf8();
        match self.0 {
            CellGlyphInner::Inline { len, mut buf } => {
                let cur = usize::from(len);
                if cur + char_len <= 4 {
                    c.encode_utf8(&mut buf[cur..]);
                    Self(CellGlyphInner::Inline {
                        len: u8::try_from(cur + char_len).expect("inline len <= 4"),
                        buf,
                    })
                } else {
                    let mut s = String::with_capacity(cur + char_len);
                    s.push_str(
                        std::str::from_utf8(&buf[..cur]).expect("inline glyph is valid UTF-8"),
                    );
                    s.push(c);
                    Self(CellGlyphInner::Heap(s))
                }
            }
            CellGlyphInner::Heap(mut s) => {
                s.push(c);
                Self(CellGlyphInner::Heap(s))
            }
        }
    }
}

impl std::ops::Deref for CellGlyph {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for CellGlyph {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for CellGlyph {}

impl PartialEq<str> for CellGlyph {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CellGlyph {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for CellGlyph {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl From<&str> for CellGlyph {
    fn from(s: &str) -> Self {
        if s.len() <= 4 {
            let mut buf = [0u8; 4];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            Self(CellGlyphInner::Inline {
                len: u8::try_from(s.len()).expect("inline len <= 4"),
                buf,
            })
        } else {
            Self(CellGlyphInner::Heap(String::from(s)))
        }
    }
}

/// A single terminal cell containing display glyph and syntax style (I-22).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub glyph: CellGlyph,
    pub style: TokenKind,
    /// Drawn in reverse video: the active region or the current search match (I-47).
    pub reverse: bool,
}

impl Cell {
    #[must_use]
    pub const fn plain(glyph: CellGlyph) -> Self {
        Self {
            glyph,
            style: TokenKind::Normal,
            reverse: false,
        }
    }

    #[must_use]
    pub const fn space() -> Self {
        Self::plain(CellGlyph::SPACE)
    }
}

pub(super) const CELL_GLYPH_BYTES: usize = 8 * 1024;

/// Attaches a zero-width mark to the last base glyph, skipping wide-glyph continuation cells.
pub(super) fn append_combining_mark(cells: &mut [Cell], mark: char) {
    if let Some(cell) = cells.iter_mut().rfind(|cell| !cell.glyph.is_empty())
        && cell.glyph.len() + mark.len_utf8() <= CELL_GLYPH_BYTES
    {
        let base = std::mem::replace(&mut cell.glyph, CellGlyph::EMPTY);
        cell.glyph = base.push(mark);
    }
}

/// Up to 3 cells for one character without heap allocation: control characters as `^X`,
/// C1 as `\HH`, tabs as spaces, and wide characters followed by `CellGlyph::EMPTY`.
pub(super) fn glyph(c: char, w: usize) -> ([CellGlyph; 3], usize) {
    if c == '\t' {
        return ([CellGlyph::SPACE, CellGlyph::SPACE, CellGlyph::SPACE], w);
    }
    if let Ok(b) = u8::try_from(c)
        && b < 0x20
    {
        return (
            [
                CellGlyph::from_ascii(b'^'),
                CellGlyph::from_ascii(b + 64),
                CellGlyph::EMPTY,
            ],
            2,
        );
    }
    let code = c as u32;
    if code == 0x7F {
        return (
            [
                CellGlyph::from_ascii(b'^'),
                CellGlyph::from_ascii(b'?'),
                CellGlyph::EMPTY,
            ],
            2,
        );
    }
    if (0x80..=0x9F).contains(&code) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let b = code as usize;
        return (
            [
                CellGlyph::from_ascii(b'\\'),
                CellGlyph::from_ascii(HEX[b >> 4]),
                CellGlyph::from_ascii(HEX[b & 0xF]),
            ],
            3,
        );
    }
    (
        [CellGlyph::from_char(c), CellGlyph::EMPTY, CellGlyph::EMPTY],
        w.min(3),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_glyph_from_ascii_accepts_ascii() {
        assert_eq!(CellGlyph::from_ascii(b'A').as_str(), "A");
    }

    #[test]
    #[should_panic(expected = "CellGlyph::from_ascii requires ASCII byte")]
    fn cell_glyph_from_ascii_rejects_non_ascii() {
        let _ = CellGlyph::from_ascii(0x80);
    }
}
