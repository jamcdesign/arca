//! Changing one volume: its superblock, its object map and its files.
//! See docs/apfs-write-spec.md sections 3, 5, 6 and 7.

use arca_core::{Error, Result};

use crate::names;
use crate::tree::{Edit, Kind, Record};
use crate::txn::{corrupt, Txn};
use crate::{put_u16, put_u32, put_u64, refuse, u16_at, u32_at, u64_at};

// Record types of the file-system tree.
const T_EXTENT: u8 = 2;
const T_INODE: u8 = 3;
const T_XATTR: u8 = 4;
const T_DSTREAM_ID: u8 = 6;
const T_FILE_EXTENT: u8 = 8;
const T_DIR_REC: u8 = 9;

// Offsets in the volume superblock.
const V_ALLOC_COUNT: usize = 0x58;
const V_OMAP: usize = 0x80;
const V_ROOT_TREE: usize = 0x88;
const V_EXTENTREF: usize = 0x90;
const V_NEXT_OBJ_ID: usize = 0xB0;
const V_NUM_FILES: usize = 0xB8;
const V_NUM_DIRS: usize = 0xC0;
const V_NUM_SYMLINKS: usize = 0xC8;
const V_NUM_OTHER: usize = 0xD0;
const V_TOTAL_ALLOCED: usize = 0xE0;
const V_TOTAL_FREED: usize = 0xE8;
const V_LAST_MOD: usize = 0x100;
const V_MODIFIED_BY: usize = 0x140;
const MODIFIED_BY_LEN: usize = 48;
const ARCA_ID: &[u8] = b"arca (0.1.0)";

// Offsets in an inode value.
const I_PARENT: usize = 0;
const I_PRIVATE: usize = 8;
const I_MOD_TIME: usize = 24;
const I_CHANGE_TIME: usize = 32;
const I_FLAGS: usize = 48;
const I_COUNT: usize = 56;
const I_GENERATION: usize = 64;
const I_BSD_FLAGS: usize = 68;
const I_MODE: usize = 80;
const INODE_LEN: usize = 92;
const INODE_PRIVATE: u64 = 0x1;
const INODE_DIR_STATS: u64 = 0x2;
const INODE_NO_RSRC_FORK: u64 = 0x8000;
const XF_NAME: u8 = 4;
const XF_DSTREAM: u8 = 8;
const XF_DIR_STATS_KEY: u8 = 10;
/// Locked items, and files whose contents are not on this disk (dataless).
const IMMUTABLE: u32 = 0x2 | 0x4 | 0x2_0000 | 0x4_0000 | 0x4000_0000;
/// Set while macOS is in the middle of cutting a file short.
const INODE_BEING_TRUNCATED: u64 = 0x4;

const S_IFMT: u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;
const KIND_NEW: u64 = 1;
const ROOT_DIR: u64 = 2;
const FIRST_USER_ID: u64 = 16;

/// The volume a transaction changes.
pub(crate) struct Vol {
    /// The volume superblock, as it will be written.
    sb: Vec<u8>,
    sb_block: u64,
    pub(crate) omap_root: u64,
    omap_phys: u64,
    container_omap_root: u64,
    container_omap_phys: u64,
    fs_root: u64,
    extentref_root: u64,
    case_insensitive: bool,
    /// Nanoseconds since 1970, for every time stamp of this transaction.
    now: u64,
}

fn jkey(id: u64, kind: u8) -> Vec<u8> {
    (id | (kind as u64) << 60).to_le_bytes().to_vec()
}

fn key_is(key: &[u8], id: u64, kind: u8) -> bool {
    key.len() >= 8 && u64_at(key, 0) == id | (kind as u64) << 60
}

fn omap_key(oid: u64, xid: u64) -> Vec<u8> {
    let mut key = vec![0u8; 16];
    put_u64(&mut key, 0, oid);
    put_u64(&mut key, 8, xid);
    key
}

/// The extended fields after the fixed part of an inode: (type, flags, value).
fn xfields(value: &[u8]) -> Result<Vec<(u8, u8, Vec<u8>)>> {
    let blob = &value[INODE_LEN.min(value.len())..];
    if blob.is_empty() {
        return Ok(Vec::new());
    }
    let bad = || corrupt("extended fields of an inode");
    if blob.len() < 4 {
        return Err(bad());
    }
    let count = u16_at(blob, 0) as usize;
    let mut at = 4 + count * 4;
    let mut fields = Vec::new();
    for i in 0..count {
        let head = 4 + i * 4;
        if head + 4 > blob.len() {
            return Err(bad());
        }
        let size = u16_at(blob, head + 2) as usize;
        let data = blob.get(at..at + size).ok_or_else(bad)?;
        fields.push((blob[head], blob[head + 1], data.to_vec()));
        at += size.div_ceil(8) * 8;
    }
    Ok(fields)
}

