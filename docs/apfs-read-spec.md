# APFS read-only implementation specification

Scope: everything a **read-only** APFS reader needs (container → volume → files), for a Rust core that
reads disk images of GPT-partitioned external SSDs formatted by recent macOS.

## 0. Sources, tags and how to read this document

Every fact carries one of these tags:

| Tag | Meaning |
|---|---|
| `[PDF p.N]` | Apple, *Apple File System Reference*, revision 2020-06-22, 181 pages, https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf. `N` is the printed page number. |
| `[LRW file]` | linux-apfs-rw (kernel module, GPL-2.0-only), `master`, https://github.com/linux-apfs/linux-apfs-rw — e.g. `[LRW apfs_raw.h]`. |
| `[CK file]` | apfsprogs `apfsck` (GPL-2.0-only), `master`, https://github.com/linux-apfs/apfsprogs/tree/master/apfsck. |
| `[FUSE file]` | apfs-fuse (GPL-2.0-or-later), `master`, https://github.com/sgan81/apfs-fuse. |
| `[YAL]` | libfsapfs format notes (GFDL), https://github.com/libyal/libfsapfs/blob/main/documentation/Apple%20File%20System%20(APFS).asciidoc. |
| `[XNU decmpfs.h]` | Apple open source, https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/decmpfs.h. |
| `[EL]` | eclecticlight.co articles (URLs given inline). |
| `[SAMPLE]` | Checked by me against real images: dfVFS test data `apfs.raw` (macOS 12, APFS 1933.61.1) and `apfs_encrypted.dmg` (macOS 10.14, APFS 945.200.129), https://github.com/log2timeline/dfvfs/tree/main/test_data (Apache-2.0). A throw-away stdlib-Python parser written from this spec decoded them; see §13. |
| `[inferred]` | My conclusion or recommendation; not stated by a source. |
| `[memory]` | From general knowledge, **not re-verified in this research pass**. Verify before relying on it. |

Licence note: the GPL sources were read to cross-check facts. On-disk layouts and constants are facts, but
**do not copy code or tables** (e.g. the Unicode tables of `unicode.c`) from them into a differently-licensed
product. Apple's field names are used here because the PDF publishes them.

Conventions `[PDF p.7-9]`:

- All integers are **little-endian**. All structures are packed as listed (offsets are given explicitly).
- `paddr_t` = `i64` physical block number (unit: container blocks, relative to the start of the container/partition).
- `prange_t` = `{ paddr_t pr_start_paddr; u64 pr_block_count }` (16 bytes).
- `oid_t` = `u64`, `xid_t` = `u64`, `uuid_t` = 16 raw bytes.
- "Block" always means a container block of `nx_block_size` bytes.

Conflicts between sources are marked **CONFLICT**. Section 11 collects them.

---

## 1. Objects

### 1.1 `obj_phys_t` — 32 bytes, at the start of every object with a header `[PDF p.10-11]` `[SAMPLE]`

| Off | Size | Type | Field | Notes |
|---|---|---|---|---|
| 0x00 | 8 | u8[8] | `o_cksum` | Fletcher-64, §1.4. `MAX_CKSUM_SIZE` = 8 |
| 0x08 | 8 | u64 | `o_oid` | object identifier |
| 0x10 | 8 | u64 | `o_xid` | transaction that last wrote this object |
| 0x18 | 4 | u32 | `o_type` | low 16 bits = type, high 16 bits = flags |
| 0x1C | 4 | u32 | `o_subtype` | for B-trees: the type of content (e.g. `OMAP`, `FSTREE`); else 0 |

Constants `[PDF p.12-14]`: `OID_NX_SUPERBLOCK` = 1, `OID_INVALID` = 0, `OID_RESERVED_COUNT` = 1024.
xid 0 is never valid on disk. `OBJECT_TYPE_MASK` = 0x0000ffff, `OBJECT_TYPE_FLAGS_MASK` = 0xffff0000,
`OBJ_STORAGETYPE_MASK` = 0xc0000000, `OBJECT_TYPE_FLAGS_DEFINED_MASK` = 0xf8000000.

### 1.2 Storage classes (how an oid is resolved) `[PDF p.10-13, 20-21]`

| Flag (in `o_type`) | Value | Resolution |
|---|---|---|
| `OBJ_VIRTUAL` | 0x00000000 | oid → look up `(oid, xid)` in an object map (§4) → physical block |
| `OBJ_EPHEMERAL` | 0x80000000 | oid → look up in the checkpoint map of the chosen checkpoint (§3) → block in checkpoint data area |
| `OBJ_PHYSICAL` | 0x40000000 | oid **is** the physical block number |
| `OBJ_NOHEADER` | 0x20000000 | object has no `obj_phys_t` (zeroed header area); cannot be checksum-verified |
| `OBJ_ENCRYPTED` | 0x10000000 | object is encrypted |
| `OBJ_NONPERSISTENT` | 0x08000000 | never on disk |

Both `OBJ_EPHEMERAL|OBJ_PHYSICAL` set is invalid `[PDF p.20]`.

### 1.3 Object types (low 16 bits of `o_type`, also used in `o_subtype`) `[PDF p.14-19]`

| Value | Name | | Value | Name |
|---|---|---|---|---|
| 0x00 | INVALID | | 0x11 | NX_REAPER |
| 0x01 | NX_SUPERBLOCK | | 0x12 | NX_REAP_LIST |
| 0x02 | BTREE (root node) | | 0x13 | OMAP_SNAPSHOT |
| 0x03 | BTREE_NODE (non-root node) | | 0x14 | EFI_JUMPSTART |
| 0x05 | SPACEMAN | | 0x15 | FUSION_MIDDLE_TREE |
| 0x06 | SPACEMAN_CAB | | 0x16 | NX_FUSION_WBC |
| 0x07 | SPACEMAN_CIB | | 0x17 | NX_FUSION_WBC_LIST |
| 0x08 | SPACEMAN_BITMAP | | 0x18 | ER_STATE |
| 0x09 | SPACEMAN_FREE_QUEUE | | 0x19 | GBITMAP |
| 0x0a | EXTENT_LIST_TREE | | 0x1a | GBITMAP_TREE |
| 0x0b | OMAP | | 0x1b | GBITMAP_BLOCK |
| 0x0c | CHECKPOINT_MAP | | 0x1c | ER_RECOVERY_BLOCK |
| 0x0d | FS (volume superblock) | | 0x1d | SNAP_META_EXT |
| 0x0e | FSTREE | | 0x1e | INTEGRITY_META |
| 0x0f | BLOCKREFTREE | | 0x1f | FEXT_TREE |
| 0x10 | SNAPMETATREE | | 0x20 | RESERVED_20 |

Also: TEST = 0xff; CONTAINER_KEYBAG = `'keys'`, VOLUME_KEYBAG = `'recs'`, MEDIA_KEYBAG = `'mkey'` (four-char codes).

Observed full `o_type` values `[SAMPLE]`: NX superblock 0x80000001; checkpoint map 0x4000000c; container/volume
omap 0x4000000b; omap tree root 0x40000002 subtype 0x0b; volume superblock 0x0000000d; fs-tree root 0x00000002
subtype 0x0e; spaceman 0x80000005; reaper 0x80000011.

### 1.4 Fletcher-64 checksum `[LRW object.c]` `[YAL]` `[SAMPLE]`

The PDF only says the checksum is "Fletcher 64" `[PDF p.11]`; the exact variant comes from the implementations
and was verified on real blocks.

Input: the whole object **except its first 8 bytes**, i.e. bytes `[8, size)`, as a sequence of little-endian
`u32` words. `size` is the object size (one block for almost everything; a multiple of the block size for
multi-block objects, taken from `ov_size` / `cpm_size`).

```text
sum1 = 0u64; sum2 = 0u64
for each LE u32 word w in data[8..size]:
    sum1 = sum1 + w          // plain u64 additions; no modulo needed inside the loop for objects up to
    sum2 = sum2 + sum1       // a few MiB (worst case sum2 < 2^32 * n^2/2). Reducing mod 0xFFFFFFFF per
                             // step, or every N steps, gives the same result.
c1 = 0xFFFFFFFF - ((sum1 + sum2) mod 0xFFFFFFFF)
c2 = 0xFFFFFFFF - ((sum1 + c1)   mod 0xFFFFFFFF)
checksum = (c2 << 32) | c1          // u64
valid  <=>  checksum == LE u64 at offset 0 (o_cksum)
```

Modulus is `0xFFFFFFFF` (2^32 − 1), not 2^32.

Test vectors:

| Input | Expected `o_cksum` as u64 | Bytes on disk (LE) | Origin |
|---|---|---|---|
| 4096-byte block, `byte[i] = i & 0xFF` (checksum over bytes 8..4095) | `0x7a7794798d927784` | `84 77 92 8d 79 94 77 7a` | computed with the algorithm above `[inferred]` — self-consistency only |
| 4096-byte block, `byte[i] = (7*i + 3) & 0xFF` | `0x5693ee3ff7a83be8` | `e8 3b a8 f7 3f ee 93 56` | same |
| 4096 zero bytes | `0xffffffffffffffff` | `ff × 8` | same. Note: an all-zero block therefore does **not** verify (its stored value is 0) — good. |
| Block 0 of dfVFS `apfs.raw` (SHA-256 of the 4096-byte block `25b17cbad3710e2a18f7446eb5d23123be40b8af0e789a75d1281ff9db288ad2`; whole file SHA-256 `E3E3ADCB…A91A3F29`) | `0xac2629555d0c7a05` | `05 7a 0c 5d 55 29 26 ac` | stored value on disk == computed `[SAMPLE]` — the real proof |
| Block 0 of the APFS partition (offset 0x5000) of dfVFS `apfs_encrypted.dmg` | `0x50a5945450cdbbac` | `ac bb cd 50 54 94 a5 50` | `[SAMPLE]` |

Every one of ~40 objects read from the two samples verified with this algorithm `[SAMPLE]`. No Apple-published test
vector exists as far as I could find.

Validation of any object read `[inferred from LRW/CK practice]`:
1. checksum matches (unless NOHEADER);
2. `o_type & OBJECT_TYPE_MASK` and storage class are what the referrer expects; `o_subtype` as expected;
3. physical: `o_oid` == block number; virtual/ephemeral: `o_oid` == requested oid;
4. `o_xid` ≤ xid of the checkpoint in use (for virtual objects it equals the xid of the omap key that was matched `[CK object.c]`).

---

## 2. Container superblock `nx_superblock_t`

### 2.1 Layout `[PDF p.27-35]`, offsets `[LRW apfs_raw.h]`, spot-checked `[SAMPLE]`

Total defined size 0x580 (1408) bytes; lives in one block.

| Off | Size | Type | Field | Notes |
|---|---|---|---|---|
| 0x000 | 32 | obj_phys_t | `nx_o` | oid = 1, type 0x80000001 |
| 0x020 | 4 | u32 | `nx_magic` | `NX_MAGIC` = `'BSXN'` = 0x4253584E; **bytes on disk `4E 58 53 42` = "NXSB"** |
| 0x024 | 4 | u32 | `nx_block_size` | §2.3 |
| 0x028 | 8 | u64 | `nx_block_count` | |
| 0x030 | 8 | u64 | `nx_features` | §2.2 |
| 0x038 | 8 | u64 | `nx_readonly_compatible_features` | |
| 0x040 | 8 | u64 | `nx_incompatible_features` | |
| 0x048 | 16 | uuid | `nx_uuid` | |
| 0x058 | 8 | u64 | `nx_next_oid` | |
| 0x060 | 8 | u64 | `nx_next_xid` | == `nx_o.o_xid + 1` in a clean checkpoint `[CK super.c]` `[SAMPLE]` |
| 0x068 | 4 | u32 | `nx_xp_desc_blocks` | bit 31 = "non-contiguous" flag, low 31 bits = count (§3.1) |
| 0x06C | 4 | u32 | `nx_xp_data_blocks` | same encoding |
| 0x070 | 8 | i64 | `nx_xp_desc_base` | first block of checkpoint descriptor area (or B-tree oid if flag set) |
| 0x078 | 8 | i64 | `nx_xp_data_base` | first block of checkpoint data area (or B-tree oid) |
| 0x080 | 4 | u32 | `nx_xp_desc_next` | next index to be used |
| 0x084 | 4 | u32 | `nx_xp_data_next` | |
| 0x088 | 4 | u32 | `nx_xp_desc_index` | index (within desc area) of first block of this checkpoint |
| 0x08C | 4 | u32 | `nx_xp_desc_len` | blocks used by this checkpoint in desc area (maps + superblock) |
| 0x090 | 4 | u32 | `nx_xp_data_index` | |
| 0x094 | 4 | u32 | `nx_xp_data_len` | |
| 0x098 | 8 | u64 | `nx_spaceman_oid` | ephemeral |
| 0x0A0 | 8 | u64 | `nx_omap_oid` | **physical** — container object map (§4) |
| 0x0A8 | 8 | u64 | `nx_reaper_oid` | ephemeral |
| 0x0B0 | 4 | u32 | `nx_test_type` | |
| 0x0B4 | 4 | u32 | `nx_max_file_systems` | ≤ 100; = ceil(container size / 512 MiB) `[PDF p.32]` |
| 0x0B8 | 800 | u64[100] | `nx_fs_oid[NX_MAX_FILE_SYSTEMS]` | **virtual** oids of volume superblocks; 0 = unused slot |
| 0x3D8 | 256 | u64[32] | `nx_counters[NX_NUM_COUNTERS]` | [0] = `NX_CNTR_OBJ_CKSUM_SET`, [1] = `NX_CNTR_OBJ_CKSUM_FAIL` |
| 0x4D8 | 16 | prange | `nx_blocked_out_prange` | |
| 0x4E8 | 8 | u64 | `nx_evict_mapping_tree_oid` | |
| 0x4F0 | 8 | u64 | `nx_flags` | §2.2 |
| 0x4F8 | 8 | i64 | `nx_efi_jumpstart` | physical block of `nx_efi_jumpstart_t`, or 0 |
| 0x500 | 16 | uuid | `nx_fusion_uuid` | |
| 0x510 | 16 | prange | `nx_keylocker` | container keybag location; {0,0} if none |
| 0x520 | 32 | u64[4] | `nx_ephemeral_info[NX_EPH_INFO_COUNT]` | |
| 0x540 | 8 | u64 | `nx_test_oid` | |
| 0x548 | 8 | u64 | `nx_fusion_mt_oid` | |
| 0x550 | 8 | u64 | `nx_fusion_wbc_oid` | |
| 0x558 | 16 | prange | `nx_fusion_wbc` | |
| 0x568 | 8 | u64 | `nx_newest_mounted_version` | packed version; `apfs.raw`: 1933061001000000 = 1933.61.1 `[SAMPLE]` |
| 0x570 | 16 | prange | `nx_mkb_locker` | media keybag |

