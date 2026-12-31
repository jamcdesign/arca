//! Where bytes come from. The trait is read-only by construction.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

pub trait BlockSource: Send + Sync {
    /// Fills `buf` from `offset`, or fails. Never returns a partial read.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Total size in bytes.
    fn size(&self) -> u64;
}

fn out_of_range() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "read past end of source")
}

fn check_range(offset: u64, len: usize, size: u64) -> io::Result<()> {
    match offset.checked_add(len as u64) {
        Some(end) if end <= size => Ok(()),
        _ => Err(out_of_range()),
    }
}

/// A disk image file, opened without write access.
pub struct FileSource {
    file: File,
    size: u64,
}

impl FileSource {
    pub fn open_read_only(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).open(path)?;
        let size = file.metadata()?.len();
        Ok(FileSource { file, size })
    }

    /// Opens a raw disk such as `\\.\PhysicalDrive2`, without write access. The
    /// system does not report a size for these, so reads past the end fail at the
    /// device instead of being rejected up front. Wrap the result in an
    /// [`AlignedSource`]: raw disks only accept whole-sector reads.
    pub fn open_device_read_only(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).open(path)?;
        Ok(FileSource { file, size: u64::MAX })
    }
}

/// Turns arbitrary reads into reads whose offset and length are multiples of
/// `align`, as raw disks require.
pub struct AlignedSource {
    inner: Box<dyn BlockSource>,
    align: u64,
}

impl AlignedSource {
    /// `align` must be a power of two and a multiple of the disk's sector size;
    /// 4096 suits both 512-byte and 4K-sector disks.
    pub fn new(inner: Box<dyn BlockSource>, align: u64) -> Self {
        assert!(align.is_power_of_two());
        AlignedSource { inner, align }
    }
}

impl BlockSource for AlignedSource {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mask = self.align - 1;
        if offset & mask == 0 && buf.len() as u64 & mask == 0 {
            return self.inner.read_exact_at(offset, buf);
        }
        let start = offset & !mask;
        let end = offset
            .checked_add(buf.len() as u64)
            .and_then(|e| e.checked_add(mask))
            .ok_or_else(out_of_range)?
            & !mask;
        let mut whole = vec![0u8; (end - start) as usize];
        self.inner.read_exact_at(start, &mut whole)?;
        let skip = (offset - start) as usize;
        buf.copy_from_slice(&whole[skip..skip + buf.len()]);
        Ok(())
    }

    fn size(&self) -> u64 {
        self.inner.size()
    }
}

impl BlockSource for FileSource {
    fn read_exact_at(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        while !buf.is_empty() {
            #[cfg(windows)]
            let n = std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset)?;
            #[cfg(unix)]
            let n = std::os::unix::fs::FileExt::read_at(&self.file, buf, offset)?;
            if n == 0 {
                return Err(out_of_range());
            }
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn size(&self) -> u64 {
        self.size
    }
}

/// Bytes held in memory. Used by tests.
pub struct MemSource(pub Vec<u8>);

impl BlockSource for MemSource {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.0.len() as u64)?;
        let start = offset as usize;
        buf.copy_from_slice(&self.0[start..start + buf.len()]);
        Ok(())
    }

    fn size(&self) -> u64 {
        self.0.len() as u64
    }
}

/// A byte range of another source, such as one partition of a whole-disk image.
pub struct SubSource {
    inner: Box<dyn BlockSource>,
    start: u64,
    len: u64,
}

impl SubSource {
    pub fn new(inner: Box<dyn BlockSource>, start: u64, len: u64) -> io::Result<Self> {
        match start.checked_add(len) {
            Some(end) if end <= inner.size() => Ok(SubSource { inner, start, len }),
            _ => Err(out_of_range()),
        }
    }
}

impl BlockSource for SubSource {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.len)?;
        self.inner.read_exact_at(self.start + offset, buf)
    }

    fn size(&self) -> u64 {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_source_is_confined_to_its_range() {
        let mem = MemSource((0u8..100).collect());
        let sub = SubSource::new(Box::new(mem), 10, 20).unwrap();
        let mut buf = [0u8; 4];
        sub.read_exact_at(0, &mut buf).unwrap();
        assert_eq!(buf, [10, 11, 12, 13]);
        sub.read_exact_at(16, &mut buf).unwrap();
        assert_eq!(buf, [26, 27, 28, 29]);
        assert!(sub.read_exact_at(17, &mut buf).is_err());
        assert!(sub.read_exact_at(u64::MAX, &mut buf).is_err());
    }

    /// Fails any read that is not sector-aligned, like a raw disk does.
    struct StrictDisk(MemSource);

    impl BlockSource for StrictDisk {
        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            if offset % 512 != 0 || buf.len() % 512 != 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "unaligned"));
            }
            self.0.read_exact_at(offset, buf)
        }
        fn size(&self) -> u64 {
            self.0.size()
        }
    }

    #[test]
    fn aligned_source_serves_unaligned_reads_from_a_strict_disk() {
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        let disk = AlignedSource::new(Box::new(StrictDisk(MemSource(data.clone()))), 512);
        for (offset, len) in [(0usize, 512usize), (1, 1), (500, 30), (511, 1026), (4096, 4096)] {
            let mut buf = vec![0u8; len];
            disk.read_exact_at(offset as u64, &mut buf).unwrap();
            assert_eq!(buf, &data[offset..offset + len], "offset {offset} len {len}");
        }
        let mut buf = [0u8; 16];
        assert!(disk.read_exact_at(8190, &mut buf).is_err());
        assert!(disk.read_exact_at(u64::MAX - 4, &mut buf).is_err());
    }

    #[test]
    fn sub_source_cannot_exceed_parent() {
        let mem = MemSource(vec![0; 100]);
        assert!(SubSource::new(Box::new(mem), 90, 20).is_err());
    }
}