fn with_xfields(fixed: &[u8], fields: &[(u8, u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = fixed[..INODE_LEN].to_vec();
    if fields.is_empty() {
        return out;
    }
    let used: usize = fields.iter().map(|f| f.2.len().div_ceil(8) * 8).sum();
    out.extend_from_slice(&(fields.len() as u16).to_le_bytes());
    out.extend_from_slice(&(used as u16).to_le_bytes());
    for (kind, flags, data) in fields {
        out.extend_from_slice(&[*kind, *flags]);
        out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    }
    for (_, _, data) in fields {
        out.extend_from_slice(data);
        out.resize(out.len() + data.len().div_ceil(8) * 8 - data.len(), 0);
    }
    out
}

fn name_field(name: &str) -> Vec<u8> {
    let mut data = name.as_bytes().to_vec();
    data.push(0);
    data
}

impl Txn<'_> {
    fn vol(&mut self) -> &mut Vol {
        self.vol.as_mut().expect("volume opened")
    }

    /// Prepares volume `fs_index` for changes, refusing anything this writer
    /// does not fully handle. `now` is the time in nanoseconds since 1970.
    pub fn open_volume(&mut self, fs_index: u32, now: u64) -> Result<()> {
        if self.vol.is_some() {
            return Err(refuse("one volume per transaction"));
        }
        let nx = self.c.superblock().clone();
        if nx.incompatible_features != 0x2 || nx.readonly_compatible_features != 0 || nx.features & !0x3 != 0 || nx.block_size != 4096 {
            return Err(refuse("container format or features this writer was not tested with"));
        }
        if u64_at(&self.old_sb, 0x4E0) != 0 || u64_at(&self.old_sb, 0x4E8) != 0 || u64_at(&self.old_sb, 0x4F0) & 0x4 != 0 {
            return Err(refuse("container is being resized or uses software encryption"));
        }
        let reaper = self.c.read_ephemeral(nx.reaper_oid)?;
        if u32_at(&reaper, 0x40) & 0x2 != 0 || u64_at(&reaper, 0x30) != u64_at(&reaper, 0x38) {
            return Err(refuse("the container is still deleting a volume or a snapshot"));
        }
        // A reap list may exist, but it must be empty.
        let list = u64_at(&reaper, 0x30);
        if list != 0 && u32_at(&self.c.read_ephemeral(list)?, 0x30) != 0 {
            return Err(refuse("the container has deletions waiting to be finished by macOS"));
        }
        let parsed = self.c.volumes()?.into_iter().find(|v| v.fs_index == fs_index).ok_or_else(|| Error::NotFound(format!("volume {fs_index}")))?;
        parsed.check_readable()?;
        if parsed.incompatible_features & !0x9 != 0 || parsed.incompatible_features & 0x9 == 0 || parsed.readonly_compatible_features != 0 {
            return Err(refuse(format!("volume features {:#x}", parsed.incompatible_features)));
        }
        if parsed.num_snapshots != 0 {
            return Err(refuse("the volume has snapshots"));
        }
        if parsed.fs_flags & 0x1 == 0 || parsed.fs_flags & !0x41 != 0 || (parsed.role != 0 && parsed.role != 0x40) {
            return Err(refuse("encrypted, system or otherwise special volume"));
        }

        self.release_old()?;
        let xid = self.xid;

        // The container's object map, copied for this transaction.
        let old = nx.omap_oid;
        let mut omap = self.c.read_object(old)?.to_vec();
        let container_omap_root = u64_at(&omap, 0x30);
        let container_omap_phys = self.alloc_one()?;
        put_u64(&mut omap, 8, container_omap_phys);
        put_u64(&mut omap, 16, xid);
        self.blocks.insert(container_omap_phys, omap);
        self.objects.insert(container_omap_phys);
        self.free(old, 1);
        put_u64(&mut self.old_sb, 0xA0, container_omap_phys);

        // The volume superblock, through that map.
        let oid = parsed.header.oid;
        let record = self.find_le(Kind::ContainerOmap, container_omap_root, &omap_key(oid, xid))?;
        let (old_key, mut value) = record.filter(|r| u64_at(&r.0, 0) == oid).ok_or_else(|| corrupt("volume superblock is not in the container's object map"))?;
        let old_block = u64_at(&value, 8);
        let mut sb = self.c.read_object(old_block)?.to_vec();
        if u64_at(&sb, 8) != oid || sb.len() != self.block_size {
            return Err(corrupt("volume superblock"));
        }
        // Reserved space and size limits are rules this writer does not enforce.
        if u64_at(&sb, 0x48) != 0 || u64_at(&sb, 0x50) != 0 {
            return Err(refuse("the volume has reserved space or a size limit"));
        }
        // Reverts, encryption changes, sealed or grouped volumes.
        let zero = |at: usize| u64_at(&sb, at) == 0;
        if !(zero(0xA0) && zero(0xA8) && zero(0x3C8) && zero(0x3D0) && zero(0x3F0) && zero(0x3F8) && zero(0x400) && zero(0x408)) {
            return Err(refuse("the volume is sealed, grouped, or has a revert or an encryption change pending"));
        }
        let sb_block = self.alloc_one()?;
        put_u64(&mut value, 8, sb_block);
        let new_root = self.edit(Kind::ContainerOmap, container_omap_root, Edit::Replace { old: &old_key, key: &omap_key(oid, xid), value: &value })?;
        put_u64(self.blocks.get_mut(&container_omap_phys).expect("just stored"), 0x30, new_root);
        self.free(old_block, 1);

        // The volume's own object map.
        let old = u64_at(&sb, V_OMAP);
        let mut omap = self.c.read_object(old)?.to_vec();
        if u32_at(&omap, 0x20) & 0xE != 0 || u32_at(&omap, 0x24) != 0 || u64_at(&omap, 0x40) != 0 || u64_at(&omap, 0x48) != 0 || u64_at(&omap, 0x50) != 0 {
            return Err(refuse("the volume's object map has snapshots or a change in progress"));
        }
        let omap_root = u64_at(&omap, 0x30);
        let omap_phys = self.alloc_one()?;
        put_u64(&mut omap, 8, omap_phys);
        put_u64(&mut omap, 16, xid);
        self.blocks.insert(omap_phys, omap);
        self.objects.insert(omap_phys);
        self.free(old, 1);
        put_u64(&mut sb, V_OMAP, omap_phys);

        put_u64(&mut sb, 16, xid);
        put_u64(&mut sb, V_LAST_MOD, now);
        // Who modified the volume last: newest first, without repeating ourselves.
        let ours = &sb[V_MODIFIED_BY..V_MODIFIED_BY + 32];
        if !(ours.starts_with(ARCA_ID) && ours[ARCA_ID.len()] == 0) {
            sb.copy_within(V_MODIFIED_BY..V_MODIFIED_BY + 7 * MODIFIED_BY_LEN, V_MODIFIED_BY + MODIFIED_BY_LEN);
            sb[V_MODIFIED_BY..V_MODIFIED_BY + 32].fill(0);
            sb[V_MODIFIED_BY..V_MODIFIED_BY + ARCA_ID.len()].copy_from_slice(ARCA_ID);
        }
        put_u64(&mut sb, V_MODIFIED_BY + 32, now);
        put_u64(&mut sb, V_MODIFIED_BY + 40, xid);

        self.vol = Some(Vol {
            fs_root: u64_at(&sb, V_ROOT_TREE),
            extentref_root: u64_at(&sb, V_EXTENTREF),
            sb,
            sb_block,
            omap_root,
            omap_phys,
            container_omap_root: new_root,
            container_omap_phys,
            case_insensitive: parsed.is_case_insensitive(),
            now,
        });
        // The directories every volume has must be there.
        self.inode(ROOT_DIR)?;
        self.inode(3)?;
        Ok(())
    }

    /// Puts the volume superblock among the blocks to write.
    pub(crate) fn finish_volume(&mut self) -> Result<()> {
        if let Some(vol) = &self.vol {
            debug_assert_eq!(u64_at(&self.blocks[&vol.container_omap_phys], 0x30), vol.container_omap_root);
            let (block, sb) = (vol.sb_block, vol.sb.clone());
            self.blocks.insert(block, sb);
            self.objects.insert(block);
        }
        Ok(())
    }

    /// Blocks the volume gained or lost.
    pub(crate) fn count_blocks(&mut self, delta: i64) {
        let sb = &mut self.vol().sb;
        let count = (u64_at(sb, V_ALLOC_COUNT) as i64 + delta).max(0) as u64;
        put_u64(sb, V_ALLOC_COUNT, count);
        let total = if delta > 0 { V_TOTAL_ALLOCED } else { V_TOTAL_FREED };
        let sum = u64_at(sb, total) + delta.unsigned_abs();
        put_u64(sb, total, sum);
    }

    fn bump(&mut self, at: usize, delta: i64) {
        let sb = &mut self.vol().sb;
        let value = (u64_at(sb, at) as i64 + delta).max(0) as u64;
        put_u64(sb, at, value);
    }

    pub(crate) fn volume_omap_edit(&mut self, edit: Edit) -> Result<()> {
        let (root, phys) = (self.vol().omap_root, self.vol().omap_phys);
        let new_root = self.edit(Kind::VolumeOmap, root, edit)?;
        self.vol().omap_root = new_root;
        put_u64(self.blocks.get_mut(&phys).expect("object map copied"), 0x30, new_root);
        Ok(())
    }

    fn fs_edit(&mut self, edit: Edit) -> Result<()> {
        let root = self.vol().fs_root;
        self.edit(Kind::Fs, root, edit).map(|_| ())
    }

    fn fs_get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let root = self.vol().fs_root;
        self.get(Kind::Fs, root, key)
    }

    /// Every record of object `id` with type `kind`.
    fn fs_records(&mut self, id: u64, kind: u8) -> Result<Vec<Record>> {
        let root = self.vol().fs_root;
        self.scan(Kind::Fs, root, &jkey(id, kind), &|key| key_is(key, id, kind))
    }

    fn extentref_edit(&mut self, edit: Edit) -> Result<()> {
        let root = self.vol().extentref_root;
        let new_root = self.edit(Kind::ExtentRef, root, edit)?;
        let vol = self.vol();
        vol.extentref_root = new_root;
        put_u64(&mut vol.sb, V_EXTENTREF, new_root);
        Ok(())
    }

    // ---- inodes and names ----------------------------------------------------

    fn inode(&mut self, ino: u64) -> Result<Vec<u8>> {
        let value = self.fs_get(&jkey(ino, T_INODE))?.ok_or_else(|| Error::NotFound(format!("inode {ino}")))?;
        if value.len() < INODE_LEN {
            return Err(corrupt(format!("inode {ino}")));
        }
        Ok(value)
    }

    fn put_inode(&mut self, ino: u64, value: &[u8]) -> Result<()> {
        let key = jkey(ino, T_INODE);
        self.fs_edit(Edit::Replace { old: &key, key: &key, value })
    }

    /// A directory that may gain or lose entries, or an error saying why not.
    fn writable_dir(&mut self, ino: u64) -> Result<Vec<u8>> {
        let inode = self.inode(ino)?;
        if u16_at(&inode, I_MODE) & S_IFMT != S_IFDIR {
            return Err(Error::NotFound(format!("directory {ino}")));
        }
        if (ino < FIRST_USER_ID && ino != ROOT_DIR) || u64_at(&inode, I_FLAGS) & (INODE_PRIVATE | INODE_DIR_STATS) != 0 {
            return Err(refuse("this folder is managed by macOS"));
        }
        if u32_at(&inode, I_BSD_FLAGS) & IMMUTABLE != 0 {
            return Err(refuse("the folder is locked"));
        }
        Ok(inode)
    }

    fn dir_key(&mut self, parent: u64, name: &str) -> Result<Vec<u8>> {
        names::check(name).map_err(refuse)?;
        let hash = names::hash(name, self.vol().case_insensitive).ok_or_else(|| refuse("the name has a character whose APFS case folding Arca is not sure of"))?;
        let mut key = jkey(parent, T_DIR_REC);
        key.extend_from_slice(&(hash << 10 | (name.len() as u32 + 1)).to_le_bytes());
        key.extend_from_slice(name.as_bytes());
        key.push(0);
        Ok(key)
    }

    /// The entry of `parent` that APFS considers to have this name.
    fn lookup(&mut self, parent: u64, name: &str) -> Result<Option<Record>> {
        let fold = self.vol().case_insensitive;
        let wanted = names::normalize(name, fold);
        for (key, value) in self.fs_records(parent, T_DIR_REC)? {
            let stored = key.get(12..key.len().saturating_sub(1)).and_then(|b| std::str::from_utf8(b).ok()).ok_or_else(|| corrupt("directory entry name"))?;
            let same = match (&wanted, names::normalize(stored, fold)) {
                (Some(a), Some(b)) => *a == b,
                _ => stored == name,
            };
            if same {
                if value.len() < 18 {
                    return Err(corrupt("directory entry"));
                }
                return Ok(Some((key, value)));
            }
        }
        Ok(None)
    }

    fn touch_parent(&mut self, ino: u64, mut inode: Vec<u8>, children: i32) -> Result<()> {
        let now = self.vol().now;
        let count = u32_at(&inode, I_COUNT) as i32 + children;
        if count < 0 {
            return Err(corrupt("a folder has fewer entries than its count says"));
        }
        put_u32(&mut inode, I_COUNT, count as u32);
        put_u64(&mut inode, I_MOD_TIME, now);
        put_u64(&mut inode, I_CHANGE_TIME, now);
        let generation = u32_at(&inode, I_GENERATION).wrapping_add(1);
        put_u32(&mut inode, I_GENERATION, generation);
        self.put_inode(ino, &inode)
    }

    // ---- operations ----------------------------------------------------------

    /// Creates a folder, or a file holding `data`, in directory `parent`.
    /// Returns its inode number.
    fn create_inner(&mut self, parent: u64, name: &str, data: Option<&[u8]>) -> Result<u64> {
        let parent_inode = self.writable_dir(parent)?;
        let key = self.dir_key(parent, name)?;
        if self.lookup(parent, name)?.is_some() {
            return Err(Error::Unsupported(format!("\"{name}\" already exists")));
        }
        let now = self.vol().now;
        let ino = u64_at(&self.vol().sb, V_NEXT_OBJ_ID);
        put_u64(&mut self.vol().sb, V_NEXT_OBJ_ID, ino + 1);
        let size = data.map_or(0, |d| d.len() as u64);

        let mut inode = vec![0u8; INODE_LEN];
        put_u64(&mut inode, I_PARENT, parent);
        put_u64(&mut inode, I_PRIVATE, ino);
        for at in [16, 24, 32, 40] {
            put_u64(&mut inode, at, now);
        }
        put_u64(&mut inode, I_FLAGS, INODE_NO_RSRC_FORK);
        put_u32(&mut inode, I_COUNT, if data.is_some() { 1 } else { 0 });
        inode[72..80].copy_from_slice(&parent_inode[72..80]); // owner and group
        put_u16(&mut inode, I_MODE, if data.is_some() { S_IFREG | 0o644 } else { S_IFDIR | 0o755 });
        let mut fields = vec![(XF_NAME, 0x02, name_field(name))];

        if size > 0 {
            let data = data.unwrap();
            let block_size = self.block_size as u64;
            let mut done = 0u64; // blocks
            let total = size.div_ceil(block_size);
            while done < total {
                let (start, count) = self.alloc(total - done)?;
                for i in 0..count {
                    let from = ((done + i) * block_size) as usize;
                    let mut block = data[from..data.len().min(from + block_size as usize)].to_vec();
                    block.resize(block_size as usize, 0);
                    self.blocks.insert(start + i, block);
                }
                let mut extent_key = jkey(ino, T_FILE_EXTENT);
                extent_key.extend_from_slice(&(done * block_size).to_le_bytes());
                let mut extent = vec![0u8; 24];
                put_u64(&mut extent, 0, count * block_size);
                put_u64(&mut extent, 8, start);
                self.fs_edit(Edit::Insert(&extent_key, &extent))?;
                let mut reference = vec![0u8; 20];
                put_u64(&mut reference, 0, count | KIND_NEW << 60);
                put_u64(&mut reference, 8, ino);
                put_u32(&mut reference, 16, 1);
                self.extentref_edit(Edit::Insert(&jkey(start, T_EXTENT), &reference))?;
                self.count_blocks(count as i64);
                done += count;
            }
            let mut stream = vec![0u8; 40];
            put_u64(&mut stream, 0, size);
            put_u64(&mut stream, 8, total * block_size);
            put_u64(&mut stream, 24, size);
            fields.push((XF_DSTREAM, 0x20, stream));
            self.fs_edit(Edit::Insert(&jkey(ino, T_DSTREAM_ID), &1u32.to_le_bytes()))?;
        }
        self.fs_edit(Edit::Insert(&jkey(ino, T_INODE), &with_xfields(&inode, &fields)))?;

        let mut entry = vec![0u8; 18];
        put_u64(&mut entry, 0, ino);
        put_u64(&mut entry, 8, now);
        put_u16(&mut entry, 16, if data.is_some() { 8 } else { 4 });
        self.fs_edit(Edit::Insert(&key, &entry))?;
        self.touch_parent(parent, parent_inode, 1)?;
        self.bump(if data.is_some() { V_NUM_FILES } else { V_NUM_DIRS }, 1);
        Ok(ino)
    }

    /// Drops one reference to `count` blocks from `start`, freeing what nothing
    /// refers to any more.
    fn put_phys(&mut self, start: u64, count: u64) -> Result<()> {
        let root = self.vol().extentref_root;
        let end = start + count;
        let first = self.find_le(Kind::ExtentRef, root, &jkey(start, T_EXTENT))?.map_or(jkey(start, T_EXTENT), |r| r.0);
        let records = self.scan(Kind::ExtentRef, root, &first, &|key| u64_at(key, 0) & 0x0FFF_FFFF_FFFF_FFFF < end)?;
        let mut covered = 0;
        for (key, value) in records {
            if value.len() != 20 || u64_at(&key, 0) >> 60 != T_EXTENT as u64 {
                return Err(corrupt("extent reference"));
            }
            let from = u64_at(&key, 0) & 0x0FFF_FFFF_FFFF_FFFF;
            let (length, kind) = (u64_at(&value, 0) & 0x0FFF_FFFF_FFFF_FFFF, u64_at(&value, 0) >> 60);
            let to = from + length;
            let (cut_from, cut_to) = (from.max(start), to.min(end));
            if cut_from >= cut_to {
                continue;
            }
            let references = u32_at(&value, 16) as i32;
            if kind != KIND_NEW || references < 1 {
                return Err(refuse("the file shares blocks with a snapshot"));
            }
            let piece = |from: u64, to: u64, references: i32| {
                let mut v = value.clone();
                put_u64(&mut v, 0, (to - from) | kind << 60);
                put_u32(&mut v, 16, references as u32);
                (jkey(from, T_EXTENT), v)
            };
            self.extentref_edit(Edit::Remove(&key))?;
            let mut keep = Vec::new();
            if from < cut_from {
                keep.push(piece(from, cut_from, references));
            }
            if references > 1 {
                keep.push(piece(cut_from, cut_to, references - 1));
            } else {
                self.free(cut_from, cut_to - cut_from);
                self.count_blocks(-((cut_to - cut_from) as i64));
            }
            if cut_to < to {
                keep.push(piece(cut_to, to, references));
            }
            for (k, v) in keep {
                self.extentref_edit(Edit::Insert(&k, &v))?;
            }
            covered += cut_to - cut_from;
        }
        if covered != count {
            return Err(corrupt("a file's blocks are missing from the extent references"));
        }
        Ok(())
    }

    /// Removes every extent of data stream `id` and releases its blocks.
    fn drop_stream(&mut self, id: u64) -> Result<()> {
        for (key, value) in self.fs_records(id, T_FILE_EXTENT)? {
            if value.len() != 24 || key.len() != 16 {
                return Err(corrupt("file extent"));
            }
            let (length, flags, block) = (u64_at(&value, 0) & 0x00FF_FFFF_FFFF_FFFF, u64_at(&value, 0) >> 56, u64_at(&value, 8));
            if flags & !0x2 != 0 || u64_at(&value, 16) != 0 || length % self.block_size as u64 != 0 {
                return Err(refuse("the file has extents of a kind this writer does not handle"));
            }
            if block != 0 {
                self.put_phys(block, length / self.block_size as u64)?;
            }
            self.fs_edit(Edit::Remove(&key))?;
        }
        Ok(())
    }

    /// Deletes the file or empty folder called `name` in directory `parent`.
    fn remove_inner(&mut self, parent: u64, name: &str) -> Result<()> {
        let parent_inode = self.writable_dir(parent)?;
        let (key, entry) = self.lookup(parent, name)?.ok_or_else(|| Error::NotFound(name.to_string()))?;
        let ino = u64_at(&entry, 0);
        let inode = self.inode(ino)?;
        let mode = u16_at(&inode, I_MODE) & S_IFMT;
        let is_dir = mode == S_IFDIR;
        let fields = xfields(&inode)?;
        if ino < FIRST_USER_ID || entry.len() != 18 || u64_at(&inode, I_FLAGS) & (INODE_PRIVATE | INODE_DIR_STATS | INODE_BEING_TRUNCATED) != 0 || fields.iter().any(|f| f.0 == XF_DIR_STATS_KEY) {
            return Err(refuse("this item is managed by macOS or has several names"));
        }
        if u32_at(&inode, I_BSD_FLAGS) & IMMUTABLE != 0 {
            return Err(refuse("the item is locked"));
        }
        let count = u32_at(&inode, I_COUNT);
        if is_dir && (count != 0 || !self.fs_records(ino, T_DIR_REC)?.is_empty()) {
            return Err(Error::Unsupported("the folder is not empty".into()));
        }
        if !is_dir && count != 1 {
            return Err(refuse("the file has several names"));
        }

        for (xattr_key, value) in self.fs_records(ino, T_XATTR)? {
            if value.len() < 4 {
                return Err(corrupt("extended attribute"));
            }
            // A large attribute keeps its value in a data stream of its own.
            if u16_at(&value, 0) & 0x1 != 0 {
                if value.len() != 4 + 48 {
                    return Err(corrupt("extended attribute stream"));
                }
                // Its stream may be shared with a copy of the file made on macOS.
                let id = u64_at(&value, 4);
                let id_key = jkey(id, T_DSTREAM_ID);
                match self.fs_get(&id_key)? {
                    Some(count) if count.len() == 4 && u32_at(&count, 0) == 1 => {
                        self.drop_stream(id)?;
                        self.fs_edit(Edit::Remove(&id_key))?;
                    }
                    Some(_) => return Err(refuse("the file shares an attribute with a clone")),
                    None => self.drop_stream(id)?,
                }
            }
            self.fs_edit(Edit::Remove(&xattr_key))?;
        }
        let stream = u64_at(&inode, I_PRIVATE);
        let stream_key = jkey(stream, T_DSTREAM_ID);
        match self.fs_get(&stream_key)? {
            Some(value) if value.len() == 4 && u32_at(&value, 0) == 1 => {
                self.drop_stream(stream)?;
                self.fs_edit(Edit::Remove(&stream_key))?;
            }
            Some(_) => return Err(refuse("the file shares its contents with a clone")),
            None if !self.fs_records(stream, T_FILE_EXTENT)?.is_empty() => return Err(corrupt("file contents without a stream record")),
            None => {}
        }
        self.fs_edit(Edit::Remove(&jkey(ino, T_INODE)))?;
        // Nothing else may be left under this inode number.
        let root = self.vol().fs_root;
        if !self.scan(Kind::Fs, root, &jkey(ino, 0), &|k| u64_at(k, 0) & 0x0FFF_FFFF_FFFF_FFFF == ino)?.is_empty() {
            return Err(refuse("the item has records of a kind this writer does not handle"));
        }
        self.fs_edit(Edit::Remove(&key))?;
        self.touch_parent(parent, parent_inode, -1)?;
        self.bump(match mode { S_IFDIR => V_NUM_DIRS, S_IFREG => V_NUM_FILES, S_IFLNK => V_NUM_SYMLINKS, _ => V_NUM_OTHER }, -1);
        Ok(())
    }

    /// Renames or moves an item. The destination name must be free.
    fn rename_inner(&mut self, parent: u64, name: &str, new_parent: u64, new_name: &str) -> Result<()> {
        let now = self.vol().now;
        self.writable_dir(parent)?;
        self.writable_dir(new_parent)?;
        let (key, mut entry) = self.lookup(parent, name)?.ok_or_else(|| Error::NotFound(name.to_string()))?;
        let ino = u64_at(&entry, 0);
        let mut inode = self.inode(ino)?;
        if ino < FIRST_USER_ID || entry.len() != 18 || u64_at(&inode, I_FLAGS) & (INODE_PRIVATE | INODE_DIR_STATS | INODE_BEING_TRUNCATED | 0x20_0000) != 0 || u32_at(&inode, I_BSD_FLAGS) & IMMUTABLE != 0 {
            return Err(refuse("this item is managed by macOS or has several names"));
        }
        let new_key = self.dir_key(new_parent, new_name)?;
        match self.lookup(new_parent, new_name)? {
            Some(existing) if u64_at(&existing.1, 0) != ino => return Err(Error::Unsupported(format!("\"{new_name}\" already exists"))),
            _ => {}
        }
        // A folder cannot move inside itself.
        let mut up = new_parent;
        for _ in 0..4096 {
            if up == ino {
                return Err(Error::Unsupported("a folder cannot be moved into itself".into()));
            }
            if up <= ROOT_DIR {
                break;
            }
            up = u64_at(&self.inode(up)?, I_PARENT);
        }

        self.fs_edit(Edit::Remove(&key))?;
        if parent != new_parent {
            put_u64(&mut entry, 8, now);
        }
        self.fs_edit(Edit::Insert(&new_key, &entry))?;

        let mut fields = xfields(&inode)?;
        match fields.iter_mut().find(|f| f.0 == XF_NAME) {
            Some(field) => field.2 = name_field(new_name),
            None => return Err(corrupt("inode without a name")),
        }
        put_u64(&mut inode, I_PARENT, new_parent);
        put_u64(&mut inode, I_CHANGE_TIME, now);
        self.put_inode(ino, &with_xfields(&inode, &fields))?;

        if parent == new_parent {
            let inode = self.inode(parent)?;
            self.touch_parent(parent, inode, 0)
        } else {
            let inode = self.inode(parent)?;
            self.touch_parent(parent, inode, -1)?;
            let inode = self.inode(new_parent)?;
            self.touch_parent(new_parent, inode, 1)
        }
    }

    /// The inode number of the item at `path` ("/" separated, from the root).
    pub fn resolve(&mut self, path: &str) -> Result<u64> {
        let mut ino = ROOT_DIR;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let (_, entry) = self.lookup(ino, part)?.ok_or_else(|| Error::NotFound(path.to_string()))?;
            ino = u64_at(&entry, 0);
        }
        Ok(ino)
    }
}

