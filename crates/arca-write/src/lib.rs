//! Writing to APFS. See docs/apfs-write-spec.md.
//!
//! Every change is first worked out in memory as a [`Commit`]: the complete list
//! of blocks to write, in the two phases that make it crash-safe. Only then is it
//! applied to a device. That keeps the dangerous part small and lets tests cut
//! the power between any two writes.

#![forbid(unsafe_code)]

pub mod names;
mod tree;
pub mod txn;
mod vol;

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use arca_core::checksum;
use arca_core::container::{Container, NX_MAGIC};
use arca_core::gpt;
use arca_core::source::{BlockSource, FileSource, SubSource};
use arca_core::{Error, Result};

use txn::Txn;

pub(crate) fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}

pub(crate) fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

pub(crate) fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

pub(crate) fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Stores the checksum of an object in its first 8 bytes.
pub(crate) fn seal(object: &mut [u8]) {
    let sum = checksum::fletcher64(&object[8..]);
    put_u64(object, 0, sum);
}

pub(crate) fn refuse(why: impl Into<String>) -> Error {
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

/// An empty transaction: the same file system, one transaction later. It only
/// writes into the checkpoint areas.
pub fn plan_empty_checkpoint(c: &Container) -> Result<Commit> {
    Txn::begin(c)?.commit()
}

/// A transaction that changes no file but returns to the free space the blocks
/// that earlier transactions freed.
pub fn plan_release(c: &Container) -> Result<Commit> {
    let mut txn = Txn::begin(c)?;
    txn.release_old()?;
    txn.commit()
}

/// A transaction that changes files of the container's first volume. `now` is
/// the time in nanoseconds since 1970.
pub fn plan_changes(c: &Container, now: u64, changes: impl FnOnce(&mut Txn) -> Result<()>) -> Result<Commit> {
    let index = c.volumes()?.first().map(|v| v.fs_index).ok_or_else(|| Error::NotFound("a volume".into()))?;
    let mut txn = Txn::begin(c)?;
    txn.open_volume(index, now)?;
    changes(&mut txn)?;
    txn.commit()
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

/// Plans one transaction on the first APFS container of the image at `path`,
/// writes it and unmounts cleanly. Returns the new transaction id.
///
/// Refuses anything that is not a regular file: this must never reach a disk.
pub fn commit_on_image(path: &Path, plan: impl FnOnce(&Container) -> Result<Commit>) -> Result<u64> {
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
        plan(&container)?
    };
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    // The file must be the one that was just read.
    let mut probe = [0u8; 4];
    file.seek(SeekFrom::Start(base + 32))?;
    file.read_exact(&mut probe)?;
    if u32::from_le_bytes(probe) != NX_MAGIC {
        return Err(Error::BadMagic);
    }
    let mut device = ImageDevice { file, base, len };
    commit.apply(&mut device)?;
    commit.finish_unmount(&mut device)?;
    Ok(commit.xid)
}
