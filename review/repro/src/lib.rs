//! Helpers for the review reproductions: build hostile APFS images in memory by
//! replacing the volume's object map and file-system tree in the dfVFS fixture.
//! Every block written here carries a correct Fletcher-64 checksum, as a hostile
//! or buggy writer would produce.

use std::sync::Arc;

use arca_core::checksum::fletcher64;
use arca_core::container::Container;
use arca_core::source::{BlockSource, MemSource};

pub const BS: usize = 4096;

pub const TYPE_INODE: u8 = 3;
pub const TYPE_XATTR: u8 = 4;
pub const TYPE_FILE_EXTENT: u8 = 8;
pub const TYPE_DIR_REC: u8 = 9;

pub const UF_COMPRESSED: u32 = 0x20;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;

pub fn fixture() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/arca-core/tests/fixtures/dfvfs-apfs.raw"
    );
    std::fs::read(path).unwrap()
}

pub fn put16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}
pub fn put32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
pub fn put64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
pub fn get32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}
pub fn get64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

pub fn seal(block: &mut [u8]) {
    let c = fletcher64(&block[8..]);
    block[..8].copy_from_slice(&c.to_le_bytes());
}

pub fn block(image: &[u8], paddr: u64) -> &[u8] {
    &image[paddr as usize * BS..(paddr as usize + 1) * BS]
}

pub fn put_block(image: &mut [u8], paddr: u64, data: &[u8]) {
    image[paddr as usize * BS..(paddr as usize + 1) * BS].copy_from_slice(data);
}

/// Block address of the newest container superblock in the checkpoint descriptor
/// area of the fixture.
pub fn newest_superblock_paddr(image: &[u8]) -> u64 {
    let desc_base = get64(image, 112);
    let desc_blocks = get32(image, 104) as u64;
    (desc_base..desc_base + desc_blocks)
        .filter(|&p| get32(block(image, p), 32) == 0x4253_584E)
        .max_by_key(|&p| get64(block(image, p), 16))
        .unwrap()
}

pub struct NodeSpec {
    pub oid: u64,
    pub xid: u64,
    pub physical: bool,
    pub root: bool,
    pub level: u16,
    pub fixed: bool,
    pub subtype: u32,
    pub entries: Vec<(Vec<u8>, Vec<u8>)>,
}

pub fn build_node(s: &NodeSpec) -> Vec<u8> {
    let mut b = vec![0u8; BS];
    put64(&mut b, 8, s.oid);
    put64(&mut b, 16, s.xid);
    let ty = if s.root { 2 } else { 3 } | if s.physical { 0x4000_0000 } else { 0 };
    put32(&mut b, 24, ty);
    put32(&mut b, 28, s.subtype);
    let mut flags = 0u16;
    if s.root {
        flags |= 1;
    }
    if s.level == 0 {
        flags |= 2;
    }
    if s.fixed {
        flags |= 4;
    }
    put16(&mut b, 0x20, flags);
    put16(&mut b, 0x22, s.level);
    put32(&mut b, 0x24, s.entries.len() as u32);
    let esz = if s.fixed { 4 } else { 8 };
    let toc_len = esz * s.entries.len();
    put16(&mut b, 0x28, 0);
    put16(&mut b, 0x2A, toc_len as u16);
    let key_area = 0x38 + toc_len;
    let val_end = BS - if s.root { 40 } else { 0 };
    let (mut koff, mut voff) = (0usize, 0usize);
    for (i, (k, v)) in s.entries.iter().enumerate() {
        voff += v.len();
        let at = 0x38 + esz * i;
        put16(&mut b, at, koff as u16);
        if s.fixed {
            put16(&mut b, at + 2, voff as u16);
        } else {
            put16(&mut b, at + 2, k.len() as u16);
            put16(&mut b, at + 4, voff as u16);
            put16(&mut b, at + 6, v.len() as u16);
        }
        assert!(key_area + koff + k.len() <= val_end - voff, "node is full");
        b[key_area + koff..key_area + koff + k.len()].copy_from_slice(k);
        b[val_end - voff..val_end - voff + v.len()].copy_from_slice(v);
        koff += k.len();
    }
    seal(&mut b);
    b
}

