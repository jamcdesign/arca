//! Writing to APFS. See docs/apfs-write-spec.md.
//!
//! Every change is first worked out in memory as a [`Commit`]: the complete list
//! of blocks to write, in the two phases that make it crash-safe. Only then is it
//! applied to a device. That keeps the dangerous part small and lets tests cut
//! the power between any two writes.
//!
//! So far there is one transaction: the empty one, which writes a new checkpoint
//! without changing any file. It only writes into the checkpoint areas.

#![forbid(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use arca_core::checksum;
use arca_core::container::{Container, NX_MAGIC};
use arca_core::gpt;
use arca_core::source::{BlockSource, FileSource, SubSource};
use arca_core::{Error, Result};

const MAP_HEADER_LEN: usize = 40;
const MAPPING_LEN: usize = 40;
const CHECKPOINT_MAP_TYPE: u32 = 0x4000_000C;
const CHECKPOINT_MAP_LAST: u32 = 0x1;
const AREA_NONCONTIGUOUS: u32 = 0x8000_0000;
/// Set by Apple's tools; must be cleared by whoever modifies the container.
const NX_RESERVED_2: u64 = 0x2;

// Offsets in an object header and in `nx_superblock_t`.
const O_OID: usize = 8;
const O_XID: usize = 16;
const O_TYPE: usize = 24;
const NX_MAGIC_AT: usize = 32;
const NX_NEXT_XID: usize = 96;
const NX_XP_DESC_NEXT: usize = 128;
const NX_XP_DATA_NEXT: usize = 132;
const NX_XP_DESC_INDEX: usize = 136;
const NX_XP_DESC_LEN: usize = 140;
const NX_XP_DATA_INDEX: usize = 144;
const NX_XP_DATA_LEN: usize = 148;
const NX_TEST_TYPE: usize = 176;
const NX_FLAGS: usize = 1264;

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Stores the checksum of an object in its first 8 bytes.
fn seal(object: &mut [u8]) {
    let sum = checksum::fletcher64(&object[8..]);
    put_u64(object, 0, sum);
}

fn refuse(why: impl Into<String>) -> Error {
    Error::Unsupported(format!("will not write: {}", why.into()))
}

/// One block to write: its number in the container and its contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockWrite {
    pub block: u64,
    pub data: Vec<u8>,
}

/// A transaction, ready to be written.
#[derive(Debug, Clone)]
pub struct Commit {
    pub xid: u64,
    pub block_size: u32,
    /// Everything but the superblock. Any order; none of it is reachable from the
    /// previous checkpoint.
    pub phase_a: Vec<BlockWrite>,
    /// The new container superblock. Writing it is the commit.
    pub superblock: BlockWrite,
}

