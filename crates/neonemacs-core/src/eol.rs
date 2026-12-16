use crate::{Doc, DocBuilder};
use alloc::vec::Vec;
use core::ops::ControlFlow;
use memchr::memchr_iter;
use triomphe::AllocError;

/// End-of-line mode.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eol {
    #[default]
    Lf,
    Crlf,
}

impl Eol {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "lf",
            Self::Crlf => "crlf",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "lf" => Some(Self::Lf),
            "crlf" => Some(Self::Crlf),
            _ => None,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lf => "LF",
            Self::Crlf => "CRLF",
        }
    }

    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Lf => Self::Crlf,
            Self::Crlf => Self::Lf,
        }
    }
}

/// Streams `doc` encoded with `eol` line endings into `emit`.
///
/// # Errors
/// Returns the first error produced by `emit`.
///
/// # Panics
///
/// Panics only if internal `Doc` full-range invariants are violated.
pub fn encode_doc_eol<E>(
    doc: &Doc,
    eol: Eol,
    mut emit: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), E> {
    let flow = doc
        .try_for_each_slice(0..doc.total_bytes(), |chunk| {
            let res = match eol {
                Eol::Lf => emit(chunk),
                Eol::Crlf => {
                    let mut last = 0;
                    let mut err = None;
                    for i in memchr_iter(b'\n', chunk) {
                        if let Err(e) = emit(&chunk[last..i]).and_then(|()| emit(b"\r\n")) {
                            err = Some(e);
                            break;
                        }
                        last = i + 1;
                    }
                    match err {
                        Some(e) => Err(e),
                        None if last < chunk.len() => emit(&chunk[last..]),
                        None => Ok(()),
                    }
                }
            };
            match res {
                Ok(()) => ControlFlow::Continue(()),
                Err(e) => ControlFlow::Break(e),
            }
        })
        .expect("full range is valid");
    match flow {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(e) => Err(e),
    }
}

/// Streams raw file chunks into a `Doc` while detecting and normalizing CRLF line endings.
#[derive(Debug, Default)]
pub struct EolStreamDecoder {
    lf: usize,
    crlf: usize,
    pending_cr: bool,
    builder: DocBuilder,
}