Constants `[PDF p.35-36]`: `NX_MAX_FILE_SYSTEMS` 100, `NX_EPH_INFO_COUNT` 4, `NX_EPH_MIN_BLOCK_COUNT` 8,
`NX_MAX_FILE_SYSTEM_EPH_STRUCTS` 4, `NX_TX_MIN_CHECKPOINT_COUNT` 4, `NX_EPH_INFO_VERSION_1` 1, `NX_NUM_COUNTERS` 32.

**CONFLICT (PDF internal):** `[PDF p.32]` describes the objects named by `nx_fs_oid` as B-trees; they are volume
superblocks (`apfs_superblock_t`, type `OBJECT_TYPE_FS`, virtual, resolved through the container omap)
`[PDF p.26 mount procedure]` `[LRW super.c]` `[SAMPLE]`.

### 2.2 Container flags and features `[PDF p.36-39]`

`nx_flags`: `NX_RESERVED_1` 0x1, `NX_RESERVED_2` 0x2, `NX_CRYPTO_SW` 0x4 (software crypto; set on the encrypted sample `[SAMPLE]`).

`nx_features` (optional): `NX_FEATURE_DEFRAG` 0x1, `NX_FEATURE_LCFD` 0x2. Supported mask 0x3.

`nx_readonly_compatible_features`: none defined (mask 0).

`nx_incompatible_features`: `NX_INCOMPAT_VERSION1` 0x1 (pre-release format), `NX_INCOMPAT_VERSION2` 0x2 (the
released format; both samples have exactly 0x2 `[SAMPLE]`), `NX_INCOMPAT_FUSION` 0x100. Supported mask = 0x102.

Rules `[PDF p.29]`: unknown optional feature → ignore; unknown read-only-compatible feature → may mount read-only
only; unknown incompatible feature → must not mount.

Reader policy `[inferred]`: require `VERSION2`; refuse `VERSION1`; refuse `FUSION` (second device needed; block
addresses with bit `APFS_FUSION_TIER2_DEVICE_BYTE_ADDR` = 0x4000000000000000 refer to the tier-2 device
`[PDF p.170-171]`); refuse any other incompat bit.

### 2.3 Block size and block 0 `[PDF p.8, 27, 39]`

- `NX_MINIMUM_BLOCK_SIZE` 4096, `NX_DEFAULT_BLOCK_SIZE` 4096, `NX_MAXIMUM_BLOCK_SIZE` 65536,
  `NX_MINIMUM_CONTAINER_SIZE` 1048576.
- Block 0 of the container holds a **copy** of the container superblock. Read 4096 bytes at container offset 0,
  check `nx_magic`, read `nx_block_size`, then re-read block 0 with the real size `[LRW super.c]`.
- Accept `nx_block_size` only if it is a power of two in [4096, 65536] `[inferred; CK super.c insists on exactly 4096]`.
  Every Mac-formatted disk I know of uses 4096 `[memory]`.
- The block-0 copy is only used to **locate the checkpoint descriptor area**; it may be stale. Its
  `nx_xp_desc_next/index/len` and `nx_xp_data_next/index/len` are not meaningful for choosing a checkpoint
  `[PDF p.8, 31]`. A bad checksum on block 0 is only a warning in `[LRW super.c]` — but then the base/size fields
  are untrusted; `[inferred]` in that case you may still scan, but sanity-check every field against the device size.
- In a clean unmount state block 0 equals the latest checkpoint's superblock (true for both samples `[SAMPLE]`).

---

## 3. Checkpoints

### 3.1 Areas `[PDF p.26-31, 40-43]`

- **Descriptor area**: `nx_xp_desc_blocks & 0x7FFFFFFF` blocks starting at `nx_xp_desc_base`. Contains
  `checkpoint_map_phys_t` blocks and `nx_superblock_t` blocks. Ring buffer.
- **Data area**: `nx_xp_data_blocks & 0x7FFFFFFF` blocks starting at `nx_xp_data_base`. Contains the ephemeral
  objects. Ring buffer.
- If bit 31 of `nx_xp_desc_blocks` (resp. `nx_xp_data_blocks`) is set, the area is **not contiguous** and the
  `base` field is the *physical oid of a B-tree* whose keys are block offsets into the area and whose values are
  `prange_t` `[PDF p.30]`. **No open implementation supports this** (LRW and apfsck bail out) and no key/value
  size or ordering detail is published → treat as unsupported: refuse to mount with a clear error `[inferred]`.
  It is expected only after container resize on certain devices `[inferred]`; not seen in samples.

### 3.2 `checkpoint_map_phys_t` and `checkpoint_mapping_t` `[PDF p.40-42]` `[SAMPLE]`

`checkpoint_map_phys_t` (one block):

| Off | Size | Type | Field |
|---|---|---|---|
| 0x00 | 32 | obj_phys_t | `cpm_o` — type 0x4000000c (PHYSICAL \| CHECKPOINT_MAP), subtype 0, `o_oid` == its own block number, `o_xid` == checkpoint xid |
| 0x20 | 4 | u32 | `cpm_flags` — `CHECKPOINT_MAP_LAST` = 0x1 on the last map block of a checkpoint |
| 0x24 | 4 | u32 | `cpm_count` — number of entries; `40 + 40*cpm_count ≤ block_size` |
| 0x28 | 40×n | | `cpm_map[]` |

`checkpoint_mapping_t` (40 bytes):

| Off | Size | Type | Field | Notes |
|---|---|---|---|---|
| 0x00 | 4 | u32 | `cpm_type` | full `o_type` of the object (e.g. 0x80000005) |
| 0x04 | 4 | u32 | `cpm_subtype` | |
| 0x08 | 4 | u32 | `cpm_size` | bytes (multiple of block size) |
| 0x0C | 4 | u32 | `cpm_pad` | |
| 0x10 | 8 | u64 | `cpm_fs_oid` | volume oid owning the object, or 0 (always 0 observed `[CK]` `[SAMPLE]`) |
| 0x18 | 8 | u64 | `cpm_oid` | ephemeral oid |
| 0x20 | 8 | u64 | `cpm_paddr` | physical block in the data area |

Layout of one checkpoint in the descriptor ring `[CK super.c]` `[SAMPLE]`: `nx_xp_desc_len − 1` map blocks starting
at ring index `nx_xp_desc_index`, immediately followed by the superblock at ring index
`(nx_xp_desc_index + nx_xp_desc_len − 1) mod desc_blocks`. Sample: desc area blocks 1..8; checkpoint xid 4 has
`desc_index` 6, `desc_len` 2 → map at block 7, superblock at block 8.

### 3.3 Algorithm: find the latest valid checkpoint `[PDF p.26-27]` `[LRW super.c]` `[CK super.c]`

```text
1. b0 = read block 0. Require nx_magic. (Checksum failure: warn, continue with care.)
2. If bit 31 of nx_xp_desc_blocks or nx_xp_data_blocks is set → Unsupported (non-contiguous areas).
3. Bounds: desc_base + desc_blocks ≤ nx_block_count; same for data. desc_blocks ≥ 2. [inferred sanity]
4. candidates = []
   for i in 0..desc_blocks:
       blk = read(desc_base + i)
       if u32 at 0x20 == NX_MAGIC and (o_type & 0xffff) == 1 and fletcher ok and o_oid == 1:
           candidates.push((o_xid, i, blk))
5. Sort candidates by xid descending. For each candidate (newest first), validate (step 6); take the first that passes.
6. Validate candidate S at ring index i:
   a. Same nx_block_size, nx_uuid-consistent fields; incompatible features acceptable (§2.2).
   b. (S.nx_xp_desc_index + S.nx_xp_desc_len − 1) mod desc_blocks == i ; desc_len ≥ 2.
   c. For k in 0..desc_len−1: M = block at ring index (desc_index + k) mod desc_blocks.
        Require checksum ok, type PHYSICAL|CHECKPOINT_MAP, o_xid == S.o_xid, o_oid == its block number,
        cpm_count fits. CHECKPOINT_MAP_LAST must be set on, and only on, the last one.
   d. Collect all mappings. Each cpm_paddr must lie inside the data area.
   e. (Recommended) read every mapped ephemeral object (cpm_size bytes; may wrap around the end of the data
      ring, block by block [CK object.c]) and verify checksum, o_oid == cpm_oid, o_xid ≤ S.o_xid.
      The PDF says: if any is malformed, fall back to the previous checkpoint [PDF p.27].
7. Use S as THE container superblock (never block 0) for everything else.
```

Notes:
- `[LRW]` starts from block 0's xid and only accepts strictly newer; `[CK]` starts from 0. Use the full scan
  (step 4) — it also survives a stale block 0 `[inferred]`.
- A **read-only reader needs no ephemeral object at all**: the ephemeral objects are the space manager, the
  reaper and their free-queue trees (sample maps: types 0x80000005, 0x80000011, 0x80000002/subtype 9 `[SAMPLE]`).
  Step 6e is purely a consistency proof of the checkpoint; the PDF permits doing it lazily or skipping it for
  read-only access `[PDF p.27]`. `[inferred]` Do it anyway (cheap, strengthens "never show garbage").
- An interrupted/incomplete checkpoint shows up as: superblock missing or bad checksum, map blocks with a
  different xid, or bad ephemeral objects → the previous checkpoint (next lower xid) is the valid state. Older
  checkpoints remain fully readable because APFS is copy-on-write, **but** blocks freed since may already have
  been reused if the newest checkpoint was actually valid; only fall back when validation fails `[inferred]`.
- Observed invariants (useful as soft checks) `[CK super.c]` `[SAMPLE]`: mappings' `cpm_paddr` run contiguously
  from `data_base + nx_xp_data_index` (mod data_blocks); `(data_index + data_len) mod data_blocks == data_next`;
  `nx_next_xid == o_xid + 1`.
- A disk that was unplugged while mounted is still consistent at its last checkpoint; there is no journal to replay.

---

## 4. Object maps

### 4.1 `omap_phys_t` `[PDF p.44-46]` `[SAMPLE]`

| Off | Size | Type | Field | Notes |
|---|---|---|---|---|
| 0x00 | 32 | obj_phys_t | `om_o` | type 0x4000000b (PHYSICAL \| OMAP) |
| 0x20 | 4 | u32 | `om_flags` | see below |
| 0x24 | 4 | u32 | `om_snap_count` | |
| 0x28 | 4 | u32 | `om_tree_type` | observed 0x40000002 (PHYSICAL \| BTREE) |
| 0x2C | 4 | u32 | `om_snapshot_tree_type` | observed 0x40000002 |
| 0x30 | 8 | u64 | `om_tree_oid` | root of the omap B-tree |
| 0x38 | 8 | u64 | `om_snapshot_tree_oid` | 0 if no snapshots |
| 0x40 | 8 | u64 | `om_most_recent_snap` | xid |
| 0x48 | 8 | u64 | `om_pending_revert_min` | |
| 0x50 | 8 | u64 | `om_pending_revert_max` | |

**CONFLICT:** `[PDF p.45]` calls `om_tree_oid` a *virtual* object identifier. In practice it is a **physical block
number** (storage class given by `om_tree_type` = PHYSICAL) `[LRW super.c]` `[CK]` `[SAMPLE]` — it could not be
virtual, there is no map to resolve it with.

`om_flags`: `OMAP_MANUALLY_MANAGED` 0x1 (set on the container omap, never on a volume omap — sample: container 1,
volume 0 `[SAMPLE]`), `OMAP_ENCRYPTING` 0x2, `OMAP_DECRYPTING` 0x4, `OMAP_KEYROLLING` 0x8,
`OMAP_CRYPTO_GENERATION` 0x10; `OMAP_VALID_FLAGS` 0x1f. `[PDF p.48-49]`
`[inferred]` Refuse (or warn loudly) if ENCRYPTING/DECRYPTING/KEYROLLING is set: volume is mid-conversion.

### 4.2 Keys and values `[PDF p.46-48]`

Omap B-tree: fixed-size KV, key 16 bytes, leaf value 16 bytes, non-leaf value 8 bytes (child = **physical** block).

```text
omap_key_t { u64 ok_oid; u64 ok_xid; }                  // ordered by ok_oid, then ok_xid (both unsigned)
omap_val_t { u32 ov_flags; u32 ov_size; i64 ov_paddr; } // ov_size in bytes, multiple of block size
```

`ov_flags`: `OMAP_VAL_DELETED` 0x1, `OMAP_VAL_SAVED` 0x2, `OMAP_VAL_ENCRYPTED` 0x4, `OMAP_VAL_NOHEADER` 0x8,
`OMAP_VAL_CRYPTO_GENERATION` 0x10 `[PDF p.47-48]`.

Snapshot tree (not needed for reading the live state): key = `u64 xid`, value
`omap_snapshot_t { u32 oms_flags; u32 oms_pad; u64 oms_oid; }`; flags `OMAP_SNAPSHOT_DELETED` 1, `REVERTED` 2.

### 4.3 Lookup `(oid, xid)` `[PDF p.44]` `[LRW node.c/btree.c]` `[SAMPLE]`

```text
find the greatest key K in the tree with (K.oid, K.xid) ≤ (oid, xid)      // §5.5 "last key ≤ target"
if none, or K.oid != oid                → NotFound
if value.ov_flags & OMAP_VAL_DELETED    → NotFound
result = (ov_paddr, ov_size, ov_flags, K.xid)
```

- For the live file system use `xid` = xid of the chosen container superblock (equivalently `u64::MAX`).
- For a snapshot use the snapshot's xid (§8.9).
- The object read at `ov_paddr` must have `o_oid == oid` and `o_xid == K.xid` `[CK object.c]`.
- `ov_size` is normally one block; LRW rejects anything else for B-tree nodes `[LRW node.c]`.

Two omaps exist: the **container omap** (`nx_omap_oid`) resolves volume superblock oids; each **volume omap**
(`apfs_omap_oid`) resolves that volume's virtual objects (the fs-tree nodes).