/// Works out an empty transaction on top of the checkpoint `c` was opened at:
/// the same file system, one transaction later.
pub fn plan_empty_checkpoint(c: &Container) -> Result<Commit> {
    let sb = c.superblock();
    let block_size = sb.block_size as usize;
    if (sb.xp_desc_blocks | sb.xp_data_blocks) & AREA_NONCONTIGUOUS != 0 {
        return Err(refuse("checkpoint areas are not contiguous"));
    }
    let desc_blocks = sb.xp_desc_blocks as u64;
    let data_blocks = sb.xp_data_blocks as u64;
    let (desc_index, desc_len) = (sb.xp_desc_index as u64, sb.xp_desc_len as u64);
    let (data_index, data_len) = (sb.xp_data_index as u64, sb.xp_data_len as u64);
    if desc_len < 2 || desc_len > desc_blocks || data_len > data_blocks || data_blocks == 0 {
        return Err(Error::Corrupt("checkpoint lengths".into()));
    }

    // The superblock we build on, byte for byte.
    let old_block = sb.xp_desc_base + (desc_index + desc_len - 1) % desc_blocks;
    let old = c.read_block(old_block)?;
    if !checksum::verify(&old) {
        return Err(Error::BadChecksum { block: old_block });
    }
    if old.len() < NX_FLAGS + 8 || u32_at(&old, NX_MAGIC_AT) != NX_MAGIC || u64_at(&old, O_OID) != 1 || u64_at(&old, O_XID) != c.xid() {
        return Err(Error::Corrupt("the latest superblock is not where the checkpoint says".into()));
    }
    let xid = c.xid().checked_add(1).ok_or_else(|| refuse("transaction ids exhausted"))?;
    let desc_next = u32_at(&old, NX_XP_DESC_NEXT) as u64;
    let data_next = u32_at(&old, NX_XP_DATA_NEXT) as u64;
    if u64_at(&old, NX_NEXT_XID) != xid {
        return Err(refuse("the next transaction id is not the expected one"));
    }
    if desc_next != (desc_index + desc_len) % desc_blocks || data_next != (data_index + data_len) % data_blocks {
        return Err(refuse("the checkpoint areas do not continue where the last checkpoint ended"));
    }
    if u32_at(&old, NX_TEST_TYPE) != 0 {
        return Err(refuse("container is marked as a test container"));
    }

    // The checkpoint's mappings, in order.
    let mut mappings: Vec<Vec<u8>> = Vec::new();
    for k in 0..desc_len - 1 {
        let map = c.read_object(sb.xp_desc_base + (desc_index + k) % desc_blocks)?;
        let count = u32_at(&map, 36) as usize;
        let is_last = u32_at(&map, 32) & CHECKPOINT_MAP_LAST != 0;
        if count > (block_size - MAP_HEADER_LEN) / MAPPING_LEN || is_last != (k == desc_len - 2) {
            return Err(Error::Corrupt("checkpoint map".into()));
        }
        for i in 0..count {
            let at = MAP_HEADER_LEN + i * MAPPING_LEN;
            mappings.push(map[at..at + MAPPING_LEN].to_vec());
        }
    }
    if mappings.is_empty() {
        return Err(Error::Corrupt("checkpoint without ephemeral objects".into()));
    }

    // Every ephemeral object again, stamped with the new transaction, laid out
    // one after another from where the data area continues.
    let mut phase_a = Vec::new();
    let mut position = data_next;
    let mut new_data_len = 0u64;
    for mapping in &mut mappings {
        let oid = u64_at(mapping, 24);
        let mut object = c.read_ephemeral(oid)?;
        if object.len() != u32_at(mapping, 8) as usize || object.len() % block_size != 0 {
            return Err(Error::Corrupt(format!("size of ephemeral object {oid}")));
        }
        put_u64(&mut object, O_XID, xid);
        seal(&mut object);
        put_u64(mapping, 32, sb.xp_data_base + position);
        for chunk in object.chunks(block_size) {
            phase_a.push(BlockWrite { block: sb.xp_data_base + position, data: chunk.to_vec() });
            position = (position + 1) % data_blocks;
            new_data_len += 1;
        }
    }

    let per_map = (block_size - MAP_HEADER_LEN) / MAPPING_LEN;
    let map_count = mappings.len().div_ceil(per_map) as u64;
    let new_desc_len = map_count + 1;
    // The new checkpoint must not touch a block of the one it is built on, or a
    // power cut in the middle would leave no valid checkpoint at all. The
    // quarter-of-the-area bound is the one linux-apfs-rw uses.
    if new_desc_len > desc_blocks - desc_len
        || new_data_len > data_blocks - data_len
        || new_desc_len > desc_blocks / 4
        || new_data_len > data_blocks / 4
    {
        return Err(refuse("the checkpoint areas are too small for another checkpoint"));
    }

    for (m, entries) in mappings.chunks(per_map).enumerate() {
        let block = sb.xp_desc_base + (desc_next + m as u64) % desc_blocks;
        let mut map = vec![0u8; block_size];
        put_u64(&mut map, O_OID, block);
        put_u64(&mut map, O_XID, xid);
        put_u32(&mut map, O_TYPE, CHECKPOINT_MAP_TYPE);
        put_u32(&mut map, 32, if m as u64 == map_count - 1 { CHECKPOINT_MAP_LAST } else { 0 });
        put_u32(&mut map, 36, entries.len() as u32);
        for (i, entry) in entries.iter().enumerate() {
            let at = MAP_HEADER_LEN + i * MAPPING_LEN;
            map[at..at + MAPPING_LEN].copy_from_slice(entry);
        }
        seal(&mut map);
        phase_a.push(BlockWrite { block, data: map });
    }

    let mut new = old;
    put_u64(&mut new, O_XID, xid);
    put_u64(&mut new, NX_NEXT_XID, xid.checked_add(1).ok_or_else(|| refuse("transaction ids exhausted"))?);
    put_u32(&mut new, NX_XP_DESC_NEXT, ((desc_next + new_desc_len) % desc_blocks) as u32);
    put_u32(&mut new, NX_XP_DATA_NEXT, position as u32);
    put_u32(&mut new, NX_XP_DESC_INDEX, desc_next as u32);
    put_u32(&mut new, NX_XP_DESC_LEN, new_desc_len as u32);
    put_u32(&mut new, NX_XP_DATA_INDEX, data_next as u32);
    put_u32(&mut new, NX_XP_DATA_LEN, new_data_len as u32);
    let flags = u64_at(&new, NX_FLAGS) & !NX_RESERVED_2;
    put_u64(&mut new, NX_FLAGS, flags);
    seal(&mut new);
    let superblock = BlockWrite { block: sb.xp_desc_base + (desc_next + map_count) % desc_blocks, data: new };

    Ok(Commit { xid, block_size: sb.block_size, phase_a, superblock })
}

