//! Mutation fuzzing with CORRECT checksums: a metadata block is altered and then
//! re-sealed, as a hostile disk (or a buggy writer) would present it. The reader
//! may return any error or any answer; it must not panic or hang.
//!
//! The existing `corrupted_metadata_is_detected` test in arca-core never gets past
//! the checksum, so it cannot reach the parsers.

use std::collections::{BTreeMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use arca_core::checksum;
use arca_core::container::Container;
use arca_core::volume::{Volume, Xattr, ROOT_INO};
use arca_review::*;

static PANICS: Mutex<BTreeMap<String, (u64, u64)>> = Mutex::new(BTreeMap::new());
static CURRENT: AtomicU64 = AtomicU64::new(0);

fn install_hook() {
    std::panic::set_hook(Box::new(|info| {
        let loc = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_default();
        let mut panics = PANICS.lock().unwrap_or_else(|e| e.into_inner());
        let entry = panics.entry(format!("{loc}: {msg}")).or_insert((CURRENT.load(Ordering::SeqCst), 0));
        entry.1 += 1;
    }));
}

/// Touches everything the reader offers, with its own guards against directory
/// cycles and absurd sizes so that only the library's behaviour is measured.
struct Recorder {
    base: Arc<Vec<u8>>,
    touched: Arc<Mutex<HashSet<u64>>>,
}

impl arca_core::source::BlockSource for Recorder {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let end = offset as usize + buf.len();
        if end > self.base.len() {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "past end"));
        }
        buf.copy_from_slice(&self.base[offset as usize..end]);
        self.touched.lock().unwrap().insert(offset / BS as u64);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.base.len() as u64
    }
}

fn exercise(source: Overlay) {
    exercise_source(Box::new(source))
}

fn per_dir_limit() -> usize {
    std::env::var("FUZZ_PER_DIR").ok().and_then(|s| s.parse().ok()).unwrap_or(500)
}

fn exercise_source(source: Box<dyn arca_core::source::BlockSource>) {
    let Ok(c) = Container::open(source) else { return };
    let _ = c.volumes();
    let Ok(v) = Volume::open(&c, 0) else { return };
    let mut seen = HashSet::new();
    let mut stack = vec![(ROOT_INO, 0)];
    let mut buf = vec![0u8; 8192];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 6 || !seen.insert(dir) {
            continue;
        }
        let Ok(entries) = v.read_dir(dir) else { continue };
        for e in entries.iter().take(per_dir_limit()) {
            let Ok(inode) = v.inode(e.file_id) else { continue };
            if let Ok(attrs) = v.xattrs(inode.ino) {
                for (_, a) in attrs {
                    if !matches!(a, Xattr::Stream { size, .. } if size > 1 << 20) {
                        let _ = v.read_xattr(&a);
                    }
                }
            }
            let _ = v.read_link(inode.ino);
            if inode.is_dir() {
                stack.push((inode.ino, depth + 1));
            } else {
                for offset in [0, inode.size / 2, inode.size.saturating_sub(1), 4096, 5000] {
                    let _ = v.read_file(&inode, offset, &mut buf);
                }
            }
        }
    }
}

