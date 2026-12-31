//! A transaction: the state of the container one step ahead of the disk, built
//! in memory and turned into a [`Commit`] at the end.
//!
//! See docs/apfs-write-spec.md sections 1 (checkpoints) and 2 (space manager).

use std::collections::{HashMap, HashSet};

use arca_core::checksum;
use arca_core::container::{Container, NX_MAGIC};
use arca_core::spaceman::Spaceman;
use arca_core::{Error, Result};

use crate::{put_u16, put_u32, put_u64, refuse, seal, u16_at, u32_at, u64_at, BlockWrite, Commit};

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
const O_SUBTYPE: usize = 28;
const NX_MAGIC_AT: usize = 32;
const NX_NEXT_OID: usize = 88;
const NX_NEXT_XID: usize = 96;
const NX_XP_DESC_NEXT: usize = 128;
const NX_XP_DATA_NEXT: usize = 132;
const NX_XP_DESC_INDEX: usize = 136;
const NX_XP_DESC_LEN: usize = 140;
const NX_XP_DATA_INDEX: usize = 144;
const NX_XP_DATA_LEN: usize = 148;
const NX_TEST_TYPE: usize = 176;
const NX_FLAGS: usize = 1264;

// Offsets in `spaceman_phys_t`.
const SM_BLOCK_COUNT: usize = 0x30;
const SM_CIB_COUNT: usize = 0x40;
const SM_CAB_COUNT: usize = 0x44;
const SM_FREE_COUNT: usize = 0x48;
const SM_ADDR_OFFSET: usize = 0x50;
const SM_BLOCKS_PER_CHUNK: usize = 0x24;
const SM_CHUNKS_PER_CIB: usize = 0x28;
const SM_IP_BLOCK_COUNT: usize = 0x98;
const SM_IP_BM_SIZE: usize = 0xA0;
const SM_IP_BM_BLOCK_COUNT: usize = 0xA4;
const SM_IP_BM_BASE: usize = 0xA8;
const SM_IP_BASE: usize = 0xB0;
/// The two free queues of a container without a Fusion tier: internal pool, main.
const SM_FQ: [usize; 2] = [0xC8, 0xF0];
const SM_IP_BM_FREE_HEAD: usize = 0x140;
const SM_IP_BM_FREE_TAIL: usize = 0x142;
const SM_IP_BM_XID_OFFSET: usize = 0x144;
const SM_IP_BITMAP_OFFSET: usize = 0x148;
const SM_IP_BM_FREE_NEXT_OFFSET: usize = 0x14C;
const QUEUE_IP: usize = 0;
const QUEUE_MAIN: usize = 1;

// Chunk-info blocks.
const CIB_TYPE: u32 = 0x4000_0007;
const CIB_ENTRIES: usize = 0x28;
const CHUNK_INFO_LEN: usize = 32;

// B-tree nodes of the free queues.
const NODE_HEADER: usize = 56;
const FOOTER_LEN: usize = 40;
const BTNODE_ROOT: u16 = 1;
const BTNODE_LEAF: u16 = 2;
const BTNODE_FIXED: u16 = 4;
const ROOT_TYPE: u32 = 0x8000_0002;
const NODE_TYPE: u32 = 0x8000_0003;
const FREE_QUEUE_SUBTYPE: u32 = 9;
const GHOST: u16 = 0xFFFF;
/// Records put in one node. A node has room for a few more.
const NODE_CAPACITY: usize = 140;
/// Internal-pool blocks that releasing old ranges always leaves for the rest of
/// the transaction.
const IP_RESERVE: u64 = 16;

/// A freed range waiting in a queue: the transaction that freed it, its first
/// block and its length.
type Queued = (u64, u64, u64);

/// An ephemeral object and its line in the checkpoint map.
struct Ephemeral {
    mapping: Vec<u8>,
    data: Vec<u8>,
}

/// What the space manager needs once a transaction starts changing allocations.
struct Space {
    spaceman: usize,
    block_count: u64,
    blocks_per_chunk: u64,
    chunks_per_cib: u64,
    ip_base: u64,
    ip_block_count: u64,
    /// The internal pool's own bitmap, one entry per bitmap block.
    ip_bitmap: Vec<Vec<u8>>,
    ip_dirty: Vec<bool>,
    /// Chunks whose bitmap was already copied in this transaction.
    chunk_bitmaps: HashMap<u64, u64>,
    /// Chunk-info blocks already copied in this transaction, by index.
    cibs: HashMap<u64, u64>,
    freed: [Vec<(u64, u64)>; 2],
    /// Older queue records that stay queued.
    kept: [Vec<Queued>; 2],
}

pub struct Txn<'a> {
    pub(crate) c: &'a Container,
    pub(crate) xid: u64,
    pub(crate) block_size: usize,
    /// The superblock this transaction is built on.
    pub(crate) old_sb: Vec<u8>,
    pub(crate) next_oid: u64,
    ephemerals: Vec<Ephemeral>,
    /// Blocks outside the checkpoint areas that this transaction writes.
    pub(crate) blocks: HashMap<u64, Vec<u8>>,
    /// Which of them are objects, to be checksummed at commit.
    pub(crate) objects: HashSet<u64>,
    space: Option<Space>,
    /// Main-device blocks taken in this transaction: they may be rewritten in
    /// place, since no checkpoint refers to them yet.
    pub(crate) fresh: HashSet<u64>,
    /// Chunk where the last allocation succeeded.
    alloc_hint: u64,
    /// The volume being changed, once one is.
    pub(crate) vol: Option<crate::vol::Vol>,
    /// Set when an operation stopped half-way: nothing of this transaction may be written.
    pub(crate) failed: bool,
}

