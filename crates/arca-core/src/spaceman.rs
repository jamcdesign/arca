//! The space manager: which blocks of the container are in use.
//! See docs/apfs-write-spec.md sections 1.3 and 2.
//!
//! Read-only for now: it loads the structures and checks that they agree with each
//! other, which is the first thing a writer must be able to do.

use crate::container::Container;
use crate::object::{ObjectHeader, OBJ_HEADER_SIZE};
use crate::{checksum, u32_at, u64_at, Error, Result};

const OBJECT_TYPE_SPACEMAN: u32 = 0x5;
const OBJECT_TYPE_SPACEMAN_CIB: u32 = 0x7;
const CHECKPOINT_MAPPING_LEN: usize = 40;
/// No ephemeral object comes close to this many blocks.
const MAX_EPHEMERAL_BLOCKS: u64 = 256;
const CHUNK_INFO_LEN: usize = 32;
const CI_COUNT_MASK: u32 = 0x000F_FFFF;
const SPACEMAN_FIXED_LEN: usize = 0x158;

fn corrupt(what: impl Into<String>) -> Error {
    Error::Corrupt(format!("space manager: {}", what.into()))
}

impl Container {
    /// Reads the ephemeral object `oid` of the checkpoint in use: looks it up in
    /// the checkpoint's maps and verifies its checksum, id and transaction.
    pub fn read_ephemeral(&self, oid: u64) -> Result<Vec<u8>> {
        let sb = self.superblock();
        let block_size = sb.block_size as u64;
        let desc_blocks = sb.xp_desc_blocks as u64;
        let data_blocks = sb.xp_data_blocks as u64;
        if data_blocks == 0 {
            return Err(Error::Corrupt("empty checkpoint data area".into()));
        }
        // `open` already validated the checkpoint's map blocks.
        for k in 0..(sb.xp_desc_len as u64).saturating_sub(1) {
            let map = self.read_object(sb.xp_desc_base + (sb.xp_desc_index as u64 + k) % desc_blocks)?;
            let count = u32_at(&map, OBJ_HEADER_SIZE + 4) as usize;
            for i in 0..count {
                let at = OBJ_HEADER_SIZE + 8 + i * CHECKPOINT_MAPPING_LEN;
                let entry = map
                    .get(at..at + CHECKPOINT_MAPPING_LEN)
                    .ok_or_else(|| Error::Corrupt("checkpoint map entry out of bounds".into()))?;
                if u64_at(entry, 24) != oid {
                    continue;
                }
                let size = u32_at(entry, 8) as u64;
                let paddr = u64_at(entry, 32);
                let blocks = size / block_size;
                let in_area = paddr >= sb.xp_data_base && paddr - sb.xp_data_base < data_blocks;
                if size % block_size != 0 || blocks == 0 || blocks > MAX_EPHEMERAL_BLOCKS || !in_area {
                    return Err(Error::Corrupt(format!("checkpoint mapping of object {oid}")));
                }
                // An object may wrap around the end of the data area.
                let first = paddr - sb.xp_data_base;
                let mut object = Vec::with_capacity(size as usize);
                for j in 0..blocks {
                    object.extend(self.read_block(sb.xp_data_base + (first + j) % data_blocks)?);
                }
                let header = ObjectHeader::parse(&object);
                if !checksum::verify(&object) {
                    return Err(Error::BadChecksum { block: paddr });
                }
                if header.oid != oid || header.xid != self.xid() {
                    return Err(Error::Corrupt(format!(
                        "ephemeral object {oid} does not belong to this checkpoint"
                    )));
                }
                return Ok(object);
            }
        }
        Err(Error::NotFound(format!("ephemeral object {oid}")))
    }
}

/// The space manager of the container's main device.
#[derive(Debug)]
pub struct Spaceman {
    pub block_count: u64,
    pub chunk_count: u64,
    pub blocks_per_chunk: u32,
    pub chunks_per_cib: u32,
    /// Free blocks, as the space manager's own total says.
    pub free_count: u64,
    /// Blocks waiting in the free queues; they become free in a later transaction.
    pub queued_ip: u64,
    pub queued_main: u64,
    pub ip_block_count: u64,
    /// Block addresses of the chunk-info blocks.
    cib_addrs: Vec<u64>,
}

/// What a full check of the allocation bitmaps found.
#[derive(Debug, PartialEq, Eq)]
pub struct SpaceCheck {
    pub chunks: u64,
    /// Chunks that have no bitmap because they are entirely free.
    pub chunks_without_bitmap: u64,
    /// Free blocks counted from the bitmaps themselves.
    pub free_counted: u64,
}

