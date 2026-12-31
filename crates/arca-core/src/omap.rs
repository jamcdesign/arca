//! Object maps: translate a virtual object id and transaction id into a block
//! address. See docs/apfs-read-spec.md section 4.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::btree::{self, Children, Node, Tree};
use crate::container::Container;
use crate::object::{
    ObjectHeader, OBJECT_TYPE_BTREE, OBJECT_TYPE_MASK, OBJECT_TYPE_OMAP, OBJ_PHYSICAL,
    OBJ_STORAGE_MASK,
};
use crate::{u32_at, u64_at, Error, Result};

const OMAP_ENCRYPTING: u32 = 0x2;
const OMAP_DECRYPTING: u32 = 0x4;
const OMAP_KEYROLLING: u32 = 0x8;

const OMAP_VAL_DELETED: u32 = 0x1;
const OMAP_VAL_ENCRYPTED: u32 = 0x4;
const OMAP_VAL_NOHEADER: u32 = 0x8;

const OMAP_KEY_LEN: usize = 16;
const OMAP_VAL_LEN: usize = 16;

/// Answers kept in memory. A checkpoint never changes, so neither do they.
const RESOLVED_LIMIT: usize = 1_000_000;

pub struct Omap {
    tree: Tree,
    resolved: Mutex<HashMap<(u64, u64), OmapEntry>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OmapEntry {
    /// Block address of the object.
    pub paddr: u64,
    /// Transaction that wrote this version of the object.
    pub xid: u64,
}

impl Omap {
    /// Loads the object map stored at block `paddr`.
    pub fn load(c: &Container, paddr: u64) -> Result<Omap> {
        let block = c.read_object(paddr)?;
        let header = ObjectHeader::parse(&block);
        if header.object_type() != OBJECT_TYPE_OMAP || header.oid != paddr {
            return Err(Error::Corrupt(format!("block {paddr} is not an object map")));
        }
        let flags = u32_at(&block, 0x20);
        if flags & (OMAP_ENCRYPTING | OMAP_DECRYPTING | OMAP_KEYROLLING) != 0 {
            return Err(Error::Unsupported("volume is being encrypted or decrypted".into()));
        }
        let tree_type = u32_at(&block, 0x28);
        if tree_type & OBJ_STORAGE_MASK != OBJ_PHYSICAL
            || tree_type & OBJECT_TYPE_MASK != OBJECT_TYPE_BTREE
        {
            return Err(Error::Unsupported(format!("object map tree type {tree_type:#x}")));
        }
        let root_paddr = u64_at(&block, 0x30);
        let root_block = c.read_object(root_paddr)?;
        if ObjectHeader::parse(&root_block).oid != root_paddr {
            return Err(Error::Corrupt("object map tree root has the wrong id".into()));
        }
        let tree = Tree::new(Node::parse(root_block)?, OMAP_KEY_LEN, OMAP_VAL_LEN)?;
        Ok(Omap { tree, resolved: Mutex::new(HashMap::new()) })
    }

    /// The newest version of object `oid` written at or before transaction `xid`.
    pub fn lookup(&self, c: &Container, oid: u64, xid: u64) -> Result<OmapEntry> {
        if let Some(entry) = self.resolved.lock().unwrap_or_else(|e| e.into_inner()).get(&(oid, xid)) {
            return Ok(*entry);
        }
        let entry = self.search(c, oid, xid)?;
        let mut resolved = self.resolved.lock().unwrap_or_else(|e| e.into_inner());
        if resolved.len() >= RESOLVED_LIMIT {
            resolved.clear();
        }
        resolved.insert((oid, xid), entry);
        Ok(entry)
    }

    fn search(&self, c: &Container, oid: u64, xid: u64) -> Result<OmapEntry> {
        let not_found = || Error::NotFound(format!("object {oid:#x} in object map"));
        let cmp = |key: &[u8]| -> Result<std::cmp::Ordering> {
            if key.len() < OMAP_KEY_LEN {
                return Err(Error::Corrupt("object map key too short".into()));
            }
            Ok((u64_at(key, 0), u64_at(key, 8)).cmp(&(oid, xid)))
        };
        let cursor =
            btree::search_le(c, &self.tree, &Children::Physical, &cmp)?.ok_or_else(not_found)?;
        let (key, value) = cursor.entry(&self.tree)?;
        if key.len() < OMAP_KEY_LEN || value.len() < OMAP_VAL_LEN {
            return Err(Error::Corrupt("object map entry too short".into()));
        }
        if u64_at(key, 0) != oid {
            return Err(not_found());
        }
        let flags = u32_at(value, 0);
        if flags & OMAP_VAL_DELETED != 0 {
            return Err(not_found());
        }
        if flags & (OMAP_VAL_ENCRYPTED | OMAP_VAL_NOHEADER) != 0 {
            return Err(Error::Unsupported("encrypted or header-less object".into()));
        }
        if u32_at(value, 4) != c.block_size() {
            return Err(Error::Unsupported("object larger than one block".into()));
        }
        Ok(OmapEntry { paddr: u64_at(value, 8), xid: u64_at(key, 8) })
    }
}
