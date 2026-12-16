//! Chunked file reading primitives.

use std::io::{self, BufRead, BufReader, Read};

/// Streams `reader` in 64 KiB buffered chunks through a fallible accumulator `step`.
///
/// Retries `ErrorKind::Interrupted`.
pub fn read_chunks<B>(
    reader: impl Read,
    mut acc: B,
    mut step: impl FnMut(B, &[u8]) -> io::Result<B>,
) -> io::Result<B> {
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(acc);
        }
        let len = buf.len();
        acc = step(acc, buf)?;
        reader.consume(len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_chunks_retries_on_interrupted() {
        struct FlakyReader {
            interrupted_once: bool,
            data: &'static [u8],
            pos: usize,
        }
        impl Read for FlakyReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted_once {
                    self.interrupted_once = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                let n = buf.len().min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        let reader = FlakyReader {
            interrupted_once: false,
            data: b"hello",
            pos: 0,
        };
        let out = read_chunks(reader, Vec::new(), |mut acc, chunk| {
            acc.extend_from_slice(chunk);
            Ok(acc)
        })
        .unwrap();
        assert_eq!(out, b"hello");
    }
}
