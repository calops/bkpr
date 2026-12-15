//! Ordered byte streams used only after a bulk transfer has been admitted.
//!
//! Each chunk starts with a little-endian `u64` offset and `u32` byte count.
//! Data chunks contain between one byte and 64 KiB. A zero count is FIN,
//! whose offset equals the full length and whose payload is the SHA-256 digest.

mod admission;
pub use admission::Admission;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Write};

/// Largest admitted bulk transfer, inclusive, in bytes.
pub const MAX_BYTES: u64 = crate::channels::MAX_FILE_ATTACHMENT_BYTES;
/// Largest data chunk in bytes.
pub const CHUNK_BYTES: usize = 64 * 1024;
const HEADER_BYTES: usize = 12;
const HASH_BYTES: usize = 32;

fn header(offset: u64, count: u32) -> [u8; HEADER_BYTES] {
    let mut bytes = [0; HEADER_BYTES];
    bytes[..8].copy_from_slice(&offset.to_le_bytes());
    bytes[8..].copy_from_slice(&count.to_le_bytes());
    bytes
}

fn slab(length: u64) -> Result<Vec<u8>> {
    ensure!(length <= MAX_BYTES, "bulk transfer exceeds 1 GiB");
    Ok(vec![0; length.min(CHUNK_BYTES as u64) as usize])
}

/// Send exactly `length` bytes and their SHA-256 digest, without flushing `wire`.
///
/// Rejects lengths above [`MAX_BYTES`], premature source EOF, extra source bytes,
/// and I/O errors. After checking source EOF and immediately before sending FIN,
/// calls `before_finish` with the computed digest. A callback error prevents FIN.
/// An error may leave an incomplete transfer on the wire.
pub fn send<R: Read, W: Write>(
    source: &mut R,
    wire: &mut W,
    length: u64,
    before_finish: impl FnOnce(&[u8; 32]) -> Result<()>,
) -> Result<[u8; 32]> {
    let fin = send_body(source, wire, length)?;
    before_finish(fin.digest())?;
    wire.write_all(&fin.encode()).context("writing bulk FIN")?;
    Ok(fin.digest)
}

/// A checked source's FIN, not yet written to the stream.
#[must_use = "a bulk transfer is incomplete without FIN"]
pub struct PendingFin {
    length: u64,
    digest: [u8; HASH_BYTES],
}

impl PendingFin {
    /// SHA-256 of the bytes that were sent in the body.
    pub fn digest(&self) -> &[u8; HASH_BYTES] {
        &self.digest
    }

    /// Encode the entire FIN for a caller that owns the write and receipt boundary.
    pub fn encode(&self) -> [u8; HEADER_BYTES + HASH_BYTES] {
        let mut bytes = [0; HEADER_BYTES + HASH_BYTES];
        bytes[..HEADER_BYTES].copy_from_slice(&header(self.length, 0));
        bytes[HEADER_BYTES..].copy_from_slice(&self.digest);
        bytes
    }
}

/// Ordered body framing for a transfer of exactly `length` bytes.
///
/// Callers supply ordered data chunks and write each returned header before its
/// bytes. A successful [`Self::finish`] yields the FIN to write after checking
/// the source boundary.
#[must_use = "a bulk body must finish with a FIN"]
pub struct SendFraming {
    length: u64,
    offset: u64,
    digest: Sha256,
}

impl SendFraming {
    /// Start an ordered body for exactly `length` bytes.
    pub fn new(length: u64) -> Result<Self> {
        ensure!(length <= MAX_BYTES, "bulk transfer exceeds 1 GiB");
        Ok(Self {
            length,
            offset: 0,
            digest: Sha256::new(),
        })
    }

    /// Bytes still required before the body is complete.
    pub fn remaining(&self) -> u64 {
        self.length - self.offset
    }

    /// Record one chunk and return its header for writing before the chunk bytes.
    ///
    /// Rejects empty, oversized or overrunning chunks without advancing the body.
    pub fn chunk_header(&mut self, chunk: &[u8]) -> Result<[u8; HEADER_BYTES]> {
        ensure!(!chunk.is_empty(), "bulk chunk must not be empty");
        ensure!(chunk.len() <= CHUNK_BYTES, "bulk chunk exceeds limit");
        ensure!(
            chunk.len() as u64 <= self.remaining(),
            "bulk chunk overruns transfer"
        );
        let header = header(self.offset, chunk.len() as u32);
        self.digest.update(chunk);
        self.offset += chunk.len() as u64;
        Ok(header)
    }

    /// Finish the body after exactly `length` bytes have been recorded.
    pub fn finish(self) -> Result<PendingFin> {
        ensure!(self.offset == self.length, "bulk transfer incomplete");
        Ok(PendingFin {
            length: self.length,
            digest: self.digest.finalize().into(),
        })
    }
}

