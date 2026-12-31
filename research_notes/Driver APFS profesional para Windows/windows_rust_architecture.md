# Windows 11 filesystem architecture in Rust for a private APFS implementation (state: 30 December 2026)

Labels: [MS] = Microsoft documentation; [PROJECT] = claim by the project about itself; [INDEP] = third party; [ANECDOTE] = single user report; [DATED] = old evidence. Many pages were read through a summarising fetch tool, so check exact wording before quoting.

## 1. User-mode options versus a kernel file system driver

### Takeaway
WinFsp 2026 (v2.2) plus a Rust user-mode service is the best fit: a real drive letter in Explorer, memory-mapped files, and an already signed kernel component. APFS parsing bugs stay in a user process. "Near disk speed" is plausible for large sequential files but not proven for APFS on USB; opening many small files is the known weak spot.

### Cited Findings
**WinFsp**
- Consists of a kernel-mode file system driver plus a user-mode DLL, so the file system itself is written without kernel code. Native, FUSE2, FUSE3 and .NET APIs; Windows 7 to 11; x86, x64, ARM64 — [WinFsp repo](https://github.com/winfsp/winfsp)
- Licence: GPLv3 with a special exception for free/open-source software; commercial licence available from the author — [WinFsp repo](https://github.com/winfsp/winfsp)
- Actively maintained. Latest is WinFsp 2026 (v2.2, build 2.2.26323), 19 November 2026 (year inferred from the build number), with security, deadlock and relative-open fixes — [releases](https://github.com/winfsp/winfsp/releases)
- [PROJECT] "Stable software without any known kernel mode crashes" — [repo](https://github.com/winfsp/winfsp). Qualified by its own release notes: v2.1 (June 2025) fixed rare Windows 11 BSODs, and the 2.2 series fixed deadlocks — [releases](https://github.com/winfsp/winfsp/releases)
- CVE-2026-3006 affects WinFsp 2.1.25156 and lower — [CSA Singapore](https://csa.gov.sg/alerts-and-advisories/alerts/al-2026-043). It is a local race condition that may lead to a kernel heap overflow — [Red Hat](https://access.redhat.com/security/cve/CVE-2026-3006). Fixed from v2.2B1; CVE-2026-7162 fixed from v2.2B2 — [releases](https://github.com/winfsp/winfsp/releases)
- [PROJECT] Performance "rivals or exceeds that of NTFS in many file system scenarios". The in-memory sample beats NTFS in most tests, passthrough-to-NTFS wins cached I/O, and memory-mapped read/write is identical to NTFS. NTFS wins repeated opens and single-file listing. Tested on WinFsp 1.11B3, Windows 11 21H2, internal NVMe; charts are normalised, no MB/s in the text [DATED] — [WinFsp performance testing](https://winfsp.dev/doc/WinFsp-Performance-Testing/)
- [INDEP, DATED 2018] 10,000 opens of one file: about 273 ms NTFS vs 833 ms WinFsp memfs; 10,000 opens over 5,000 files: about 250 ms vs up to 2,342 ms. The maintainer attributed the gap mainly to design: every Open is forwarded to the user process — [WinFsp group](https://groups.google.com/g/winfsp/c/9KZUd7Eq3n0)
- [ANECDOTE, February 2024] External Samsung T5 USB SSD, about 300 MB/s raw: a WinFsp-based encrypted file system (SecureFS) gave about 10 MB/s read and 3 MB/s write until the user disabled "quick removal". Same software on the internal disk: about 300 MB/s. Dokany with a different file system: about 220 MB/s write on the same drive — [WinFsp group](https://groups.google.com/g/winfsp/c/nMZZiiPuxDo)

**Dokany**
- Library, driver, FUSE wrapper and installer are LGPL; control program and samples MIT. Signed drivers shipped with each release; CI runs with Driver Verifier — [Dokany repo](https://github.com/dokan-dev/dokany)
- Latest seen: v2.3.1.1000 (28 September, year not shown). v2.3.0 fixed memory leaks and crashes; v2.1.0 fixed rare BSODs — [Dokany releases](https://github.com/dokan-dev/dokany/releases)
- v2.0.3 improved read/write by 10–42% [PROJECT] — [Dokany releases](https://github.com/dokan-dev/dokany/releases); a reporter measured about 5% average over 1.4.1 [INDEP, DATED 2022] — [issue 1063](https://github.com/dokan-dev/dokany/issues/1063)

**ProjFS and Cloud Files API**
- ProjFS lets a provider project hierarchical data "into the file system"; designed for high-speed backing stores. For slow stores Microsoft points to Cloud Files API [MS] — [ProjFS](https://learn.microsoft.com/en-us/windows/win32/projfs/projected-file-system)
- Cloud Files placeholders are internally NTFS sparse files plus reparse points, per a third-party Rust wrapper — [cloud-filter docs](https://docs.rs/cloud-filter)

### Inferences
- ProjFS and Cloud Files are the wrong shape: they virtualise content into an existing local volume rather than exposing a foreign disk as a drive. Data would be materialised locally and write-back would need separate synchronisation, adding a window for loss.
- A custom kernel driver avoids the user/kernel round trip, but any bug can blue-screen the PC, and an APFS write bug is as destructive in either mode. User mode reduces system-crash risk, NOT disk-corruption risk. Corruption safety comes from the APFS write design: copy-on-write, ordered flushes, checkpoints, fsck, read-only fallback.
- If the user-mode process dies, cached writes not yet committed can be lost. Commit order must make that equivalent to unplugging the cable.
- Require WinFsp 2.2 or later. 2.1 has a published kernel vulnerability.
- Mitigate slow opens with in-memory B-tree, inode and directory caches, plus WinFsp metadata caching. Cached I/O and multi-threaded dispatch should help large design files.

### Gaps
- No independent, current, same-hardware WinFsp vs Dokany vs NTFS benchmark in MB/s found. Benchmark on the user's own drive.
- No published figures for any WinFsp-based APFS implementation.
- WinFsp driver behaviour if the user process hangs was not verified.

## 2. Rust support

### Takeaway
Rust over WinFsp is practical and has a direct precedent: a read/write ext4 driver. Rust in the kernel through windows-drivers-rs is explicitly not recommended for production by Microsoft and has no dedicated file system support.

### Cited Findings
- `winfsp` crate 0.13.3+winfsp-2.1, released 14 December 2026; LGPL-3.0; x86_64 MSVC target; Rust 1.87 badge; 100% of items documented — [docs.rs](https://docs.rs/crate/winfsp/latest)
- Licence is LGPLv3 per the current README — [winfsp-rs README](https://raw.githubusercontent.com/SnowflakePowered/winfsp-rs/master/README.md). Older crate versions (e.g. 0.11.3) were GPL-3.0 — [0.11.3 manifest](https://rust-digger.code-maven.com/src/winfsp-0.11.3+winfsp-2.0/Cargo.toml.orig)
- [PROJECT] Tested with an NTFS passthrough port that passes the tests its C counterpart passes, some excluded. Authors warn the FFI is hard to verify with Miri and unsoundness is possible — [README](https://raw.githubusercontent.com/SnowflakePowered/winfsp-rs/master/README.md)
- Alternative binding: `winfsp_wrs` by Scille — [repo](https://github.com/Scille/winfsp_wrs)
- Real Rust filesystem on Windows: `ext4-win-driver` (Rust + WinFsp). Raw `\\.\PhysicalDriveN` access, GPT parsing, sector-aligned reads, automatic Windows service that detects disks, Explorer drive letters, read-write mounts. Its auto-mount is **read-only by default**. A reusable `winfsp-fs-skeleton` crate holds the service, disk watcher, raw I/O and installer parts — [repo](https://github.com/antimatter-studios/ext4-win-driver). GPLv3, registered on SourceForge 9 November 2026 — [mirror](https://sourceforge.net/projects/ext4-windows-driver.mirror/)
- Its README does not describe journaling or crash consistency — [repo](https://github.com/antimatter-studios/ext4-win-driver)
- `apfs` crate 0.2.4 is a read-only APFS parser in pure Rust; compressed extents unsupported — [docs.rs](https://docs.rs/crate/apfs/0.2.4/source/README.md)
- [MS] windows-drivers-rs: "still in early stages of development and is not yet recommended for production use". crates.io packages support only KMDF 1.33; other configurations need a clone and edits — [repo](https://github.com/microsoft/windows-drivers-rs)
- `wdk-sys` 0.5.2 features: gpio, hid, parallel-ports, spb, storage, usb. No filesystem or ifs feature — [Cargo.toml](https://raw.githubusercontent.com/microsoft/windows-drivers-rs/main/crates/wdk-sys/Cargo.toml)
- Its base headers do include `ntifs.h` for WDM/KMDF, but `fltKernel.h` is absent — [wdk-build source](https://raw.githubusercontent.com/microsoft/windows-drivers-rs/main/crates/wdk-build/src/lib.rs)

### Inferences
- Raw IFS declarations may therefore be reachable from Rust, but there are no safe abstractions for the Cache Manager, Memory Manager or oplocks. The author would be writing mostly `unsafe` kernel code, giving up much of Rust's benefit.
- Best structure: a platform-independent `apfs-core` crate (no Windows code, testable and fuzzable against disk images), a small block-device crate, and a thin WinFsp adapter. The core can be reused if a kernel driver is ever justified.

### Gaps
- No production Rust kernel file system driver for Windows was found; that is absence in a limited search, not proof.
- Compatibility of the crate's 2.1 API level with the WinFsp 2.2 runtime was not verified.

## 3. Kernel driver signing on Windows 11

### Takeaway
A private kernel driver is legally and operationally expensive for one person: Microsoft's portal with an EV certificate, or test mode with Secure Boot off, or custom Secure Boot keys plus a Windows reset. WinFsp avoids all of this for the user's own code.

### Cited Findings
- **2026 change:** from the April 2026 update, Windows 11 24H2, 25H2, 26H1 and Server 2025 stop trusting the old cross-signed programme by default; an allow list covers reputable existing drivers. Future versions will enforce [MS] — [Windows IT Pro blog](https://techcommunity.microsoft.com/blog/windows-itpro-blog/advancing-windows-driver-security-removing-trust-for-the-cross-signed-driver-pro/4504818)
- It starts in evaluation mode. Enforcement follows at least 30 days, 250 hours of uptime and 3 boots on client with no violations. There is no per-driver exemption [MS] — [Windows Driver Policy](https://support.microsoft.com/en-US/Windows/Hardware/Drivers/the-windows-driver-policy)
- **Attestation:** needs Hardware Developer Program registration and an EV certificate; no HLK tests. Microsoft now describes it as "for testing purposes only". Table shows it loads on Windows 10; "An attestation signature from Microsoft indicates that Windows trusts the driver" [MS, April 2026] — [signing options](https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/driver-signing-offerings), [attestation](https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/code-signing-attestation)
- **Test signing:** needs administrator rights and a reboot; if Secure Boot protects the value, it must be disabled. Shows a "Test Mode" watermark, and then "any certificate can sign drivers that the operating system and kernel load". With HVCI on, the binary must still be test-signed [MS] — [TESTSIGNING](https://learn.microsoft.com/en-us/windows-hardware/drivers/install/the-testsigning-boot-configuration-option)
- **Preproduction signing** keeps Secure Boot and HVCI working on specially provisioned test devices, through Partner Center [MS] — [signing options](https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/driver-signing-offerings)
- **Custom kernel signers:** official route for private drivers without WHCP. Requires control of the UEFI PK/KEK, a non-Home edition, 24H2+ with the April 2026 update, and a clean install or reset of Windows. Removing the policy without a valid replacement causes a boot failure; wrong Secure Boot variables can make the PC unbootable [MS, November 2026] — [custom kernel signers](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/app-control-for-business/design/custom-kernel-signers)
- The driver policy applies only to kernel drivers; user-mode applications are unaffected [MS] — [Windows Driver Policy](https://support.microsoft.com/en-US/Windows/Hardware/Drivers/the-windows-driver-policy)

### Inferences
- **What test mode exposes:** any self-signed kernel driver, including malware run with administrator rights, could load with full control of the machine, and boot-chain protection is lost while Secure Boot is off. BitLocker may also ask for its recovery key. Not acceptable on a daily work PC; use only in a disposable VM without the real disks.
- Do not disable Secure Boot, memory integrity or the driver policy for this project. The recommended architecture needs none of it.

### Gaps
- Microsoft's policy pages do not explicitly say how attestation-signed drivers fare under the 2026 policy; the signing page implies they are trusted. Treat as unresolved.
- Current EV certificate prices and individual (non-company) eligibility were not researched.
- The WinFsp driver's exact signature type (WHCP or attestation) was not verified; check it on the installed `.sys`.

## 4. Raw disk access from user mode

### Takeaway
It is supported, needs administrator rights, and Windows permits writes when no file system is mounted on the partition. Safety depends on strict flush ordering and exclusive access. The "format the disk" prompt is the largest everyday human risk.

### Cited Findings
- Opening a physical disk or volume requires administrative privileges and OPEN_EXISTING; volumes also need FILE_SHARE_WRITE. Microsoft warns that an incorrect write can make contents inaccessible [MS] — [CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew)
- Direct access is allowed if the volume is not mounted or has no file system. Disk-handle writes succeed for sectors outside volumes, in an explicitly locked volume, or in an unmounted/no-file-system volume [MS, archived 2021] — [Restricted direct access](https://learn.microsoft.com/en-us/previous-versions/windows/hardware/design/dn653576(v=vs.85))
- FSCTL_LOCK_VOLUME fails if files are open, flushes cached data first, and ends when the handle closes or the process dies. FSCTL_DISMOUNT_VOLUME does not check open files, and without a lock any process may remount the volume [MS] — [FSCTL_LOCK_VOLUME](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_lock_volume)
- NO_BUFFERING bypasses the system cache but does not affect the disk's own cache and has strict alignment rules. With WRITE_THROUGH too, Windows also requests write-through of the hardware cache, but "Not all hard disk hardware supports this". With OVERLAPPED it gives maximum asynchronous performance [MS] — [CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew)
- FlushFileBuffers after every write is inefficient; flushing a volume needs administrator rights [MS] — [FlushFileBuffers](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-flushfilebuffers)
- Format prompt: Windows 10 shows "You need to format the disk in drive [letter] before you can use it" for APFS/HFS+ drives; accepting erases the data, so click Cancel [INDEP, June 2021] — [How-To Geek](https://www.howtogeek.com/731406/why-does-windows-want-to-format-my-mac-drives/)
- **Conflict:** Microsoft says only basic-data GPT partitions can be assigned drive letters, which would exclude an Apple-typed partition [MS] — [PARTITION_INFORMATION_GPT](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-partition_information_gpt); contradicted in practice by the prompt reported by [How-To Geek](https://www.howtogeek.com/731406/why-does-windows-want-to-format-my-mac-drives/)
- GPT attributes exist for no-drive-letter, hidden from Mount Manager, and read-only [MS] — [PARTITION_INFORMATION_GPT](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-partition_information_gpt)

### Inferences
- Design: a small elevated service owns the disk handle; the tray/UI runs unprivileged. Identify the disk by APFS container UUID, serial and size, never by `PhysicalDriveN`, because numbers change. This matters with two similar drives.
- Restrict writes to the APFS partition's byte range inside the block layer, so a bug cannot reach the partition table.
- Use overlapped, aligned NO_BUFFERING I/O and issue FlushFileBuffers as barriers: once before and once after writing the new checkpoint superblock, not after each write.
- Avoiding the prompt: if Windows assigns a letter to the raw partition, remove only that letter (Disk Management or `mountvol X: /D`), which does not alter data. Do **not** change GPT type or attributes on the user's disk: it writes to the partition table for little gain. Never accept Format or Initialize.
- Safe removal must flush, write a checkpoint, unmount and then eject. With "Better performance" enabled, unplugging without ejecting raises the risk of loss.

### Gaps
- Whether Windows 11 build 26300 assigns a letter to an Apple-typed partition was not confirmed. A read-only look in Disk Management would settle it.
- Whether the user's enclosure honours flush/write-through is unknown; needs power-cut tests on a spare drive.
- The effect of the "quick removal" policy on raw handles is documented here only by the anecdote in section 1.

## 5. Semantics gaps between APFS and Windows

### Takeaway
WinFsp covers what design apps chiefly need: memory mapping, locks, oplocks, change notifications, extended attributes. It lacks hard links and built-in sparse-file controls. Even a commercial APFS driver has had an unresolved Premiere save problem, so app-level testing is mandatory.

### Cited Findings
- WinFsp supports memory-mapped I/O, oplocks, file locking, reparse points, extended attributes, change notifications and most stream operations. Not supported: hard links, open by file ID, quotas, stream rename, and sparse/compression/encryption FSCTLs (a file system may implement its own). Block cloning is not mentioned [PROJECT] — [NTFS compatibility](https://winfsp.dev/doc/NTFS-Compatibility/)
- Case: both case-sensitive and case-insensitive file systems are supported by WinFsp — [NTFS compatibility](https://winfsp.dev/doc/NTFS-Compatibility/). macOS APFS is case-insensitive by default, with a case-sensitive variant [Apple, DATED 2018] — [APFS FAQ](https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/APFS_Guide/FAQ/FAQ.html)
- Unicode: APFS accepts only valid UTF-8, preserves the case and normalisation written, and uses hashes of the normalised name for insensitive lookup (Unicode 9.0 rules) [Apple, DATED 2018] — [APFS FAQ](https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/APFS_Guide/FAQ/FAQ.html)
- Crash protection: APFS uses copy-on-write rather than in-place changes; metadata carries Fletcher checksums [Apple, DATED 2018] — [APFS FAQ](https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/APFS_Guide/FAQ/FAQ.html)
- Windows forbids `< > : " / \ | ? *`, characters 1–31, device names such as CON and NUL, and names ending in a space or period; default path limit is 260 characters unless long paths are enabled [MS] — [Naming files](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file)
- [ANECDOTE, 2023, repeated 2025] Premiere Pro on Windows with **Paragon's APFS driver** could create projects but not save over existing ones ("Save As" was the workaround); After Effects saved normally. No Adobe answer — [Adobe Community](https://community.adobe.com/questions-729/premiere-pro-windows-and-apfs-1409788)
- [ANECDOTE] Files on a WinFsp-type rclone mount run as SYSTEM could not be modified by a normal user — [rclone forum](https://forum.rclone.org/t/rclone-mount-running-as-windows-system-user-cannot-modify-overwrite-existing-file-from-local-command-line-or-remote-client-even-though-creating-a-new-file-works/34710)
- The Rust ext4 precedent maps only owner/group/other bits and does not support changing Windows security descriptors — [ext4-win-driver](https://github.com/antimatter-studios/ext4-win-driver)

### Inferences (proposed handling)
| Topic | Proposal |
|---|---|
| Case | Read the volume flag and match it. On case-sensitive volumes warn about names differing only in case |
| Unicode | Reproduce Apple's name hash exactly; a wrong hash makes files invisible on macOS. Write names as received |
| Invalid names | Reversible mapping to private-use characters on display; never rename on disk |
| Permissions | Present the Windows user as owner; keep uid/gid/mode/ACL untouched; apply sensible defaults to new files |
| Extended attributes | Preserve always; expose optionally as streams. Do not drop resource forks or Finder tags on "safe save" |
| Clones and snapshots | Shared extents must never be freed or overwritten. Refuse writes until reference counting is proven |
| Sparse | Read holes as zeros, preserve them; WinFsp needs own FSCTL handling to report them |
| Hard links | Follow existing ones; do not create from Windows |
| Unknown features | Mount read-only if any unsupported feature flag, encryption state or dirty structure is found |

- Many editors save by writing a temporary file, then replacing the original. Replace-rename, delete-on-close, share modes and flush must match NTFS. This is a plausible but unproven explanation of the Premiere case.
- Put Adobe scratch disks and media cache on the internal NTFS drive: faster and it lowers write exposure on the APFS disk.

### Gaps
- No Adobe statement found on support for WinFsp volumes or required file system features. No direct evidence that Photoshop or Premiere needs memory-mapped writes there.
- Current Apple documentation was not reviewed here (the source used is retired); on-disk details belong to the APFS-format research.

## 6. Language fit: Rust, Bun, Blood

### Takeaway
Rust, clearly. Bun can at most serve a settings UI; Blood is not suitable for software that writes to the only copy of someone's files.

### Cited Findings
- Rust: maintained WinFsp binding and a working ext4 precedent (section 2) — [winfsp crate](https://docs.rs/crate/winfsp/latest), [ext4-win-driver](https://github.com/antimatter-studios/ext4-win-driver)
- Bun's `bun:ffi` is "experimental, with known bugs and limitations. Do not rely on it in production." Thread-safe callbacks are experimental and native code cannot use their return value — [Bun FFI docs](https://bun.com/docs/runtime/ffi)
- Blood: "early pre-alpha and will change a lot, with no backward compatibility before 1.0"; ownership checker has known gaps; Windows 10/11 x86-64 experimental; MIT licence — [v0.0.25 README](https://raw.githubusercontent.com/anomalyco/blood/v0.0.25/README.md)
- The Windows build first appeared in v0.0.22, according to release-tracker results dated around 24 December 2026 — [v0.0.22](https://newreleases.io/project/github/anomalyco/blood/release/v0.0.22)
- [PROJECT] Blood advertises borrow checking without lifetime annotations, typed effects, built-in model checking and property testing, and publishes its own favourable benchmarks — [blood-lang.org](https://blood-lang.org/)

### Inferences
- A file system answers kernel requests through callbacks that must return a status, from several threads. Bun's documented callback limits conflict directly with that. Garbage-collection pauses add latency.
- Blood's model checking is attractive for crash-consistency work, but a compiler with a known-incomplete ownership checker and days-old Windows builds adds a data-loss source nobody can audit. Its benchmarks (regex, JSON) say nothing about disk I/O. Rust gets similar assurance from property testing, fuzzing and crash simulation.

### Gaps
- Blood's C FFI and any WinFsp binding: not documented in the pages read. No independent reliability evidence found.

## 7. Recommended architecture and safety gates (synthesis)

### Takeaway
Rust `apfs-core` + elevated Rust service + WinFsp 2.2 or later. Ship read-only first; enable writing only after image-based proof. "No risk" cannot be promised; a verified backup is the only real protection.

### Cited Findings
- Support for each element is in sections 1–6. The closest precedent mounts read-only by default when auto-mounting — [ext4-win-driver](https://github.com/antimatter-studios/ext4-win-driver)

### Inferences
| Option | Speed | Explorer | System-crash exposure | Signing burden | Verdict |
|---|---|---|---|---|---|
| Rust + WinFsp 2.2 | Good sequential, slower opens | Drive letter | Low: only WinFsp's driver in kernel | None for own code | **Recommended** |
| Rust + Dokany | Less evidence | Drive letter | Low, similar | None | Fallback, permissive licensing |
| ProjFS / Cloud Files | Copies locally | Folder on NTFS | Low | None | Wrong model |
| Own kernel driver | Highest potential | Native | High | Heavy | Not justified |

Phases:
1. Read-only core, tested on disk images made on macOS; compare hashes of every file with macOS.
2. Read-only mount of the real disk through a handle opened **without** write access, so writing is impossible at OS level.
3. Writes only to image files: fuzzing, simulated power loss at every write boundary, then macOS `fsck_apfs` after each run.
4. Writes to a spare physical drive, including cable pulls and Adobe save tests.
5. Writes to a working drive only with a verified backup, starting with a new dedicated volume or folder.

- Licensing: a personal, undistributed build raises little practical concern under GPL/LGPL; closed distribution would need WinFsp's commercial licence. Not legal advice.

### Gaps
- Effort was not estimated from any source; no evidence was found for how long a safe APFS writer takes.
