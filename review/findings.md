# Arca review — findings

Reviewed: every file under `crates/arca-core/src`, `crates/arca-inspect/src` and
`crates/arca-core/tests`, against `docs/apfs-read-spec.md` and
`docs/apfs-compression-unicode.md`. The crates changed while I was reviewing
(`alloc_count`, `readall`, the new `arca-mount`); line numbers below are those of
the files as of 30 Dec 21:55.

Nothing under `crates/`, `docs/` or `scripts/` was modified. No disk or `\\.\`
device was opened.

## How to reproduce

Everything is in `review/repro` (a standalone crate, not a workspace member).
Each `fN_…` test asserts the behaviour the reader should have, so **a failing
test is a reproduced bug** and becomes a regression test once fixed.

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
cd review\repro
cargo test --offline --test hostile                       # 10 fail, 3 pass, 1 ignored
cargo test --offline --test hostile f6_xattr_stream_size -- --ignored   # aborts the process
cargo test --offline --test fuzz -- --nocapture --test-threads=1
# multi-level tree from a real image:
$env:ARCA_IMAGE = "..\..\imagenes\arca-prueba-1.dmg"; $env:FUZZ_PER_DIR = "25"; $env:FUZZ_CASES = "200000"
cargo test --offline --test fuzz fuzz_real -- --nocapture
# images for the arca-inspect findings:
cargo run --offline --example make_images -- ..\out
```

`review/repro/src/lib.rs` builds hostile images by replacing the fixture's volume
object map and file-system tree with nodes it writes itself, all with correct
Fletcher-64 checksums. A hostile disk has correct checksums; the checksum only
protects against accidental damage.

---

## Confirmed bugs (most severe first)

### F4. `read_file` never returns: `read_stream` makes no progress — hang

- **Where:** `volume.rs:527-531` (`read_stream`, hole branch) with
  `btree.rs:257-263` (`seek_ge`).
- **What:** the hole branch assumes `extent_after(id, pos)` returns an extent that
  starts after `pos`. `seek_ge` only guarantees that for the entry the binary
  search looked at. When the search ends on the last entry of a leaf it calls
  `cursor.advance()` and returns the first entry of the next leaf without
  comparing its key. If that entry starts exactly at `pos`, then
  `run = left.min(hole_end - pos) = 0`, `done += 0`, and the `while done < total`
  loop spins forever.
- **Input:** a two-leaf fs tree whose index key for the second leaf is larger than
  that leaf's real first key. Leaf A: extent of stream 16 at 0. Leaf B: extent of
  stream 16 at 4096. Index key for B: extent at 0x100000. Read at offset 4096.
- **Reproduced:** yes — `f4_read_stream_never_terminates_on_inconsistent_index`
  (does not return within 10 s). In `arca-mount` this pins a WinFsp worker thread
  at 100 % CPU forever.
- **Fix:** in `read_stream`, treat `start <= pos` from `extent_after` as
  `Error::Corrupt`, and assert progress (`run > 0`) before the copy. Better, make
  `seek_ge` re-check the comparator on the entry it lands on after `advance` and
  return `Corrupt` when it is not `Greater`/`Equal`.

### F3. `read_file` panics: `hole_end - pos` underflows

- **Where:** `volume.rs:531`.
- **What:** same cause as F4, with the unexpected extent starting *before* `pos`.
- **Input:** as F4 but leaf B's extent starts at 0.
- **Reproduced:** yes — `f3_read_stream_underflow_on_inconsistent_index`:
  `panicked at crates\arca-core\src\volume.rs:531:31: attempt to subtract with overflow`.
- **Fix:** same as F4 (`checked_sub` → `Corrupt`).

### F6. Extended-attribute stream size drives an allocation — process abort / memory exhaustion

