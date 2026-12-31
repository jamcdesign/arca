//! Shows APFS volumes as Windows drives, read-only, through WinFsp.
//!
//!   arca-mount <image-or-\\.\PhysicalDriveN> <mount-point> [--volume NAME] [--stop-file PATH]
//!   arca-mount --watch [--stop-file PATH]
//!
//! The first form mounts one volume at a drive such as `E:` (`\\.\E:` when running
//! elevated, so that every program sees it). The second form keeps running and
//! mounts every APFS disk as it is plugged in, at the first free letter; it needs
//! to run elevated to read disks. Either way a drive goes away when Windows ejects
//! its disk, and everything stops when the stop file appears.
//!
//! Watch mode also shows a tray icon with a small panel, and `--log PATH` makes it
//! keep a log, since it normally runs without a console.

// No console window when Windows starts it at logon.
#![windows_subsystem = "windows"]

mod eject;
mod fs;
mod setup;
mod ui;

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// Prints a line and, when a log is open, appends it there too.
macro_rules! say {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        println!("{line}");
        if let Ok(mut log) = LOG.lock() {
            if let Some(file) = log.as_mut() {
                let _ = writeln!(file, "{line}");
            }
        }
    }};
}

/// Opens the log, starting it afresh once it has grown past 1 MB.
fn open_log(path: &std::path::Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let big = std::fs::metadata(path).is_ok_and(|m| m.len() > 1_000_000);
    let file = std::fs::OpenOptions::new().create(true).append(!big).write(true).truncate(big).open(path);
    if let (Ok(file), Ok(mut log)) = (file, LOG.lock()) {
        *log = Some(file);
    }
}

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use arca_core::container::Container;
use arca_core::gpt;
use arca_core::source::{AlignedSource, BlockSource, FileSource, SubSource};
use arca_core::volume::Volume;
use winfsp::host::{FileSystemHost, VolumeParams};

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

/// A line for the log, from the other modules.
pub(crate) fn report(text: &str) {
    say!("{text}");
}

/// Disk numbers looked at in watch mode.
const MAX_DRIVES: u32 = 32;
/// After Windows asks for a disk, wait this long before looking at disks again:
/// looking sooner would reopen the disk and block its removal.
const SETTLE_AFTER_REMOVAL: Duration = Duration::from_secs(10);

fn open(path: &str) -> AnyResult<Box<dyn BlockSource>> {
    if path.starts_with(r"\\.\") {
        let disk = FileSource::open_device_read_only(path)?;
        return Ok(Box::new(AlignedSource::new(Box::new(disk), 4096)));
    }
    Ok(Box::new(FileSource::open_read_only(path)?))
}

/// One source per APFS container in the image: one per APFS partition, or the
/// whole image when it has no partition table.
fn container_sources(path: &str) -> AnyResult<Vec<Box<dyn BlockSource>>> {
    let partitions = gpt::find_apfs_partitions(open(path)?.as_ref())?;
    if partitions.is_empty() {
        return Ok(vec![open(path)?]);
    }
    let mut sources: Vec<Box<dyn BlockSource>> = Vec::new();
    for p in partitions {
        sources.push(Box::new(SubSource::new(open(path)?, p.start, p.len)?));
    }
    Ok(sources)
}

/// A mounted drive and the container it reads from.
struct Mounted {
    host: Option<FileSystemHost<fs::ArcaFs>>,
    container: *mut Container,
    /// Such as `E:\`, when mounted at a drive letter.
    root: Option<String>,
    label: String,
    total: u64,
    free: u64,
    /// Tells the background reader of names to stop.
    stop_warming: Arc<AtomicBool>,
    warming: Option<std::thread::JoinHandle<()>>,
}

/// Reads every folder name of a freshly mounted drive once, in the background,
/// so that later searches and listings are answered from memory. It only reads.
fn warm_names(root: String, stop: Arc<AtomicBool>, container: &'static Container) {
    let mut pending = vec![PathBuf::from(root)];
    while let Some(dir) = pending.pop() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push(entry.path());
            }
        }
    }
    // The names are now kept by the file system; the raw blocks they came from
    // are no longer needed in memory.
    container.clear_cache();
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // The background reader must be gone before the drive is.
        self.stop_warming.store(true, Ordering::Relaxed);
        if let Some(reader) = self.warming.take() {
            let _ = reader.join();
        }
        // Unmounts and frees the file system, the only borrower of the container.
        self.host.take();
        // SAFETY: the pointer came from Box::into_raw and nothing borrows it now.
        drop(unsafe { Box::from_raw(self.container) });
        if let Some(root) = &self.root {
            eject::announce_drive(root, false);
        }
    }
}

