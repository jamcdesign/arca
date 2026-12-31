# APFS write implementation specification

Scope: everything a **writer** needs on top of `docs/apfs-read-spec.md` (called **RS** below) to create, delete and
rename files and directories, write and truncate file data, and set times and xattrs on an APFS volume, committing
each batch as one crash-safe transaction that macOS `fsck_apfs` accepts.

Target: unencrypted, non-sealed, single-device containers on external USB SSDs, block size 4096, formatted by
macOS 13–27, normally with zero snapshots. Everything outside that target is refused (§7).

This document does not repeat RS. Structure layouts already given there are referenced as "RS §n". Read RS §1–§5
first.

**Status warning.** Apple documents the on-disk structures but not a write procedure. The space-manager and reaper
chapters of Apple's reference are bare structs (15 and 7 "No overview available" entries). Most of the *behaviour*
below is therefore taken from one independent implementation (linux-apfs-rw) and its checker (apfsck). That is one
source lineage, not two. Items that rest on it alone are tagged `[LRW-only]`; treat them as "known to pass
`fsck_apfs` in that project's tests", not as Apple-confirmed. §10 lists everything UNVERIFIED.

## 0. Sources, tags, trust order

Tags from RS §0 are reused (`[PDF p.N]`, `[LRW file]`, `[CK file]`, `[SAMPLE]`, `[inferred]`, `[memory]`). New ones:

| Tag | Meaning |
|---|---|
| `[MK file]` | apfsprogs `mkapfs`, `master`, https://github.com/linux-apfs/apfsprogs/tree/master/mkapfs (and `lib/parameters.c`). |
| `[LRW#n]` | linux-apfs-rw issue or pull request n, https://github.com/linux-apfs/linux-apfs-rw/issues/n. |
| `[LRW c:hash]` | linux-apfs-rw commit (short hash), https://github.com/linux-apfs/linux-apfs-rw/commit/hash. |
| `[CK c:hash]` | apfsprogs commit. |
| `[LRW-only]` | Behaviour known only from linux-apfs-rw/apfsprogs (same author). Not confirmed by Apple or a second lineage. |
| **UNVERIFIED** | I could not confirm it from two independent sources. |

How the sources were read (this pass, 2026-12-30): the `master` source files of linux-apfs-rw (`transaction.c`,
`spaceman.c`, `object.c`, `super.c`, `btree.c`, `node.c`, `inode.c`, `dir.c`, `xattr.c`, `extents.c`, `apfs_raw.h`,
`apfs.h`) and apfsprogs (`apfsck/*.c`, `mkapfs/spaceman.c`, `mkapfs/btree.c`, `lib/parameters.c`) were read as text.
Apple's PDF (2020-06-22) was read from a page-marked text extraction; figures were not available. The issue tracker
and commit log were read through a summarising fetcher, so commit hashes and quoted wording in §8 should be
re-checked before being cited elsewhere. Line numbers are not given because `master` moves.

Sources I tried and could **not** read: Hansen & Toolan, *Decoding the APFS file system* (ScienceDirect returned
HTTP 403); Jonas Plum's blog (host did not resolve; his `apfs.ksy` README calls the post deprecated); Levin's
`apfs.pdf` (no text extraction). The ERNW whitepaper 65 (Dewald & Plum, 2018) was read: it has layout tables only
and says of the reaper "Its purpose is yet unknown." No researcher write-up I could open describes commit ordering,
free-queue semantics or the reaper. Sylve's and Khatri's material was not located.

Trust order when sources disagree, and why:

1. **A real image written by macOS** (`[SAMPLE]`) — it is the ground truth.
2. **apfsck's checks** — each one was tuned until official images passed, so a check is an observed invariant of
   macOS-written volumes. Where apfsck is *lenient* it proves nothing.
3. **linux-apfs-rw's write behaviour** — it shows one way that passes `fsck_apfs`. It is not evidence of what
   macOS itself does, and its author marks many guesses (quoted where relevant).
4. **Apple's PDF** for semantics of documented fields. It loses to 1–3 on the specific errata in RS §12.1.

Licence note (same as RS): the GPL sources were read for facts. Do not copy their code.

---

## 1. Transaction model

### 1.1 What a transaction is

- One transaction = one new **checkpoint** with transaction id `xid = nx_next_xid` of the checkpoint it is built on
  (= that superblock's `o_xid + 1`) `[CK super.c "next transaction id is wrong."]`. xids never repeat or go back
  `[PDF p.12]`.
- Nothing on disk is modified in place `[PDF p.10]`. A transaction only writes to: blocks that are free in the
  previous checkpoint's allocation state, the next slots of the two checkpoint rings, and (at clean unmount) block 0.
- The transaction becomes real when its `nx_superblock_t` is durably in the descriptor ring. Before that, the
  previous checkpoint is the file system `[PDF p.8]`.
- A writer may batch any number of file-system operations into one transaction. For flash wear, batch aggressively
  (§1.9).

### 1.2 Copy-on-write rules per storage class

Skip rule common to all: an object whose `o_xid` already equals the current `xid` was created or copied in this
transaction and is modified in memory without another copy `[LRW object.c apfs_read_object_block]`.

| Class | Copy-on-write procedure | Who must be updated |
|---|---|---|
| Physical (omap object, omap tree nodes, extentref nodes, snap-meta nodes, CIB, CAB) | Allocate a new block (§2.5); copy; set `o_oid = new block`, `o_xid = xid`; queue the old block for freeing (§2.6) | The referrer, which holds the block number: parent node's child pointer (and so on up to the root), then the owner field (`om_tree_oid`, `nx_omap_oid`, `apfs_omap_oid`, `apfs_extentref_tree_oid`, `apfs_snap_meta_tree_oid`, the spaceman's cib address array) `[LRW node.c apfs_query_join_transaction; super.c]` |
| Virtual (volume superblock, fs-tree nodes) | Allocate a new block; copy; keep `o_oid`; set `o_xid = xid`; update the object map (§3); queue the old block for freeing unless a snapshot needs it | Nobody else: parents refer to the oid, which did not change `[LRW btree.c apfs_omap_lookup_block_with_xid]` |
| Ephemeral (spaceman, reaper, reap lists, free-queue tree nodes) | No copy. Keep in memory, modify in place, rewrite **all** of them into the data ring at every commit with `o_xid = xid` (§1.4) | The checkpoint map of the new checkpoint |
| Headerless blocks (chunk bitmaps, internal-pool bitmaps, file data) | Chunk bitmap: new block in the internal pool (§2.5). IP bitmap: new slot in its ring (§2.7). File data: §5.6 | `ci_bitmap_addr`; the `sm_ip_bitmap_offset` array; file-extent records |

Consequences worth knowing before designing the cache:

- Touching any fs-tree leaf copies the leaf and its ancestors (each is virtual, each needs a new omap record), which
  dirties the volume omap leaf path and root (physical), so `om_tree_oid` changes, so the volume `omap_phys_t` is
  copied, so `apfs_omap_oid` changes, so the volume superblock is copied (virtual, in the *container* omap), so the
  container omap path and `omap_phys_t` are copied, so `nx_omap_oid` changes. The minimum non-ephemeral cost of any
  transaction is therefore 6 blocks on a small volume: volume superblock, volume omap object + root, fs-tree root,
  container omap object + root. linux-apfs-rw states the same figure `[LRW transaction.c comment in
  apfs_transaction_has_room]`.
- The object header checksum (RS §1.4) is computed once, when the block is serialised at commit
  `[LRW c:0e42d32 "Defer all checksum writes until transaction commit"]`.
- "When writing a new object to disk, fill all unused space in the block with zeros" `[PDF p.10]`.

### 1.3 Checkpoint areas as rings

Fields are in RS §2.1; ring layout in RS §3.1–3.2. Let `D = nx_xp_desc_blocks & 0x7fffffff`,
`A = nx_xp_data_blocks & 0x7fffffff`. Refuse to write if bit 31 of either is set (RS §3.1, §7 here).

For the checkpoint being written (values go into the **new** superblock), with `prev` = the superblock it is built on
`[LRW transaction.c apfs_write_ephemeral_objects]`:

```text
desc_index = prev.nx_xp_desc_next                 // first descriptor slot of the new checkpoint
data_index = prev.nx_xp_data_next                 // first data slot of the new checkpoint
map blocks  → descriptor slots desc_index, desc_index+1, … (mod D), one per checkpoint_map_phys_t
superblock  → descriptor slot (desc_index + n_map_blocks) mod D          // always the last block
desc_len   = n_map_blocks + 1
data_len   = total blocks of all ephemeral objects
desc_next  = (desc_index + desc_len) mod D
data_next  = (data_index + data_len) mod A
```

Invariants checked by apfsck (all exact) `[CK super.c parse_main_super, parse_cpoint_map, parse_cpoint_map_blocks,
parse_filesystem]`:

- `desc_index < D`, `desc_next < D`, `data_index < A`, `data_next < A`, `data_len ≤ A`.
- `(data_index + data_len) mod A == data_next` — "wrong length for checkpoint data."
- `nx_xp_desc_len == number of map blocks + 1` — "wrong checkpoint descriptor block count."
- The descriptor slots from `desc_index` to `desc_next` contain whole, valid checkpoints and nothing else — "bad
  index for checkpoint descriptors." With the scheme above that range is exactly the one new checkpoint.
- Mappings, taken in order across all map blocks, place the objects **consecutively with no gaps, starting at
  `data_base + data_index`**, each following the previous one's last block, wrapping modulo `A` — "out of order or
  with holes.", "overlap or have holes.", "object index outside valid range."
- An object may itself wrap around the end of the data ring (its blocks are consecutive modulo `A`)
  `[LRW transaction.c "Somewhat surprisingly, objects can wrap around"]` `[CK c:d7c51ee]`.
- No oid mapped twice; `cpm_paddr != 0`; `cpm_size` a non-zero multiple of the block size; `cpm_pad == 0`;
  `cpm_fs_oid == 0` (non-zero is reported as unknown).
- Every map block: `o_oid` = its own block number, type `0x4000000c`, subtype 0, `o_xid` = checkpoint xid, flags
  only `CHECKPOINT_MAP_LAST`, set on the last map block and only there. `cpm_count ≤ (4096 − 40) / 40 = 101`.
- Every ephemeral object read through the map: `o_xid == checkpoint xid` — "not part of latest transaction."
  `[CK object.c read_ephemeral_object]`. This is why unchanged ephemeral objects are rewritten too.

**This ordering rule is not cosmetic.** linux-apfs-rw once left a gap in the data area for a multi-block spaceman;
macOS mounted the volume and, in the author's words, was "silently discarding my final transaction"
`[LRW c:dfdafd2]`. mkapfs output with out-of-order mappings was likewise not accepted by Apple's driver although
`fsck_apfs` passed `[CK c:19b8d6d]`. So macOS validates the newest checkpoint more strictly than `fsck_apfs` does
and falls back **silently**.

Ring-overlap rule `[inferred; LRW uses a cruder bound]`: the new checkpoint must not overwrite any slot of the
checkpoint it is built on, or a crash mid-commit leaves no valid checkpoint. Since the new ranges start right after
the previous ones, the requirement is

```text
desc_len_new ≤ D − prev.nx_xp_desc_len      and      data_len_new ≤ A − prev.nx_xp_data_len
```

linux-apfs-rw instead refuses when `desc_len` reaches `D/4` or `data_len` reaches `A/4`
`[LRW transaction.c "I need to put some sort of a limit or else the rings could wrap around and corrupt
themselves"]`. Use the stricter of the two. The number of ephemeral objects grows only with free-queue tree nodes
(§2.6); if the limit is near, commit early and let the queues drain.

Order of the ephemeral objects in the data ring: keep the order in which they were mapped in the checkpoint you
loaded, and append objects created in this transaction (new free-queue nodes) at the end
`[LRW transaction.c: list order = read order]`. ERNW observed that the area "starts with the spaceman". Whether
macOS requires a particular order beyond contiguity is **UNVERIFIED**.

Sizes seen: spaceman is 1 block on small containers and more on large ones (linux-apfs-rw supports at most 2 and
reports larger as unsupported) `[LRW transaction.c apfs_read_single_ephemeral_object]`; every other ephemeral
object is one block `[CK super.c "Large non-spaceman ephemeral objects"]`. Write the code for any `cpm_size`.

### 1.4 What the new `nx_superblock_t` contains

Start from a byte copy of the superblock you mounted from and change only:

| Field | New value |
|---|---|
| `nx_o.o_xid` | `xid` |
| `nx_o.o_cksum` | recomputed last |
| `nx_next_xid` | `xid + 1` |
| `nx_next_oid` | advanced by one for every new virtual or ephemeral object created `[PDF p.12, 30]` |
| `nx_xp_desc_next/index/len`, `nx_xp_data_next/index/len` | §1.3 |
| `nx_omap_oid` | new block of the container `omap_phys_t` if it was copied |
| `nx_flags` | clear `NX_RESERVED_2` (0x2) — "remove it when modifying the container"; preserve `NX_RESERVED_1` `[PDF p.36-37]` |

Never change: `nx_newest_mounted_version` — "Other implementations of the Apple File System must not modify this
field" `[PDF p.35]`; `nx_uuid`; the area sizes and bases; `nx_spaceman_oid` and `nx_reaper_oid` (ephemeral oids are
stable); `nx_fs_oid[]`; `nx_ephemeral_info`; `nx_max_file_systems`; the fusion, keybag and EFI fields; `nx_test_*`
(must stay zero). `nx_counters[]` are debugging aids; no rule requires updating them, and apfsck excludes them
(and `nx_flags`) when comparing block 0 with the checkpoint `[PDF p.33]` `[CK super.c main_super_compare]` — leave
them unchanged.

The superblock's `o_oid` stays 1 and its type `0x80000001`.

### 1.5 Commit sequence and barriers

"FLUSH" below means a device cache flush that returns only when the device reports everything previously written
is on stable media (SCSI SYNCHRONIZE CACHE / the OS primitive that issues it). Apple documents no flush sequence —
the words "flush" and "barrier" do not occur in the PDF. The sequence is the one linux-apfs-rw adopted after it was
shown to lose 39 of 40 fsync points without it `[LRW transaction.c apfs_checkpoint_end]` `[LRW#137]`, and it follows
from the format.

```text
commit(xid):
  PREPARE (memory only)
   1. Apply every pending inode/record change to the trees.
   2. Push the last cached freed range into its free queue (§2.6).
   3. Rotate the dirty internal-pool bitmap blocks (§2.7). This edits the spaceman, so it must come
      before step 5 and after step 2 (a freed range may lie in the internal pool).   [LRW transaction.c]
   4. Finalise spaceman counters (§2.9) and the volume superblock (§5.11).
   5. Lay out the ephemeral objects and build the checkpoint map blocks (§1.3); set o_xid = xid on every
      ephemeral object; build the new nx_superblock in memory (§1.4) but DO NOT write it.
   6. Compute Fletcher-64 for every object block being written.
  PHASE A — everything except the superblock, in any order
   7. Write: file data blocks; all new physical/virtual object blocks; chunk bitmap blocks; internal-pool
      bitmap blocks; ephemeral objects into the data ring; checkpoint map blocks into the descriptor ring.
   8. Wait for all writes to complete. Any error → abort (§1.8).
   9. FLUSH.                                   ← barrier 1
  PHASE B — the commit point
  10. Write the nx_superblock block to descriptor slot (desc_index + desc_len − 1) mod D.
  11. FLUSH.                                   ← barrier 2
  12. Only now report success for any fsync/flush/close that was waiting, and only now treat blocks freed in
      this transaction as eligible for release in the next one.
```

Why each barrier is required:

- **Barrier 1.** Without it a reordering drive cache can persist the superblock before the blocks it points to. The
  superblock then has a valid checksum and the highest xid. macOS verifies the map blocks and ephemeral objects of
  the checkpoint it picks (§1.7) but nothing proves it verifies every omap and fs-tree node at mount; a checkpoint
  whose ephemeral part landed but whose tree nodes did not would be accepted and be corrupt. Barrier 1 turns
  "superblock valid" into "everything it references is durable".
