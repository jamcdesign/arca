//! Files stored compressed by macOS ("decmpfs"). The data fork is empty; the
//! contents live in the `com.apple.decmpfs` attribute or, in 64 KiB chunks, in the
//! `com.apple.ResourceFork` attribute. See docs/apfs-compression-unicode.md.
//!
//! Supported: uncompressed (types 1, 9, 10) and LZVN (types 7, 8). Other codecs
//! are refused rather than guessed at.

use crate::volume::{Inode, Volume, Xattr, DECMPFS_XATTR};
use crate::{u32_at, u64_at, Error, Result};

/// BSD flag that marks an inode as compressed. The attribute alone does not.
pub const UF_COMPRESSED: u32 = 0x20;

const DECMPFS_MAGIC: u32 = 0x636D_7066;
const HEADER_LEN: usize = 16;
const RESOURCE_FORK_XATTR: &str = "com.apple.ResourceFork";

const TYPE_RAW_INLINE: u32 = 1;
const TYPE_LZVN_INLINE: u32 = 7;
const TYPE_LZVN_FORK: u32 = 8;
const TYPE_STORED_INLINE: u32 = 9;
const TYPE_STORED_FORK: u32 = 10;
/// Placeholders for files whose contents are only in a cloud service.
const TYPE_DATALESS: u32 = 0x8000_0001;
const TYPE_DATALESS_PACKAGE: u32 = 0x8000_0002;

const MAX_DECMPFS_XATTR_LEN: u64 = 65536;
const CHUNK_LEN: u64 = 65536;
/// A compressed chunk is at most a marker byte plus the chunk; macOS may leave
/// some slack after it.
const MAX_STORED_CHUNK_LEN: u64 = 2 * CHUNK_LEN;
/// Inline payloads fit in one attribute, so they expand to little.
const MAX_INLINE_SIZE: u64 = 16 << 20;
/// LZVN marker for a chunk stored without compression.
const LZVN_STORED_MARKER: u8 = 0x06;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: u32,
    /// Size of the file's contents once expanded.
    pub size: u64,
}

impl Header {
    pub fn is_dataless(&self) -> bool {
        matches!(self.kind, TYPE_DATALESS | TYPE_DATALESS_PACKAGE)
    }
}

/// The most recently decoded chunk, so sequential reads decode each chunk once.
pub(crate) struct ChunkCache {
    ino: u64,
    index: u64,
    data: Vec<u8>,
}

fn corrupt(ino: u64, what: &str) -> Error {
    Error::Corrupt(format!("compressed file {ino}: {what}"))
}

#[derive(Clone, Copy)]
enum Codec {
    Lzvn,
    Stored,
}

/// Expands one chunk, which must decode to exactly `expected` bytes.
fn decode_chunk(ino: u64, codec: Codec, chunk: &[u8], expected: usize) -> Result<Vec<u8>> {
    let stored = |chunk: &[u8]| match chunk.get(1..) {
        Some(body) if body.len() >= expected => Ok(body[..expected].to_vec()),
        _ => Err(corrupt(ino, "stored chunk is too short")),
    };
    match codec {
        Codec::Stored => stored(chunk),
        Codec::Lzvn if chunk.first() == Some(&LZVN_STORED_MARKER) => stored(chunk),
        Codec::Lzvn => {
            let mut out = vec![0u8; expected];
            match lzvn::decode_into(chunk, &mut out) {
                Ok(n) if n == expected => Ok(out),
                Ok(_) => Err(corrupt(ino, "chunk expands to the wrong length")),
                Err(e) => Err(corrupt(ino, &e.to_string())),
            }
        }
    }
}

impl<'c> Volume<'c> {
    /// The compression header of `ino`, if it has the attribute.
    pub fn compression_header(&self, ino: u64) -> Result<Option<Header>> {
        let Some(attr) = self.xattr(ino, DECMPFS_XATTR)? else {
            return Ok(None);
        };
        Ok(Some(self.parse_header(ino, &self.read_decmpfs(ino, &attr)?)?))
    }

    /// The compression attribute's value. macOS never makes it larger than a few
    /// kilobytes, so a huge one is damage, not something to load.
    fn read_decmpfs(&self, ino: u64, attr: &Xattr) -> Result<Vec<u8>> {
        if matches!(attr, Xattr::Stream { size, .. } if *size > MAX_DECMPFS_XATTR_LEN) {
            return Err(corrupt(ino, "compression attribute is implausibly large"));
        }
        self.read_xattr(attr)
    }

    fn parse_header(&self, ino: u64, data: &[u8]) -> Result<Header> {
        if data.len() < HEADER_LEN || u32_at(data, 0) != DECMPFS_MAGIC {
            return Err(corrupt(ino, "bad compression header"));
        }
        let kind = u32_at(data, 4);
        let mut size = u64_at(data, 8);
        if kind == TYPE_DATALESS_PACKAGE {
            // The upper 24 bits count the package's children.
            size &= (1 << 40) - 1;
        }
        Ok(Header { kind, size })
    }

