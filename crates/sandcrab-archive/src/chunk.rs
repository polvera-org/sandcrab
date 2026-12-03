//! Chunk framing of an archive on a connection without half-close (a WebSocket).
//!
//! Each chunk is a `u32` big-endian length, then that many bytes, at most
//! [`MAX_CHUNK_LEN`]. A length of 0 ends the archive. A sender that fails mid-way closes the
//! connection without the end chunk, and the receiver treats that as a failed transfer:
//! [`ChunkReader`] returns an error, never a clean end of stream.
//!
//! Blocking `Read` / `Write` adapters, plus the two header functions for callers that frame
//! on an async connection themselves.

use std::io::{self, Read, Write};

/// Most payload bytes of one chunk (256 KiB).
pub const MAX_CHUNK_LEN: usize = 256 * 1024;
/// Bytes of a chunk header.
pub const CHUNK_HEADER_LEN: usize = 4;
/// The chunk that ends an archive.
pub const END_CHUNK: [u8; CHUNK_HEADER_LEN] = [0; CHUNK_HEADER_LEN];

/// Header of a data chunk of `len` bytes (`1..=MAX_CHUNK_LEN`).
pub fn encode_chunk_header(len: usize) -> io::Result<[u8; CHUNK_HEADER_LEN]> {
    match u32::try_from(len) {
        Ok(n) if len != 0 && len <= MAX_CHUNK_LEN => Ok(n.to_be_bytes()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("chunk of {len} bytes (must be 1 to {MAX_CHUNK_LEN})"),
        )),
    }
}

/// Payload length a header announces; `None` is the end chunk. Over-long chunks are refused.
pub fn decode_chunk_header(header: [u8; CHUNK_HEADER_LEN]) -> io::Result<Option<usize>> {
    let len = usize::try_from(u32::from_be_bytes(header)).unwrap_or(usize::MAX);
    if len > MAX_CHUNK_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("chunk of {len} bytes is over the limit of {MAX_CHUNK_LEN}"),
        ));
    }
    Ok((len != 0).then_some(len))
}

fn truncated() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "chunk stream ended without the end chunk (transfer interrupted?)",
    )
}

/// Writes a byte stream as chunks. Call [`Self::finish`] to send the end chunk; dropping the
/// writer without it leaves the stream unterminated, which the reader reports as a failure.
#[derive(Debug)]
pub struct ChunkWriter<W: Write> {
    inner: W,
    buf: Vec<u8>,
}

impl<W: Write> ChunkWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(MAX_CHUNK_LEN),
        }
    }

    fn emit(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        self.inner
            .write_all(&encode_chunk_header(self.buf.len())?)?;
        self.inner.write_all(&self.buf)?;
        self.buf.clear();
        Ok(())
    }

    /// Send what is buffered, then the end chunk; returns the connection.
    pub fn finish(mut self) -> io::Result<W> {
        self.emit()?;
        self.inner.write_all(&END_CHUNK)?;
        self.inner.flush()?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for ChunkWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(MAX_CHUNK_LEN - self.buf.len());
        self.buf.extend_from_slice(&data[..n]);
        if self.buf.len() == MAX_CHUNK_LEN {
            self.emit()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.emit()?;
        self.inner.flush()
    }
}

/// Reads a chunked byte stream. Yields end of stream only after the end chunk; it never
/// reads a byte past it, so the connection can carry a final frame afterwards.
#[derive(Debug)]
pub struct ChunkReader<R: Read> {
    inner: R,
    /// Payload bytes left in the current chunk.
    remaining: usize,
    finished: bool,
}

impl<R: Read> ChunkReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            remaining: 0,
            finished: false,
        }
    }

    /// Was the end chunk read?
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// The connection, once the end chunk was read; an error before that.
    pub fn finish(self) -> io::Result<R> {
        if self.finished {
            Ok(self.inner)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "chunk stream was not read to its end chunk",
            ))
        }
    }
}

impl<R: Read> Read for ChunkReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.finished || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut header = [0u8; CHUNK_HEADER_LEN];
            self.inner.read_exact(&mut header).map_err(|e| {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    truncated()
                } else {
                    e
                }
            })?;
            match decode_chunk_header(header)? {
                Some(len) => self.remaining = len,
                None => {
                    self.finished = true;
                    return Ok(0);
                }
            }
        }
        let want = buf.len().min(self.remaining);
        let n = loop {
            match self.inner.read(&mut buf[..want]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                r => break r?,
            }
        };
        if n == 0 {
            return Err(truncated());
        }
        self.remaining -= n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(data: &[u8]) -> Vec<u8> {
        let mut w = ChunkWriter::new(Vec::new());
        w.write_all(data).unwrap();
        w.finish().unwrap()
    }

    #[test]
    fn round_trip_and_chunk_sizes() {
        let data: Vec<u8> = (0..(2 * MAX_CHUNK_LEN + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let wire = frame(&data);
        // Two full chunks, one of 123 bytes, the end chunk.
        assert_eq!(wire.len(), data.len() + 4 * CHUNK_HEADER_LEN);
        assert_eq!(wire[..4], (MAX_CHUNK_LEN as u32).to_be_bytes());
        assert_eq!(wire[wire.len() - 4..], END_CHUNK);
        let mut r = ChunkReader::new(&wire[..]);
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
        assert!(r.is_finished());
        r.finish().unwrap();
    }

    #[test]
    fn empty_stream_is_one_end_chunk() {
        let wire = frame(b"");
        assert_eq!(wire, END_CHUNK);
        let mut out = Vec::new();
        ChunkReader::new(&wire[..]).read_to_end(&mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn flush_sends_a_short_chunk() {
        let mut w = ChunkWriter::new(Vec::new());
        w.write_all(b"abc").unwrap();
        w.flush().unwrap();
        w.flush().unwrap(); // nothing buffered: no empty chunk, which would end the stream
        w.write_all(b"de").unwrap();
        let wire = w.finish().unwrap();
        assert_eq!(wire, b"\0\0\0\x03abc\0\0\0\x02de\0\0\0\0");
    }

    #[test]
    fn reader_stops_at_the_end_chunk() {
        let mut wire = frame(b"payload");
        wire.extend_from_slice(b"{\"final\":true}");
        let mut src = &wire[..];
        let mut r = ChunkReader::new(&mut src);
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"payload");
        r.finish().unwrap();
        assert_eq!(src, b"{\"final\":true}", "nothing read past the end chunk");
    }

    #[test]
    fn every_truncation_is_an_error() {
        let wire = frame(&[7u8; 1000]);
        for cut in 0..wire.len() {
            let mut r = ChunkReader::new(&wire[..cut]);
            let err = r.read_to_end(&mut Vec::new()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
            assert!(!r.is_finished());
            assert!(r.finish().is_err());
        }
    }

    #[test]
    fn oversized_chunk_is_refused() {
        let mut wire = (MAX_CHUNK_LEN as u32 + 1).to_be_bytes().to_vec();
        wire.extend(std::iter::repeat_n(0u8, MAX_CHUNK_LEN + 1));
        let err = ChunkReader::new(&wire[..])
            .read_to_end(&mut Vec::new())
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(encode_chunk_header(MAX_CHUNK_LEN + 1).is_err());
        assert!(encode_chunk_header(0).is_err());
        assert_eq!(decode_chunk_header(END_CHUNK).unwrap(), None);
        assert_eq!(
            decode_chunk_header(encode_chunk_header(MAX_CHUNK_LEN).unwrap()).unwrap(),
            Some(MAX_CHUNK_LEN)
        );
    }
}