impl EolStreamDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes a chunk.
    ///
    /// # Errors
    ///
    /// Returns `AllocError` if normalization or slice allocation fails.
    pub fn try_push_chunk(mut self, chunk: &[u8]) -> Result<Self, AllocError> {
        if chunk.is_empty() {
            return Ok(self);
        }
        if self.pending_cr {
            self.pending_cr = false;
            if chunk[0] == b'\n' {
                self.crlf += 1;
            } else {
                self.builder = self.builder.try_push_bytes(b"\r")?;
            }
        }
        let body = if chunk.last() == Some(&b'\r') {
            self.pending_cr = true;
            &chunk[..chunk.len() - 1]
        } else {
            chunk
        };
        if body.is_empty() {
            return Ok(self);
        }

        self.lf += memchr_iter(b'\n', body).count();
        let crlf = || memchr_iter(b'\r', body).filter(|&i| body.get(i + 1) == Some(&b'\n'));
        let chunk_crlf = crlf().count();
        self.crlf += chunk_crlf;

        if chunk_crlf == 0 {
            self.builder = self.builder.try_push_bytes(body)?;
            return Ok(self);
        }

        let mut normalized = Vec::new();
        normalized
            .try_reserve_exact(body.len() - chunk_crlf)
            .map_err(|_| AllocError)?;
        let mut last = 0;
        for i in crlf() {
            normalized.extend_from_slice(&body[last..i]);
            last = i + 1;
        }
        normalized.extend_from_slice(&body[last..]);
        self.builder = self.builder.try_push_bytes(&normalized)?;
        Ok(self)
    }

    /// Finalizes the decoded document.
    ///
    /// # Errors
    ///
    /// Returns `AllocError` if document allocation fails.
    pub fn try_finish(mut self) -> Result<(Doc, Option<Eol>), AllocError> {
        if self.pending_cr {
            self.builder = self.builder.try_push_bytes(b"\r")?;
        }
        let lone_lf = self.lf.saturating_sub(self.crlf);
        let eol = if self.lf == 0 {
            None
        } else if self.crlf > lone_lf {
            Some(Eol::Crlf)
        } else {
            Some(Eol::Lf)
        };
        Ok((self.builder.try_finish()?, eol))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Unit;

    #[test]
    fn decode_detects_eol_and_normalizes_line_endings() {
        let cases: &[(&[u8], Eol, Eol, &[u8])] = &[
            (b"a\r\nb\r\n", Eol::Lf, Eol::Crlf, b"a\nb\n"),
            (b"abc", Eol::Crlf, Eol::Crlf, b"abc"),
            (b"", Eol::Crlf, Eol::Crlf, b""),
            (b"a\nb\n", Eol::Crlf, Eol::Lf, b"a\nb\n"),
            (b"a\nb\n", Eol::Lf, Eol::Lf, b"a\nb\n"),
            (b"a\rb", Eol::Lf, Eol::Lf, b"a\rb"),
            (b"", Eol::Lf, Eol::Lf, b""),
            // 2 CRLF vs 1 LF -> CRLF mode
            (b"a\r\nb\r\nc\n", Eol::Lf, Eol::Crlf, b"a\nb\nc\n"),
            // 1 CRLF vs 1 LF -> tie -> LF mode
            (b"a\r\nb\n", Eol::Lf, Eol::Lf, b"a\nb\n"),
            // 1 CRLF vs 2 LF -> LF mode
            (b"a\r\nb\nc\n", Eol::Lf, Eol::Lf, b"a\nb\nc\n"),
            // Double CR before LF keeps one CR
            (b"a\r\r\n", Eol::Lf, Eol::Crlf, b"a\r\n"),
            // Standalone CR preserved in memory
            (b"a\rb\r\n", Eol::Lf, Eol::Crlf, b"a\rb\n"),
        ];
        for &(raw, default_eol, expected_eol, expected_bytes) in cases {
            let (doc, eol) = EolStreamDecoder::new()
                .try_push_chunk(raw)
                .unwrap()
                .try_finish()
                .unwrap();
            assert_eq!(
                eol.unwrap_or(default_eol),
                expected_eol,
                "raw={raw:?} default={default_eol:?}"
            );
            assert_eq!(
                doc,
                Doc::from_bytes(expected_bytes),
                "raw={raw:?} default={default_eol:?}"
            );
        }
    }

    #[test]
    fn as_str_and_parse_round_trip() {
        for (eol, name) in [(Eol::Lf, "lf"), (Eol::Crlf, "crlf")] {
            assert_eq!(eol.as_str(), name);
            assert_eq!(Eol::parse(name), Some(eol));
        }
        assert_eq!(Eol::parse("cr"), None);
        assert_eq!(Eol::parse("LF"), None);
    }

    #[test]
    fn labels_name_each_mode() {
        assert_eq!(Eol::Lf.label(), "LF");
        assert_eq!(Eol::Crlf.label(), "CRLF");
    }

    #[test]
    fn toggled_flips_between_eol_mode() {
        assert_eq!(Eol::Lf.toggled(), Eol::Crlf);
        assert_eq!(Eol::Crlf.toggled(), Eol::Lf);
        assert_eq!(Eol::default().toggled().toggled(), Eol::default());
    }

    #[test]
    fn stream_decoder_handles_split_crlf_and_trailing_cr() {
        let dec = EolStreamDecoder::new()
            .try_push_chunk(b"a\r")
            .unwrap()
            .try_push_chunk(b"\nb\r")
            .unwrap()
            .try_push_chunk(b"c\r")
            .unwrap();
        let (doc, eol) = dec.try_finish().unwrap();
        assert_eq!(eol, Some(Eol::Crlf));
        assert_eq!(doc, Doc::from_bytes(b"a\nb\rc\r"));
    }

    #[test]
    fn mixed_endings_decode_identically_across_all_chunk_splits() {
        let raw = b"a\r\r\nb\nc\r\n\r";
        let expected = Doc::from_bytes(b"a\r\nb\nc\n\r");
        for cuts in 0..(1 << (raw.len() - 1)) {
            let mut decoder = EolStreamDecoder::new();
            let mut start = 0;
            for end in 1..raw.len() {
                if cuts & (1 << (end - 1)) != 0 {
                    decoder = decoder.try_push_chunk(&raw[start..end]).unwrap();
                    decoder = decoder.try_push_chunk(b"").unwrap();
                    start = end;
                }
            }
            let (doc, eol) = decoder
                .try_push_chunk(&raw[start..])
                .unwrap()
                .try_finish()
                .unwrap();
            assert_eq!(eol, Some(Eol::Crlf), "cuts={cuts:b}");
            assert_eq!(doc, expected, "cuts={cuts:b}");
        }
    }

    #[test]
    fn stream_decoder_preserves_multibyte_utf8_across_chunks() {
        let (doc, eol) = EolStreamDecoder::new()
            .try_push_chunk(&[0xEA])
            .unwrap()
            .try_push_chunk(&[0xB0, 0x80, b'\r'])
            .unwrap()
            .try_push_chunk(b"\n")
            .unwrap()
            .try_finish()
            .unwrap();
        assert_eq!(eol, Some(Eol::Crlf));
        assert_eq!(doc.decode_at(0), Some((Unit::Char('가'), 3)));
        assert!(!doc.is_boundary(1));
        assert!(!doc.is_boundary(2));
        assert_eq!(doc, Doc::from_bytes("가\n".as_bytes()));
    }
}
