//! Shows what Arca sees in an APFS disk image, and checks it against what macOS
//! saw. Always opens the image read-only.

#![forbid(unsafe_code)]

mod sha256;

use std::collections::BTreeMap;
use std::process::ExitCode;

use arca_core::container::Container;
use arca_core::gpt;
use arca_core::source::{AlignedSource, BlockSource, FileSource, SubSource};
use arca_core::volume::{Inode, Volume, ROOT_INO};

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "usage:
  arca-inspect info   <image>
  arca-inspect ls     <image> [path]            [--volume NAME]
  arca-inspect verify <image> <sha256-list>     [--volume NAME]
  arca-inspect check  <image> <stat-list>       [--volume NAME]
  arca-inspect scan   <image>                   [--volume NAME]

scan walks every folder and reads every file's metadata (not its contents) and
reports what it found and anything Arca could not read.

Without --volume, the first readable volume is used.

On the Mac, inside the mounted volume:
  <sha256-list>:  find . -type f -exec shasum -a 256 {} +
  <stat-list>:    find . -exec stat -f '%N|%HT|%z|%l|%Y|%m|%Lp|%u|%g' {} +";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut volume_name = None;
    if let Some(at) = args.iter().position(|a| a == "--volume") {
        if at + 1 < args.len() {
            volume_name = Some(args.remove(at + 1));
        }
        args.remove(at);
    }
    let name = volume_name.as_deref();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["info", image] => info(image),
        ["ls", image] => ls(image, name, ""),
        ["ls", image, path] => ls(image, name, path),
        ["verify", image, list] => verify(image, name, list),
        ["check", image, list] => check(image, name, list),
        ["scan", image] => scan(image, name),
        ["readall", image] => read_all(image, name),
        ["space", image] => space(image),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Opens every APFS container in the image: one per APFS partition, or the whole
/// image when it has no partition table.
fn containers(path: &str) -> AnyResult<Vec<Container>> {
    let partitions = gpt::find_apfs_partitions(open(path)?.as_ref())?;
    let mut sources: Vec<Box<dyn BlockSource>> = Vec::new();
    if partitions.is_empty() {
        sources.push(open(path)?);
    }
    for p in partitions {
        sources.push(Box::new(SubSource::new(open(path)?, p.start, p.len)?));
    }
    sources.into_iter().map(|s| Ok(Container::open(s)?)).collect()
}

/// Opens an image file, or a raw disk when the path looks like `\\.\PhysicalDrive2`.
/// Either way without write access.
fn open(path: &str) -> AnyResult<Box<dyn BlockSource>> {
    if path.starts_with(r"\\.\") {
        let disk = FileSource::open_device_read_only(path)?;
        return Ok(Box::new(AlignedSource::new(Box::new(disk), 4096)));
    }
    Ok(Box::new(FileSource::open_read_only(path)?))
}

/// The container and slot of the volume called `name`, or of the first readable
/// volume when no name is given.
fn pick_volume(path: &str, name: Option<&str>) -> AnyResult<(Container, u32)> {
    for container in containers(path)? {
        let slot = container
            .volumes()?
            .iter()
            .find(|v| match name {
                Some(name) => v.name == name,
                None => v.check_readable().is_ok(),
            })
            .map(|v| v.fs_index);
        if let Some(slot) = slot {
            return Ok((container, slot));
        }
    }
    Err(match name {
        Some(name) => format!("no volume called \"{name}\" in this image").into(),
        None => "no readable APFS volume in this image".into(),
    })
}