- **Barrier 2.** Without it the commit may be lost after success was reported (durability, not consistency).
- Do not substitute FUA on the superblock write for barrier 2 unless you have proved the bridge honours it; USB
  bridges commonly do not `[research_notes/…/apfs_write_safety.md §6]`. Explicit flushes on both sides are the
  portable form.
- If the device reports that it has no volatile write cache the flushes are cheap; issue them anyway.

State after a power cut at each point:

| Cut during | Newest superblock with a valid checksum | Result |
|---|---|---|
| steps 1–9 | previous | Previous checkpoint, intact: nothing it references was written to (§1.2, ring-overlap rule). Blocks written in phase A are garbage in free space and in unused ring slots. |
| step 10, block torn | previous (new one fails Fletcher-64) | Same. A 4096-byte block spans eight 512-byte sectors on 512e media, so tearing is possible; the checksum is what makes the write atomic. |
| after 10, before 11 completes | previous or new | Either is complete and consistent. |
| after 11 | new | New checkpoint. |

Things that would break this and are therefore forbidden: reusing a block freed in the *current* transaction
(§2.6); writing block 0 before barrier 2; writing the superblock in the same batch as phase A; reusing in phase A
any ring slot of the previous checkpoint.

### 1.6 Block 0

Block 0 holds a copy of the container superblock used only to find the descriptor area; it "is typically a copy
of the latest container superblock, assuming the device was properly unmounted" `[PDF p.8]`.

- linux-apfs-rw rewrites block 0 only when the last volume of a read-write container is unmounted, as a plain
  buffered write of the in-memory superblock `[LRW super.c apfs_make_super_copy]`. It once skipped the copy in one
  unmount path and had to fix it `[LRW c:177a0fe]`.
- apfsck treats `block0.o_xid != latest.o_xid` as the signature of an unclean unmount (reported only with its
  crash option), and otherwise requires block 0 to equal the checkpoint superblock byte for byte except the
  checksum, `nx_counters` and `nx_flags` `[CK super.c main_super_compare]`.
- A bad block 0 after an unclean unmount is tolerated by readers `[LRW c:9ae07db]`.