/// Write exactly `length` source bytes as ordered chunks without flushing or writing FIN.
///
/// Rejects lengths above [`MAX_BYTES`], premature EOF, extra source bytes and I/O
/// errors. Only a successful return yields a FIN; on error the wire may contain
/// an incomplete body.
pub fn send_body<R: Read, W: Write>(
    source: &mut R,
    wire: &mut W,
    length: u64,
) -> Result<PendingFin> {
    let mut slab = slab(length)?;
    let mut framing = SendFraming::new(length)?;
    while framing.remaining() > 0 {
        let count = framing.remaining().min(CHUNK_BYTES as u64) as usize;
        let chunk = &mut slab[..count];
        source.read_exact(chunk).context("reading bulk source")?;
        let header = framing.chunk_header(chunk)?;
        wire.write_all(&header)
            .context("writing bulk chunk header")?;
        wire.write_all(chunk).context("writing bulk chunk")?;
    }

    loop {
        match source.read(&mut [0]) {
            Ok(0) => break,
            Ok(_) => bail!("bulk source contains more bytes than declared"),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("checking bulk source EOF"),
        }
    }
    framing.finish()
}

/// Receive exactly `length` bytes, returning the verified SHA-256 digest.
///
/// Rejects lengths above [`MAX_BYTES`], noncontiguous or oversized chunks, a
/// missing or early FIN, truncation, and digest mismatch. Consumes no bytes
/// beyond FIN. Does not flush `dest`; callers must discard any partial or
/// unverified output on error.
pub fn receive<R: Read, W: Write>(wire: &mut R, dest: &mut W, length: u64) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let declared = receive_chunks(wire, length, |chunk| {
        dest.write_all(chunk)?;
        hash.update(chunk);
        Ok(())
    })?;
    let digest: [u8; HASH_BYTES] = hash.finalize().into();
    ensure!(declared == digest, "bulk digest mismatch");
    Ok(digest)
}

/// Receive ordered chunks into storage which already hashes every byte it accepts.
/// Returns the **unverified** digest declared by FIN. The storage writer must compare
/// it with its independently computed digest before publishing any bytes.
pub fn receive_for_storage<R: Read, W: Write>(
    wire: &mut R,
    dest: &mut W,
    length: u64,
) -> Result<[u8; 32]> {
    receive_chunks(wire, length, |chunk| dest.write_all(chunk))
}