---

## 5. B-trees

### 5.1 Node layout `[PDF p.122-128]` `[LRW node.c]` `[SAMPLE]`

A node occupies one block (`bt_node_size`, default 4096 = `BTREE_NODE_SIZE_DEFAULT`).

`btree_node_phys_t`:

| Off | Size | Type | Field | Notes |
|---|---|---|---|---|
| 0x00 | 32 | obj_phys_t | `btn_o` | type BTREE (2) for a root, BTREE_NODE (3) otherwise; subtype = tree content type |
| 0x20 | 2 | u16 | `btn_flags` | §5.2 |
| 0x22 | 2 | u16 | `btn_level` | 0 = leaf; root has the highest level |
| 0x24 | 4 | u32 | `btn_nkeys` | |
| 0x28 | 4 | nloc_t | `btn_table_space` | location of the table of contents (TOC), `off` relative to 0x38 |
| 0x2C | 4 | nloc_t | `btn_free_space` | free area between keys and values, `off` relative to start of key area |
| 0x30 | 4 | nloc_t | `btn_key_free_list` | |
| 0x34 | 4 | nloc_t | `btn_val_free_list` | |
| 0x38 | … | | `btn_data[]` | TOC, key area, free space, value area, (root only) `btree_info_t` |

```text
nloc_t  { u16 off; u16 len; }        // BTOFF_INVALID = 0xffff
kvloc_t { nloc_t k; nloc_t v; }      // 8 bytes — TOC entry when BTNODE_FIXED_KV_SIZE is NOT set
kvoff_t { u16 k; u16 v; }            // 4 bytes — TOC entry when BTNODE_FIXED_KV_SIZE is set
```

Geometry (all byte offsets within the node block):

```text
toc_start      = 0x38 + btn_table_space.off
key_area_start = toc_start + btn_table_space.len
free_start     = key_area_start + btn_free_space.off
val_area_start = free_start + btn_free_space.len           // not needed for reading
val_area_end   = block_size − (40 if BTNODE_ROOT else 0)   // btree_info_t sits at the very end of a root

entry i (0 ≤ i < btn_nkeys):
    key   starts at key_area_start + k.off            (offsets grow forward)
    value starts at val_area_end   − v.off            (offsets are measured BACKWARDS from the end of the
                                                       value area to the FIRST byte of the value)
    lengths: from kvloc_t (k.len, v.len), or, for fixed-KV nodes, from the tree's known sizes (§5.3)
```

Sample omap root: `table_space` = {0, 448}, `free_space` = {32, 3488}, nkeys 1 → 0x38 + 448 + 32 + 3488 + 16 (value)
+ 40 (info) = 4096 ✔ `[SAMPLE]`.

Mandatory bounds checks before trusting a node `[LRW node.c]` + `[inferred]`:
`toc_start + table_space.len ≤ val_area_end`; `btn_nkeys × entry_size ≤ table_space.len`;
`free_start + free_space.len ≤ val_area_end`; for every entry used: `key_off + key_len ≤ free_start`-ish (at least
`≤ val_area_end`), `v.off ≤ val_area_end − key_area_start`, `value_start + value_len ≤ val_area_end`,
`value_start ≥ key_area_start`. A fixed-KV entry with `v == 0xffff` (BTOFF_INVALID) is a "ghost" (key without
value; only in trees with `BTREE_ALLOW_GHOSTS`, e.g. spaceman free queue) `[PDF p.132]`.

TOC lengths exclude alignment padding; keys and values are 8-byte aligned unless `BTREE_KV_NONALIGNED` `[PDF p.124]`.
The TOC may have spare capacity (`BTREE_TOC_ENTRY_INCREMENT` 8, `BTREE_TOC_ENTRY_MAX_UNUSED` 16); only the first
`btn_nkeys` entries are valid. Entries are sorted by key.

### 5.2 Flags `[PDF p.130-133]`

`btn_flags` (node): `BTNODE_ROOT` 0x0001, `BTNODE_LEAF` 0x0002, `BTNODE_FIXED_KV_SIZE` 0x0004, `BTNODE_HASHED` 0x0008,
`BTNODE_NOHEADER` 0x0010, `BTNODE_CHECK_KOFF_INVAL` 0x8000 (in-memory only). A single-node tree has ROOT|LEAF
(sample omap root flags 0x7, fs-tree root 0x3 `[SAMPLE]`). `BTNODE_FIXED_KV_SIZE` is a per-node property; trust the
node's flag, not the tree's `[PDF p.131]`.

`bt_flags` (tree, in `btree_info_fixed_t`): `BTREE_UINT64_KEYS` 0x1, `BTREE_SEQUENTIAL_INSERT` 0x2,
`BTREE_ALLOW_GHOSTS` 0x4, `BTREE_EPHEMERAL` 0x8 (children are ephemeral oids), `BTREE_PHYSICAL` 0x10 (children are
physical block numbers), `BTREE_NONPERSISTENT` 0x20, `BTREE_KV_NONALIGNED` 0x40, `BTREE_HASHED` 0x80,
`BTREE_NOHEADER` 0x100. Neither EPHEMERAL nor PHYSICAL → children are **virtual** oids (resolved through the
volume omap). Sample: omap tree 0x12 (SEQUENTIAL_INSERT|PHYSICAL), fs tree 0x42 (SEQUENTIAL_INSERT|KV_NONALIGNED)
`[SAMPLE]`.

### 5.3 `btree_info_t` — last 40 bytes of the **root** node `[PDF p.128-130]` `[SAMPLE]`

| Off (from block_size−40) | Size | Type | Field |
|---|---|---|---|
| 0 | 4 | u32 | `bt_fixed.bt_flags` |
| 4 | 4 | u32 | `bt_fixed.bt_node_size` |
| 8 | 4 | u32 | `bt_fixed.bt_key_size` (0 = variable) |
| 12 | 4 | u32 | `bt_fixed.bt_val_size` (0 = variable) |
| 16 | 4 | u32 | `bt_longest_key` |
| 20 | 4 | u32 | `bt_longest_val` |
| 24 | 8 | u64 | `bt_key_count` |
| 32 | 8 | u64 | `bt_node_count` |

Sample: omap tree (0x12, 4096, 16, 16, 16, 16, 1, 1); fs tree (0x42, 4096, 0, 0, 33, 180, 41, 1) `[SAMPLE]`.

Key/value sizes for fixed-KV nodes `[LRW node.c]`:

| Tree | Key | Leaf value | Non-leaf value |
|---|---|---|---|
| Object map | 16 (`omap_key_t`) | 16 (`omap_val_t`) | 8 (child oid) |
| Omap snapshot tree | 8 (xid) | 16 (`omap_snapshot_t`) | 8 |
| Fext tree (sealed volumes) | 16 (`fext_tree_key_t`) | 16 (`fext_tree_val_t`) | 8 |
| File-system tree | variable (`kvloc_t`) | variable | 8 (`kvloc_t.v.len` says so), or `btn_index_node_val_t` on hashed trees |

### 5.4 Non-leaf values and child resolution `[PDF p.122-123, 133-134]`

- Normal trees: value = `u64` child oid; resolve per tree storage class (omap tree: physical; fs tree: virtual via
  volume omap at the xid in use; ephemeral: checkpoint map).
- The key stored with a child in a non-leaf node is the **smallest key of that child's subtree** `[LRW node.c search]`.
- Hashed trees (`BTREE_HASHED`, sealed volumes): value = `btn_index_node_val_t { u64 binv_child_oid; u8 binv_child_hash[BTREE_NODE_HASH_SIZE_MAX = 64]; }`
  `[PDF p.133]`. **CONFLICT/undocumented:** `[LRW node.c]` reads the hash as 32 bytes (SHA-256 → value length 40,
  i.e. the stored length depends on the hash type, not always 64) and computes the child as
  `binv_child_oid + (oid of the tree's root node)`, treating the result as a *physical* location for the
  header-less (`BTREE_NOHEADER`) nodes of a sealed volume. Apple's PDF does not describe this. Not verified on a
  sample by me. Only matters for sealed system volumes (§6.5) — out of scope for external data disks.
- There are no sibling or parent pointers: iteration keeps a root-to-leaf stack of (node, index) `[PDF p.122]`.
- Validate on descent `[inferred]`: child `btn_level == parent.btn_level − 1`; child is not ROOT; `btn_nkeys > 0`
  for non-root; depth bounded (e.g. ≤ 16); count visited nodes against `bt_node_count` to stop cycles.

### 5.5 Search and iteration `[LRW node.c, btree.c]`

```text
search_le(root, target) → position of the last entry with key ≤ target (or None):
    node = root
    loop:
        i = greatest index with key(node, i) ≤ target      // binary search with the tree's comparator
        if none: return None          // only possible in the leftmost path
        if node is leaf: return (node, i)
        node = load_child(value(node, i))

next(position): i+1 in the leaf; when exhausted, pop to the parent, advance, descend along index 0.
```

Typical use: "all records of object X of type T" = `search_le` for the smallest possible key `(X, T, min)`, step to
the first entry ≥ it, then iterate while `(obj_id, type)` matches. Exact lookups (omap, drec by hash) use
`search_le` + equality check. Multiple drecs can share one hash: iterate all entries with the same
`(parent, hash)` and compare names (§8.4).

Comparators: omap — (oid, xid). fs tree — §7.2. fext tree — (private_id, logical_addr).

---

## 6. Volume superblock `apfs_superblock_t`

Found by resolving each non-zero `nx_fs_oid[i]` through the **container omap** `[PDF p.26]`. Type 0x0000000d
(virtual, `OBJECT_TYPE_FS`), `o_oid` == the oid looked up `[SAMPLE]`.

### 6.1 Layout `[PDF p.51-60]`, offsets `[LRW apfs_raw.h]`, spot-checked `[SAMPLE]`

| Off | Size | Type | Field | Notes |
|---|---|---|---|---|
| 0x000 | 32 | obj_phys_t | `apfs_o` | |
| 0x020 | 4 | u32 | `apfs_magic` | `APFS_MAGIC` = `'BSPA'` = 0x42535041; **bytes on disk `41 50 53 42` = "APSB"** |
| 0x024 | 4 | u32 | `apfs_fs_index` | index in `nx_fs_oid` |
| 0x028 | 8 | u64 | `apfs_features` | §6.3 |
| 0x030 | 8 | u64 | `apfs_readonly_compatible_features` | |
| 0x038 | 8 | u64 | `apfs_incompatible_features` | §6.3 |
| 0x040 | 8 | u64 | `apfs_unmount_time` | ns since epoch |
| 0x048 | 8 | u64 | `apfs_fs_reserve_block_count` | |
| 0x050 | 8 | u64 | `apfs_fs_quota_block_count` | 0 = no quota |
| 0x058 | 8 | u64 | `apfs_fs_alloc_count` | blocks used by this volume |
| 0x060 | 20 | wrapped_meta_crypto_state_t | `apfs_meta_crypto` | `{u16 major_version; u16 minor_version; u32 cpflags; u32 persistent_class; u32 key_os_version; u16 key_revision; u16 unused}` |
| 0x074 | 4 | u32 | `apfs_root_tree_type` | observed 0x00000002 (VIRTUAL \| BTREE) |
| 0x078 | 4 | u32 | `apfs_extentref_tree_type` | observed 0x40000002 |
| 0x07C | 4 | u32 | `apfs_snap_meta_tree_type` | observed 0x40000002 |
| 0x080 | 8 | u64 | `apfs_omap_oid` | **physical** — volume object map |
| 0x088 | 8 | u64 | `apfs_root_tree_oid` | **virtual** — root of the file-system tree (resolve with volume omap) |
| 0x090 | 8 | u64 | `apfs_extentref_tree_oid` | physical |
| 0x098 | 8 | u64 | `apfs_snap_meta_tree_oid` | physical in practice (see conflict below) |
| 0x0A0 | 8 | u64 | `apfs_revert_to_xid` | non-zero = revert to snapshot pending |
| 0x0A8 | 8 | u64 | `apfs_revert_to_sblock_oid` | |
| 0x0B0 | 8 | u64 | `apfs_next_obj_id` | |
| 0x0B8 | 8 | u64 | `apfs_num_files` | |
| 0x0C0 | 8 | u64 | `apfs_num_directories` | |
| 0x0C8 | 8 | u64 | `apfs_num_symlinks` | |
| 0x0D0 | 8 | u64 | `apfs_num_other_fsobjects` | |
| 0x0D8 | 8 | u64 | `apfs_num_snapshots` | |
| 0x0E0 | 8 | u64 | `apfs_total_blocks_alloced` | |
| 0x0E8 | 8 | u64 | `apfs_total_blocks_freed` | |
| 0x0F0 | 16 | uuid | `apfs_vol_uuid` | |
| 0x100 | 8 | u64 | `apfs_last_mod_time` | |
| 0x108 | 8 | u64 | `apfs_fs_flags` | §6.2 |
| 0x110 | 48 | apfs_modified_by_t | `apfs_formatted_by` | `{u8 id[32]; u64 timestamp; u64 last_xid}`; e.g. "newfs_apfs (1933.61.1)" `[SAMPLE]` |
| 0x140 | 384 | apfs_modified_by_t[8] | `apfs_modified_by[APFS_MAX_HIST]` | newest first; e.g. "apfs_kext (1933.61.1)" |
| 0x2C0 | 256 | u8[256] | `apfs_volname[APFS_VOLNAME_LEN]` | NUL-terminated UTF-8 |
| 0x3C0 | 4 | u32 | `apfs_next_doc_id` | |
| 0x3C4 | 2 | u16 | `apfs_role` | §6.4 |
| 0x3C6 | 2 | u16 | `reserved` | |
| 0x3C8 | 8 | u64 | `apfs_root_to_xid` | |
| 0x3D0 | 8 | u64 | `apfs_er_state_oid` | non-zero = encryption rolling in progress |
| 0x3D8 | 8 | u64 | `apfs_cloneinfo_id_epoch` | |
| 0x3E0 | 8 | u64 | `apfs_cloneinfo_xid` | |
| 0x3E8 | 8 | u64 | `apfs_snap_meta_ext_oid` | |
| 0x3F0 | 16 | uuid | `apfs_volume_group_id` | |
| 0x400 | 8 | u64 | `apfs_integrity_meta_oid` | virtual; non-zero on sealed volumes |
| 0x408 | 8 | u64 | `apfs_fext_tree_oid` | physical; non-zero on sealed volumes |
| 0x410 | 4 | u32 | `apfs_fext_tree_type` | |
| 0x414 | 4 | u32 | `reserved_type` | |
| 0x418 | 8 | u64 | `reserved_oid` | **end of what the PDF documents (0x420)** |
| 0x420 | 8 | u64 | *`apfs_doc_id_index_xid`* | not in PDF. `[LRW apfs_raw.h]`, names invented there. Sample (macOS 12): 4 `[SAMPLE]` |
| 0x428 | 4 | u32 | *`apfs_doc_id_index_flags`* | sample 0 |
| 0x42C | 4 | u32 | *`apfs_doc_id_tree_type`* | sample 0x00000002 `[SAMPLE]` |
| 0x430 | 8 | u64 | *`apfs_doc_id_tree_oid`* | sample 0 |
| 0x438 | 8 | u64 | *`apfs_prev_doc_id_tree_oid`* | |
| 0x440 | 8 | u64 | *`apfs_doc_id_fixup_cursor`* | |
| 0x448 | 8 | u64 | *`apfs_sec_root_tree_oid`* | "secondary fsroot" |
| 0x450 | 4 | u32 | *`apfs_sec_root_tree_type`* | |

