//! The APFS container: its superblock (`nx_superblock_t`) and the choice of the
//! latest complete checkpoint at mount time.

use crate::object::{
    ObjectHeader, OBJECT_TYPE_CHECKPOINT_MAP, OBJECT_TYPE_NX_SUPERBLOCK, OBJ_HEADER_SIZE,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::omap::Omap;
use crate::source::BlockSource;
use crate::{checksum, u32_at, u64_at, Error, Result};

/// "NXSB" read as a little-endian u32.
pub const NX_MAGIC: u32 = 0x4253_584E;
pub const NX_MAX_FILE_SYSTEMS: usize = 100;

const MIN_BLOCK_SIZE: u32 = 4096;
const MAX_BLOCK_SIZE: u32 = 65536;

pub const NX_INCOMPAT_VERSION1: u64 = 0x1;
pub const NX_INCOMPAT_VERSION2: u64 = 0x2;
pub const NX_INCOMPAT_FUSION: u64 = 0x100;
/// Incompatible features Arca understands. Anything else is refused.
const NX_SUPPORTED_INCOMPAT: u64 = NX_INCOMPAT_VERSION2;

/// Set in `nx_xp_desc_blocks` / `nx_xp_data_blocks` when the area is not contiguous.
const XP_AREA_NONCONTIGUOUS: u32 = 0x8000_0000;

/// The container superblock always has object id 1.
const NX_SUPERBLOCK_OID: u64 = 1;
const OBJ_PHYSICAL: u32 = 0x4000_0000;
const CHECKPOINT_MAP_LAST: u32 = 0x1;
const CHECKPOINT_MAP_HEADER_LEN: usize = 40;
const CHECKPOINT_MAPPING_LEN: usize = 40;

const NX_FS_OID_OFFSET: usize = 184;
const NX_SUPERBLOCK_MIN_LEN: usize = NX_FS_OID_OFFSET + 8 * NX_MAX_FILE_SYSTEMS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NxSuperblock {
    pub header: ObjectHeader,
    pub block_size: u32,
    pub block_count: u64,
    pub features: u64,
    pub readonly_compatible_features: u64,
    pub incompatible_features: u64,
    pub uuid: [u8; 16],
    pub next_oid: u64,
    pub next_xid: u64,
    pub xp_desc_blocks: u32,
    pub xp_data_blocks: u32,
    pub xp_desc_base: u64,
    pub xp_data_base: u64,
    pub xp_desc_index: u32,
    pub xp_desc_len: u32,
    pub xp_data_index: u32,
    pub xp_data_len: u32,
    pub spaceman_oid: u64,
    pub omap_oid: u64,
    pub reaper_oid: u64,
    pub max_file_systems: u32,
    /// Virtual object ids of the volume superblocks; unused slots are zero.
    pub fs_oids: Vec<u64>,
}

impl NxSuperblock {
    /// Parses a block whose checksum the caller has already verified.
    pub fn parse(block: &[u8]) -> Result<Self> {
        if block.len() < NX_SUPERBLOCK_MIN_LEN {
            return Err(Error::Corrupt("container superblock too short".into()));
        }
        if u32_at(block, 32) != NX_MAGIC {
            return Err(Error::BadMagic);
        }
        let block_size = u32_at(block, 36);
        if !block_size.is_power_of_two() || !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size)
        {
            return Err(Error::Corrupt(format!("block size {block_size}")));
        }
        let max_file_systems = u32_at(block, 180);
        if max_file_systems as usize > NX_MAX_FILE_SYSTEMS {
            return Err(Error::Corrupt(format!("max file systems {max_file_systems}")));
        }
        let fs_oids = (0..NX_MAX_FILE_SYSTEMS)
            .map(|i| u64_at(block, NX_FS_OID_OFFSET + 8 * i))
            .collect();
        Ok(NxSuperblock {
            header: ObjectHeader::parse(block),
            block_size,
            block_count: u64_at(block, 40),
            features: u64_at(block, 48),
            readonly_compatible_features: u64_at(block, 56),
            incompatible_features: u64_at(block, 64),
            uuid: block[72..88].try_into().unwrap(),
            next_oid: u64_at(block, 88),
            next_xid: u64_at(block, 96),
            xp_desc_blocks: u32_at(block, 104),
            xp_data_blocks: u32_at(block, 108),
            xp_desc_base: u64_at(block, 112),
            xp_data_base: u64_at(block, 120),
            xp_desc_index: u32_at(block, 136),
            xp_desc_len: u32_at(block, 140),
            xp_data_index: u32_at(block, 144),
            xp_data_len: u32_at(block, 148),
            spaceman_oid: u64_at(block, 152),
            omap_oid: u64_at(block, 160),
            reaper_oid: u64_at(block, 168),
            max_file_systems,
            fs_oids,
        })
    }

    fn check_supported(&self) -> Result<()> {
        if self.incompatible_features & NX_INCOMPAT_FUSION != 0 {
            return Err(Error::Unsupported("Fusion drives".into()));
        }
        let unknown = self.incompatible_features & !NX_SUPPORTED_INCOMPAT;
        if unknown != 0 {
            return Err(Error::Unsupported(format!(
                "container incompatible features {unknown:#x}"
            )));
        }
        if self.incompatible_features & NX_INCOMPAT_VERSION2 == 0 {
            return Err(Error::Unsupported("APFS container older than version 2".into()));
        }
        if self.xp_desc_blocks & XP_AREA_NONCONTIGUOUS != 0
            || self.xp_data_blocks & XP_AREA_NONCONTIGUOUS != 0
        {
            return Err(Error::Unsupported("non-contiguous checkpoint areas".into()));
        }
        Ok(())
    }
}

