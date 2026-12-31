//! One test per finding in ../findings.md. Each test asserts the behaviour the
//! reader SHOULD have (an error, never a panic, hang or silent wrong answer), so a
//! failing test here is a reproduced bug and a passing one is a fixed bug.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc;
use std::time::Duration;

use arca_core::container::Container;
use arca_core::gpt;
use arca_core::source::MemSource;
use arca_core::volume::{Volume, ROOT_INO};
use arca_review::*;

/// Runs `f` on another thread. None = it did not finish in `secs` seconds.
fn with_timeout<T: Send + 'static>(
    secs: u64,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<std::thread::Result<T>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(catch_unwind(AssertUnwindSafe(f)));
    });
    rx.recv_timeout(Duration::from_secs(secs)).ok()
}

fn open(image: Vec<u8>) -> Container {
    Container::open(Box::new(MemSource(image))).unwrap()
}

/// Sanity: the builder produces images the reader accepts, so the failures below
/// are not artefacts of a malformed test image.
#[test]
fn builder_sanity() {
    let mut img = Img::new();
    let data_block = img.alloc();
    img.data[data_block as usize * BS..][..5].copy_from_slice(b"hello");
    let root = img.root_tree_oid;
    let mut records = vec![
        inode_rec(2, S_IFDIR | 0o755, 0, 2, None),
        drec(2, "file", 16, 8),
        inode_rec(16, S_IFREG | 0o644, 0, 16, Some(5)),
        extent(16, 0, 4096, data_block),
    ];
    sort_records(&mut records);
    img.fs_node(root, true, 0, records);
    let c = open(img.finish());
    let v = Volume::open(&c, 0).unwrap();
    let entries = v.read_dir(ROOT_INO).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "file");
    let inode = v.inode(16).unwrap();
    assert_eq!(inode.size, 5);
    let mut buf = [0u8; 16];
    assert_eq!(v.read_file(&inode, 0, &mut buf).unwrap(), 5);
    assert_eq!(&buf[..5], b"hello");
}

// ---------------------------------------------------------------------------
// F1. container.rs: nx_block_count of the chosen checkpoint superblock is never
// validated; `block_count * block_size` then overflows (panic) in read_data.
// ---------------------------------------------------------------------------
#[test]
fn f1_checkpoint_block_count_overflow_in_read_data() {
    let mut image = fixture();
    let sb = newest_superblock_paddr(&image);
    let at = sb as usize * BS;
    put64(&mut image[at..at + BS], 40, 1 << 62);
    seal(&mut image[at..at + BS]);

    let result = catch_unwind(|| -> Result<usize, arca_core::Error> {
        let c = Container::open(Box::new(MemSource(image)))?;
        let v = Volume::open(&c, 0)?;
        let file = v.read_dir(ROOT_INO)?.into_iter().find(|e| e.name == "passwords.txt").unwrap();
        let inode = v.inode(file.file_id)?;
        let mut buf = [0u8; 64];
        v.read_file(&inode, 0, &mut buf)
    });
    assert!(result.is_ok(), "panicked instead of returning an error");
}

#[test]
fn f1_checkpoint_block_count_overflow_in_read_block() {
    let mut image = fixture();
    let sb = newest_superblock_paddr(&image);
    let at = sb as usize * BS;
    put64(&mut image[at..at + BS], 40, u64::MAX);
    seal(&mut image[at..at + BS]);

    let result = catch_unwind(|| {
        let c = Container::open(Box::new(MemSource(image)))?;
        c.read_block(1 << 60).map(|_| ())
    });
    assert!(result.is_ok(), "panicked instead of returning an error");
}

// ---------------------------------------------------------------------------
// F2. gpt.rs: `last - first + 1` overflows for first = 0, last = u64::MAX.
// ---------------------------------------------------------------------------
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

