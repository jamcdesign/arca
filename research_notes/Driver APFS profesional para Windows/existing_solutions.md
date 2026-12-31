# Existing ways to read and write an APFS external SSD from Windows 11 (state: 30 Dec 2026)

Evidence labels: **[V]** vendor or project's own claim; **[I]** independent or third-party evidence; **[A]** anecdotal user report; **[S]** seen only in a search-result extract, page not opened. Pages were read through a summarising fetch tool, so check quotations before publishing them verbatim. Nothing was installed or tested.

## 1. Commercial products (Paragon, MacDrive, others)

### Takeaway
MacDrive 12 (OWC, launched 2026) has the broadest documented write support: encrypted volumes, snapshots, active 2026 changelog. Paragon is cheaper but its own page documents read-only behaviour for volumes with snapshots and for cloned files, and names only macOS 12. No independent benchmark or long-term integrity test was found for either.

### Cited Findings

| | MacDrive 12 | Paragon APFS for Windows |
|---|---|---|
| Latest version found | 12.1.1.0, 28 Jul 2026 ([changelog](https://software.owc.com/support/macdrive/downloads/)) | 4.0.10 per a third-party catalogue ([source](https://addremoveprograms.com/application/apfs-for-windows-by-paragon-software/)); vendor page shows no number |
| Windows 11 x64 | Yes [V] ([OWC](https://www.owc.com/solutions/macdrive)) | Yes [V] ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |
| Windows ARM64 | No ([changelog](https://software.owc.com/support/macdrive/downloads/)) | Separate ARM64 installer ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |
| Write | Full read/write [V] ([OWC](https://www.owc.com/solutions/macdrive)) | Read/write, with exceptions below [V] ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |
| Encrypted APFS | Read/write with password [V] ([OWC](https://www.owc.com/solutions/macdrive)) | "Detects" FileVault volumes; T2 volumes unsupported ([Paragon](https://www.paragon-software.com/home/apfs-windows/)). Extract of older notes: read-only with credentials [S] ([SourceForge](https://sourceforge.net/app/apfs-for-windows-by-paragon-software/)) |
| Volume with snapshots | "Full access" to Time Machine snapshots [V] ([OWC](https://www.owc.com/solutions/macdrive)) | Whole volume mounted **read-only** ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |
| Cloned files | v11 marketed as writing to volumes with duplicated files [V][S] ([OWC](https://www.owc.com/news/other-world-computing-releases-macdrive-11-with-full-apfs-support-unleashes-most-complete-tool-for-access-of-mac-disks-on-windows-pcs)) | Limited, read-only ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |
| Compression | Not stated | All methods but one used for system files [V] ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |
| Fusion / multi-disk | Fusion not stated; SoftRAID and Apple RAID supported [V] ([OWC](https://www.owc.com/solutions/macdrive)) | Single physical store only ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |
| macOS versions named | None | macOS 12 Monterey ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |
| Repair of APFS | No; repair is HFS+ only ([OWC](https://www.owc.com/solutions/macdrive)) | No format or verify ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |
| Price | $59.99; $29.99 upgrade or switch from Paragon; 5-day trial, 30-day money-back ([OWC](https://www.owc.com/solutions/macdrive)) | $24.95 home, per a competitor's check on 30 Oct 2026 ([Diskferry](https://diskferry.com/compare)); 10-day trial ([Paragon](https://www.paragon-software.com/home/apfs-windows/)) |

**MacDrive: maturity and defects**
- OWC calls it "a true, native APFS file system driver" and claims NTFS-native speed, without figures [V] — [OWC](https://www.owc.com/solutions/macdrive)
- OWC claims "complete APFS crash protection": completed writes kept, interrupted writes dropped. No independent test found [V] — [OWC blog](https://www.owc.com/blog/introducing-owc-macdrive-12-full-native-support-for-mac-drives-on-windows)
- Defects the vendor says it fixed: corruption on APFS volumes over 12 TB (11.0.9.0, Oct 2023); data errors or crashes when modifying a file in a snapshot (11.1.1.9, Jun 2024); slow or freezing Windows when copying/deleting many files (11.1.3.14; page garbles the date, Oct 2024 or Sep 2025); possible crash on Boot Camp systems (12.0.1.23, Jun 2026) — [changelog](https://software.owc.com/support/macdrive/downloads/)
- Launch date conflict: blog says 28 Apr 2026, changelog says 12.0.0.82 on 27 May 2026 — [blog](https://www.owc.com/blog/introducing-owc-macdrive-12-full-native-support-for-mac-drives-on-windows); [changelog](https://software.owc.com/support/macdrive/downloads/)

**Paragon: user reports (all dated, anecdotal)**
- Jan 2023: one professional says it "corrupted multiple drives" and moved to MacDrive; another saw drives not mount; two or more report trouble-free use, one of them on Windows 11 Pro [A] — [LiftGammaGain](https://www.liftgammagain.com/forum/index.php?threads/apfs-on-win-11.17648/)
- MacRumors users report blue screens, damaged GPT tables and repeated failed attempts to move 2 TB; posters noted Paragon then labelled write as experimental [A][S; page returned 403] — [MacRumors](https://forums.macrumors.com/threads/anybody-tried-apfs-for-windows-by-paragon.2390677/)
- The catalogue lists a ParagonAPFSMounter service, from analysis of old build 2.1.110 [I] — [AddRemovePrograms](https://addremoveprograms.com/application/apfs-for-windows-by-paragon-software/)

**Other**
- Diskferry: copy-out app, $14.99, no driver, no drive letter, never writes to the disk. Useful only for rescue or import [V] — [Diskferry](https://diskferry.com/compare)

### Inferences
- For daily read/write, MacDrive 12 fits better than Paragon: snapshots or Finder duplicates (clones) on the user's disk would trigger Paragon's read-only behaviour.
- MacDrive's fix history shows that even a commercial driver has had data-damaging bugs; a backup is still required.
- Neither product checks or repairs APFS on Windows, so access to a Mac (Disk Utility / fsck_apfs) remains valuable.

### Gaps
- No independent speed measurements for MacDrive 12 or Paragon 4.
- No MacDrive 11/12 user corruption reports surfaced in one targeted search; that is weak evidence of absence.
- Explicit kernel-mode confirmation was not found for either (both are described only as "driver").
- Neither vendor page states support for macOS 26 or 27 volumes.
- Paragon's current encrypted-volume behaviour, official price and 4.x changelog were not confirmed.

## 2. Open source

### Takeaway
Several WinFsp-based read/write projects now exist, all self-described as experimental and all young. The Linux engine behind one of them had confirmed data-integrity bugs as recently as Oct–Nov 2026, one still open.

### Cited Findings

| Project | Write status | Encrypted | Activity / notes |
|---|---|---|---|
| [winapfs](https://github.com/christofilojohn/winapfs) (Linux driver in user mode over WinFsp, GPL-2.0) | Experimental, off by default; "a bug could corrupt a volume and lose data" | Read-only | [v0.8.0 beta, 29 Nov 2026](https://api.github.com/repos/christofilojohn/winapfs/releases); first public release 17 Nov 2026 |
| [apfs-explorer](https://github.com/enesilhaydin/apfs-explorer) (WinFsp, GPL-3.0) | Experimental; "do not use on important data" | Out of scope | [Issues active to 27 Dec 2026](https://api.github.com/repos/enesilhaydin/apfs-explorer/issues?state=all&per_page=30) |
| [APFS Access](https://github.com/wcwishson/APFS-Access-For-Windows) (Rust/CMake, WinFsp) | Read/write on "green" drives; back up first | Read-only | v2.0.0 referenced; its drive-management features not tried on USB SSDs |
| [apfs-windows](https://github.com/behruzusmonov94/apfs-windows) (Rust) | Writable mount experimental, not tried on real hardware [S] | Not checked | — |
| [apfs-win](https://github.com/StefanoMarchesi/apfs-win) (Rust, WinFsp) | Experimental, "with great care" [S] | Not checked | — |
| [Cross_Disk_RS](https://github.com/toanbbpro/Cross_Disk_RS) (Rust, WinFsp) | APFS read-only; experimental write behind a flag [S] | Not checked | — |
| [apfs-rs](https://github.com/edithatogo/apfs-rs) (Rust) | Read-only; WinFsp adapter unfinished [S] | Not checked | Early |
| [linux-apfs-rw](https://github.com/linux-apfs/linux-apfs-rw) (Linux kernel module) | Experimental; "real risk of data corruption", read-only by default | README: not implemented; [PR #142 open](https://api.github.com/repos/linux-apfs/linux-apfs-rw/issues?state=all&per_page=40&sort=updated) | PRs to 29 Dec 2026 |
| [apfs-fuse](https://github.com/sgan81/apfs-fuse) | Read-only | No T2 hardware encryption | Last dated changelog entry Jul 2020 |
| [libfsapfs](https://github.com/libyal/libfsapfs) | Read-only, "experimental" | No T2 | No snapshots or Fusion |

**winapfs detail [V]**
- Refuses to write to volumes not cleanly ejected, encrypted, sealed, Time Machine or Fusion. Physical disks need an extra opt-in, because writes to real disks have not been checked with Apple's tools — [README](https://github.com/christofilojohn/winapfs)
- Runs 160 tests, simulated power cuts, and Apple's `fsck_apfs` on 9 CI images (first passed 29 Nov 2026) — [README](https://github.com/christofilojohn/winapfs)

**apfs-explorer detail [V]**
- Only numeric speeds found anywhere. USB 3 stick, versus NTFS on the same stick: 1 GiB file 79 s vs 72 s; 256 MiB 18.3 s vs 15.8 s; 2,000 small files 4.8 s vs 31.2 s. Not SSD evidence — [README](https://github.com/enesilhaydin/apfs-explorer)
- USB-pull tests: last 0.2–0.6 s of writes lost, earlier files intact — [README](https://github.com/enesilhaydin/apfs-explorer)
- Open issues include Windows changes disappearing when a snapshot revert is pending (#24), wrong volume selected (#29, #31) and free-queue bugs (#26) — [issues](https://api.github.com/repos/enesilhaydin/apfs-explorer/issues?state=all&per_page=30)

**linux-apfs-rw integrity bugs (user reports in the tracker)**
- #130, **open**: 12 files had wrong contents after a long random write test, while `fsck_apfs` said the container was OK and no kernel error was logged. One of two rounds; repeat not confirmed — [#130](https://api.github.com/repos/linux-apfs/linux-apfs-rw/issues/130)
- #136, closed 8 Nov 2026: merely reading a macOS-extended file on a writable mount could make `fsck_apfs` report corruption — [#136](https://api.github.com/repos/linux-apfs/linux-apfs-rw/issues/136)
- #137, closed 12 Nov 2026: fsync and umount never flushed the disk write cache; fix commit not seen — [#137](https://api.github.com/repos/linux-apfs/linux-apfs-rw/issues/137)
- #133, closed 20 Nov 2026: a file copied on Linux changed when the original was edited on macOS — [issue list](https://api.github.com/repos/linux-apfs/linux-apfs-rw/issues?state=all&per_page=40&sort=updated)

### Inferences
- #130 matters most: a clean `fsck_apfs` proves structure, not file contents. Any custom driver needs content-hash verification against macOS.
- winapfs reuses the linux-apfs-rw code, so it may share its bugs; whether each fix was imported was not checked.
- Reading with these tools is a lower-risk use than writing. None is suitable as the sole daily writer for irreplaceable work.
- The WinFsp route already gives a drive letter in Explorer without writing a kernel driver, making it the realistic base for any custom build.

### Gaps
- No independent audit of any of these projects; "audit-verified" is apfs-explorer's own wording.
- No Dokan-based read/write APFS driver was found.
- Exact last-commit dates were not visible on the repository pages.

## 3. WSL2 with linux-apfs-rw

### Takeaway
Probably feasible for an external USB SSD, but it stacks an experimental writer on an awkward access path. Not suitable as the daily workflow.

### Cited Findings
- Microsoft (page updated 2 Jun 2026) says `wsl --mount` "does not currently support USB/flash drives/SD card readers" and points to usbipd — [Microsoft Learn](https://learn.microsoft.com/en-us/windows/wsl/wsl2-mount-disk)
- **Conflict:** in the linked issue, a user reports a USB SSD mounting successfully and quotes docs saying "USB disks are supported though"; the failures concern flash drives. Issue still open, last comment 3 Nov 2026 [A] — [WSL #6011](https://github.com/microsoft/WSL/issues/6011)
- `wsl --mount` needs administrator rights, takes the whole disk, and the disk must not be in use. Files then appear under `\\wsl$` rather than a normal drive — [Microsoft Learn](https://learn.microsoft.com/en-us/windows/wsl/wsl2-mount-disk)
- Only filesystems in the kernel can be mounted directly; others need a `--bare` attach — [Microsoft Learn](https://learn.microsoft.com/en-us/windows/wsl/wsl2-mount-disk)
- With usbipd, Windows cannot use the device while it is attached — [Microsoft Learn](https://learn.microsoft.com/en-us/windows/wsl/connect-usb). It detaches on unplug or WSL restart — [usbipd-win wiki](https://github.com/dorssel/usbipd-win/wiki/WSL-support)
- usbipd tunnels USB over TCP/IP on a virtual network [S] — [WOSHub](https://woshub.com/share-host-usb-devices-windows-wsl-hyper-v/)
- linux-apfs-rw warns of real corruption risk when writing — [README](https://github.com/linux-apfs/linux-apfs-rw)

### Inferences
- linux-apfs-rw is an out-of-tree module, so it must be built against the WSL kernel and may need rebuilding after kernel updates.
- Speed should fall below native because data crosses the VM and the `\\wsl$` share (plus TCP/IP with usbipd).
- winapfs offers the same engine without the VM, so WSL2 has little advantage left.

### Gaps
- No throughput figures for USB SSDs through either path.
- No documented end-to-end run of linux-apfs-rw writing to a USB SSD under WSL2.
- Whether the stock WSL kernel has USB mass storage enabled for usbipd is unresolved; older guides say a custom kernel is needed.

## 4. Alternatives to APFS on Windows

### Takeaway
If the disks are used mainly on Windows, NTFS is the most robust native choice. exFAT is the simplest for both systems but has no transactional protection. Keeping APFS and sharing it from a Mac over SMB leaves all APFS writes to Apple's own driver.

### Cited Findings
- **exFAT:** Microsoft's specification puts transaction-safe operation in a separate extension, TexFAT, used by Windows CE; the second FAT and bitmap are valid only on TexFAT volumes. Base exFAT has a VolumeDirty flag that signals probable inconsistency — [Microsoft exFAT specification](https://learn.microsoft.com/en-us/windows/win32/fileio/exfat-specification)
- Users report exFAT external disks becoming unreadable or failing to mount on macOS [A][S] — [Apple Community 1](https://discussions.apple.com/thread/255690930), [Apple Community 2](https://discussions-jp-prz.apple.com/en/thread/256218334)
- OWC argues exFAT is not a professional format; OWC sells MacDrive, so it has an interest [V][S] — [OWC](https://www.owc.com/blog/exfat-is-not-a-professional-drive-format-heres-what-cross-platform-mac-to-pc-content-creators-should-use-instead)
- **NTFS + Mac driver:** Paragon NTFS for Mac is reported to work on macOS 26 with near-native speed [S; review site] — [DrBuho](https://www.drbuho.com/review/paragon-ntfs-for-mac-review). Tuxera is reported compatible with macOS 26 but slow writing, by a competitor [S] — [iBoysoft](https://iboysoft.com/ntfs-for-mac/tuxera-ntfs-for-mac.html)
- **SMB from a Mac:** one user measured about 460–470 MB/s over 10GbE between two Macs [A][S] — [MacRumors](https://forums.macrumors.com/threads/file-transfer-rates-between-mp7-1-and-mbp13-3-using-10g-and-thunderbolt-3-bridge.2223955)
- **Hardware caveat:** in 2023 SanDisk Extreme / Extreme Pro portable SSDs, mainly 2 TB and 4 TB, were reported to fail suddenly with data loss; WD promised firmware — [Tom's Hardware](https://www.tomshardware.com/news/sandisk-extreme-portable-ssd-suffer-sudden-failures-wd-responds) [S]. Firmware covered Extreme 4 TB, Extreme Pro 4 TB and Extreme Pro 2 TB [S; the search extract did not tie this list to one page] — [ProVideo Coalition](https://www.provideocoalition.com/sandisk-ssd-firmware-updates/amp/)

| Option | Robustness | Windows speed | Mac use | Main cost |
|---|---|---|---|---|
| NTFS | Strong on Windows (journaled) | Native | Read-only without a driver | Must reformat |
| exFAT | Weakest on interruption | Native | Native read/write | Must reformat; eject strictly |
| APFS + MacDrive 12 | Depends on vendor driver | Unmeasured | Native | $59.99 |
| APFS via Mac + SMB | Best for APFS integrity | Limited by network | Native | Needs a Mac switched on |
| Split partitions (APFS + NTFS/exFAT) | Each side as above | Native on Windows side | Partial | Data duplicated; repartitioning risk |

(Table ratings are inferences from the findings above and general filesystem knowledge, not measurements.)

### Inferences
- "Top speed, native, minimal risk" is met together only by NTFS on Windows; APFS on Windows always adds a third-party writer.
- Reformatting erases the disk: copy everything elsewhere and verify it first.
- No filesystem choice protects against SSD hardware failure. The model and firmware of both SanDisk drives should be checked, and a second copy kept.
- Split partitions share one physical device, so they are not a backup.

### Gaps
- No controlled exFAT vs NTFS vs APFS benchmark on a SanDisk Extreme.
- No Mac-to-Windows 11 SMB measurement with an external APFS SSD.
- No statement on macOS 27 support from NTFS-for-Mac vendors.
- The user's exact SanDisk model, firmware, and whether they still own a Mac are unknown; these decide between the options.