const I_TYPE_REG: u16 = S_IFREG;
const INODE_SPARSE: u64 = 0x200;
const UF_COMPRESSED: u32 = 0x20;
const XF_DATA_DEPENDENT: u8 = 0x01;

/// One extent of a data stream, in blocks: where it starts in the file, how
/// long it is and where it is on disk.
#[derive(Clone, Copy)]
struct Extent {
    logical: u64,
    blocks: u64,
    physical: u64,
}

impl Txn<'_> {
    fn extent_key(stream: u64, logical_block: u64, block_size: u64) -> Vec<u8> {
        let mut key = jkey(stream, T_FILE_EXTENT);
        key.extend_from_slice(&(logical_block * block_size).to_le_bytes());
        key
    }

    /// The extents of a stream whose contents this writer may change: gap-free
    /// from the start, without holes, flags or encryption.
    fn plain_extents(&mut self, stream: u64) -> Result<Vec<Extent>> {
        let block_size = self.block_size as u64;
        let mut extents = Vec::new();
        let mut next = 0;
        for (key, value) in self.fs_records(stream, T_FILE_EXTENT)? {
            if value.len() != 24 || key.len() != 16 {
                return Err(corrupt("file extent"));
            }
            let (bytes, flags, physical) = (u64_at(&value, 0) & 0x00FF_FFFF_FFFF_FFFF, u64_at(&value, 0) >> 56, u64_at(&value, 8));
            if flags != 0 || physical == 0 || u64_at(&value, 16) != 0 || bytes == 0 || bytes % block_size != 0 || u64_at(&key, 8) != next * block_size {
                return Err(refuse("the file has holes or extents of a kind this writer does not change"));
            }
            extents.push(Extent { logical: next, blocks: bytes / block_size, physical });
            next += bytes / block_size;
        }
        Ok(extents)
    }

    /// A regular file whose contents may change, with its inode and its stream's
    /// size, or an error saying why not.
    fn writable_file(&mut self, ino: u64) -> Result<(Vec<u8>, u64)> {
        let inode = self.inode(ino)?;
        if u16_at(&inode, I_MODE) & S_IFMT != I_TYPE_REG {
            return Err(Error::Unsupported("not a regular file".into()));
        }
        let flags = u64_at(&inode, I_FLAGS);
        if ino < FIRST_USER_ID || flags & (INODE_PRIVATE | INODE_DIR_STATS | INODE_SPARSE | INODE_BEING_TRUNCATED) != 0 || u32_at(&inode, I_BSD_FLAGS) & (IMMUTABLE | UF_COMPRESSED) != 0 {
            return Err(refuse("the file is compressed, sparse, locked or managed by macOS"));
        }
        let parent = self.inode(u64_at(&inode, I_PARENT))?;
        if u64_at(&parent, I_FLAGS) & INODE_DIR_STATS != 0 {
            return Err(refuse("the file's folder keeps size statistics"));
        }
        let mut key = jkey(ino, T_XATTR);
        key.extend_from_slice(&18u16.to_le_bytes());
        key.extend_from_slice(b"com.apple.decmpfs\0");
        if self.fs_get(&key)?.is_some() {
            return Err(refuse("the file is compressed"));
        }
        let stream = u64_at(&inode, I_PRIVATE);
        let fields = xfields(&inode)?;
        let size = match (fields.iter().find(|f| f.0 == XF_DSTREAM), self.fs_get(&jkey(stream, T_DSTREAM_ID))?) {
            (Some(field), Some(count)) if field.2.len() == 40 && count.len() == 4 && u32_at(&count, 0) == 1 => u64_at(&field.2, 0),
            (None, None) => 0,
            _ => return Err(refuse("the file shares its contents with a clone")),
        };
        Ok((inode, size))
    }

    /// Stores the inode of a file whose contents changed.
    fn finish_data_change(&mut self, ino: u64, mut inode: Vec<u8>, size: u64, written: u64) -> Result<()> {
        let now = self.vol().now;
        let block_size = self.block_size as u64;
        let stream = u64_at(&inode, I_PRIVATE);
        let allocated: u64 = self.plain_extents(stream)?.iter().map(|e| e.blocks * block_size).sum();
        let mut fields = xfields(&inode)?;
        // Fields that describe the old contents and that this writer does not
        // understand must go.
        fields.retain(|f| f.1 & XF_DATA_DEPENDENT == 0 || f.0 == XF_NAME || f.0 == XF_DSTREAM);
        match fields.iter_mut().find(|f| f.0 == XF_DSTREAM) {
            Some(field) => {
                put_u64(&mut field.2, 0, size);
                put_u64(&mut field.2, 8, allocated);
                let total = u64_at(&field.2, 24).wrapping_add(written);
                put_u64(&mut field.2, 24, total);
            }
            None => {
                let mut stream_field = vec![0u8; 40];
                put_u64(&mut stream_field, 0, size);
                put_u64(&mut stream_field, 8, allocated);
                put_u64(&mut stream_field, 24, written);
                let at = fields.iter().position(|f| f.0 > XF_DSTREAM).unwrap_or(fields.len());
                fields.insert(at, (XF_DSTREAM, 0x20, stream_field));
                self.fs_edit(Edit::Insert(&jkey(stream, T_DSTREAM_ID), &1u32.to_le_bytes()))?;
            }
        }
        put_u64(&mut inode, I_MOD_TIME, now);
        put_u64(&mut inode, I_CHANGE_TIME, now);
        let generation = u32_at(&inode, I_GENERATION).wrapping_add(1);
        put_u32(&mut inode, I_GENERATION, generation);
        self.put_inode(ino, &with_xfields(&inode, &fields))
    }

    /// Takes blocks `from..to` of a stream out of its extents and releases
    /// them. Extents that only partly overlap are cut.
    fn unmap(&mut self, stream: u64, extents: &[Extent], from: u64, to: u64) -> Result<()> {
        let block_size = self.block_size as u64;
        for e in extents {
            let (cut_from, cut_to) = (e.logical.max(from), (e.logical + e.blocks).min(to));
            if cut_from >= cut_to {
                continue;
            }
            let key = Self::extent_key(stream, e.logical, block_size);
            let piece = |blocks: u64, physical: u64| {
                let mut value = vec![0u8; 24];
                put_u64(&mut value, 0, blocks * block_size);
                put_u64(&mut value, 8, physical);
                value
            };
            if e.logical < cut_from {
                self.fs_edit(Edit::Replace { old: &key, key: &key, value: &piece(cut_from - e.logical, e.physical) })?;
            } else {
                self.fs_edit(Edit::Remove(&key))?;
            }
            if cut_to < e.logical + e.blocks {
                let rest = Self::extent_key(stream, cut_to, block_size);
                self.fs_edit(Edit::Insert(&rest, &piece(e.logical + e.blocks - cut_to, e.physical + (cut_to - e.logical))))?;
            }
            self.put_phys(e.physical + (cut_from - e.logical), cut_to - cut_from)?;
        }
        Ok(())
    }

    /// Writes `data` at byte `offset` of a file, growing it if needed. The
    /// blocks touched are written to new places, so the old contents stay whole
    /// until the transaction commits.
    fn write_inner(&mut self, ino: u64, offset: u64, data: &[u8], rewrite_tail: bool) -> Result<()> {
        let (inode, old_size) = self.writable_file(ino)?;
        let end = offset.checked_add(data.len() as u64).ok_or_else(|| refuse("file too large"))?;
        if data.is_empty() && offset <= old_size && !(rewrite_tail && offset == old_size && offset % self.block_size as u64 != 0) {
            return Ok(());
        }
        let block_size = self.block_size as u64;
        let stream = u64_at(&inode, I_PRIVATE);
        let extents = self.plain_extents(stream)?;
        let mapped: u64 = extents.iter().map(|e| e.blocks).sum();
        // From the first byte that changes (the old end of file, if the write
        // starts beyond it) to the last.
        let first = offset.min(old_size) / block_size;
        let last = end.div_ceil(block_size);

        let mut contents = vec![0u8; ((last - first) * block_size) as usize];
        for block in first..last.min(mapped) {
            // Old bytes count only up to the old end of file: whatever lies
            // after it in the last block is stale and must read as zero.
            let valid = old_size.saturating_sub(block * block_size).min(block_size) as usize;
            if valid == 0 {
                break;
            }
            let e = extents.iter().find(|e| block >= e.logical && block < e.logical + e.blocks).ok_or_else(|| corrupt("file extents"))?;
            let physical = e.physical + (block - e.logical);
            let old = match self.blocks.get(&physical) {
                Some(data) => data.clone(),
                None => self.c.read_block(physical)?,
            };
            let at = ((block - first) * block_size) as usize;
            contents[at..at + valid].copy_from_slice(&old[..valid]);
        }
        let at = (offset - first * block_size) as usize;
        contents[at..at + data.len()].copy_from_slice(data);

        self.unmap(stream, &extents, first, last)?;
        let mut done = first;
        while done < last {
            let (start, count) = self.alloc(last - done)?;
            for i in 0..count {
                let from = ((done + i - first) * block_size) as usize;
                self.blocks.insert(start + i, contents[from..from + block_size as usize].to_vec());
            }
            let mut extent = vec![0u8; 24];
            put_u64(&mut extent, 0, count * block_size);
            put_u64(&mut extent, 8, start);
            self.fs_edit(Edit::Insert(&Self::extent_key(stream, done, block_size), &extent))?;
            let mut reference = vec![0u8; 20];
            put_u64(&mut reference, 0, count | KIND_NEW << 60);
            put_u64(&mut reference, 8, stream);
            put_u32(&mut reference, 16, 1);
            self.extentref_edit(Edit::Insert(&jkey(start, T_EXTENT), &reference))?;
            self.count_blocks(count as i64);
            done += count;
        }
        self.finish_data_change(ino, inode, old_size.max(end), data.len() as u64)
    }

    /// Sets the size of a file. Growing fills with zeros.
    fn truncate_inner(&mut self, ino: u64, size: u64) -> Result<()> {
        let (inode, old_size) = self.writable_file(ino)?;
        if size == old_size {
            return Ok(());
        }
        if size > old_size {
            // Writing nothing at the new end zero-fills everything before it.
            return self.write_inner(ino, size, &[], false);
        }
        let block_size = self.block_size as u64;
        let stream = u64_at(&inode, I_PRIVATE);
        let extents = self.plain_extents(stream)?;
        self.unmap(stream, &extents, size.div_ceil(block_size), u64::MAX)?;
        self.finish_data_change(ino, inode, size, 0)?;
        // The rest of the last block must not keep the bytes that were cut off.
        self.write_inner(ino, size, &[], true)
    }
}