pub(crate) fn corrupt(what: impl Into<String>) -> Error {
    Error::Corrupt(what.into())
}

/// Sorts ranges and joins the ones that touch.
fn merge(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (start, count) in ranges {
        match out.last_mut() {
            Some((s, n)) if *s + *n == start => *n += count,
            _ => out.push((start, count)),
        }
    }
    out
}

impl<'a> Txn<'a> {
    /// Starts a transaction on top of the checkpoint `c` was opened at.
    pub fn begin(c: &'a Container) -> Result<Txn<'a>> {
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
            return Err(corrupt("checkpoint lengths"));
        }

        // The superblock we build on, byte for byte.
        let old_block = sb.xp_desc_base + (desc_index + desc_len - 1) % desc_blocks;
        let old = c.read_block(old_block)?;
        if !checksum::verify(&old) {
            return Err(Error::BadChecksum { block: old_block });
        }
        if old.len() < NX_FLAGS + 8 || u32_at(&old, NX_MAGIC_AT) != NX_MAGIC || u64_at(&old, O_OID) != 1 || u64_at(&old, O_XID) != c.xid() {
            return Err(corrupt("the latest superblock is not where the checkpoint says"));
        }
        let xid = c.xid().checked_add(1).ok_or_else(|| refuse("transaction ids exhausted"))?;
        if u64_at(&old, NX_NEXT_XID) != xid {
            return Err(refuse("the next transaction id is not the expected one"));
        }
        if u32_at(&old, NX_XP_DESC_NEXT) as u64 != (desc_index + desc_len) % desc_blocks
            || u32_at(&old, NX_XP_DATA_NEXT) as u64 != (data_index + data_len) % data_blocks
        {
            return Err(refuse("the checkpoint areas do not continue where the last checkpoint ended"));
        }
        if u32_at(&old, NX_TEST_TYPE) != 0 {
            return Err(refuse("container is marked as a test container"));
        }

        // Every ephemeral object of the checkpoint, in the order of its map.
        let mut ephemerals = Vec::new();
        for k in 0..desc_len - 1 {
            let map = c.read_object(sb.xp_desc_base + (desc_index + k) % desc_blocks)?;
            let count = u32_at(&map, 36) as usize;
            let is_last = u32_at(&map, 32) & CHECKPOINT_MAP_LAST != 0;
            if count > (block_size - MAP_HEADER_LEN) / MAPPING_LEN || is_last != (k == desc_len - 2) {
                return Err(corrupt("checkpoint map"));
            }
            for i in 0..count {
                let at = MAP_HEADER_LEN + i * MAPPING_LEN;
                let mapping = map[at..at + MAPPING_LEN].to_vec();
                let oid = u64_at(&mapping, 24);
                let data = c.read_ephemeral(oid)?;
                if data.len() != u32_at(&mapping, 8) as usize || data.len() % block_size != 0 {
                    return Err(corrupt(format!("size of ephemeral object {oid}")));
                }
                ephemerals.push(Ephemeral { mapping, data });
            }
        }
        if ephemerals.is_empty() {
            return Err(corrupt("checkpoint without ephemeral objects"));
        }
        let next_oid = u64_at(&old, NX_NEXT_OID);
        Ok(Txn { c, xid, block_size, old_sb: old, next_oid, ephemerals, blocks: HashMap::new(), objects: HashSet::new(), space: None, fresh: HashSet::new(), alloc_hint: 0, vol: None, failed: false })
    }

    fn ephemeral(&self, oid: u64) -> Result<usize> {
        self.ephemerals
            .iter()
            .position(|e| u64_at(&e.mapping, 24) == oid)
            .ok_or_else(|| corrupt(format!("ephemeral object {oid} is not in the checkpoint")))
    }

    // ---- free queues -------------------------------------------------------

    /// Every record of a free queue, in key order, and the ids of its nodes.
    fn queue_records(&self, queue: usize) -> Result<(Vec<Queued>, Vec<u64>)> {
        let space = self.space.as_ref().expect("space manager loaded");
        let root = u64_at(&self.ephemerals[space.spaceman].data, SM_FQ[queue] + 8);
        let mut records = Vec::new();
        let mut nodes = Vec::new();
        self.walk_queue(root, true, 0, &mut records, &mut nodes)?;
        if records.windows(2).any(|w| (w[0].0, w[0].1) >= (w[1].0, w[1].1)) {
            return Err(corrupt("free queue keys are out of order"));
        }
        Ok((records, nodes))
    }