The fields from 0x420 on are all zero on the 10.14 sample and partly non-zero on the macOS 12 sample `[SAMPLE]`:
they were added after the 2020 PDF. A reader does not need them; **never assume bytes past 0x420 are zero**.

**CONFLICT:** `[PDF p.55]` words `apfs_snap_meta_tree_oid` as a virtual oid; `apfs_snap_meta_tree_type` is
0x40000002 (physical) in both samples and LRW reads it as physical. Rule `[inferred]`: for every `*_tree_oid`
honour the storage class in the matching `*_tree_type` field.

Validation `[inferred]`: magic; checksum; `apfs_fs_index` == slot index; `apfs_root_tree_type` type bits == BTREE;
`apfs_omap_oid` ≠ 0 and inside the container.

### 6.2 `apfs_fs_flags` `[PDF p.61-63]`

| Value | Name | Meaning |
|---|---|---|
| 0x1 | `APFS_FS_UNENCRYPTED` | volume is **not** encrypted |
| 0x2 | `APFS_FS_RESERVED_2` | (`[LRW]` calls it EFFACEABLE) |
| 0x4 | `APFS_FS_RESERVED_4` | |
| 0x8 | `APFS_FS_ONEKEY` | single volume encryption key for all files (FileVault-style on Macs without per-file keys) |
| 0x10 | `APFS_FS_SPILLEDOVER` | Fusion |
| 0x20 | `APFS_FS_RUN_SPILLOVER_CLEANER` | |
| 0x40 | `APFS_FS_ALWAYS_CHECK_EXTENTREF` | |
| 0x80 | `APFS_FS_RESERVED_80` | `[LRW]`: "previously sealed" (invented name) |
| 0x100 | `APFS_FS_RESERVED_100` | `[LRW]`: "PFK" (invented name) |
| 0x200 | — | seen by `[LRW]`, unknown |

`APFS_FS_CRYPTOFLAGS` = 0x1 | 0x2 | 0x8. **CONFLICT (PDF internal):** two different definitions of
`APFS_FS_FLAGS_VALID_MASK` appear (`[PDF p.61]` vs `[PDF p.63]`); do not validate against a mask — ignore unknown bits.

**Encryption detection** `[PDF p.61, 135-139]` `[LRW apfs.h apfs_vol_is_encrypted]` `[SAMPLE]`:

```text
encrypted  <=>  (apfs_fs_flags & APFS_FS_UNENCRYPTED) == 0
```

Supporting evidence (do not use as the primary test): container `nx_flags & NX_CRYPTO_SW`, `nx_keylocker` non-empty,
`OMAP_VAL_ENCRYPTED` / `OBJ_ENCRYPTED`. On the encrypted sample: `fs_flags` = 0x8 (ONEKEY, UNENCRYPTED clear),
`nx_flags` = 0x4, `nx_keylocker` = {88, 1}; the container superblock, both omaps, the omap trees **and the volume
superblock are readable in clear** (name, role, counts), but the fs-tree root node read through the volume omap is
ciphertext (checksum fails, header garbage) `[SAMPLE]`. So an encrypted volume can be *listed and labelled* but
its catalog cannot be read without the keys. Phase-1 behaviour `[inferred]`: report "encrypted (FileVault) — not
supported", never attempt to parse its tree.

Note on Macs with T2/Apple silicon *internal* disks there is additional hardware encryption even when
`UNENCRYPTED` is set; irrelevant to external USB disks `[memory]`.

### 6.3 Volume feature flags `[PDF p.67-70]` + post-2020 `[LRW apfs_raw.h]`

`apfs_features` (optional; ignore unknown): `APFS_FEATURE_DEFRAG_PRERELEASE` 0x1, `APFS_FEATURE_HARDLINK_MAP_RECORDS`
0x2 (set on both samples), `APFS_FEATURE_DEFRAG` 0x4, `APFS_FEATURE_STRICTATIME` 0x8,
`APFS_FEATURE_VOLGRP_SYSTEM_INO_SPACE` 0x10.

`apfs_readonly_compatible_features`: none defined.

`apfs_incompatible_features`:

| Value | Name | Reader action `[inferred unless tagged]` |
|---|---|---|
| 0x1 | `APFS_INCOMPAT_CASE_INSENSITIVE` | supported; selects case-folded hashing/compare (§8.4) |
| 0x2 | `APFS_INCOMPAT_DATALESS_SNAPS` | read-only OK `[LRW super.c]` |
| 0x4 | `APFS_INCOMPAT_ENC_ROLLED` | refuse `[LRW super.c]` |
| 0x8 | `APFS_INCOMPAT_NORMALIZATION_INSENSITIVE` | supported; hashed drec keys, no case folding |
| 0x10 | `APFS_INCOMPAT_INCOMPLETE_RESTORE` | refuse `[LRW super.c]` |
| 0x20 | `APFS_INCOMPAT_SEALED_VOLUME` | read-only only; needs fext tree + hashed tree (§6.5) |
| 0x40 | `APFS_INCOMPAT_RESERVED_40` | PDF: reserved. `[LRW]`: "PFK", refuses |
| 0x80 | — (not in PDF) | `[LRW]` "EXTENT_PREALLOC_FLAG": file-extent flag 0x02 may appear (§8.5); allowed |
| 0x100 | — (not in PDF) | `[LRW]` "SECONDARY_FSROOT": refuses |
| other | unknown | **refuse to mount the volume** `[PDF p.29 rule]` |

**CONFLICT (PDF internal):** the `APFS_SUPPORTED_INCOMPAT_MASK` printed on `[PDF p.70]` omits `SEALED_VOLUME` and
`RESERVED_40` although `[PDF p.69]` defines them.

Exactly one of three naming modes applies:

| Mode | Flags | Drec key | Name compare |
|---|---|---|---|
| Case-insensitive (macOS default "APFS") | 0x1 | hashed | NFD + case fold |
| Case-sensitive (macOS "APFS (Case-sensitive)") | 0x8 | hashed | NFD only |
| Normalization-sensitive (iOS-era/early) | neither | **unhashed** `j_drec_key_t` | bytewise |

`[LRW apfs.h apfs_is_normalization_insensitive]`: hashed keys ⇔ `(incompat & 0x1) || (incompat & 0x8)`.
Both samples are 0x1 `[SAMPLE]`.

### 6.4 Volume roles `apfs_role` `[PDF p.63-66]`

`APFS_VOL_ROLE_NONE` 0x0000 (plain data volume — what an external disk has; both samples), `SYSTEM` 0x0001, `USER`
0x0002, `RECOVERY` 0x0004, `VM` 0x0008, `PREBOOT` 0x0010, `INSTALLER` 0x0020. Enumerated roles
(`APFS_VOLUME_ENUM_SHIFT` = 6): `DATA` 0x0040, `BASEBAND` 0x0080, `UPDATE` 0x00C0, `XART` 0x0100, `HARDWARE` 0x0140,
`BACKUP` 0x0180 (Time Machine), `RESERVED_7` 0x01C0 (also shown as `SIDECAR`), `RESERVED_8` 0x0200, `ENTERPRISE`
0x0240, `RESERVED_10` 0x0280, `PRELOGIN` 0x02C0.

UI policy `[inferred]`: show NONE/DATA/USER/BACKUP by default; hide VM/PREBOOT/RECOVERY/UPDATE/XART/HARDWARE/PRELOGIN
unless asked. A bootable macOS external disk has a volume group: SYSTEM (sealed) + DATA sharing `apfs_volume_group_id`.

### 6.5 Sealed volumes (macOS 11+ system volume) `[PDF p.150-158]`

Sealed ⇔ `apfs_incompatible_features & APFS_INCOMPAT_SEALED_VOLUME` `[LRW apfs.h]`. Typical: role SYSTEM,
`apfs_integrity_meta_oid` ≠ 0, `apfs_fext_tree_oid` ≠ 0, root tree has `BTREE_HASHED | BTREE_NOHEADER`.

Differences for a reader:
- File extents are **not** `FILE_EXTENT` records; they live in the fext tree (`apfs_fext_tree_oid`, physical,
  fixed-KV): `fext_tree_key_t { u64 private_id; u64 logical_addr; }`,
  `fext_tree_val_t { u64 len_and_flags; u64 phys_block_num; }` (same masks as §8.5).
- fs-tree nodes have no object header (cannot Fletcher-verify) and non-leaf values carry hashes (§5.4, with the
  undocumented child-address rule).
- `integrity_meta_phys_t { obj_phys_t im_o; u32 im_version; u32 im_flags; u32 im_hash_type; u32 im_root_hash_offset; u64 im_broken_xid; u64 im_reserved[9]; }`;
  `APFS_SEAL_BROKEN` = 0x1; hash types SHA256 1, SHA512_256 2, SHA384 3, SHA512 4.
- `j_file_info_key_t { j_key_t hdr; u64 info_and_lba; }` (`J_FILE_INFO_LBA_MASK` 0x00ffffffffffffff, type shift 56,
  `APFS_FILE_INFO_DATA_HASH` = 1) → `j_file_data_hash_val_t { u16 hashed_len; u8 hash_size; u8 hash[]; }`.
- macOS mounts a *snapshot* of the sealed system volume, not its live state `[EL]`.

Phase-1 policy `[inferred]`: detect and list sealed volumes but do not mount them (external design-work disks do not
have one unless they are bootable macOS installs). If supported later: strictly read-only.

### 6.6 Volume mount algorithm (live state)

```text
vsb   = container_omap.lookup(nx_fs_oid[i], xid_max) → read, validate (§6.1)
check incompatible features (§6.3), encryption (§6.2), sealed (§6.5), apfs_revert_to_xid == 0 [inferred: else refuse/warn]
vomap = read physical block apfs_omap_oid as omap_phys_t ; tree root = om_tree_oid (physical)
root  = vomap.lookup(apfs_root_tree_oid, xid_max) → B-tree root, type BTREE, subtype FSTREE (0x0e)
all fs-tree children: virtual oids → vomap.lookup(child_oid, xid_max)
```
`[PDF p.26-27]` `[LRW super.c apfs_map_volume_super / apfs_read_omap / apfs_read_catalog]` `[SAMPLE]`

---

## 7. File-system records: keys

### 7.1 `j_key_t` `[PDF p.72-73]`

```text
j_key_t { u64 obj_id_and_type; }
obj_id = obj_id_and_type & OBJ_ID_MASK   (0x0fffffffffffffff)
type   = obj_id_and_type >> OBJ_TYPE_SHIFT (60)        // OBJ_TYPE_MASK 0xf000000000000000
SYSTEM_OBJ_ID_MARK = 0x0fffffff00000000
```

Record types `[PDF p.84-87]`:

| Val | Name | Key obj_id is… | Value |
|---|---|---|---|
| 0 | `APFS_TYPE_ANY` | — | |
| 1 | `APFS_TYPE_SNAP_METADATA` | snapshot xid | `j_snap_metadata_val_t` (in the snapshot metadata tree) |
| 2 | `APFS_TYPE_EXTENT` | physical block | `j_phys_ext_val_t` (in the extent reference tree; not needed for reading) |
| 3 | `APFS_TYPE_INODE` | inode number | `j_inode_val_t` |
| 4 | `APFS_TYPE_XATTR` | inode number | `j_xattr_val_t` |
| 5 | `APFS_TYPE_SIBLING_LINK` | inode number | `j_sibling_val_t` |
| 6 | `APFS_TYPE_DSTREAM_ID` | dstream id | `j_dstream_id_val_t` |
| 7 | `APFS_TYPE_CRYPTO_STATE` | crypto id | `j_crypto_val_t` |
| 8 | `APFS_TYPE_FILE_EXTENT` | dstream id | `j_file_extent_val_t` |
| 9 | `APFS_TYPE_DIR_REC` | **parent directory** inode number | `j_drec_val_t` |
| 10 | `APFS_TYPE_DIR_STATS` | directory inode | `j_dir_stats_val_t` |
| 11 | `APFS_TYPE_SNAP_NAME` | `~0 & OBJ_ID_MASK` | `j_snap_name_val_t` (snapshot metadata tree) |
| 12 | `APFS_TYPE_SIBLING_MAP` | sibling id | `j_sibling_map_val_t` |
| 13 | `APFS_TYPE_FILE_INFO` | dstream id | `j_file_info_val_t` (sealed volumes) |
| 15 | `APFS_TYPE_INVALID` / `APFS_TYPE_MAX` | | `APFS_TYPE_MAX_VALID` = 13 `[PDF p.87]` (**CONFLICT:** 12 in `[LRW apfs_raw.h]`; use 13) |

`[inferred]` Skip (do not fail on) record types you do not know: newer macOS may add types 14.

### 7.2 Key ordering in the fs tree `[PDF p.71]` `[LRW key.c]` `[CK key.c]` `[SAMPLE]`

Compare as a tuple, each component unsigned:

