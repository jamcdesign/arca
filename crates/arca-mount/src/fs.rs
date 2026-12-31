//! The read-only file system Windows sees. Every write operation is left
//! unimplemented, and the volume is declared read-only, so nothing here can change
//! the disk.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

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

pub struct ArcaFs {
    volume: Volume<'static>,
    container: &'static Container,
    case_sensitive: bool,
    listings: Mutex<(HashMap<u64, Arc<Listing>>, usize)>,
}

impl ArcaFs {
    pub fn new(volume: Volume<'static>, container: &'static Container) -> Self {
        let case_sensitive = !volume.superblock().is_case_insensitive();
        ArcaFs { volume, container, case_sensitive, listings: Mutex::new((HashMap::new(), 0)) }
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
    fn follow(&self, dir: u64, link: &Inode, depth: u32) -> Option<Inode> {
        if depth > MAX_LINK_DEPTH {
            return None;
        }
        let target = self.volume.read_link(link.ino).ok()?;
        if target.starts_with('/') {
            return None;
        }
        let mut current = self.volume.inode(dir).ok()?;
        for part in target.split('/').filter(|p| !p.is_empty() && *p != ".") {
            if !current.is_dir() {
                return None;
            }
            if part == ".." {
                if current.ino != ROOT_INO {
                    current = self.volume.inode(current.parent_id).ok()?;
                }
                continue;
            }
            let children = self.volume.read_dir(current.ino).ok()?;
            let child = children.iter().find(|c| c.name == part)?;
            let inode = self.volume.inode(child.file_id).ok()?;
            current = if inode.is_symlink() {
                self.follow(current.ino, &inode, depth + 1)?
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
        let mut entries = Vec::new();
        let mut by_key = HashMap::new();
        for child in self.volume.read_dir(dir).map_err(map_error)? {
            // One damaged entry must not hide the rest of the folder.
            let Ok(mut inode) = self.volume.inode(child.file_id) else { continue };
            // The entry carries the name already.
            inode.name = None;
            let name = windows_name(&child.name);
            let entry = if inode.is_symlink() {
                match self.follow(dir, &inode, 0) {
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
        let mut cache = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        if cache.1 + listing.entries.len() > LISTING_CACHE_ENTRIES {
            cache.0.clear();
            cache.1 = 0;
        }
        cache.1 += listing.entries.len();
        cache.0.insert(dir, listing.clone());
        Ok(listing)
    }

    fn resolve(&self, path: &U16CStr) -> Result<Entry> {
        let path = path.to_string().map_err(|_| status(STATUS_OBJECT_NAME_NOT_FOUND))?;
        let root = self.volume.inode(ROOT_INO).map_err(map_error)?;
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
        let size = if inode.is_dir() { 0 } else { inode.size };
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

    fn read(&self, context: &Self::FileContext, buffer: &mut [u8], offset: u64) -> Result<u32> {
        let entry = &context.entry;
        if entry.inode.is_dir() {
            return Err(status(STATUS_FILE_IS_A_DIRECTORY));
        }
        if !entry.readable || offset >= entry.inode.size {
            return Err(status(STATUS_END_OF_FILE));
        }
        let mut done = 0;
        while done < buffer.len() {
            let n = self
                .volume
                .read_file(&entry.inode, offset + done as u64, &mut buffer[done..])
                .map_err(map_error)?;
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

    fn get_volume_info(&self, out: &mut VolumeInfo) -> Result<()> {
        let nx = self.container.superblock();
        let block = nx.block_size as u64;
        let total = nx.block_count.saturating_mul(block);
        let used = self.volume.superblock().alloc_count.saturating_mul(block);
        out.total_size = total;
        out.free_size = total.saturating_sub(used);
        out.set_volume_label(&self.volume.superblock().name);
        Ok(())
    }
}
