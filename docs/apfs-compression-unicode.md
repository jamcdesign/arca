# APFS: transparent compression (decmpfs) and directory-name hashing — research notes

Companion to `apfs-read-spec.md` (§8.4, §10, §12). Web research only, done 2026-12-30. Nothing here was checked
against a real compressed file or a real non-ASCII directory record; what that leaves open is listed in §C.

## 0. Sources and tags

| Tag | Source |
|---|---|
| `[PDF p.N]` | Apple File System Reference, 2020-06-22, https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf (text extracted locally from the PDF; N = printed page) |
| `[XNU decmpfs.h]` | https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/decmpfs.h |
| `[XNU decmpfs.c]` | https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/decmpfs.c |
| `[XNU xattr.h]` | https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/xattr.h |
| `[XNU unicode.h]` | https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/unicode.h |
| `[XNU vfs_unicode.c]` | https://github.com/apple-oss-distributions/xnu/blob/main/bsd/vfs/vfs_unicode.c (also read at tags `xnu-8792.41.9`, `xnu-10002.1.13`, `xnu-11215.1.10`) |
| `[XNU vfs_unicode_data.h]` | https://github.com/apple-oss-distributions/xnu/blob/main/bsd/vfs/vfs_unicode_data.h |
| `[APFS-FAQ]` | Apple, APFS Guide FAQ (retired), https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/APFS_Guide/FAQ/FAQ.html |
| `[SYLVE]` | Joe T. Sylve, "APFS DECMPFS", 2026-06-08, updated 2026-12-22, https://jtsylve.blog/post/2026/06/08/APFS-DECMPFS |
| `[KER]` | Keramics format notes (successor of the libyal notes), https://keramics.github.io/decmpfs.html |
| `[YAL]` | libfsapfs notes, https://github.com/libyal/libfsapfs/blob/main/documentation/Apple%20File%20System%20(APFS).asciidoc |
| `[LRW file]` | linux-apfs-rw (GPL-2.0-only), https://github.com/linux-apfs/linux-apfs-rw — `compress.c`, `unicode.c`, commit log of `compress.c` |
| `[FUSE file]` | apfs-fuse (GPL-2.0-or-later), https://github.com/sgan81/apfs-fuse — `ApfsLib/Decmpfs.cpp`, `ApfsLib/Unicode.cpp` |
| `[TSK]` | The Sleuth Kit `tsk/fs/decmpfs.c` (4.12.1 copy), https://sources.debian.org/src/sleuthkit/4.12.1%2Bdfsg-3/tsk/fs/decmpfs.c |
| `[7Z]` | 7-Zip `HfsHandler.cpp` (LGPL), https://github.com/ip7z/7zip/blob/main/CPP/7zip/Archive/HfsHandler.cpp |
| `[AFSC]` | afsctool (GPL-3.0), https://github.com/RJVB/afsctool — `src/afsctool.c` |
| `[SAUCE]` | applesauce (GPL-3.0-or-later), https://github.com/Dr-Emann/applesauce — README and `crates/applesauce-core/src/decmpfs.rs` |
| `[FSCMP]` | Siguza, fscmp, https://github.com/Siguza/fscmp — README and `src/main.c` |
| `[CRUSH]` | ecc521, crush-lz / apfscompress, https://github.com/ecc521/crush-lz (`docs/lzbitmap-format.md`), https://github.com/ecc521/apfscompress |
| `[EL]` | H. Oakley, "Uncompressed compressed files", https://eclecticlight.co/2026/06/21/last-week-on-my-mac-uncompressed-compressed-files/ |
| `[DITTO]` | `ditto(1)` man page text, https://ss64.com/mac/ditto.html |
| `[CRATES name]` | crates.io API record of the named crate, https://crates.io/crates/NAME (read 2026-12-30) |
| `[computed]` | Calculated by me from the algorithm; not confirmed on a real volume |
| `[inferred]` | My conclusion; no source states it |
| `[memory]` | General knowledge, not re-verified in this pass |

GPL sources were read for facts only. No code or tables were copied.

---

## A. Transparent compression (decmpfs)

### A.1 What marks a file as compressed, and what size to report