fn info(path: &str) -> AnyResult<bool> {
    for (n, container) in containers(path)?.iter().enumerate() {
        let sb = container.superblock();
        println!("container {n}");
        println!("  checkpoint xid:  {}", sb.header.xid);
        println!("  block size:      {}", sb.block_size);
        println!("  size:            {} bytes", sb.block_count.saturating_mul(sb.block_size as u64));
        println!("  incompatible:    {:#x}", sb.incompatible_features);
        for v in container.volumes()? {
            println!("  volume {} \"{}\"", v.fs_index, v.name);
            println!("    role:            {:#x}", v.role);
            println!("    case-sensitive:  {}", !v.is_case_insensitive());
            println!("    files / dirs:    {} / {}", v.num_files, v.num_directories);
            println!("    snapshots:       {}", v.num_snapshots);
            println!("    incompatible:    {:#x}", v.incompatible_features);
            match v.check_readable() {
                Ok(()) => println!("    readable:        yes"),
                Err(e) => println!("    readable:        NO ({e})"),
            }
        }
    }
    Ok(true)
}

/// Loads the space manager of every container and checks its allocation bitmaps
/// against its own counts.
fn space(path: &str) -> AnyResult<bool> {
    for (n, container) in containers(path)?.iter().enumerate() {
        let started = std::time::Instant::now();
        let sm = arca_core::spaceman::Spaceman::load(container)?;
        let bs = container.block_size() as u64;
        println!("container {n}");
        println!("  blocks:          {} ({} bytes)", sm.block_count, sm.block_count.saturating_mul(bs));
        println!("  free blocks:     {} ({} bytes)", sm.free_count, sm.free_count.saturating_mul(bs));
        println!("  waiting to free: {} main, {} internal pool", sm.queued_main, sm.queued_ip);
        let check = sm.check(container)?;
        println!("  chunks:          {} ({} entirely free)", check.chunks, check.chunks_without_bitmap);
        println!("  bitmaps agree:   yes, {} free blocks counted", check.free_counted);
        println!("  time: {:.1} s", started.elapsed().as_secs_f64());
    }
    Ok(true)
}

/// Follows `path` (components separated by `/`) from the volume root.
fn resolve(volume: &Volume, path: &str) -> AnyResult<Inode> {
    let mut inode = volume.inode(ROOT_INO)?;
    for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
        let entry = volume
            .read_dir(inode.ino)?
            .into_iter()
            .find(|e| e.name == part)
            .ok_or_else(|| format!("no such entry: {part}"))?;
        inode = volume.inode(entry.file_id)?;
    }
    Ok(inode)
}

fn ls(image: &str, name: Option<&str>, path: &str) -> AnyResult<bool> {
    let (container, slot) = pick_volume(image, name)?;
    let volume = Volume::open(&container, slot)?;
    let dir = resolve(&volume, path)?;
    let mut entries = volume.read_dir(dir.ino)?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    for entry in entries {
        let inode = volume.inode(entry.file_id)?;
        let kind = if inode.is_dir() {
            'd'
        } else if inode.is_symlink() {
            'l'
        } else {
            '-'
        };
        let suffix = if inode.is_symlink() {
            format!(" -> {}", volume.read_link(inode.ino)?)
        } else {
            String::new()
        };
        println!("{kind} {:>12} {}{suffix}", inode.size, entry.name);
    }
    Ok(true)
}

fn hash_file(volume: &Volume, inode: &Inode) -> AnyResult<String> {
    let mut hasher = sha256::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut offset = 0;
    loop {
        let n = volume.read_file(inode, offset, &mut buf)?;
        if n == 0 {
            return Ok(hasher.finish_hex());
        }
        hasher.update(&buf[..n]);
        offset += n as u64;
    }
}

/// Everything under `dir`, as "./relative/path" -> inode.
fn walk(volume: &Volume, dir: u64, prefix: &str, out: &mut BTreeMap<String, Inode>) -> AnyResult<()> {
    for entry in volume.read_dir(dir)? {
        let path = format!("{prefix}/{}", entry.name);
        let inode = volume.inode(entry.file_id)?;
        if descends(&inode, dir) {
            walk(volume, inode.ino, &path, out)?;
        }
        out.insert(path, inode);
    }
    Ok(())
}

/// Whether a walk should go into folder `inode`, found inside `dir`. A folder has
/// exactly one parent, so following only true children can never loop, even on a
/// damaged disk where a folder appears inside itself.
fn descends(inode: &Inode, dir: u64) -> bool {
    inode.is_dir() && inode.parent_id == dir && inode.ino != ROOT_INO
}