    fn walk_queue(&self, oid: u64, is_root: bool, depth: u32, records: &mut Vec<Queued>, nodes: &mut Vec<u64>) -> Result<()> {
        if depth > 8 || nodes.len() > 4096 {
            return Err(corrupt("free queue tree is too deep or too large"));
        }
        let node = &self.ephemerals[self.ephemeral(oid)?].data;
        let bad = || corrupt(format!("free queue node {oid}"));
        let flags = u16_at(node, 32);
        let expected_type = if is_root { ROOT_TYPE } else { NODE_TYPE };
        if node.len() != self.block_size
            || u32_at(node, O_TYPE) != expected_type
            || u32_at(node, O_SUBTYPE) != FREE_QUEUE_SUBTYPE
            || flags & BTNODE_FIXED == 0
            || (flags & BTNODE_ROOT != 0) != is_root
        {
            return Err(bad());
        }
        nodes.push(oid);
        let is_leaf = flags & BTNODE_LEAF != 0;
        let count = u32_at(node, 36) as usize;
        let toc = NODE_HEADER + u16_at(node, 40) as usize;
        let keys = toc + u16_at(node, 42) as usize;
        let values_end = self.block_size - if is_root { FOOTER_LEN } else { 0 };
        if keys > values_end || count * 4 > keys - toc {
            return Err(bad());
        }
        for i in 0..count {
            let k = keys + u16_at(node, toc + i * 4) as usize;
            let v = u16_at(node, toc + i * 4 + 2);
            if k + 16 > values_end {
                return Err(bad());
            }
            let (xid, paddr) = (u64_at(node, k), u64_at(node, k + 8));
            let value = match v {
                GHOST => None,
                v if (v as usize) <= values_end - keys && v >= 8 => Some(u64_at(node, values_end - v as usize)),
                _ => return Err(bad()),
            };
            match (is_leaf, value) {
                (true, None) => records.push((xid, paddr, 1)),
                (true, Some(n)) if n > 1 => records.push((xid, paddr, n)),
                (false, Some(child)) => self.walk_queue(child, false, depth + 1, records, nodes)?,
                _ => return Err(bad()),
            }
        }
        Ok(())
    }

    /// One node of a free-queue tree, compact, as a freshly created node looks.
    /// `entries` are (key xid, key paddr, value); a `None` value is a ghost.
    fn queue_node(&self, oid: u64, level: u16, entries: &[(u64, u64, Option<u64>)], footer: Option<&[u8]>) -> Vec<u8> {
        let size = self.block_size;
        let mut node = vec![0u8; size];
        let is_root = footer.is_some();
        put_u64(&mut node, O_OID, oid);
        put_u64(&mut node, O_XID, self.xid);
        put_u32(&mut node, O_TYPE, if is_root { ROOT_TYPE } else { NODE_TYPE });
        put_u32(&mut node, O_SUBTYPE, FREE_QUEUE_SUBTYPE);
        let flags = BTNODE_FIXED | if is_root { BTNODE_ROOT } else { 0 } | if level == 0 { BTNODE_LEAF } else { 0 };
        put_u16(&mut node, 32, flags);
        put_u16(&mut node, 34, level);
        put_u32(&mut node, 36, entries.len() as u32);
        // Room for 144 table entries, as Apple's own nodes of this kind have.
        let toc_len = 576usize;
        put_u16(&mut node, 40, 0);
        put_u16(&mut node, 42, toc_len as u16);
        let keys = NODE_HEADER + toc_len;
        let values_end = size - if is_root { FOOTER_LEN } else { 0 };
        let mut value_bytes = 0usize;
        for (i, &(xid, paddr, value)) in entries.iter().enumerate() {
            put_u64(&mut node, keys + i * 16, xid);
            put_u64(&mut node, keys + i * 16 + 8, paddr);
            put_u16(&mut node, NODE_HEADER + i * 4, (i * 16) as u16);
            match value {
                Some(v) => {
                    value_bytes += 8;
                    put_u64(&mut node, values_end - value_bytes, v);
                    put_u16(&mut node, NODE_HEADER + i * 4 + 2, value_bytes as u16);
                }
                None => put_u16(&mut node, NODE_HEADER + i * 4 + 2, GHOST),
            }
        }
        let key_bytes = entries.len() * 16;
        put_u16(&mut node, 44, key_bytes as u16);
        put_u16(&mut node, 46, (values_end - value_bytes - keys - key_bytes) as u16);
        put_u16(&mut node, 48, GHOST);
        put_u16(&mut node, 50, 0);
        put_u16(&mut node, 52, GHOST);
        put_u16(&mut node, 54, 0);
        if let Some(footer) = footer {
            node[size - FOOTER_LEN..].copy_from_slice(footer);
        }
        node
    }