| Item | Fact | Source |
|---|---|---|
| Flag | `bsd_flags & UF_COMPRESSED (0x20)`. The kernel treats the file as compressed only when the flag is set **and** a valid `com.apple.decmpfs` xattr can be fetched; a fetch error means "not compressed". | `[XNU decmpfs.c decmpfs_file_is_compressed]` `[SYLVE]` |
| Vnode type | Only regular files count as compressed. A directory counts only when the type is a dataless one. | `[XNU decmpfs.c]` |
| Xattr size | Valid range 16..=3802 bytes (`MAX_DECMPFS_XATTR_SIZE`); outside it the kernel returns `EINVAL`. | `[XNU decmpfs.c]` `[XNU decmpfs.h]` |
| Magic | u32 LE `0x636d7066`, on disk `66 70 6d 63` ("fpmc"). | `[XNU decmpfs.h]` `[SYLVE]` |
| Type range | Types `>= CMP_MAX (255)` are invalid unless they are the dataless types. | `[XNU decmpfs.c]` |
| Size field | u64 LE at offset 8. Regular file: logical size. Dataless directory: child count. Dataless package (`0x80000002`): low 40 bits size, next 24 bits root child count. | `[XNU decmpfs.h]` `[SYLVE]` |
| Inode copy of the size | `internal_flags & INODE_HAS_UNCOMPRESSED_SIZE (0x00040000)` means `j_inode_val_t.uncompressed_size` (the u64 after `pad1`) holds the size. Before macOS 10.15 / iOS 13.1 Apple ignored the flag and treated the field as padding. | `[PDF p.77, p.92]` |
| Xattr without the flag | Files can carry a `com.apple.decmpfs` xattr while **not** having `UF_COMPRESSED` and keeping a normal data fork: six such files were found on macOS 26, each with a 36-byte value starting `fpmc`. The kernel also hides the xattr on purgeable files that are not compressed. | `[EL]` `[SYLVE]` |

Rules for the reader `[inferred]`:

1. Decide by `UF_COMPRESSED` alone. A decmpfs xattr on a file without the flag is ignored and the data fork is read.
2. Logical size = `uncompressed_size` from the decmpfs header (this is what the kernel loads into its size cache
   `[XNU decmpfs.c]`). If `INODE_HAS_UNCOMPRESSED_SIZE` is set, the inode field should be equal; on mismatch prefer
   the header and log it.
3. Flag set but xattr missing, shorter than 16 bytes, longer than 3802 bytes or with a bad magic: macOS would show
   the (empty) data fork. Return an I/O error instead, as §10.1 of the spec already says.
4. Allocated size = length of the decmpfs xattr for inline types, or of the `com.apple.ResourceFork` stream for
   fork types `[SYLVE]`.

macOS hides `com.apple.decmpfs` and the resource fork of a compressed file from `listxattr`/`getxattr` unless the
caller passes `XATTR_SHOWCOMPRESSION` (0x0020) `[XNU xattr.h]` `[XNU decmpfs.c decmpfs_hides_xattr]`. A raw reader
sees both; hide them from the Windows side too.

### A.2 Type table

Codecs are not in xnu: xnu holds only the framework and `CMP_Type1`; the others are registered by separate kexts
(`com.apple.AppleFSCompression.Type%u`) `[XNU decmpfs.c]` `[XNU decmpfs.h]`. Everything about types ≥ 3 therefore
comes from third parties.

| Type | Apple name `[KER]` `[FSCMP]` | Codec | Data location | Since |
|---|---|---|---|---|
| 1 | `CMP_Type1` | none; `uncompressed_size + 16 == xattr size` | xattr after header, no marker byte | `[XNU decmpfs.c]` |
| 3 | `kAFSCTypeZLibChunk` | zlib | xattr | 10.6 `[KER]` |
| 4 | `kAFSCTypeZLib` | zlib | resource fork, container (a) | 10.6 |
| 5 | — | no data on disk; supplied by `revisiond` `[SYLVE]`; "sparse / dedup in generation store", 12 unknown bytes after the header `[KER]` | — | — |
| 7 | `kAFSCTypeLZVNChunk` | LZVN | xattr | 10.9 `[SYLVE]` / 10.10 `[KER]` `[7Z]` |
| 8 | `kAFSCTypeLZVN` | LZVN | resource fork, container (b) | same |
| 9 | `kAFSCTypeRawChunk` | none | xattr, after a `0xCC` byte | 10.11 `[KER]` |
| 10 | `kAFSCTypeRaw` | none | resource fork, container (b) — see A.4 | same |
| 11 | `kAFSCTypeLZFSEChunk` | LZFSE | xattr | 10.11 `[SYLVE]` `[KER]` |
| 12 | `kAFSCTypeLZFSE` | LZFSE | resource fork, container (b) | same |
| 13 | `kAFSCTypeLZBitmapChunk` | LZBITMAP | xattr | macOS 11 `[SYLVE]` / 12 `[CRUSH]` / 13 `[KER]` — sources disagree |
| 14 | `kAFSCTypeLZBitmap` | LZBITMAP | resource fork, container (b) | same |
| 15 | — | LZ4 | xattr | "supported by macOS 27.2, not by 15.7" `[SYLVE]`; "requires macOS 27.0" `[CRUSH]` |
| 16 | — | LZ4 | resource fork, container (b) | same |
| 0x80000001 | `DATALESS_CMPFS_TYPE` | dataless file or directory | — | `[XNU decmpfs.h]` |
| 0x80000002 | `DATALESS_PKG_CMPFS_TYPE` | dataless package | — | `[XNU decmpfs.h]` |

