//! Finds APFS partitions in a GPT-partitioned whole-disk image.

use crate::source::BlockSource;
use crate::{u32_at, u64_at, Error, Result};

/// 7C3457EF-0000-11AA-AA11-00306543ECAC as stored on disk.
const APFS_TYPE_GUID: [u8; 16] = [
    0xEF, 0x57, 0x34, 0x7C, 0x00, 0x00, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC,
];

const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const MIN_HEADER_SIZE: usize = 92;
const MIN_ENTRY_SIZE: usize = 128;
const MAX_ENTRY_SIZE: usize = 4096;
const MAX_ENTRIES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    /// Byte offset of the partition in the disk.
    pub start: u64,
    /// Length in bytes.
    pub len: u64,
}

/// Returns every APFS partition, in table order. An empty list means the source has
/// no GPT; a damaged GPT is an error.
pub fn find_apfs_partitions(src: &dyn BlockSource) -> Result<Vec<Partition>> {
    for sector in [512usize, 4096] {
        let mut header = vec![0u8; sector];
        if src.read_exact_at(sector as u64, &mut header).is_err() {
            continue;
        }
        if &header[..8] == GPT_SIGNATURE {
            return parse(src, &header, sector);
        }
    }
    Ok(Vec::new())
}

fn parse(src: &dyn BlockSource, header: &[u8], sector: usize) -> Result<Vec<Partition>> {
    let header_size = u32_at(header, 12) as usize;
    if !(MIN_HEADER_SIZE..=sector).contains(&header_size) {
        return Err(Error::Corrupt(format!("GPT header size {header_size}")));
    }
    let mut for_crc = header[..header_size].to_vec();
    for_crc[16..20].fill(0);
    if crc32(&for_crc) != u32_at(header, 16) {
        return Err(Error::Corrupt("GPT header CRC mismatch".into()));
    }

    let entries_lba = u64_at(header, 72);
    let count = u32_at(header, 80) as usize;
    let entry_size = u32_at(header, 84) as usize;
    if !(MIN_ENTRY_SIZE..=MAX_ENTRY_SIZE).contains(&entry_size) || count > MAX_ENTRIES {
        return Err(Error::Corrupt(format!(
            "GPT entry table: {count} entries of {entry_size} bytes"
        )));
    }
    let entries_offset = entries_lba
        .checked_mul(sector as u64)
        .ok_or_else(|| Error::Corrupt("GPT entry table offset overflows".into()))?;
    let mut entries = vec![0u8; count * entry_size];
    src.read_exact_at(entries_offset, &mut entries)?;
    if crc32(&entries) != u32_at(header, 88) {
        return Err(Error::Corrupt("GPT entry table CRC mismatch".into()));
    }

    let mut found = Vec::new();
    for entry in entries.chunks_exact(entry_size) {
        if entry[..16] != APFS_TYPE_GUID {
            continue;
        }
        let first = u64_at(entry, 32);
        let last = u64_at(entry, 40);
        let bad = || Error::Corrupt(format!("GPT partition range {first}..={last}"));
        if last < first {
            return Err(bad());
        }
        let start = first.checked_mul(sector as u64).ok_or_else(bad)?;
        let len = (last - first)
            .checked_add(1)
            .and_then(|sectors| sectors.checked_mul(sector as u64))
            .ok_or_else(bad)?;
        match start.checked_add(len) {
            Some(end) if end <= src.size() => found.push(Partition { start, len }),
            _ => return Err(bad()),
        }
    }
    Ok(found)
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::MemSource;

    const SECTOR: usize = 512;

    /// A disk with an EFI partition and one APFS partition at LBA 40..=103.
    fn disk() -> Vec<u8> {
        let mut d = vec![0u8; SECTOR * 128];
        let mut entries = vec![0u8; 128 * 4];
        entries[0] = 0x28; // some other partition type
        entries[32..40].copy_from_slice(&34u64.to_le_bytes());
        entries[40..48].copy_from_slice(&39u64.to_le_bytes());
        entries[128..144].copy_from_slice(&APFS_TYPE_GUID);
        entries[128 + 32..128 + 40].copy_from_slice(&40u64.to_le_bytes());
        entries[128 + 40..128 + 48].copy_from_slice(&103u64.to_le_bytes());
        d[SECTOR * 2..SECTOR * 2 + entries.len()].copy_from_slice(&entries);

        let mut h = vec![0u8; SECTOR];
        h[..8].copy_from_slice(GPT_SIGNATURE);
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[72..80].copy_from_slice(&2u64.to_le_bytes());
        h[80..84].copy_from_slice(&4u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
        let crc = crc32(&h[..92]);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        d[SECTOR..SECTOR * 2].copy_from_slice(&h);
        d
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn finds_the_apfs_partition() {
        let found = find_apfs_partitions(&MemSource(disk())).unwrap();
        assert_eq!(found, vec![Partition { start: 40 * 512, len: 64 * 512 }]);
    }

    #[test]
    fn no_gpt_means_no_partitions() {
        let found = find_apfs_partitions(&MemSource(vec![0u8; 8192])).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn damaged_header_or_table_is_an_error() {
        let mut d = disk();
        d[SECTOR + 40] ^= 1;
        assert!(find_apfs_partitions(&MemSource(d)).is_err());

        let mut d = disk();
        d[SECTOR * 2 + 130] ^= 1;
        assert!(find_apfs_partitions(&MemSource(d)).is_err());
    }

    #[test]
    fn partition_past_end_of_disk_is_an_error() {
        let mut d = disk();
        d.truncate(SECTOR * 100);
        assert!(find_apfs_partitions(&MemSource(d)).is_err());
    }
}
