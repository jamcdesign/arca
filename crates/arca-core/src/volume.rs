//! One APFS volume: its superblock and the file-system records (inodes, directory
//! entries, extents, extended attributes). See docs/apfs-read-spec.md sections 6-8.

use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::Mutex;

use crate::btree::{self, Children, Node, Tree};
use crate::container::Container;
use crate::decmpfs::{ChunkCache, UF_COMPRESSED};
use crate::object::{
    ObjectHeader, OBJECT_TYPE_BTREE, OBJECT_TYPE_FS, OBJECT_TYPE_FSTREE, OBJECT_TYPE_MASK,
    OBJ_STORAGE_MASK,
};
use crate::omap::Omap;
use crate::{u16_at, u32_at, u64_at, Error, Result};

/// "APSB" read as a little-endian u32.
const APFS_MAGIC: u32 = 0x4253_5041;
const VOLUME_SUPERBLOCK_MIN_LEN: usize = 0x3C8;

pub const APFS_INCOMPAT_CASE_INSENSITIVE: u64 = 0x1;
const APFS_INCOMPAT_DATALESS_SNAPS: u64 = 0x2;
pub const APFS_INCOMPAT_NORMALIZATION_INSENSITIVE: u64 = 0x8;
const APFS_INCOMPAT_SEALED_VOLUME: u64 = 0x20;
const APFS_INCOMPAT_EXTENT_PREALLOC: u64 = 0x80;
/// Incompatible features Arca understands. Anything else is refused.
const APFS_SUPPORTED_INCOMPAT: u64 = APFS_INCOMPAT_CASE_INSENSITIVE
    | APFS_INCOMPAT_DATALESS_SNAPS
    | APFS_INCOMPAT_NORMALIZATION_INSENSITIVE
    | APFS_INCOMPAT_EXTENT_PREALLOC;

const APFS_FS_UNENCRYPTED: u64 = 0x1;

const OBJ_ID_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;
const OBJ_TYPE_SHIFT: u32 = 60;

const TYPE_INODE: u8 = 3;
const TYPE_XATTR: u8 = 4;
const TYPE_FILE_EXTENT: u8 = 8;
const TYPE_DIR_REC: u8 = 9;

/// Inode number of a volume's root directory.
pub const ROOT_INO: u64 = 2;
/// More records than any one folder or file is expected to have.
const MAX_RECORDS_PER_SCAN: usize = 8_000_000;
/// Largest extended attribute read into memory in one piece.
const MAX_XATTR_IN_MEMORY: u64 = 16 << 20;
/// BSD flag of a file whose contents are not on this disk.
pub const SF_DATALESS: u32 = 0x4000_0000;

const INODE_FIXED_LEN: usize = 92;
const INO_EXT_TYPE_NAME: u8 = 4;
const INO_EXT_TYPE_DSTREAM: u8 = 8;

const J_DREC_LEN_MASK: u32 = 0x0000_03FF;
const DREC_TYPE_MASK: u16 = 0x000F;
const DREC_FIXED_LEN: usize = 18;

const J_FILE_EXTENT_LEN_MASK: u64 = 0x00FF_FFFF_FFFF_FFFF;

const XATTR_DATA_STREAM: u16 = 0x1;
const XATTR_DATA_EMBEDDED: u16 = 0x2;
const SYMLINK_XATTR: &str = "com.apple.fs.symlink";
pub const DECMPFS_XATTR: &str = "com.apple.decmpfs";

pub const S_IFMT: u16 = 0o170000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFLNK: u16 = 0o120000;

#[derive(Debug, Clone)]
pub struct VolumeSuperblock {
    pub header: ObjectHeader,
    pub fs_index: u32,
    pub features: u64,
    pub readonly_compatible_features: u64,
    pub incompatible_features: u64,
    /// Blocks this volume currently uses.
    pub alloc_count: u64,
    pub root_tree_type: u32,
    pub omap_oid: u64,
    pub root_tree_oid: u64,
    pub revert_to_xid: u64,
    pub num_files: u64,
    pub num_directories: u64,
    pub num_symlinks: u64,
    pub num_snapshots: u64,
    pub uuid: [u8; 16],
    pub fs_flags: u64,
    pub name: String,
    pub role: u16,
}