fn receive_chunks(
    wire: &mut impl Read,
    length: u64,
    mut write: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<[u8; 32]> {
    let mut slab = slab(length)?;
    let mut offset = 0;
    let mut header = [0; HEADER_BYTES];
    loop {
        wire.read_exact(&mut header)
            .context("reading bulk chunk header")?;
        let start = u64::from_le_bytes(header[..8].try_into().unwrap());
        let count = u64::from(u32::from_le_bytes(header[8..].try_into().unwrap()));
        ensure!(start == offset, "noncontiguous bulk chunk offset");
        if count == 0 {
            ensure!(offset == length, "early bulk FIN");
            let mut expected = [0; HASH_BYTES];
            wire.read_exact(&mut expected)
                .context("reading bulk FIN digest")?;
            return Ok(expected);
        }
        ensure!(count <= CHUNK_BYTES as u64, "oversized bulk chunk");
        ensure!(count <= length - offset, "bulk chunk overruns transfer");
        let chunk = &mut slab[..count as usize];
        wire.read_exact(chunk).context("reading bulk chunk")?;
        write(chunk).context("writing bulk destination")?;
        offset += count;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, io};

    #[test]
    fn sends_ordered_bounded_chunks_and_leaves_following_frames_unread() {
        let content = vec![0x6b; CHUNK_BYTES + 17];
        let length = content.len() as u64;
        let mut wire = Vec::new();
        let expected: [u8; HASH_BYTES] = Sha256::digest(&content).into();
        let digest = send(&mut content.as_slice(), &mut wire, length, |digest| {
            assert_eq!(digest, &expected);
            Ok(())
        })
        .unwrap();
        assert_eq!(digest, expected);
        assert_eq!(&wire[..HEADER_BYTES], &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        let second_header = HEADER_BYTES + CHUNK_BYTES;
        assert_eq!(
            &wire[second_header..second_header + HEADER_BYTES],
            &[0, 0, 1, 0, 0, 0, 0, 0, 17, 0, 0, 0]
        );
        let fin = second_header + HEADER_BYTES + 17;
        assert_eq!(
            &wire[fin..fin + HEADER_BYTES],
            &[17, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(&wire[fin + HEADER_BYTES..], &expected);
        wire.extend_from_slice(b"next frame");
        let mut wire = wire.as_slice();
        let mut received = Vec::new();
        assert_eq!(receive(&mut wire, &mut received, length).unwrap(), digest);
        assert_eq!(received, content);
        assert_eq!(wire, b"next frame");
    }

    #[test]
    fn send_framing_checks_chunk_bounds_and_completion() {
        assert!(SendFraming::new(MAX_BYTES + 1).is_err());
        let mut framing = SendFraming::new(2).unwrap();
        assert!(framing.chunk_header(&[]).is_err());
        assert_eq!(framing.remaining(), 2);
        assert_eq!(framing.chunk_header(&[1]).unwrap(), header(0, 1));
        assert!(framing.chunk_header(&[2, 3]).is_err());
        assert_eq!(framing.chunk_header(&[2]).unwrap(), header(1, 1));
        assert_eq!(framing.remaining(), 0);
        let fin = framing.finish().unwrap();
        assert_eq!(
            *fin.digest(),
            <[u8; HASH_BYTES]>::from(Sha256::digest([1, 2]))
        );

        let mut incomplete = SendFraming::new(2).unwrap();
        incomplete.chunk_header(&[1]).unwrap();
        assert!(incomplete.finish().is_err());
    }

    #[test]
    fn empty_source_requires_fin() {
        let mut wire = Vec::new();
        let expected: [u8; HASH_BYTES] = Sha256::digest([]).into();
        assert_eq!(
            send(&mut &[][..], &mut wire, 0, |_| Ok(())).unwrap(),
            expected
        );
        assert_eq!(&wire[..HEADER_BYTES], &[0; HEADER_BYTES]);
        assert_eq!(&wire[HEADER_BYTES..], &expected);
        let mut received = Vec::new();
        assert_eq!(
            receive(&mut wire.as_slice(), &mut received, 0).unwrap(),
            expected
        );
        assert!(received.is_empty());
        assert!(receive(&mut &[][..], &mut received, 0).is_err());
    }

    #[test]
    fn rejects_oversize_before_io_and_admits_the_inclusive_limit() {
        struct Unreadable;
        impl Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("oversized transfer performed a read")
            }
        }
        assert!(
            send(&mut Unreadable, &mut io::sink(), MAX_BYTES + 1, |_| {
                panic!("oversized transfer reached finish")
            })
            .is_err()
        );
        assert!(receive(&mut Unreadable, &mut io::sink(), MAX_BYTES + 1).is_err());

        let error = receive(&mut &[][..], &mut io::sink(), MAX_BYTES).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn rejects_malformed_chunks_before_writing_them() {
        let invalid = [
            (header(1, 1), 1),
            (header(0, 0), 1),
            (header(0, CHUNK_BYTES as u32 + 1), CHUNK_BYTES as u64 + 1),
            (header(0, 2), 1),
            (header(0, 1), 0),
        ];
        for (header, length) in invalid {
            let mut wire = header.as_slice().chain(&[42; 2][..]);
            let mut received = Vec::new();
            assert!(receive(&mut wire, &mut received, length).is_err());
            assert!(received.is_empty());
            let mut tail = Vec::new();
            wire.read_to_end(&mut tail).unwrap();
            assert_eq!(tail, [42; 2]);
        }
    }

    #[test]
    fn rejects_truncation_and_bad_digests() {
        let mut wire = Vec::new();
        send(&mut &b"abc"[..], &mut wire, 3, |_| Ok(())).unwrap();
        for end in 0..wire.len() {
            assert!(receive(&mut &wire[..end], &mut io::sink(), 3).is_err());
        }
        *wire.last_mut().unwrap() ^= 1;
        let err = receive(&mut wire.as_slice(), &mut io::sink(), 3).unwrap_err();
        assert_eq!(err.to_string(), "bulk digest mismatch");
    }

    #[test]
    fn refuses_fin_if_source_shrinks_grows_or_fails_final_check() {
        let checked = Cell::new(false);
        for mut source in [&b"ab"[..], &b"abcd"[..]] {
            let mut wire = Vec::new();
            assert!(
                send(&mut source, &mut wire, 3, |_| {
                    checked.set(true);
                    Ok(())
                })
                .is_err()
            );
            assert!(receive(&mut wire.as_slice(), &mut io::sink(), 3).is_err());
            assert!(!checked.get());
        }

        let mut wire = Vec::new();
        let err = send(&mut &b"abc"[..], &mut wire, 3, |_| {
            checked.set(true);
            bail!("source changed");
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "source changed");
        assert!(checked.get());
        assert_eq!(wire.len(), HEADER_BYTES + 3);
        assert!(receive(&mut wire.as_slice(), &mut io::sink(), 3).is_err());
    }
}