Types 15/16 are new relative to the spec and reach the target (macOS 27). Only `[SYLVE]` and `[CRUSH]` mention
them, and neither gives the stream format inside a chunk.

Inline (odd) types hold one single chunk `[SYLVE]`. Writers choose inline when the compressed data plus the
16-byte header fits in 3802 bytes and there is at most one 64 KiB block `[AFSC]` `[SAUCE]`; `[LRW compress.c]`
rejects an inline file larger than one block, with a comment that this is a guess. Whether Apple's own writer can
produce an inline file larger than 64 KiB is not stated anywhere. `[inferred]` Decode the whole payload to
`uncompressed_size` and do not reject on size alone.

### A.3 Per-chunk rules

Chunk = 65536 uncompressed bytes, last one shorter; `num_chunks = ceil(size / 65536)`; a stored chunk is the
marker byte plus the raw bytes, so at most 65537 bytes `[SYLVE]` `[TSK]` `[7Z]` `[FUSE]`.

| Codec | First byte `c[0]` | Action | Sources and disagreements |
|---|---|---|---|
| zlib 3/4 | low nibble `0xF` (writers emit `0xFF`) | stored: `c[1..]` | Nibble test: `[TSK]` (its comment: a zlib stream cannot start with low nibble F), `[7Z]`, `[LRW]`, `[FUSE]` for type 4. `[FUSE]` type 3 and `[SYLVE]` `[KER]` say exactly `0xFF`. `[AFSC]` writes `0xFF`. |
| | anything else | RFC 1950 zlib stream | `[LRW]` and `[FUSE]` require `0x78`; `[TSK]` and `[7Z]` accept any header. Use the nibble test, then let the zlib decoder validate the header. |
| LZVN 7/8 | `0x06` | stored: `c[1..]` | Unanimous: `[TSK]` `[7Z]` `[LRW]` `[FUSE]` `[SYLVE]` `[KER]`. 0x06 is the LZVN end-of-stream opcode `[KER]`. |
| | else | raw LZVN opcode stream (no `bvxn` wrapper) | `[LRW]` `[TSK]` |
| raw 9/10 | `0xCC` | stored: `c[1..]` | `[SYLVE]` ("always begin with the marker"), `[KER]`, `[7Z]`, `[FUSE]` (asserts it for type 9). `[LRW]` and `[FUSE]` type 10 skip the byte unchecked. Other first bytes: "macOS has been observed returning no data" `[KER]`. |
| LZFSE 11/12 | `0x62` ('b') | LZFSE stream | `[LRW]` |
| | `0xFF` | stored: `c[1..]` | `[SYLVE]` `[KER]`; `[LRW]` treats every non-`0x62` byte as stored and says 0xFF was seen in one fscmp-made file. `[FUSE]` has no stored case (a TODO asks whether one exists). |
| LZBITMAP 13/14 | `0x5A` ('Z', magic `ZBM\x09`) | LZBITMAP stream, marker included | `[LRW]` `[CRUSH]` |
| | `0xFF` | stored: `c[1..]` | `[SYLVE]` `[FUSE]`; `[LRW]` tests the low nibble. |
| LZ4 15/16 | `0xFF` | stored: `c[1..]` | `[SYLVE]` only |
| | else | LZ4, framing unknown | not documented anywhere I found |

Always require the decoded length to equal the expected chunk length.

