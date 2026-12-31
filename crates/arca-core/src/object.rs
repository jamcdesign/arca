//! The 32-byte header (`obj_phys_t`) that starts every APFS object.

use crate::{u32_at, u64_at};

pub const OBJ_HEADER_SIZE: usize = 32;

pub const OBJECT_TYPE_MASK: u32 = 0x0000_FFFF;
pub const OBJECT_TYPE_NX_SUPERBLOCK: u32 = 0x1;
pub const OBJECT_TYPE_BTREE: u32 = 0x2;
pub const OBJECT_TYPE_BTREE_NODE: u32 = 0x3;
pub const OBJECT_TYPE_OMAP: u32 = 0xB;
pub const OBJECT_TYPE_CHECKPOINT_MAP: u32 = 0xC;
pub const OBJECT_TYPE_FS: u32 = 0xD;
pub const OBJECT_TYPE_FSTREE: u32 = 0xE;

/// Storage class bits of `o_type`. Neither bit set means a virtual object.
pub const OBJ_STORAGE_MASK: u32 = 0xC000_0000;
pub const OBJ_PHYSICAL: u32 = 0x4000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectHeader {
    pub checksum: u64,
    pub oid: u64,
    pub xid: u64,
    pub type_and_flags: u32,
    pub subtype: u32,
}

impl ObjectHeader {
    /// `block` must be at least [`OBJ_HEADER_SIZE`] bytes.
    pub fn parse(block: &[u8]) -> Self {
        ObjectHeader {
            checksum: u64_at(block, 0),
            oid: u64_at(block, 8),
            xid: u64_at(block, 16),
            type_and_flags: u32_at(block, 24),
            subtype: u32_at(block, 28),
        }
    }

    pub fn object_type(&self) -> u32 {
        self.type_and_flags & OBJECT_TYPE_MASK
    }
}
