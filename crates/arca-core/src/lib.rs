//! Arca: read-only APFS core. Platform independent: it only sees a
//! [`source::BlockSource`].
//!
//! Nothing in this crate can write to a disk: the source trait has no write method.

#![forbid(unsafe_code)]

pub mod btree;
pub mod checksum;
pub mod container;
pub mod decmpfs;
pub mod error;
pub mod gpt;
pub mod object;
pub mod omap;
pub mod source;
pub mod spaceman;
pub mod volume;

pub use error::{Error, Result};

pub(crate) fn u16_at(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

pub(crate) fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

pub(crate) fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}