    /// Replaces a free queue's tree by a new one holding exactly `records`.
    fn rebuild_queue(&mut self, queue: usize, records: &[Queued]) -> Result<()> {
        let space = self.space.as_ref().expect("space manager loaded");
        let spaceman = space.spaceman;
        let at = SM_FQ[queue];
        let root_oid = u64_at(&self.ephemerals[spaceman].data, at + 8);
        let node_limit = u16_at(&self.ephemerals[spaceman].data, at + 24) as usize;
        let (_, old_nodes) = self.queue_records(queue)?;

        let size = self.block_size;
        let root_index = self.ephemeral(root_oid)?;
        let mut footer = self.ephemerals[root_index].data[size - FOOTER_LEN..].to_vec();
        let leaf_entries: Vec<(u64, u64, Option<u64>)> =
            records.iter().map(|&(xid, paddr, count)| (xid, paddr, (count > 1).then_some(count))).collect();
        let leaves = leaf_entries.len().div_ceil(NODE_CAPACITY).max(1);
        if (leaves > 1 && leaves + 1 > node_limit) || leaves > NODE_CAPACITY {
            return Err(refuse("a free queue would outgrow its tree"));
        }
        // btree_info_t: counts are exact; the longest sizes never shrink.
        if !records.is_empty() {
            let longest_key = u32_at(&footer, 16).max(16);
            put_u32(&mut footer, 16, longest_key);
        }
        if records.iter().any(|r| r.2 > 1) {
            let longest_value = u32_at(&footer, 20).max(8);
            put_u32(&mut footer, 20, longest_value);
        }
        put_u64(&mut footer, 24, records.len() as u64);
        put_u64(&mut footer, 32, if leaves > 1 { leaves as u64 + 1 } else { 1 });

        // The old tree's other nodes are simply no longer part of the checkpoint.
        let gone: HashSet<u64> = old_nodes.into_iter().filter(|&oid| oid != root_oid).collect();
        self.ephemerals.retain(|e| !gone.contains(&u64_at(&e.mapping, 24)));

        let mut new_nodes = Vec::new();
        let root = if leaves == 1 {
            self.queue_node(root_oid, 0, &leaf_entries, Some(&footer))
        } else {
            let mut children = Vec::new();
            for chunk in leaf_entries.chunks(NODE_CAPACITY) {
                let oid = self.next_oid;
                self.next_oid += 1;
                children.push((chunk[0].0, chunk[0].1, Some(oid)));
                new_nodes.push((oid, self.queue_node(oid, 0, chunk, None)));
            }
            self.queue_node(root_oid, 1, &children, Some(&footer))
        };
        let root_index = self.ephemeral(root_oid)?;
        self.ephemerals[root_index].data = root;
        for (oid, data) in new_nodes {
            let mut mapping = vec![0u8; MAPPING_LEN];
            put_u32(&mut mapping, 0, NODE_TYPE);
            put_u32(&mut mapping, 4, FREE_QUEUE_SUBTYPE);
            put_u32(&mut mapping, 8, size as u32);
            put_u64(&mut mapping, 24, oid);
            self.ephemerals.push(Ephemeral { mapping, data });
        }

        let sm = &mut self.ephemerals[spaceman].data;
        put_u64(sm, at, records.iter().map(|r| r.2).sum());
        put_u64(sm, at + 16, records.iter().map(|r| r.0).min().unwrap_or(0));
        Ok(())
    }

    // ---- space manager -----------------------------------------------------

    /// Loads what allocation changes need, after checking that the space
    /// manager on disk agrees with itself.
    fn load_space(&mut self) -> Result<()> {
        if self.space.is_some() {
            return Ok(());
        }
        Spaceman::load(self.c)?.check(self.c)?;
        let spaceman = self.ephemeral(self.c.superblock().spaceman_oid)?;
        let sm = &self.ephemerals[spaceman].data;
        if u32_at(sm, SM_CAB_COUNT) != 0 {
            return Err(refuse("container too large for this version"));
        }
        let ip_block_count = u64_at(sm, SM_IP_BLOCK_COUNT);
        let bitmap_blocks = u32_at(sm, SM_IP_BM_SIZE) as usize;
        let ring = u32_at(sm, SM_IP_BM_BLOCK_COUNT) as usize;
        let ring_base = u64_at(sm, SM_IP_BM_BASE);
        let slots = u32_at(sm, SM_IP_BITMAP_OFFSET) as usize;
        let bits_per_block = self.block_size as u64 * 8;
        if bitmap_blocks == 0
            || ip_block_count.div_ceil(bits_per_block) != bitmap_blocks as u64
            || ring != bitmap_blocks * 16
            || slots + bitmap_blocks * 2 > sm.len()
            || u32_at(sm, SM_IP_BM_XID_OFFSET) as usize + bitmap_blocks * 8 > sm.len()
            || u32_at(sm, SM_IP_BM_FREE_NEXT_OFFSET) as usize + ring * 2 > sm.len()
        {
            return Err(corrupt("internal pool bitmap description"));
        }
        let mut ip_bitmap = Vec::new();
        for i in 0..bitmap_blocks {
            let slot = u16_at(sm, slots + i * 2) as usize;
            if slot >= ring {
                return Err(corrupt("internal pool bitmap slot"));
            }
            ip_bitmap.push(self.c.read_block(ring_base + slot as u64)?);
        }
        self.space = Some(Space {
            spaceman,
            block_count: u64_at(sm, SM_BLOCK_COUNT),
            blocks_per_chunk: u32_at(sm, SM_BLOCKS_PER_CHUNK) as u64,
            chunks_per_cib: u32_at(sm, SM_CHUNKS_PER_CIB) as u64,
            ip_base: u64_at(sm, SM_IP_BASE),
            ip_block_count,
            ip_dirty: vec![false; ip_bitmap.len()],
            ip_bitmap,
            chunk_bitmaps: HashMap::new(),
            cibs: HashMap::new(),
            freed: [Vec::new(), Vec::new()],
            kept: [Vec::new(), Vec::new()],
        });
        Ok(())
    }