fn mutate(rng: &mut Rng, block: &mut [u8], lo: usize, hi: usize) {
    for _ in 0..1 + rng.below(3) {
        // Half of the changes go to the node header and table of contents.
        let at = if lo == 8 && rng.below(2) == 0 {
            0x08 + rng.below(0x100) as usize
        } else {
            lo + rng.below((hi - lo) as u64) as usize
        };
        let interesting: [u64; 12] = [
            0, 1, 2, 0x7F, 0xFF, 0xFFFF, 0x7FFF_FFFF, 0xFFFF_FFFF, 1 << 62, u64::MAX, 4096, rng.next(),
        ];
        let value = interesting[rng.below(12) as usize];
        let width = [1usize, 1, 2, 4, 8][rng.below(5) as usize].min(block.len() - at);
        block[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
    }
}

/// Runs `iterations` cases on worker threads; a case that does not finish in
/// 20 s is recorded as a hang and the run continues after it.
fn run(name: &str, iterations: u64, case: impl Fn(u64) + Send + Sync + 'static) {
    install_hook();
    let case = Arc::new(case);
    let mut hangs = Vec::new();
    let mut next = 0u64;
    while next < iterations && hangs.len() < 4 {
        let (tx, rx) = mpsc::channel();
        let case = Arc::clone(&case);
        let start = next;
        std::thread::spawn(move || {
            for i in start..iterations {
                CURRENT.store(i, Ordering::SeqCst);
                let _ = catch_unwind(AssertUnwindSafe(|| case(i)));
                if tx.send(i).is_err() {
                    return;
                }
            }
        });
        loop {
            match rx.recv_timeout(Duration::from_secs(20)) {
                Ok(i) => {
                    next = i + 1;
                    if next >= iterations {
                        break;
                    }
                }
                Err(_) => {
                    hangs.push(next);
                    next += 1;
                    break;
                }
            }
        }
    }
    let panics = std::mem::take(&mut *PANICS.lock().unwrap_or_else(|e| e.into_inner()));
    eprintln!("== {name}: {next} cases, {} distinct panics, {} hangs", panics.len(), hangs.len());
    for (what, (first, count)) in &panics {
        eprintln!("   PANIC x{count} (first at case {first}): {what}");
    }
    for case in &hangs {
        eprintln!("   HANG at case {case}");
    }
    assert!(panics.is_empty() && hangs.is_empty(), "{name}: see the list above");
}

#[test]
fn fuzz_fixture_metadata_with_valid_checksums() {
    let base = Arc::new(fixture());
    // Only the blocks the reader actually visits on the intact image, so that
    // every case reaches a parser.
    let touched = Arc::new(Mutex::new(HashSet::new()));
    exercise_source(Box::new(Recorder { base: Arc::clone(&base), touched: Arc::clone(&touched) }));
    let mut blocks: Vec<u64> = touched
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|&p| checksum::verify(block(&base, p)))
        .collect();
    blocks.sort();
    eprintln!("metadata blocks the reader visits: {blocks:?}");
    let iterations = std::env::var("FUZZ_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(400_000);
    run("fixture", iterations, move |i| {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ (i + 1).wrapping_mul(0xD6E8_FEB8_6659_FD93));
        let paddr = blocks[rng.below(blocks.len() as u64) as usize];
        let mut b = block(&base, paddr).to_vec();
        mutate(&mut rng, &mut b, 8, BS);
        seal(&mut b);
        exercise(Overlay { base: Arc::clone(&base), paddr, block: b });
    });
}

/// 65636 bytes: "abcd" repeated for one LZVN chunk, then 100 stored bytes.
fn compressed_image() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut lzvn = vec![0xE4, b'a', b'b', b'c', b'd', 0x38, 0x04];
    for _ in 0..241 {
        lzvn.extend_from_slice(&[0xF0, 0xFF]);
    }
    lzvn.extend_from_slice(&[0xF0, 195, 0x06, 0, 0, 0, 0, 0, 0, 0]);
    let tail: Vec<u8> = (0..100u8).collect();
    let mut fork = Vec::new();
    let c0 = 12u32;
    let c1 = c0 + lzvn.len() as u32;
    let c2 = c1 + 1 + tail.len() as u32;
    for off in [c0, c1, c2] {
        fork.extend_from_slice(&off.to_le_bytes());
    }
    fork.extend_from_slice(&lzvn);
    fork.push(0x06);
    fork.extend_from_slice(&tail);
    let header = decmpfs_header(8, 65636);
    let image = single_leaf(vec![
        inode_rec(2, S_IFDIR | 0o755, 0, 2, None),
        drec(2, "file", 16, 8),
        inode_rec(16, S_IFREG | 0o644, UF_COMPRESSED, 16, None),
        xattr_embedded(16, "com.apple.ResourceFork", &fork),
        xattr_embedded(16, "com.apple.decmpfs", &header),
    ]);
    let mut expected: Vec<u8> = b"abcd".iter().copied().cycle().take(65536).collect();
    expected.extend_from_slice(&tail);
    (image, fork, header, expected)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[test]
fn compressed_file_reads_back_at_every_boundary() {
    let (image, _, _, expected) = compressed_image();
    let c = Container::open(Box::new(arca_core::source::MemSource(image))).unwrap();
    let v = Volume::open(&c, 0).unwrap();
    let inode = v.inode(16).unwrap();
    assert_eq!(inode.size, 65636);
    assert_eq!(inode.compression, Some(8));
    let mut whole = vec![0u8; 70000];
    assert_eq!(v.read_file(&inode, 0, &mut whole).unwrap(), 65636);
    assert_eq!(&whole[..65636], &expected[..]);
    for (offset, len) in [(0usize, 1usize), (65535, 2), (65536, 100), (65530, 50), (65635, 10), (1, 65635)] {
        let mut buf = vec![0u8; len];
        let n = v.read_file(&inode, offset as u64, &mut buf).unwrap();
        let end = (offset + len).min(65636);
        assert_eq!(n, end - offset);
        assert_eq!(&buf[..n], &expected[offset..end], "offset {offset} len {len}");
    }
    let mut buf = [0u8; 4];
    assert_eq!(v.read_file(&inode, 65636, &mut buf).unwrap(), 0);
}