- **Where:** `volume.rs:426` (`read_xattr`: `vec![0u8; len]`, `len` = the
  attribute's `dstream.size` from disk). Reached from `Volume::inode()`
  (`compression_header`, `decmpfs.rs:88-93`) for **any inode with `UF_COMPRESSED`**
  whose `com.apple.decmpfs` attribute is stored as a stream, and again from every
  `read_file` on it (`decmpfs.rs:133`).
- **Input:** inode with `bsd_flags = 0x20`, xattr `com.apple.decmpfs` with flags
  `XATTR_DATA_STREAM` and size 2^46.
- **Reproduced:** yes.
  - `f6_xattr_stream_size_drives_allocation` (ignored by default):
    `memory allocation of 70368744177664 bytes failed`, exit 0xC0000409. This is
    an abort, not a panic: `catch_unwind` cannot stop it, so merely listing the
    folder that holds such a file kills the mounted drive.
  - `f6_xattr_stream_512mib_…`: with a 512 MiB size and one real block holding a
    valid header, `inode()` returns `Ok(size 5)` after allocating and zero-filling
    512 MiB (≈100 ms), and **each** `read_file` call does it again.
- **Fix:** the docs already give the rule (compression notes A.1: valid decmpfs
  xattr size is 16..=3802 bytes). Refuse a decmpfs attribute outside that range
  before reading it. In `read_xattr`, cap the size (for example 16 MiB, or make
  the caller pass a limit) and return `Unsupported`/`Corrupt` above it. For the
  header, read only the first 16 bytes of a stream attribute.

### F1. `nx_block_count` of the chosen checkpoint is never validated — panics on every data read

- **Where:** `container.rs:216` (`read_data`: `self.superblock.block_count * block_size`),
  `container.rs:243` (`read_block`: `paddr * block_size`), root cause in
  `latest_checkpoint` (`container.rs:293-304`): only block 0's `block_count` is
  checked against the source (`:178-187`); a candidate superblock must match
  block 0 in uuid, block size and descriptor area, but not in `block_count`.
- **Input:** the fixture with offset 40 of the newest checkpoint superblock set to
  2^62 and the block re-sealed.
- **Reproduced:** yes, three ways.
  - `f1_checkpoint_block_count_overflow_in_read_data`:
    `container.rs:216:32: attempt to multiply with overflow` on the first file read.
  - `f1_checkpoint_block_count_overflow_in_read_block`: `container.rs:243:28`.
  - Both fuzzers find it on their own (118 of 400 000 cases on the fixture, 13 of
    200 000 on `arca-prueba-1.dmg`); it is the only panic they find.
  - Release `arca-inspect info` on the same image: panic at `main.rs:119:49`.
- **Fix:** in `latest_checkpoint`, reject a candidate whose
  `block_count.checked_mul(block_size)` is `None` or exceeds `source.size()`
  (and, for a device of unknown size, whose `block_count` differs from what the
  partition allows). Use `checked_mul` at `:216` and `:243` regardless.

### F5. B-tree children may be shared and keys need not ascend — 3 blocks list as 500 000 entries

- **Where:** `btree.rs:177-195` (`load_child`) and `Cursor::advance` (`:164-174`).
- **What:** levels must decrease, so there are no cycles (checked, see below), but
  nothing stops many index entries from naming the same child and nothing checks
  that keys ascend within a node or across nodes. The tree is then a DAG and an
  in-order walk visits `fan-out ^ depth` entries. Spec 5.4 asks to "count visited
  nodes against `bt_node_count`"; that is not implemented.
- **Input:** root (level 2) with 100 entries all pointing at node X; X (level 1)
  with 100 entries all pointing at leaf Y; Y with 50 directory records.
- **Reproduced:** yes — `f5_btree_dag_amplification`: `read_dir` returns
  `Ok` with 500 000 entries from 3 blocks. Each extra level multiplies by ~100 and
  16 levels are allowed, so a few more blocks make `read_dir` (and `arca-mount`'s
  `listing`) run and allocate without bound.
- **Fix:** in `Node::entry` callers or in `advance`/`search_le`, require each key
  to compare greater than the previous one returned (the comparator for a full
  key order is needed: spec 7.2), and require a child's first key to equal its
  index key. Cheaper stop-gap: bound the number of nodes a single cursor may load
  by `bt_node_count` from the root's `btree_info`, and cap `read_dir`.

### F2. GPT partition length overflows — panic

- **Where:** `gpt.rs:80`, `(last - first + 1)`.
- **Input:** a GPT (valid CRCs) with an APFS entry `first_lba = 0`,
  `last_lba = u64::MAX`.
- **Reproduced:** yes — `f2_gpt_partition_length_overflow`:
  `gpt.rs:80:19: attempt to add with overflow`.
- **Fix:** `(last - first).checked_add(1).and_then(|n| n.checked_mul(sector))`.

### F7. An object found through an object map is accepted with any transaction id

- **Where:** `omap.rs:90` returns `OmapEntry.xid`; no caller uses it
  (`btree.rs:182-189` `load_child`, `volume.rs:179-183` `volumes`,
  `volume.rs:289-294` `Volume::open`). Spec 4.3: "The object read at `ov_paddr`
  must have `o_oid == oid` and `o_xid == K.xid`."
- **Why it matters:** it is the only check that catches a block that was freed and
  rewritten after the checkpoint in use, which is exactly the situation after
  `latest_checkpoint` falls back to an older checkpoint. The oid check alone does
  not catch a newer version of the same object.
- **Input:** fs-tree root whose header xid is 104 at checkpoint xid 4.
- **Reproduced:** yes — `f7_object_xid_is_not_checked_against_the_object_map`:
  `Volume::open` succeeds.
- **Fix:** after every omap lookup compare the object's header xid with
  `entry.xid`, and reject any object with xid greater than the checkpoint's. Also
  check `o_subtype` of child nodes (fs tree: 0xE, omap tree: 0xB); today a child of
  one tree may be a node of another.

### F8. A child with no key ≤ target makes the search answer "not in the tree"

- **Where:** `btree.rs:235-237` (`if lo == 0 { return Ok(None) }` at any level) and
  `seek_ge`'s `None` branch (`:265-272`), which then restarts from the leftmost
  leaf of the whole tree.
- **What:** when an index key is lower than its child's real first key, a lookup
  whose target falls between the two gets `None`. `scan` then looks at the first
  record of the tree, sees another object, and reports nothing; `extent_at_or_before`
  reports no extent, so `read_stream` returns **zeros** for data that exists.
- **Input:** index keys (inode 2), (inode 5); second leaf really starts at inode 16.
  `inode(16)`.
- **Reproduced:** yes — `f8_stale_index_key_hides_existing_records`:
  `not found: inode 16` although the record is there.
- **Severity note:** I do not know whether macOS ever leaves an index key lower
  than the child's first key; the spec (5.4) says the index key is the child's
  smallest key, and the three real images verify cleanly. On a consistent tree
  this cannot happen. It is listed because the outcome is a silent wrong answer
  rather than an error.
- **Fix:** `lo == 0` below the root is an inconsistency: return `Corrupt`, or step
  back to the previous entry of the parent (what a tolerant reader would do).

### F9. Dataless package size is not masked to 40 bits

- **Where:** `decmpfs.rs:99` / `volume.rs:348`.
- **What:** compression notes A.1: for type `0x80000002` the size field is "low 40
  bits size, next 24 bits root child count"; for a dataless *directory* it is a
  child count. The code reports the whole u64 as the file size.
- **Reproduced:** yes against the document — `f9_dataless_package_size_is_40_bits`:
  size 7 696 581 395 432 instead of 1000. Not checked against a real dataless
  package (none in the images).
- **Fix:** mask with `(1 << 40) - 1` for `TYPE_DATALESS_PACKAGE`; do not use the
  field as a byte size for directories.

### arca-inspect (the CLI)

Reproduced with the release build on images from `examples/make_images.rs`.

- **C1. Directory that contains itself.** `walk` (`main.rs:191-201`) recurses
  without a visited set: `verify` and `check` die with
  `thread 'main' has overflowed its stack` (exit 0xC00000FD / 0xC0000409). `scan`
  (`:301`) and `readall` (`:384`) use a stack of pending folders and loop forever
  (`scan cycle.raw` still running after 8 s, path growing by `/loop` each turn).
  Fix: keep a `HashSet` of visited directory inodes; a directory seen twice is an
  error. The same guard is worth having in anything that walks a tree
  (`arca-mount` resolves lazily and is not affected).
- **C2. `bytes += inode.size`** (`main.rs:311`, also `:318-319`, `:402`): two files
  of 2^63 bytes → `main.rs:311:29: attempt to add with overflow`. Use
  `saturating_add`.
- **C3. `sb.block_count * sb.block_size`** (`main.rs:119`): panics on the F1 image.
- **C4 (not run).** `scan` counts a file as compressed whenever it has a
  `com.apple.decmpfs` attribute (`main.rs:309`), without looking at
  `UF_COMPRESSED`. The compression notes (A.1, rule 1) say such attributes exist
  on uncompressed files and must be ignored; the totals are then off.

---

## Suspicions (not reproduced, or not provable from here)

1. **Cloud placeholders that are not flagged `UF_COMPRESSED`.** Offline detection
   is only `UF_COMPRESSED` + decmpfs type `0x8000000x` (`volume.rs:346-352`).
   `SF_DATALESS` (0x40000000, spec 9.3) is never looked at. If macOS marks a
   dataless file with `SF_DATALESS` and the decmpfs attribute but without
   `UF_COMPRESSED`, Arca shows it as an ordinary empty or zero-filled file — a
   silent wrong answer on exactly the Google Drive files the user cares about.
   The 2 TB disk has 2634 type-`0x80000001` files; counting inodes with
   `SF_DATALESS` set and `UF_COMPRESSED` clear in `scan` would settle it. I did
   not touch the disk.
2. **Type 10 resource-fork container.** `decmpfs.rs:149` always uses the offset
   table. Spec 10.5(c) and the compression notes A.4 say to keep a run-time sniff
   for the zlib-style wrapper until a real type-10 file is seen. With the wrapper
   the current code would almost always fail with "chunk table entry out of
   range" rather than return wrong bytes (the big-endian fields read as huge
   little-endian offsets), but that is by luck, not by check.
