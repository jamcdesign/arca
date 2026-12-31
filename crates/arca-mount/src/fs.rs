//! The file system Windows sees. A real disk is always read-only here: without a
//! [Writer] every write operation is refused. A disk image mounted for writing
//! gets one, and each change becomes one APFS transaction on the image.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use arca_core::container::Container;
use arca_core::volume::{Inode, Volume, ROOT_INO};
use arca_core::Error;
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::{FspError, Result, U16CStr};

const STATUS_END_OF_FILE: i32 = 0xC000_0011u32 as i32;
const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034u32 as i32;
const STATUS_OBJECT_PATH_NOT_FOUND: i32 = 0xC000_003Au32 as i32;
const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103u32 as i32;
const STATUS_FILE_IS_A_DIRECTORY: i32 = 0xC000_00BAu32 as i32;
const STATUS_IO_DEVICE_ERROR: i32 = 0xC000_0185u32 as i32;
const STATUS_FILE_CORRUPT_ERROR: i32 = 0xC000_0102u32 as i32;
const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BBu32 as i32;
const STATUS_FILE_IS_OFFLINE: i32 = 0xC000_0267u32 as i32;
const STATUS_MEDIA_WRITE_PROTECTED: i32 = 0xC000_00A2u32 as i32;
const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035u32 as i32;
const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101u32 as i32;
const STATUS_OBJECT_NAME_INVALID: i32 = 0xC000_0033u32 as i32;
const STATUS_DISK_FULL: i32 = 0xC000_007Fu32 as i32;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022u32 as i32;

const FILE_DIRECTORY_FILE: u32 = 0x1;
const CLEANUP_DELETE: u32 = 0x1;
/// A file being changed is held in memory until it is saved. Larger ones are refused.
const MAX_BUFFERED_FILE: u64 = 2 << 30;

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

const UF_HIDDEN: u32 = 0x8000;
const MAX_LINK_DEPTH: u32 = 16;
/// Directory listings kept in memory, counted in entries.
const LISTING_CACHE_ENTRIES: usize = 4_000_000;
/// 100 ns ticks between 1601 and 1970.
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

fn status(code: i32) -> FspError {
    FspError::NTSTATUS(code)
}

fn map_error(e: Error) -> FspError {
    status(match e {
        Error::Io(_) => STATUS_IO_DEVICE_ERROR,
        Error::NotFound(_) => STATUS_OBJECT_NAME_NOT_FOUND,
        Error::Unsupported(_) => STATUS_NOT_SUPPORTED,
        Error::Offline => STATUS_FILE_IS_OFFLINE,
        _ => STATUS_FILE_CORRUPT_ERROR,
    })
}

/// Windows cannot show some characters macOS allows in names. They are shown as
/// private-use characters instead, the same way macOS does over network shares.
fn windows_name(name: &str) -> String {
    let swap = |c: char| char::from_u32(0xF000 + c as u32).unwrap_or(c);
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|' => swap(c),
            c if (c as u32) < 0x20 => swap(c),
            c => c,
        })
        .collect();
    if let Some(last @ ('.' | ' ')) = out.chars().last() {
        out.pop();
        out.push(swap(last));
    }
    out
}