/// Largest checkpoint descriptor area that `open` will scan.
const MAX_DESC_BLOCKS: u32 = 1 << 16;

/// Verified metadata blocks kept in memory, at most this many.
const CACHE_BLOCKS: usize = 16_384;

pub struct Container {
    source: Box<dyn BlockSource>,
    superblock: NxSuperblock,
    /// Metadata blocks that already passed their checksum, by block address.
    cache: Mutex<HashMap<u64, Arc<Vec<u8>>>>,
    /// Transaction id of the checkpoint in use; no limit while it is being chosen.
    newest_xid: u64,
}

impl std::fmt::Debug for Container {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Container").field("superblock", &self.superblock).finish()
    }
}

impl Container {
    /// Opens the container that starts at byte 0 of `source` and selects its latest
    /// complete checkpoint.
    pub fn open(source: Box<dyn BlockSource>) -> Result<Self> {
        // Block 0 is a copy of a container superblock. It may be stale, but the block
        // size and the location of the checkpoint descriptor area never change.
        let mut block0 = vec![0u8; MIN_BLOCK_SIZE as usize];
        source.read_exact_at(0, &mut block0)?;
        if u32_at(&block0, 32) != NX_MAGIC {
            return Err(Error::BadMagic);
        }
        let block_size = u32_at(&block0, 36);
        if !block_size.is_power_of_two() || !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size)
        {
            return Err(Error::Corrupt(format!("block size {block_size}")));
        }
        if block_size != MIN_BLOCK_SIZE {
            block0 = vec![0u8; block_size as usize];
            source.read_exact_at(0, &mut block0)?;
        }
        if !checksum::verify(&block0) {
            return Err(Error::BadChecksum { block: 0 });
        }
        let sb0 = NxSuperblock::parse(&block0)?;
        sb0.check_supported()?;

        let container_bytes = sb0
            .block_count
            .checked_mul(block_size as u64)
            .ok_or_else(|| Error::Corrupt("container size overflows".into()))?;
        if container_bytes > source.size() {
            return Err(Error::Corrupt(format!(
                "container claims {container_bytes} bytes but the source has {}",
                source.size()
            )));
        }