    fn space(&mut self) -> &mut Space {
        self.space.as_mut().expect("space manager loaded")
    }

    /// Sets or clears one bit of the internal pool's bitmap; the bit must change.
    fn ip_bit(&mut self, index: u64, used: bool) -> Result<()> {
        let bits = self.block_size as u64 * 8;
        let space = self.space();
        if index >= space.ip_block_count {
            return Err(corrupt("block outside the internal pool"));
        }
        let (block, bit) = ((index / bits) as usize, (index % bits) as usize);
        let byte = &mut space.ip_bitmap[block][bit / 8];
        if (*byte >> (bit % 8)) & 1 == used as u8 {
            return Err(corrupt("internal pool bitmap disagrees with the free queue"));
        }
        *byte ^= 1 << (bit % 8);
        space.ip_dirty[block] = true;
        Ok(())
    }

    fn ip_free_blocks(&self) -> u64 {
        let space = self.space.as_ref().expect("space manager loaded");
        let used: u64 = space.ip_bitmap.iter().flatten().map(|b| b.count_ones() as u64).sum();
        space.ip_block_count.saturating_sub(used)
    }

    /// Takes a free block of the internal pool.
    fn ip_alloc(&mut self) -> Result<u64> {
        let bits = self.block_size as u64 * 8;
        let space = self.space();
        let found = (0..space.ip_block_count).find(|&i| {
            let (block, bit) = ((i / bits) as usize, (i % bits) as usize);
            space.ip_bitmap[block][bit / 8] >> (bit % 8) & 1 == 0
        });
        let index = found.ok_or_else(|| refuse("the space manager's internal pool is full"))?;
        let base = space.ip_base;
        self.ip_bit(index, true)?;
        self.fresh.insert(base + index);
        Ok(base + index)
    }

    /// The block number of chunk-info block `index`, copied for this
    /// transaction if it was not yet.
    fn writable_cib(&mut self, index: u64) -> Result<u64> {
        if let Some(&block) = self.space().cibs.get(&index) {
            return Ok(block);
        }
        let spaceman = self.space().spaceman;
        let sm = &self.ephemerals[spaceman].data;
        let slot = u32_at(sm, SM_ADDR_OFFSET) as usize + index as usize * 8;
        if index >= u32_at(sm, SM_CIB_COUNT) as u64 || slot + 8 > sm.len() {
            return Err(corrupt("chunk-info block index"));
        }
        let old = u64_at(sm, slot);
        let mut cib = self.c.read_object(old)?.to_vec();
        if u32_at(&cib, O_TYPE) != CIB_TYPE || u64_at(&cib, O_OID) != old || u32_at(&cib, 0x20) as u64 != index {
            return Err(corrupt(format!("chunk-info block {index}")));
        }
        let new = self.ip_alloc()?;
        put_u64(&mut cib, O_OID, new);
        put_u64(&mut cib, O_XID, self.xid);
        self.blocks.insert(new, cib);
        self.objects.insert(new);
        put_u64(&mut self.ephemerals[spaceman].data, slot, new);
        let space = self.space();
        space.freed[QUEUE_IP].push((old, 1));
        space.cibs.insert(index, new);
        Ok(new)
    }

    /// A chunk-info block as this transaction sees it.
    fn cib_view(&self, index: u64) -> Result<std::sync::Arc<Vec<u8>>> {
        let space = self.space.as_ref().expect("space manager loaded");
        if let Some(block) = space.cibs.get(&index) {
            return Ok(std::sync::Arc::new(self.blocks[block].clone()));
        }
        let sm = &self.ephemerals[space.spaceman].data;
        let slot = u32_at(sm, SM_ADDR_OFFSET) as usize + index as usize * 8;
        if index >= u32_at(sm, SM_CIB_COUNT) as u64 || slot + 8 > sm.len() {
            return Err(corrupt("chunk-info block index"));
        }
        self.c.read_object(u64_at(sm, slot))
    }