/// Mounts volume `slot` of `container` at `mount_point`.
fn mount(container: Container, slot: u32, mount_point: &str, writer: Option<fs::Writer>) -> AnyResult<Mounted> {
    let writable = writer.is_some();
    let container_ptr = Box::into_raw(Box::new(container));
    // From here on `mounted` owns the container and frees it on every path.
    let mut mounted = Mounted { host: None, container: container_ptr, root: None, label: String::new(), total: 0, free: 0, stop_warming: Arc::new(AtomicBool::new(false)), warming: None };
    // SAFETY: the box is freed only by `Mounted::drop`, after the file system that
    // borrows it is gone.
    let container: &'static Container = unsafe { &*container_ptr };
    let volume = Volume::open(container, slot)?;
    let sb = volume.superblock();
    let label = sb.name.clone();
    let serial = u32::from_le_bytes(sb.uuid[..4].try_into().unwrap());
    let block = container.block_size() as u64;
    mounted.label = label.clone();
    mounted.total = container.superblock().block_count.saturating_mul(block);
    mounted.free = mounted.total.saturating_sub(sb.alloc_count.saturating_mul(block));

    let mut params = VolumeParams::new();
    params
        .filesystem_name("APFS")
        .sector_size(4096)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .volume_serial_number(serial)
        .case_sensitive_search(!sb.is_case_insensitive())
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .read_only_volume(!writable)
        // Nothing on a read-only volume changes, so Windows may cache all it likes.
        .file_info_timeout(if writable { 0 } else { u32::MAX });

    let context = fs::ArcaFs::new(volume, container, writer);
    let host = FileSystemHost::<fs::ArcaFs>::new(params, context)
        .map_err(|e| format!("WinFsp could not create the file system: {e:?}"))?;
    let host = mounted.host.insert(host);
    host.mount(mount_point).map_err(|e| format!("could not mount at {mount_point}: {e:?}"))?;
    host.start().map_err(|e| format!("could not start: {e:?}"))?;
    say!("\"{label}\" mounted {} at {mount_point}", if writable { "for writing" } else { "read-only" });

    // "E:" or "\\.\E:" -> "E:\"
    let root = mount_point.strip_prefix(r"\\.\").unwrap_or(mount_point);
    if root.len() == 2 && root.ends_with(':') {
        let root = format!(r"{root}\");
        eject::announce_drive(&root, true);
        let (path, stop) = (root.clone(), mounted.stop_warming.clone());
        mounted.warming = std::thread::Builder::new().name("names".into()).spawn(move || warm_names(path, stop, container)).ok();
        mounted.root = Some(root);
    }
    Ok(mounted)
}

fn drive_path(n: u32) -> String {
    format!(r"\\.\PhysicalDrive{n}")
}

/// Mounts every readable APFS volume of physical disk `n`, each at the first free
/// letter. A disk without APFS gives an empty list.
fn mount_disk(n: u32) -> Vec<Mounted> {
    let path = drive_path(n);
    let mut mounts = Vec::new();
    let Ok(sources) = container_sources(&path) else { return mounts };
    for (index, source) in sources.into_iter().enumerate() {
        // Not every disk holds APFS: a disk that does not open as a container is
        // simply not ours.
        let Ok(container) = Container::open(source) else { continue };
        let Ok(volumes) = container.volumes() else { continue };
        drop(container);
        for v in volumes {
            if let Err(e) = v.check_readable() {
                say!("disk {n}: volume \"{}\" skipped: {e}", v.name);
                continue;
            }
            let Some(letter) = eject::free_drive_letter() else {
                say!("disk {n}: no free drive letter for \"{}\"", v.name);
                continue;
            };
            // Each mounted volume owns its own view of the container.
            let container = container_sources(&path)
                .ok()
                .and_then(|mut s| (index < s.len()).then(|| s.swap_remove(index)))
                .map(Container::open);
            let Some(Ok(container)) = container else { continue };
            match mount(container, v.fs_index, &format!(r"\\.\{letter}:"), None) {
                Ok(mounted) => mounts.push(mounted),
                Err(e) => say!("disk {n}: volume \"{}\" not mounted: {e}", v.name),
            }
        }
    }
    mounts
}

/// Which physical disks exist, as a bit per disk number. Opening a disk does no
/// I/O on it, so this does not wake a sleeping disk.
fn drives_present() -> u32 {
    (0..MAX_DRIVES)
        .filter(|&n| std::fs::File::open(drive_path(n)).is_ok())
        .fold(0, |mask, n| mask | 1 << n)
}

/// What the panel shows: every mounted drive, in letter order.
fn show_in_panel(mounts: &HashMap<u32, Vec<Mounted>>) {
    let mut disks: Vec<ui::DiskInfo> = mounts
        .iter()
        .flat_map(|(&disk, list)| {
            list.iter().filter_map(move |m| {
                Some(ui::DiskInfo { disk, label: m.label.clone(), root: m.root.clone()?, total: m.total, free: m.free })
            })
        })
        .collect();
    disks.sort_by(|a, b| a.root.cmp(&b.root));
    ui::set_disks(disks);
}

/// Mounts APFS disks as they appear and lets go of them as they leave.
fn watch(stop_file: Option<PathBuf>) -> AnyResult<()> {
    ui::enable_sharp_text();
    let mut mounts: HashMap<u32, Vec<Mounted>> = HashMap::new();
    // Disks ejected from the panel: left alone until they are unplugged.
    let mut ejected = 0u32;
    let mut known = 0u32;
    let mut look_again_at: Option<Instant> = None;
    let mut ticks = 0u32;
    say!("watching for APFS disks");

    eject::run(Box::new(move |event| {
        match event {
            eject::Event::Remove(n) => {
                // Let go of the disk before answering Windows.
                mounts.remove(&n);
                say!("disk {n} released for removal");
                look_again_at = Some(Instant::now() + SETTLE_AFTER_REMOVAL);
                show_in_panel(&mounts);
            }
            eject::Event::Eject(n) => {
                eject::unwatch_device(n);
                mounts.remove(&n);
                ejected |= 1 << n;
                say!("disk {n} ejected from the panel");
                show_in_panel(&mounts);
            }
            eject::Event::Quit => return true,
            eject::Event::Tick => {
                if stop_file.as_ref().is_some_and(|p| p.exists()) {
                    return true;
                }
                ticks += 1;
                let waiting = look_again_at.is_some_and(|at| Instant::now() < at);
                if waiting || ticks % 5 != 1 {
                    return false;
                }
                let present = drives_present();
                if present == known && look_again_at.is_none() {
                    return false;
                }
                look_again_at = None;
                known = present;
                ejected &= present;
                // Disks that went away without asking.
                mounts.retain(|&n, _| {
                    let stays = present & (1 << n) != 0;
                    if !stays {
                        eject::unwatch_device(n);
                        say!("disk {n} is gone");
                    }
                    stays
                });
                for n in (0..MAX_DRIVES).filter(|n| present & (1 << n) != 0) {
                    if mounts.contains_key(&n) || ejected & (1 << n) != 0 {
                        continue;
                    }
                    let mounted = mount_disk(n);
                    if !mounted.is_empty() {
                        match std::fs::File::open(drive_path(n)) {
                            Ok(device) => {
                                if let Err(e) = eject::watch_device(n, device) {
                                    say!("disk {n}: cannot watch for removal: {e}");
                                }
                            }
                            Err(e) => say!("disk {n}: cannot watch for removal: {e}"),
                        }
                    }
                    // Remembered even when empty, so that a disk without APFS is
                    // not examined again until it is replugged.
                    mounts.insert(n, mounted);
                }
                show_in_panel(&mounts);
            }
        }
        false
    }), true)?;
    say!("stopped");
    Ok(())
}

/// Mounts one volume of one image or disk and waits.
fn single(image: &str, mount_point: &str, name: Option<&str>, stop_file: Option<PathBuf>, write: bool) -> AnyResult<()> {
    let mut chosen = None;
    for source in container_sources(image)? {
        let container = Container::open(source)?;
        let slot = container
            .volumes()?
            .iter()
            .find(|v| match name {
                Some(name) => v.name == name,
                None => v.check_readable().is_ok(),
            })
            .map(|v| v.fs_index);
        if let Some(slot) = slot {
            chosen = Some((container, slot));
            break;
        }
    }
    let (container, slot) = chosen.ok_or("no readable APFS volume found")?;
    let writer = match write {
        false => None,
        true => {
            // Writing is for disk image files only, and only where the image's
            // first container and first volume are the ones mounted: that is
            // what a transaction changes.
            if image.starts_with(r"\\") || !std::fs::metadata(image)?.is_file() {
                return Err("writing is only possible on disk image files, never on a disk".into());
            }
            let first = Container::open(container_sources(image)?.remove(0))?;
            if first.superblock().uuid != container.superblock().uuid || first.volumes()?.first().map(|v| v.fs_index) != Some(slot) {
                return Err("writing needs the first volume of the image's first container".into());
            }
            let path = image.to_owned();
            Some(fs::Writer {
                image: PathBuf::from(image),
                fs_index: slot,
                reopen: Box::new(move || {
                    let mut sources = container_sources(&path).map_err(|e| arca_core::Error::Corrupt(e.to_string()))?;
                    Container::open(sources.remove(0))
                }),
            })
        }
    };
    let mut mounted = Some(mount(container, slot, mount_point, writer)?);
    let mut device = match image.starts_with(r"\\.\") {
        true => Some(std::fs::File::open(image)?),
        false => None,
    };

    eject::run(Box::new(move |event| match event {
        eject::Event::Tick => {
            if let Some(device) = device.take() {
                if let Err(e) = eject::watch_device(0, device) {
                    say!("cannot watch for removal: {e}");
                }
            }
            stop_file.as_ref().is_some_and(|p| p.exists())
        }
        eject::Event::Remove(_) => {
            // Let go of the disk before answering Windows.
            mounted.take();
            say!("disk released for removal");
            true
        }
        eject::Event::Eject(_) | eject::Event::Quit => true,
    }), false)?;
    say!("unmounted");
    Ok(())
}

fn run() -> AnyResult<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut take = |flag: &str| {
        let at = args.iter().position(|a| a == flag)?;
        if at + 1 >= args.len() {
            return None;
        }
        args.remove(at);
        Some(args.remove(at))
    };
    let name = take("--volume");
    let stop_file = take("--stop-file").map(PathBuf::from);
    if let Some(log) = take("--log") {
        open_log(std::path::Path::new(&log));
    }
    let write = match args.iter().position(|a| a == "--write") {
        Some(at) => {
            args.remove(at);
            true
        }
        None => false,
    };

    // A plain double-click: get what is needed, then watch for disks.
    if args.is_empty() {
        if !setup::is_admin() {
            if !setup::relaunch_as_admin() {
                setup::message("Arca necesita permiso de administrador para leer los discos.");
            }
            return Ok(());
        }
        if !setup::winfsp_installed() {
            if let Err(e) = setup::install_winfsp() {
                setup::message(&e);
                return Ok(());
            }
        }
        args.push("--watch".into());
    }
    if args == ["--watch"] && setup::already_running() {
        if stop_file.is_none() {
            setup::message("Arca ya está en marcha: búscala junto al reloj.");
        }
        return Ok(());
    }

    // WinFsp's library lives in its own folder under Program Files (x86).
    let program_files = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!(r"{program_files}\WinFsp\bin;{path}"));
    winfsp::winfsp_init().map_err(|_| "WinFsp is not installed")?;

    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["--watch"] => watch(stop_file),
        ["--preview", dir] => Ok(ui::preview(std::path::Path::new(dir))?),
        [image, mount_point] => single(image, mount_point, name.as_deref(), stop_file, write),
        _ => Err("usage: arca-mount <image> <mount-point> [--volume NAME] [--stop-file PATH]\n       arca-mount --watch [--stop-file PATH]".into()),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("arca-mount: {e}");
            say!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