#[test]
fn f2_gpt_partition_length_overflow() {
    const SECTOR: usize = 512;
    let mut d = vec![0u8; SECTOR * 64];
    let mut entries = vec![0u8; 128];
    entries[..16].copy_from_slice(&[
        0xEF, 0x57, 0x34, 0x7C, 0x00, 0x00, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC,
    ]);
    entries[32..40].copy_from_slice(&0u64.to_le_bytes());
    entries[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
    d[SECTOR * 2..SECTOR * 2 + 128].copy_from_slice(&entries);
    let mut h = vec![0u8; SECTOR];
    h[..8].copy_from_slice(b"EFI PART");
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[72..80].copy_from_slice(&2u64.to_le_bytes());
    h[80..84].copy_from_slice(&1u32.to_le_bytes());
    h[84..88].copy_from_slice(&128u32.to_le_bytes());
    h[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
    let crc = crc32(&h[..92]);
    h[16..20].copy_from_slice(&crc.to_le_bytes());
    d[SECTOR..SECTOR * 2].copy_from_slice(&h);

    let result = catch_unwind(|| gpt::find_apfs_partitions(&MemSource(d)).map(|_| ()));
    assert!(result.is_ok(), "panicked instead of returning an error");
    assert!(result.unwrap().is_err());
}

// ---------------------------------------------------------------------------
// F3 / F4. volume.rs read_stream trusts extent_after() to return an extent that
// starts after `pos`. With an index key that disagrees with its child leaf,
// seek_ge() advances into the next leaf without looking at its key.
//   start <  pos  -> `hole_end - pos` underflows: panic.
//   start == pos  -> run == 0, `done` never grows: infinite loop.
// ---------------------------------------------------------------------------
fn two_leaf_image(second_leaf_extent_start: u64) -> Vec<u8> {
    let mut img = Img::new();
    let data_block = img.alloc();
    let root = img.root_tree_oid;
    let leaf_a = vec![
        inode_rec(2, S_IFDIR | 0o755, 0, 2, None),
        drec(2, "file", 16, 8),
        inode_rec(16, S_IFREG | 0o644, 0, 16, Some(0x20000)),
        extent(16, 0, 4096, data_block),
    ];
    let leaf_b = vec![extent(16, second_leaf_extent_start, 4096, data_block)];
    // The index says leaf B starts with the extent at 0x100000. It does not.
    let index = vec![
        (leaf_a[0].0.clone(), child(0x500)),
        (extent(16, 0x100000, 0, 0).0, child(0x501)),
    ];
    img.fs_node(0x500, false, 0, leaf_a);
    img.fs_node(0x501, false, 0, leaf_b);
    img.fs_node(root, true, 1, index);
    img.finish()
}

fn read_at_4096(image: Vec<u8>) -> Result<usize, arca_core::Error> {
    let c = Container::open(Box::new(MemSource(image)))?;
    let v = Volume::open(&c, 0)?;
    let inode = v.inode(16)?;
    let mut buf = vec![0u8; 8192];
    v.read_file(&inode, 4096, &mut buf)
}

#[test]
fn f3_read_stream_underflow_on_inconsistent_index() {
    let image = two_leaf_image(0);
    let result = with_timeout(10, move || read_at_4096(image)).expect("hung");
    assert!(result.is_ok(), "panicked instead of returning an error");
}

#[test]
fn f4_read_stream_never_terminates_on_inconsistent_index() {
    let image = two_leaf_image(4096);
    let result = with_timeout(10, move || read_at_4096(image));
    assert!(result.is_some(), "read_file did not return within 10 s (infinite loop)");
}

// ---------------------------------------------------------------------------
// F5. btree.rs: nothing stops several index entries from naming the same child
// (the tree is a DAG, not a tree) and nothing checks that keys ascend. Three
// blocks then list as 100 * 100 * 50 = 500 000 directory entries; one more level
// multiplies by 100 again (16 levels are allowed).
// ---------------------------------------------------------------------------
#[test]
fn f5_btree_dag_amplification() {
    let mut img = Img::new();
    let root = img.root_tree_oid;
    let leaf: Vec<_> = (0..50).map(|i| drec(2, &format!("n{i:02}"), 16, 8)).collect();
    let first = leaf[0].0.clone();
    img.fs_node(0x600, false, 0, leaf);
    img.fs_node(0x601, false, 1, (0..100).map(|_| (first.clone(), child(0x600))).collect());
    img.fs_node(root, true, 2, (0..100).map(|_| (first.clone(), child(0x601))).collect());
    let image = img.finish();

    let result = with_timeout(120, move || {
        let c = Container::open(Box::new(MemSource(image)))?;
        let v = Volume::open(&c, 0)?;
        v.read_dir(ROOT_INO).map(|e| e.len())
    })
    .expect("hung")
    .expect("panicked");
    match result {
        Err(_) => {}
        Ok(n) => assert!(n <= 50, "3 blocks listed as {n} directory entries"),
    }
}

// ---------------------------------------------------------------------------
// F6. volume.rs read_xattr: `vec![0u8; size]` with `size` straight from disk.
// Reached from Volume::inode() for any inode with UF_COMPRESSED whose
// com.apple.decmpfs attribute is stored as a stream. The process aborts
// ("memory allocation of N bytes failed"), which no catch_unwind can stop, so
// this test is #[ignore]d: run it alone with `--ignored f6`.
// ---------------------------------------------------------------------------
fn huge_decmpfs_image(size: u64) -> Vec<u8> {
    let mut img = Img::new();
    // The stream's first block holds a valid header; the rest is a hole.
    let data_block = img.alloc();
    let header = decmpfs_header(1, 5);
    img.data[data_block as usize * BS..][..16].copy_from_slice(&header);
    img.data[data_block as usize * BS + 16..][..5].copy_from_slice(b"hello");
    let root = img.root_tree_oid;
    let mut records = vec![
        inode_rec(2, S_IFDIR | 0o755, 0, 2, None),
        drec(2, "file", 16, 8),
        inode_rec(16, S_IFREG | 0o644, UF_COMPRESSED, 16, None),
        xattr_stream(16, "com.apple.decmpfs", 17, size),
        extent(17, 0, 4096, data_block),
    ];
    sort_records(&mut records);
    img.fs_node(root, true, 0, records);
    img.finish()
}

#[test]
#[ignore = "aborts the test process while the bug exists"]
fn f6_xattr_stream_size_drives_allocation() {
    let c = open(huge_decmpfs_image(1 << 46));
    let v = Volume::open(&c, 0).unwrap();
    assert!(v.inode(16).is_err());
}

/// Same bug without killing the process: 512 MiB is allocated and zero-filled
/// for a 16-byte header. Measures the time; the assertion is on the result.
#[test]
fn f6_xattr_stream_512mib_is_allocated_for_a_16_byte_header() {
    let c = open(huge_decmpfs_image(512 << 20));
    let v = Volume::open(&c, 0).unwrap();
    let started = std::time::Instant::now();
    let result = v.inode(16);
    eprintln!("inode() on a 512 MiB decmpfs stream took {:?}: {:?}", started.elapsed(), result.as_ref().map(|i| i.size));
    // Every read_file() call repeats the allocation.
    if let Ok(inode) = &result {
        let mut buf = [0u8; 8];
        let started = std::time::Instant::now();
        let n = v.read_file(inode, 0, &mut buf);
        eprintln!("read_file() of 5 bytes took {:?}: {n:?}", started.elapsed());
    }
    assert!(
        result.is_err(),
        "a decmpfs attribute larger than 3802 bytes must be refused, not read in full"
    );
}

// ---------------------------------------------------------------------------
// F7. Objects found through an object map are accepted with any xid in their
// header. Spec 4.3: the object "must have o_oid == oid and o_xid == K.xid".
// ---------------------------------------------------------------------------
#[test]
fn f7_object_xid_is_not_checked_against_the_object_map() {
    let mut img = Img::new();
    let (root, xid) = (img.root_tree_oid, img.xid);
    // The node claims to come from a transaction 100 checkpoints in the future.
    img.fs_node_xid(root, true, 0, xid + 100, vec![inode_rec(2, S_IFDIR | 0o755, 0, 2, None)]);
    let c = open(img.finish());
    assert!(Volume::open(&c, 0).is_err(), "node with xid {} accepted at checkpoint {xid}", xid + 100);
}

// ---------------------------------------------------------------------------
// F8. btree.rs search_le: when a child has no key <= target (its index key in
// the parent is lower than its real first key) the search answers "nothing in
// the whole tree" instead of an error or the previous leaf. An existing inode
// is then reported as missing.
// ---------------------------------------------------------------------------
#[test]
fn f8_stale_index_key_hides_existing_records() {
    let mut img = Img::new();
    let root = img.root_tree_oid;
    let leaf_a = vec![inode_rec(2, S_IFDIR | 0o755, 0, 2, None), drec(2, "file", 16, 8)];
    let leaf_b = vec![inode_rec(16, S_IFREG | 0o644, 0, 16, Some(0))];
    let index = vec![
        (leaf_a[0].0.clone(), child(0x500)),
        // Lower than leaf B's first key (inode 16), as after deleting inode 5.
        (key_hdr(5, TYPE_INODE), child(0x501)),
    ];
    img.fs_node(0x500, false, 0, leaf_a);
    img.fs_node(0x501, false, 0, leaf_b);
    img.fs_node(root, true, 1, index);
    let c = open(img.finish());
    let v = Volume::open(&c, 0).unwrap();
    match v.inode(16) {
        Ok(inode) => assert_eq!(inode.ino, 16),
        Err(arca_core::Error::Corrupt(_)) => {}
        Err(e) => panic!("inode 16 is in the tree but the answer was: {e}"),
    }
}

// ---------------------------------------------------------------------------
// F9. decmpfs: for a dataless package (type 0x80000002) only the low 40 bits of
// the size field are the size (docs/apfs-compression-unicode.md A.1).
// ---------------------------------------------------------------------------
#[test]
fn f9_dataless_package_size_is_40_bits() {
    let header = decmpfs_header(0x8000_0002, (7u64 << 40) | 1000);
    let image = single_leaf(vec![
        inode_rec(2, S_IFDIR | 0o755, 0, 2, None),
        inode_rec(16, S_IFREG | 0o644, UF_COMPRESSED, 16, None),
        xattr_embedded(16, "com.apple.decmpfs", &header),
    ]);
    let c = open(image);
    let v = Volume::open(&c, 0).unwrap();
    let inode = v.inode(16).unwrap();
    assert!(inode.is_offline);
    assert_eq!(inode.size, 1000, "size includes the child count in bits 40..64");
}

// ---------------------------------------------------------------------------
// Things that were checked and hold. These pass.
// ---------------------------------------------------------------------------

/// A child that points back at the root, or at its own level, is refused.
#[test]
fn ok_btree_cycles_are_refused() {
    let mut img = Img::new();
    let root = img.root_tree_oid;
    let key = inode_rec(2, 0, 0, 2, None).0;
    img.fs_node(0x700, false, 1, vec![(key.clone(), child(0x700))]);
    img.fs_node(root, true, 2, vec![(key.clone(), child(0x700))]);
    let image = img.finish();
    assert!(with_timeout(10, move || {
        let c = open(image);
        let v = Volume::open(&c, 0).unwrap();
        v.inode(2).is_err() && v.read_dir(2).is_err()
    })
    .expect("hung")
    .expect("panicked"));
}

/// LZVN and stored chunks in a resource fork read back, and damaged tables are
/// errors.
#[test]
fn ok_chunked_decmpfs_roundtrip_and_bounds() {
    let content: Vec<u8> = (0..300u32).map(|i| (i % 7) as u8 + b'a').collect();
    // One stored chunk inside an LZVN (type 8) fork: marker 0x06 + raw bytes.
    let mut fork = Vec::new();
    fork.extend_from_slice(&8u32.to_le_bytes());
    fork.extend_from_slice(&(8 + 1 + content.len() as u32).to_le_bytes());
    fork.push(0x06);
    fork.extend_from_slice(&content);
    let build = |fork: &[u8], size: u64| {
        single_leaf(vec![
            inode_rec(2, S_IFDIR | 0o755, 0, 2, None),
            inode_rec(16, S_IFREG | 0o644, UF_COMPRESSED, 16, None),
            xattr_embedded(16, "com.apple.ResourceFork", fork),
            xattr_embedded(16, "com.apple.decmpfs", &decmpfs_header(8, size)),
        ])
    };
    let c = open(build(&fork, content.len() as u64));
    let v = Volume::open(&c, 0).unwrap();
    let inode = v.inode(16).unwrap();
    assert_eq!(inode.size, 300);
    let mut buf = vec![0u8; 400];
    assert_eq!(v.read_file(&inode, 0, &mut buf).unwrap(), 300);
    assert_eq!(&buf[..300], &content[..]);
    assert_eq!(v.read_file(&inode, 299, &mut buf).unwrap(), 1);
    assert_eq!(v.read_file(&inode, 300, &mut buf).unwrap(), 0);

    // Header claims more data than the fork holds, in several ways.
    for size in [301u64, 65536, 65537, 1 << 40, u64::MAX] {
        let c = open(build(&fork, size));
        let v = Volume::open(&c, 0).unwrap();
        let inode = v.inode(16).unwrap();
        for offset in [0, 1, size / 2, size - 1] {
            let r = catch_unwind(AssertUnwindSafe(|| v.read_file(&inode, offset, &mut buf)));
            assert!(matches!(r, Ok(Err(_))), "size {size} offset {offset}: {r:?}");
        }
    }
}