    /// Takes up to `want` free blocks in one run from the main device and marks
    /// them used. Returns the first block and how many were taken.
    pub(crate) fn alloc(&mut self, want: u64) -> Result<(u64, u64)> {
        let (per_chunk, per_cib, spaceman) = {
            let s = self.space();
            (s.blocks_per_chunk, s.chunks_per_cib, s.spaceman)
        };
        let chunk_count = u64_at(&self.ephemerals[spaceman].data, 0x38);
        for step in 0..chunk_count {
            let chunk = (self.alloc_hint + step) % chunk_count;
            let cib = self.cib_view(chunk / per_cib)?;
            let entry = CIB_ENTRIES + (chunk % per_cib) as usize * CHUNK_INFO_LEN;
            if (chunk % per_cib) as u32 >= u32_at(&cib, 0x24) || entry + CHUNK_INFO_LEN > cib.len() {
                return Err(corrupt(format!("chunk {chunk}")));
            }
            let (blocks, free, address) = (u32_at(&cib, entry + 16) as u64, u32_at(&cib, entry + 20), u64_at(&cib, entry + 24));
            if free == 0 || blocks > per_chunk {
                continue;
            }
            let copied = self.space().chunk_bitmaps.get(&chunk).copied();
            let bitmap = match copied {
                Some(block) => Some(self.blocks[&block].clone()),
                None if address == 0 => None,
                None => Some(self.c.read_block(address)?),
            };
            let used = |bit: u64| bitmap.as_ref().is_some_and(|b| b[(bit / 8) as usize] >> (bit % 8) & 1 == 1);
            let Some(first) = (0..blocks).find(|&bit| !used(bit)) else {
                return Err(corrupt(format!("chunk {chunk} claims free blocks it does not have")));
            };
            let mut len = 1;
            while len < want && first + len < blocks && !used(first + len) {
                len += 1;
            }
            let start = chunk * per_chunk + first;
            // The main bitmap must never hand out the internal pool: it holds
            // the bitmaps themselves.
            let (pool, pool_len) = (self.space().ip_base, self.space().ip_block_count);
            if start < pool + pool_len && start + len > pool {
                return Err(corrupt("the internal pool is marked free in the main bitmap"));
            }
            self.chunk_bits(start, len, true)?;
            self.alloc_hint = chunk;
            for block in start..start + len {
                self.fresh.insert(block);
            }
            return Ok((start, len));
        }
        Err(Error::Unsupported("the disk is full".into()))
    }

    /// One block for a new object or a new copy of one.
    pub(crate) fn alloc_one(&mut self) -> Result<u64> {
        Ok(self.alloc(1)?.0)
    }

    /// Puts a range in the free queue of this transaction. Its blocks stay
    /// marked as used until a later transaction releases them, so the previous
    /// checkpoint stays whole.
    pub(crate) fn free(&mut self, start: u64, count: u64) {
        for block in start..start + count {
            self.blocks.remove(&block);
            self.objects.remove(&block);
            self.fresh.remove(&block);
        }
        let space = self.space();
        let queue = if start >= space.ip_base && start < space.ip_base + space.ip_block_count { QUEUE_IP } else { QUEUE_MAIN };
        space.freed[queue].push((start, count));
    }

    /// Marks `count` blocks from `start`, all in one chunk, as used or as free
    /// in the main bitmap. They must be in the other state.
    fn chunk_bits(&mut self, start: u64, count: u64, used: bool) -> Result<()> {
        let (per_chunk, per_cib) = (self.space().blocks_per_chunk, self.space().chunks_per_cib);
        let chunk = start / per_chunk;
        let cib = self.writable_cib(chunk / per_cib)?;
        let entry = CIB_ENTRIES + (chunk % per_cib) as usize * CHUNK_INFO_LEN;
        let info = self.blocks[&cib][entry..entry + CHUNK_INFO_LEN].to_vec();
        if (chunk % per_cib) as u32 >= u32_at(&self.blocks[&cib], 0x24) || u64_at(&info, 8) != chunk * per_chunk {
            return Err(corrupt(format!("chunk {chunk}")));
        }
        let bitmap_block = match self.space().chunk_bitmaps.get(&chunk) {
            Some(&block) => block,
            None => {
                let old = u64_at(&info, 24);
                let bitmap = match old {
                    // A chunk that was entirely free has no bitmap yet.
                    0 if used => vec![0u8; self.block_size],
                    0 => return Err(corrupt("a queued block lies in a chunk that is entirely free")),
                    _ => self.c.read_block(old)?,
                };
                let new = self.ip_alloc()?;
                self.blocks.insert(new, bitmap);
                let space = self.space();
                if old != 0 {
                    space.freed[QUEUE_IP].push((old, 1));
                }
                space.chunk_bitmaps.insert(chunk, new);
                new
            }
        };
        if start % per_chunk + count > u32_at(&info, 16) as u64 {
            return Err(corrupt("range past the end of its chunk"));
        }
        let bitmap = self.blocks.get_mut(&bitmap_block).expect("bitmap cached");
        for bit in (start % per_chunk) as usize..(start % per_chunk + count) as usize {
            if (bitmap[bit / 8] >> (bit % 8) & 1 == 1) == used {
                return Err(corrupt("the allocation bitmap disagrees with the transaction"));
            }
            bitmap[bit / 8] ^= 1 << (bit % 8);
        }
        let xid = self.xid;
        let adjust = |have: u64| if used { have.checked_sub(count) } else { have.checked_add(count) };
        let cib_data = self.blocks.get_mut(&cib).expect("chunk-info block cached");
        put_u64(cib_data, entry, xid);
        let free = adjust(u32_at(cib_data, entry + 20) as u64).ok_or_else(|| corrupt("free count of a chunk"))?;
        put_u32(cib_data, entry + 20, free as u32);
        put_u64(cib_data, entry + 24, bitmap_block);
        let spaceman = self.space().spaceman;
        let sm = &mut self.ephemerals[spaceman].data;
        let total = adjust(u64_at(sm, SM_FREE_COUNT)).ok_or_else(|| corrupt("free count of the container"))?;
        put_u64(sm, SM_FREE_COUNT, total);
        Ok(())
    }

