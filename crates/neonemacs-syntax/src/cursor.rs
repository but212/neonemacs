//! Cached byte-slice cursor over [`Doc`] (`WeaveTree`).

use core::ops::Range;

use crate::Doc;

pub(crate) struct SliceCursor<'a> {
    doc: &'a Doc,
    slice_start: usize,
    slice: &'a [u8],
}

impl<'a> SliceCursor<'a> {
    pub(crate) const fn new(doc: &'a Doc) -> Self {
        Self {
            doc,
            slice_start: 0,
            slice: &[],
        }
    }

    #[inline]
    pub(crate) fn cached_slice_from(&self, offset: usize) -> Option<&'a [u8]> {
        let rel = offset.checked_sub(self.slice_start)?;
        (rel < self.slice.len()).then(|| &self.slice[rel..])
    }

    #[inline]
    pub(crate) fn seek_from(&mut self, offset: usize) -> &'a [u8] {
        (self.slice_start, self.slice) = self
            .doc
            .byte_slice_at(offset)
            .expect("offset within document");
        &self.slice[offset - self.slice_start..]
    }

    #[inline]
    pub(crate) fn slice_from(&mut self, offset: usize) -> &'a [u8] {
        self.cached_slice_from(offset)
            .unwrap_or_else(|| self.seek_from(offset))
    }

    #[inline]
    pub(crate) fn byte_at(&mut self, offset: usize) -> u8 {
        self.slice_from(offset)[0]
    }

    pub(crate) fn with_range_bytes<R>(
        &mut self,
        range: Range<usize>,
        f: impl FnOnce(&[u8]) -> R,
    ) -> R {
        let offset = range.start;
        let count = range.end - range.start;
        if let Some(tail) = self.cached_slice_from(offset)
            && count <= tail.len()
        {
            return f(&tail[..count]);
        }
        let mut copy_into = |dst: &mut [u8]| {
            let mut copied = 0;
            while copied < dst.len() {
                let tail = self.slice_from(offset + copied);
                let take = (dst.len() - copied).min(tail.len());
                dst[copied..copied + take].copy_from_slice(&tail[..take]);
                copied += take;
            }
        };
        if count <= 256 {
            let mut buf = [0u8; 256];
            copy_into(&mut buf[..count]);
            f(&buf[..count])
        } else {
            let mut buf = alloc::vec![0u8; count];
            copy_into(&mut buf);
            f(&buf)
        }
    }
}