```text
1. obj_id
2. type
3. secondary, by type:
   FILE_EXTENT   : logical_addr (u64)
   SIBLING_LINK  : sibling_id (u64)
   FILE_INFO     : info_and_lba (u64) [inferred by analogy]
   DIR_REC hashed: (name_len_and_hash & J_DREC_HASH_MASK)  — i.e. the 22-bit hash; the length bits are NOT part
                   of the ordering — then the raw name bytes compared as unsigned bytes (strcmp), NOT normalized/folded
   DIR_REC unhashed, XATTR, SNAP_NAME: raw name bytes (strcmp; NUL-terminated)
   others        : nothing (one record per obj_id/type)
```

So all records of one object are contiguous, in the order inode(3), xattrs(4), sibling links(5), dstream id(6),
file extents(8), directory entries(9) — for the dstream-keyed types only when dstream id == inode number (usual, but
not after cloning; never assume it). The sample tree lists `DREC` records of directory 2 in ascending hash order
0x1668a3, 0x1c9b06, 0x1fe6f2, 0x272f85 `[SAMPLE]`. `[YAL]` also notes branch-node ordering uses the case-sensitive name.

---

## 8. File-system records: values and semantics

### 8.1 Inode `j_inode_key_t { j_key_t hdr; }` → `j_inode_val_t` `[PDF p.74-77]` `[SAMPLE]`

Fixed part 92 bytes (0x5C), packed:

| Off | Size | Type | Field | Notes |
|---|---|---|---|---|
| 0x00 | 8 | u64 | `parent_id` | inode of parent directory (for hard links: of the primary link) |
| 0x08 | 8 | u64 | `private_id` | **dstream id**: obj_id of this file's `FILE_EXTENT`/`DSTREAM_ID` records. Often == inode number, not always (clones) |
| 0x10 | 8 | u64 | `create_time` | ns since 1970-01-01T00:00:00Z (§9.1) |
| 0x18 | 8 | u64 | `mod_time` | data modification |
| 0x20 | 8 | u64 | `change_time` | attribute change |
| 0x28 | 8 | u64 | `access_time` | |
| 0x30 | 8 | u64 | `internal_flags` | §8.2 |
| 0x38 | 4 | i32 | `nchildren` / `nlink` (union) | directories: number of entries; others: hard-link count |
| 0x3C | 4 | u32 | `default_protection_class` | |
| 0x40 | 4 | u32 | `write_generation_counter` | |
| 0x44 | 4 | u32 | `bsd_flags` | §9.3 |
| 0x48 | 4 | u32 | `owner` (uid) | |
| 0x4C | 4 | u32 | `group` (gid) | |
| 0x50 | 2 | u16 | `mode` | §9.2 |
| 0x52 | 2 | u16 | `pad1` | |
| 0x54 | 8 | u64 | `uncompressed_size` | valid only if `INODE_HAS_UNCOMPRESSED_SIZE` |
| 0x5C | … | | `xfields[]` | present iff value length > 92 (§8.3) |

The **file size is not in the fixed part**: it is `j_dstream_t.size` in the `INO_EXT_TYPE_DSTREAM` xfield. No dstream
xfield ⇒ empty data fork (size 0), unless the file is decmpfs-compressed (§10) `[SAMPLE]`.

Reserved inode numbers `[PDF p.96-97]`: `INVALID_INO_NUM` 0, `ROOT_DIR_PARENT` 1, `ROOT_DIR_INO_NUM` 2 (root
directory, name xfield "root"), `PRIV_DIR_INO_NUM` 3 ("private-dir"), `SNAP_DIR_INO_NUM` 6, `PURGEABLE_DIR_INO_NUM` 7,
`MIN_USER_INO_NUM` 16, `UNIFIED_ID_SPACE_MARK` 0x0800000000000000. The tree contains drecs under parent 1 named
"root" → 2 and "private-dir" → 3 `[SAMPLE]`. Expose inode 2 as the volume root; hide 1 and 3 `[inferred]`.

### 8.2 `internal_flags` (`j_inode_flags`) `[PDF p.88-94]`

| Value | Name | | Value | Name |
|---|---|---|---|---|
| 0x1 | INODE_IS_APFS_PRIVATE | | 0x1000 | INODE_PINNED_TO_MAIN |
| 0x2 | INODE_MAINTAIN_DIR_STATS | | 0x2000 | INODE_PINNED_TO_TIER2 |
| 0x4 | INODE_DIR_STATS_ORIGIN | | 0x4000 | INODE_HAS_RSRC_FORK |
| 0x8 | INODE_PROT_CLASS_EXPLICIT | | 0x8000 | INODE_NO_RSRC_FORK |
| 0x10 | INODE_WAS_CLONED | | 0x10000 | INODE_ALLOCATION_SPILLEDOVER |
| 0x20 | INODE_FLAG_UNUSED | | 0x20000 | INODE_FAST_PROMOTE |
| 0x40 | INODE_HAS_SECURITY_EA | | 0x40000 | INODE_HAS_UNCOMPRESSED_SIZE |
| 0x80 | INODE_BEING_TRUNCATED | | 0x80000 | INODE_IS_PURGEABLE |
| 0x100 | INODE_HAS_FINDER_INFO | | 0x100000 | INODE_WANTS_TO_BE_PURGEABLE |
| 0x200 | INODE_IS_SPARSE | | 0x200000 | INODE_IS_SYNC_ROOT |
| 0x400 | INODE_WAS_EVER_CLONED | | 0x400000 | INODE_SNAPSHOT_COW_EXEMPTION |
| 0x800 | INODE_ACTIVE_FILE_TRIMMED | | 0x2000000 | (not in PDF) `[LRW]` "HAS_PURGEABLE_FLAGS" |

Flags are hints; do not depend on them for correctness (e.g. detect a resource fork by looking for the xattr,
detect sparseness from the extents) `[inferred]`. Sample: plain files 0x8000; file with resource fork 0x4000 `[SAMPLE]`.

### 8.3 Extended fields (inode and drec) `[PDF p.108-114]` `[LRW xfield.c]` `[SAMPLE]`

```text
xf_blob_t { u16 xf_num_exts; u16 xf_used_data; u8 xf_data[]; }
x_field_t { u8 x_type; u8 x_flags; u16 x_size; }            // 4 bytes each

layout of xf_data:  x_field_t[xf_num_exts]   then   the values, in the same order,
                    each value occupying round_up(x_size, 8) bytes (zero padded)
value i offset (from start of blob) = 4 + 4*xf_num_exts + Σ_{j<i} round_up(x_size_j, 8)
```

**CONFLICT:** `[PDF p.108]` says `xf_used_data` counts the bytes used *including* the field metadata. On disk it is
the **sum of the padded value sizes only** (`[LRW apfs_raw.h comment]`; sample: one 5-byte name → 8; name(7)+dstream(40)
→ 48; total value length = 92 + 4 + 4·n + xf_used_data) `[SAMPLE]`. Parse by `xf_num_exts` and bounds-check against
the record length; use `xf_used_data` only as a cross-check.

Inode field types (`x_type`) `[PDF p.110-113]`:

| Val | Name | Value |
|---|---|---|
| 1 | `INO_EXT_TYPE_SNAP_XID` | u64 |
| 2 | `INO_EXT_TYPE_DELTA_TREE_OID` | u64 |
| 3 | `INO_EXT_TYPE_DOCUMENT_ID` | u32 |
| 4 | `INO_EXT_TYPE_NAME` | NUL-terminated UTF-8: the file's name (primary link). Observed flags 0x02 |
| 5 | `INO_EXT_TYPE_PREV_FSIZE` | u64 |
| 6 | `INO_EXT_TYPE_RESERVED_6` | |
| 7 | `INO_EXT_TYPE_FINDER_INFO` | 32 bytes opaque |
| 8 | `INO_EXT_TYPE_DSTREAM` | `j_dstream_t` (40 bytes). Observed flags 0x20 |
| 9 | `INO_EXT_TYPE_RESERVED_9` | |
| 10 | `INO_EXT_TYPE_DIR_STATS_KEY` | `j_dir_stats_val_t` |
| 11 | `INO_EXT_TYPE_FS_UUID` | uuid (mount points/firmlinks) |
| 12 | `INO_EXT_TYPE_RESERVED_12` | |
| 13 | `INO_EXT_TYPE_SPARSE_BYTES` | u64: number of sparse bytes in the data stream |
| 14 | `INO_EXT_TYPE_RDEV` | u32: device id for block/char special files |
| 15 | `INO_EXT_TYPE_PURGEABLE_FLAGS` | |
| 16 | `INO_EXT_TYPE_ORIG_SYNC_ROOT_ID` | u64 |

Drec field types: `DREC_EXT_TYPE_SIBLING_ID` = 1 (u64) — the sibling id of this hard link.

`x_flags`: `XF_DATA_DEPENDENT` 0x01, `XF_DO_NOT_COPY` 0x02, `XF_RESERVED_4` 0x04, `XF_CHILDREN_INHERIT` 0x08,
`XF_USER_FIELD` 0x10, `XF_SYSTEM_FIELD` 0x20, `XF_RESERVED_40` 0x40, `XF_RESERVED_80` 0x80. Ignore unknown types.

```text
j_dstream_t {            // 40 bytes  [PDF p.106-107]
    u64 size;                  // logical size in bytes  ← the file size
    u64 alloced_size;          // bytes allocated (multiple of block size; includes preallocation)
    u64 default_crypto_id;
    u64 total_bytes_written;
    u64 total_bytes_read;
}
```

### 8.4 Directory entries `[PDF p.78-80]` `[LRW key.c, dir.c, unicode.c]` `[CK key.c, dir.c]` `[SAMPLE]`

Hashed key (volumes with incompat 0x1 or 0x8 — i.e. everything macOS formats):

```text
j_drec_hashed_key_t { j_key_t hdr;  u32 name_len_and_hash;  u8 name[]; }   // hdr.obj_id = PARENT directory inode
name_len = name_len_and_hash & J_DREC_LEN_MASK  (0x000003ff)      // bytes, INCLUDING the terminating NUL
hash     = (name_len_and_hash & J_DREC_HASH_MASK) >> J_DREC_HASH_SHIFT (10)      // 22 bits
key length = 8 + 4 + name_len
```

**CONFLICT (PDF typo):** `[PDF p.78-79]` prints `J_DREC_HASH_MASK 0xfffff400`. The correct value is **0xfffffc00**
(complement of the length mask; `[LRW apfs_raw.h]`; all sample hashes decode correctly with 10/22 bits `[SAMPLE]`).
**CONFLICT:** `[YAL]` describes the split as 11 bits length / 21 bits hash — wrong; 10/22 verified.

Unhashed key (normalization-sensitive volumes only): `j_drec_key_t { j_key_t hdr; u16 name_len; u8 name[]; }`
(key length = 8 + 2 + name_len). Decide from the volume flags (§6.3), not by guessing from sizes.

Value:

```text
j_drec_val_t { u64 file_id;  u64 date_added;  u16 flags;  u8 xfields[]; }   // 18 bytes fixed
type = flags & DREC_TYPE_MASK (0x000f)          // RESERVED_10 = 0x0010
```

`DT_*` types `[PDF p.100]`: UNKNOWN 0, FIFO 1, CHR 2, DIR 4, BLK 6, REG 8, LNK 10, SOCK 12, WHT 14 (equal to
`mode >> 12`). `[LRW]` has seen undocumented flag bits 0x200 and 0x800 (purgeable-related): mask the type, ignore the rest.

Name constraints `[CK key.c]` `[PDF p.78]`: `name_len` ≤ 1023 by the mask, but macOS limits names to 255 UTF-8 bytes
(+NUL → 256); require `name[name_len−1] == 0`, no interior NUL, valid UTF-8, key length exact.

#### Name hash `[PDF p.79]` `[LRW key.c apfs_init_drec_key]` `[CK dir.c]` `[YAL]` `[SAMPLE]`

```text
h = 0xFFFFFFFF
for each code point c of normalize(name)        // name WITHOUT the trailing NUL
    h = crc32c_update(h, LE u32 bytes of c)       // 4 bytes per code point (UTF-32LE)
hash = h & 0x3FFFFF                               // low 22 bits; NO final inversion
name_len_and_hash = (hash << 10) | name_len
```