3. **Chunk cache lock held across I/O and decoding** (`decmpfs.rs:195-210`). Not a
   deadlock (lock order is always chunk cache → block cache), but (a) it
   serialises every compressed read on the volume behind one disk read, and (b) a
   panic anywhere under it (F1, F3 today) poisons the mutex, after which every
   compressed read panics at `lock().unwrap()`. Same pattern for the block cache
   (`container.rs:249, 257`), though nothing can panic while that one is held.
   Decode outside the lock, and use `unwrap_or_else(|e| e.into_inner())`.
   Whether a panic inside a WinFsp callback unwinds safely or aborts depends on
   `winfsp-rs`; I did not check.
4. **Checkpoint scan cost is set by the disk.** `container.rs:284` reads
   `xp_desc_blocks` blocks (up to 2^31-1, bounded only by the container size) and
   keeps every superblock found. A hostile 2 TB disk can make `open` read most of
   the disk. Real descriptor areas are a few hundred blocks; cap it.
5. **Block cache size is in blocks, not bytes** (`container.rs:137`): 8192 × 64 KiB
   = 512 MiB on a 64 KiB-block container. `cache.clear()` on overflow also drops
   the root nodes.
6. **`Container::volumes()` fails as a whole** when one volume superblock is
   unreadable (`volume.rs:172-188`), so one damaged volume hides the others, and
   `Volume::open` calls it.
