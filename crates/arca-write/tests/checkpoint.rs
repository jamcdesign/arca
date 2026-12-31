//! The empty transaction, on the container written by macOS that arca-core's
//! tests use.

use arca_core::container::Container;
use arca_core::source::MemSource;
use arca_core::spaceman::Spaceman;
use arca_core::volume::Volume;
use arca_write::{plan_empty_checkpoint, Commit, Device};

fn fixture() -> Vec<u8> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../arca-core/tests/fixtures/dfvfs-apfs.raw");
    std::fs::read(path).unwrap()
}

fn open(image: &[u8]) -> Container {
    Container::open(Box::new(MemSource(image.to_vec()))).unwrap()
}

/// Everything a reader can check without knowing what the files are.
fn assert_healthy(image: &[u8], xid: u64) {
    let c = open(image);
    assert_eq!(c.xid(), xid);
    let space = Spaceman::load(&c).unwrap();
    let check = space.check(&c).unwrap();
    assert_eq!(check.free_counted, space.free_count);
    Volume::open(&c, 0).unwrap();
}

struct Memory(Vec<u8>);

impl Device for Memory {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        self.0[offset as usize..offset as usize + data.len()].copy_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn commit_on(image: &[u8]) -> Commit {
    plan_empty_checkpoint(&open(image)).unwrap()
}

#[test]
fn one_transaction_later_and_nothing_else_changed() {
    let before = fixture();
    let c = open(&before);
    let (xid, sb) = (c.xid(), c.superblock().clone());
    let commit = commit_on(&before);
    assert_eq!(commit.xid, xid + 1);

    let mut device = Memory(before.clone());
    commit.apply(&mut device).unwrap();
    let after = device.0;
    assert_healthy(&after, xid + 1);

    // Only blocks of the two checkpoint areas may differ.
    let size = sb.block_size as usize;
    let in_areas = |block: u64| {
        (sb.xp_desc_base..sb.xp_desc_base + sb.xp_desc_blocks as u64).contains(&block)
            || (sb.xp_data_base..sb.xp_data_base + sb.xp_data_blocks as u64).contains(&block)
    };
    for (block, (old, new)) in before.chunks(size).zip(after.chunks(size)).enumerate() {
        assert!(old == new || in_areas(block as u64), "block {block} changed");
    }

    let mut device = Memory(after);
    commit.finish_unmount(&mut device).unwrap();
    assert_healthy(&device.0, xid + 1);
    assert_eq!(&device.0[..size], &commit.superblock.data[..]);
}

#[test]
fn many_transactions_go_around_the_checkpoint_areas() {
    let mut image = fixture();
    let c = open(&image);
    let start = c.xid();
    let rounds = (c.superblock().xp_desc_blocks.max(c.superblock().xp_data_blocks) * 3) as u64;
    drop(c);
    for n in 1..=rounds {
        let commit = commit_on(&image);
        let mut device = Memory(image);
        commit.apply(&mut device).unwrap();
        image = device.0;
        assert_healthy(&image, start + n);
    }
}

#[test]
fn a_power_cut_at_any_point_leaves_a_valid_checkpoint() {
    let before = fixture();
    let xid = open(&before).xid();
    let commit = commit_on(&before);
    let size = commit.block_size as u64;
    let write = |image: &mut Vec<u8>, block: u64, data: &[u8]| {
        let at = (block * size) as usize;
        image[at..at + data.len()].copy_from_slice(data);
    };

    // Any subset of the first phase may have reached the disk, in any order;
    // prefixes and suffixes cover each single write being present or missing.
    for cut in 0..=commit.phase_a.len() {
        let mut prefix = before.clone();
        let mut suffix = before.clone();
        for w in &commit.phase_a[..cut] {
            write(&mut prefix, w.block, &w.data);
        }
        for w in &commit.phase_a[cut..] {
            write(&mut suffix, w.block, &w.data);
        }
        assert_healthy(&prefix, xid);
        assert_healthy(&suffix, xid);
    }

    // The superblock itself torn at every sector boundary. Its checksum decides:
    // either the old checkpoint or the new one, whole. (The new one can win with
    // a partial write when the rest of the slot already held the same bytes, as
    // it does when an older superblock was there.)
    let mut complete = before.clone();
    for w in &commit.phase_a {
        write(&mut complete, w.block, &w.data);
    }
    for sectors in 0..=8 {
        let mut torn = complete.clone();
        write(&mut torn, commit.superblock.block, &commit.superblock.data[..sectors * 512]);
        let seen = open(&torn).xid();
        assert!(seen == xid || seen == xid + 1);
        assert_healthy(&torn, seen);
        // Garbage in the torn part instead of the old bytes: never the new one
        // unless every byte of it arrived.
        let mut garbage = complete.clone();
        let mut block = commit.superblock.data.clone();
        for byte in &mut block[sectors * 512..] {
            *byte = 0xA5;
        }
        write(&mut garbage, commit.superblock.block, &block);
        assert_healthy(&garbage, if sectors == 8 { xid + 1 } else { xid });
    }

    // The negative control: a superblock without its first phase must not be
    // possible, because the flush comes first; if it happened, a reader has to
    // notice rather than trust it.
    let mut wrong_order = before.clone();
    write(&mut wrong_order, commit.superblock.block, &commit.superblock.data);
    let reader = Container::open(Box::new(MemSource(wrong_order))).unwrap();
    assert_eq!(reader.xid(), xid, "a reader fell for a checkpoint whose objects were never written");
}

// ---- releasing queued blocks ------------------------------------------------

fn apply(image: Vec<u8>, commit: &Commit) -> Vec<u8> {
    let mut device = Memory(image);
    commit.apply(&mut device).unwrap();
    device.0
}

#[test]
fn queued_blocks_return_to_the_free_space() {
    let before = fixture();
    let (xid, free, queued_main, queued_ip) = {
        let c = open(&before);
        let s = Spaceman::load(&c).unwrap();
        (c.xid(), s.free_count, s.queued_main, s.queued_ip)
    };
    println!("fixture: free {free}, queued main {queued_main}, queued ip {queued_ip}");

    let first = apply(before.clone(), &arca_write::plan_release(&open(&before)).unwrap());
    assert_healthy(&first, xid + 1);
    let s = Spaceman::load(&open(&first)).unwrap();
    assert_eq!(s.free_count, free + queued_main);
    assert_eq!(s.queued_main, 0);
    println!("after one: free {}, queued ip {}", s.free_count, s.queued_ip);

    // The blocks the first release freed in the internal pool go next, and then
    // there is nothing left to do.
    let second = apply(first.clone(), &arca_write::plan_release(&open(&first)).unwrap());
    assert_healthy(&second, xid + 2);
    let s = Spaceman::load(&open(&second)).unwrap();
    assert_eq!((s.free_count, s.queued_main, s.queued_ip), (free + queued_main, 0, 0));

    let mut image = second;
    for n in 3..=40 {
        image = apply(image.clone(), &arca_write::plan_release(&open(&image)).unwrap());
        assert_healthy(&image, xid + n);
    }
    let s = Spaceman::load(&open(&image)).unwrap();
    assert_eq!((s.free_count, s.queued_main, s.queued_ip), (free + queued_main, 0, 0));
}

#[test]
fn a_power_cut_while_releasing_leaves_the_old_checkpoint() {
    let before = fixture();
    let xid = open(&before).xid();
    let commit = arca_write::plan_release(&open(&before)).unwrap();
    let size = commit.block_size as usize;
    for cut in 0..=commit.phase_a.len() {
        let mut prefix = before.clone();
        let mut suffix = before.clone();
        for w in &commit.phase_a[..cut] {
            prefix[w.block as usize * size..][..w.data.len()].copy_from_slice(&w.data);
        }
        for w in &commit.phase_a[cut..] {
            suffix[w.block as usize * size..][..w.data.len()].copy_from_slice(&w.data);
        }
        assert_healthy(&prefix, xid);
        assert_healthy(&suffix, xid);
    }
}
// ---- changing files -----------------------------------------------------------

fn file_changes(image: &[u8]) -> Commit {
    arca_write::plan_changes(&open(image), 1_798_000_000_000_000_000, |t| {
        let folder = t.create(2, "Diseños 2027", None)?;
        t.create(folder, "flyer.psd", Some(&vec![7u8; 10_000]))?;
        t.create(2, "vacío.txt", Some(&[]))?;
        t.rename(folder, "flyer.psd", 2, "Flyer final.psd")?;
        t.remove(2, "DISEÑOS 2027")
    })
    .unwrap()
}

#[test]
fn files_are_created_renamed_and_removed() {
    let before = fixture();
    let xid = open(&before).xid();
    let after = apply(before.clone(), &file_changes(&before));
    assert_healthy(&after, xid + 1);
    let c = open(&after);
    let volume = Volume::open(&c, 0).unwrap();
    let entries = volume.read_dir(2).unwrap();
    let file = entries.iter().find(|e| e.name == "Flyer final.psd").expect("renamed file");
    assert!(entries.iter().any(|e| e.name == "vacío.txt"));
    assert!(!entries.iter().any(|e| e.name == "Diseños 2027"));
    let inode = volume.inode(file.file_id).unwrap();
    let mut data = vec![0u8; 20_000];
    let n = volume.read_file(&inode, 0, &mut data).unwrap();
    assert_eq!(&data[..n], &vec![7u8; 10_000][..]);

    // And again on top of it: what one transaction frees, the next can reuse.
    let mut image = after;
    for n in 2..=30 {
        let commit = arca_write::plan_changes(&open(&image), 1_798_000_000_000_000_000 + n, |t| {
            t.remove(2, "flyer FINAL.psd")?;
            t.create(2, "Flyer final.psd", Some(&vec![n as u8; 9_000 + n as usize * 700])).map(|_| ())
        })
        .unwrap();
        image = apply(image, &commit);
        assert_healthy(&image, xid + n);
    }
}

#[test]
fn a_power_cut_while_changing_files_leaves_the_old_files() {
    let before = fixture();
    let xid = open(&before).xid();
    let names = |image: &[u8]| {
        let c = open(image);
        let mut names: Vec<String> = Volume::open(&c, 0).unwrap().read_dir(2).unwrap().into_iter().map(|e| e.name).collect();
        names.sort();
        names
    };
    let original = names(&before);
    let commit = file_changes(&before);
    let size = commit.block_size as usize;
    for cut in 0..=commit.phase_a.len() {
        let mut prefix = before.clone();
        let mut suffix = before.clone();
        for w in &commit.phase_a[..cut] {
            prefix[w.block as usize * size..][..w.data.len()].copy_from_slice(&w.data);
        }
        for w in &commit.phase_a[cut..] {
            suffix[w.block as usize * size..][..w.data.len()].copy_from_slice(&w.data);
        }
        assert_healthy(&prefix, xid);
        assert_healthy(&suffix, xid);
        assert_eq!(names(&prefix), original);
        assert_eq!(names(&suffix), original);
    }
}