/// The fixture with its volume object map and file-system tree replaced.
pub struct Img {
    pub data: Vec<u8>,
    pub xid: u64,
    pub root_tree_oid: u64,
    omap_root_paddr: u64,
    free: Vec<u64>,
    omap: Vec<(u64, u64, u64)>,
}

impl Default for Img {
    fn default() -> Self {
        Self::new()
    }
}

impl Img {
    pub fn new() -> Img {
        let data = fixture();
        let c = Container::open(Box::new(MemSource(data.clone()))).unwrap();
        let v = c.volumes().unwrap().remove(0);
        let omap_root_paddr = get64(block(&data, v.omap_oid), 0x30);
        let blocks = c.superblock().block_count;
        let free: Vec<u64> = (blocks / 2..blocks)
            .rev()
            .filter(|&p| block(&data, p).iter().all(|&b| b == 0))
            .take(64)
            .collect();
        assert!(free.len() >= 16);
        Img {
            data,
            xid: c.xid(),
            root_tree_oid: v.root_tree_oid,
            omap_root_paddr,
            free,
            omap: Vec::new(),
        }
    }

    /// A block nothing else in the image uses.
    pub fn alloc(&mut self) -> u64 {
        self.free.pop().unwrap()
    }

    /// Writes one file-system tree node and maps `oid` to it. `header_xid` is the
    /// xid in the node's own header; the object map entry always uses the
    /// checkpoint xid.
    pub fn fs_node_xid(
        &mut self,
        oid: u64,
        root: bool,
        level: u16,
        header_xid: u64,
        entries: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> u64 {
        let paddr = self.alloc();
        let node = build_node(&NodeSpec {
            oid,
            xid: header_xid,
            physical: false,
            root,
            level,
            fixed: false,
            subtype: 0xE,
            entries,
        });
        put_block(&mut self.data, paddr, &node);
        self.omap.push((oid, self.xid, paddr));
        paddr
    }

    pub fn fs_node(&mut self, oid: u64, root: bool, level: u16, entries: Vec<(Vec<u8>, Vec<u8>)>) -> u64 {
        let xid = self.xid;
        self.fs_node_xid(oid, root, level, xid, entries)
    }

    /// Writes the object map and returns the finished image.
    pub fn finish(mut self) -> Vec<u8> {
        self.omap.sort();
        let entries = self
            .omap
            .iter()
            .map(|&(oid, xid, paddr)| {
                let mut k = vec![0u8; 16];
                put64(&mut k, 0, oid);
                put64(&mut k, 8, xid);
                let mut v = vec![0u8; 16];
                put32(&mut v, 4, BS as u32);
                put64(&mut v, 8, paddr);
                (k, v)
            })
            .collect();
        let node = build_node(&NodeSpec {
            oid: self.omap_root_paddr,
            xid: self.xid,
            physical: true,
            root: true,
            level: 0,
            fixed: true,
            subtype: 0xB,
            entries,
        });
        put_block(&mut self.data, self.omap_root_paddr, &node);
        self.data
    }
}

/// An image whose whole file-system tree is one leaf holding `records`.
pub fn single_leaf(mut records: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
    sort_records(&mut records);
    let mut img = Img::new();
    let root = img.root_tree_oid;
    img.fs_node(root, true, 0, records);
    img.finish()
}

/// Stable sort by (object id, record type), the primary fs-tree order.
pub fn sort_records(records: &mut [(Vec<u8>, Vec<u8>)]) {
    records.sort_by_key(|(k, _)| {
        let raw = get64(k, 0);
        (raw & 0x0FFF_FFFF_FFFF_FFFF, raw >> 60)
    });
}

pub fn key_hdr(id: u64, kind: u8) -> Vec<u8> {
    (id | (kind as u64) << 60).to_le_bytes().to_vec()
}

pub fn inode_rec(ino: u64, mode: u16, bsd_flags: u32, private_id: u64, size: Option<u64>) -> (Vec<u8>, Vec<u8>) {
    let mut v = vec![0u8; 92];
    put64(&mut v, 0x00, 2);
    put64(&mut v, 0x08, private_id);
    put32(&mut v, 0x38, 1);
    put32(&mut v, 0x44, bsd_flags);
    put16(&mut v, 0x50, mode);
    if let Some(size) = size {
        let mut x = vec![0u8; 4 + 4 + 40];
        put16(&mut x, 0, 1);
        put16(&mut x, 2, 40);
        x[4] = 8;
        x[5] = 0x20;
        put16(&mut x, 6, 40);
        put64(&mut x, 8, size);
        v.extend_from_slice(&x);
    }
    (key_hdr(ino, TYPE_INODE), v)
}

/// A hashed directory entry. The hash is not checked by a lister, so 0 is used.
pub fn drec(parent: u64, name: &str, file_id: u64, dt: u16) -> (Vec<u8>, Vec<u8>) {
    let mut k = key_hdr(parent, TYPE_DIR_REC);
    k.extend_from_slice(&(name.len() as u32 + 1).to_le_bytes());
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    let mut v = vec![0u8; 18];
    put64(&mut v, 0, file_id);
    put16(&mut v, 16, dt);
    (k, v)
}

fn xattr_key(ino: u64, name: &str) -> Vec<u8> {
    let mut k = key_hdr(ino, TYPE_XATTR);
    k.extend_from_slice(&(name.len() as u16 + 1).to_le_bytes());
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    k
}

pub fn xattr_embedded(ino: u64, name: &str, data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut v = vec![0u8; 4];
    put16(&mut v, 0, 0x2);
    put16(&mut v, 2, data.len() as u16);
    v.extend_from_slice(data);
    (xattr_key(ino, name), v)
}

pub fn xattr_stream(ino: u64, name: &str, id: u64, size: u64) -> (Vec<u8>, Vec<u8>) {
    let mut v = vec![0u8; 4 + 48];
    put16(&mut v, 0, 0x1);
    put16(&mut v, 2, 48);
    put64(&mut v, 4, id);
    put64(&mut v, 12, size);
    (xattr_key(ino, name), v)
}

pub fn extent(id: u64, logical: u64, len: u64, paddr: u64) -> (Vec<u8>, Vec<u8>) {
    let mut k = key_hdr(id, TYPE_FILE_EXTENT);
    k.extend_from_slice(&logical.to_le_bytes());
    let mut v = vec![0u8; 24];
    put64(&mut v, 0, len);
    put64(&mut v, 8, paddr);
    (k, v)
}

pub fn decmpfs_header(kind: u32, size: u64) -> Vec<u8> {
    let mut h = vec![0u8; 16];
    put32(&mut h, 0, 0x636D_7066);
    put32(&mut h, 4, kind);
    put64(&mut h, 8, size);
    h
}

pub fn child(oid: u64) -> Vec<u8> {
    oid.to_le_bytes().to_vec()
}

/// A shared base image with one block replaced, so fuzz loops do not copy 4 MB
/// per iteration.
pub struct Overlay {
    pub base: Arc<Vec<u8>>,
    pub paddr: u64,
    pub block: Vec<u8>,
}

impl BlockSource for Overlay {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let end = offset.checked_add(buf.len() as u64).filter(|&e| e <= self.base.len() as u64);
        let Some(end) = end else {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "past end"));
        };
        buf.copy_from_slice(&self.base[offset as usize..end as usize]);
        let (b0, b1) = (self.paddr * BS as u64, (self.paddr + 1) * BS as u64);
        let (lo, hi) = (offset.max(b0), end.min(b1));
        if lo < hi {
            buf[(lo - offset) as usize..(hi - offset) as usize]
                .copy_from_slice(&self.block[(lo - b0) as usize..(hi - b0) as usize]);
        }
        Ok(())
    }
    fn size(&self) -> u64 {
        self.base.len() as u64
    }
}

/// xorshift64, deterministic.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}