impl VolumeSuperblock {
    /// Parses a block whose checksum the caller has already verified.
    pub fn parse(block: &[u8]) -> Result<Self> {
        if block.len() < VOLUME_SUPERBLOCK_MIN_LEN {
            return Err(Error::Corrupt("volume superblock too short".into()));
        }
        let header = ObjectHeader::parse(block);
        if header.object_type() != OBJECT_TYPE_FS || u32_at(block, 0x20) != APFS_MAGIC {
            return Err(Error::BadMagic);
        }
        let raw_name = &block[0x2C0..0x3C0];
        let name_len = raw_name.iter().position(|&b| b == 0).unwrap_or(raw_name.len());
        Ok(VolumeSuperblock {
            header,
            fs_index: u32_at(block, 0x24),
            features: u64_at(block, 0x28),
            readonly_compatible_features: u64_at(block, 0x30),
            incompatible_features: u64_at(block, 0x38),
            alloc_count: u64_at(block, 0x58),
            root_tree_type: u32_at(block, 0x74),
            omap_oid: u64_at(block, 0x80),
            root_tree_oid: u64_at(block, 0x88),
            revert_to_xid: u64_at(block, 0xA0),
            num_files: u64_at(block, 0xB8),
            num_directories: u64_at(block, 0xC0),
            num_symlinks: u64_at(block, 0xC8),
            num_snapshots: u64_at(block, 0xD8),
            uuid: block[0xF0..0x100].try_into().unwrap(),
            fs_flags: u64_at(block, 0x108),
            name: String::from_utf8_lossy(&raw_name[..name_len]).into_owned(),
            role: u16_at(block, 0x3C4),
        })
    }

    pub fn is_encrypted(&self) -> bool {
        self.fs_flags & APFS_FS_UNENCRYPTED == 0
    }

    pub fn is_sealed(&self) -> bool {
        self.incompatible_features & APFS_INCOMPAT_SEALED_VOLUME != 0
    }

    pub fn is_case_insensitive(&self) -> bool {
        self.incompatible_features & APFS_INCOMPAT_CASE_INSENSITIVE != 0
    }

    /// Directory keys carry a name hash on every volume macOS formats.
    fn has_hashed_names(&self) -> bool {
        self.incompatible_features
            & (APFS_INCOMPAT_CASE_INSENSITIVE | APFS_INCOMPAT_NORMALIZATION_INSENSITIVE)
            != 0
    }

    /// Why Arca will not read this volume, if it will not.
    pub fn check_readable(&self) -> Result<()> {
        if self.is_encrypted() {
            return Err(Error::Unsupported("encrypted volume (FileVault)".into()));
        }
        if self.is_sealed() {
            return Err(Error::Unsupported("sealed system volume".into()));
        }
        let unknown = self.incompatible_features & !APFS_SUPPORTED_INCOMPAT;
        if unknown != 0 {
            return Err(Error::Unsupported(format!(
                "volume incompatible features {unknown:#x}"
            )));
        }
        if self.revert_to_xid != 0 {
            return Err(Error::Unsupported("volume has a snapshot revert pending".into()));
        }
        if self.root_tree_type & OBJ_STORAGE_MASK != 0
            || self.root_tree_type & OBJECT_TYPE_MASK != OBJECT_TYPE_BTREE
        {
            return Err(Error::Unsupported(format!(
                "file-system tree type {:#x}",
                self.root_tree_type
            )));
        }
        Ok(())
    }
}