7. **`AlignedSource` rounds the end up** (`source.rs:71-75`). If a partition is not
   4096-aligned on a 512-byte-sector disk and ends at the end of the disk, the
   last read is rounded past the end and fails. Unusual layout; not tested.
8. **GPT:** only the primary header is used; a damaged primary is an error even
   when the backup is fine (spec 11.6). Not a correctness bug.
9. **`read_dir` fails as a whole** on one bad name (`volume.rs:357-386`), and
   directory keys are not checked for exact length (spec 8.4).

### Outside the requested scope: `crates/arca-mount` (read once, not tested)

- Every core panic above happens inside a WinFsp callback there, and
  `self.listings.lock().unwrap()` (`fs.rs:149, 170`) turns one panic into a panic
  on every later call.
- `listing()` holds whole directories in memory (F5 applies).
- Lookup key is `name.to_lowercase()` (`fs.rs:107-113`). APFS compares
  case-folded *and* normalization-insensitively; a name typed in NFC will not
  find an entry stored in NFD. Names taken from a listing round-trip fine.

---

## Checked and found correct

- **B-tree geometry** (`Node::parse`, `Node::entry`): every offset is bounded
  before use; root nodes subtract the 40-byte info; fixed and variable TOC entry
  sizes; `nkeys × entry_size ≤ toc_len`; no arithmetic can overflow (all operands
  are u16 widened to usize). 600 000 re-sealed mutations of real nodes found no
  panic in it.