impl Spaceman {
    pub fn load(c: &Container) -> Result<Spaceman> {
        let sb = c.superblock();
        let data = c.read_ephemeral(sb.spaceman_oid)?;
        if ObjectHeader::parse(&data).object_type() != OBJECT_TYPE_SPACEMAN {
            return Err(corrupt("wrong object type"));
        }
        if data.len() < SPACEMAN_FIXED_LEN {
            return Err(corrupt("too short"));
        }
        let block_size = u32_at(&data, 0x20);
        let blocks_per_chunk = u32_at(&data, 0x24);
        let chunks_per_cib = u32_at(&data, 0x28);
        let cibs_per_cab = u32_at(&data, 0x2C);
        if block_size != sb.block_size
            || blocks_per_chunk != block_size * 8
            || chunks_per_cib != (block_size - 40) / 32
            || cibs_per_cab != (block_size - 40) / 8
        {
            return Err(corrupt("unexpected geometry"));
        }
        // Main device at 0x30; the second device exists only on Fusion drives.
        // Without one its block and chunk counts are zero.
        if data[0x60..0x70].iter().any(|&b| b != 0) {
            return Err(Error::Unsupported("space manager with a second device".into()));
        }
        let block_count = u64_at(&data, 0x30);
        let chunk_count = u64_at(&data, 0x38);
        let cib_count = u32_at(&data, 0x40) as u64;
        let cab_count = u32_at(&data, 0x44);
        let free_count = u64_at(&data, 0x48);
        let addr_offset = u32_at(&data, 0x50) as usize;
        if block_count != sb.block_count
            || chunk_count != block_count.div_ceil(blocks_per_chunk as u64)
            || cib_count != chunk_count.div_ceil(chunks_per_cib as u64)
            || free_count > block_count
        {
            return Err(corrupt("counts do not fit the container"));
        }
        if cab_count != 0 {
            return Err(Error::Unsupported("containers large enough to need CIB address blocks".into()));
        }
        let cib_addrs = (0..cib_count as usize)
            .map(|i| {
                let at = addr_offset.checked_add(i * 8)?;
                data.get(at..at + 8).map(|b| u64_at(b, 0))
            })
            .collect::<Option<Vec<u64>>>()
            .ok_or_else(|| corrupt("chunk-info address list out of bounds"))?;
        if addr_offset < SPACEMAN_FIXED_LEN || addr_offset % 8 != 0 {
            return Err(corrupt("chunk-info address list misplaced"));
        }
        Ok(Spaceman {
            block_count,
            chunk_count,
            blocks_per_chunk,
            chunks_per_cib,
            free_count,
            queued_ip: u64_at(&data, 0xC8),
            queued_main: u64_at(&data, 0xF0),
            ip_block_count: u64_at(&data, 0x98),
            cib_addrs,
        })
    }

    /// Reads every chunk-info block and every allocation bitmap and checks that
    /// the free counts at all three levels agree.
    pub fn check(&self, c: &Container) -> Result<SpaceCheck> {
        let per_chunk = self.blocks_per_chunk as u64;
        let mut result = SpaceCheck { chunks: 0, chunks_without_bitmap: 0, free_counted: 0 };
        let mut free_claimed = 0u64;
        for (cib_index, &cib_addr) in self.cib_addrs.iter().enumerate() {
            let cib = c.read_object(cib_addr)?;
            let header = ObjectHeader::parse(&cib);
            let count = u32_at(&cib, 0x24) as usize;
            if header.object_type() != OBJECT_TYPE_SPACEMAN_CIB
                || header.oid != cib_addr
                || u32_at(&cib, 0x20) as usize != cib_index
                || count > self.chunks_per_cib as usize
            {
                return Err(corrupt(format!("chunk-info block {cib_index}")));
            }
            for i in 0..count {
                let info = &cib[0x28 + i * CHUNK_INFO_LEN..0x28 + (i + 1) * CHUNK_INFO_LEN];
                let chunk = result.chunks;
                let addr = u64_at(info, 8);
                let blocks = (u32_at(info, 16) & CI_COUNT_MASK) as u64;
                let free = u32_at(info, 20) as u64;
                let bitmap_addr = u64_at(info, 24);
                let expected_blocks = per_chunk.min(self.block_count.saturating_sub(chunk * per_chunk));
                if chunk >= self.chunk_count || addr != chunk * per_chunk || blocks != expected_blocks {
                    return Err(corrupt(format!("chunk {chunk} is described wrongly")));
                }
                let counted = if bitmap_addr == 0 {
                    result.chunks_without_bitmap += 1;
                    blocks
                } else {
                    let bitmap = c.read_block(bitmap_addr)?;
                    let used: u64 = (0..blocks as usize)
                        .filter(|bit| bitmap[bit / 8] & (1 << (bit % 8)) != 0)
                        .count() as u64;
                    blocks - used
                };
                if counted != free {
                    return Err(corrupt(format!(
                        "chunk {chunk} says {free} free blocks but its bitmap has {counted}"
                    )));
                }
                free_claimed += free;
                result.free_counted += counted;
                result.chunks += 1;
            }
        }
        if result.chunks != self.chunk_count {
            return Err(corrupt(format!(
                "{} chunks described, {} expected",
                result.chunks, self.chunk_count
            )));
        }
        if free_claimed != self.free_count {
            return Err(corrupt(format!(
                "total says {} free blocks but the chunks add up to {free_claimed}",
                self.free_count
            )));
        }
        Ok(result)
    }
}