    fn read_fork(&self, fork: &Xattr, offset: u64, buf: &mut [u8]) -> Result<()> {
        let short = || Error::Corrupt("resource fork is shorter than its chunk table says".into());
        match fork {
            Xattr::Embedded(data) => {
                let start = usize::try_from(offset).map_err(|_| short())?;
                let bytes = start
                    .checked_add(buf.len())
                    .and_then(|end| data.get(start..end))
                    .ok_or_else(short)?;
                buf.copy_from_slice(bytes);
            }
            Xattr::Stream { id, size } => {
                if self.read_stream(*id, *size, offset, buf)? != buf.len() {
                    return Err(short());
                }
            }
        }
        Ok(())
    }

    /// Reads from a file whose inode has `UF_COMPRESSED`.
    pub(crate) fn read_compressed(
        &self,
        inode: &Inode,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize> {
        let ino = inode.ino;
        let attr = self
            .xattr(ino, DECMPFS_XATTR)?
            .ok_or_else(|| corrupt(ino, "flagged compressed but has no compression attribute"))?;
        let data = self.read_decmpfs(ino, &attr)?;
        let header = self.parse_header(ino, &data)?;
        if header.is_dataless() {
            return Err(Error::Offline);
        }
        if offset >= header.size {
            return Ok(0);
        }
        let total = buf.len().min(usize::try_from(header.size - offset).unwrap_or(usize::MAX));
        let payload = &data[HEADER_LEN..];

        let inline_codec = match header.kind {
            TYPE_RAW_INLINE => None,
            TYPE_LZVN_INLINE => Some(Codec::Lzvn),
            TYPE_STORED_INLINE => Some(Codec::Stored),
            TYPE_LZVN_FORK => return self.read_chunked(ino, Codec::Lzvn, header.size, offset, &mut buf[..total]),
            TYPE_STORED_FORK => return self.read_chunked(ino, Codec::Stored, header.size, offset, &mut buf[..total]),
            other => return Err(Error::Unsupported(format!("compression type {other}"))),
        };
        if header.size > MAX_INLINE_SIZE {
            return Err(corrupt(ino, "inline contents are implausibly large"));
        }
        let size = header.size as usize;
        let whole = match inline_codec {
            Some(codec) => decode_chunk(ino, codec, payload, size)?,
            None if payload.len() >= size => payload[..size].to_vec(),
            None => return Err(corrupt(ino, "inline contents are too short")),
        };
        let start = offset as usize;
        buf[..total].copy_from_slice(&whole[start..start + total]);
        Ok(total)
    }

    /// Reads from contents kept in the resource fork as a table of chunk offsets
    /// followed by the chunks, each expanding to 64 KiB (the last one to less).
    fn read_chunked(
        &self,
        ino: u64,
        codec: Codec,
        size: u64,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize> {
        let fork = self
            .xattr(ino, RESOURCE_FORK_XATTR)?
            .ok_or_else(|| corrupt(ino, "no resource fork"))?;
        let fork_size = match &fork {
            Xattr::Embedded(data) => data.len() as u64,
            Xattr::Stream { size, .. } => *size,
        };
        let chunks = size.div_ceil(CHUNK_LEN);
        let table_len = (chunks + 1) * 4;
        if table_len > fork_size {
            return Err(corrupt(ino, "chunk table does not fit in the resource fork"));
        }

        let mut done = 0;
        while done < buf.len() {
            let pos = offset + done as u64;
            let index = pos / CHUNK_LEN;
            let within = (pos % CHUNK_LEN) as usize;

            // The cache holds only fully decoded chunks, so it is still good after
            // a panic elsewhere.
            let mut cache = self.chunk_cache.lock().unwrap_or_else(|e| e.into_inner());
            let hit = matches!(&*cache, Some(c) if c.ino == ino && c.index == index);
            if !hit {
                let mut bounds = [0u8; 8];
                self.read_fork(&fork, index * 4, &mut bounds)?;
                let (start, end) = (u32_at(&bounds, 0) as u64, u32_at(&bounds, 4) as u64);
                if start < table_len || end < start || end > fork_size || end - start > MAX_STORED_CHUNK_LEN
                {
                    return Err(corrupt(ino, "chunk table entry out of range"));
                }
                let mut raw = vec![0u8; (end - start) as usize];
                self.read_fork(&fork, start, &mut raw)?;
                let expected = CHUNK_LEN.min(size - index * CHUNK_LEN) as usize;
                let data = decode_chunk(ino, codec, &raw, expected)?;
                *cache = Some(ChunkCache { ino, index, data });
            }
            let chunk = &cache.as_ref().expect("filled above").data;
            let run = (chunk.len() - within).min(buf.len() - done);
            buf[done..done + run].copy_from_slice(&chunk[within..within + run]);
            done += run;
        }
        Ok(done)
    }
}