- **No cycles, bounded depth:** `child.level + 1 == parent.level`, child not root,
  `nkeys > 0`, level ≤ 16 (`ok_btree_cycles_are_refused` passes). `advance`
  terminates on any finite tree (but see F5 for how large "finite" can be).
- **Binary search / `search_le` / `seek_ge`** on a consistent tree; the comparator
  conventions of `scan` (Equal → Greater), `extent_at_or_before` and
  `extent_after`; behaviour across leaf boundaries. Confirmed on real multi-level
  trees: release `arca-inspect verify` → `arca-prueba-1.dmg` 2013 files identical,
  `check` 2018/2018, `arca-prueba-3.dmg` 28 files identical (22 compressed).
- **Object-map lookup** matches spec 4.3 (greatest key ≤ (oid, xid), oid equality,
  DELETED, size) except for F7.
- **Checkpoint selection** matches spec 3.3 steps 1-6c, including ring wrap, the
  LAST flag only on the last map, and fallback; except F1 and suspicion 4.
- **Inode fixed fields and xfields** (offsets, 8-byte padding, bounds), **hashed
  vs unhashed directory keys** (10-bit length mask, flags 0x1|0x8), **xattr**
  embedded/stream (48 bytes), **symlink target**, **extent** parsing (length mask,
  block multiple, `start + len` overflow), holes and sparse ranges on a
  consistent tree, clamping to the stream size.
- **decmpfs:** header, inline types 1/7/9, chunk table bounds, the 0x06 stored
  marker, exact-length requirement, last short chunk, cache keying.
  `compressed_file_reads_back_at_every_boundary` passes; 40 000 mutations of the
  header, table and chunks found no panic and no over-long read.
- **`lzvn-core` 0.1.3:** read in full; no indexing that is not bounds-checked
  first; 2 000 000 random and mutated streams, no panic.
- **Fletcher-64**, **`SubSource`**, **`MemSource`**, **`FileSource`** range checks;
  `AlignedSource` arithmetic for aligned, unaligned and overflowing requests.
- **Windows raw disk path:** opened read-only with the default share mode; all
  reads go through `AlignedSource(4096)`, which satisfies both 512 and 4Kn
  sector rules; `seek_read` carries its own offset so concurrent reads on one
  handle are safe; size `u64::MAX` is handled by `SubSource` for partitions.
- **GPT:** CRCs, entry count/size limits, both sector sizes; except F2.
- **SHA-256** in arca-inspect.

## Test coverage note

`corrupted_metadata_is_detected` flips single bytes without re-sealing. About 95 %
of its 3000 positions land in file data or free space, and the rest are stopped by
the checksum, so it never reaches a parser. `review/repro/tests/fuzz.rs` re-seals
and restricts itself to the blocks the reader visits; it is worth adopting.

## Not done

- No fuzzing of trees deeper than two levels beyond the hand-built cases; F3/F4/F5/F8
  were found by reading, and random mutation does not find them.
- 64 KiB block-size containers, case-sensitive volumes and unhashed directory
  keys were only read, not run (`repro` assumes 4096).
- `arca-prueba-2.dmg` was not run.
- `crates/arca-mount` (`eject.rs`, `build.rs`) and `scripts/` were not reviewed.
- Nothing was run against a physical disk.