impl Container {
    /// The superblock of every volume in the container, readable or not.
    pub fn volumes(&self) -> Result<Vec<VolumeSuperblock>> {
        let omap = self.omap()?;
        let mut volumes = Vec::new();
        for (slot, &oid) in self.superblock().fs_oids.iter().enumerate() {
            if oid == 0 {
                continue;
            }
            let entry = omap.lookup(self, oid, self.xid())?;
            let block = self.read_object(entry.paddr)?;
            let sb = VolumeSuperblock::parse(&block)?;
            if sb.header.oid != oid || sb.fs_index as usize != slot {
                return Err(Error::Corrupt(format!("volume superblock in slot {slot}")));
            }
            volumes.push(sb);
        }
        Ok(volumes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inode {
    pub ino: u64,
    pub parent_id: u64,
    /// Id of the data stream: the object id of this file's extent records.
    pub private_id: u64,
    /// Nanoseconds since 1970-01-01 UTC.
    pub create_time: u64,
    pub mod_time: u64,
    pub change_time: u64,
    pub access_time: u64,
    pub internal_flags: u64,
    /// Directories: number of entries. Other files: number of hard links.
    pub nchildren_or_nlink: i32,
    pub bsd_flags: u32,
    pub uid: u32,
    pub gid: u32,
    pub mode: u16,
    pub uncompressed_size: u64,
    /// Size of the file's contents in bytes.
    pub size: u64,
    pub name: Option<String>,
    /// Compression type when macOS stored the contents compressed.
    pub compression: Option<u32>,
    /// True when the contents are not on this disk (a cloud-only placeholder).
    pub is_offline: bool,
}

impl Inode {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.mode & S_IFMT == S_IFLNK
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    /// Inode number the name refers to.
    pub file_id: u64,
    /// `DT_*` type: 4 directory, 8 regular file, 10 symbolic link.
    pub kind: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Xattr {
    /// The value is stored in the record.
    Embedded(Vec<u8>),
    /// The value is a data stream with this id and size.
    Stream { id: u64, size: u64 },
}

/// A mounted, readable volume.
pub struct Volume<'c> {
    container: &'c Container,
    superblock: VolumeSuperblock,
    omap: Omap,
    tree: Tree,
    xid: u64,
    pub(crate) chunk_cache: Mutex<Option<ChunkCache>>,
}

fn key_id_and_type(key: &[u8]) -> Result<(u64, u8)> {
    if key.len() < 8 {
        return Err(Error::Corrupt("file-system key too short".into()));
    }
    let raw = u64_at(key, 0);
    Ok((raw & OBJ_ID_MASK, (raw >> OBJ_TYPE_SHIFT) as u8))
}

fn name_from(bytes: &[u8]) -> Result<String> {
    match bytes.split_last() {
        Some((0, name)) if !name.contains(&0) => String::from_utf8(name.to_vec())
            .map_err(|_| Error::Corrupt("name is not valid UTF-8".into())),
        _ => Err(Error::Corrupt("name is not NUL-terminated".into())),
    }
}

impl<'c> Volume<'c> {
    /// Opens the volume in container slot `fs_index`, refusing anything Arca cannot
    /// read faithfully.
    pub fn open(container: &'c Container, fs_index: u32) -> Result<Volume<'c>> {
        let superblock = container
            .volumes()?
            .into_iter()
            .find(|v| v.fs_index == fs_index)
            .ok_or_else(|| Error::NotFound(format!("volume {fs_index}")))?;
        superblock.check_readable()?;

        let xid = container.xid();
        let omap = Omap::load(container, superblock.omap_oid)?;
        let root = omap.lookup(container, superblock.root_tree_oid, xid)?;
        let block = container.read_object(root.paddr)?;
        let header = ObjectHeader::parse(&block);
        if header.oid != superblock.root_tree_oid || header.subtype != OBJECT_TYPE_FSTREE {
            return Err(Error::Corrupt("file-system tree root".into()));
        }
        let tree = Tree::new(Node::parse(block)?, 0, 0)?;
        Ok(Volume { container, superblock, omap, tree, xid, chunk_cache: Mutex::new(None) })
    }

    pub fn superblock(&self) -> &VolumeSuperblock {
        &self.superblock
    }

    fn children(&self) -> Children<'_> {
        Children::Virtual(&self.omap, self.xid)
    }

    /// Calls `visit` for every record of `obj_id` with type `kind`, in key order,
    /// until it returns false.
    fn scan(
        &self,
        obj_id: u64,
        kind: u8,
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        // A key of the same object and type sorts at or after "the first of them".
        let cmp = |key: &[u8]| -> Result<Ordering> {
            Ok(match key_id_and_type(key)?.cmp(&(obj_id, kind)) {
                Ordering::Equal => Ordering::Greater,
                other => other,
            })
        };
        let children = self.children();
        let Some(mut cursor) = btree::seek_ge(self.container, &self.tree, &children, &cmp)? else {
            return Ok(());
        };
        // A damaged tree can list the same nodes over and over; a sound one never
        // repeats a key.
        let mut seen: HashSet<u64> = HashSet::new();
        loop {
            let (key, value) = cursor.entry(&self.tree)?;
            if key_id_and_type(key)? != (obj_id, kind) {
                return Ok(());
            }
            let mut hasher = DefaultHasher::new();
            key.hash(&mut hasher);
            if !seen.insert(hasher.finish()) || seen.len() > MAX_RECORDS_PER_SCAN {
                return Err(Error::Corrupt(format!("object {obj_id} has repeated records")));
            }
            if !visit(key, value)? {
                return Ok(());
            }
            if !cursor.advance(self.container, &self.tree, &children)? {
                return Ok(());
            }
        }
    }

    pub fn inode(&self, ino: u64) -> Result<Inode> {
        let mut found = None;
        self.scan(ino, TYPE_INODE, |_, value| {
            found = Some(parse_inode(ino, value)?);
            Ok(false)
        })?;
        let mut inode = found.ok_or_else(|| Error::NotFound(format!("inode {ino}")))?;
        // A compressed file has an empty data fork: its real size is in the
        // compression header.
        if inode.bsd_flags & UF_COMPRESSED != 0 {
            if let Some(header) = self.compression_header(ino)? {
                inode.size = header.size;
                inode.compression = Some(header.kind);
                inode.is_offline = header.is_dataless();
            }
        }
        if inode.bsd_flags & SF_DATALESS != 0 {
            inode.is_offline = true;
        }
        Ok(inode)
    }

    /// The entries of directory `ino`, in on-disk (hash) order.
    pub fn read_dir(&self, ino: u64) -> Result<Vec<DirEntry>> {
        let hashed = self.superblock.has_hashed_names();
        let mut entries = Vec::new();
        self.scan(ino, TYPE_DIR_REC, |key, value| {
            let name_bytes = if hashed {
                if key.len() < 12 {
                    return Err(Error::Corrupt("directory key too short".into()));
                }
                let len = (u32_at(key, 8) & J_DREC_LEN_MASK) as usize;
                key.get(12..12 + len)
            } else {
                if key.len() < 10 {
                    return Err(Error::Corrupt("directory key too short".into()));
                }
                key.get(10..10 + u16_at(key, 8) as usize)
            };
            let name_bytes =
                name_bytes.ok_or_else(|| Error::Corrupt("directory name out of bounds".into()))?;
            if value.len() < DREC_FIXED_LEN {
                return Err(Error::Corrupt("directory entry too short".into()));
            }
            entries.push(DirEntry {
                name: name_from(name_bytes)?,
                file_id: u64_at(value, 0),
                kind: (u16_at(value, 16) & DREC_TYPE_MASK) as u8,
            });
            Ok(true)
        })?;
        Ok(entries)
    }

    /// All extended attributes of `ino`, by name.
    pub fn xattrs(&self, ino: u64) -> Result<Vec<(String, Xattr)>> {
        let mut attrs = Vec::new();
        self.scan(ino, TYPE_XATTR, |key, value| {
            if key.len() < 10 || value.len() < 4 {
                return Err(Error::Corrupt("extended attribute record too short".into()));
            }
            let name = key
                .get(10..10 + u16_at(key, 8) as usize)
                .ok_or_else(|| Error::Corrupt("attribute name out of bounds".into()))?;
            let flags = u16_at(value, 0);
            let data = value
                .get(4..4 + u16_at(value, 2) as usize)
                .ok_or_else(|| Error::Corrupt("attribute value out of bounds".into()))?;
            let attr = match (flags & XATTR_DATA_EMBEDDED != 0, flags & XATTR_DATA_STREAM != 0) {
                (true, false) => Xattr::Embedded(data.to_vec()),
                (false, true) if data.len() == 48 => {
                    Xattr::Stream { id: u64_at(data, 0), size: u64_at(data, 8) }
                }
                _ => return Err(Error::Corrupt("extended attribute storage flags".into())),
            };
            attrs.push((name_from(name)?, attr));
            Ok(true)
        })?;
        Ok(attrs)
    }

    pub fn xattr(&self, ino: u64, name: &str) -> Result<Option<Xattr>> {
        Ok(self.xattrs(ino)?.into_iter().find(|(n, _)| n == name).map(|(_, a)| a))
    }

    /// The whole value of an extended attribute.
    pub fn read_xattr(&self, attr: &Xattr) -> Result<Vec<u8>> {
        match attr {
            Xattr::Embedded(data) => Ok(data.clone()),
            Xattr::Stream { id, size } => {
                if *size > MAX_XATTR_IN_MEMORY {
                    return Err(Error::Unsupported("extended attribute too large".into()));
                }
                let mut data = vec![0u8; *size as usize];
                self.read_stream(*id, *size, 0, &mut data)?;
                Ok(data)
            }
        }
    }

    /// The target path of a symbolic link.
    pub fn read_link(&self, ino: u64) -> Result<String> {
        match self.xattr(ino, SYMLINK_XATTR)? {
            Some(Xattr::Embedded(data)) => name_from(&data),
            _ => Err(Error::Corrupt(format!("inode {ino} has no symbolic link target"))),
        }
    }

    /// Reads the contents of a regular file. Returns the number of bytes read,
    /// which is less than `buf.len()` only at the end of the file.
    pub fn read_file(&self, inode: &Inode, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if inode.bsd_flags & SF_DATALESS != 0 {
            return Err(Error::Offline);
        }
        if inode.bsd_flags & UF_COMPRESSED != 0 {
            return self.read_compressed(inode, offset, buf);
        }
        self.read_stream(inode.private_id, inode.size, offset, buf)
    }

    /// The extent of stream `id` that starts at or before `pos`, as
    /// (logical start, length in bytes, first block; zero for a hole).
    fn extent_at_or_before(&self, id: u64, pos: u64) -> Result<Option<(u64, u64, u64)>> {
        let cmp = |key: &[u8]| -> Result<Ordering> {
            Ok(match key_id_and_type(key)?.cmp(&(id, TYPE_FILE_EXTENT)) {
                Ordering::Equal if key.len() >= 16 => u64_at(key, 8).cmp(&pos),
                Ordering::Equal => return Err(Error::Corrupt("extent key too short".into())),
                other => other,
            })
        };
        let children = self.children();
        let Some(cursor) = btree::search_le(self.container, &self.tree, &children, &cmp)? else {
            return Ok(None);
        };
        let (key, value) = cursor.entry(&self.tree)?;
        if key_id_and_type(key)? != (id, TYPE_FILE_EXTENT) {
            return Ok(None);
        }
        self.parse_extent(key, value).map(Some)
    }

    /// The first extent of stream `id` that starts after `pos`.
    fn extent_after(&self, id: u64, pos: u64) -> Result<Option<(u64, u64, u64)>> {
        let cmp = |key: &[u8]| -> Result<Ordering> {
            Ok(match key_id_and_type(key)?.cmp(&(id, TYPE_FILE_EXTENT)) {
                Ordering::Equal if key.len() >= 16 => match u64_at(key, 8).cmp(&pos) {
                    Ordering::Greater => Ordering::Greater,
                    _ => Ordering::Less,
                },
                Ordering::Equal => return Err(Error::Corrupt("extent key too short".into())),
                other => other,
            })
        };
        let children = self.children();
        let Some(cursor) = btree::seek_ge(self.container, &self.tree, &children, &cmp)? else {
            return Ok(None);
        };
        let (key, value) = cursor.entry(&self.tree)?;
        if key_id_and_type(key)? != (id, TYPE_FILE_EXTENT) {
            return Ok(None);
        }
        self.parse_extent(key, value).map(Some)
    }

    fn parse_extent(&self, key: &[u8], value: &[u8]) -> Result<(u64, u64, u64)> {
        if key.len() < 16 || value.len() < 16 {
            return Err(Error::Corrupt("extent record too short".into()));
        }
        let start = u64_at(key, 8);
        let len = u64_at(value, 0) & J_FILE_EXTENT_LEN_MASK;
        let block_size = self.container.block_size() as u64;
        if len == 0 || len % block_size != 0 || start.checked_add(len).is_none() {
            return Err(Error::Corrupt(format!("extent of {len} bytes at {start}")));
        }
        Ok((start, len, u64_at(value, 8)))
    }

    /// Reads from a data stream of logical size `size`. Ranges no extent covers,
    /// and extents without a block address, read as zeros.
    pub fn read_stream(&self, id: u64, size: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if offset >= size {
            return Ok(0);
        }
        let total = buf.len().min(usize::try_from(size - offset).unwrap_or(usize::MAX));
        let mut done = 0;
        while done < total {
            let pos = offset + done as u64;
            let left = (total - done) as u64;
            let covering = self
                .extent_at_or_before(id, pos)?
                .filter(|&(start, len, _)| pos < start + len);
            let (run, data_at) = match covering {
                Some((start, len, paddr)) => {
                    let run = left.min(start + len - pos);
                    (run, (paddr != 0).then_some((paddr, pos - start)))
                }
                None => {
                    let hole_end = match self.extent_after(id, pos)? {
                        Some((start, _, _)) if start > pos => start,
                        Some(_) => return Err(Error::Corrupt(format!("extents of stream {id} are out of order"))),
                        None => size,
                    };
                    (left.min(hole_end - pos), None)
                }
            };
            let chunk = &mut buf[done..done + run as usize];
            match data_at {
                Some((paddr, within)) => self.container.read_data(paddr, within, chunk)?,
                None => chunk.fill(0),
            }
            done += run as usize;
        }
        Ok(total)
    }
}

fn parse_inode(ino: u64, value: &[u8]) -> Result<Inode> {
    if value.len() < INODE_FIXED_LEN {
        return Err(Error::Corrupt(format!("inode {ino} record too short")));
    }
    let mut inode = Inode {
        ino,
        parent_id: u64_at(value, 0x00),
        private_id: u64_at(value, 0x08),
        create_time: u64_at(value, 0x10),
        mod_time: u64_at(value, 0x18),
        change_time: u64_at(value, 0x20),
        access_time: u64_at(value, 0x28),
        internal_flags: u64_at(value, 0x30),
        nchildren_or_nlink: u32_at(value, 0x38) as i32,
        bsd_flags: u32_at(value, 0x44),
        uid: u32_at(value, 0x48),
        gid: u32_at(value, 0x4C),
        mode: u16_at(value, 0x50),
        uncompressed_size: u64_at(value, 0x54),
        size: 0,
        name: None,
        compression: None,
        is_offline: false,
    };

    // Extended fields: a table of (type, flags, size) followed by the values, each
    // padded to 8 bytes.
    let fields = &value[INODE_FIXED_LEN..];
    if fields.is_empty() {
        return Ok(inode);
    }
    let bad = || Error::Corrupt(format!("inode {ino} extended fields"));
    if fields.len() < 4 {
        return Err(bad());
    }
    let count = u16_at(fields, 0) as usize;
    let mut data_at = 4 + 4 * count;
    for i in 0..count {
        let entry = fields.get(4 + 4 * i..8 + 4 * i).ok_or_else(bad)?;
        let size = u16_at(entry, 2) as usize;
        let data = fields.get(data_at..data_at + size).ok_or_else(bad)?;
        match entry[0] {
            INO_EXT_TYPE_NAME => inode.name = Some(name_from(data)?),
            INO_EXT_TYPE_DSTREAM if size >= 8 => inode.size = u64_at(data, 0),
            INO_EXT_TYPE_DSTREAM => return Err(bad()),
            _ => {}
        }
        data_at += (size + 7) & !7;
    }
    Ok(inode)
}