impl Txn<'_> {
    /// Marks the transaction as unusable when an operation stops half-way, so
    /// that it can never be committed.
    fn guard<T>(&mut self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    /// Creates a folder (`data` None) or a file with these contents.
    pub fn create(&mut self, parent: u64, name: &str, data: Option<&[u8]>) -> Result<u64> {
        let result = self.create_inner(parent, name, data);
        self.guard(result)
    }

    /// Deletes the file or empty folder called `name` in directory `parent`.
    pub fn remove(&mut self, parent: u64, name: &str) -> Result<()> {
        let result = self.remove_inner(parent, name);
        self.guard(result)
    }

    /// Renames or moves an item. The destination name must be free.
    pub fn rename(&mut self, parent: u64, name: &str, new_parent: u64, new_name: &str) -> Result<()> {
        let result = self.rename_inner(parent, name, new_parent, new_name);
        self.guard(result)
    }

    /// Writes `data` at byte `offset` of a file, growing it if needed.
    pub fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<()> {
        let result = self.write_inner(ino, offset, data, false);
        self.guard(result)
    }

    /// Sets the size of a file. Growing fills with zeros.
    pub fn truncate(&mut self, ino: u64, size: u64) -> Result<()> {
        let result = self.truncate_inner(ino, size);
        self.guard(result)
    }
}