/// Files macOS creates on its own, which the Mac-side lists leave out.
fn is_system_noise(path: &str) -> bool {
    path == "./.fseventsd" || path.starts_with("./.fseventsd/") || path.ends_with("/.DS_Store")
}

fn verify(image: &str, name: Option<&str>, list: &str) -> AnyResult<bool> {
    let mut expected = BTreeMap::new();
    for line in std::fs::read_to_string(list)?.lines() {
        if let Some((hash, path)) = line.split_once("  ") {
            expected.insert(path.to_string(), hash.to_string());
        }
    }

    let (container, slot) = pick_volume(image, name)?;
    let volume = Volume::open(&container, slot)?;
    let mut found = BTreeMap::new();
    walk(&volume, ROOT_INO, ".", &mut found)?;
    found.retain(|_, inode| inode.is_file());

    let (mut ok, mut bad) = (0u32, 0u32);
    for (path, want) in &expected {
        let problem = match found.get(path) {
            None => Some("missing in Arca".to_string()),
            Some(inode) => match hash_file(&volume, inode) {
                Ok(got) if &got == want => None,
                Ok(got) => Some(format!("content differs (got {got})")),
                Err(e) => Some(format!("cannot read: {e}")),
            },
        };
        match problem {
            None => ok += 1,
            Some(problem) => {
                bad += 1;
                println!("FAIL {path}: {problem}");
            }
        }
    }
    for path in found.keys() {
        if !expected.contains_key(path) && !is_system_noise(path) {
            bad += 1;
            println!("FAIL {path}: in Arca but not in the Mac list");
        }
    }
    println!("volume \"{}\": {ok} files identical, {bad} problems", volume.superblock().name);
    Ok(bad == 0)
}

/// Walks the whole volume reading metadata only, and reports totals, the kinds of
/// compression in use and every entry Arca could not read.
fn scan(image: &str, name: Option<&str>) -> AnyResult<bool> {
    let (container, slot) = pick_volume(image, name)?;
    let volume = Volume::open(&container, slot)?;
    let started = std::time::Instant::now();

    let (mut files, mut dirs, mut links, mut other) = (0u64, 0u64, 0u64, 0u64);
    let (mut bytes, mut errors, mut largest_dir) = (0u64, 0u64, (0usize, String::new()));
    let mut compressed: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
    let mut xattr_names: BTreeMap<String, u64> = BTreeMap::new();
    let report = |path: &str, e: &dyn std::fmt::Display, errors: &mut u64| {
        *errors += 1;
        if *errors <= 40 {
            println!("ERROR {path}: {e}");
        }
    };

    let mut pending = vec![(ROOT_INO, String::from("."))];
    while let Some((dir, prefix)) = pending.pop() {
        let entries = match volume.read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                report(&prefix, &e, &mut errors);
                continue;
            }
        };
        if entries.len() > largest_dir.0 {
            largest_dir = (entries.len(), prefix.clone());
        }
        for entry in entries {
            let path = format!("{prefix}/{}", entry.name);
            let inode = match volume.inode(entry.file_id) {
                Ok(inode) => inode,
                Err(e) => {
                    report(&path, &e, &mut errors);
                    continue;
                }
            };
            let attrs = match volume.xattrs(inode.ino) {
                Ok(attrs) => attrs,
                Err(e) => {
                    report(&path, &e, &mut errors);
                    continue;
                }
            };
            for (attr_name, _) in &attrs {
                *xattr_names.entry(attr_name.clone()).or_default() += 1;
            }
            if inode.is_dir() {
                dirs += 1;
                if descends(&inode, dir) {
                    pending.push((inode.ino, path));
                }
            } else if inode.is_symlink() {
                links += 1;
                if let Err(e) = volume.read_link(inode.ino) {
                    report(&path, &e, &mut errors);
                }
            } else if inode.is_file() {
                files += 1;
                let decmpfs = attrs.iter().find(|(n, _)| n == arca_core::volume::DECMPFS_XATTR);
                match decmpfs {
                    None => bytes = bytes.saturating_add(inode.size),
                    Some((_, attr)) => match volume.read_xattr(attr) {
                        Ok(data) if data.len() >= 16 => {
                            let kind = u32::from_le_bytes(data[4..8].try_into().unwrap());
                            let size = u64::from_le_bytes(data[8..16].try_into().unwrap());
                            let slot = compressed.entry(kind).or_default();
                            slot.0 += 1;
                            slot.1 = slot.1.saturating_add(size);
                            bytes = bytes.saturating_add(size);
                        }
                        Ok(_) => report(&path, &"compression header too short", &mut errors),
                        Err(e) => report(&path, &e, &mut errors),
                    },
                }
            } else {
                other += 1;
            }
        }
    }

    let sb = volume.superblock();
    println!("volume \"{}\"", sb.name);
    println!("  files:        {files} (volume header says {})", sb.num_files);
    println!("  folders:      {dirs} (volume header says {})", sb.num_directories);
    println!("  symlinks:     {links} (volume header says {})", sb.num_symlinks);
    println!("  other:        {other}");
    println!("  total bytes:  {bytes}");
    println!("  largest dir:  {} entries in {}", largest_dir.0, largest_dir.1);
    println!("  compressed files by type (count, bytes when expanded):");
    for (kind, (count, size)) in &compressed {
        println!("    type {kind}: {count} files, {size} bytes");
    }
    println!("  extended attributes in use:");
    for (attr_name, count) in &xattr_names {
        println!("    {count:>8}  {attr_name}");
    }
    println!("  unreadable entries: {errors}");
    println!("  time: {:.1} s", started.elapsed().as_secs_f64());
    Ok(errors == 0)
}