    /// Makes the blocks freed by earlier transactions available again. This is
    /// what keeps the free queues from growing for ever.
    ///
    /// Releasing a main-device range costs internal-pool blocks, and those are
    /// queued in a tree of limited size; what does not fit stays queued for a
    /// later transaction.
    pub fn release_old(&mut self) -> Result<()> {
        self.load_space()?;
        let xid = self.xid;
        let (ip_base, ip_count, block_count, per_chunk, per_cib, spaceman) = {
            let s = self.space();
            (s.ip_base, s.ip_block_count, s.block_count, s.blocks_per_chunk, s.chunks_per_cib, s.spaceman)
        };
        let in_pool = |start: u64, count: u64| start >= ip_base && start - ip_base < ip_count && count <= ip_count - (start - ip_base);

        let (records, _) = self.queue_records(QUEUE_IP)?;
        for (freed_in, start, count) in records {
            if freed_in >= xid || count == 0 || !in_pool(start, count) {
                return Err(corrupt("internal pool free queue record"));
            }
            for block in start..start + count {
                self.ip_bit(block - ip_base, false)?;
            }
        }

        let node_limit = u16_at(&self.ephemerals[spaceman].data, SM_FQ[QUEUE_IP] + 24) as usize;
        let capacity = if node_limit <= 1 { NODE_CAPACITY } else { (node_limit - 1).min(NODE_CAPACITY) * NODE_CAPACITY };
        let (records, _) = self.queue_records(QUEUE_MAIN)?;
        let mut full = false;
        for record in records {
            let (freed_in, start, count) = record;
            let end = start.checked_add(count).filter(|&end| end <= block_count);
            let overlaps_pool = start < ip_base + ip_count && end.is_some_and(|end| end > ip_base);
            if freed_in >= xid || count == 0 || end.is_none() || overlaps_pool {
                return Err(corrupt("main free queue record"));
            }
            let end = start + count;
            if full {
                self.space().kept[QUEUE_MAIN].push(record);
                continue;
            }
            // Chunk by chunk, for as long as there is room: each chunk not yet
            // copied in this transaction costs up to one bitmap and one chunk-info
            // block of the internal pool, and each of those a queue record. Part
            // of the queue and some of the pool stay free for the changes that
            // follow in this transaction. What does not fit stays queued, so one
            // huge range can never block the queue: it is released over several
            // transactions.
            let mut at = start;
            while at < end {
                let chunk = at / per_chunk;
                let need = usize::from(!self.space().chunk_bitmaps.contains_key(&chunk)) + usize::from(!self.space().cibs.contains_key(&(chunk / per_cib)));
                if self.space().freed[QUEUE_IP].len() + need > capacity - (capacity / 8).max(16) || need as u64 + (ip_count / 16).min(IP_RESERVE) > self.ip_free_blocks() {
                    full = true;
                    self.space().kept[QUEUE_MAIN].push((freed_in, at, end - at));
                    break;
                }
                let stop = ((chunk + 1) * per_chunk).min(end);
                self.chunk_bits(at, stop - at, false)?;
                at = stop;
            }
        }
        Ok(())
    }

    /// Writes the internal pool's bitmap blocks that changed into fresh slots of
    /// their ring, and rebuilds the free queues.
    fn finish_space(&mut self) -> Result<()> {
        let Some(space) = self.space.as_mut() else { return Ok(()) };
        let xid = self.xid;
        let spaceman = space.spaceman;
        let freed = [merge(std::mem::take(&mut space.freed[0])), merge(std::mem::take(&mut space.freed[1]))];
        let kept = std::mem::take(&mut space.kept);
        let bitmap_blocks = space.ip_bitmap.len();
        let dirty: Vec<(usize, Vec<u8>)> =
            space.ip_bitmap.iter().enumerate().filter(|(i, _)| space.ip_dirty[*i]).map(|(i, b)| (i, b.clone())).collect();
        for queue in [QUEUE_IP, QUEUE_MAIN] {
            let mut records = kept[queue].clone();
            records.extend(freed[queue].iter().map(|&(start, count)| (xid, start, count)));
            records.sort_unstable();
            self.rebuild_queue(queue, &records)?;
        }

        let sm = &mut self.ephemerals[spaceman].data;
        let ring = u32_at(sm, SM_IP_BM_BLOCK_COUNT) as usize;
        let ring_base = u64_at(sm, SM_IP_BM_BASE);
        let slots = u32_at(sm, SM_IP_BITMAP_OFFSET) as usize;
        let xids = u32_at(sm, SM_IP_BM_XID_OFFSET) as usize;
        let next = u32_at(sm, SM_IP_BM_FREE_NEXT_OFFSET) as usize;
        for (i, bitmap) in dirty {
            // The old copy goes to the tail of the free list; the head of the
            // list becomes the new copy. That way a slot is reused last.
            let old = u16_at(sm, slots + i * 2) as usize;
            let tail = u16_at(sm, SM_IP_BM_FREE_TAIL) as usize;
            let new = u16_at(sm, SM_IP_BM_FREE_HEAD) as usize;
            // The slot taken must not hold the live copy of any bitmap block.
            let in_use = (0..bitmap_blocks).any(|j| u16_at(sm, slots + j * 2) as usize == new);
            if old >= ring || tail >= ring || new >= ring || new == old || in_use || u16_at(sm, next + old * 2) != GHOST {
                return Err(corrupt("internal pool bitmap free list"));
            }
            put_u16(sm, next + tail * 2, old as u16);
            put_u16(sm, SM_IP_BM_FREE_TAIL, old as u16);
            let head = u16_at(sm, next + new * 2);
            if head as usize >= ring {
                return Err(corrupt("internal pool bitmap free list is exhausted"));
            }
            put_u16(sm, SM_IP_BM_FREE_HEAD, head);
            put_u16(sm, next + new * 2, GHOST);
            put_u16(sm, slots + i * 2, new as u16);
            put_u64(sm, xids + i * 8, xid);
            self.blocks.insert(ring_base + new as u64, bitmap);
            self.fresh.insert(ring_base + new as u64);
        }
        Ok(())
    }

