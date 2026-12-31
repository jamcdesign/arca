//! Writes the hostile images used to reproduce the arca-inspect findings.
//! usage: cargo run --example make_images -- <output directory>

use arca_review::*;

fn main() {
    let dir = std::env::args().nth(1).expect("output directory");
    std::fs::create_dir_all(&dir).unwrap();

    // C1: a directory that contains itself.
    let image = single_leaf(vec![
        inode_rec(2, S_IFDIR | 0o755, 0, 2, None),
        drec(2, "loop", 2, 4),
    ]);
    std::fs::write(format!("{dir}/cycle.raw"), image).unwrap();

    // C2: two files whose sizes add up to more than u64::MAX.
    let image = single_leaf(vec![
        inode_rec(2, S_IFDIR | 0o755, 0, 2, None),
        drec(2, "a", 16, 8),
        drec(2, "b", 17, 8),
        inode_rec(16, S_IFREG | 0o644, 0, 16, Some(1 << 63)),
        inode_rec(17, S_IFREG | 0o644, 0, 17, Some(1 << 63)),
    ]);
    std::fs::write(format!("{dir}/bigsizes.raw"), image).unwrap();

    // C3 / F1: the newest checkpoint claims 2^62 blocks.
    let mut image = fixture();
    let at = newest_superblock_paddr(&image) as usize * BS;
    put64(&mut image[at..at + BS], 40, 1 << 62);
    seal(&mut image[at..at + BS]);
    std::fs::write(format!("{dir}/blockcount.raw"), image).unwrap();
}