- `crc32c_update` is the raw reflected CRC-32C step, polynomial 0x1EDC6F41 (reflected 0x82F63B78), table step
  `crc = T[(crc ^ byte) & 0xFF] ^ (crc >> 8)`, **no pre- or post-inversion** other than the 0xFFFFFFFF seed. (The PDF
  words it as "CRC-32C … complement … keep low 22 bits"; equivalent: standard CRC-32C's result XOR 0xFFFFFFFF.)
- `normalize` = canonical decomposition (NFD: decomposition tables + algorithmic Hangul + canonical reordering by
  combining class); on case-insensitive volumes each decomposed code point is additionally **case-folded**
  (Unicode simple/full case folding as implemented by `[LRW unicode.c]`: fold applied after decomposition, then
  reordering).
- Verified on the sample (case-insensitive volume, ASCII names) `[SAMPLE]`:

| Name | name_len | hash | `name_len_and_hash` | key bytes after the 8-byte header |
|---|---|---|---|---|
| `root` (parent 1) | 5 | 0x2d9c79 | 0xb671e405 | `05 e4 71 b6 72 6f 6f 74 00` |
| `private-dir` (parent 1) | 12 | 0x2b29a3 | 0xaca68c0c | `0c 8c a6 ac` + "private-dir\0" |
| `passwords.txt` | 14 | 0x1668a3 | 0x59a28c0e | `0e 8c a2 59` + … |
| `a_link` | 7 | 0x1c9b06 | 0x726c1807 | `07 18 6c 72` + … |
| `a_directory` | 12 | 0x1fe6f2 | 0x7f9bc80c | |
| `.fseventsd` | 11 | 0x272f85 | 0x9cbe140b | |
| `a_file` | 7 | 0x3452f6 | 0xd14bd807 | |
| `000000001714941a` | 17 | 0x10b909 | 0x42e42411 | |

  All 14 names in the image matched. **Not verified:** non-ASCII names, upper-case names on a case-insensitive
  volume, names needing reordering — build test images for those (§13).
- **Unicode version risk:** `[LRW unicode.c]` generated its tables from **Unicode 9.0**; Apple does not state the
  version and it may differ per macOS release. For code points assigned after the tables' version the hash of a
  reader with newer tables can differ from the stored hash. `[inferred]` Therefore: (1) for *listing* never need
  the hash; (2) for *lookup by name*, compute the hash, search, and **if not found fall back to a linear scan** of the
  directory comparing normalized names; (3) never treat a hash mismatch as corruption.

#### Lookup and comparison `[LRW dir.c]`

```text
lookup(parent, name):
    key = (parent, DIR_REC, hash(name))
    iterate all records with obj_id == parent, type == DIR_REC, stored hash == hash
        if names_equal(stored_name, name): return record
names_equal: compare normalize(a) and normalize(b) code point by code point (with folding iff case-insensitive)
```
Hash collisions are legal and common in large directories. Enumeration order is hash order, not alphabetical.

`j_dir_stats_val_t { u64 num_children; u64 total_size; u64 chained_key; u64 gen_count; }` `[PDF p.81]` — optional.

### 8.5 Data streams and file extents `[PDF p.102-107]` `[LRW extents.c]` `[SAMPLE]`

```text
j_file_extent_key_t { j_key_t hdr; u64 logical_addr; }         // hdr.obj_id = dstream id (= inode.private_id)
j_file_extent_val_t { u64 len_and_flags; u64 phys_block_num; u64 crypto_id; }
length = len_and_flags & J_FILE_EXTENT_LEN_MASK  (0x00ffffffffffffff)   // bytes; multiple of block size
flags  = len_and_flags >> J_FILE_EXTENT_FLAG_SHIFT (56)                 // J_FILE_EXTENT_FLAG_MASK 0xff00000000000000
j_dstream_id_key_t { j_key_t hdr; }  →  j_dstream_id_val_t { u32 refcnt; }     // refcnt > 1 ⇒ shared by clones
j_phys_ext_key_t / j_phys_ext_val_t { u64 len_and_kind; u64 owning_obj_id; i32 refcnt; }  // extent-ref tree; not needed
```

Reading bytes `[off, off+n)` of a stream of logical size `S` `[LRW extents.c]` + `[inferred]`:

```text
clamp to S (S from j_dstream_t.size — NEVER from the sum of extents: the last extent is rounded up to a block,
            and preallocated extents may extend beyond S)
find the extent with the greatest logical_addr ≤ off   (search_le on (id, FILE_EXTENT, off))
if found and off < logical_addr + length:
     if phys_block_num == 0 → zeros (hole)                            [LRW extents.c apfs_ext_is_hole] [YAL]
     else read from device byte offset phys_block_num*block_size + (off − logical_addr)
else → zeros (no extent covers this range: also a hole)               [inferred]
continue with the next extent
```

- **Sparse files:** holes are either extents with `phys_block_num == 0` or simply missing ranges.
  `INODE_IS_SPARSE` and `INO_EXT_TYPE_SPARSE_BYTES` are informational.
- **Clones:** two inodes have different inode numbers but may share physical blocks. After `cp -c` each file has
  its own extents records (keyed by its own `private_id`); `INODE_WAS_CLONED`/`WAS_EVER_CLONED` are hints. Nothing
  special for a reader, **provided extents are always looked up by `private_id`, never by inode number**.
- **Extent flags:** **CONFLICT:** `[PDF p.104]` says no flags are defined. `[LRW apfs_raw.h]` knows 0x01
  ("CRYPTO_FLAG") and 0x02 ("PREALLOCATED": the extent lies wholly beyond EOF; appears with incompat 0x80).
  `[inferred]` Ignore flags, clamp by `S`.
- Validate: `length > 0`, `length % block_size == 0`, `phys_block_num + length/block_size ≤ nx_block_count`,
  extents of one stream do not overlap logically, physical range not inside block 0/checkpoint areas.
- `crypto_id`: 0 on unencrypted volumes `[SAMPLE]`. `CRYPTO_SW_ID` 4, `CRYPTO_RESERVED_5` 5,
  `APFS_UNASSIGNED_CRYPTO_ID` ~0 `[PDF p.144]`.
- Sealed volumes: use the fext tree instead (§6.5).
- File data blocks have **no checksum** (only metadata objects do). Bit rot in file data is undetectable except on
  sealed volumes `[inferred from PDF structure]`.

### 8.6 Extended attributes `[PDF p.82-83, 94-98]` `[CK xattr.c]` `[LRW xattr.c]` `[SAMPLE]`

```text
j_xattr_key_t { j_key_t hdr; u16 name_len; u8 name[]; }      // name_len includes the NUL; key length = 10 + name_len
j_xattr_val_t { u16 flags; u16 xdata_len; u8 xdata[]; }      // value length = 4 + xdata_len
j_xattr_dstream_t { u64 xattr_obj_id; j_dstream_t dstream; } // 48 bytes
```

`flags`: `XATTR_DATA_STREAM` 0x1, `XATTR_DATA_EMBEDDED` 0x2, `XATTR_FILE_SYSTEM_OWNED` 0x4, `XATTR_RESERVED_8` 0x8
(`[LRW]` also saw 0x10). Exactly one of STREAM/EMBEDDED must be set.

- **Embedded:** `xdata[0..xdata_len]` is the attribute value. `XATTR_MAX_EMBEDDED_SIZE` = 3804
  (`JOBJ_MAX_VALUE_SIZE` 3808 − 4; `JOBJ_MAX_KEY_SIZE` 832) `[PDF p.98]`.
- **Stream:** `xdata_len` == 48 and `xdata` is a `j_xattr_dstream_t`; the value's bytes are the data stream whose
  extents are `FILE_EXTENT` records with obj_id `xattr_obj_id`, logical size `dstream.size` — read exactly like file
  data (§8.5). Sample: `com.apple.ResourceFork` on inode 23: flags 0x1, `xattr_obj_id` 24, size 17, extent record
  keyed 24. Note: **no `DSTREAM_ID` record existed for id 24** `[SAMPLE]` — do not require one.
  **CONFLICT:** `[YAL]` describes the stream attribute as "8-byte oid + 48-byte dstream"; the dstream is 40 bytes (total 48).
- Well-known names: `com.apple.fs.symlink` (`SYMLINK_EA_NAME`), `com.apple.fs.firmlink` (`FIRMLINK_EA_NAME`),
  `com.apple.fs.cow-exempt-file-count` `[PDF p.97-98]`; `com.apple.decmpfs`, `com.apple.ResourceFork`,
  `com.apple.FinderInfo` (32 bytes), `com.apple.system.Security` (ACL), `com.apple.quarantine`,
  `com.apple.metadata:*`, `com.apple.lastuseddate#PS` `[YAL]`. The sample root inode carries an undocumented
  embedded xattr `purgeable-drecs-fixed` (4 bytes) `[SAMPLE]`.

### 8.7 Symbolic links `[PDF p.72, 97]` `[LRW symlink.c]` `[CK xattr.c]` `[SAMPLE]`

Inode `mode & S_IFMT == S_IFLNK`; the target path is the value of xattr `com.apple.fs.symlink` — UTF-8,
**NUL-terminated** (LRW rejects a target that is empty or not NUL-terminated), flagged
`XATTR_DATA_EMBEDDED | XATTR_FILE_SYSTEM_OWNED` (0x6 in the sample: 25 bytes "a_directory/another_file\0"). The
inode has no dstream. Targets are POSIX paths (`/`-separated, absolute targets refer to the Mac's root).
Report symlink size = target length without the NUL `[inferred]`.

Firmlinks (`com.apple.fs.firmlink`) are macOS-internal volume-group glue; treat as plain directories `[inferred]`.

### 8.8 Hard links `[PDF p.76, 115-116]`

```text
j_sibling_key_t     { j_key_t hdr; u64 sibling_id; }                    // hdr.obj_id = inode number
j_sibling_val_t     { u64 parent_id; u16 name_len; u8 name[]; }         // name_len includes NUL
j_sibling_map_key_t { j_key_t hdr; }                                    // hdr.obj_id = sibling_id
j_sibling_map_val_t { u64 file_id; }                                    // the inode number
```

A file with `nlink > 1` has several `DIR_REC`s (possibly in different directories) with the same `file_id`, each
carrying a `DREC_EXT_TYPE_SIBLING_ID` xfield; one `SIBLING_LINK` record per link under the inode, one `SIBLING_MAP`
per sibling id. The inode's `parent_id` and name xfield describe the *primary* link (lowest sibling id)
`[PDF p.76, 115]`. A reader resolving paths top-down needs none of the sibling records: follow the drec's `file_id`.
They are only needed to enumerate all names of an inode. Directories cannot be hard-linked on APFS `[memory]`.
Windows mapping: report `nlink` as NumberOfLinks and the inode number as the file index so tools see one file `[inferred]`.

### 8.9 Snapshots `[PDF p.117-121]`

Snapshot metadata tree: `apfs_snap_meta_tree_oid` (class per `apfs_snap_meta_tree_type`; physical in samples),
B-tree with fs-style keys:

```text
j_snap_metadata_key_t { j_key_t hdr; }          // type 1, obj_id = snapshot xid
j_snap_metadata_val_t {
    u64 extentref_tree_oid;    // physical
    u64 sblock_oid;            // physical block of the volume superblock copy for this snapshot
    u64 create_time; u64 change_time;
    u64 inum;
    u32 extentref_tree_type;
    u32 flags;                 // SNAP_META_PENDING_DATALESS 0x1, SNAP_META_MERGE_IN_PROGRESS 0x2
    u16 name_len; u8 name[];   // NUL-terminated UTF-8
}
j_snap_name_key_t { j_key_t hdr; u16 name_len; u8 name[]; }   // type 11, obj_id = ~0 & OBJ_ID_MASK
j_snap_name_val_t { u64 snap_xid; }
snap_meta_ext_t   { u32 sme_version; u32 sme_flags; u64 sme_snap_xid; uuid sme_uuid; u64 sme_token; }
```

Reading a snapshot `[inferred from PDF p.44, 117 and LRW's `apfs_switch_to_snapshot`; not verified on a sample]`:
read the superblock copy at `sblock_oid` (physical, type FS, magic APSB), take its `apfs_root_tree_oid`, and resolve
it and all fs-tree children through the **current volume omap** with `xid = snapshot xid` (omap lookup picks the
newest mapping ≤ that xid; the omap is shared by the live volume and all snapshots `[LRW super.c comment]`).

Presence of snapshots does **not** affect reading the live state. `apfs_num_snapshots` tells how many exist.
Time Machine local snapshots are named `com.apple.TimeMachine.YYYY-MM-DD-HHMMSS.local` `[memory]`.
Phase 1 `[inferred]`: ignore snapshots (optionally list names).

### 8.10 Which records make up an object `[PDF p.71-72]`

| Object | Records |
|---|---|
| Regular file | 1 INODE; 0..n XATTR; DSTREAM_ID + FILE_EXTENT… keyed by `private_id` if it has data; SIBLING_LINK/MAP if hard-linked; a DIR_REC under each parent |
| Directory | 1 INODE; XATTRs; DIR_REC for every child (keyed by this directory's inode number); optional DIR_STATS |
| Symlink | 1 INODE; XATTR `com.apple.fs.symlink` |
| Device/FIFO/socket | 1 INODE (RDEV xfield for devices) |

---

## 9. Metadata mapping (timestamps, modes, flags, names → Windows)

### 9.1 Timestamps `[PDF p.75, 77]`

`u64` nanoseconds since 1970-01-01 00:00:00 UTC, no leap seconds (PDF types them as unsigned; `[YAL]` reads signed —
values before 1970 are not expected; treat ≥ 2^63 as invalid `[inferred]`).

```text
FILETIME (100-ns ticks since 1601-01-01 UTC) = apfs_ns / 100 + 116_444_736_000_000_000        [inferred, standard]
```
Mapping: `create_time` → CreationTime, `mod_time` → LastWriteTime, `access_time` → LastAccessTime,
`change_time` → ChangeTime. 0 = unset (drec `date_added` may be 0).

### 9.2 Mode `[PDF p.99-100]`

`mode_t` = u16. `S_IFMT` 0o170000; `S_IFIFO` 0o010000, `S_IFCHR` 0o020000, `S_IFDIR` 0o040000, `S_IFBLK` 0o060000,
`S_IFREG` 0o100000, `S_IFLNK` 0o120000, `S_IFSOCK` 0o140000, `S_IFWHT` 0o160000. Low 12 bits: standard POSIX
permission bits (setuid 0o4000, setgid 0o2000, sticky 0o1000, rwxrwxrwx) `[memory: POSIX]`.
Cross-check `mode >> 12` against the drec `DT_*` type; on mismatch trust the inode `[inferred]`.

Windows `[inferred]`: IFDIR → FILE_ATTRIBUTE_DIRECTORY; IFREG → normal file; IFLNK → reparse point
(IO_REPARSE_TAG_SYMLINK; relative targets map directly with `/`→`\`, absolute Mac targets cannot resolve — expose
but do not follow) or present as a small file, configurable; FIFO/CHR/BLK/SOCK/WHT → hide or expose as zero-length
files. No owner-write bit → may map to FILE_ATTRIBUTE_READONLY (moot for a read-only mount).

### 9.3 BSD flags `bsd_flags` `[PDF p.76 → chflags(2)]`, values `[YAL]` `[LRW apfs_raw.h]` `[memory: sys/stat.h]`

| Value | Name | Windows mapping `[inferred]` |
|---|---|---|
| 0x00000001 | UF_NODUMP | — |
| 0x00000002 | UF_IMMUTABLE ("locked" in Finder) | READONLY |
| 0x00000004 | UF_APPEND | — |
| 0x00000008 | UF_OPAQUE | — |
| 0x00000020 | **UF_COMPRESSED** | content is in decmpfs (§10); do *not* expose as FILE_ATTRIBUTE_COMPRESSED necessarily |
| 0x00000040 | UF_TRACKED | — |
| 0x00000080 | UF_DATAVAULT | — |
| 0x00008000 | UF_HIDDEN | HIDDEN |
| 0x00010000 | SF_ARCHIVED | — |
| 0x00020000 | SF_IMMUTABLE | READONLY |
| 0x00040000 | SF_APPEND | — |
| 0x00080000 | SF_RESTRICTED (SIP) | — |
| 0x00100000 | SF_NOUNLINK | — |
| 0x40000000 | SF_DATALESS (iCloud placeholder) | OFFLINE / RECALL_ON_DATA_ACCESS `[memory]` |

Also hide names starting with `.` (optional, user setting) — e.g. `.DS_Store`, `.fseventsd`, `.Spotlight-V100`,
`.Trashes`, `._*` `[inferred]`.

### 9.4 Names → Windows `[inferred]` unless tagged

APFS: UTF-8, ≤ 255 bytes, any code point except NUL and `/`; stored **as the application wrote them** (APFS preserves
normalization; it does not force NFD like HFS+), compared normalization-insensitively and (default) case-insensitively
`[PDF p.69, 79]`.

1. Convert UTF-8 → UTF-16 without changing normalization (round-trip fidelity). Mac software frequently produces
   NFD names (`e` + U+0301); Windows shows them correctly but treats NFC and NFD as different names — lookups coming
   from Windows must go through APFS-style normalized comparison (§8.4), not byte comparison.
2. Characters illegal in Win32 names: `\ : * ? " < > |` and U+0001–U+001F. Map each to the Unicode private-use
   code point U+F000 + char (the convention used by SFM/macOS SMB and WSL), and map back on lookup. `:` matters most:
   Finder shows `/` for a stored `:`. A trailing space or dot is also not representable in Win32: map the final
   ` `→U+F028, `.`→U+F029 `[memory: SFM mapping]`.
3. Reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1-9`, `LPT1-9`, with or without extension) are legal on
   APFS; at the NT API level they are usable, Win32 apps may trip — expose unchanged (WinFsp serves them) and document.
4. Case: on a case-sensitive APFS volume two names may differ only by case (or only by normalization on a
   normalization-sensitive one). Expose the volume as case-sensitive to WinFsp in that case; otherwise Windows apps
   will see only one of them.
5. A 255-byte UTF-8 name is ≤ 255 UTF-16 units → always fits NTFS-style 255-unit component limits. Paths may exceed
   MAX_PATH; use long-path-aware APIs.
6. Invalid UTF-8 in a name (corruption): surface with U+FFFD replacement but keep it listable; never panic.
7. uid/gid (`owner`, `group`): 501 = first Mac user, 99 = "unknown" (used on external disks with "ignore ownership")
   `[SAMPLE: uid 99/gid 99 on files]`. Do not attempt SID mapping in phase 1.

---

## 10. Transparent compression (decmpfs)

The PDF does not document compression at all. Sources: `[XNU decmpfs.h]`, `[LRW compress.c]`, `[CK compress.c]`,
`[FUSE Decmpfs.cpp]`, `[YAL]`. **Not verified on a sample by me** (the dfVFS images have no compressed files).

### 10.1 Detection

A file is compressed iff `bsd_flags & UF_COMPRESSED (0x20)` **and** it has an xattr `com.apple.decmpfs`
(`DECMPFS_XATTR_NAME`). The inode then has no data stream (or an empty one); the logical size is in the decmpfs
header (and in `uncompressed_size` when `INODE_HAS_UNCOMPRESSED_SIZE`). `[inferred]` If the flag is set but the
xattr is missing or malformed, fail the read with an I/O error rather than returning the (empty) data fork.
macOS hides `com.apple.decmpfs` and (for compressed files) `com.apple.ResourceFork` from user-visible xattr lists.

### 10.2 Header — 16 bytes at the start of the xattr value `[XNU decmpfs.h decmpfs_disk_header]`

| Off | Size | Type | Field |
|---|---|---|---|
| 0 | 4 | u32 LE | `compression_magic` = `DECMPFS_MAGIC` 0x636d7066 → bytes on disk `66 70 6d 63` = "fpmc" `[YAL]` |
| 4 | 4 | u32 LE | `compression_type` |
| 8 | 8 | u64 LE | `uncompressed_size` |
| 16 | … | | `attr_bytes[]` (payload for the "in attribute" types) |

`MAX_DECMPFS_XATTR_SIZE` = 3802 `[XNU decmpfs.h]`. (`[CK xattr.c]` contains a signature check that looks inverted;
ignore it — the magic is as above.)

### 10.3 Types `[YAL]` `[LRW compress.c]` `[CK compress.c]` `[FUSE]`

| Type | Data location | Codec |
|---|---|---|
| 1 | in xattr after header | none (`CMP_Type1`, raw bytes) `[XNU]` — rare |
| 3 | in xattr | zlib |
| 4 | resource fork | zlib, 64 KiB chunks |
| 5 | — | "sparse"/dedup-in-generation-store; content is zeros `[YAL, uncertain]` |
| 7 | in xattr | LZVN |
| 8 | resource fork | LZVN, 64 KiB chunks |
| 9 | in xattr | none (stored) |
| 10 | resource fork | none (stored), 64 KiB chunks |
| 11 | in xattr | LZFSE |
| 12 | resource fork | LZFSE, 64 KiB chunks |
| 13 | in xattr | LZBITMAP |
| 14 | resource fork | LZBITMAP, 64 KiB chunks |
| 0x80000001 | — | `DATALESS_CMPFS_TYPE`: dataless (cloud-evicted) file; no content on disk `[XNU]` |
| 0x80000002 | — | `DATALESS_PKG_CMPFS_TYPE` `[XNU]` |

Odd types (3, 7, 9, 11, 13): the whole file is one chunk stored in the xattr after the 16-byte header (the xattr
itself may be embedded or — rarely — a stream xattr; read it generically). Even types: the data is in the xattr
`com.apple.ResourceFork` (usually a stream xattr), split into chunks of `0x10000` uncompressed bytes (last chunk
shorter); `num_chunks = ceil(uncompressed_size / 65536)`. A compressed chunk is at most 0x10001 bytes.

Unknown type, or dataless type → `[inferred]` return a clear error for reads (for dataless: mark the file
OFFLINE and fail reads); still list the file with its `uncompressed_size`.

### 10.4 Per-chunk payload encodings `[LRW compress.c]` `[FUSE Decmpfs.cpp]` `[YAL]`

| Codec | Rule for one chunk `c[0..n)` → up to 65536 bytes |
|---|---|
| zlib (3/4) | if `c[0] == 0x78`: standard zlib stream (RFC 1950; 2-byte header, deflate, Adler-32). Else if `(c[0] & 0x0F) == 0x0F` (typically 0xFF): stored, output = `c[1..n)` |
| LZVN (7/8) | if `c[0] == 0x06`: stored, output = `c[1..n)`. Else raw LZVN stream |
| stored (9/10) | output = `c[1..n)` (first byte is a marker, 0xCC observed `[FUSE]` `[YAL]`) |
| LZFSE (11/12) | if `c[0] == 0x62` ('b' of a `bvx?` block magic): LZFSE stream. Else (0xFF observed): stored, output = `c[1..n)` |
| LZBITMAP (13/14) | if `c[0] == 0x5A` ('Z', "ZBM" header): LZBITMAP stream. Else if `(c[0] & 0x0F) == 0x0F`: stored, `c[1..n)` |

Always verify that a chunk decodes to exactly the expected length (65536, or the remainder for the last chunk).

Codec references:
- zlib/DEFLATE: RFC 1950/1951.
- LZFSE and LZVN: Apple's open reference implementation https://github.com/lzfse/lzfse (BSD-3-Clause). LZFSE
  streams are sequences of blocks with magics `bvx-` (uncompressed), `bvx1`/`bvx2` (LZFSE v1/v2), `bvxn` (LZVN
  block), `bvx$` (end of stream) `[memory — verify against lzfse_internal.h]`. decmpfs LZVN (7/8) is the **raw**
  LZVN opcode stream without a `bvxn` wrapper `[LRW compress.c + lzfse usage]`.
- LZBITMAP: no public specification; `[LRW]` ships a reverse-engineered decoder (`libzbitmap`, GPL). Appears on
  recent macOS system files `[inferred]`; unlikely on user documents. Phase 1: return "unsupported compression".

### 10.5 Resource-fork containers

**(a) zlib type 4 — classic resource-fork wrapper** `[LRW compress.c]` `[CK compress.c]` `[FUSE]` `[YAL]`

```text
offset 0, BIG-endian:  u32 data_offs (normally 0x100);  u32 mgmt_offs;  u32 data_size;  u32 mgmt_size
at data_offs:          u32 (big-endian per YAL; size of the data block — ignore)
at data_offs + 4:      u32 LE num_chunks
then num_chunks × { u32 LE offset; u32 LE size }
chunk k bytes = fork[ data_offs + 4 + offset_k  ..  + size_k )
```
Followed by a 50-byte resource-map footer (big-endian, contains "cmpf") which readers ignore `[YAL]`.
**CONFLICT:** `[YAL]` words the chunk offsets as relative to "start of data + 20" and gives the header as 260 bytes;
LRW, apfsck and apfs-fuse all use `data_offs + 4 + offset` as above. Use the latter; validate `num_chunks` against
`ceil(size/65536)` and every range against the fork size.

**(b) LZVN 8, LZFSE 12, LZBITMAP 14 — offset table** `[LRW compress.c]` `[FUSE]` `[YAL]`

```text
offset 0:  u32 LE offs[num_chunks + 1]         // offs[0] == 4*(num_chunks+1); offs[num_chunks] == end of data
chunk k bytes = fork[ offs[k] .. offs[k+1] )
```

**(c) stored type 10 — CONFLICT:** `[LRW compress.c]` parses it with the zlib-style wrapper (a); `[FUSE]` and `[YAL]`
with the offset table (b). `[inferred]` Disambiguate at run time: if the first big-endian u32 is 0x00000100 and the
header is self-consistent (`data_offs + data_size == mgmt_offs`, `mgmt_offs + mgmt_size == fork size`) use (a),
else (b). Needs a real sample.

### 10.6 Reader recipe

```text
size = hdr.uncompressed_size
read(off, n): for each chunk index k covering the range: locate chunk bytes (xattr payload or fork table),
              decode per §10.4, copy the slice. Cache the decoded chunk (LRU) — random access re-decodes 64 KiB units.
```
Report file size = `uncompressed_size`; allocation size = xattr/fork size rounded up.

---

## 11. GPT and locating the container

Sources: `[PDF p.25]` (type GUID), `[FUSE GptPartitionMap.cpp]`, UEFI spec `[memory]`, parse verified on dfVFS
`apfs_encrypted.dmg` `[SAMPLE]`.

1. Logical sector size: try 512, then 4096 (external SSDs behind USB bridges may expose 4096). In an image file there
   is no device hint: probe for the signature at byte 512 then 4096.
2. GPT header at LBA 1 (92 bytes used):

| Off | Size | Field |
|---|---|---|
| 0 | 8 | signature "EFI PART" (u64 LE 0x5452415020494645) |
| 8 | 4 | revision 0x00010000 |
| 12 | 4 | header size (92) |
| 16 | 4 | header CRC-32 (IEEE, zlib-style; computed over `header size` bytes with this field zeroed) |
| 20 | 4 | reserved |
| 24 | 8 | my LBA |
| 32 | 8 | alternate (backup) LBA |
| 40 | 8 | first usable LBA |
| 48 | 8 | last usable LBA |
| 56 | 16 | disk GUID |
| 72 | 8 | partition entry array LBA (usually 2) |
| 80 | 4 | number of entries (usually 128) |
| 84 | 4 | entry size (usually 128) |
| 88 | 4 | entry array CRC-32 (over number × size bytes) |

3. Entry (128 bytes): type GUID [0..16), unique GUID [16..32), `u64 first_lba` @32, `u64 last_lba` @40 (inclusive),
   `u64 attributes` @48, UTF-16LE name[36] @56.
4. APFS type GUID `7C3457EF-0000-11AA-AA11-00306543ECAC` (`APFS_GPT_PARTITION_UUID` `[PDF p.25]`). GUIDs are stored
   mixed-endian: **bytes on disk `EF 57 34 7C 00 00 AA 11 AA 11 00 30 65 43 EC AC`** `[FUSE]` `[SAMPLE]`.
5. Container byte range: offset = `first_lba × sector`, length = `(last_lba − first_lba + 1) × sector`. All APFS block
   numbers are relative to that offset. Confirm "NXSB" at offset + 32. Require `nx_block_count × nx_block_size ≤ length`
   `[inferred]`.
6. Robustness `[inferred]`: validate both CRCs; if the primary header is bad use the backup at the last LBA; require
   `entry size ≥ 128`, `number of entries ≤ 1024`. LBA 0 holds a protective MBR (type 0xEE). A Mac-formatted external
   disk typically has: EFI System Partition (type `C12A7328-F81F-11D2-BA4B-00A0C93EC93B`, ~200 MiB; absent on small
   media) + one APFS partition `[memory]`. There can be several APFS partitions — enumerate all.
7. Fallback for bare container images (no GPT, e.g. dfVFS `apfs.raw`): if "NXSB" is at byte 32 of the image, the image
   is the container `[SAMPLE]`.

Sample GPT `[SAMPLE]`: 512-byte sectors, header CRC ok, array CRC ok, entry 0 type `ef57347c…`, LBA 40..8151,
name "disk image" → container at byte 0x5000.

Other APFS-related type GUIDs (not containers; ignore): Apple APFS Recovery `52637672-7900-11AA-AA11-00306543ECAC`,
Apple APFS Preboot/ISC `69646961-6700-11AA-AA11-00306543ECAC` (internal Apple-silicon disks) `[memory]`.

---

## 12. Undocumented / ambiguous areas, source conflicts, and post-2020 changes

### 12.1 Conflicts and PDF errors (consolidated)

| # | Topic | PDF says | Reality / other sources | Resolution |
|---|---|---|---|---|
| 1 | `J_DREC_HASH_MASK` | 0xfffff400 `[p.79]` | 0xfffffc00 `[LRW]` `[SAMPLE]` | use 0xfffffc00 |
| 2 | `xf_used_data` | includes metadata `[p.108]` | padded values only `[LRW]` `[SAMPLE]` | parse by count; cross-check only |
| 3 | `nx_fs_oid` targets | described as B-trees `[p.32]` | volume superblocks `[p.26]` `[SAMPLE]` | superblocks |
| 4 | `om_tree_oid` | "virtual" `[p.45]` | physical `[LRW]` `[SAMPLE]` | follow `om_tree_type` |
| 5 | `apfs_snap_meta_tree_oid` | "virtual" `[p.55]` | physical `[SAMPLE]` | follow `*_tree_type` |
| 6 | `APFS_FS_FLAGS_VALID_MASK` | two definitions `[p.61/63]` | — | don't validate by mask |
| 7 | incompat supported mask | omits SEALED `[p.70]` | — | own table §6.3 |
| 8 | file-extent flags | none `[p.104]` | 0x01, 0x02 `[LRW]` | ignore flags, clamp to size |
| 9 | `APFS_TYPE_MAX_VALID` | 13 `[p.87]` | 12 `[LRW]` | 13 |
| 10 | hashed-tree child value | oid + 64-byte hash `[p.133]` | 8+32 bytes, child = oid + root oid `[LRW]` | unverified; sealed only |
| 11 | drec hash bit split | 10/22 `[p.78]` | 11/21 `[YAL]` | 10/22 `[SAMPLE]` |
| 12 | decmpfs zlib fork offsets | — | +4 `[LRW/CK/FUSE]` vs "+20" `[YAL]` | +4 |
| 13 | decmpfs type 10 container | — | wrapper `[LRW]` vs offset table `[FUSE/YAL]` | sniff; needs sample |
| 14 | xattr dstream size | 48 total `[p.106]` | "8 + 48" `[YAL]` | 48 total |
| 15 | timestamps signedness | unsigned `[p.75]` | signed `[YAL]` | unsigned, reject ≥ 2^63 |

### 12.2 Things the Apple reference does not document

- The exact Fletcher-64 variant (§1.4) — from implementations, verified.
- Non-contiguous checkpoint areas: B-tree layout details (§3.1) — unknown; unsupported everywhere.
- Unicode version and exact case-folding/normalization tables behind the name hash (§8.4).
- Transparent compression entirely (§10); LZBITMAP codec; decmpfs types 5, 0x8000000x.
- Hardware/per-file encryption (iOS, T2, Apple silicon); only software (FileVault-on-external) is described
  `[PDF p.135]`. External encrypted disks use the documented scheme: container keybag at `nx_keylocker` (AES-XTS
  wrapped with the container UUID), volume keybag, KEK/VEK unwrap with RFC 3394 and PBKDF2 `[PDF p.135-149]` — a
  later phase.
- Sealed-volume tree addressing and hash layout details (§5.4); how the root hash is computed over the tree.
- Space manager details relevant only to writers; reaper; Fusion (partly documented).
- Superblock fields after 0x420, incompat bits 0x40/0x80/0x100, fs flags 0x80/0x100/0x200, inode flag 0x2000000,
  drec flags 0x200/0x800, xattr flag 0x10 (all seen by `[LRW]`; names invented).
- The `purgeable-drecs-fixed` xattr; purgeable records; "doc-id tree"; "secondary fsroot" (`apfs_sec_root_tree_oid`).
- Dataless files / snapshots semantics (iCloud Drive "optimised storage").
- Behaviour of `cpm_fs_oid`, `nx_ephemeral_info` contents beyond [0].

### 12.3 What changed on disk after the 2020-06-22 reference

Apple has published **no** revision of the reference since 2020-06-22 `[PDF p.179]`; everything below is from
reverse engineering or observation.

APFS version numbers (in `apfs_formatted_by`/`apfs_modified_by` strings and `nx_newest_mounted_version`) `[EL
https://eclecticlight.co/2026/07/22/understand-apfs-version-numbers/ and
https://eclecticlight.co/2024/08/22/dual-booting-your-mac-with-multiple-versions-of-apfs/]`:

| macOS | APFS version | Noted change `[EL]` |
|---|---|---|
| 10.13 | 748.x | first release; basic volume roles; no Fusion |
| 10.14 | 945.x | Fusion Drive support |
| 10.15 | 1412.x | volume groups (System + Data), roles Data/Backup/Prelogin, firmlinks |
| 11 | 1677.x | Signed System Volume (sealed volumes, §6.5); Apple silicon; Time Machine to APFS (`BACKUP` role) |
| 12 | 1933.x → 1934.x (12.3+) | paired Recovery volume on Apple silicon |
| 13 | 2142.x | (probably) trimmed/sparse disk images |
| 14 | 2235.x → 2236.x (14.4+) | — |
| 15 | 2313.x → 2317.x → 2332.x | — |
| 26 | 2632.x → 2811.x (26.4+) | — |

Evidence of concrete on-disk additions:

| Change | Evidence | Impact on a reader |
|---|---|---|
| Sealed volumes, `INTEGRITY_META`, `FEXT_TREE`, `FILE_INFO`, hashed/no-header B-trees (macOS 11) | `[PDF p.150-158, 179]` (added in the last revision) | system volumes only; detect and refuse/RO |
| `apfs_superblock_t` grew past 0x420 (doc-id index/tree fields, secondary fs root) | `[LRW apfs_raw.h]`; non-zero bytes at 0x420/0x42C on a macOS 12 (1933.61.1) volume, zero on 10.14 `[SAMPLE]` | none, if unknown tail is ignored |
| incompat 0x40 ("PFK"), 0x80 (extent preallocation flag), 0x100 (secondary fsroot); extent flag 0x02 | `[LRW apfs_raw.h, super.c]` (author's observations on newer macOS; names invented) | 0x80: tolerate (clamp to size). 0x40/0x100: refuse until understood |
| fs flags 0x80/0x100/0x200; inode flag 0x2000000; drec flags 0x200/0x800; xattr flag 0x10 | `[LRW apfs_raw.h]` | ignore unknown bits |
| LZBITMAP decmpfs types 13/14 | `[LRW compress.c]` `[YAL]` | unsupported codec → clean error |
| `purgeable-drecs-fixed` xattr on root | `[SAMPLE]` (macOS 12) | ignore |
| Fresh volumes still use `NX_INCOMPAT_VERSION2`, 4096-byte blocks, contiguous checkpoint areas, same object/B-tree layouts | macOS 12 sample `[SAMPLE]`; `[LRW README]` claims to mount volumes from current macOS | core format has been stable since 10.13 |

I found **no evidence** of a change to the container superblock, checkpoint, omap, B-tree node or core fs-record
layouts between macOS 11 and macOS 26, but I also could not obtain an image written by macOS 14–26 to prove it.
**Action:** the first thing to do with a real target disk is a read-only structural dump (features, flags, record
types seen, unknown bits) before trusting the mount; the design must fail closed on unknown *incompatible* bits and
tolerate unknown optional bits/fields.

---

## 13. Test images

### 13.1 Public sample images

| Image | Where | Licence | Content | Checked |
|---|---|---|---|---|
| `apfs.raw` (4,153,344 bytes; SHA-256 `E3E3ADCBBF189403D892B013D6CBA155F2E58E42FF5EB541EC681C37A91A3F29`) | https://github.com/log2timeline/dfvfs/tree/main/test_data | Apache-2.0 (repo `LICENSE`) | bare container (no GPT), 4096-byte blocks, 1 case-insensitive volume "apfs_test" made by newfs_apfs 1933.61.1; 4 checkpoints; dirs, 6 small files, a symlink, an embedded xattr, a stream xattr (resource fork) | fully parsed `[SAMPLE]` |
| `apfs_encrypted.dmg` (4,194,304 bytes; raw despite the name) | same | Apache-2.0 | GPT (512-byte sectors) + APFS partition at LBA 40; volume "SingleVolume", ONEKEY-encrypted, APFS 945.200.129 | GPT + container + superblock parsed; tree is ciphertext `[SAMPLE]` |
| plaso / dfImageTools / libfsapfs test data | https://github.com/log2timeline/plaso, https://github.com/libyal/libfsapfs | Apache-2.0 / LGPL-3.0+ | libyal generates its images with scripts on a Mac (`tests/` / `utils`), mostly not committed | not checked |
| apfsprogs `mkapfs` output | https://github.com/linux-apfs/apfsprogs | GPL-2.0 tool; its output is your data | tiny containers created on Linux (not Apple-written; good for fuzz seeds only) | not checked |
| apfs-fuse / linux-apfs issue attachments | GitHub issues | unclear | avoid (no licence) | — |

The dfVFS password for the encrypted image is in the dfVFS test sources (`apfs_encrypted` tests) `[memory]`; not needed for phase 1.

None of the public images covers compression, hard links, snapshots, case-sensitive volumes, non-ASCII names or
multi-level B-trees. **Own images made on the user's Mac are required** — and are the only way to test the exact
macOS version that formats the real disks.

### 13.2 Creating images on a Mac

All commands below are standard macOS tools, written from general knowledge `[memory]` — **I could not run them**;
check each against `man hdiutil`, `man diskutil`, `man ditto`, `man tmutil` on the Mac.

```sh
# Case-insensitive (default) APFS, GPT layout, raw read/write image
hdiutil create -size 200m -fs APFS -volname TestCI -layout GPTSPUD -type UDIF ci.dmg
# Case-sensitive
hdiutil create -size 200m -fs "Case-sensitive APFS" -volname TestCS -layout GPTSPUD -type UDIF cs.dmg
# Encrypted VOLUME inside a plain image (what an encrypted external disk looks like):
hdiutil create -size 200m -fs APFS -volname Plain -layout GPTSPUD -type UDIF enc.dmg
hdiutil attach enc.dmg                      # note the /dev/diskN of the APFS container
diskutil apfs addVolume diskN APFS Secret -passphrase 'test-only-passphrase'
#   (do NOT use `hdiutil create -encryption`: that encrypts the image file, not the APFS volume)

hdiutil attach ci.dmg                       # mounts at /Volumes/TestCI
cd /Volumes/TestCI
echo hello > plain.txt
mkdir -p dir/sub && echo x > "dir/sub/ÄÖÜ é – ñ.txt" && echo y > "UPPER lower.TXT"
ln plain.txt hardlink.txt                   # hard link (nlink 2, sibling records)
ln -s dir/sub rel-symlink ; ln -s /Volumes/TestCI/plain.txt abs-symlink
cp -c plain.txt clone.txt                   # clone (shared extents)
dd if=/dev/zero of=sparse.bin bs=1m seek=64 count=1    # hole then 1 MiB of data
mkfile -n 50m sparse2.bin                              # fully sparse
xattr -w user.small hello plain.txt                    # embedded xattr
head -c 100000 /dev/urandom > big.attr && xattr -w user.big "$(base64 < big.attr)" plain.txt   # stream xattr (>3804 bytes)
# decmpfs: type 3 (tiny file, in xattr) and type 4 (zlib, resource fork)
ditto --hfsCompression /usr/share/dict/words words-zlib.txt
printf 'tiny compressible aaaaaaaaaaaaaaaa' > t.txt && ditto --hfsCompression t.txt tiny-zlib.txt
#   LZVN/LZFSE (types 7/8/11/12): copy any Apple-compressed system file preserving compression, e.g.
ditto /System/Library/CoreServices/SystemVersion.plist sysfile.plist ; ls -lO sysfile.plist   # shows "compressed"
#   or use the third-party `afsctool -T LZFSE` (not Apple; optional)
for i in $(seq 1 5000); do : > "many/f$i" 2>/dev/null || { mkdir -p many; : > "many/f$i"; }; done   # multi-level B-tree, hash collisions
chflags hidden hidden.txt 2>/dev/null; touch locked.txt && chflags uchg locked.txt
# snapshot of this volume (macOS 10.15+/11+; if unsupported use: tmutil localsnapshot, which snapshots eligible volumes)
diskutil apfs snapshot /Volumes/TestCI -name snap1 2>/dev/null || tmutil localsnapshot
echo after-snapshot > post.txt
cd / && diskutil apfs listSnapshots /Volumes/TestCI
hdiutil detach /Volumes/TestCI

# Convert any .dmg to a flat raw image (GPT + partitions) for the Windows side:
hdiutil convert ci.dmg -format UDTO -o ci_raw        # produces ci_raw.cdr = raw bytes
# Ground truth to compare against (run while mounted):
find /Volumes/TestCI -print0 | xargs -0 stat -f '%i %p %l %u %g %z %m %N' > manifest.txt
find /Volumes/TestCI -type f -exec shasum -a 256 {} + > hashes.txt
# Image of a REAL external disk without touching it (read-only, on the Mac):
diskutil list ; sudo dd if=/dev/rdiskN of=disk.img bs=1m status=progress    # disk unmounted (diskutil unmountDisk), never mounted rw
```

Uncertain items in this block: the exact `diskutil apfs snapshot` verb (may not exist on all versions),
`-passphrase` spelling for `addVolume`, `-layout GPTSPUD` with `-fs APFS` — verify on the Mac.

Test matrix to build `[inferred]`: {case-insensitive, case-sensitive} × {empty, small, 5000-entry directory, deep
tree} + compression (3, 4, 7, 8, 11, 12) + hard links + symlinks + clones + sparse + large xattrs + snapshot +
encrypted (must be refused cleanly) + an image that was force-detached mid-write (checkpoint fallback) + a
bit-flipped copy (checksum rejection). Compare against `manifest.txt` / `hashes.txt`.

### 13.3 How the `[SAMPLE]` facts were obtained

A ~200-line stdlib-only Python script implementing §1.4, §3.3, §4.3, §5.1, §6.1, §7–§8 of this document was run
over the two dfVFS images (downloaded to a temporary folder outside this repository). Results: every object checksum
verified; checkpoint ring layout, omap lookup, node geometry (including backward value offsets and root
`btree_info_t`), volume superblock offsets, xfields layout, drec hash (14 names), symlink xattr, stream xattr and GPT
parse all matched this specification. Not covered by samples: multi-level trees, non-fixed non-leaf nodes,
compression, hard links, sparse/clone, snapshots, sealed volumes, non-ASCII hashing, block sizes ≠ 4096,
non-contiguous checkpoint areas.

---

## 14. Read-path summary (phase 1)

```text
image → GPT (§11) → APFS partition(s) → block 0 (§2.3) → checkpoint scan + validation (§3.3) → nx_superblock S
S.nx_incompatible_features check (§2.2)
container omap (§4) at S.nx_omap_oid
for each S.nx_fs_oid[i] ≠ 0: volume superblock (§6.1) → classify: encrypted / sealed / unsupported-incompat / OK
OK volume: volume omap → fs-tree root (§6.6)
  stat(inode)        : INODE record → j_inode_val_t + xfields (name, dstream size)             §8.1-8.3
  readdir(dir)       : iterate (dir, DIR_REC, *)                                                 §8.4
  lookup(dir, name)  : hash → candidates → normalized compare → fallback scan                    §8.4
  read(file)         : decmpfs? → §10 ; else extents by private_id, holes = zeros, clamp to size §8.5
  readlink           : xattr com.apple.fs.symlink                                                §8.7
  listxattr/getxattr : (inode, XATTR, *) ; embedded or stream                                    §8.6
Every metadata block: Fletcher-64 + type/oid/xid checks; every offset/length bounds-checked; unknown → error, never guess.
The device/image is opened read-only; nothing is ever written.
```