/// Reads the full contents of every file on the volume, checking that each one
/// yields exactly as many bytes as its size says, and reports the speed.
fn read_all(image: &str, name: Option<&str>) -> AnyResult<bool> {
    let (container, slot) = pick_volume(image, name)?;
    let volume = Volume::open(&container, slot)?;
    let started = std::time::Instant::now();
    let (mut files, mut bytes, mut offline, mut errors) = (0u64, 0u64, 0u64, 0u64);
    let mut unsupported: BTreeMap<String, u64> = BTreeMap::new();
    let mut buf = vec![0u8; 4 << 20];
    let mut next_report = 20u64 << 30;

    let mut pending = vec![(ROOT_INO, String::from("."))];
    while let Some((dir, prefix)) = pending.pop() {
        let entries = match volume.read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                errors += 1;
                println!("ERROR {prefix}: {e}");
                continue;
            }
        };
        for entry in entries {
            let path = format!("{prefix}/{}", entry.name);
            let inode = match volume.inode(entry.file_id) {
                Ok(inode) => inode,
                Err(e) => {
                    errors += 1;
                    println!("ERROR {path}: {e}");
                    continue;
                }
            };
            if inode.is_dir() {
                if descends(&inode, dir) {
                    pending.push((inode.ino, path));
                }
                continue;
            }
            if !inode.is_file() {
                continue;
            }
            if inode.is_offline {
                offline += 1;
                continue;
            }
            let mut offset = 0u64;
            let outcome = loop {
                match volume.read_file(&inode, offset, &mut buf) {
                    Ok(0) => break Ok(()),
                    Ok(n) => offset += n as u64,
                    Err(e) => break Err(e),
                }
            };
            bytes += offset;
            match outcome {
                Ok(()) if offset == inode.size => files += 1,
                Ok(()) => {
                    errors += 1;
                    println!("ERROR {path}: read {offset} bytes, size says {}", inode.size);
                }
                Err(arca_core::Error::Unsupported(what)) => *unsupported.entry(what).or_default() += 1,
                Err(e) => {
                    errors += 1;
                    if errors <= 200 {
                        println!("ERROR {path}: {e}");
                    }
                }
            }
            if bytes >= next_report {
                next_report += 20 << 30;
                let secs = started.elapsed().as_secs_f64();
                println!("... {} GB, {:.0} MB/s", bytes >> 30, bytes as f64 / 1e6 / secs);
            }
        }
    }

    let secs = started.elapsed().as_secs_f64();
    println!("volume \"{}\"", volume.superblock().name);
    println!("  files read in full:   {files}");
    println!("  bytes read:           {bytes}");
    println!("  cloud-only (skipped): {offline}");
    for (what, count) in &unsupported {
        println!("  not supported yet:    {count} files ({what})");
    }
    println!("  errors:               {errors}");
    println!("  time: {secs:.0} s, average {:.0} MB/s", bytes as f64 / 1e6 / secs.max(0.001));
    Ok(errors == 0)
}