#[test]
fn fuzz_compressed_file() {
    let (image, fork, header, _) = compressed_image();
    let base = Arc::new(image);
    // The single fs-tree leaf is the block that contains the fork bytes.
    let paddr = (0..(base.len() / BS) as u64)
        .find(|&p| find(block(&base, p), &fork).is_some() && checksum::verify(block(&base, p)))
        .unwrap();
    let fork_at = find(block(&base, paddr), &fork).unwrap();
    let header_at = find(block(&base, paddr), &header).unwrap();
    let (fork_len, header_len) = (fork.len(), header.len());
    let iterations = std::env::var("FUZZ_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(40_000);
    run("decmpfs", iterations, move |i| {
        let mut rng = Rng(0xA076_1D64_78BD_642F ^ (i + 1).wrapping_mul(0xE703_7ED1_A0B4_28DB));
        let mut b = block(&base, paddr).to_vec();
        match rng.below(4) {
            0 => mutate(&mut rng, &mut b, header_at, header_at + header_len),
            1 => mutate(&mut rng, &mut b, fork_at, fork_at + 12),
            2 => mutate(&mut rng, &mut b, fork_at, fork_at + fork_len),
            _ => {
                mutate(&mut rng, &mut b, header_at, header_at + header_len);
                mutate(&mut rng, &mut b, fork_at, fork_at + fork_len);
            }
        }
        seal(&mut b);
        let source = Overlay { base: Arc::clone(&base), paddr, block: b };
        let Ok(c) = Container::open(Box::new(source)) else { return };
        let Ok(v) = Volume::open(&c, 0) else { return };
        let Ok(inode) = v.inode(16) else { return };
        let mut buf = vec![0u8; 70000];
        let size = inode.size;
        for offset in [0, 1, 65535, 65536, size / 2, size.saturating_sub(1), rng.below(size.max(1))] {
            if let Ok(n) = v.read_file(&inode, offset, &mut buf) {
                assert!(n <= buf.len() && n as u64 <= size.saturating_sub(offset), "read_file returned {n}");
            }
        }
    });
}

#[test]
fn fuzz_lzvn_decoder() {
    install_hook();
    PANICS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let mut valid = vec![0xE4, b'a', b'b', b'c', b'd', 0x38, 0x04];
    for _ in 0..20 {
        valid.extend_from_slice(&[0xF0, 0xFF]);
    }
    valid.extend_from_slice(&[0x06, 0, 0, 0, 0, 0, 0, 0]);
    for i in 0..2_000_000u64 {
        CURRENT.store(i, Ordering::SeqCst);
        let mut input = if i % 2 == 0 {
            (0..rng.below(64)).map(|_| rng.next() as u8).collect::<Vec<u8>>()
        } else {
            valid.clone()
        };
        if i % 2 == 1 {
            for _ in 0..1 + rng.below(4) {
                let at = rng.below(input.len() as u64) as usize;
                input[at] = rng.next() as u8;
            }
        }
        let mut out = vec![0u8; rng.below(6000) as usize];
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(n) = lzvn::decode_into(&input, &mut out) {
                assert!(n <= out.len());
            }
        }));
    }
    let panics = std::mem::take(&mut *PANICS.lock().unwrap());
    for (what, (first, count)) in &panics {
        eprintln!("   PANIC x{count} (first at case {first}): {what}");
    }
    assert!(panics.is_empty());
}

/// The same fuzz on a real macOS image whose file-system tree has several levels
/// (the fixture's tree is a single leaf). Set ARCA_IMAGE to a raw image with a
/// GPT, e.g. imagenes/arca-prueba-1.dmg; without it the test does nothing.
#[test]
fn fuzz_real_image_metadata_with_valid_checksums() {
    let Ok(path) = std::env::var("ARCA_IMAGE") else {
        eprintln!("ARCA_IMAGE not set: skipped");
        return;
    };
    let disk = std::fs::read(path).unwrap();
    let parts = arca_core::gpt::find_apfs_partitions(&arca_core::source::MemSource(disk.clone())).unwrap();
    let p = parts[0];
    let base = Arc::new(disk[p.start as usize..(p.start + p.len) as usize].to_vec());
    drop(disk);
    let touched = Arc::new(Mutex::new(HashSet::new()));
    exercise_source(Box::new(Recorder { base: Arc::clone(&base), touched: Arc::clone(&touched) }));
    let mut blocks: Vec<u64> = touched
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|&p| checksum::verify(block(&base, p)))
        .collect();
    blocks.sort();
    eprintln!("{} metadata blocks visited", blocks.len());
    let iterations = std::env::var("FUZZ_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(20_000);
    run("real image", iterations, move |i| {
        let mut rng = Rng(0x2545_F491_4F6C_DD1D ^ (i + 1).wrapping_mul(0x9FB2_1C65_1E98_DF25));
        let paddr = blocks[rng.below(blocks.len() as u64) as usize];
        let mut b = block(&base, paddr).to_vec();
        mutate(&mut rng, &mut b, 8, BS);
        seal(&mut b);
        exercise(Overlay { base: Arc::clone(&base), paddr, block: b });
    });
}