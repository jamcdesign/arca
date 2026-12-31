//! Random changes to a disk image, checked against a model kept in memory.
//!
//! Apple's checker looks at structure, never at contents; this is what looks at
//! contents. Every file the run leaves behind is read back through Arca's
//! reader and compared byte for byte, and written to a local folder so the same
//! comparison can be made on a Mac.

use std::collections::BTreeMap;
use std::path::Path;

use arca_core::container::Container;
use arca_core::gpt;
use arca_core::source::{BlockSource, FileSource, SubSource};
use arca_core::volume::Volume;
use arca_core::{Error, Result};
use arca_write::{commit_on_image, plan_changes};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const DECOR: [&str; 8] = ["", " Diseño año", " ÁÉÍÓÚ ü", " 日本語", " 😀 flyer", ".PSD", " final (2).ai", " largo"];

enum Op {
    Mkdir(String),
    Put(String, Vec<u8>),
    Remove(String),
    Rename(String, String),
    Write(String, u64, Vec<u8>),
    Truncate(String, u64),
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn open(path: &Path) -> Result<Container> {
    let whole = FileSource::open_read_only(path)?;
    let size = whole.size();
    let (base, len) = match gpt::find_apfs_partitions(&whole)?.first() {
        Some(p) => (p.start, p.len),
        None => (0, size),
    };
    Container::open(Box::new(SubSource::new(Box::new(whole), base, len)?))
}

/// Every file of the volume under `dir`, as path -> inode number.
fn list(volume: &Volume, ino: u64, dir: &str, files: &mut BTreeMap<String, u64>, dirs: &mut Vec<String>) -> Result<()> {
    for entry in volume.read_dir(ino)? {
        let path = format!("{dir}/{}", entry.name);
        if entry.kind == 4 {
            dirs.push(path.clone());
            list(volume, entry.file_id, &path, files, dirs)?;
        } else {
            files.insert(path, entry.file_id);
        }
    }
    Ok(())
}

pub fn run(image: &Path, seed: u64, transactions: usize, mirror: &Path) -> Result<()> {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    // What macOS left on the image: fair game for deletion.
    let mut originals: Vec<String> = {
        let c = open(image)?;
        let volume = Volume::open(&c, c.volumes()?[0].fs_index)?;
        let (mut files, mut dirs) = (BTreeMap::new(), Vec::new());
        list(&volume, 2, "", &mut files, &mut dirs)?;
        files.into_keys().filter(|p| !p.starts_with("/.")).collect()
    };
    let original_count = originals.len();
    // The model: None is a folder.
    let mut model: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    model.insert("/stress".into(), None);
    commit_on_image(image, |c| plan_changes(c, 1, |t| t.create(2, "stress", None).map(|_| ())))?;

    let mut counter = 0u32;
    let (mut ops_done, mut deleted_originals) = (0usize, 0usize);
    for round in 0..transactions {
        let mut ops = Vec::new();
        for _ in 0..1 + rng.below(40) {
            let dirs: Vec<String> = model.iter().filter(|e| e.1.is_none()).map(|e| e.0.clone()).collect();
            let files: Vec<String> = model.iter().filter(|e| e.1.is_some()).map(|e| e.0.clone()).collect();
            let dir = dirs[rng.below(dirs.len())].clone();
            counter += 1;
            let mut name = format!("n{counter}{}", DECOR[rng.below(DECOR.len())]);
            if name.ends_with("largo") {
                name.push_str(&"x".repeat(40 + rng.below(190)));
            }
            let fresh = format!("{dir}/{name}");
            match rng.below(15) {
                0 | 1 => {
                    model.insert(fresh.clone(), None);
                    ops.push(Op::Mkdir(fresh));
                }
                2..=5 => {
                    let size = match rng.below(6) {
                        0 => 0,
                        1 => 1 + rng.below(300),
                        2 => 4096 * (1 + rng.below(3)),
                        3 => 4096 * (1 + rng.below(3)) + 1,
                        4 => 4095 + 4096 * rng.below(3),
                        _ => rng.below(400_000),
                    };
                    let data: Vec<u8> = (0..size).map(|_| rng.next() as u8).collect();
                    model.insert(fresh.clone(), Some(data.clone()));
                    ops.push(Op::Put(fresh, data));
                }
                6 | 7 if !files.is_empty() => {
                    let victim = files[rng.below(files.len())].clone();
                    model.remove(&victim);
                    // macOS finds names whatever their case; so must the writer.
                    let (dir, name) = split(&victim);
                    let asked = if rng.below(2) == 0 { format!("{dir}/{}", name.to_uppercase()) } else { victim };
                    ops.push(Op::Remove(asked));
                }
                8 if !originals.is_empty() && rng.below(3) == 0 => {
                    let victim = originals.swap_remove(rng.below(originals.len()));
                    deleted_originals += 1;
                    ops.push(Op::Remove(victim));
                }
                8 => {
                    // An empty folder, if there is one.
                    let empty = dirs.iter().find(|d| *d != "/stress" && !model.keys().any(|k| k.starts_with(&format!("{d}/"))));
                    if let Some(victim) = empty.cloned() {
                        model.remove(&victim);
                        ops.push(Op::Remove(victim));
                    }
                }
                10..=12 if !files.is_empty() => {
                    // Overwrite part of a file, append to it, or write past its end.
                    let path = files[rng.below(files.len())].clone();
                    let contents = model.get_mut(&path).unwrap().as_mut().unwrap();
                    let offset = match rng.below(4) {
                        0 => contents.len(),
                        1 => contents.len() + rng.below(10_000),
                        _ => rng.below(contents.len() + 1),
                    };
                    let length = match rng.below(4) {
                        0 => 1 + rng.below(20),
                        1 => 4096 * (1 + rng.below(4)),
                        _ => rng.below(60_000),
                    };
                    let data: Vec<u8> = (0..length).map(|_| rng.next() as u8).collect();
                    if contents.len() < offset + length {
                        contents.resize(offset + length, 0);
                    }
                    contents[offset..offset + length].copy_from_slice(&data);
                    ops.push(Op::Write(path, offset as u64, data));
                }
                13 | 14 if !files.is_empty() => {
                    let path = files[rng.below(files.len())].clone();
                    let contents = model.get_mut(&path).unwrap().as_mut().unwrap();
                    let size = match rng.below(5) {
                        0 => 0,
                        1 => contents.len() / 4096 * 4096,
                        2 => contents.len() + rng.below(9000),
                        _ => rng.below(contents.len() + 1),
                    };
                    contents.resize(size, 0);
                    ops.push(Op::Truncate(path, size as u64));
                }
                _ if !files.is_empty() => {
                    let from = files[rng.below(files.len())].clone();
                    let data = model.remove(&from).unwrap();
                    model.insert(fresh.clone(), data);
                    ops.push(Op::Rename(from, fresh));
                }
                _ => {}
            }
        }
        ops_done += ops.len();
        let now = 1_798_000_000_000_000_000 + round as u64 * 1_000_000_000;
        commit_on_image(image, |c| {
            plan_changes(c, now, |t| {
                for op in &ops {
                    match op {
                        Op::Mkdir(path) => {
                            let (dir, name) = split(path);
                            let parent = t.resolve(dir)?;
                            t.create(parent, name, None)?;
                        }
                        Op::Put(path, data) => {
                            let (dir, name) = split(path);
                            let parent = t.resolve(dir)?;
                            t.create(parent, name, Some(data))?;
                        }
                        Op::Remove(path) => {
                            let (dir, name) = split(path);
                            let parent = t.resolve(dir)?;
                            t.remove(parent, name)?;
                        }
                        Op::Write(path, offset, data) => {
                            let ino = t.resolve(path)?;
                            t.write(ino, *offset, data)?;
                        }
                        Op::Truncate(path, size) => {
                            let ino = t.resolve(path)?;
                            t.truncate(ino, *size)?;
                        }
                        Op::Rename(from, to) => {
                            let ((dir, name), (new_dir, new_name)) = (split(from), split(to));
                            let (parent, new_parent) = (t.resolve(dir)?, t.resolve(new_dir)?);
                            t.rename(parent, name, new_parent, new_name)?;
                        }
                    }
                }
                Ok(())
            })
        })?;
    }

    // Read everything back through the reader and compare with the model.
    let c = open(image)?;
    let volume = Volume::open(&c, c.volumes()?[0].fs_index)?;
    let (mut files, mut dirs) = (BTreeMap::new(), Vec::new());
    list(&volume, 2, "", &mut files, &mut dirs)?;
    let wrong = |what: String| Error::Corrupt(format!("stress: {what}"));
    let mut bytes = 0u64;
    for (path, expected) in &model {
        match expected {
            None if dirs.contains(path) => {}
            None => return Err(wrong(format!("folder {path} is missing"))),
            Some(data) => {
                let ino = *files.get(path).ok_or_else(|| wrong(format!("file {path} is missing")))?;
                let inode = volume.inode(ino)?;
                let mut read = vec![0u8; data.len() + 1];
                let n = volume.read_file(&inode, 0, &mut read)?;
                if inode.size != data.len() as u64 || read[..n] != data[..] {
                    return Err(wrong(format!("contents of {path} differ")));
                }
                bytes += data.len() as u64;
                let local = mirror.join(path.trim_start_matches('/'));
                std::fs::create_dir_all(local.parent().unwrap())?;
                std::fs::write(local, data)?;
            }
        }
    }
    let on_disk = files.keys().filter(|p| p.starts_with("/stress/")).count() + dirs.iter().filter(|p| p.starts_with("/stress")).count();
    if on_disk != model.len() {
        return Err(wrong(format!("{on_disk} items on disk under /stress, {} in the model", model.len())));
    }
    let left = files.keys().filter(|p| !p.starts_with("/stress/") && !p.starts_with("/.")).count();
    if left != original_count - deleted_originals {
        return Err(wrong(format!("{left} original files left, expected {}", original_count - deleted_originals)));
    }
    println!(
        "stress ok: {transactions} transactions, {ops_done} operations; {} items and {bytes} bytes match the model; {deleted_originals} of {original_count} original files deleted",
        model.len()
    );
    Ok(())
}
