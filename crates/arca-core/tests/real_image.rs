//! Reads an APFS container written by macOS (see fixtures/README.md).

use arca_core::container::Container;
use arca_core::source::FileSource;
use arca_core::volume::{Volume, Xattr, ROOT_INO};
use arca_core::Error;

fn container() -> Container {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/dfvfs-apfs.raw");
    Container::open(Box::new(FileSource::open_read_only(path).unwrap())).unwrap()
}

fn read_all(volume: &Volume, ino: u64) -> Vec<u8> {
    let inode = volume.inode(ino).unwrap();
    let mut data = vec![0u8; inode.size as usize + 10];
    let n = volume.read_file(&inode, 0, &mut data).unwrap();
    data.truncate(n);
    data
}

#[test]
fn container_and_volume_are_recognised() {
    let c = container();
    assert_eq!(c.xid(), 4);
    let volumes = c.volumes().unwrap();
    assert_eq!(volumes.len(), 1);
    assert!(volumes[0].is_case_insensitive());
    assert!(!volumes[0].is_encrypted());
    assert!(volumes[0].check_readable().is_ok());
}

#[test]
fn root_directory_lists_what_macos_wrote() {
    let c = container();
    let v = Volume::open(&c, 0).unwrap();
    let mut names: Vec<String> =
        v.read_dir(ROOT_INO).unwrap().into_iter().map(|e| e.name).collect();
    names.sort();
    assert_eq!(names, [".fseventsd", "a_directory", "a_link", "passwords.txt"]);

    let root = v.inode(ROOT_INO).unwrap();
    assert!(root.is_dir());
    assert_eq!(root.name.as_deref(), Some("root"));
}

#[test]
fn files_symlinks_and_attributes_read_back() {
    let c = container();
    let v = Volume::open(&c, 0).unwrap();
    let find = |dir: u64, name: &str| {
        v.read_dir(dir).unwrap().into_iter().find(|e| e.name == name).unwrap().file_id
    };

    let passwords = find(ROOT_INO, "passwords.txt");
    let inode = v.inode(passwords).unwrap();
    assert!(inode.is_file());
    assert_eq!(inode.size, 116);
    let text = read_all(&v, passwords);
    assert_eq!(text.len(), 116);
    assert!(std::str::from_utf8(&text).is_ok());

    let link = find(ROOT_INO, "a_link");
    assert!(v.inode(link).unwrap().is_symlink());
    assert_eq!(v.read_link(link).unwrap(), "a_directory/another_file");

    let dir = find(ROOT_INO, "a_directory");
    assert_eq!(read_all(&v, find(dir, "another_file")).len(), 22);

    // An empty data fork with a 17-byte resource fork stored as a data stream.
    let forked = find(dir, "a_resourcefork");
    assert_eq!(v.inode(forked).unwrap().size, 0);
    let fork = v.xattr(forked, "com.apple.ResourceFork").unwrap().unwrap();
    assert!(matches!(fork, Xattr::Stream { size: 17, .. }));
    assert_eq!(v.read_xattr(&fork).unwrap().len(), 17);
}

#[test]
fn reads_at_any_offset_agree_with_a_whole_read() {
    let c = container();
    let v = Volume::open(&c, 0).unwrap();
    let ino =
        v.read_dir(ROOT_INO).unwrap().into_iter().find(|e| e.name == "passwords.txt").unwrap();
    let inode = v.inode(ino.file_id).unwrap();
    let whole = read_all(&v, inode.ino);
    for offset in [0usize, 1, 50, 115] {
        let mut buf = [0u8; 40];
        let n = v.read_file(&inode, offset as u64, &mut buf).unwrap();
        assert_eq!(&buf[..n], &whole[offset..(offset + 40).min(whole.len())]);
    }
    let mut buf = [0u8; 8];
    assert_eq!(v.read_file(&inode, 116, &mut buf).unwrap(), 0);
    assert_eq!(v.read_file(&inode, u64::MAX, &mut buf).unwrap(), 0);
}

#[test]
fn free_space_counts_agree_with_the_bitmaps() {
    let c = container();
    let sm = arca_core::spaceman::Spaceman::load(&c).unwrap();
    assert_eq!(sm.block_count, c.superblock().block_count);
    let check = sm.check(&c).unwrap();
    println!("{sm:?}\n{check:?}");
    assert_eq!(check.chunks, sm.chunk_count);
    assert_eq!(check.free_counted, sm.free_count);
    assert!(sm.free_count > 0 && sm.free_count < sm.block_count);
}

#[test]
fn missing_things_are_reported_not_invented() {
    let c = container();
    let v = Volume::open(&c, 0).unwrap();
    assert!(matches!(v.inode(999_999), Err(Error::NotFound(_))));
    assert!(v.read_dir(999_999).unwrap().is_empty());
    assert!(matches!(Volume::open(&c, 5), Err(Error::NotFound(_))));
}

/// Flipping any single byte of metadata must never produce silently wrong answers:
/// every outcome is either an error or the same listing as the intact image.
#[test]
fn corrupted_metadata_is_detected() {
    use arca_core::source::MemSource;

    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/dfvfs-apfs.raw");
    let original = std::fs::read(path).unwrap();
    let listing = |image: Vec<u8>| -> Result<Vec<(String, u64)>, Error> {
        let c = Container::open(Box::new(MemSource(image)))?;
        let v = Volume::open(&c, 0)?;
        let mut out = Vec::new();
        for e in v.read_dir(ROOT_INO)? {
            out.push((e.name, v.inode(e.file_id)?.size));
        }
        out.sort();
        Ok(out)
    };
    let good = listing(original.clone()).unwrap();

    // Sample positions across the whole image, deterministically.
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    for _ in 0..3000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let pos = (state % original.len() as u64) as usize;
        let mut image = original.clone();
        image[pos] ^= 0x40;
        if let Ok(got) = listing(image) {
            assert_eq!(got, good, "byte {pos} changed the listing without an error");
        }
    }
}
