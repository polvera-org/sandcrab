//! Optional gzip around an archive stream, and the check that a stream really ended.
//!
//! The tar reader stops at the end-of-archive marker, so on its own it never sees a gzip
//! trailer (the checksum) or the end chunk of a chunked stream. After a successful unpack the
//! receiver calls [`DecompressReader::finish`] (or [`expect_end`]), which reads on to the end
//! of the stream and fails if it was cut, corrupt, or carries data after the archive.

use std::io::{self, BufReader, Read, Write};

use flate2::{bufread::GzDecoder, write::GzEncoder};

/// Gzip level used for sync: fast, and traffic through a provider's port is billed.
pub const GZIP_LEVEL: u32 = 1;
/// Most bytes accepted after the end-of-archive marker (tar writers pad with zero blocks).
pub const MAX_TRAILING_BYTES: u64 = 1024 * 1024;

/// How an archive stream is compressed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Compression {
    #[default]
    None,
    Gzip,
}

/// The sending side: wraps the connection the packer writes to.
pub enum CompressWriter<W: Write> {
    Plain(W),
    Gzip(GzEncoder<W>),
}

impl<W: Write> CompressWriter<W> {
    pub fn new(inner: W, compression: Compression) -> Self {
        match compression {
            Compression::None => Self::Plain(inner),
            Compression::Gzip => {
                Self::Gzip(GzEncoder::new(inner, flate2::Compression::new(GZIP_LEVEL)))
            }
        }
    }

    /// Write the gzip trailer (if any) and return the connection.
    pub fn finish(self) -> io::Result<W> {
        match self {
            Self::Plain(w) => Ok(w),
            Self::Gzip(e) => e.finish(),
        }
    }
}

impl<W: Write> Write for CompressWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(w) => w.write(buf),
            Self::Gzip(e) => e.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(w) => w.flush(),
            Self::Gzip(e) => e.flush(),
        }
    }
}

/// The receiving side: wraps the connection the unpacker reads from.
///
/// With gzip the inner reader is read ahead of the gzip stream and to its end, so put a
/// [`ChunkReader`](crate::ChunkReader) (which stops at its end chunk) beneath it when the
/// connection carries more afterwards.
pub enum DecompressReader<R: Read> {
    Plain(R),
    Gzip(GzDecoder<BufReader<R>>),
}

impl<R: Read> DecompressReader<R> {
    pub fn new(inner: R, compression: Compression) -> Self {
        match compression {
            Compression::None => Self::Plain(inner),
            Compression::Gzip => Self::Gzip(GzDecoder::new(BufReader::new(inner))),
        }
    }

    /// Read to the end of the stream ([`expect_end`]) and return the connection. With gzip
    /// the inner reader must end where the gzip stream ends: anything after it is an error.
    pub fn finish(mut self) -> io::Result<R> {
        expect_end(&mut self)?;
        match self {
            Self::Plain(r) => Ok(r),
            Self::Gzip(d) => {
                let mut inner = d.into_inner();
                let mut probe = [0u8; 1];
                loop {
                    match inner.read(&mut probe) {
                        Ok(0) => return Ok(inner.into_inner()),
                        Ok(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "data after the end of the gzip stream",
                            ));
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }
}

impl<R: Read> Read for DecompressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(r) => r.read(buf),
            Self::Gzip(d) => d.read(buf),
        }
    }
}

/// Read `r` to its end. Only zero padding may follow an archive, at most
/// [`MAX_TRAILING_BYTES`] of it. Reaching the end is what verifies a gzip checksum and what
/// makes a [`ChunkReader`](crate::ChunkReader) see its end chunk.
pub fn expect_end(r: &mut impl Read) -> io::Result<()> {
    let mut buf = [0u8; 8192];
    let mut seen = 0u64;
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        seen += n as u64;
        if seen > MAX_TRAILING_BYTES || buf[..n].iter().any(|&b| b != 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "data after the end of the archive",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gz(data: &[u8]) -> Vec<u8> {
        let mut w = CompressWriter::new(Vec::new(), Compression::Gzip);
        w.write_all(data).unwrap();
        w.finish().unwrap()
    }

    #[test]
    fn gzip_round_trip() {
        let data = b"hello hello hello hello".repeat(1000);
        let wire = gz(&data);
        assert!(wire.len() < data.len() / 10);
        assert_eq!(wire[..2], [0x1f, 0x8b]);
        let mut r = DecompressReader::new(&wire[..], Compression::Gzip);
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn none_is_a_pass_through() {
        let mut w = CompressWriter::new(Vec::new(), Compression::None);
        w.write_all(b"abc").unwrap();
        let wire = w.finish().unwrap();
        assert_eq!(wire, b"abc");
        let mut out = Vec::new();
        DecompressReader::new(&wire[..], Compression::default())
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, b"abc");
    }

    #[test]
    fn finish_detects_a_cut_or_corrupt_gzip_stream() {
        let data = vec![0u8; 100_000];
        let wire = gz(&data);
        // Read only part of the content, as a tar reader that stops at its marker does.
        let partial = |wire: &[u8]| {
            let mut r = DecompressReader::new(io::Cursor::new(wire.to_vec()), Compression::Gzip);
            let mut head = [0u8; 1000];
            r.read_exact(&mut head).map(|()| r)
        };
        partial(&wire).unwrap().finish().unwrap();
        // The trailer is missing.
        let cut = &wire[..wire.len() - 4];
        assert!(partial(cut).unwrap().finish().is_err());
        // The checksum is wrong.
        let mut bad = wire.clone();
        let at = bad.len() - 8;
        bad[at] ^= 0xff;
        assert!(partial(&bad).unwrap().finish().is_err());
        // Something follows the gzip stream.
        let mut more = wire.clone();
        more.push(0);
        assert!(partial(&more).unwrap().finish().is_err());
    }

    #[test]
    fn expect_end_allows_only_bounded_zero_padding() {
        expect_end(&mut &[0u8; 4096][..]).unwrap();
        expect_end(&mut io::empty()).unwrap();
        assert!(expect_end(&mut &b"\0\0x"[..]).is_err());
        assert!(expect_end(&mut io::repeat(0).take(MAX_TRAILING_BYTES + 1)).is_err());
        // A gzip bomb of zeros after the archive is cut off at the bound.
        let bomb = gz(&vec![0u8; 8 * 1024 * 1024]);
        assert!(
            DecompressReader::new(&bomb[..], Compression::Gzip)
                .finish()
                .is_err()
        );
    }
}
