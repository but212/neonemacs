//! Bounded, chunked file reading primitives.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

/// Outcome of opening and reading a file with an upfront size limit.
pub enum BoundedRead<T> {
    Missing,
    TooLarge { len: u64, max_size: u64 },
    Loaded { value: T, metadata: fs::Metadata },
}

/// Streams `reader` in 64 KiB buffered chunks through a fallible accumulator `step`.
///
/// Retries `ErrorKind::Interrupted` and converts `step` errors using `map_err`.
pub fn read_chunks<B, E>(
    reader: impl Read,
    mut acc: B,
    mut step: impl FnMut(B, &[u8]) -> Result<B, E>,
    mut map_err: impl FnMut(E) -> io::Error,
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
        acc = step(acc, buf).map_err(&mut map_err)?;
        reader.consume(len);
    }
}

/// Opens `path`, rejects files larger than `max_size` before reading, and
/// streams up to `len` bytes through `read_body`.
pub fn read_bounded<T>(
    path: &Path,
    max_size: u64,
    read_body: impl FnOnce(io::Take<&mut File>) -> io::Result<T>,
) -> io::Result<BoundedRead<T>> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BoundedRead::Missing),
        Err(e) => return Err(e),
    };
    let metadata = file.metadata()?;
    let len = metadata.len();
    if len > max_size {
        return Ok(BoundedRead::TooLarge { len, max_size });
    }
    let value = read_body(Read::by_ref(&mut file).take(len))?;
    Ok(BoundedRead::Loaded { value, metadata })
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
        let out = read_chunks(
            reader,
            Vec::new(),
            |mut acc, chunk| -> Result<Vec<u8>, ()> {
                acc.extend_from_slice(chunk);
                Ok(acc)
            },
            |()| io::Error::other("unreachable"),
        )
        .unwrap();
        assert_eq!(out, b"hello");
    }
}