The LZFSE decoder must handle every block type, not only `bvx2`: a sample type-12 payload written for an afsctool
bug report consists of a `bvxn` (LZVN) block ended by `bvx$`
(https://gist.github.com/Dr-Emann/3d0f272d08c68a889fa368597a10cea7).

### A.4 Resource-fork containers — both spec conflicts resolved

**(a) zlib, type 4 only.** Classic resource-fork wrapper.

```text
0x000  u32 BE data_offset   = 0x100
0x004  u32 BE map_offset    = fork_size - 50
0x008  u32 BE data_length   = map_offset - data_offset
0x00C  u32 BE map_length    = 50
0x010  zero padding up to 0x100
0x100  u32 BE data_size2    = data_length - 4
0x104  u32 LE num_chunks
0x108  num_chunks x { u32 LE offset, u32 LE length }
       chunk k = fork[ data_offset + 4 + offset_k .. + length_k )
       first offset = 4 + 8*num_chunks; chunks are contiguous; end of last = data_size2
map_offset: 50-byte resource map, big-endian, constant:
       24 zero bytes, 00 1C 00 32, 00 00, "cmpf", 00 00 00 0A, 00 01 FF FF 00 00 00 00, 00 00 00 00
```

Sources: header fields and all consistency checks `[7Z]`; offset base `[TSK]` (`dataOffset + 4`), `[LRW]`,
`[FUSE]`, `[7Z]`, `[SYLVE]` ("relative to 0x104"), `[SAUCE]` (table start constant 0x104); trailer bytes `[SAUCE]`
and `[7Z]`.

**Spec conflict 12 is settled: the base is `data_offset + 4`.** Six independent implementations agree. `[YAL]`'s
"start of the ZLIB data + 20" stands alone; its successor `[KER]` now words it as relative to the start of the
descriptor block, which is the same `+4` position.

**(b) Offset table — types 8, 10, 12, 14, 16.** No header, no chunk count, no resource map.

```text
0x000  u32 LE offs[num_chunks + 1]      offs[0] = 4*(num_chunks+1); offs[num_chunks] = fork size
       chunk k = fork[ offs[k] .. offs[k+1] )
```

Sources: `[SYLVE]`, `[7Z]` (checks `offs[0] == table size`, strictly increasing, last == fork size), `[TSK]`
(derives the count from `offs[0]/4 - 1`), `[LRW]`, `[FUSE]`, `[KER]`.

**Spec conflict 13 (type 10) is settled on paper: container (b) with a `0xCC` marker per chunk.**

| Says (b) | Says (a) |
|---|---|
| `[SYLVE]` (lists 10 explicitly with 8/12/14/16), `[KER]`, `[YAL]`, `[FUSE]` (comment "Assuming…") | `[LRW compress.c]` only |

The `[LRW]` commit that added "plain" support (11b3392aab, 2023-01-18) says the code was copied from a colleague's
internal tool and cites no test file. `[7Z]` does not extract type 10 at all. None of the (b) sources states that it
examined a real type-10 file either, so keep the run-time sniff from §10.5(c) of the spec as a guard and get a real
sample with `fscmp c -R` (A.6).

### A.5 Decoders

| Codec | Crate | Licence | Pure Rust | Latest release | Notes |
|---|---|---|---|---|---|
| zlib | `miniz_oxide` 0.9.1 | MIT OR Zlib OR Apache-2.0 | yes | 2026-03-13 | `[CRATES miniz_oxide]` |
| zlib | `flate2` 1.2.0 | MIT OR Apache-2.0 | yes with its default `miniz_oxide` backend | 2026-12-27 | `[CRATES flate2]`; streaming wrappers |
| LZFSE | `lzfse_rust` 0.2.1 | MIT OR Apache-2.0 | yes ("A pure Rust LZFSE library") | 2026-04-14 (previous 2023-03-15) | `[CRATES lzfse_rust]`. Whether it exposes a decoder for *raw* LZVN streams was not checked. |
| LZFSE | `lzfse` 0.2.0 | MIT | **no** — bindings to Apple's C reference code | 2024-11-14 | `[CRATES lzfse]` |
| LZVN | `lzvn-core` 0.1.3 | Apache-2.0 | yes, `no_std`, no dependencies | 2026-08-26 | `[CRATES lzvn-core]`; describes itself as tolerant of real decmpfs blocks |
| LZVN | `lzvn` 0.1.1 | not checked | "clean-room" per description | 2026-03-27 | `[CRATES lzvn]` |
| LZVN + LZFSE | `ferrosys-lzfse` 0.10.3 | BSD-3-Clause | safe Rust, derived from Apple's reference decoder | 2026-12-29 | part of ferrosys, https://github.com/gregordinary/ferrosys |
| LZBITMAP | `lzbitmap` 0.1.0 | MPL-2.0 AND MIT | **not established**: it has a `cc` build dependency, which suggests C sources | 2026-11-11 (first release 2026-09-09) | `[CRATES lzbitmap]`; encoder + decoder; tested against Apple `libcompression` |

LZBITMAP: Apple publishes no specification `[CRUSH]`. Three public descriptions or decoders exist:

- `libzbitmap` by E. Fernández, shipped in linux-apfs-rw and apfsprogs (GPL there) `[LRW]`;
  https://sources.debian.org/src/linux-apfs-rw/0.3.18-2/libzbitmap.c
- `[CRUSH]` `docs/lzbitmap-format.md`, a prose format description (magic `ZBM` + `0x09`; chunks with 6-byte
  u24 `len`/`decmp_len` headers, at most 32768 decoded bytes each; a chunk with `len == decmp_len + 6` is stored; a
  mandatory end chunk with `len = 6`, `decmp_len = 0`), plus the `lzbitmap` crate.
- ferrosys says it reads LZBITMAP files (MIT OR Apache-2.0); I did not inspect its decoder.

A pure-Rust decoder can be written from the `[CRUSH]` prose description. For LZ4 types 15/16 I found no description
of the framing; return "unsupported compression" until a sample exists.

### A.6 Creating and verifying test files on macOS 27

**No primary source documents which type `ditto --hfsCompression` writes, or its thresholds.** The man page says
only that content "will be compressed if appropriate" when the destination supports compression, that
`--nohfsCompression` is the default, and that existing compression is preserved by default
(`--preserveHFSCompression`) `[DITTO]`. Treat ditto's output type as unknown and read it back (below). Expect no
compression when the destination volume lacks decmpfs support, and probably when nothing is saved `[inferred]`.

Tools that let you choose the type:

| Wanted | Command | Source |
|---|---|---|
| zlib 3/4 | `afsctool -c -T ZLIB -9 f` · `applesauce compress -c ZLIB f` · `fscmp c -Z f` | `[AFSC]` `[SAUCE]` `[FSCMP]` |
| LZVN 7/8 | `afsctool -c -T LZVN f` · `applesauce compress -c LZVN f` · `fscmp c -V f` | same |
| LZFSE 11/12 | `afsctool -c -T LZFSE f` · `applesauce compress f` (default) · `fscmp c -F f` (default) | same |
| raw 9/10 | `fscmp c -R f` (`kAFSCTypeRaw`) | `[FSCMP]` — the only tool found |
| LZBITMAP 13/14 | `fscmp c -B f` · `apfscompress compress --algo …` | `[FSCMP]` `[CRUSH]` |
| LZ4 15/16 | `apfscompress compress --algo …` (run `apfscompress algos` for names) | `[CRUSH]` |

- fscmp calls Apple's private AppleFSCompression.framework, so its output is written by Apple's code — the best
  ground truth for types 9/10 and 13/14. Its README calls it experimental `[FSCMP]`.
- afsctool, applesauce and apfscompress build the xattr and fork themselves, so their files show what those tools
  think the format is, not what Apple writes.
- Inline versus fork is decided by size: compressed data + 16 ≤ 3802 bytes → odd type, else even type `[AFSC]`.
  Per codec, make one ~2 KiB text file (inline) and one ≥ 1 MiB text file (fork).
- Stored chunks: prepend 64 KiB of random bytes to a large text file. afsctool writes the `0xFF` marker only for
  zlib and needs `-L` to allow a chunk that grows `[AFSC]`.

When tools refuse or skip:

| Tool | Does not compress when | Source |
|---|---|---|
| afsctool | not a regular file; already `UF_COMPRESSED`; already has a decmpfs xattr or resource fork (silent skip); empty; over `-m` size; volume not HFS+/APFS or lacks `VOL_CAP_FMT_DECMPFS_COMPRESSION`; result not smaller or below `-s` savings; LZVN with a too-small last chunk | `[AFSC]` |
| applesauce | result would be larger | `[SAUCE]` |
| apfscompress | smaller than the filesystem block size by default (`--min-file-size`); over 4 GiB; hard-linked, sparse, has a resource fork, setuid/setgid, open for writing, exact clones | `[CRUSH]` |

Verifying on the Mac:

| Check | Command | Caveat |
|---|---|---|
| Flag | `ls -lO f` shows `compressed`; `stat -f '%Xf' f` has bit `0x20` | `[memory]` for the exact output. Shows the flag only, not the type. |
| Type | `afsctool -v f` prints `Compression type: <name> in decmpfs xattr|resource fork (<n>)`; unknown values print `Unknown compression type: <n>` | `[AFSC]`; it names only 3/4/7/8/11/12 |
| Type | `fscmp i -t f` prints the numeric type; `applesauce info f`; `apfscompress info f` | `[FSCMP]` `[SAUCE]` `[CRUSH]` |
| Raw xattr | `xattr -l` and `ls -l@` do **not** show `com.apple.decmpfs` on a compressed file, because the kernel hides it without `XATTR_SHOWCOMPRESSION` | `[XNU xattr.h]` `[XNU decmpfs.c]`; that the stock `xattr` tool has no switch for it is `[memory]` |
| Raw xattr | call `getxattr(path, "com.apple.decmpfs", buf, 4096, 0, 0x20)` from a few lines of C or `python3` + `ctypes`; bytes 4..8 LE are the type. Same call with `"com.apple.ResourceFork"` returns the fork. | `[XNU xattr.h]`; snippet not tested |

The decisive test for this project is different: put the files in a disk image, read them with Arca, and compare
SHA-256 against the originals.

---

## B. Directory-name hashing and comparison

### B.1 What Apple applies

| Question | Answer | Source |
|---|---|---|
| Hash steps | UTF-8 name → NFD → UTF-32 → CRC-32C → complement → low 22 bits. | `[PDF p.79]` |
| Case folding in the hash | The PDF's steps do not mention it. The flag text says only that names are case-insensitive (`APFS_INCOMPAT_CASE_INSENSITIVE`) and that normalization insensitivity "is part of hashing filenames". | `[PDF p.69, p.79]` |
| Definition of the two forms | Case-sensitive: standard NFD. Case-insensitive: case-folded NFD, the "canonical caseless form", definition D145 of the Unicode Standard ch. 3 — i.e. `NFD(toCasefold(NFD(X)))` with **full** case folding. | `[XNU unicode.h]`, comment on `utf8_normalizeOptCaseFoldAndHash` |
| Kernel routine | `utf8_normalizeOptCaseFoldAndHash(str, len, case_sens, hash_func, ctx)` feeds the normalized text to a caller-supplied hash, one base character plus its combining marks at a time, as `int32_t` code points in host byte order (little-endian on every Mac). The terminating NUL is not hashed. | `[XNU vfs_unicode.c]` |
| Unicode version at launch | "APFS implements normalization and case insensitivity according to the Unicode 9.0 standard" (macOS 10.13 / iOS 11). | `[APFS-FAQ]` |
| Unicode version later | `utf8_normalizeOptCaseFoldGetUVersion` reports 14.0.0 in `xnu-8792.41.9` (macOS 13), 15.0.0 in `xnu-10002.1.13` (macOS 14), 15.1.0 in `xnu-11215.1.10` (macOS 15), 16.0.0 on `main` today. The function comments still say "Unicode 9.0". | `[XNU vfs_unicode.c]` at those tags |
| Apple's own warning | Callers using the interface for on-disk structures must know that it "will be periodically updated for the latest Unicode standard version". | `[XNU unicode.h]` |
| Unassigned code points | Rejected: the routine returns `EILSEQ` for non-characters and code points unassigned in its Unicode version; APFS does not allow such names to be created. | `[XNU unicode.h]` `[APFS-FAQ]` |
| Other rejections | Byte 0x00, `/`, malformed UTF-8, surrogates, and a run of combining marks that overflows the 32-entry reorder buffer (`kNCFStreamSafeBufMax`). | `[XNU vfs_unicode.c]` `[XNU unicode.h]` |
| HFS+-style exclusions | None found. HFS+ used its own Unicode 3.2-era decomposition; APFS uses the standard forms. | `[APFS-FAQ]`; absence in `[XNU vfs_unicode.c]` |
| Stored name | The name is stored as given (case and normalization preserved); only the hash and comparisons use the normalized form. | `[APFS-FAQ]` |

Implementation details of the kernel routine `[XNU vfs_unicode.c]` `[XNU vfs_unicode_data.h]`:

- ASCII fast path: bytes < 0x80 pass through; with folding, only `A`–`Z` change (+0x20).
- One table lookup per code point gives its final NFD form or, with folding, its case-folded NFD form — up to
  four code points. Single-character folds below U+0500 come from a simple table; the rest are sequence entries
  flagged as fold-only. No second decomposition pass runs after the lookup.
- Hangul syllables U+AC00–U+D7A3 are decomposed arithmetically (S 0xAC00, L 0x1100, V 0x1161, T 0x11A7, 21
  vowels, 28 trailing) and are not folded.
- Runs of non-zero combining class are bubble-sorted by class.
- U+0345 (class 240) folds to U+03B9 (class 0). The code keeps class 240 for that U+03B9 during reordering, which
  is how it gets the D145 result in one pass; the compare function has extra "pushback" handling for a trailing
  U+03B9.
- Code points ≥ U+F0000 (planes 15–16 private use) map to themselves, except xFFFE/xFFFF.

**The link from this routine to APFS is an inference.** `apfs.kext` is closed source; nothing I read shows the call.
The evidence: the interface is kernel-private and appeared with APFS, its header warns about on-disk use, its
launch version matches `[APFS-FAQ]`, and `[FUSE Unicode.cpp]` — which works on real volumes — is a port of the
same three-stage trie design (tables in `UnicodeTables_v10.h`, same U+0345 → U+03B9 special case).

What the other implementations do:

| Source | Normalization | Folding | Tables |
|---|---|---|---|
| `[LRW unicode.c]` | NFD per code point, Hangul arithmetic, reorder by class | applied to each decomposed code point; a fold may yield several code points (so: full folding); result not decomposed again; ASCII via `tolower` | Unicode 9.0 |
| `[FUSE Unicode.cpp]` | same design as xnu | single-char table below U+0500, sequence entries above, U+0345 → U+03B9 | file name says v10 |
| `[YAL]` | "lower-case", then NFD | imprecise wording | notes that support for versions newer than 9.0 "has been observed" |
| ferrosys | — | — | `ferrosys-ucd` ships Unicode 17.0.0 tables including code-point ages `[CRATES ferrosys-ucd]` |

Consequences `[inferred]`:

1. Use **full** case folding (CaseFolding.txt statuses C + F), not simple folding and not `to_lowercase`. `Straße`
   and `STRASSE` are the same name on a case-insensitive volume under D145.
2. Use the newest Unicode tables available. Unicode's stability policies keep NFD and case folding of
   already-assigned characters unchanged, and Apple refuses unassigned code points, so a name hashed by any older
   macOS hashes identically under newer tables. Only a reader with **older** tables than the writer can disagree.
3. Keep the spec's fallback: on a hash miss, scan the directory comparing normalized names, and never treat a hash
   mismatch as corruption. This also covers names written by third-party tools.
4. The spec's sentence "fold applied after decomposition, then reordering" describes `[LRW]`. Replace it with the
   D145 definition.

### B.2 Rust crates

| Crate | Purpose | Licence | Latest | Unicode version |
|---|---|---|---|---|
| `unicode-normalization` 0.1.26 | NFD iterator, per-char canonical decomposition, combining class | (MIT OR Apache-2.0) AND Unicode-3.0 | 2026-10-16 | read its `UNICODE_VERSION` constant; not checked here |
| `caseless` 0.2.2 | full default case folding of strings | MIT | 2024-12-30 (before that 2018) | not checked; likely older than the above |
| `icu_normalizer` 2.4.0 | NFD (ICU4X) | Unicode-3.0 | 2026-10-22 | tracks current ICU4X data |
| `icu_casemap` 2.4.0 | full and simple case folding (ICU4X) | Unicode-3.0 | 2026-10-22 | same |
| `unicode-case-mapping` 1.0.0 | lower/upper/title mapping only — **not** case folding | not checked | 2024-10-08 | — |
| `focaccia` 2.6.0 | `no_std` case-folding *comparison* | not checked | 2026-10-31 | — |
| `ferrosys-ucd` 0.9.1 | decompositions, combining classes, case foldings, code-point ages | Unicode-3.0 | 2026-12-28 | 17.0.0 |

All rows from the crates' crates.io records `[CRATES …]`.

Recommendation `[inferred]`: `icu_normalizer` + `icu_casemap` (one maintainer, one data version, both operations),
or `unicode-normalization` + `caseless` for fewer dependencies. Whichever pair, mind these points:

- Compute `nfd(fold(nfd(name)))`. The second NFD is required: folding can change combining classes (U+0345 →
  U+03B9), so fold-then-stop gives the wrong order for some Greek sequences.
- If the two crates carry different Unicode versions, a character known to one and not the other is folded but
  not decomposed, or the reverse. Pin both to the same version or test for it at build time.
- `char::to_lowercase` is not case folding (ß stays ß, final sigma differs).
- Do not apply locale tailoring (no Turkish dotless-i rules): U+0130 folds to `i` + U+0307, `I` folds to `i`.
- Hash each code point as 4 little-endian bytes; do not hash the NUL.
- On a case-sensitive volume apply NFD only.

### B.3 Test vectors

**No source publishes name → hash vectors for non-ASCII names.** I searched the Apple reference, linux-apfs-rw,
apfsprogs, apfs-fuse, libfsapfs/Keramics and Sylve's blog. The only verified vectors are the ASCII ones in §8.4 of
the spec.

The table below is `[computed]`: the normalized sequence was written out by hand from the Unicode data and hashed
with the spec's CRC (seed 0xFFFFFFFF, reflected polynomial 0x82F63B78, no final inversion, low 22 bits). The same
script reproduces the spec's verified `root` = 0x2d9c79, `private-dir` = 0x2b29a3 and `a_file` = 0x3452f6. **These
are the values the algorithm predicts, not values read from a disk.** CI = case-insensitive volume, CS =
case-sensitive.

| # | Name (UTF-8 bytes) | Volume | Normalized code points | Hash | `name_len_and_hash` |
|---|---|---|---|---|---|
| 1 | `café` (`63 61 66 c3 a9`) | CS, CI | 0063 0061 0066 0065 0301 | 0x2868e1 | 0xa1a38406 |
| 2 | `café` decomposed (`63 61 66 65 cc 81`) | CS, CI | same | 0x2868e1 | 0xa1a38407 |
| 3 | `CAFÉ` (`43 41 46 c3 89`) | CI | 0063 0061 0066 0065 0301 | 0x2868e1 | 0xa1a38406 |
| 4 | `CAFÉ` | CS | 0043 0041 0046 0045 0301 | 0x202da6 | 0x80b69806 |
| 5 | `README.TXT` | CI | `readme.txt` | 0x2fe184 | 0xbf86100b |
| 6 | `README.TXT` | CS | unchanged | 0x00b39f | 0x02ce7c0b |
| 7 | `Straße` (`53 74 72 61 c3 9f 65`) | CI | `strasse` (full folding) | 0x146c83 | 0x51b20c08 |
| 8 | `Straße` | CS | 0053 0074 0072 0061 00DF 0065 | 0x05e73a | 0x179ce808 |
| 9 | `İstanbul` (`c4 b0 73 …`) | CI | 0069 0307 + `stanbul` | 0x0f6afc | 0x3dabf00a |
| 10 | `İstanbul` | CS | 0049 0307 + `stanbul` | 0x312b5a | 0xc4ad680a |
| 11 | U+212B ANGSTROM SIGN (`e2 84 ab`) | CI | 0061 030A | 0x261eed | 0x987bb404 |
| 12 | U+212B | CS | 0041 030A | 0x267b74 | 0x99edd004 |
| 13 | U+2126 OHM SIGN (`e2 84 a6`) | CI | 03C9 | 0x312bcd | 0xc4af3404 |
| 14 | U+2126 | CS | 03A9 | 0x3260a1 | 0xc9828404 |
| 15 | `한글` (`ed 95 9c ea b8 80`) | CS, CI | 1112 1161 11AB 1100 1173 11AF | 0x3b2f9b | 0xecbe6c07 |
| 16 | `a` U+0301 U+0323 (`61 cc 81 cc a3`) | CS, CI | 0061 0323 0301 (reordered) | 0x30b39b | 0xc2ce6c06 |
| 17 | `ﬁle` with U+FB01 (`ef ac 81 6c 65`) | CI | `file` (full folding) | 0x0e7c61 | 0x39f18406 |
| 18 | `ﬁle` with U+FB01 | CS | FB01 006C 0065 | 0x2e2f93 | 0xb8be4c06 |
| 19 | `日本語.txt` | CS, CI | 65E5 672C 8A9E 002E 0074 0078 0074 | 0x26f012 | 0x9bc0480e |
| 20 | `ガ` U+30AC (`e3 82 ac`) | CS, CI | 30AB 3099 | 0x0a73e2 | 0x29cf8804 |
| 21 | U+1F600 + `.png` (`f0 9f 98 80 2e 70 6e 67`) | CS, CI | 1F600 002E 0070 006E 0067 | 0x388176 | 0xe205d809 |
| 22 | `Привет` | CI | 043F 0440 0438 0432 0435 0442 | 0x0e3369 | 0x38cda40d |
| 23 | `Привет` | CS | 041F 0440 0438 0432 0435 0442 | 0x344d6e | 0xd135b80d |
| 24 | `ΑΣς` (`ce 91 ce a3 cf 82`) | CI | 03B1 03C3 03C3 | 0x2e2878 | 0xb8a1e007 |
| 25 | `ᾳ` U+1FB3 (`e1 be b3`) | CI | 03B1 03B9 | 0x17dae7 | 0x5f6b9c04 |
| 26 | `ᾳ` U+1FB3 | CS | 03B1 0345 | 0x36bb9c | 0xdaee7004 |
| 27 | `año.txt` (`61 c3 b1 6f …`) and `AÑO.TXT` on CI | CS (first), CI (both) | 0061 006E 0303 006F 002E 0074 0078 0074 | 0x1a316f | 0x68c5bc09 |

Rows 7, 17 and 25 are the discriminating ones. If the volume stores 0x3f993d for `Straße` on a case-insensitive
volume, Apple uses simple folding and consequence 1 above is wrong.

How to get real vectors (needs the Mac; one throw-away image per volume type):

1. Create a case-insensitive and a case-sensitive APFS image (§13.2 of the spec).
2. Create the names with explicit bytes so the shell does not re-normalize them, e.g.
   `touch "$(printf 'Stra\xc3\x9fe')"`, one empty file per row.
3. Cheap behavioural check before any parsing: on the case-insensitive volume, `test -e STRASSE` after creating
   `Straße` answers the full-versus-simple folding question directly; creating both `café` spellings in one
   directory must fail with "File exists".
4. Detach, convert to raw, dump the directory records with Arca and compare `name_len_and_hash` against the table.

---

## C. Status

Settled by agreeing sources:

- zlib fork chunk offsets are relative to `data_offset + 4` (0x104).
- Types 8/12/14 use the flat offset table; LZVN stored marker is 0x06; zlib stored test is the low nibble.
- Inode signals: `UF_COMPRESSED` 0x20, `INODE_HAS_UNCOMPRESSED_SIZE` 0x40000, header size is authoritative.
- Name hash form: NFD on case-sensitive volumes, full-case-folded NFD (D145) on case-insensitive ones; Unicode
  version tracks the macOS release (9.0 → 16.0), which is harmless for a reader with current tables.

Settled on paper, still wants a real sample:

- Type 10 = offset table + 0xCC marker (four sources against one unsourced).
- LZFSE and LZBITMAP stored marker 0xFF.
- That `apfs.kext` uses xnu's normalization routine, and with it full folding (rows 7, 17, 25).

Open:

- LZ4 types 15/16: chunk stream format unknown; only two sources mention the types at all.
- First macOS version with LZBITMAP (11, 12 or 13 depending on the source).
- Which type and thresholds `ditto --hfsCompression` uses on macOS 27.
- Whether Apple ever writes an inline (odd-type) file larger than 64 KiB.
- xnu Unicode version for macOS 10.14–12 and for the macOS 26/27 release tags (only 13, 14, 15 and `main` read).
- Type 5 semantics (`revisiond` per `[SYLVE]`, dedup per `[KER]`); the 36-byte decmpfs xattr on uncompressed files.
- Licence and purity of the `lzbitmap`, `lzvn`, `focaccia` and `unicode-case-mapping` crates; whether `lzfse_rust`
  decodes raw LZVN.