Rule: at **clean unmount/eject only**, after the final commit's barrier 2, write block 0 as a byte copy of the
superblock just committed (the six `nx_xp_*` index fields are meaningless there `[PDF p.31-32]`; copying them is
what apfsck expects), then FLUSH. Never write block 0 mid-session: it is the one in-place overwrite in the design,
and a torn block 0 costs the reader its only pointer to the descriptor area (RS §2.3 falls back to scanning with
care, macOS's behaviour with a torn block 0 is **UNVERIFIED**). Whether macOS itself refreshes block 0 more often
than at unmount is **UNVERIFIED**.

The area geometry (`nx_xp_desc_base/blocks`, `nx_xp_data_base/blocks`, block size, uuid) never changes, so a stale
block 0 always still locates the rings.

### 1.7 What macOS does at mount

Documented `[PDF p.26-27]`: read block 0; locate the descriptor area; among the `nx_superblock_t` copies there
take the one with the largest xid whose magic and checksum are good; its map blocks are the checkpoint; read the
ephemeral objects it lists into memory; "if any is malformed, the whole checkpoint is malformed" — go back and use
an older one.

Observed through third-party output `[LRW c:dfdafd2]` `[CK c:19b8d6d]`: a newest checkpoint whose mappings are
not contiguous and in order is dropped without any message and the previous checkpoint is mounted. That matches
the documented fallback and shows the validation includes map layout, not only checksums.

Not known (**UNVERIFIED**): how many older checkpoints macOS will walk back; whether it validates anything beyond
map blocks and ephemeral objects; whether it runs `fsck_apfs -q` on attach of an uncleanly unmounted external disk;
what it does when block 0 is torn.

Half-written checkpoint, summarised: macOS ignores it and mounts the previous one. It does not "repair" it; the
blocks stay allocated-or-free according to the previous checkpoint's spaceman, so nothing leaks.

Consequences for this writer at mount:

1. Run RS §3.3 with step 6e **mandatory** (read and verify every ephemeral object; you need them all in memory
   anyway).
2. If the superblock with the highest xid *and a valid checksum* fails any later validation step, mount
   **read-only**. That is not the signature of a torn commit (a torn commit has no valid superblock for that xid);
   it is corruption, or a layout this code does not understand.
3. If it validates, the write session starts from it. Leftover phase-A blocks of an aborted transaction need no
   cleanup: they are free according to the mounted spaceman and their ring slots will be overwritten by the next
   commit, which reuses the same xid.

### 1.8 Abort

linux-apfs-rw tried to undo aborted transactions in memory, found it never worked, and now treats any failure
inside a transaction as fatal for writing: the container goes read-only until remount `[LRW c:781e002]`
`[LRW transaction.c apfs_transaction_abort]`.

Rule: on any I/O error, allocation failure or internal inconsistency after the first tree modification of a
transaction, discard all in-memory state, never write the superblock, and switch the mount to read-only. The disk
is still at the previous checkpoint.

Because an abort discards every operation batched in the transaction, **validate preconditions before the first
modification** (name exists / does not exist, directory empty, space available, value sizes). linux-apfs-rw turned
a failed `setxattr(XATTR_REPLACE)` on a missing attribute into a read-only mount and lost an unrelated earlier
operation exactly this way `[LRW#134]`.

Space reservation: refuse to start an operation unless free space covers a generous bound. linux-apfs-rw uses 128
blocks for space-consuming operations, 20 for deletions, and 6 for a bare sync, compared against
`sm_dev[SD_MAIN].sm_free_count` `[LRW apfs.h APFS_REG_ROOM, APFS_DEL_ROOM, APFS_SYNC_ROOM]`. Add the data blocks
the operation itself needs. Also respect `apfs_fs_quota_block_count` when non-zero ("exceeded allocation quota.")
`[CK super.c]`.

### 1.9 When to commit (flash wear)

Every commit writes, at minimum: 6 tree/omap/superblock blocks (§1.2), the whole spaceman (1–2 blocks), the reaper
(1), both free-queue roots (2), at least one map block, the superblock, the internal-pool bitmap block, and one
chunk bitmap plus one CIB per chunk touched — about 15 blocks (60 KiB) for an operation that changes one byte.
Committing per operation is therefore the dominant wear source; linux-apfs-rw commits on a 100 ms timer after the
last operation plus thresholds `[LRW transaction.c apfs_transaction_commit]`.

Recommended policy `[inferred]`:

- Commit on: explicit flush of a handle or the volume; eject/dismount; an idle timer of a few seconds since the
  last modification; a ceiling on dirty blocks held in memory; and the capacity triggers of §2.6 and §2.7.
- Do not write access times (§5.10). Do not issue TRIM/UNMAP in the first version. Create holes instead of writing
  zeros when a file is extended (§5.6). Prefer allocating in chunks already dirtied by this transaction (§2.5).
- Data written but not yet committed is lost on power cut, like any write-back cache. State that in user
  documentation and make "flush" cheap to request.

---

## 2. Space manager

### 2.1 `spaceman_phys_t` `[PDF p.161-162]` (struct only; semantics from `[LRW spaceman.c]` `[CK spaceman.c]` `[MK spaceman.c]`)

Ephemeral object, type `0x80000005`, subtype 0, located through `nx_spaceman_oid`. Offsets computed from the
field order in the PDF and matching `[LRW apfs_raw.h]`:

| Off | Size | Type | Field | Meaning |
|---|---|---|---|---|
| 0x000 | 32 | obj_phys_t | `sm_o` | |
| 0x020 | 4 | u32 | `sm_block_size` | must equal `nx_block_size` |
| 0x024 | 4 | u32 | `sm_blocks_per_chunk` | must be `8 × block_size` = 32768 (one bitmap block per chunk; a chunk is 128 MiB) |
| 0x028 | 4 | u32 | `sm_chunks_per_cib` | must be `(block_size − 40) / 32` = 126 |
| 0x02C | 4 | u32 | `sm_cibs_per_cab` | must be `(block_size − 40) / 8` = 507 |
| 0x030 | 48 | spaceman_device_t | `sm_dev[SD_MAIN]` | §2.2 |
| 0x060 | 48 | spaceman_device_t | `sm_dev[SD_TIER2]` | all zero without Fusion |
| 0x090 | 4 | u32 | `sm_flags` | `SM_FLAG_VERSIONED` 0x1 — common on current volumes; then `sm_version`/`sm_struct_size`/`sm_datazone` are valid |
| 0x094 | 4 | u32 | `sm_ip_bm_tx_multiplier` | must be 16 (`SPACEMAN_IP_BM_TX_MULTIPLIER`) |
| 0x098 | 8 | u64 | `sm_ip_block_count` | internal pool size in blocks; = 3 × (chunks + cibs + cabs) |
| 0x0A0 | 4 | u32 | `sm_ip_bm_size_in_blocks` | blocks needed for one bitmap of the pool = ceil(`sm_ip_block_count` / 32768) |
| 0x0A4 | 4 | u32 | `sm_ip_bm_block_count` | size of the IP-bitmap ring = 16 × `sm_ip_bm_size_in_blocks`; ≤ 0xfffe |
| 0x0A8 | 8 | i64 | `sm_ip_bm_base` | first block of the IP-bitmap ring |
| 0x0B0 | 8 | i64 | `sm_ip_base` | first block of the internal pool |
| 0x0B8 | 8 | u64 | `sm_fs_reserve_block_count` | sum of volume reservations; do not change |
| 0x0C0 | 8 | u64 | `sm_fs_reserve_alloc_count` | do not change |
| 0x0C8 | 40 | spaceman_free_queue_t | `sm_fq[SFQ_IP]` | §2.6 |
| 0x0F0 | 40 | spaceman_free_queue_t | `sm_fq[SFQ_MAIN]` | |
| 0x118 | 40 | spaceman_free_queue_t | `sm_fq[SFQ_TIER2]` | all zero without Fusion |
| 0x140 | 2 | u16 | `sm_ip_bm_free_head` | §2.7 |
| 0x142 | 2 | u16 | `sm_ip_bm_free_tail` | |
| 0x144 | 4 | u32 | `sm_ip_bm_xid_offset` | byte offset in this object of `u64 xid[sm_ip_bm_size_in_blocks]` |
| 0x148 | 4 | u32 | `sm_ip_bitmap_offset` | byte offset of `u16 slot[sm_ip_bm_size_in_blocks]` |
| 0x14C | 4 | u32 | `sm_ip_bm_free_next_offset` | byte offset of `u16 free_next[sm_ip_bm_block_count]` |
| 0x150 | 4 | u32 | `sm_version` | only with `SM_FLAG_VERSIONED` |
| 0x154 | 4 | u32 | `sm_struct_size` | only with `SM_FLAG_VERSIONED`; apfsck requires it to equal the full struct size (0x9D8 = 2520) |
| 0x158 | 2176 | spaceman_datazone_info_phys_t | `sm_datazone` | allocation zones; undocumented; preserve bytes |

The variable-length arrays live inside the same object after the fixed struct, at the offsets the fields give; the
object may span several blocks to hold them `[MK spaceman.c spaceman_size]`. The scheme of locating them by offset is
not in Apple's PDF; both open implementations credit libfsapfs for it. apfsck requires each offset to be aligned
(8 for u64 arrays, 2 for u16), at or after the end of the fixed struct, and inside the object.

`spaceman_device_t` (48 bytes): `u64 sm_block_count; u64 sm_chunk_count; u32 sm_cib_count; u32 sm_cab_count;
u64 sm_free_count; u32 sm_addr_offset; u32 sm_reserved; u64 sm_reserved2;`
`sm_addr_offset` = byte offset in the spaceman of `u64 addr[]`: the block numbers of the CIBs, or of the CABs when
`sm_cab_count != 0`.

Fixed relations apfsck enforces (a writer never changes these, but must refuse a container where they fail):
`sm_chunk_count == ceil(sm_block_count / 32768)`; `sm_cib_count == ceil(sm_chunk_count / 126)`;
`sm_cab_count == ceil(sm_cib_count / 507)`, except that a result of 1 is stored as 0 ("CABs are not used unless at
least one can be filled"); main + tier2 block counts == `nx_block_count`; reserved fields zero.
So CABs exist only above 507 CIBs = 63 882 chunks ≈ 7.8 TiB at 4096-byte blocks. linux-apfs-rw refuses such
containers outright ("large devices are not supported") `[LRW spaceman.c apfs_read_spaceman_dev]`.

### 2.2 Chunk-info blocks, CABs and bitmaps `[PDF p.159-160]` `[CK spaceman.c]`

`chunk_info_block_t` — **physical** object, type `0x40000007`, subtype 0, stored in the internal pool:

| Off | Size | Field |
|---|---|---|
| 0x00 | 32 | `cib_o` (`o_oid` = own block number) |
| 0x20 | 4 | `cib_index` — index of this CIB on the device |
| 0x24 | 4 | `cib_chunk_info_count` — 126 except possibly in the last CIB |
| 0x28 | 32×n | `cib_chunk_info[]` |

`chunk_info_t` (32 bytes): `u64 ci_xid; u64 ci_addr; u32 ci_block_count; u32 ci_free_count; i64 ci_bitmap_addr;`

- `ci_addr` = first block of the chunk = `chunk_number × 32768`; chunks are consecutive from 0.
- `ci_block_count` = 32768 except in the device's last chunk. `CI_COUNT_MASK` 0x000fffff, upper bits reserved
  `[PDF p.163]`: mask when reading, preserve the upper bits when writing.
- `ci_free_count` = number of zero bits among the first `ci_block_count` bits of the bitmap — exact
  ("wrong count of free blocks.").
- `ci_bitmap_addr` = block (in the internal pool) of the chunk's bitmap, or **0 meaning the whole chunk is free**
  and no bitmap block exists.
- `ci_xid` = transaction that last changed this chunk's bitmap; never 0.
- xid rules: every `ci_xid ≤ cib_o.o_xid`, and `cib_o.o_xid == max(ci_xid)` in that CIB ("Cib only changes if a
  chunk changes"); `cib_o.o_xid ≤ spaceman xid`.

`cib_addr_block_t` — physical, type `0x40000006`: `cab_o`, `u32 cab_index`, `u32 cab_cib_count`,
`i64 cab_cib_addr[]`. Same xid rule one level up (`cab_o.o_xid == max` of its CIBs' xids). Out of scope (§7).

Chunk bitmap block: 4096 bytes, **no object header**, no checksum. Bit `i` (byte `i/8`, bit `i%8`, i.e.
little-endian bit order) describes block `ci_addr + i`. **1 = allocated, 0 = free** `[CK spaceman.c
bmap_mark_as_used, count_chunk_free]` `[LRW spaceman.c]`. Not stated in the PDF.

What must be marked allocated in the main bitmap `[CK]` `[MK spaceman.c make_main_alloc_bitmap]`: block 0; the
whole descriptor area; the whole data area; the whole IP-bitmap ring; the whole internal pool (permanently,
regardless of the pool's own bitmap); every object block and data extent reachable from the latest checkpoint
(and from snapshots); every range still sitting in the main free queue; keybag and other container ranges.
apfsck rebuilds this bitmap from scratch and requires **byte equality** with the on-disk chunk bitmaps
("bad allocation bitmap."), and reports "A block is used twice." on any double reference. So a leaked block and a
doubly-used block are both detected.

### 2.3 Ephemeral versus physical, at a glance

| Structure | Storage | Where it lives | Checksummed |
|---|---|---|---|
| `spaceman_phys_t` | ephemeral | checkpoint data ring | yes |
| Free-queue B-tree nodes (IP and main) | ephemeral | checkpoint data ring | yes |
| `nx_reaper_phys_t`, `nx_reap_list_phys_t` | ephemeral | checkpoint data ring | yes |
| CIB, CAB | physical | internal pool | yes |
| Chunk bitmap blocks | headerless | internal pool | no |
| Internal-pool bitmap blocks | headerless | IP-bitmap ring (`sm_ip_bm_base`), which is *outside* the pool | no |
| `checkpoint_map_phys_t` | physical | descriptor ring | yes |
| `nx_superblock_t` | "ephemeral" oid 1, but stored in the descriptor ring `[PDF p.13]` | descriptor ring, block 0 | yes |

### 2.4 The two allocators

There are two disjoint allocation domains:

1. **Main**: every block of the device, described by chunk bitmaps. Used for file data and all physical/virtual
   objects of the container and volumes.
2. **Internal pool (IP)**: `sm_ip_block_count` blocks at `sm_ip_base`, described by the IP bitmap. Used only for the
   space manager's own on-disk metadata: chunk bitmap blocks, CIBs, CABs. Its size is exactly three times the
   number of such blocks that can ever exist — "The internal pool has enough blocks to map the container exactly
   3 times" `[LRW transaction.c]` `[CK spaceman.c "wrong size of internal pool."]`.

A block address tells you its domain: `sm_ip_base ≤ b < sm_ip_base + sm_ip_block_count` → IP. A freed range must
lie entirely in one domain ("internal pool is overrun.").

### 2.5 Allocating a main block `[LRW spaceman.c apfs_spaceman_allocate_block, apfs_chunk_alloc_free]`

```text
alloc_main() → block number
  pick a chunk c with ci_free_count > 0                       // policy below
  cib  = CIB holding c;   ci = cib.chunk_info[c mod 126]

  // 1. bitmap block for this chunk, writable in this transaction
  if ci.ci_bitmap_addr == 0:                                   // chunk was entirely free
        bm_blk = ip_alloc();  bitmap = 4096 zero bytes
  else if ci.ci_xid < xid:                                     // bitmap belongs to an older transaction
        bitmap = read(ci.ci_bitmap_addr)
        bm_blk = ip_alloc()
        fq_insert(SFQ_IP, ci.ci_bitmap_addr, 1)                // old copy freed via the IP free queue
  else: bm_blk = ci.ci_bitmap_addr; bitmap = cached copy       // already ours

  // 2. CIB writable in this transaction
  if cib.o_xid < xid:
        new_cib_blk = ip_alloc()
        fq_insert(SFQ_IP, old_cib_blk, 1)
        cib.o_oid = new_cib_blk;  cib.o_xid = xid
        spaceman.addr[cib_index] = new_cib_blk                 // array at sm_dev[SD_MAIN].sm_addr_offset

  // 3. the allocation itself
  i = index of a zero bit below ci.ci_block_count;  set bit i
  ci.ci_xid = xid;  ci.ci_free_count −= 1;  ci.ci_bitmap_addr = bm_blk
  sm_dev[SD_MAIN].sm_free_count −= 1
  return ci.ci_addr + i

ip_alloc() → block number
  find a zero bit b < sm_ip_block_count in the in-memory IP bitmap; set it; mark that bitmap block dirty
  return sm_ip_base + b                                        // "internal pool seems full" if none → abort
```

Notes:

- The CIB copy and the bitmap copy each happen at most once per chunk/CIB per transaction; later allocations in the
  same chunk edit the cached blocks.
- Extent allocation: find a run of zero bits and set them together, updating the counts by the run length. Runs may
  not cross a chunk boundary in one bitmap operation, but a file extent may span chunks if the runs are adjacent.
- Policy `[inferred]`: prefer chunks already dirtied in this transaction (no extra bitmap/CIB copy, less wear),
  then the chunk after the file's last extent (contiguity), then first fit. linux-apfs-rw simply scans, taking
  metadata from the high end and data from the low end "to limit fragmentation".
- Never return a block for which `nx_blocked_out_prange` applies (§7 refuses such containers anyway).
- Allocation zones (`sm_datazone`): undocumented. linux-apfs-rw ignores them and allocates anywhere
  `[LRW spaceman.c "Undocumented feature, but it's too common to refuse to mount"]`; apfsck only sanity-checks the
  boundaries. Preserve the bytes. Whether macOS minds allocations outside its zones is **UNVERIFIED**; no bug
  report says it does.
- A chunk that becomes entirely free again may keep its bitmap block; reverting `ci_bitmap_addr` to 0 is not
  required by apfsck `[LRW-only]`.

### 2.6 Freeing, and the free queues `[PDF p.160]` (struct) `[LRW spaceman.c]` `[CK spaceman.c]`

A freed block is **not** cleared in its bitmap. It is recorded in a free queue and stays marked allocated until a
later transaction releases it. That is what protects the previous checkpoint: a block freed in transaction N is
still referenced by checkpoint N−1, which is the file system if N's commit is cut short. apfsck's comment: "These
blocks are free, but still not marked as such. The point seems to be the preservation of recent checkpoints."

`spaceman_free_queue_t` (40 bytes): `u64 sfq_count; u64 sfq_tree_oid; u64 sfq_oldest_xid;
u16 sfq_tree_node_limit; u16 sfq_pad16; u32 sfq_pad32; u64 sfq_reserved;`

| Field | Invariant (all exact in apfsck) |
|---|---|
| `sfq_count` | total number of **blocks** (not records) queued — "wrong block count." |
| `sfq_tree_oid` | ephemeral oid of the queue's B-tree root |
| `sfq_oldest_xid` | smallest `sfqk_xid` in the tree, or 0 when the tree is empty — "oldest xid is wrong." |
| `sfq_tree_node_limit` | maximum node count of the tree; a function of container size (below); never change; node count must not exceed it |
| pads / reserved | zero |

Node limits `[MK lib/parameters.c]` (apfsck requires equality): IP queue `3 × (chunks + 751) / 1127 − 1`, with 2
promoted to 3; main queue 512 for containers of 4 GiB or more (smaller: a piecewise-linear function of the block
count, again never 2).

The tree: ephemeral nodes, subtype `OBJECT_TYPE_SPACEMAN_FREE_QUEUE` (9), fixed-size KV,
`bt_flags = BTREE_ALLOW_GHOSTS | BTREE_EPHEMERAL` (0x0C; preserve whatever hint bits the volume has),
`bt_key_size` 16, `bt_val_size` 8.

- Key `spaceman_free_queue_key_t { u64 sfqk_xid; i64 sfqk_paddr; }`, ordered by xid then paddr `[PDF p.123]`.
- Value: `u64` block count. A range of exactly **one** block is stored as a **ghost** (key with no value; TOC value
  offset `0xffff`) `[PDF p.130]`. apfsck rejects a stored value of 1 ("value is unnecessary.") and of 0.
- `sfqk_xid` = the transaction in which the range was freed; must be ≤ the checkpoint xid.
- Ranges in the queue must not overlap each other or anything in use (they are added to apfsck's "used" bitmap).
- IP queue holds only ranges inside the pool; main queue only ranges outside it.

Freeing a range:

```text
free_blocks(paddr, count):                                 // never touches a bitmap
  q = SFQ_IP if paddr is in the internal pool else SFQ_MAIN
  insert key (xid, paddr), value count (ghost if count == 1) into q's tree
  sm_fq[q].sfq_count += count
  if sm_fq[q].sfq_oldest_xid == 0: sm_fq[q].sfq_oldest_xid = xid
```

Coalesce before inserting: keep the last freed range in memory and extend it while the next freed range is
adjacent (either side) and in the same domain; insert only when a non-adjacent range arrives or at commit
`[LRW spaceman.c apfs_free_queue_insert]`. Fewer, longer records keep the tree small.

Releasing queued ranges (making them allocatable) — linux-apfs-rw's current policy, at the **start** of every
transaction, for both queues `[LRW spaceman.c apfs_flush_free_queue]` `[LRW c:3682c03]`:

```text
release_old(q):
  while sfq_oldest_xid != 0 and sfq_oldest_xid < xid:      // never the current transaction's own frees
      for each record (x, paddr, count) with x == sfq_oldest_xid:
          for each block b in the range:
              IP queue  : clear b's bit in the IP bitmap; mark that IP bitmap block dirty
              main queue: clear b's bit in its chunk bitmap (copying bitmap and CIB as in §2.5 steps 1–2);
                          ci_free_count += 1; ci_xid = xid; sm_free_count += 1
                          (clearing a bit that is already 0 is corruption → abort)
          remove the record;  sfq_count −= count
      sfq_oldest_xid = xid of the first remaining key, or 0
```

Why this is safe: a range with `sfqk_xid = M < xid` was freed in transaction M, so checkpoint M and every later
committed checkpoint — in particular the one being built on — does not reference it.

What is *not* known: what macOS's own policy is. Its queues are routinely non-empty across several xids on cleanly
unmounted volumes (that is why apfsck handles them), and the ring of **16** IP-bitmap copies
(`sm_ip_bm_tx_multiplier`) suggests it keeps several transactions' worth. linux-apfs-rw's author: "I'm guessing
the official driver keeps multiple transactions going at the same time, that must be why they need a free queue",
and "I never had any real reason" to keep old transactions' blocks. linux-apfs-rw first kept more history, then one
transaction for the IP queue `[LRW c:076e715]`, then none for both `[LRW c:3682c03]`, each time because the
queue trees filled up (it has no B-tree rebalancing). Releasing everything older than the current xid is the
minimum the format needs for crash safety and is what this spec adopts `[LRW-only]`. Cost: a reader that wanted to
mount an *older* checkpoint (RS fallback, `apfs-fuse -o xid=`) may find reused blocks; RS §3.3 already says to fall
back only when the newest checkpoint fails validation.

Non-empty queues at mount are **normal** and are not a reason to refuse (§7). Process them with `release_old`.

Capacity triggers — commit early when any holds `[LRW transaction.c apfs_transaction_need_commit]`:

- IP queue: `sfq_count × 3 > sm_ip_block_count`.
- Main queue: node count of its tree ≥ (`sfq_tree_node_limit` + 1) / 2 and > 1; or `sfq_count` above a ceiling
  (linux-apfs-rw: 10 000 blocks — a crude proxy; the real constraint is the node limit).
- If an insert would need a new node and the tree is already at `sfq_tree_node_limit`: the transaction cannot
  absorb more frees. Check *before* modifying (§6.2 shows how deletes are split).

linux-apfs-rw additionally asserts that after the release at transaction start the main queue tree is back to a
single node.

### 2.7 The internal-pool bitmap and its ring `[CK spaceman.c parse_ip_bitmap_list, check_ip_free_next]` `[LRW spaceman.c]` `[MK spaceman.c]`

The IP bitmap (which pool blocks are in use) is `sm_ip_bm_size_in_blocks` headerless blocks — one for any device
below roughly 1.3 TiB `[LRW c:53a9145]`. Bit polarity as in §2.2; bits at and beyond `sm_ip_block_count` must be
zero ("non-zeroed bitmap.").

These blocks are themselves copy-on-write, inside a dedicated ring of `sm_ip_bm_block_count = 16 ×
sm_ip_bm_size_in_blocks` blocks at `sm_ip_bm_base`. Three arrays inside the spaceman object manage it:

| Array | Element | Meaning |
|---|---|---|
| `slot[i]` at `sm_ip_bitmap_offset`, `i < sm_ip_bm_size_in_blocks` | u16 | ring index (block = `sm_ip_bm_base + slot[i]`) holding the current copy of bitmap block `i` |
| `xid[i]` at `sm_ip_bm_xid_offset` | u64 | transaction that wrote that copy; ≤ checkpoint xid |
| `free_next[j]` at `sm_ip_bm_free_next_offset`, `j < sm_ip_bm_block_count` | u16 | singly linked list of the **free** ring slots: `free_next[j]` = next free slot; `0xffff` for slots in use **and** for the tail |

`sm_ip_bm_free_head` = first free slot; `sm_ip_bm_free_tail` = last. Invariants: walking from head by `free_next`
reaches tail without looping; `free_next[tail] == 0xffff`; every `slot[i]` has `free_next == 0xffff`, is not the
tail, and no two `i` share a slot; number of slots not on the list == `sm_ip_bm_size_in_blocks`. apfsck accepts a
list running in either direction around the ring `[CK c:5e23427]`. The whole ring is marked allocated in the main
bitmap.

Rotation, once per dirty IP bitmap block `i`, at commit (§1.5 step 3) `[LRW spaceman.c apfs_write_single_ip_bitmap]`
`[LRW c:49507c6 "Implement ip bitmap rotation correctly"]`:

```text
xid[i] = xid
old = slot[i]
// free the old slot: append it to the tail of the free list
free_next[sm_ip_bm_free_tail] = old;   sm_ip_bm_free_tail = old          // free_next[old] is already 0xffff
// allocate the head of the free list
new = sm_ip_bm_free_head;   sm_ip_bm_free_head = free_next[new];   free_next[new] = 0xffff
slot[i] = new
write the 4096-byte bitmap to block sm_ip_bm_base + new                   // phase A
```

Freeing to the tail and allocating from the head means the previous checkpoint's copy (now at the tail) is the last
slot to be reused: with 16 slots per bitmap block it survives the next 15 rotations. Sanity-check `new` and the new
head against `sm_ip_bm_block_count`.

Pool blocks (chunk bitmaps, CIBs) are freed through the IP free queue (§2.6) and released into the in-memory IP
bitmap by `release_old`, which is what makes the IP bitmap dirty in almost every transaction.

### 2.8 A complete worked order inside one transaction

```text
begin:   xid = nx_next_xid;  spaceman.o_xid = xid
         release_old(SFQ_IP); release_old(SFQ_MAIN)                       // §2.6
         copy volume superblock, omaps and the fs-tree root lazily on first use (§1.2)
work:    alloc_main / free_blocks as the operations require
commit:  flush the cached freed range → free_blocks
         rotate dirty IP bitmap blocks                                    // §2.7
         write everything (§1.5)
```

### 2.9 Counters that must agree

| Counter | Must equal | Changes when |
|---|---|---|
| `ci_free_count` | zero bits in that chunk's bitmap | bit set (alloc) or cleared (release from queue) |
| `sm_dev[SD_MAIN].sm_free_count` | Σ `ci_free_count` — "bad total number of free blocks." | same moments. **Not** when a range is merely queued |
| `sm_fq[q].sfq_count` | Σ block counts of the queue's records | queue insert / release |
| `sm_fq[q].sfq_oldest_xid` | smallest key xid or 0 | same |
| free-queue tree `bt_key_count`, `bt_node_count` | actual | §4.6 |
| `apfs_fs_alloc_count` (volume) | blocks currently owned by the volume, §5.11 | at allocation and at *logical* free (queue time) |
| `apfs_total_blocks_alloced` / `_freed` | monotonic totals, freed ≤ alloced | same moments |
| `nx_next_oid` | > every virtual and ephemeral oid in use — "unassigned object id" | new fs-tree node, new free-queue node |

Free space to report to the OS: `sm_free_count` (optionally plus both queues' `sfq_count`, which become free one
transaction later) minus reservations.

---

## 3. Object map updates

Structures: RS §4. Two maps matter: the **container** omap (`nx_omap_oid`; maps each volume superblock oid) and the
**volume** omap (`apfs_omap_oid`; maps fs-tree nodes). Both are a physical `omap_phys_t` plus a physical,
fixed-KV B-tree (key 16, value 16; `bt_flags` has `BTREE_PHYSICAL`).

### 3.1 Recording a copy of a virtual object

When virtual object `oid`, currently mapped by record `(oid, x_old) → paddr_old`, is copied to `paddr_new` in
transaction `xid` `[LRW btree.c apfs_omap_lookup_block_with_xid]`:

```text
preserve = (x_old ≤ om_most_recent_snap)          // a snapshot can still see the old version
                                                   // always false when the map has no snapshots
if not preserve:
    replace the record in place: key becomes (oid, xid), value {ov_flags unchanged, ov_size = 4096, ov_paddr = paddr_new}
    free_blocks(paddr_old, 1)
else:
    insert a second record (oid, xid) → {same flags, 4096, paddr_new}; keep (oid, x_old) and its block
    apfs_fs_alloc_count += 1; apfs_total_blocks_alloced += 1        // the volume now owns one more block
```

"Replace in place" changes only the xid half of the key, which cannot change the record's position relative to
other oids; if `(oid, x_old)` is the node's first key, the parent's copy of the key must be updated too (§4.4).

Why the old record must go when no snapshot needs it: apfsck reports any mapping that nothing reads as
"oid-xid combination is never used." and any block reachable twice as "A block is used twice."

New virtual object (new fs-tree node): `oid = nx_next_oid++`; insert `(oid, xid) → {ov_flags 0, ov_size 4096,
paddr}` `[LRW btree.c apfs_create_omap_rec]`.

Deleted virtual object (an fs-tree node that became empty): it was necessarily copied in this transaction first, so
its record is `(oid, xid)`; remove that record and free its block `[LRW node.c apfs_delete_node, btree.c
apfs_delete_omap_rec]`. Any older `(oid, x)` records kept for snapshots stay. Whether macOS instead writes an
`OMAP_VAL_DELETED` placeholder when snapshots exist is **UNVERIFIED**; this spec refuses to write when snapshots
exist (§7), which removes the question.

Object checks that constrain the above `[CK object.c]` `[CK btree.c]`: the block at `ov_paddr` has `o_oid == oid`
and `o_xid == key xid` exactly ("transaction id in omap key doesn't match block"); no two records share
`(oid, xid)`; `ov_flags` within the valid mask, `OMAP_VAL_SAVED` never set, `OMAP_VAL_ENCRYPTED` clear on an
unencrypted volume; `ov_size` a multiple of the block size; keys and values 8-byte aligned inside the node.

### 3.2 The omap tree and `omap_phys_t`

- Nodes are physical: copying a node gives it a new block number, which the parent's 8-byte value must receive,
  recursively to the root; a new root block goes into `om_tree_oid`; that edit requires the `omap_phys_t` to be a
  copy of this transaction, whose new block goes into `apfs_omap_oid` (volume) or `nx_omap_oid` (container)
  `[LRW super.c apfs_read_omap, apfs_map_volume_super]`.
- xid ordering apfsck enforces on omap trees: a node's `o_xid` ≥ the xid of every key in it ("node xid is older
  than key xid.", index nodes included) and ≥ its children's `o_xid` ("xid of node is older than xid of its
  child."). Path copying satisfies both automatically.
- `omap_phys_t` fields a writer touches: `om_o` (new `o_oid`, `o_xid`), `om_tree_oid`. Everything else is preserved:
  `om_flags` (`OMAP_MANUALLY_MANAGED` must be set on the container map and clear on a volume map `[PDF p.49]`),
  `om_tree_type` (must equal the root node's `o_type`), `om_snapshot_tree_type`, `om_snap_count`,
  `om_snapshot_tree_oid`, `om_most_recent_snap`, `om_pending_revert_min/max`.
- `om_most_recent_snap` is the xid of the newest snapshot recorded in this map (0 if none); it is written only by
  snapshot creation `[LRW snapshot.c]`. apfsck: `om_snap_count` == number of keys in the snapshot tree,
  `om_most_recent_snap` == largest key, and both zero when there is no snapshot tree.
- Blocks of omap objects and omap nodes of a volume count toward that volume's `apfs_fs_alloc_count`; the
  container omap's blocks belong to no volume `[CK object.c]`. A plain copy (old freed, new allocated) changes no
  counter; a node split or a deleted node does (§4.6).

### 3.3 The container omap in each transaction

The volume superblock is copied in every transaction that touches the volume, so its container-omap record
`(apfs oid, x_old)` is replaced by `(apfs oid, xid)` each time (the container map never has snapshots, so
`preserve` is always false there) `[LRW super.c apfs_map_volume_super]`. Other volumes' records are untouched.

---

## 4. B-tree modification

Node layout: RS §5.1. Flags and footer: RS §5.2–5.3. This section adds what RS did not need.

### 4.1 Trees a writer modifies

| Tree | Node storage | Node KV | `bt_flags` seen `[MK]`/`[SAMPLE]` | key / value sizes | Children |
|---|---|---|---|---|---|
| Container and volume omap | physical | fixed | 0x10 (mkapfs), 0x12 (macOS sample) | 16 / 16 | block number |
| File-system tree | virtual | variable | 0x40 (mkapfs), 0x42 (macOS sample) | variable; KV not aligned | virtual oid |
| Extent-reference tree | physical | variable | 0x50 | key 8, value 20; KV not aligned | block number |
| Free queues | ephemeral | fixed, ghosts | 0x0C | 16 / 8 or ghost | ephemeral oid |
| Snapshot-metadata tree | physical | variable | 0x50 | — (not modified; §7) | block number |

Never change `bt_fixed` (`bt_flags`, `bt_node_size`, `bt_key_size`, `bt_val_size`): "It doesn't change over time"
`[PDF p.125]`. apfsck does not check the hint bits `BTREE_UINT64_KEYS` and `BTREE_SEQUENTIAL_INSERT`, which is why
mkapfs and macOS differ on 0x2 above. Non-leaf values are always 8 bytes in these trees; fixed-KV key and value
lengths are implied by the tree, not stored (RS §5.3).

Node header rules on write: root has object type `BTREE` (2) and `BTNODE_ROOT`; other nodes type `BTREE_NODE` (3);
subtype = the tree's content type; `BTNODE_LEAF` iff `btn_level == 0`; `BTNODE_FIXED_KV_SIZE` per the table; a
child's level is its parent's minus one; a one-node tree is `ROOT|LEAF`. `BTNODE_CHECK_KOFF_INVAL` never on disk.
`btn_table_space.off` is always 0 (apfsck requires it).

### 4.2 Recommended strategy: rebuild the node

Editing a node in place means maintaining two free lists, a growable table of contents and compaction. All of that
exists for the benefit of an implementation that edits nodes in place. A writer may instead
**parse → edit a vector of (key, value) records → serialise a fresh, compact node** every time it modifies a node
`[inferred]`. A freshly serialised node is exactly what a newly created node looks like, so it is valid by
construction; linux-apfs-rw itself produces such nodes on every split and "defragment"
`[LRW node.c apfs_defragment_node]`. The node is being copied to a new block anyway (§1.2), so this costs nothing
extra on disk.

Serialisation of `n` records in key order:

```text
entry_size = 4 (fixed-KV: kvoff_t) or 8 (kvloc_t)
toc_len:
   fixed-KV, not a free queue:  EXACTLY ((block_size − 56) / (key_size + val_size_of_this_level + 4)) × 4
                                 → 4096: omap leaf 448, omap non-leaf 576           [CK btree.c node_is_valid]
   free queue:                  at least 576; grow in steps of 8 entries (32 bytes) if ghosts let more records fit
   variable-KV:                 entry_size × max(8, round_up(n, 8))                 [LRW node.c]; mkapfs uses a 16-entry minimum
btn_table_space = { off 0, len toc_len }
key area starts at 56 + toc_len; write keys upward in order, no gaps
value area ends at block_size − (40 if root); write values downward: value i ends where value i−1 began
   (aligned trees — omap, free queue: every key and value starts on an 8-byte boundary; their sizes are
    already multiples of 8)                                                         [CK "bad alignment for key or value."]
btn_free_space    = { off = total key bytes, len = gap between end of keys and start of values }
btn_key_free_list = { off 0xffff, len 0 }
btn_val_free_list = { off 0xffff, len 0 }
TOC entry i: fixed-KV → { k = key offset from key-area start, v = (value-area end − value start) or 0xffff for a ghost }
             variable → { k:{off,len}, v:{off,len} } with v.off measured the same way
unused TOC entries and all free bytes: zero
```

The fixed-KV TOC size ignores the root's 40-byte footer — all three implementations do this and each comments
that it is odd ("The footer of root nodes is ignored for some reason"). A root omap leaf therefore has 112 TOC
entries but room for 111 records.

Fit test: `56 + toc_len + Σ key lengths + Σ value lengths + (40 if root) ≤ block_size`.

Record size limits: `JOBJ_MAX_KEY_SIZE` 832, `JOBJ_MAX_VALUE_SIZE` 3808 `[PDF p.94-98]`. A single fs-tree record
can be too large to share a node with any neighbour; linux-apfs-rw then creates a leaf holding just that record
`[LRW node.c apfs_create_single_rec_node]` `[LRW c:088db93]`. An index node must be able to hold at least 4 entries
(`BTREE_NODE_MIN_ENTRY_COUNT`) `[PDF p.133]`.

### 4.3 Reading and (if you must) maintaining free lists `[PDF p.125]` `[LRW node.c]` `[CK btree.c]`

You must *parse* nodes that have free lists (macOS writes them) even if you never produce them.

- `btn_key_free_list.off` = offset from the key-area start of the first hole, or `0xffff`; `.len` = **total free
  bytes in the key area that are not covered by any TOC entry**. Same for `btn_val_free_list`, with offsets measured
  backwards from the value-area end to the hole's first byte.
- Each hole of 4 bytes or more stores an `nloc_t` at its lowest address: `off` = next hole (`0xffff` ends the
  list), `len` = this hole's size. The list is in no particular order.
- apfsck's accounting is exact: it marks every byte covered by a TOC entry, requires no overlap ("overlapping record
  data."), requires every listed hole to be ≥ 4 bytes, in bounds and not overlapping used bytes, and requires
  `head.len` to equal the count of uncovered bytes in that area ("wrong free space total for key area." / "…value
  area."). So bytes "leaked" by an in-place edit (holes under 4 bytes, alignment padding) must still be counted in
  `head.len` even though they are on no list. `[LRW node.c]`: "Very small segments are leaked until
  defragmentation."
- When the total is 0 the head offset must be `0xffff`.

In-place allocation order in linux-apfs-rw, for reference: the shared gap first, then first fit in the free list
(remainder re-linked), then compaction and one retry. Freed ranges adjacent to the gap are returned to it;
otherwise they are pushed on the list without coalescing. The TOC grows by 8 entries by shifting the whole key area
up; it is never shrunk except by a rebuild (`BTREE_TOC_ENTRY_MAX_UNUSED` is defined but unused there). Apple: "These
values are used by Apple's implementation; other implementations can choose different values" `[PDF p.131]`.

### 4.4 Insert, replace, delete

Positioning uses RS §5.5 with the tree's comparator. Invariant that every operation must maintain: **the key stored
in a parent for a child equals the first key of that child** ("index key absent from child node."), and keys are
strictly increasing across the whole leaf level ("keys are out of order.", "leaf keys are repeated.").

```text
insert(tree, key, value):
  descend to the leaf where key belongs, copying each node on the path (§1.2) and fixing child pointers
  if key < first key of the leaf (only on the leftmost path): after inserting, replace the parent's key for
       this child with the new key, recursively upward                         [LRW btree.c __apfs_btree_insert]
  if the record fits (4.2 fit test): rebuild the leaf with it
  else: split (4.5), then retry from the root
  leaf-level insert: bt_key_count += 1; raise bt_longest_key / bt_longest_val if exceeded

replace(tree, position, new_key, new_value):         // new_key must sort at the same position
  rebuild the leaf with the new record; if it no longer fits, split and retry
  if position is index 0 of a non-root node and the key changed: update the parent's key, recursively
  raise bt_longest_* if exceeded; bt_key_count unchanged

delete(tree, position):
  if the leaf is not the root and holds exactly one record:
       delete the parent's entry for it (recursively, same rule); free the node (4.6)
  else:
       if position is index 0 of a non-root node: first replace the parent's key with this node's key at index 1
       rebuild the leaf without the record
  if the root now has zero records: it becomes an empty leaf (btn_level 0, flags ROOT|LEAF[|FIXED_KV])
  bt_key_count −= 1 (leaf level only); bt_longest_* never decrease
```

Sources: `[LRW btree.c __apfs_btree_remove, __apfs_btree_replace]`.

Restart after a split: linux-apfs-rw had a rare corruption when a split followed an insert at position 0; the fix
was to perform splits top-down and then **restart the whole operation from the root** rather than continue with
stale positions `[LRW c:e7983cb]`. Do the same: after any structural change, re-descend.

When a fixed-KV root changes between leaf and non-leaf, its TOC size must change with it (omap: 448 ↔ 576); a
rebuild does this for free. linux-apfs-rw's in-place path would leave the old size on an emptied root, which apfsck
would reject; it does not arise in practice because the volume and container omaps are never empty.

### 4.5 Split, root growth, and the absence of merging

Split of a non-root node `[LRW node.c apfs_node_split]`: allocate a new node of the same level (physical: new
block; virtual: new oid + omap record; ephemeral: new oid appended to the ephemeral list, subject to
`sfq_tree_node_limit`); move the upper part of the records to it; rebuild both compact; insert
`(first key of new node → new node's oid/block)` into the parent. If the parent is full, split it first (hence
top-down). `bt_node_count += 1`.

- linux-apfs-rw splits by record **count** (the old node keeps `n − n/2`). Apple: "Normally, nodes are split in
  half when they become almost full. With [`BTREE_SEQUENTIAL_INSERT`] set, a new node is added to provide the
  needed space, instead of splitting a node that's almost full" `[PDF p.129]`. Both are hints; apfsck checks no
  fill level. Splitting by bytes is better for variable-size records `[inferred]`.

Root growth `[LRW node.c apfs_btree_inc_height]`: the root keeps its identity (same virtual oid; for a physical
tree the root is a fresh copy this transaction anyway and the owner field already points at it). Move **all** its
records into a new child (same flags minus `ROOT`, same level as the old root, type `BTREE_NODE`, no footer);
rebuild the root as a non-leaf with one record (first key → child), `btn_level += 1`, footer preserved;
`bt_node_count += 1`; then split the child normally.

Underflow: linux-apfs-rw **never merges or rebalances and never reduces height**. A node lives until it is empty,
then is deleted; a root with a single child stays that way. apfsck checks no minimum fill, and explicitly rejects
only a non-root node with zero records ("Empty children should just be deleted"). Volumes written this way pass
`fsck_apfs` in that project's testing `[LRW-only]`. What macOS itself does on underflow is not documented and
**UNVERIFIED**; that it *tolerates* sparse nodes is supported only by the linux-apfs-rw experience. Start with no
merging. If tree bloat becomes a problem, an opportunistic "merge with the right sibling when both fit in one node"
keeps every invariant above and needs only a parent delete.

### 4.6 `btree_info_t` counters and node bookkeeping

| Field | apfsck rule |
|---|---|
| `bt_key_count` | exact count of leaf records, ghosts included — "wrong key count in info footer." |
| `bt_node_count` | exact count of nodes including the root — "wrong node count in info footer." |
| `bt_longest_key` / `bt_longest_val` | omap: exactly 16/16, or 0/0 if the tree is empty. Free queue: key exactly 16; value ≥ longest present. Extentref: exactly 8/20, or 0/0 if empty. fs tree, snap-meta: **≥** the longest present (Apple: "longest key that has ever been stored" — never decrease) |

For the fs tree, `bt_longest_key` is taken over all nodes (index keys are copies of leaf keys) and `bt_longest_val`
over leaves `[CK btree.c]`.

New node: virtual → `nx_next_oid++` + omap record; physical → oid = block; ephemeral → `nx_next_oid++`. Volume-owned
nodes (fs tree, volume omap, extentref): `apfs_fs_alloc_count += 1`, `apfs_total_blocks_alloced += 1`
`[LRW node.c apfs_create_node]`.
Deleted node: `free_blocks(block, 1)`; virtual → remove the omap record; volume-owned → `apfs_fs_alloc_count −= 1`,
`apfs_total_blocks_freed += 1`; `bt_node_count −= 1` `[LRW node.c apfs_delete_node]`. linux-apfs-rw got
`apfs_fs_alloc_count` wrong after node splits with snapshots present and had to fix it `[LRW c:8c33086]`.

---

## 5. File-system records for each operation

Key formats, ordering and the record-type numbers: RS §7. Value layouts: RS §8. Type numbers used below:
EXTENT 2, INODE 3, XATTR 4, SIBLING_LINK 5, DSTREAM_ID 6, CRYPTO_STATE 7, FILE_EXTENT 8, DIR_REC 9, DIR_STATS 10,
SIBLING_MAP 12.

### 5.1 Identifiers

One counter, `apfs_next_obj_id`, supplies inode numbers, sibling ids, xattr data-stream ids and new data-stream ids
`[LRW inode.c, dir.c, xattr.c]`. Take the value, then increment. apfsck: every inode number, parent id, dstream id
and sibling id in use is ≥ 16 (`MIN_USER_INO_NUM`) and < `apfs_next_obj_id` ("free inode number in use."); a sibling
id must not collide with an inode or dstream id.

Reserved numbers `[PDF p.96-97]`: 1 = parent of the root (no inode), 2 = root directory, 3 = `private-dir`,
6 = snapshot directory, 7 = purgeable directory ("Other implementations … must not modify them"). On a volume in a
volume group the id space is split at `UNIFIED_ID_SPACE_MARK`; such volumes are refused (§7).

### 5.2 Inode record — values for a new object `[PDF p.74-77]` `[LRW inode.c apfs_new_inode, apfs_build_inode_val]`

`j_inode_val_t` is 92 bytes followed by the xfield blob (layout RS §8.1, §8.3).

| Off | Field | New file / directory / symlink |
|---|---|---|
| 0 | `parent_id` | inode number of the containing directory |
| 8 | `private_id` | = the new inode number ("For an inode that doesn't have data, the value of this field is the file-system object's identifier"); it is the data-stream id once data exists |
| 16–40 | `create_time`, `mod_time`, `change_time`, `access_time` | all = now, nanoseconds since 1970-01-01 UTC |
| 48 | `internal_flags` | `INODE_NO_RSRC_FORK` (0x8000) — see note 1 |
| 56 | `nchildren` / `nlink` | directory: 0 (number of entries). Others: 1 |
| 60 | `default_protection_class` | 0 on an unencrypted volume (apfsck: ≤ 6 and ≠ 5) |
| 64 | `write_generation_counter` | 0 — see note 2 |
| 68 | `bsd_flags` | 0 |
| 72 / 76 | `owner` / `group` | see note 3 |
| 80 | `mode` | type bits + permissions: 0o100644 file, 0o040755 directory, 0o120755 symlink |
| 82 | `pad1` | 0 |
| 84 | `uncompressed_size` | 0 (meaningful only with `INODE_HAS_UNCOMPRESSED_SIZE`) |

Notes:

1. Apple's text says "neither set is valid and means no resource fork", but `fsck_apfs -W` on macOS 27.2 reported
   "need to set internal_flags 0x8000" on symlinks and empty directories that lacked the flag `[LRW#127]`
   `[CK c:f366e94]`. **CONFLICT; trust the tool**: set 0x8000 on every new inode. Exactly one of 0x4000/0x8000 must
   be set.
2. Apple: "incremented each time this inode or its data is modified", may wrap `[PDF p.76]`. linux-apfs-rw never
   writes it. Follow Apple: increment on every inode rewrite caused by a user-visible change `[PDF]`. Neither
   checker verifies it.
3. `[inferred]` Copy `owner`/`group` from the parent directory. macOS usually mounts external volumes with ownership
   ignored, so the value rarely matters, and inheriting avoids inventing an id.
4. Flags never to add or remove, only preserve: `INODE_FLAG_UNUSED` 0x20, `INODE_IS_SYNC_ROOT` 0x200000,
   `INODE_SNAPSHOT_COW_EXEMPTION` 0x400000 `[PDF p.90, 93]`. `INODE_IS_APFS_PRIVATE` 0x1 marks another
   implementation's bookkeeping inodes — do not modify those `[PDF p.89]`.
5. `INODE_INHERITED_INTERNAL_FLAGS` = `MAINTAIN_DIR_STATS | SNAPSHOT_COW_EXEMPTION` are "inherited by the files and
   subdirectories in a directory" `[PDF p.94]`. linux-apfs-rw inherits nothing, which apfsck would flag under a
   dir-stats parent ("should gather dir stats for ancestor.", "wrong total size."). This spec refuses to modify
   inside such directories (§7) rather than implement `DIR_STATS` maintenance.

Xfields `[PDF p.108-114]` `[CK inode.c parse_inode_xfields]`:

| Type | When | `x_flags` (apfsck requires exactly this) | Size | Value |
|---|---|---|---|---|
| `INO_EXT_TYPE_NAME` 4 | always — "no name for primary link." | `XF_DO_NOT_COPY` 0x02 | strlen + 1 | name of the primary link, NUL-terminated |
| `INO_EXT_TYPE_DSTREAM` 8 | regular files that have a data stream — "has dstream but isn't a regular file." | `XF_SYSTEM_FIELD` 0x20 | 40 | `j_dstream_t` (§5.6) |
| `INO_EXT_TYPE_SPARSE_BYTES` 13 | iff `INODE_IS_SPARSE` | 0x28 (`SYSTEM_FIELD | CHILDREN_INHERIT`) | 8 | u64 = Σ hole lengths |
| `INO_EXT_TYPE_RDEV` 14 | device nodes | 0 (linux-apfs-rw's guess) | 4 | not needed on Windows |

Blob rules: `xf_blob_t {num_exts, used_data}`, then all `x_field_t` headers, then all values each zero-padded to 8
bytes; `xf_used_data` = total bytes of the padded values only (RS §12.1 conflict 2; apfsck: "value size
incompatible with xfields."); padding zero; no duplicate types. Keep fields in ascending type order — that is what
macOS-written inodes show `[SAMPLE]` and what linux-apfs-rw does; apfsck does not check the order (requirement
**UNVERIFIED**).

**Preserve unknown xfields byte for byte** when rewriting an existing inode, with one exception from Apple: a field
with `XF_DATA_DEPENDENT` (0x01) that you do not understand "must be removed" when the file's data changes
`[PDF p.113]`. Known fields to carry through untouched: `DOCUMENT_ID` 3, `FINDER_INFO` 7, `DIR_STATS_KEY` 10,
`FS_UUID` 11, `PURGEABLE_FLAGS` 15, `ORIG_SYNC_ROOT_ID` 16, reserved 6/9/12.

### 5.3 Directory entry `[PDF p.78-80]` `[LRW dir.c]` `[CK dir.c, key.c]`

Key form and hash: RS §8.4 (hashed key on case- or normalization-insensitive volumes — every volume macOS formats
today; `name_len_and_hash = (hash << 10) | name_len`, `name_len` includes the NUL, hash = low 22 bits of CRC-32C,
seed `0xFFFFFFFF`, no final inversion, over the NFD-normalised and — on case-insensitive volumes — case-folded
UTF-32 code points). apfsck recomputes it: "filename hash is corrupted." A wrong hash also makes the file
unfindable on macOS. The stored name is the caller's bytes, unnormalised; `name_len ≤ 256`.

Before inserting, look the name up with the volume's insensitivity rules (RS §8.4): all entries with the same
`(parent, hash)` are candidates and are compared by normalised name. Entries that share a hash are ordered by raw
name bytes `[LRW key.c]`; linux-apfs-rw does not handle same-hash collisions on insert (a TODO). Handle them: insert
at the position the comparator gives.

Value `j_drec_val_t` (18 bytes + optional xfields): `file_id` = inode number; `date_added` = now; `flags` = the
`DT_*` type = `mode >> 12` (4 directory, 8 regular, 10 symlink) — "file mode doesn't match dentry type."; other flag
bits zero. Xfield blob only for hard links: one field `DREC_EXT_TYPE_SIBLING_ID` (1), flags 0, size 8, value the
sibling id; `num_exts` 1, `used_data` 8 (16 bytes total).

Take names from the caller's exact string or from the on-disk record, never from a case-insensitive lookup cache:
linux-apfs-rw stored the wrong spelling after a different-case lookup `[LRW#135]`.

### 5.4 Create (file, directory, symlink)

Preconditions (check first): parent exists, is a directory, is writable under §7; name absent; space reserved.

```text
ino = apfs_next_obj_id++
insert INODE(ino)                                                   // §5.2
insert DIR_REC(parent, name) → {ino, now, DT}                       // §5.3
parent inode: nchildren += 1; mod_time = change_time = now; write_generation_counter += 1
symlink only: insert XATTR(ino, "com.apple.fs.symlink") = target bytes INCLUDING the NUL,
              flags XATTR_DATA_EMBEDDED | XATTR_FILE_SYSTEM_OWNED (0x6)       [LRW xattr.c] [CK xattr.c]
volume superblock: apfs_num_files / apfs_num_directories / apfs_num_symlinks += 1 (others: apfs_num_other_fsobjects);
                   apfs_last_mod_time = now
```

A new empty file has **no** DSTREAM xfield, no DSTREAM_ID record and no extents; a directory and a symlink never
have them. apfsck: "symlink inode should come with target xattr." and the reverse.

### 5.5 Hard links, siblings `[PDF p.76, 115-116]` `[LRW dir.c]` `[CK inode.c]`

On-disk rules (needed even if you never create a hard link, because unlink and rename must keep them true):

- A file with one link and no sibling records: inode `parent_id` and NAME xfield equal its only directory entry
  ("wrong name for only link.", "bad parent for only link.").
- A file with sibling records: each link has a DIR_REC carrying a sibling-id xfield, a
  `SIBLING_LINK(ino, sibling_id) → {parent_id, name_len, name}` and a `SIBLING_MAP(sibling_id) → ino`. Number of
  sibling links == `nlink`. The **primary link is the one with the lowest sibling id**; the inode's `parent_id` and
  NAME xfield must describe it ("wrong name for primary link.", "bad parent for primary link."). A file whose link
  count has dropped back to 1 keeps its sibling records.
- `nlink` == number of DIR_RECs pointing at the inode ("wrong link count."); a directory has exactly one.

Creating a link the linux-apfs-rw way: when `nlink` goes 1 → 2 and the file has no sibling records, delete the
original DIR_REC and re-create it with a fresh sibling id plus its SIBLING_LINK and SIBLING_MAP; then add the new
DIR_REC with its own (higher) sibling id and records; `nlink += 1`; inode `change_time = now`. First version of
this writer: **do not offer hard-link creation** (Windows rarely asks); do implement the maintenance rules.

After removing any link of a multi-link file: re-read the lowest remaining sibling id and rewrite the inode's
`parent_id` and NAME xfield to match it `[LRW dir.c __apfs_unlink, apfs_find_primary_link]`.

### 5.6 File data: data stream, extents, physical extents

**Records involved** for a regular file with data stream id `d` (= inode `private_id`):

| Record | Key | Value | Rules |
|---|---|---|---|
| DSTREAM xfield in the inode | — | `j_dstream_t { u64 size; u64 alloced_size; u64 default_crypto_id; u64 total_bytes_written; u64 total_bytes_read; }` | below |
| `DSTREAM_ID(d)` | `j_key_t` | `u32 refcnt` | 1; exists iff an inode data stream `d` exists; == number of inodes using `d` |
| `FILE_EXTENT(d, logical_addr)` | + `u64 logical_addr` (bytes) | `{ u64 len_and_flags; u64 phys_block_num; u64 crypto_id; }` | length in bytes in the low 56 bits, a multiple of 4096; `logical_addr` a multiple of 4096; flags byte 0; `phys_block_num` 0 = hole; `crypto_id` 0 |
| `EXTENT(paddr)` in the **extent-reference tree** | `j_key_t`, obj id = first block | `j_phys_ext_val_t { u64 len_and_kind; u64 owning_obj_id; i32 refcnt; }` (20 bytes) | length in **blocks** (low 60 bits); kind in the top 4 bits = `APFS_KIND_NEW` 1; `owning_obj_id` = `d`; `refcnt` 1 |

apfsck's stream checks `[CK extents.c check_dstream_stats]`: extents start at 0 and are contiguous with no gaps
("extents are not consecutive.", "missing leading extents."); Σ lengths (holes included) ≥ `size` ("some extents are
missing.") and **== `alloced_size`** ("wrong allocated space."); every non-hole file extent lies inside a physical
extent; a physical extent's `refcnt`, after applying snapshot `UPDATE` deltas, equals the number of distinct data
streams referencing it ("bad reference count."); refcnt 0 "should have been deleted."; `KIND_NEW` owner valid and <
`apfs_next_obj_id`.

`j_dstream_t` on write:

| Field | Value |
|---|---|
| `size` | logical size in bytes |
| `alloced_size` | **Σ of the stream's file-extent lengths**, holes included. Never `round_up(size)` computed blindly — see below |
| `default_crypto_id` | 0 on an unencrypted volume `[LRW inode.c]`. Apple gives no explicit value for unencrypted volumes; preserve whatever an existing file has |
| `total_bytes_written` | add the bytes of each write (Apple: "increases every time a write operation occurs", may wrap). linux-apfs-rw leaves it; neither checker looks |
| `total_bytes_read` | preserve; do not write the inode for reads |

**The `alloced_size` trap** `[LRW#136]`: macOS leaves preallocated blocks beyond end-of-file, so on its files
`alloced_size > round_up(size)`. linux-apfs-rw rewrote `alloced_size = round_up(size)` on *any* inode update —
including the access-time update caused by reading the file — and `fsck_apfs` then failed with "alloced_size
(131072) of dstream … does not match calculated size (135168)" plus orphan-extent and `apfs_fs_alloc_count`
warnings. Rules: a metadata-only inode rewrite copies the DSTREAM xfield **verbatim**; a data operation recomputes
`alloced_size` from the extents it leaves behind. Tail extents with the "preallocated" flag bit 0x02 in
`len_and_flags` exist on volumes with incompatible feature 0x80 (names made up by linux-apfs-rw; Apple documents no
extent flags): preserve them untouched, or delete them completely (with their physical references) when truncating
— never clear the flag and keep the extent. Never create one.

**Writing** `[LRW extents.c]` + `[inferred]`:

```text
write(file, offset, bytes):
  for each 4096-byte block the range touches:
      block allocated in THIS transaction → modify the cached copy
      otherwise → new_block = alloc_main(); contents = old block (or zeros for a hole / beyond EOF) with the new
                  bytes merged in; this replaces the old mapping for that logical block
  FILE_EXTENT records: rewrite the affected span so that the stream is again a gap-free list — split the old
      extent(s) at the boundaries of the rewritten span, insert extents for the new blocks, merge adjacent
      extents that are physically contiguous
  extent-reference tree: insert EXTENT(new_start) {len, KIND_NEW, owner d, refcnt 1}, or extend an existing
      record when the new blocks continue it physically AND its refcnt is 1
  release the replaced physical range → put_phys(range)            // below
  first data ever: add the DSTREAM xfield and insert DSTREAM_ID(d) refcnt 1 (in that order of existence: both
      or neither)                                                  [LRW c:2c485b7]
  volume: apfs_fs_alloc_count += new blocks; apfs_total_blocks_alloced += new blocks
  inode: size = max(size, offset+len); alloced_size = Σ extents; total_bytes_written += len;
         mod_time = change_time = now; write_generation_counter += 1

put_phys(start, count):                                            [LRW extents.c apfs_put_phys_extent]
  for each EXTENT record overlapping the range:
      split the record at the range boundaries (pieces keep kind, owner, refcnt)
      refcnt of the covered piece −= 1
      if refcnt == 0: remove the record; if kind == KIND_NEW:
            free_blocks(piece); apfs_fs_alloc_count −= n; apfs_total_blocks_freed += n
```

Always writing replaced blocks to new locations is what linux-apfs-rw does and is safe with clones (shared
physical extents have `refcnt > 1` and are only dereferenced, never overwritten). Overwriting a block in place is
permissible only when it is provably unshared (physical `refcnt` 1, `KIND_NEW`, no snapshots) and gives up
atomicity of that write; leave it for later `[inferred]`.

Zeroing rules — the source of linux-apfs-rw's silent wrong-content bug `[LRW#130]` `[LRW c:37b8ac1]`:

- When a write or truncate makes bytes between the old EOF and a block boundary visible, those bytes of the last
  block must read as zero: the block may hold stale data from before an earlier shrink. On a growing truncate or a
  write beyond EOF, rewrite the old last block with its tail zeroed if `old_size` is not block-aligned.
- When shrinking to a size that is not block-aligned, the last kept block needs no rewrite *provided* the rule
  above is applied on the next extension. Test write → flush → shrink → extend → read at every boundary, including
  "first block after the old last block".

**Holes** (needed for wear: Windows sets a file's final size before copying data into it):

- Extending the file adds one FILE_EXTENT with `phys_block_num = 0` covering `[round_up(old_size),
  round_up(new_size))` `[LRW extents.c apfs_create_hole]`; no physical extent, no allocation.
- The inode gets `INODE_IS_SPARSE` (0x200) and the `SPARSE_BYTES` xfield = Σ hole lengths — "wrong setting for
  sparse flag.", "wrong count of sparse bytes."
- Writing into a hole splits it and decrements `SPARSE_BYTES`. When the count reaches 0 linux-apfs-rw keeps the
  flag and the xfield with value 0 (its author is unsure whether they should be removed). apfsck accepts flag and
  field present together with value 0. Whether `fsck_apfs` prefers them removed is **UNVERIFIED** — test both.
- `alloced_size` includes holes (it is the sum of extent lengths).
- xattr data streams cannot have holes.

**Truncate** `[LRW extents.c apfs_truncate, apfs_shrink_dstream_last_extent]`:

- Shrink to `n`: process extents from the last one backwards: an extent entirely at or beyond `round_up(n)` is
  deleted and its physical range put; an extent straddling it is cut to end at `round_up(n)` and the cut-off range
  put. Then `size = n`, `alloced_size = Σ`, `SPARSE_BYTES` adjusted for removed holes.
- Shrinking to 0 leaves the DSTREAM xfield (size 0, alloced 0) and `DSTREAM_ID` in place.
- Grow: zero-tail rule, then a hole.
- Apple defines `INODE_BEING_TRUNCATED` (0x80) and the `PREV_FSIZE` xfield for resumable truncation; linux-apfs-rw
  uses neither; apfsck mentions the flag only in its crash report. Within one transaction a truncate is atomic, so
  neither is needed unless a truncate is split across transactions (§6.2 covers the only case that is).

**Files this writer must not modify the data of** (delete is still possible, §6): see §7 — compressed files
(decmpfs), files whose `DSTREAM_ID` refcnt ≠ 1, files with extents this code does not understand.

**Crypto state records**: on an unencrypted volume there are none (apfsck: "has crypto state records."), and
`crypto_id` in file extents is 0, which is never reference-counted. Apple documents the software-encryption
placeholder `CRYPTO_SW_ID` 4 only for encrypted containers `[PDF p.144]`. Do not create type-7 records.

### 5.7 Extended attributes `[PDF p.82-83, 94-98]` `[LRW xattr.c]` `[CK xattr.c]`

Key `XATTR(ino)` + `u16 name_len` (incl. NUL) + name. Value `{ u16 flags; u16 xdata_len; xdata }`.

| Form | When | `flags` | `xdata` |
|---|---|---|---|
| Embedded | value up to 3804 bytes (`XATTR_MAX_EMBEDDED_SIZE`; Apple's text says "smaller than", linux-apfs-rw and apfsck allow equal — **CONFLICT**: accept 3804 when reading, write embedded only up to 3803 so both readings are satisfied) | `XATTR_DATA_EMBEDDED` 0x2 | the bytes; `xdata_len` = length |
| Stream | larger | `XATTR_DATA_STREAM` 0x1 | 48 bytes: `{ u64 xattr_obj_id; j_dstream_t }`; `xdata_len` = 48 |

Exactly one of the two flags. `XATTR_FILE_SYSTEM_OWNED` 0x4 only on the symlink target. `XATTR_RESERVED_8`: never
add, preserve.

Stream form: `xattr_obj_id = apfs_next_obj_id++`; data in `FILE_EXTENT(xattr_obj_id, …)` records with the last
block zero-padded; physical extents owned by `xattr_obj_id`; `size` = value length, `alloced_size` = Σ extents;
**no `DSTREAM_ID` record** and exactly one reference ("xattrs can't be cloned."); no holes.

Inode flags that must track specific attributes (apfsck checks all three; linux-apfs-rw maintains none of them):

| Attribute present | Inode flag |
|---|---|
| `com.apple.ResourceFork` | `INODE_HAS_RSRC_FORK` 0x4000 set and `INODE_NO_RSRC_FORK` 0x8000 clear; otherwise the reverse — "wrong flag for resource fork." |
| `com.apple.system.Security` | `INODE_HAS_SECURITY_EA` 0x40 — "wrong flag for access control list." |
| `com.apple.FinderInfo` (must be 32 bytes) or the FINDER_INFO xfield | `INODE_HAS_FINDER_INFO` 0x100 — "wrong setting for finder info flag." |

Set / replace / delete:

```text
set(ino, name, value):     check sizes and existence first (§1.8)
   stream form: write the new stream completely first, then insert or replace the XATTR record,
                then delete the old stream's extents (put_phys) if the old value was a stream
delete(ino, name):         remove the record, then delete its stream
both: update the three flags above; inode change_time = now
```

linux-apfs-rw's ordering bug: it wrote a large value's stream before checking whether the name existed, then failed
the request and leaked the stream ("orphan extents" in `fsck_apfs`) `[LRW#134]`.

Never add or change `com.apple.fs.cow-exempt-file-count`; preserve it `[PDF p.98]`. Refuse to modify
`com.apple.decmpfs` and, on a compressed file, `com.apple.ResourceFork`.

### 5.8 Rename / move

linux-apfs-rw implements rename as link-then-unlink, which gives every renamed object a sibling id, sibling link
and sibling map, re-stamps `date_added`, and burns one or two object ids per rename `[LRW dir.c apfs_rename]`.
apfsck accepts the result. A tighter form that keeps the §5.5 invariants `[inferred]`:

```text
rename(src_parent, src_name → dst_parent, dst_name):
  preconditions: source exists; a directory is not moved into its own subtree; if the destination name exists:
      it must be the same inode (case-only rename) or be replaceable — a file, or an EMPTY directory when the
      source is a directory; INODE_IS_SYNC_ROOT restrictions (§7)
  if the destination exists and is a different inode: unlink it (§6) in this same transaction
  old = DIR_REC(src_parent, src_name)
  delete old
  insert DIR_REC(dst_parent, dst_name) → { file_id = old.file_id, flags = old.flags,
        date_added = old.date_added if dst_parent == src_parent else now,       // "not updated on rename within
                                                                                //  the same directory" [PDF p.79]
        sibling-id xfield copied if old had one }
  if old had a sibling id s: replace SIBLING_LINK(ino, s) value with { dst_parent, dst_name }   (same key)
  inode: if the file has no sibling records, or s is its lowest sibling id:
             parent_id = dst_parent; NAME xfield = dst_name
         change_time = now
  parents: src nchildren −= 1, dst nchildren += 1 (no change if same); mod_time = change_time = now on both
```

On a case-insensitive volume, renaming over an existing name that differs only in case from the source is a
case-change of the same entry; the stored spelling becomes the new one. Renaming over a *different* existing entry
replaces that entry; macOS keeps the existing spelling in some paths `[LRW#135]` — store the caller's destination
string, which apfsck accepts.

### 5.9 Parent directory and link counts — summary

| Operation | Parent `nchildren` | Target `nlink` | Volume counter |
|---|---|---|---|
| create | +1 | 1 (0 for a directory's own `nchildren`) | +1 in its class |
| unlink, links remain | −1 | −1 | — |
| unlink, last link | −1 | 0 | −1 **at this moment**, even if the inode lingers as an orphan `[LRW dir.c apfs_vol_filecnt_dec]` |
| rmdir (must be empty: `nchildren == 0`) | −1 | — | `apfs_num_directories` −1 |
| rename | −1 / +1 | unchanged | — |

apfsck: `nchildren` == number of DIR_RECs keyed by the directory ("wrong directory child count."), counting
`private-dir`'s orphan entries for inode 3. A directory's `nchildren` counts entries, not just subdirectories.

### 5.10 Timestamps

Nanoseconds since the Unix epoch, UTC, in all four inode fields and in `date_added`.

| Event | Updated |
|---|---|
| create | new inode: all four; parent: `mod_time`, `change_time` |
| data write, truncate | `mod_time`, `change_time` |
| chmod/chown/flags/xattr/rename/link count change | `change_time` |
| add or remove an entry | directory `mod_time`, `change_time` |
| explicit set-times from the OS | exactly the fields requested; `change_time = now`. `create_time` is settable (Windows "creation time") |
| read | **nothing** |

Access time: Apple — with `APFS_FEATURE_STRICTATIME` the field is updated on every read; otherwise only when it is
older than `mod_time` `[PDF p.67]`. It is an *optional* feature, which an implementation may ignore. Each atime
update is a full transaction, and linux-apfs-rw's atime update is what corrupted macOS-extended files `[LRW#136]`.
Never start a transaction for an access time; if desired, fold a newer atime into an inode that is being rewritten
anyway.

### 5.11 Volume superblock fields a writer maintains `[PDF p.51-60]` `[CK super.c]`

Layout: RS §6.1. The volume superblock is a virtual object, copied once per transaction.

| Field | Rule |
|---|---|
| `apfs_o.o_xid` | `xid` |
| `apfs_omap_oid` | new block of the volume `omap_phys_t` |
| `apfs_extentref_tree_oid` | new root block if the extent-reference root was copied |
| `apfs_root_tree_oid` | unchanged (virtual oid) |
| `apfs_next_obj_id` | §5.1; apfsck: ≥ 16 |
| `apfs_num_files`, `_directories`, `_symlinks`, `_other_fsobjects` | §5.9. apfsck: directories (inodes ≥ 16 only), symlinks and others **exact**; files only a soft warning ("sometimes off by one"); orphans excluded |
| `apfs_fs_alloc_count` | exact — "bad block count." = volume omap object + omap nodes + fs-tree nodes + extentref nodes + snap-meta nodes + Σ lengths of `KIND_NEW` physical extents (+ the same for each snapshot). **Not** the volume superblock block itself. Plain copy-on-write changes nothing |
| `apfs_total_blocks_alloced` | += on every increase of the above; never decreases |
| `apfs_total_blocks_freed` | += on every decrease; ≤ alloced — "more blocks freed than ever alloced." |
| `apfs_last_mod_time` | now, on any modification ("The time that this volume was last modified"). linux-apfs-rw sets it only on create; neither checker reads it |
| `apfs_modified_by[8]` | below |
| `apfs_unmount_time` | now, in the final transaction of a clean unmount |
| `apfs_formatted_by`, `apfs_vol_uuid`, `apfs_volname`, `apfs_role`, features, `apfs_fs_flags`, `apfs_next_doc_id`, reserved fields | never changed. `APFS_FEATURE_DEFRAG_PRERELEASE` "must not be set" |
| `apfs_cloneinfo_id_epoch`, `apfs_cloneinfo_xid` | leave unchanged — see below |

`apfs_modified_by` (`{ u8 id[32]; u64 timestamp; u64 last_xid; }` × 8, newest at index 0) `[PDF p.57, 60-61]`:
"move each element to the index that's larger by one, and then write the new modification information." apfsck:
ids NUL-terminated within 32 bytes; an empty id ends the list and has zero timestamp/xid; `last_xid` **strictly
decreasing** from index 0 and ≤ the current xid ("entries are not in order."); every `last_xid` >
`apfs_formatted_by.last_xid`.

- linux-apfs-rw shifts and writes its entry once, in the unmount transaction, with `last_xid` = that xid
  `[LRW super.c apfs_update_software_info]` `[LRW c:33c9a99]`. An unclean unmount then leaves no trace of the
  session.
- Recommended `[inferred]`: shift **once**, in the first modifying transaction after mount; in every later
  transaction of the session only update `modified_by[0].timestamp` and `.last_xid = xid` (the superblock is being
  rewritten anyway). The array is then correct after a crash too. Apple permits not adding a duplicate when your
  entry is already the newest.

`apfs_cloneinfo_xid`: macOS sets it at unmount to the latest xid "the same as the apfs_modified_by field", and
trusts `INODE_WAS_EVER_CLONED` only when the two agree `[PDF p.59, 91]`. A third-party entry in `modified_by`
therefore makes macOS distrust the clone flags and "check reference counts before deallocating storage", which is
the safe direction. Do not write `apfs_cloneinfo_xid`. apfsck reports the mismatch only as an unknown-feature note.

---

## 6. Deleting

### 6.1 What has to go

For an inode whose last link is removed, in this order `[LRW inode.c apfs_delete_inode]`:

1. Every XATTR record; for stream-form values, their FILE_EXTENT records and physical references (`put_phys`).
2. Every FILE_EXTENT of the data stream, with `put_phys` for each non-hole extent.
3. `DSTREAM_ID(d)`: `refcnt −= 1`; remove at 0. (If it was > 1 the extents belong to another inode too: do step 2
   only when the count reaches 0. This writer refuses to *create* such sharing — `[LRW#133]`.)
4. SIBLING_LINK / SIBLING_MAP records of the removed link (done at unlink time).
5. The INODE record.
6. Any CRYPTO_STATE record: none on an unencrypted volume.

Directories: only when `nchildren == 0`; they have no data stream. `DIR_STATS` records exist only under dir-stats
directories, which §7 excludes.

Physical blocks are freed through `put_phys` → `free_blocks`, i.e. into the main free queue of this transaction.
Because `put_phys` honours `refcnt` and `kind`, clones made by macOS are safe: a shared extent only loses one
reference `[LRW c:d741655 "Don't free the blocks on update extent deletion"]`.

### 6.2 Orphans: deletes larger than one transaction

A single transaction can absorb only as many freed ranges as the main free queue's tree can hold
(`sfq_tree_node_limit` nodes, §2.6). linux-apfs-rw overflowed it deleting one heavily fragmented file and split
deletion across transactions `[LRW c:514a216]`. Its scheme, which `fsck_apfs` and apfsck accept
`[LRW dir.c apfs_create_orphan_link, inode.c apfs_clean_single_orphan]` `[CK dir.c check_orphan_name]`:

```text
unlink, last link (transaction T0):
   remove DIR_REC (and sibling records); parent nchildren −= 1, times
   insert DIR_REC(3 /*private-dir*/, "0x<ino in lowercase hex>-dead") → { ino, now, same DT type }, no xfields
   private-dir inode: nchildren += 1; mod_time = change_time = now
   inode: nlink = 0; change_time = now; parent_id and NAME xfield are LEFT as they were
   volume counter −= 1
cleanup (same or later transactions), repeat until done:
   delete xattrs; delete file extents FROM THE FRONT of the stream, stopping when the free queue nears a limit
   when no extents remain: DSTREAM_ID, INODE record, the private-dir DIR_REC; private-dir nchildren −= 1
mount: scan private-dir for "0x…-dead" entries and resume cleanup
```

apfsck on orphans: the private-dir entry's name must match exactly ("wrong name."); the inode's `nlink` must be 0
("has a link count."); exactly one entry; no sibling links; an orphaned directory has `nchildren` 0; the inode's
`parent_id` must **not** be 3 ("parent is private directory."); leading extents may be missing and the size/sparse
fields are not cross-checked during partial deletion. Deleting from the front is what Apple appears to do, by
linux-apfs-rw's author's belief.

Recommended shape `[inferred]`: implement exactly this two-step protocol, and run the cleanup step **inside T0**
whenever it fits. The orphan entry and the inode are then created and destroyed in memory and never reach the
disk; only a delete too large for one transaction leaves a visible orphan. One code path, and the on-disk
intermediate state is one that both checkers already accept. Count *records*, not blocks, against the queue: a
contiguous multi-gigabyte extent is one free-queue record.

Apple reserves private-dir for implementations' own files — an implementation modifies entries there "only if it
created" them `[PDF p.96]`. So: clean up only orphans whose names match the pattern above. linux-apfs-rw resumes
any matching regular-file orphan regardless of who made it; macOS's own orphan naming is **UNVERIFIED**, so on a
volume last written by macOS, leave unrecognised private-dir entries alone.

### 6.3 The reaper `[PDF p.164-168]`

`nx_reaper_phys_t` (ephemeral, type `0x80000011`, via `nx_reaper_oid`): `nr_o`; `u64 nr_next_reap_id` (0x20);
`u64 nr_completed_id` (0x28); `u64 nr_head` (0x30); `u64 nr_tail` (0x38); `u32 nr_flags` (0x40);
`u32 nr_rlcount` (0x44); `u32 nr_type` (0x48); `u32 nr_size` (0x4C); `u64 nr_fs_oid` (0x50); `u64 nr_oid` (0x58);
`u64 nr_xid` (0x60); `u32 nr_nrle_flags` (0x68); `u32 nr_state_buffer_size` (0x6C); `u8 nr_state_buffer[]` (0x70).
Flags: `NR_BHM_FLAG` 0x1 "must always be set"; `NR_CONTINUE` 0x2 "The current object is being reaped."
Reap list (`nx_reap_list_phys_t`, ephemeral, type 0x12): `nrl_o`; `u64 nrl_next`; `u32 nrl_flags, nrl_max,
nrl_count, nrl_first, nrl_last, nrl_free`; 40-byte entries.

Apple's whole description: "a mechanism that allows large objects to be deleted over a period spanning multiple
transactions" — for volumes, snapshots and object maps. No enqueue procedure, no meaning for
`nr_head`/`nr_tail`/`nr_next_reap_id`/`nr_completed_id`, and no algorithm are published; ERNW: "Its purpose is yet
unknown"; apfsck: "Docs on the reaper are very incomplete, so let's hope it's empty".

**Can a simple implementation free a file's extents synchronously instead of using the reaper? Yes.** The reaper's
documented phases concern whole volumes, snapshots and omaps (`APFS_REAP_PHASE_SNAPSHOTS`, `ACTIVE_FS`,
`DESTROY_OMAP`; `OMAP_REAP_PHASE_*`); nothing ties ordinary file deletion to it. linux-apfs-rw never writes the
reaper beyond carrying it forward, frees file extents inside the transaction (with the orphan split of §6.2 for
large files), and its volumes pass `fsck_apfs` `[LRW-only]`.

What the checkers expect of the reaper, and so what a writer must leave true `[CK super.c parse_reaper]`:

- It is rewritten every checkpoint like any ephemeral object (`o_xid = xid`), otherwise **byte-identical**.
- `NR_BHM_FLAG` set; no flags outside 0x3; `nr_state_buffer_size == block_size − 0x70`.
- Either "empty": `nr_head == 0`, `nr_next_reap_id == 1`, and `nr_completed_id`, `nr_rlcount`, `nr_type`, `nr_size`,
  `nr_oid`, `nr_xid`, `nr_nrle_flags`, `nr_fs_oid` and the whole state buffer zero;
  or "idle with a list": `nr_head == nr_tail`, `nr_rlcount == 1`, `nr_next_reap_id > nr_completed_id`, and the list
  object empty (`nrl_next == 0`, `nrl_flags == 0`, `nrl_count == 0`, `nrl_first == nrl_last == 0xffffffff`,
  `nrl_max == (block_size − 64) / 40`).
- Anything else — `NR_CONTINUE` set, `nr_head != nr_tail`, a non-empty list — means reaping is in progress.
  Refuse to write (§7).

---

## 7. Conditions under which a third-party writer must refuse to write

"Required" = writing would violate a documented rule or would corrupt data given what this writer implements.
"Prudent" = no rule forbids it, but the behaviour is undocumented or untested. In every case mounting **read-only**
remains possible if RS allows it. Evaluate the list at mount, and again per object for the last group.

### 7.1 Container

| Condition | Refusal | Why |
|---|---|---|
| `nx_incompatible_features` has any bit other than `NX_INCOMPAT_VERSION2` (0x2) | Required | unknown incompatible → "must not mount" `[PDF p.29]`; `VERSION1` is the pre-release format |
| `NX_INCOMPAT_FUSION` (0x100), non-zero `nx_fusion_uuid`, or non-zero `sm_dev[SD_TIER2]` / `sm_fq[SFQ_TIER2]` | Required | second device, tier-2 addresses, write-back cache; linux-apfs-rw forces read-only |
| `nx_readonly_compatible_features != 0` | Required | unknown → read-only `[PDF p.29]`; none are defined |
| `nx_features` has bits outside 0x3 | Prudent | optional features may be ignored by rule; an unknown one signals a newer format generation |
| `nx_block_size != 4096` | Prudent | apfsck and all testing assume 4096; every constant in §2 and §4 was worked for it |
| Bit 31 of `nx_xp_desc_blocks` or `nx_xp_data_blocks` (non-contiguous checkpoint areas) | Required | tree format unpublished; no implementation supports it |
| `nx_blocked_out_prange.pr_block_count != 0` or `nx_evict_mapping_tree_oid != 0` | Required | a partition shrink is in progress; the allocator must honour a range and an undocumented tree |
| Highest-xid checksum-valid superblock fails checkpoint validation (§1.7) | Required | not a torn commit; state is not understood |
| Any ephemeral object, CIB, omap or superblock fails its checksum or the structural relations of §2.1–2.2 | Required | allocator state untrustworthy; a wrong bitmap means overwriting live data |
| `sm_dev[SD_MAIN].sm_cab_count != 0` (container above ≈ 7.8 TiB) | Prudent | CAB level is simple but untested; linux-apfs-rw refuses |
| Spaceman larger than this code was tested with (linux-apfs-rw: > 2 blocks) | Prudent | |
| Reaper not empty/idle (§6.3) | Required for snapshot/omap reaping on the target volume; prudent otherwise | resume state refers to tree positions a writer would move; semantics unpublished |
| `nx_flags & NX_CRYPTO_SW` (0x4), or a non-empty `nx_keylocker` together with any encrypted volume | Prudent | some volume in the container is encrypted; the shared spaceman is still plain, but this combination is untested. apfsck notes that unencrypted containers can still have a keylocker value |
| More than one volume in the container | Not a reason by itself | other volumes are untouched; their `apfs_fs_alloc_count` stays valid. Test it before allowing |
| `nx_newest_mounted_version` newer than the newest macOS this writer was validated against | Prudent | the only cheap signal of an untested format generation; Apple changes APFS without changing flags |
| Free queues non-empty | **Do not refuse** | normal on macOS volumes; process them (§2.6) |
| Block 0 older than the latest checkpoint (unclean unmount) | **Do not refuse** | the latest valid checkpoint is consistent by design. Prudent extra: require the first mount after an unclean unmount to pass a full self-check (§9.3) before enabling writes |

### 7.2 Volume

| Condition | Refusal | Why |
|---|---|---|
| `apfs_incompatible_features` has a bit outside the known set | Required | "must not mount" `[PDF p.53]` |
| `APFS_INCOMPAT_SEALED_VOLUME` (0x20), or non-zero `apfs_integrity_meta_oid` / `apfs_fext_tree_oid`, or `BTREE_HASHED` on the fs tree | Required | "This volume can't be modified" `[PDF p.69]` |
| `apfs_fs_flags & APFS_FS_UNENCRYPTED` (0x1) clear; `APFS_FS_ONEKEY` (0x8) set; `apfs_meta_crypto` non-empty | Required | encrypted metadata/data; this writer has no keys |
| `APFS_INCOMPAT_ENC_ROLLED` (0x4); `apfs_er_state_oid != 0`; volume `om_flags` has `ENCRYPTING`/`DECRYPTING`/`KEYROLLING` (0x2/0x4/0x8) | Required | encryption rolling done or in progress; the rolling chapter is entirely undocumented |
| `APFS_INCOMPAT_INCOMPLETE_RESTORE` (0x10) | Required | volume is mid-restore |
| `APFS_INCOMPAT_DATALESS_SNAPS` (0x2) | Required | linux-apfs-rw: "I'm not even sure what they are, so be safe" |
| Bits 0x40 / 0x100 (linux-apfs-rw's made-up names "PFK", "secondary fsroot") | Required | undocumented; linux-apfs-rw refuses even read |
| Bit 0x80 ("extent prealloc flag", made-up name) | Prudent to allow with the §5.6 rules; **UNVERIFIED** | linux-apfs-rw mounts read-write with a warning and "hope[s] for the best". Check how common it is on the target disks before deciding |
| `apfs_readonly_compatible_features != 0` | Required | unknown → read-only `[PDF p.53]` |
| `apfs_revert_to_xid != 0`, `apfs_revert_to_sblock_oid != 0`, `apfs_root_to_xid != 0`, `om_pending_revert_min/max != 0` | Required | a revert is pending; macOS will discard or reinterpret state at next mount |
| Snapshots present: `apfs_num_snapshots != 0`, or `om_snap_count != 0`, or `om_most_recent_snap != 0`, or the snapshot-metadata tree has records | Required **for this writer**; not by the format | writing with snapshots needs preserved omap records, `KIND_UPDATE` physical extents and per-snapshot extent-reference trees (§3.1). linux-apfs-rw does it, with a history of fixes (`c:d741655`, `c:8c33086`, `c:a688225`). Paragon also goes read-only with snapshots. Implement later, separately |
| `apfs_role` other than none (0) or data (0x40); non-zero `apfs_volume_group_id`; `APFS_FEATURE_VOLGRP_SYSTEM_INO_SPACE` | Prudent | system, preboot, recovery, VM and grouped volumes have semantics beyond the file-system format |
| `APFS_FS_SPILLEDOVER` / `RUN_SPILLOVER_CLEANER` (0x10/0x20) | Required | Fusion spill-over state |
| `apfs_fs_flags` bits 0x80, 0x100, 0x200 (previously sealed / PFK / unknown) | Prudent | undocumented |
| `APFS_FS_ALWAYS_CHECK_EXTENTREF` (0x40) | Not a reason | this writer always consults the extent-reference tree |
| `apfs_fs_quota_block_count` reached | Refuse the operation (no space) | apfsck: "exceeded allocation quota." |
| Root directory (2) or private-dir (3) missing; fs-tree, omap or extentref root fails validation | Required | |

Known incompatible set for the purposes of the first row: 0x1 case-insensitive, 0x8 normalization-insensitive
(both fully supported: they only select the name-hash rule), plus the bits individually listed above.

### 7.3 Per object (refuse the operation, keep the volume writable)

| Condition | What to refuse | Class |
|---|---|---|
| Parent directory (for namespace changes) or the file's parent (for data changes) has `INODE_MAINTAIN_DIR_STATS` (0x2), or the target has a `DIR_STATS_KEY` xfield | create, delete, rename, write, truncate there | Required for this writer: `DIR_STATS` totals and `gen_count` "must be incremented" up the chain `[PDF p.81, 90]` and this spec does not implement it |
| File has `com.apple.decmpfs` / `UF_COMPRESSED` | data write, truncate, xattr changes to decmpfs/ResourceFork | Required for this writer: the data lives in the xattr/resource fork (RS §10). linux-apfs-rw bans it too (`c:31df49c`). Delete is fine |
| `DSTREAM_ID` refcnt ≠ 1 for the file's stream | data write, truncate | Prudent: shared data streams are what broke `[LRW#133]`; macOS's own use of this refcount is **UNVERIFIED** |
| File extents with unknown flag bits, or non-zero `crypto_id` | data write, truncate | Prudent |
| Inode or any ancestor operation involving `INODE_IS_SYNC_ROOT` hierarchies | rename into, out of, or of them — "should treat requests to perform these operations as errors" `[PDF p.93]` | Required |
| `INODE_IS_APFS_PRIVATE` | any modification | Required `[PDF p.89]` |
| Inodes 1–15, entries of inode 7, unrecognised entries of private-dir | any modification | Required `[PDF p.96-97]` |
| `bsd_flags` immutable/append-only bits (RS §9.3) | per their meaning | Prudent (it is what the owner asked for) |
| Firmlink (`com.apple.fs.firmlink`), purgeable (`INODE_IS_PURGEABLE`, PURGEABLE_FLAGS xfield), dataless (`SF_DATALESS`) objects | modification; delete of plain purgeable files is harmless | Prudent |
| Creating hard links, clones, device nodes | the request | Prudent (not implemented) |

---

## 8. Known bugs and data-loss issues in linux-apfs-rw's write path

Compiled from the issue tracker (#1–#148 enumerated) and the commit log back to 2021. Root causes are the
maintainer's where he stated one, otherwise the reporter's analysis that the fix commit implicitly accepts. No
issue about reaper bugs, macOS kernel panics caused by Linux-written volumes, or full-disk corruption was found;
absence from a small project's tracker is weak evidence.

| Ref | What happened | Lesson for this writer |
|---|---|---|
| `#130` (open, 2026-10) | After a long random-write test 12 files had wrong contents while `fsck_apfs` reported the volume OK. One confirmed cause: write, fsync, truncate down, write into the block after the old last block → stale bytes in the gap (fix `c:37b8ac1`). A December report of growing mismatches with a clean apfsck was unconfirmed | Neither checker looks at file contents. Only a byte-for-byte comparison against an independent model catches this class. Zero-tail rules, §5.6 |
| `#133` (closed) | A Linux `cp --reflink` copy changed when macOS later wrote the original: the driver shared one data stream between two inodes by refcount; macOS writes a shared stream in place. Fix `c:6cf6de8` "Don't create dstreams with multiple references"; older clones stay entangled | Never create a `DSTREAM_ID` with refcnt > 1. A clone needs its own stream id sharing only physical extents. Both checkers passed the bad state |
| `#136` (closed) | Reading a file macOS had extended corrupted the volume: the atime update rewrote `alloced_size` as `round_up(size)`, discarding macOS's preallocated tail. Fixes `c:949677e`, `c:a2931f3`, `c:b34ab93` | Metadata rewrites copy the DSTREAM xfield verbatim; never write on read; expect allocations beyond EOF |
| `#138` (closed) | The #136 fix dereferenced an unassigned pointer and crashed even read-only mounts | A repair-on-read path runs on every lookup; do not add one |
| `#137` (closed) | No cache flush was ever issued; 39 of 40 fsync points were not on disk under `dm-log-writes`. Fix `c:4986b63` adds a flush before and after the superblock write | §1.5. The maintainer was surprised xfstests had not caught it: ordinary test suites do not test durability |
| `#134` (closed) | An expected `setxattr` failure aborted the transaction: mount went read-only and an earlier unrelated operation was lost; the first fix leaked a large value's stream | Validate before modifying; separate "expected error" from "corruption" (§1.8, §5.7) |
| `#135` (closed) | Rename over an existing name stored a spelling taken from a different-case/NFC lookup | Names come from the caller or the disk, never from an insensitive cache |
| `#139` (open) | Appends hang when page size > block size (tail-zeroing re-enters the write path) | Tail zeroing must not re-lock the cache unit being written; test cache-unit ≠ block size |
| `#127` (merged) | New symlinks/empty directories lacked `INODE_NO_RSRC_FORK`; `fsck_apfs -W` on macOS 27.2 complained | Current `fsck_apfs` is stricter than Apple's text; validate with `-W` |
| `#141` (open PR) | Surprise removal of a read-write card, then unmount, oopsed in spaceman load; IP bitmaps leaked | Test device removal mid-transaction; every error path of spaceman load |
| `#90` (open) | Read-write mount "suddenly becomes read-only", never diagnosed | Abort-to-read-only is the right failure mode but must log its cause |
| `c:dfdafd2` | A gap in the data ring made macOS discard the last transaction silently | §1.3 contiguity; verify on macOS that the *last* change is visible, not just that the volume mounts |
| `c:19b8d6d` (apfsprogs) | mkapfs output was rejected by Apple's driver until macOS had written once; `fsck_apfs` passed | `fsck_apfs` passing does not prove macOS will mount the latest checkpoint |
| `c:0313a0f` | Multi-block spaceman on large containers; driver reworked to keep all ephemeral objects in memory and rewrite them all | Design for multi-block ephemeral objects and several map blocks from the start |
| `c:49507c6`, `c:53a9145`, `c:6ab4fba`, `c:5e23427` | IP-bitmap rotation was implemented wrongly for years; multi-block IP bitmaps above ~1.3 TiB; tail-is-free off-by-one in the checker | §2.7 exactly; test a container large enough for a multi-block IP bitmap |
| `c:e6eb67c`, `c:076e715`, `c:ca493f9`, `c:c012e6c`, `c:3682c03` | The free queues repeatedly filled ("free queue has too many nodes" → read-only), on tiny containers and under fragmentation; resolved by releasing everything at each transaction start | Capacity triggers (§2.6); test a 5 MiB container, where the pool has 6 blocks and a transaction uses 2 |
| `c:514a216` | Deleting one heavily fragmented file overflowed the main free queue | Split large deletes (§6.2) |
| `c:e7983cb` | Rare tree corruption when a split followed an insert at index 0 | Restart from the root after any split (§4.4) |
| `c:d741655`, `c:8c33086` | Blocks of snapshot-owned (`KIND_UPDATE`) extents were freed; `apfs_fs_alloc_count` wrong after splits with snapshots | Snapshots are a separate project (§7.2) |
| `c:781e002` | In-memory undo of aborted transactions never worked | Abort = read-only until remount |
| `c:177a0fe`, `c:9ae07db` | Block 0 left stale in one unmount path; a bad block 0 after a crash blocked mounting | §1.6 |
| `c:0e42d32`, `c:f10e87d`, `c:601d625` (2021) | Early commits were not effective / checksums written too early | Checksums at serialisation; one commit path |
| `c:31df49c`, `c:a55f0ef` | Writes to compressed files had to be banned | §7.3 |
| apfsprogs `c:12731e6`, `c:a030708`, `c:16b9995` | macOS itself can leak one omap or snapshot-metadata block; apfsck was relaxed | A pre-existing leak on a macOS volume is not this writer's bug; record a baseline before testing |

Pattern: almost every serious bug involved state that **macOS** had written (preallocated tails, clones, case
folding, large-container layouts) or a property no checker tests (contents, durability, which checkpoint macOS
picks). Self-made volumes and checker passes would have missed all of them.

---

## 9. Validation plan

### 9.1 `fsck_apfs` on macOS

Synopsis (man page, 2023 revision): `fsck_apfs [-n | -y] [-q] [-l] [-s] [-S] [-o] [-b num] [-c] [-C] [-d]
[-E path] [-F | -M] [-g | -x] [-W] [-T] [-D] device`. Relevant options: `-n` never repair; `-y` always repair;
`-q` quick check; `-l` live check of a mounted container; `-s` print space-verification summary; `-S` skip
snapshot iteration; `-o` repair overallocations; `-d` debug output; `-E path` copy the warning/error summary
(`-` = stdout); `-W` treat warnings as fatal; `-T`/`-D` B-tree node repair. The man page for macOS 26/27 was not
found; run `fsck_apfs` with no arguments on the test Mac for the current list.

```sh
# never let fsck repair a test image: a repair hides the writer's bug
diskutil unmountDisk /dev/diskN                       # container must not be mounted
sudo fsck_apfs -n -W -s -d /dev/rdiskNsM              # the APFS container device; full check, warnings fatal
echo $?                                               # must be 0
# raw image files:
hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage image.raw
```

Pass criteria: exit status 0 with `-n -W`; no "warning:" lines; the space summary consistent. Use a macOS at
least as new as the newest one that ever mounted the volume — an older `fsck_apfs` on a newer format can
misreport or damage.

Then, on the same Mac, things `fsck_apfs` does not prove:

- Mount it and confirm the **last** operation performed by the writer is visible (`c:dfdafd2`).
- Compare every file's SHA-256 against the model; compare names (byte-exact), sizes, times, modes, xattrs.
- Let macOS modify the volume (create, append, delete, `cp -c` clone, Finder copy), unmount, re-check, and bring it
  back to Windows for another round. Alternate several times.

### 9.2 apfsck (apfsprogs), on Linux or WSL against an image file

`apfsck -cuw image` : `-c` report signs of an unclean unmount, `-u` report unknown features, `-w` report "weird"
states. It only reports. It is stricter than `fsck_apfs` in several places this spec leans on: checkpoint mapping
order and contiguity; IP-bitmap free list; exact free-space accounting in every node; bitmap equality (leaks and
double use); omap record usage; hard-link primary name. It is experimental, may reject valid macOS volumes
(LZVN/LZFSE resource forks from macOS 27 `[apfsprogs #26]`, padded keybag entries `[#25]`), and passes volumes
with wrong contents. Run both checkers; neither replaces the other.

What its checks cover, by area: §1.3 (checkpoint), §2.1–2.9 (spaceman, CIB, bitmaps, queues, IP ring), §3
(omap records and xids), §4 (node accounting, ordering, footer), §5 (inode/xfield flags, link and child counts,
dstream sums, physical-extent refcounts, xattr flags, orphans, volume counters), §6.3 (reaper idle).

### 9.3 Self-check in the writer (debug builds, and after an unclean mount)

Port the cheap invariants and run them on the in-memory state before phase A of every commit in test builds:
ring-overlap rule; mapping contiguity; `Σ ci_free_count == sm_free_count`; `sfq_count`/`sfq_oldest_xid`; IP list
walk; per-node fit and ordering; `bt_key_count`/`bt_node_count`; "no block is both freed and written in this
transaction"; "no block written in phase A is referenced by the previous checkpoint" (keep the set of blocks
allocated this transaction and assert every write target is in it or in a ring slot).

### 9.4 Differential and stress tests

1. Model-based random operations (create, write at random offsets, truncate both ways, rename incl. case-only and
   over existing, delete, mkdir/rmdir, xattr set/replace/delete across the 3804-byte boundary) with a commit at
   random points; after every N operations remount read-only with the RS reader and compare against the model by
   hash.
2. Boundary sizes: 0, 1, 4095, 4096, 4097 bytes; extend-by-hole then partial fill; write straddling a hole edge;
   shrink to mid-block then extend (the `#130` case).
3. Tree shapes: enough files in one directory to split leaves and grow the fs tree to 3–4 levels; delete them all
   (nodes emptied and removed; the tree ends up holding only the records of inodes 2 and 3, possibly still at its
   grown height since §4.5 never shrinks it);
   names sharing a hash; maximum-length names; a 3.8 KiB xattr next to large keys (single-record nodes).
4. Space: fill to ENOSPC and delete everything, checking that free space returns to the baseline after two more
   commits; a tiny container (5–50 MiB) to hit queue and pool limits; a container > 1.3 TiB (sparse image) for a
   multi-block IP bitmap and, if supported, > 3 TiB for a multi-block spaceman.
5. macOS-origin state: files with preallocated tails (append on macOS, no close-time trim), clones (`cp -c`),
   compressed files, hard links, a directory with thousands of entries, a volume with non-empty free queues at
   unmount (any busy volume). Verify refusals of §7 trigger and that permitted operations keep both checkers clean.
6. Record a **baseline** `fsck_apfs`/apfsck result for each macOS-made image before the writer touches it.

### 9.5 Crash injection

Do it at the block-device layer of the test harness: log every write and flush in order; for each cut point,
materialise "all writes up to the last completed FLUSH, plus an arbitrary subset (and arbitrary order) of the
writes after it", then run the RS reader, apfsck, and the hash comparison. This models a drive that reorders
within a flush epoch — the same idea as Linux `dm-log-writes`, which is how `#137` was demonstrated.

Cut points worth their own test cases:

| # | Cut | Expected |
|---|---|---|
| 1 | In phase A after only data blocks | previous checkpoint; no change visible |
| 2 | In phase A after tree nodes but before ephemeral objects | previous |
| 3 | In phase A with map blocks written but a subset of ephemeral objects missing | previous |
| 4 | After phase A complete, before barrier 1 returns, with any subset dropped | previous |
| 5 | After barrier 1, before the superblock write | previous |
| 6 | Superblock write torn: each prefix of its eight 512-byte sectors | previous (checksum fails) |
| 7 | Superblock written, barrier 2 not completed: both outcomes | previous or new, each fully consistent |
| 8 | **Negative control**: build with barrier 1 removed, drop phase-A writes but keep the superblock | must be detected as corrupt by the checkers — proves the harness can see the failure the barrier prevents |
| 9 | After barrier 2, before/while block 0 is written at unmount; torn block 0 | new checkpoint; block 0 stale or bad but the rings are found |
| 10 | Two consecutive commits, cut in the second | first commit's state; then check that blocks freed in the first were not reused before it was durable |
| 11 | Commit that wraps the descriptor ring, and one that wraps the data ring (object straddling the end) | as 1–7 |
| 12 | Commit that rotates the IP bitmap, and the 16th consecutive rotation of the same block | as 1–7; IP list invariants hold |
| 13 | Commit containing a node split, a root growth, and a node deletion | as 1–7 |
| 14 | A multi-transaction delete (§6.2): cut between its transactions | orphan visible in private-dir with `nlink` 0; resumed and finished at next mount; both checkers clean in the intermediate state |
| 15 | Device disappears mid phase A (all subsequent I/O fails) | writer goes read-only without touching the superblock; on re-attach, previous checkpoint |
| 16 | Remount after each of the above and immediately commit a new transaction | the new commit reuses the aborted xid and ring slots; both checkers clean |

For each point also verify on macOS (not only with checkers) for at least a sampled subset: it mounts, shows the
expected checkpoint, and a subsequent macOS write followed by `fsck_apfs -n -W` is clean.

Finally, real hardware: unplug the actual SSD model during sustained writes, repeatedly, and check — the flush
behaviour of its USB bridge is not documented anywhere I found.

---

## 10. UNVERIFIED items and source conflicts

### 10.1 UNVERIFIED (one source lineage or none)

| # | Item | Basis | How to settle |
|---|---|---|---|
| 1 | The commit order and two flushes are what macOS does | follows from the format; linux-apfs-rw adopted it; Apple silent | not needed — it is sufficient regardless of what macOS does |
| 2 | macOS validates only map blocks + ephemeral objects of the newest checkpoint, and how far back it falls | PDF p.26-27 + two commit messages | crash-injection images mounted on macOS |
| 3 | Releasing all free-queue entries older than the current xid is acceptable to macOS | linux-apfs-rw practice since 2025-03 | alternate-writer rounds with `fsck_apfs`; inspect queue state macOS leaves |
| 4 | Order of ephemeral objects in the data ring beyond contiguity | linux-apfs-rw keeps read order | inspect macOS images; try permutations on macOS |
| 5 | When macOS rewrites block 0; its reaction to a torn block 0 | PDF p.8 ("typically"), linux-apfs-rw unmount-only | observe a mounted Mac volume's block 0 over time |
| 6 | Allocation zones (`sm_datazone`) can be ignored | linux-apfs-rw ignores them | long alternate-writer runs |
| 7 | No merging/rebalancing of underfull nodes is acceptable to macOS | linux-apfs-rw practice; apfsck has no fill check | mass create/delete then macOS use + `fsck_apfs` |
| 8 | Compact rebuilt nodes with a minimal TOC are acceptable for every tree macOS reads | they equal freshly created nodes | same |
| 9 | Xfields must be in ascending type order | samples + linux-apfs-rw; apfsck does not check | write a permuted inode on a scratch image, run `fsck_apfs -W` |
| 10 | Sparse flag/xfield should remain (value 0) or be removed when the last hole is filled | linux-apfs-rw keeps both, unsure | both variants through `fsck_apfs -W` |
| 11 | `default_crypto_id` / `crypto_id` = 0 on unencrypted volumes for new files | linux-apfs-rw; PDF silent | read a macOS-created file on an unencrypted external volume `[SAMPLE]` — cheap, do first |
| 12 | Incompatible feature bit 0x80 and file-extent flag 0x02 mean "preallocated tail" and nothing more | linux-apfs-rw's guess ("I fear I might be missing something") | inspect target disks; macOS round-trips |
| 13 | macOS's use of `DSTREAM_ID.refcnt > 1` | PDF defines the field only | inspect clones made by `cp -c` on macOS |
| 14 | Orphan naming `0x<ino>-dead` is what macOS uses / tolerates from others | linux-apfs-rw + apfsck | crash macOS mid-delete of a huge file and inspect; or avoid by keeping deletes in one transaction |
| 15 | `write_generation_counter`, `total_bytes_written`, `apfs_last_mod_time` must be maintained | PDF says so; no checker verifies; linux-apfs-rw skips two of them | harmless to maintain |
| 16 | Not updating `apfs_cloneinfo_xid` is the safe choice | PDF p.59, 91 read together | `[inferred]`; macOS round-trip with clones |
| 17 | `fsck_apfs` option list for macOS 26/27 | 2023 man page | run it on the test Mac |
| 18 | Size thresholds: multi-block IP bitmap ≈ 1.3 TiB, multi-block spaceman ≈ 3–8 TiB, CABs ≈ 7.8 TiB | commit messages and arithmetic from `[MK]`; macOS's array offsets may differ from mkapfs's | read `sm_o` size and offsets from the real disks |
| 19 | Everything in §2 about polarity, the IP ring and queue semantics | linux-apfs-rw/apfsprogs (one author) + libfsapfs for array offsets; PDF gives structs only | consistent with every macOS image apfsck passes, which is strong but single-lineage |

### 10.2 Conflicts

| # | Topic | Source A | Source B | Use |
|---|---|---|---|---|
| 1 | `INODE_NO_RSRC_FORK` on objects that cannot have a fork | PDF p.92: neither flag set is valid | `fsck_apfs -W` (macOS 27.2) demands 0x8000 `[LRW#127]` | set 0x8000 always |
| 2 | Maximum embedded xattr size | PDF: "smaller than" 3804 | linux-apfs-rw/apfsck: ≤ 3804 | write embedded only below 3804; accept 3804 when reading |
| 3 | `apfs_modified_by` timing | PDF: when you modify a volume | linux-apfs-rw: once, at unmount | first modifying transaction, then update index 0 |
| 4 | Node split point | PDF: in half, or append-style with `SEQUENTIAL_INSERT` | linux-apfs-rw: half by record count regardless of the flag | by bytes; both are permitted hints |
| 5 | Rename | PDF: `date_added` kept within a directory | linux-apfs-rw: link+unlink, new `date_added`, sibling records for everything | §5.8 |
| 6 | Free-queue retention | 16 IP-bitmap generations imply history | linux-apfs-rw releases everything older than the current xid | §2.6, flagged UNVERIFIED 3 |
| 7 | `xf_used_data` | PDF: includes headers | disk: padded values only | RS §12.1 #2 |
| 8 | `om_tree_oid` "virtual" | PDF p.45 | physical in practice | RS §4.1 |

---

## 11. Build order

Each step is testable against images with both checkers before the next begins.

1. Mount for write: RS §3.3 with full ephemeral verification; load spaceman, both queue trees, reaper, IP bitmaps;
   evaluate §7; run the §9.3 self-check on the loaded state.
2. Empty transaction: copy volume superblock + omaps + fs-tree root, `release_old`, rotate IP bitmap, write a
   checkpoint (§1.5), remount, both checkers. This exercises §1, §2 and §3 with no file-system change and is the
   riskiest step.
3. B-tree insert/replace/delete with rebuild serialisation, split, root growth, node deletion (§4), driven first
   by omap and free-queue use from step 2, then by fs-tree records.
4. Create/delete of empty files and directories; rename (§5.3–5.5, §5.8, §6).
5. Data: write with new extents, holes, truncate, physical-extent refcounts (§5.6).
6. Xattrs and symlinks (§5.7).
7. Large deletes via orphans (§6.2); clean unmount with block 0 (§1.6).
8. Crash injection (§9.5) and macOS round-trips (§9.1) as release gates, repeated for every macOS version.