/// Compares names, types, sizes, link counts, symlink targets, modification
/// times, permissions and owners with a `stat` list made on the Mac.
fn check(image: &str, name: Option<&str>, list: &str) -> AnyResult<bool> {
    let (container, slot) = pick_volume(image, name)?;
    let volume = Volume::open(&container, slot)?;
    let mut found = BTreeMap::new();
    walk(&volume, ROOT_INO, ".", &mut found)?;

    let (mut ok, mut bad, mut seen) = (0u32, 0u32, 0u32);
    let text = std::fs::read_to_string(list)?;
    for line in text.lines() {
        let f: Vec<&str> = line.split('|').collect();
        if f.len() < 5 || f[0] == "." {
            continue;
        }
        seen += 1;
        let path = f[0];
        let Some(inode) = found.get(path) else {
            bad += 1;
            println!("FAIL {path}: missing in Arca");
            continue;
        };
        let mut problems = Vec::new();
        let kind = if inode.is_dir() {
            "Directory"
        } else if inode.is_symlink() {
            "Symbolic Link"
        } else if inode.is_file() {
            "Regular File"
        } else {
            "other"
        };
        if kind != f[1] {
            problems.push(format!("type {kind}, Mac says {}", f[1]));
        }
        if inode.is_file() {
            if inode.size.to_string() != f[2] {
                problems.push(format!("size {}, Mac says {}", inode.size, f[2]));
            }
            if inode.nchildren_or_nlink.to_string() != f[3] {
                problems.push(format!("links {}, Mac says {}", inode.nchildren_or_nlink, f[3]));
            }
        }
        if inode.is_symlink() {
            let target = volume.read_link(inode.ino)?;
            if target != f[4] {
                problems.push(format!("target {target}, Mac says {}", f[4]));
            }
        }
        if f.len() >= 9 {
            let checks = [
                ("mtime", (inode.mod_time / 1_000_000_000).to_string(), f[5]),
                ("permissions", format!("{:o}", inode.mode & 0o7777), f[6]),
                ("owner", inode.uid.to_string(), f[7]),
                ("group", inode.gid.to_string(), f[8]),
            ];
            for (what, got, want) in checks {
                // On volumes mounted with "ignore ownership" (the default for
                // external disks) macOS stores owner and group 99 and shows the
                // current user instead.
                let ignored_owner = matches!(what, "owner" | "group") && got == "99";
                if got != want && !ignored_owner {
                    problems.push(format!("{what} {got}, Mac says {want}"));
                }
            }
        }
        if problems.is_empty() {
            ok += 1;
        } else {
            bad += 1;
            println!("FAIL {path}: {}", problems.join("; "));
        }
    }
    let listed: std::collections::BTreeSet<&str> =
        text.lines().filter_map(|l| l.split('|').next()).collect();
    for path in found.keys() {
        if !listed.contains(path.as_str()) && !is_system_noise(path) {
            bad += 1;
            println!("FAIL {path}: in Arca but not in the Mac list");
        }
    }
    println!(
        "volume \"{}\": {ok} of {seen} entries match, {bad} problems",
        volume.superblock().name
    );
    Ok(bad == 0)
}