/// The reverse of [`windows_name`]: the name as macOS stores it.
fn mac_name(name: &str) -> String {
    name.chars()
        .map(|c| match c as u32 {
            code @ 0xF001..=0xF07F => char::from_u32(code - 0xF000).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// What a name on the drive leads to.
#[derive(Clone)]
struct Entry {
    name: String,
    /// The file or folder itself; for a symbolic link, what it points to.
    inode: Inode,
    /// False for a symbolic link whose target could not be found.
    readable: bool,
}

struct Listing {
    entries: Vec<Entry>,
    /// Hash of each entry's key to the first entry that has it.
    by_key: HashMap<u64, u32>,
}

fn key_hash(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

pub struct Handle {
    entry: Entry,
    dir_buffer: DirBuffer,
}

/// The file system as of one checkpoint. Reads work on one of these from start
/// to end, so a change made meanwhile cannot pull the ground from under them.
struct Snapshot {
    volume: ManuallyDrop<Volume<'static>>,
    container: &'static Container,
    /// The container, when this snapshot owns it.
    owned: Option<*mut Container>,
}

// SAFETY: the pointer is only used to free the container when the snapshot goes.
unsafe impl Send for Snapshot {}
unsafe impl Sync for Snapshot {}

impl Drop for Snapshot {
    fn drop(&mut self) {
        // SAFETY: the volume, the only borrower of the container, goes first; the
        // pointer came from Box::into_raw and is freed exactly once.
        unsafe {
            ManuallyDrop::drop(&mut self.volume);
            if let Some(container) = self.owned {
                drop(Box::from_raw(container));
            }
        }
    }
}

/// A file's contents while it is being changed.
struct Buffer {
    data: Vec<u8>,
    dirty: bool,
}

/// What mounting for writing needs. Only ever built for a disk image file.
pub struct Writer {
    /// The image file. `arca_write` refuses anything that is not a regular file.
    pub image: PathBuf,
    pub fs_index: u32,
    /// Opens the image's container again, to see a change just written.
    pub reopen: Box<dyn Fn() -> arca_core::Result<Container> + Send + Sync>,
}

pub struct ArcaFs {
    snapshot: RwLock<Arc<Snapshot>>,
    case_sensitive: bool,
    listings: Mutex<(HashMap<u64, Arc<Listing>>, usize)>,
    writer: Option<Writer>,
    /// One transaction at a time.
    committing: Mutex<()>,
    /// Files being changed, by inode number.
    buffers: Mutex<HashMap<u64, Arc<Mutex<Buffer>>>>,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

impl ArcaFs {
    pub fn new(volume: Volume<'static>, container: &'static Container, writer: Option<Writer>) -> Self {
        let case_sensitive = !volume.superblock().is_case_insensitive();
        let snapshot = Snapshot { volume: ManuallyDrop::new(volume), container, owned: None };
        ArcaFs {
            snapshot: RwLock::new(Arc::new(snapshot)),
            case_sensitive,
            listings: Mutex::new((HashMap::new(), 0)),
            writer,
            committing: Mutex::new(()),
            buffers: Mutex::new(HashMap::new()),
        }
    }

    fn snap(&self) -> Arc<Snapshot> {
        self.snapshot.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn key(&self, name: &str) -> String {
        if self.case_sensitive {
            name.to_owned()
        } else {
            name.to_lowercase()
        }
    }

    /// Follows a symbolic link found in folder `dir`. Returns what it points to,
    /// or None when the target is outside the volume or missing.
    fn follow(&self, volume: &Volume, dir: u64, link: &Inode, depth: u32) -> Option<Inode> {
        if depth > MAX_LINK_DEPTH {
            return None;
        }
        let target = volume.read_link(link.ino).ok()?;
        if target.starts_with('/') {
            return None;
        }
        let mut current = volume.inode(dir).ok()?;
        for part in target.split('/').filter(|p| !p.is_empty() && *p != ".") {
            if !current.is_dir() {
                return None;
            }
            if part == ".." {
                if current.ino != ROOT_INO {
                    current = volume.inode(current.parent_id).ok()?;
                }
                continue;
            }
            let children = volume.read_dir(current.ino).ok()?;
            let child = children.iter().find(|c| c.name == part)?;
            let inode = volume.inode(child.file_id).ok()?;
            current = if inode.is_symlink() {
                self.follow(volume, current.ino, &inode, depth + 1)?
            } else {
                inode
            };
        }
        Some(current)
    }

    fn listing(&self, dir: u64) -> Result<Arc<Listing>> {
        if let Some(found) = self.listings.lock().unwrap_or_else(|e| e.into_inner()).0.get(&dir) {
            return Ok(found.clone());
        }
        let snap = self.snap();
        let volume: &Volume = &snap.volume;
        let mut entries = Vec::new();
        let mut by_key = HashMap::new();
        for child in volume.read_dir(dir).map_err(map_error)? {
            // One damaged entry must not hide the rest of the folder.
            let Ok(mut inode) = volume.inode(child.file_id) else { continue };
            // The entry carries the name already.
            inode.name = None;
            let name = windows_name(&child.name);
            let entry = if inode.is_symlink() {
                match self.follow(volume, dir, &inode, 0) {
                    Some(target) => Entry { name, inode: target, readable: true },
                    None => Entry { name, inode: Inode { size: 0, ..inode }, readable: false },
                }
            } else {
                Entry { name, inode, readable: true }
            };
            by_key.entry(key_hash(&self.key(&entry.name))).or_insert(entries.len() as u32);
            entries.push(entry);
        }
        entries.shrink_to_fit();
        by_key.shrink_to_fit();
        let listing = Arc::new(Listing { entries, by_key });
        // A change may have replaced the snapshot meanwhile: then this listing is
        // already old and must not be kept.
        if self.writer.is_some() && !Arc::ptr_eq(&snap, &self.snap()) {
            return Ok(listing);
        }
        let mut cache = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        if cache.1 + listing.entries.len() > LISTING_CACHE_ENTRIES {
            cache.0.clear();
            cache.1 = 0;
        }
        cache.1 += listing.entries.len();
        cache.0.insert(dir, listing.clone());
        Ok(listing)
    }

    fn resolve_str(&self, path: &str) -> Result<Entry> {
        let root = self.snap().volume.inode(ROOT_INO).map_err(map_error)?;
        let mut current = Entry { name: String::new(), inode: root, readable: true };
        let mut parts = path.split('\\').filter(|p| !p.is_empty()).peekable();
        while let Some(part) = parts.next() {
            let missing = if parts.peek().is_some() {
                STATUS_OBJECT_PATH_NOT_FOUND
            } else {
                STATUS_OBJECT_NAME_NOT_FOUND
            };
            if !current.inode.is_dir() {
                return Err(status(STATUS_OBJECT_PATH_NOT_FOUND));
            }
            let listing = self.listing(current.inode.ino)?;
            let key = self.key(part);
            let first = *listing.by_key.get(&key_hash(&key)).ok_or(status(missing))? as usize;
            // Two names can share a hash: check, and look through the folder if so.
            let found = if self.key(&listing.entries[first].name) == key {
                &listing.entries[first]
            } else {
                listing.entries.iter().find(|e| self.key(&e.name) == key).ok_or(status(missing))?
            };
            current = found.clone();
        }
        Ok(current)
    }

    fn resolve(&self, path: &U16CStr) -> Result<Entry> {
        let path = path.to_string().map_err(|_| status(STATUS_OBJECT_NAME_NOT_FOUND))?;
        self.resolve_str(&path)
    }

    /// The folder a path's last part lives in, and that part as macOS spells it.
    fn parent_and_name(&self, path: &U16CStr) -> Result<(Entry, String)> {
        let path = path.to_string().map_err(|_| status(STATUS_OBJECT_NAME_INVALID))?;
        let path = path.trim_end_matches('\\');
        let (folder, name) = path.rsplit_once('\\').ok_or(status(STATUS_OBJECT_NAME_INVALID))?;
        if name.is_empty() {
            return Err(status(STATUS_OBJECT_NAME_INVALID));
        }
        let parent = self.resolve_str(folder)?;
        if !parent.inode.is_dir() {
            return Err(status(STATUS_OBJECT_PATH_NOT_FOUND));
        }
        Ok((parent, mac_name(name)))
    }

    /// Runs one transaction on the image and moves on to the file system as it
    /// is afterwards. Either all of `changes` is on the image, or none of it.
    fn transaction<T>(&self, changes: impl FnOnce(&mut arca_write::txn::Txn) -> arca_core::Result<T>) -> Result<T> {
        let writer = self.writer.as_ref().ok_or(status(STATUS_MEDIA_WRITE_PROTECTED))?;
        let _one_at_a_time = self.committing.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = None;
        let result = arca_write::commit_on_image(&writer.image, |c| {
            arca_write::plan_changes(c, now(), |txn| {
                out = Some(changes(txn)?);
                Ok(())
            })
        });
        if let Err(e) = result {
            crate::report(&format!("change refused: {e}"));
            let text = e.to_string();
            return Err(status(match e {
                Error::NotFound(_) => STATUS_OBJECT_NAME_NOT_FOUND,
                Error::Io(_) => STATUS_IO_DEVICE_ERROR,
                _ if text.contains("full") || text.contains("no free") => STATUS_DISK_FULL,
                _ if text.contains("not empty") => STATUS_DIRECTORY_NOT_EMPTY,
                _ if text.contains("name") => STATUS_OBJECT_NAME_INVALID,
                _ => STATUS_ACCESS_DENIED,
            }));
        }
        // What was written is now the file system: look at it afresh.
        let fresh = (|| -> arca_core::Result<Snapshot> {
            let container = Box::into_raw(Box::new((writer.reopen)()?));
            // SAFETY: freed only by the snapshot, after its volume.
            let borrowed: &'static Container = unsafe { &*container };
            match Volume::open(borrowed, writer.fs_index) {
                Ok(volume) => Ok(Snapshot { volume: ManuallyDrop::new(volume), container: borrowed, owned: Some(container) }),
                Err(e) => {
                    // SAFETY: nothing borrows the container.
                    drop(unsafe { Box::from_raw(container) });
                    Err(e)
                }
            }
        })()
        .map_err(map_error)?;
        *self.snapshot.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(fresh);
        let mut cache = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        cache.0.clear();
        cache.1 = 0;
        drop(cache);
        out.ok_or(status(STATUS_IO_DEVICE_ERROR))
    }

    fn buffer(&self, ino: u64) -> Option<Arc<Mutex<Buffer>>> {
        self.buffers.lock().unwrap_or_else(|e| e.into_inner()).get(&ino).cloned()
    }

    /// The in-memory copy of a file about to change, read from the image the
    /// first time.
    fn buffer_for_change(&self, ino: u64) -> Result<Arc<Mutex<Buffer>>> {
        if self.writer.is_none() {
            return Err(status(STATUS_MEDIA_WRITE_PROTECTED));
        }
        if let Some(found) = self.buffer(ino) {
            return Ok(found);
        }
        let snap = self.snap();
        let inode = snap.volume.inode(ino).map_err(map_error)?;
        if inode.size > MAX_BUFFERED_FILE {
            return Err(status(STATUS_DISK_FULL));
        }
        let mut data = vec![0u8; inode.size as usize];
        let mut done = 0;
        while done < data.len() {
            let n = snap.volume.read_file(&inode, done as u64, &mut data[done..]).map_err(map_error)?;
            if n == 0 {
                return Err(status(STATUS_IO_DEVICE_ERROR));
            }
            done += n;
        }
        let buffer = Arc::new(Mutex::new(Buffer { data, dirty: false }));
        Ok(self.buffers.lock().unwrap_or_else(|e| e.into_inner()).entry(ino).or_insert(buffer).clone())
    }

    /// Writes a changed file to the image as one transaction.
    fn save(&self, ino: u64) -> Result<()> {
        let Some(buffer) = self.buffer(ino) else { return Ok(()) };
        let mut buffer = buffer.lock().unwrap_or_else(|e| e.into_inner());
        if !buffer.dirty {
            return Ok(());
        }
        let data = &buffer.data;
        self.transaction(|txn| {
            txn.truncate(ino, 0)?;
            if !data.is_empty() {
                txn.write(ino, 0, data)?;
            }
            Ok(())
        })?;
        buffer.dirty = false;
        Ok(())
    }

    fn attributes(&self, entry: &Entry) -> u32 {
        let inode = &entry.inode;
        let mut attributes = if inode.is_dir() { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_ARCHIVE };
        if entry.name.starts_with('.') || inode.bsd_flags & UF_HIDDEN != 0 {
            attributes |= FILE_ATTRIBUTE_HIDDEN;
        }
        if inode.is_offline {
            attributes |= FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        }
        attributes
    }

    fn fill(&self, entry: &Entry, info: &mut FileInfo) {
        let inode = &entry.inode;
        let time = |ns: u64| ns / 100 + FILETIME_UNIX_EPOCH;
        let mut size = if inode.is_dir() { 0 } else { inode.size };
        // A file being changed is as long as its copy in memory.
        if self.writer.is_some() {
            if let Some(buffer) = self.buffer(inode.ino) {
                size = buffer.lock().unwrap_or_else(|e| e.into_inner()).data.len() as u64;
            }
        }
        info.file_attributes = self.attributes(entry);
        info.reparse_tag = 0;
        info.file_size = size;
        info.allocation_size = size.div_ceil(4096).saturating_mul(4096);
        info.creation_time = time(inode.create_time);
        info.last_access_time = time(inode.access_time);
        info.last_write_time = time(inode.mod_time);
        info.change_time = time(inode.change_time);
        info.index_number = inode.ino;
        info.hard_links = 0;
        info.ea_size = 0;
    }
}

impl FileSystemContext for ArcaFs {
    type FileContext = Handle;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _resolve_reparse_points: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        let entry = self.resolve(file_name)?;
        Ok(FileSecurity { reparse: false, sz_security_descriptor: 0, attributes: self.attributes(&entry) })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: winfsp_sys::FILE_ACCESS_RIGHTS,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let entry = self.resolve(file_name)?;
        self.fill(&entry, file_info.as_mut());
        Ok(Handle { entry, dir_buffer: DirBuffer::new() })
    }

    fn close(&self, _context: Self::FileContext) {}

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: winfsp_sys::FILE_ACCESS_RIGHTS,
        _file_attributes: winfsp_sys::FILE_FLAGS_AND_ATTRIBUTES,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        if self.writer.is_none() {
            return Err(status(STATUS_MEDIA_WRITE_PROTECTED));
        }
        let (parent, name) = self.parent_and_name(file_name)?;
        let is_folder = create_options & FILE_DIRECTORY_FILE != 0;
        let parent_ino = parent.inode.ino;
        self.transaction(|txn| txn.create(parent_ino, &name, if is_folder { None } else { Some(&[]) }))?;
        let entry = self.resolve(file_name)?;
        self.fill(&entry, file_info.as_mut());
        Ok(Handle { entry, dir_buffer: DirBuffer::new() })
    }

    fn cleanup(&self, context: &Self::FileContext, file_name: Option<&U16CStr>, flags: u32) {
        if self.writer.is_none() {
            return;
        }
        let ino = context.entry.inode.ino;
        if flags & CLEANUP_DELETE != 0 {
            self.buffers.lock().unwrap_or_else(|e| e.into_inner()).remove(&ino);
            let Some(file_name) = file_name else { return };
            let done = self.parent_and_name(file_name).and_then(|(parent, name)| {
                let parent_ino = parent.inode.ino;
                self.transaction(|txn| txn.remove(parent_ino, &name))
            });
            if done.is_err() {
                crate::report("a file could not be deleted");
            }
            return;
        }
        match self.save(ino) {
            // Saved: later readers get it from the image.
            Ok(()) => {
                self.buffers.lock().unwrap_or_else(|e| e.into_inner()).remove(&ino);
            }
            // Not saved: the changes stay in memory, where a later save can retry.
            Err(_) => crate::report(&format!("\"{}\" could not be saved", context.entry.name)),
        }
    }

    fn flush(&self, context: Option<&Self::FileContext>, file_info: &mut FileInfo) -> Result<()> {
        match context {
            Some(handle) => {
                self.save(handle.entry.inode.ino)?;
                self.fill(&handle.entry, file_info);
            }
            None => {
                let all: Vec<u64> = self.buffers.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
                for ino in all {
                    self.save(ino)?;
                }
            }
        }
        Ok(())
    }

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> Result<()> {
        self.fill(&context.entry, file_info);
        Ok(())
    }

    fn get_security(
        &self,
        _context: &Self::FileContext,
        _security_descriptor: Option<&mut [c_void]>,
    ) -> Result<u64> {
        Ok(0)
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _file_attributes: winfsp_sys::FILE_FLAGS_AND_ATTRIBUTES,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        let buffer = self.buffer_for_change(context.entry.inode.ino)?;
        let mut buffer = buffer.lock().unwrap_or_else(|e| e.into_inner());
        buffer.data.clear();
        buffer.dirty = true;
        drop(buffer);
        self.fill(&context.entry, file_info);
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> Result<u32> {
        let dir = &context.entry;
        if !dir.inode.is_dir() {
            return Err(status(STATUS_NOT_A_DIRECTORY));
        }
        // A folder that can change is listed afresh every time it is read from the start.
        if let Ok(lock) = context.dir_buffer.acquire(marker.is_none(), None) {
            let listing = self.listing(dir.inode.ino)?;
            let mut info: DirInfo = DirInfo::new();
            if dir.inode.ino != ROOT_INO {
                for name in [".", ".."] {
                    info.reset();
                    self.fill(dir, info.file_info_mut());
                    info.set_name(name)?;
                    lock.write(&mut info)?;
                }
            }
            for entry in &listing.entries {
                info.reset();
                self.fill(entry, info.file_info_mut());
                // A name too long for Windows is left out rather than cut short.
                if info.set_name(&entry.name).is_ok() {
                    lock.write(&mut info)?;
                }
            }
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> Result<()> {
        if self.writer.is_none() {
            return Err(status(STATUS_MEDIA_WRITE_PROTECTED));
        }
        // What is in memory belongs to the file under its old name too.
        self.save(context.entry.inode.ino)?;
        let (from, name) = self.parent_and_name(file_name)?;
        let (to, new_name) = self.parent_and_name(new_file_name)?;
        let target = self.resolve(new_file_name).ok();
        if let Some(target) = &target {
            if target.inode.ino != context.entry.inode.ino && (!replace_if_exists || target.inode.is_dir()) {
                return Err(status(STATUS_OBJECT_NAME_COLLISION));
            }
        }
        let replaces = target.is_some_and(|t| t.inode.ino != context.entry.inode.ino);
        let (from_ino, to_ino) = (from.inode.ino, to.inode.ino);
        self.transaction(|txn| {
            if replaces {
                txn.remove(to_ino, &new_name)?;
            }
            txn.rename(from_ino, &name, to_ino, &new_name)
        })
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _creation_time: u64,
        _last_access_time: u64,
        _last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        if self.writer.is_none() {
            return Err(status(STATUS_MEDIA_WRITE_PROTECTED));
        }
        // Dates and attributes set from Windows are not stored yet.
        self.fill(&context.entry, file_info);
        Ok(())
    }

    fn set_delete(&self, context: &Self::FileContext, _file_name: &U16CStr, delete_file: bool) -> Result<()> {
        if self.writer.is_none() {
            return Err(status(STATUS_MEDIA_WRITE_PROTECTED));
        }
        if delete_file && context.entry.inode.is_dir() && !self.listing(context.entry.inode.ino)?.entries.is_empty() {
            return Err(status(STATUS_DIRECTORY_NOT_EMPTY));
        }
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        let buffer = self.buffer_for_change(context.entry.inode.ino)?;
        let mut buffer = buffer.lock().unwrap_or_else(|e| e.into_inner());
        if new_size > MAX_BUFFERED_FILE {
            return Err(status(STATUS_DISK_FULL));
        }
        // Reserving space ahead changes nothing unless it cuts the file short.
        if !set_allocation_size || (new_size as usize) < buffer.data.len() {
            if buffer.data.len() != new_size as usize {
                buffer.data.resize(new_size as usize, 0);
                buffer.dirty = true;
            }
        }
        drop(buffer);
        self.fill(&context.entry, file_info);
        Ok(())
    }

    fn read(&self, context: &Self::FileContext, buffer: &mut [u8], offset: u64) -> Result<u32> {
        let entry = &context.entry;
        if entry.inode.is_dir() {
            return Err(status(STATUS_FILE_IS_A_DIRECTORY));
        }
        if self.writer.is_some() {
            if let Some(changed) = self.buffer(entry.inode.ino) {
                let changed = changed.lock().unwrap_or_else(|e| e.into_inner());
                if offset >= changed.data.len() as u64 {
                    return Err(status(STATUS_END_OF_FILE));
                }
                let from = offset as usize;
                let n = buffer.len().min(changed.data.len() - from);
                buffer[..n].copy_from_slice(&changed.data[from..from + n]);
                return Ok(n as u32);
            }
        }
        let snap = self.snap();
        // On a drive that changes, the file is whatever it is now.
        let current;
        let inode = if self.writer.is_some() {
            current = snap.volume.inode(entry.inode.ino).map_err(map_error)?;
            &current
        } else {
            &entry.inode
        };
        if !entry.readable || offset >= inode.size {
            return Err(status(STATUS_END_OF_FILE));
        }
        let mut done = 0;
        while done < buffer.len() {
            let n = snap.volume.read_file(inode, offset + done as u64, &mut buffer[done..]).map_err(map_error)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        if done == 0 {
            return Err(status(STATUS_END_OF_FILE));
        }
        Ok(done as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        data: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> Result<u32> {
        let buffer = self.buffer_for_change(context.entry.inode.ino)?;
        let mut buffer = buffer.lock().unwrap_or_else(|e| e.into_inner());
        let length = buffer.data.len() as u64;
        let offset = if write_to_eof { length } else { offset };
        let mut count = data.len() as u64;
        if constrained_io {
            // Windows writing back cached pages: never past the end of the file.
            if offset >= length {
                drop(buffer);
                self.fill(&context.entry, file_info);
                return Ok(0);
            }
            count = count.min(length - offset);
        }
        let end = offset.checked_add(count).filter(|end| *end <= MAX_BUFFERED_FILE).ok_or(status(STATUS_DISK_FULL))?;
        if end > length {
            buffer.data.resize(end as usize, 0);
        }
        buffer.data[offset as usize..end as usize].copy_from_slice(&data[..count as usize]);
        buffer.dirty = true;
        drop(buffer);
        self.fill(&context.entry, file_info);
        Ok(count as u32)
    }

    fn get_volume_info(&self, out: &mut VolumeInfo) -> Result<()> {
        let snap = self.snap();
        let nx = snap.container.superblock();
        let block = nx.block_size as u64;
        let total = nx.block_count.saturating_mul(block);
        let used = snap.volume.superblock().alloc_count.saturating_mul(block);
        out.total_size = total;
        out.free_size = total.saturating_sub(used);
        out.set_volume_label(&snap.volume.superblock().name);
        Ok(())
    }
}