        let mut container = Container {
            source,
            superblock: sb0,
            cache: Mutex::new(HashMap::new()),
            newest_xid: u64::MAX,
        };
        container.superblock = container.latest_checkpoint()?;
        container.newest_xid = container.superblock.header.xid;
        // Blocks cached while choosing the checkpoint were not held to that limit.
        container.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
        Ok(container)
    }

    /// The container's object map, which locates the volume superblocks.
    pub fn omap(&self) -> Result<Omap> {
        Omap::load(self, self.superblock.omap_oid)
    }

    /// Transaction id of the checkpoint in use.
    pub fn xid(&self) -> u64 {
        self.superblock.header.xid
    }

    /// Reads file data: `buf.len()` bytes starting `offset` bytes into block `paddr`.
    /// File data carries no checksum on APFS.
    pub fn read_data(&self, paddr: u64, offset: u64, buf: &mut [u8]) -> Result<()> {
        let block_size = self.superblock.block_size as u64;
        let start = paddr
            .checked_mul(block_size)
            .and_then(|b| b.checked_add(offset))
            .ok_or_else(|| Error::Corrupt("data address overflows".into()))?;
        let end = start
            .checked_add(buf.len() as u64)
            .ok_or_else(|| Error::Corrupt("data address overflows".into()))?;
        // `open` checked that the container's size in bytes does not overflow.
        if paddr == 0 || end > self.superblock.block_count.saturating_mul(block_size) {
            return Err(Error::Corrupt(format!("data at block {paddr} is outside the container")));
        }
        self.source.read_exact_at(start, buf)?;
        Ok(())
    }

    pub fn superblock(&self) -> &NxSuperblock {
        &self.superblock
    }

    pub fn block_size(&self) -> u32 {
        self.superblock.block_size
    }

    /// Virtual object ids of the volumes in this container.
    pub fn volume_oids(&self) -> impl Iterator<Item = u64> + '_ {
        self.superblock.fs_oids.iter().copied().filter(|&oid| oid != 0)
    }

    /// Reads one block by physical address, without interpreting it.
    pub fn read_block(&self, paddr: u64) -> Result<Vec<u8>> {
        if paddr >= self.superblock.block_count {
            return Err(Error::Corrupt(format!("block {paddr} is outside the container")));
        }
        let mut block = vec![0u8; self.superblock.block_size as usize];
        self.source
            .read_exact_at(paddr * self.superblock.block_size as u64, &mut block)?;
        Ok(block)
    }

    /// Forgets the metadata blocks kept in memory. They are read again when needed.
    pub fn clear_cache(&self) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.clear();
        cache.shrink_to_fit();
    }

    /// Reads one metadata block and verifies its checksum.
    pub fn read_object(&self, paddr: u64) -> Result<Arc<Vec<u8>>> {
        // The cache only ever holds whole verified blocks, so it is still good
        // after a panic elsewhere.
        if let Some(block) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(&paddr) {
            return Ok(Arc::clone(block));
        }
        let block = self.read_block(paddr)?;
        if !checksum::verify(&block) {
            return Err(Error::BadChecksum { block: paddr });
        }
        // Nothing that belongs to a checkpoint was written after it. A newer block
        // is a leftover of a transaction that never completed.
        if ObjectHeader::parse(&block).xid > self.newest_xid {
            return Err(Error::Corrupt(format!("block {paddr} is newer than the checkpoint")));
        }
        let block = Arc::new(block);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= CACHE_BLOCKS {
            cache.clear();
        }
        cache.insert(paddr, Arc::clone(&block));
        Ok(block)
    }

    /// Scans the checkpoint descriptor area and returns the superblock with the
    /// highest transaction id whose whole checkpoint is intact. A checkpoint that was
    /// being written when power was lost fails validation and the previous one wins.
    fn latest_checkpoint(&self) -> Result<NxSuperblock> {
        let base = &self.superblock;
        let desc_blocks = base.xp_desc_blocks;
        if desc_blocks == 0 || base.xp_desc_base == 0 {
            return Err(Error::Corrupt("empty checkpoint descriptor area".into()));
        }
        // macOS sizes this area in the hundreds of blocks even on very large disks.
        if desc_blocks > MAX_DESC_BLOCKS {
            return Err(Error::Unsupported(format!(
                "checkpoint descriptor area of {desc_blocks} blocks"
            )));
        }
        match base.xp_desc_base.checked_add(desc_blocks as u64) {
            Some(end) if end <= base.block_count => {}
            _ => {
                return Err(Error::Corrupt(
                    "checkpoint descriptor area is outside the container".into(),
                ))
            }
        }

        let mut candidates = Vec::new();
        for i in 0..desc_blocks {
            let Ok(block) = self.read_object(base.xp_desc_base + i as u64) else {
                continue;
            };
            let header = ObjectHeader::parse(&block);
            if header.object_type() != OBJECT_TYPE_NX_SUPERBLOCK || header.oid != NX_SUPERBLOCK_OID
            {
                continue;
            }
            let Ok(sb) = NxSuperblock::parse(&block) else {
                continue;
            };
            // Must describe the same container as block 0.
            if sb.uuid != base.uuid
                || sb.block_size != base.block_size
                || sb.block_count != base.block_count
                || sb.xp_desc_base != base.xp_desc_base
                || sb.xp_desc_blocks != base.xp_desc_blocks
            {
                continue;
            }
            candidates.push((i, sb));
        }
        candidates.sort_by(|a, b| b.1.header.xid.cmp(&a.1.header.xid));

        for (ring_index, sb) in candidates {
            if self.checkpoint_is_complete(&sb, ring_index) {
                sb.check_supported()?;
                return Ok(sb);
            }
        }
        Err(Error::NoValidCheckpoint)
    }

    /// A checkpoint is `xp_desc_len - 1` checkpoint-map blocks followed by its
    /// superblock, in the descriptor ring. All of it must be intact and belong to the
    /// same transaction. See docs/apfs-read-spec.md section 3.3.
    ///
    /// Not checked yet: the ephemeral objects the maps point at (step 6e), which a
    /// read-only reader never uses.
    fn checkpoint_is_complete(&self, sb: &NxSuperblock, ring_index: u32) -> bool {
        let desc_blocks = sb.xp_desc_blocks as u64;
        let len = sb.xp_desc_len as u64;
        let first = sb.xp_desc_index as u64;
        if len < 2 || len > desc_blocks || first >= desc_blocks {
            return false;
        }
        if (first + len - 1) % desc_blocks != ring_index as u64 {
            return false;
        }
        let maps = len - 1;
        (0..maps).all(|k| {
            let paddr = sb.xp_desc_base + (first + k) % desc_blocks;
            let Ok(block) = self.read_object(paddr) else {
                return false;
            };
            let header = ObjectHeader::parse(&block);
            let flags = u32_at(&block, OBJ_HEADER_SIZE);
            let count = u32_at(&block, OBJ_HEADER_SIZE + 4) as usize;
            let is_last = flags & CHECKPOINT_MAP_LAST != 0;
            header.type_and_flags == OBJ_PHYSICAL | OBJECT_TYPE_CHECKPOINT_MAP
                && header.xid == sb.header.xid
                && header.oid == paddr
                && count <= (block.len() - CHECKPOINT_MAP_HEADER_LEN) / CHECKPOINT_MAPPING_LEN
                && is_last == (k == maps - 1)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::MemSource;

    const BS: usize = 4096;
    const BLOCKS: u64 = 64;
    const DESC_BASE: u64 = 1;
    const DESC_BLOCKS: u32 = 8;

    fn put32(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn nxsb(xid: u64, desc_index: u32, desc_len: u32) -> Vec<u8> {
        let mut b = vec![0u8; BS];
        put64(&mut b, 8, 1);
        put64(&mut b, 16, xid);
        put32(&mut b, 24, 0x8000_0001);
        put32(&mut b, 32, NX_MAGIC);
        put32(&mut b, 36, BS as u32);
        put64(&mut b, 40, BLOCKS);
        put64(&mut b, 64, NX_INCOMPAT_VERSION2);
        b[72..88].fill(7);
        put32(&mut b, 104, DESC_BLOCKS);
        put32(&mut b, 108, 8);
        put64(&mut b, 112, DESC_BASE);
        put64(&mut b, 120, 9);
        put32(&mut b, 136, desc_index);
        put32(&mut b, 140, desc_len);
        put32(&mut b, 180, 100);
        put64(&mut b, 184, 0x402);
        checksum::seal(&mut b);
        b
    }

    /// The last (here: only) map block of a checkpoint, stored at `paddr`.
    fn checkpoint_map(xid: u64, paddr: u64) -> Vec<u8> {
        let mut b = vec![0u8; BS];
        put64(&mut b, 8, paddr);
        put64(&mut b, 16, xid);
        put32(&mut b, 24, 0x4000_000C);
        put32(&mut b, 32, CHECKPOINT_MAP_LAST);
        checksum::seal(&mut b);
        b
    }

    fn put_block(image: &mut [u8], paddr: u64, block: &[u8]) {
        let at = paddr as usize * BS;
        image[at..at + BS].copy_from_slice(block);
    }

    /// Checkpoints with xid 5, 6 and 7 at descriptor indexes 0-1, 2-3 and 4-5.
    fn image() -> Vec<u8> {
        let mut image = vec![0u8; BS * BLOCKS as usize];
        put_block(&mut image, 0, &nxsb(5, 0, 2));
        for (n, xid) in [5u64, 6, 7].into_iter().enumerate() {
            let index = n as u32 * 2;
            let paddr = DESC_BASE + index as u64;
            put_block(&mut image, paddr, &checkpoint_map(xid, paddr));
            put_block(&mut image, paddr + 1, &nxsb(xid, index, 2));
        }
        image
    }

    fn open(image: Vec<u8>) -> Result<Container> {
        Container::open(Box::new(MemSource(image)))
    }

    #[test]
    fn picks_the_newest_checkpoint_even_if_block_zero_is_stale() {
        let c = open(image()).unwrap();
        assert_eq!(c.superblock().header.xid, 7);
        assert_eq!(c.volume_oids().collect::<Vec<_>>(), vec![0x402]);
    }

    #[test]
    fn torn_superblock_falls_back_to_previous_checkpoint() {
        let mut image = image();
        image[(DESC_BASE as usize + 5) * BS + 200] ^= 0xFF;
        assert_eq!(open(image).unwrap().superblock().header.xid, 6);
    }

    #[test]
    fn torn_checkpoint_map_falls_back_to_previous_checkpoint() {
        let mut image = image();
        image[(DESC_BASE as usize + 4) * BS + 200] ^= 0xFF;
        assert_eq!(open(image).unwrap().superblock().header.xid, 6);
    }

    #[test]
    fn checkpoint_range_may_wrap_around_the_area() {
        let mut image = image();
        put_block(&mut image, DESC_BASE + 7, &checkpoint_map(8, DESC_BASE + 7));
        put_block(&mut image, DESC_BASE, &nxsb(8, 7, 2));
        assert_eq!(open(image).unwrap().superblock().header.xid, 8);
    }

    #[test]
    fn map_from_another_transaction_invalidates_the_checkpoint() {
        let mut image = image();
        put_block(&mut image, DESC_BASE + 4, &checkpoint_map(3, DESC_BASE + 4));
        assert_eq!(open(image).unwrap().superblock().header.xid, 6);
    }

    #[test]
    fn superblock_not_at_the_end_of_its_range_is_rejected() {
        let mut image = image();
        put_block(&mut image, DESC_BASE + 5, &nxsb(7, 2, 2));
        assert_eq!(open(image).unwrap().superblock().header.xid, 6);
    }

    #[test]
    fn no_intact_checkpoint_is_an_error() {
        let mut image = image();
        for index in [1usize, 3, 5] {
            image[(DESC_BASE as usize + index) * BS + 200] ^= 0xFF;
        }
        assert!(matches!(open(image), Err(Error::NoValidCheckpoint)));
    }

    #[test]
    fn superblock_from_another_container_is_ignored() {
        let mut image = image();
        let mut foreign = nxsb(99, 6, 1);
        foreign[72..88].fill(9);
        checksum::seal(&mut foreign);
        put_block(&mut image, DESC_BASE + 6, &foreign);
        assert_eq!(open(image).unwrap().superblock().header.xid, 7);
    }

    #[test]
    fn unknown_incompatible_feature_is_refused() {
        let mut image = image();
        let mut sb = nxsb(5, 0, 2);
        put64(&mut sb, 64, NX_INCOMPAT_VERSION2 | 0x4000);
        checksum::seal(&mut sb);
        put_block(&mut image, 0, &sb);
        assert!(matches!(open(image), Err(Error::Unsupported(_))));
    }

    #[test]
    fn fusion_is_refused() {
        let mut image = image();
        let mut sb = nxsb(5, 0, 2);
        put64(&mut sb, 64, NX_INCOMPAT_VERSION2 | NX_INCOMPAT_FUSION);
        checksum::seal(&mut sb);
        put_block(&mut image, 0, &sb);
        assert!(matches!(open(image), Err(Error::Unsupported(_))));
    }

    #[test]
    fn not_apfs_and_damaged_block_zero_are_errors() {
        assert!(matches!(open(vec![0u8; BS * 4]), Err(Error::BadMagic)));

        let mut image = image();
        image[300] ^= 1;
        assert!(matches!(open(image), Err(Error::BadChecksum { block: 0 })));
    }

    #[test]
    fn truncated_image_is_an_error() {
        let mut image = image();
        image.truncate(BS * 32);
        assert!(matches!(open(image), Err(Error::Corrupt(_))));
    }

    #[test]
    fn read_block_is_bounds_checked() {
        let c = open(image()).unwrap();
        assert!(c.read_block(BLOCKS - 1).is_ok());
        assert!(c.read_block(BLOCKS).is_err());
        assert!(c.read_block(u64::MAX).is_err());
    }
}