/// Somewhere a commit can be written.
pub trait Device {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Returns once everything written so far is on stable storage.
    fn flush(&mut self) -> io::Result<()>;
}

impl Commit {
    /// Writes the transaction: everything else, a flush, then the superblock and
    /// another flush. A failure at any point leaves the previous checkpoint as
    /// the file system.
    pub fn apply(&self, device: &mut dyn Device) -> io::Result<()> {
        let size = self.block_size as u64;
        for w in &self.phase_a {
            device.write_at(w.block * size, &w.data)?;
        }
        device.flush()?;
        device.write_at(self.superblock.block * size, &self.superblock.data)?;
        device.flush()
    }

    /// Copies the committed superblock to block 0, as a clean unmount does. Only
    /// after [`Commit::apply`] succeeded.
    pub fn finish_unmount(&self, device: &mut dyn Device) -> io::Result<()> {
        device.write_at(0, &self.superblock.data)?;
        device.flush()
    }
}

/// A container inside a disk image file. Never a real disk.
pub struct ImageDevice {
    file: File,
    base: u64,
    len: u64,
}

impl Device for ImageDevice {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        match offset.checked_add(data.len() as u64) {
            Some(end) if end <= self.len => {}
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "write outside the container")),
        }
        self.file.seek(SeekFrom::Start(self.base + offset))?;
        self.file.write_all(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }
}

/// Writes one empty transaction to the first APFS container of the image at
/// `path` and unmounts it cleanly. Returns the new transaction id.
///
/// Refuses anything that is not a regular file: this must never reach a disk.
pub fn empty_checkpoint_on_image(path: &Path) -> Result<u64> {
    let text = path.to_string_lossy();
    if text.starts_with(r"\\.\") || text.starts_with(r"\\?\") || text.starts_with("/dev/") || !std::fs::metadata(path)?.is_file() {
        return Err(refuse("only disk image files are accepted, not devices"));
    }
    let whole = FileSource::open_read_only(path)?;
    let size = whole.size();
    let (base, len) = match gpt::find_apfs_partitions(&whole)?.first() {
        Some(p) => (p.start, p.len),
        None => (0, size),
    };
    // Read-only pass: understand the container and work the transaction out.
    let commit = {
        let source = SubSource::new(Box::new(whole), base, len)?;
        let container = Container::open(Box::new(source))?;
        plan_empty_checkpoint(&container)?
    };
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    // The file must be the one that was just read.
    let mut probe = [0u8; 4];
    file.seek(SeekFrom::Start(base + NX_MAGIC_AT as u64))?;
    file.read_exact(&mut probe)?;
    if u32::from_le_bytes(probe) != NX_MAGIC {
        return Err(Error::BadMagic);
    }
    let mut device = ImageDevice { file, base, len };
    commit.apply(&mut device)?;
    commit.finish_unmount(&mut device)?;
    Ok(commit.xid)
}