    // ---- commit ------------------------------------------------------------

    /// Turns the transaction into the list of blocks to write.
    pub fn commit(mut self) -> Result<Commit> {
        if self.failed {
            return Err(crate::refuse("an operation of this transaction failed half-way"));
        }
        self.finish_volume()?;
        self.finish_space()?;
        let sb = self.c.superblock();
        let block_size = self.block_size;
        let desc_blocks = sb.xp_desc_blocks as u64;
        let data_blocks = sb.xp_data_blocks as u64;
        let desc_next = u32_at(&self.old_sb, NX_XP_DESC_NEXT) as u64;
        let data_next = u32_at(&self.old_sb, NX_XP_DATA_NEXT) as u64;
        let xid = self.xid;

        let mut phase_a = Vec::new();
        let in_areas = |block: u64| {
            block == 0
                || (sb.xp_desc_base..sb.xp_desc_base + desc_blocks).contains(&block)
                || (sb.xp_data_base..sb.xp_data_base + data_blocks).contains(&block)
        };
        let mut blocks: Vec<(u64, Vec<u8>)> = std::mem::take(&mut self.blocks).into_iter().collect();
        blocks.sort_unstable_by_key(|b| b.0);
        for (block, mut data) in blocks {
            // The last line of defence: only blocks this transaction took from
            // the free space may be written. Anything else could belong to the
            // checkpoint on disk.
            if !self.fresh.contains(&block) {
                return Err(corrupt(format!("the transaction would overwrite block {block}, which it does not own")));
            }
            if in_areas(block) || block >= sb.block_count || data.len() != block_size {
                return Err(corrupt("a block of the transaction is out of place"));
            }
            if self.objects.contains(&block) {
                seal(&mut data);
            }
            phase_a.push(BlockWrite { block, data });
        }

        // Every ephemeral object again, stamped with the new transaction, laid
        // out one after another from where the data area continues.
        let mut position = data_next;
        let mut new_data_len = 0u64;
        for e in &mut self.ephemerals {
            put_u64(&mut e.data, O_XID, xid);
            seal(&mut e.data);
            put_u64(&mut e.mapping, 32, sb.xp_data_base + position);
            for chunk in e.data.chunks(block_size) {
                phase_a.push(BlockWrite { block: sb.xp_data_base + position, data: chunk.to_vec() });
                position = (position + 1) % data_blocks;
                new_data_len += 1;
            }
        }

        let per_map = (block_size - MAP_HEADER_LEN) / MAPPING_LEN;
        let map_count = self.ephemerals.len().div_ceil(per_map) as u64;
        let new_desc_len = map_count + 1;
        // The new checkpoint must not touch a block of the one it is built on,
        // or a power cut in the middle would leave no valid checkpoint at all.
        // The quarter-of-the-area bound is the one linux-apfs-rw uses.
        if new_desc_len > desc_blocks - sb.xp_desc_len as u64
            || new_data_len > data_blocks - sb.xp_data_len as u64
            || new_desc_len > desc_blocks / 4
            || new_data_len > data_blocks / 4
        {
            return Err(refuse("the checkpoint areas are too small for another checkpoint"));
        }
        for (m, entries) in self.ephemerals.chunks(per_map).enumerate() {
            let block = sb.xp_desc_base + (desc_next + m as u64) % desc_blocks;
            let mut map = vec![0u8; block_size];
            put_u64(&mut map, O_OID, block);
            put_u64(&mut map, O_XID, xid);
            put_u32(&mut map, O_TYPE, CHECKPOINT_MAP_TYPE);
            put_u32(&mut map, 32, if m as u64 == map_count - 1 { CHECKPOINT_MAP_LAST } else { 0 });
            put_u32(&mut map, 36, entries.len() as u32);
            for (i, e) in entries.iter().enumerate() {
                let at = MAP_HEADER_LEN + i * MAPPING_LEN;
                map[at..at + MAPPING_LEN].copy_from_slice(&e.mapping);
            }
            seal(&mut map);
            phase_a.push(BlockWrite { block, data: map });
        }

        let mut new = self.old_sb;
        put_u64(&mut new, O_XID, xid);
        put_u64(&mut new, NX_NEXT_OID, self.next_oid);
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

        // No two writes to the same block, and none to the superblock's slot.
        let mut seen = HashSet::new();
        if !phase_a.iter().all(|w| seen.insert(w.block)) || seen.contains(&superblock.block) {
            return Err(corrupt("the transaction writes a block twice"));
        }
        Ok(Commit { xid, block_size: sb.block_size, phase_a, superblock })
    }
}
