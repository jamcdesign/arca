# Crash-safe APFS write support outside Apple (state: 30 December 2026)

Labels: **[DOC]** = vendor documentation or paper; **[SRC]** = read from project source code; **[REPORT]** = bug report by a user or maintainer; **[CLAIM]** = disputed or third-party claim. Most web pages and source files were read through a summarising fetch tool; the Apple PDF was text-extracted and read directly. "search snippet only" marks items whose page was not opened.

Short overall answer: Apple documents the on-disk structures and explicitly contemplates non-Apple implementations, but does not document a write procedure, and leaves the allocator and reaper nearly undescribed. The most active open-source writer, linux-apfs-rw, still had silent wrong-content, missing-flush and macOS-interoperability bugs reported in October-December 2026. "No risk of data loss" is not supported by any source found.

## 1. Apple File System Reference: revision, third-party use, gaps

### Takeaway
The copy Apple serves is still dated 2020-06-22 (181 pages). It is expressly written for, among others, "an implementation of Apple File System on another platform", but it is a description of data structures, not a guide to writing safely. The space manager and reaper chapters are mostly bare structs.

### Cited Findings
- [DOC] Latest revision in the served PDF: 2020-06-22 (added Sealed Volumes). Earlier: 2020-05-15, 2019-02-07, 2019-01-24 (software encryption on macOS), 2018-09-17 (first version, for "read-only access" to unencrypted, non-Fusion storage) (pp. 179-180) — [Apple File System Reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] Audience includes disk recovery utilities and implementations on another platform (p. 7). It gives rules addressed to "other implementations" — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] The legal page says it is meant for developing applications "only for Apple-branded products", grants no licence to the technology, and disclaims accuracy ("AS IS") (p. 181). This sits awkwardly with p. 7; not legal advice — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] The placeholder "No overview available" appears 47 times in the document, by text count. 15 are in the Space Manager chapter (pp. 159-163) and 7 in the Reaper chapter (pp. 164-167). `spaceman_phys_t`, the free queues, the internal-pool bitmap, chunk info and `nx_reaper_phys_t` are given as structs with almost no semantics — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] Neither "flush" nor "barrier" occurs anywhere in the extracted text — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] Encryption: "This document describes only software encryption"; with hardware encryption only the kernel can interact with internal storage (p. 135) — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] Sealed volumes: hashed B-trees; the flag means the volume cannot be modified (pp. 69, 150). `NX_INCOMPAT_FUSION` marks Fusion containers (p. 38) — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- APFS has kept changing since then: macOS 11 is 1677.x, macOS 26.0 is 2632.x and macOS 26.5.2 is 2811.121.1. Version details are not documented by Apple — [Eclectic Light, 22 Jul 2026](https://eclecticlight.co/2026/07/22/understand-apfs-version-numbers/)

### Inferences
- About six years of APFS releases are not reflected in the reference. Newer behaviour must be reverse engineered.
- Reading is reasonably specified; correct allocation, freeing, snapshot deletion and reaping are not.

### Gaps
- No source found listing on-disk changes in macOS 26 or 27. Absence of evidence is not evidence of no change.

## 2. On-disk commit protocol and checksums

### Takeaway
APFS commits by copy-on-write plus a new checkpoint, with the container superblock written last. This gives metadata crash consistency only if the writer orders and flushes writes properly, which Apple does not spell out. Ordinary user data is not checksummed.

### Cited Findings
- [DOC] In-memory state is periodically written as a checkpoint, "followed by a copy of the container superblock". An interrupted checkpoint is invalid and ignored at the next mount, rolling back to the last valid state (p. 8) — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] On-disk objects are "never modified in place". Physical, virtual and ephemeral objects differ in lookup; virtual objects are resolved through an object map by object id plus transaction id (pp. 7, 10) — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] Mount: use block zero only to locate the checkpoint area; choose the superblock with the highest transaction id and valid magic and checksum; if any ephemeral object is malformed, fall back to an older checkpoint (p. 26) — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] Objects carry a Fletcher-64 checksum in `o_cksum` (p. 11). Hashes of file data are documented in the Sealed Volumes chapter (p. 157) — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- "APFS checksums its own metadata but not user data"; Apple engineers pointed to device ECC (2016, based on conversations at WWDC) — [Adam Leventhal](https://ahl.dtrace.org/2016/06/19/apfs-part5/)
- [SRC] linux-apfs-rw's current commit: flush inodes, free queue, internal-pool bitmaps, ephemeral objects and checkpoint maps; write and wait; device flush; write superblock; write and wait; device flush — [transaction.c](https://raw.githubusercontent.com/linux-apfs/linux-apfs-rw/master/transaction.c)
- [REPORT] Those device flushes are recent: until November 2026 the driver sent no flush or FUA on fsync, sync or umount — [issue #137](https://github.com/linux-apfs/linux-apfs-rw/issues/137)

### Inferences
- Minimum safe order: data and new metadata, flush, superblock, flush (or preflush plus FUA). This is inferred from the format and the Linux driver, not stated by Apple.
- Because file data has no checksum, a driver bug that writes wrong contents can leave a volume that every checker calls healthy. Issue #130 below is an observed example. Independent file hashes are necessary.
- Blocks freed in one transaction must not be reused while an older checkpoint or a snapshot still needs them. The role of the poorly documented free queues makes this a prime risk area.

### Gaps
- No Apple source found describing its own flush sequence.

## 3. Compatibility flags and unknown features

### Takeaway
Apple's rule is clear: ignore unknown optional features, mount read-only on unknown read-only-compatible features, and refuse to mount on unknown incompatible features. A safe writer should be stricter than that.

### Cited Findings
- [DOC] That three-level rule is given for the container (p. 29) and the volume (p. 53) — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] No read-only-compatible flags are defined in the 2020 document, for container (p. 38) or volume (p. 68) — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [DOC] Other implementations "must not modify" `nx_newest_mounted_version` (p. 35). Many reserved flags and fields must be preserved but never set; `NX_RESERVED_2` must be removed when modifying the container (p. 37). An extended field that depends on file data must be updated, or removed if not understood (p. 113) — [Apple reference](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [SRC] linux-apfs-rw refuses unknown incompatible features and refuses read-write on unknown read-only-compatible ones, on sealed volumes, on volumes with dataless snapshots, and on Fusion drives. Without the `readwrite` option it stays read-only: "experimental writes disabled to avoid data loss" — [super.c](https://raw.githubusercontent.com/linux-apfs/linux-apfs-rw/master/super.c)
- Even Apple's own older tools are a hazard: using older Disk Utility or fsck on newer APFS risks errors, failure "and at worst damage" — [Eclectic Light](https://eclecticlight.co/2026/07/22/understand-apfs-version-numbers/)

### Inferences
- Recommended policy: allow writes only on an explicit allowlist (known flags, no snapshots, no encryption, no Fusion, not sealed, 4 KiB blocks, tested APFS version), and otherwise mount read-only.
- `nx_newest_mounted_version` can be read to detect a container touched by a macOS newer than the last one tested.

### Gaps
- Whether Apple always sets a flag when semantics change is unknown, so flags alone may not reveal every change.

## 4. Existing implementers: limits and reported bugs

### Takeaway
Open source: experimental, read-only by default, with serious bugs reported in the last three months. Commercial: Paragon falls back to read-only for snapshots and FileVault, and does not write to cloned files.

### Cited Findings
**linux-apfs-rw**
- README: "real risk of data corruption"; mounts read-only by default; reverse engineered with limited testing; encryption not implemented even for reading; Fusion writes likely never — [README](https://raw.githubusercontent.com/linux-apfs/linux-apfs-rw/master/README.rst)
- [REPORT] #130 (open; Oct 14, 2026): after a long random write test, 12 files had wrong contents while `fsck_apfs` said the volume appeared OK. Some mismatches may come from the test script mishandling a full disk, but a separate minimal case showed stale data after fsync, truncate, extend. With PRs #131 and #132, a stress round had 0 mismatches across 3,179 files. A Dec 15 report (posted by an AI agent, disclosed) describes growing mismatches with a clean apfsck; the maintainer had not confirmed it on the latest revision — [issue #130](https://github.com/linux-apfs/linux-apfs-rw/issues/130)
- [REPORT] #137 (closed; Nov 2026): no flush or FUA was ever sent. Under dm-log-writes, 39 of 40 fsync points had older state on disk, although every crash point still mounted and passed apfsck. After fix 4986b63, 120 of 120 points were correct; fsync went from about 0.17 ms to 0.9 ms in that VM. The maintainer was surprised xfstests had not caught it — [issue #137](https://github.com/linux-apfs/linux-apfs-rw/issues/137)
- [REPORT] #136 (closed; Nov 2026): merely reading a macOS-extended file on a read-write mount could make the volume fail `fsck_apfs`, through an access-time update. Fixed in 949677e — [issue #136](https://github.com/linux-apfs/linux-apfs-rw/issues/136)
- [REPORT] #133 (closed; Nov 2026): a Linux `cp` clone changed when macOS later wrote to the original. Fixed in 6cf6de8, but clones made by older driver versions remain at risk — [issue #133](https://github.com/linux-apfs/linux-apfs-rw/issues/133)
- [REPORT] #139 (open): appends hang on 16K-page kernels; the maintainer cannot test that configuration — [issue #139](https://github.com/linux-apfs/linux-apfs-rw/issues/139)

**Paragon APFS for Windows**
- [DOC] Read/write: standard volume on one physical disk. Read-only: FileVault volumes and volumes with local snapshots. Not supported: Fusion, T2 system volumes. Page undated — [Paragon KB 7238](https://kb.paragon-software.com/article/7238)
- [DOC] Cloned files can be read, copied and renamed but not written, modified, created or deleted. No format or verify function. Names macOS 12 as the supported APFS origin — [Paragon product page](https://www.paragon-software.com/home/apfs-windows/)

### Inferences
- The Linux bugs cluster around interaction with macOS-written state (clones, overallocated extents, case folding), which self-tests on self-made volumes would miss.
- A volume used by Time Machine or holding snapshots would be read-only under Paragon's rules. The same limit is sensible for a custom driver's first version.

### Gaps
- Paragon's public pages give no test methodology, crash-safety statement or confirmed macOS 26/27 support. MacDrive's documentation was not opened.

## 5. Validation required, and checkers without macOS

### Takeaway
No non-macOS checker found is presented as production-grade. `apfsck` runs on Linux and is useful, but calls itself experimental. A credible programme needs macOS as referee, content hashes, and crash replay at every flush point.

### Cited Findings
- [DOC] `apfsck` is "experimental", only reports and never repairs, may be dangerous on malicious images, and sends users to Apple's tools for repair. `-u` reports unknown features, `-w` unexplained inconsistencies — [apfsck man page](https://manpages.debian.org/testing/apfsprogs/apfsck.8)
- The apfsprogs suite (mkapfs, apfsck, apfs-snap, apfs-label) is described as experimental and mainly for testing the kernel module — [apfsprogs](https://github.com/linux-apfs/apfsprogs)
- The two checkers are complementary: apfsck found a hard-link name error; the maintainer calls it more thorough than Apple's in some areas; yet both can pass while contents are wrong — [issue #130](https://github.com/linux-apfs/linux-apfs-rw/issues/130)
- [DOC] dm-log-writes records writes respecting flush and FUA, then replays to any point, running a check at each, to simulate worst-case power failure — [Linux kernel docs](https://docs.kernel.org/admin-guide/device-mapper/log-writes.html)
- [DOC] CrashMonkey and Ace: 24 of 26 known crash-consistency bugs reproduced, plus 10 new ones in mature Linux filesystems, 7 present since 2014. Most need three or fewer operations; all studied bugs followed fsync-type calls — [OSDI 2018](https://www.usenix.org/conference/osdi18/presentation/mohan)
- [DOC] Windows: Microsoft's HLK includes IfsTest-based installable-file-system tests (search snippet only) — [HLK reference](https://learn.microsoft.com/en-us/windows-hardware/test/hlk/testref/e84242de-56a9-4e6b-8f8c-ad3f7252cec7)

### Inferences
Proposed gates before touching real data (synthesis, not from a single source):
1. Work only on disk images and disposable drives.
2. Compare every file by hash against an independent model after remount, including truncate/extend, clones, sparse files, hard links, case-only renames, xattrs and a full disk.
3. Record writes and replay a crash at every flush; run apfsck and `fsck_apfs`, and check that fsynced data is present.
4. Differential rounds alternating Windows writes and macOS writes on the same volume, with `fsck_apfs` from a macOS at least as new as the volume.
5. Fuzz the parser with malformed images.
6. Real power-cut and unplug tests on the exact SSD model.
7. Repeat after each macOS update.
- Without access to a Mac, gate 4 cannot be met. That alone prevents a "safe" claim.

### Gaps
- No independent validation of apfsck's coverage, and no published APFS-specific fuzzing or power-cut study, was found.
- WinFsp's own test suite was not verified.

## 6. USB hazards and SanDisk Extreme drives

### Takeaway
SanDisk's list of affected drives includes the Extreme Portable 4TB (SDSSDE61-4T00) and the Extreme PRO 1/2/4TB. The non-PRO Extreme Portable 2TB is NOT in that table. The serial number, checked on SanDisk's page, is what settles it for a given unit.

### Cited Findings
**SanDisk**
- [DOC] Affected by a firmware issue causing unexpected disconnects: Extreme Portable 4TB SDSSDE61-4T00; Extreme PRO 1TB SDSSDE81-1T00, 2TB SDSSDE81-2T00, 4TB SDSSDE81-4T00; WD My Passport SSD 4TB WDBAGF0040BGY. Resolved in drives made in 2023 or later, whose serials start with 23 or higher. Updated 17 Nov 2026 — [SanDisk answer 50763](https://support-en.sandisk.com/app/answers/detailweb/a_id/50763)
- [DOC] SanDisk says to create and verify a backup before updating firmware — [SanDisk answer 50763](https://support-en.sandisk.com/app/answers/detailweb/a_id/50763)
- [DOC] Official lookup: enter the serial number and OS. That page names the families E61 and E81 without capacities, so an E61 2TB owner should still check — [SanDisk firmware page](https://support-en.sandisk.com/app/firmwareupdate)
- [DOC] Separately, SDSSDE61 4TB and 8TB have firmware v2.1.2 (16 Jun 2025), installed through the SANDISK App 2.1.2 or later; notes say only "Performance improvements" — [SanDisk KB](https://community.sandisk.com/knowledge-base/post/sandisk-extreme-portable-4tb-and-8tb-ssd-sdssde61-firmware-update-for-w1Qm5esI8xNxQrA)
- [CLAIM] Data-recovery firm Attingo blamed hardware (solder, component size) in Extreme PRO drives (search snippet only) — [Tom's Hardware](https://www.tomshardware.com/news/sandisk-extreme-pro-failures-are-due-to-design-flaw). Western Digital denied a hardware fault (search snippet only) — [Tom's Hardware](https://www.tomshardware.com/news/western-diigital-denies-sandisk-extreme-pro-ssd-hardware-issues). Unresolved.

**Windows and USB**
- [DOC] Quick removal is the default since Windows 10 1809: Windows does not cache writes, which can reduce performance. Better performance allows caching, but unplugging without Safely Remove risks losing data — [Microsoft](https://learn.microsoft.com/en-us/windows/client-management/client-tools/change-default-removal-policy-external-storage-media)
- [DOC] In its Transactional NTFS guidance Microsoft says Windows supports the FUA flag only for SCSI and Fibre Channel disks, and that commodity ATA/SATA/USB drives have periods of vulnerability to power failure unless the drive's write cache is disabled — [Microsoft TxF](https://learn.microsoft.com/en-us/windows/win32/fileio/deploying-transactional-ntfs)
- Some USB-SATA bridges claim write-back caching but do not support SYNCHRONIZE CACHE (search snippet only; 2015 thread, page refused access) — [Linux kernel list](https://lore.kernel.org/all/Pine.LNX.4.44L0.1512031320580.1324-100000@iolanthe.rowland.org/)

### Inferences
- "Maximum disk speed" and "no risk" pull against each other: durability needs cache flushes, and issue #137 shows a measurable fsync cost.
- A driver should use explicit flushes and not depend on FUA over USB, and should go read-only on any flush error or disconnect.
- A drive that disconnects by itself is a repeated surprise-removal test. Firmware status should be settled before any write testing.

### Gaps
- How the bridge in these SanDisk models handles flush or FUA is not documented in any source found; it needs testing.
- No official statement found that the E61 2TB is unaffected; it is only absent from the list.
- The user's exact models and serials are unknown (no local disk was accessed).

## 7. How long filesystems take to mature

### Takeaway
Evidence points to many years, and to bugs persisting even in mature filesystems. No source gives an estimate for an APFS writer, so none is offered.

### Cited Findings
- [DOC] A study of eight years of Linux filesystem changes covered 5,079 patches — [FAST 2013](https://www.usenix.org/conference/fast13/technical-sessions/presentation/lu)
- Its authors' summary reports that bug numbers stay roughly constant over a filesystem's lifetime, over 50% of bugs are semantic, and nearly 40% occur on failure-handling paths (search snippet only) — [;login: 2013](https://research.cs.wisc.edu/adsl/Publications/fsstudy-login13.pdf)
- [DOC] Seven crash-consistency bugs found in 2018 had been in the Linux kernel since 2014 — [OSDI 2018](https://www.usenix.org/conference/osdi18/presentation/mohan)
- bcachefs dropped its experimental label only a few months before June 2026, with caution still advised — [Linuxiac](https://linuxiac.com/bcachefs-is-no-l)

### Inferences
- A single-user driver lacks the field exposure that surfaces rare bugs. linux-apfs-rw, with outside testers, still had basic durability and interoperability bugs found in late 2026.
- The implementation language does not address these failures: Rust can prevent memory errors, but the bugs above are ordering, format-semantics and interoperability errors.
- Defensible conclusion: a read-only driver is a realistic goal. A writer can be made progressively safer, never risk-free, and should not hold the only copy of any file.

### Gaps
- No cited effort or cost figure for an APFS read/write driver was found.
