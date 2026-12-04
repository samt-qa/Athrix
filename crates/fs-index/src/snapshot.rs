//! Saving a [`FileIndex`] to disk and loading it back (index snapshot, task 1.4).
//!
//! At startup the app loads the last snapshot so results are available immediately, then
//! re-walks (or, later, replays the NTFS USN journal) in the background.
//!
//! # Format (version 3)
//!
//! All integers are little-endian. `n` is the entry count, `u` the number of distinct names,
//! `s`/`m`/`c` the lengths of the size, modification-time and creation-time overflow lists
//! (see `index.rs` for the layout these columns mirror), `k`/`f` the lengths of the path table's
//! children and child ranges (the `LiveIndex` path lookup, `live.rs`; it is only read back by
//! [`FileIndex::map`], a loaded index builds its own). Every part after the header starts on
//! an 8-byte boundary (zero padding), so a memory-mapped file can be read in place
//! ([`FileIndex::map`]).
//!
//! | Part | Size | Content |
//! |---|---|---|
//! | magic | 8 | `ATHRXIDX` |
//! | format version | 4 | `u32`, currently [`FORMAT_VERSION`] |
//! | normalizer version | 4 | `u32`, see [`normalizer_version`] |
//! | counts | 9 × 8 | `u64` each: `n`, `u`, original-names bytes, normalized-names bytes, `s`, `m`, `c`, `k`, `f` |
//! | name ids | 4n | `u32` per entry, `< u` |
//! | parents | 4n | `u32` per entry, `u32::MAX` for a root |
//! | flags | n | `u8` per entry (bit 0 directory, bit 1 symlink) |
//! | sizes | 4n | `u32` per entry, `u32::MAX` = in the overflow list |
//! | mtimes, ctimes | 4n + 4n | `u32` Unix seconds; `u32::MAX` unknown, `u32::MAX - 1` = in the overflow list |
//! | size overflow | 12s | `(u32 id, u64 size)`, ids increasing |
//! | mtime, ctime overflow | 12m + 12c | `(u32 id, i64 seconds)`, ids increasing |
//! | original name ends | 4u | `u32` end offset of each distinct original name |
//! | original names | bytes | UTF-8 |
//! | normalized name ends | 4u | `u32` end offset of each distinct normalized name |
//! | normalized names | bytes | UTF-8 |
//! | path table: children | 4k | `u32` ids of the entries with a parent, grouped by parent, by name hash |
//! | path table: folder bitmap | 8 × ⌈n/64⌉ | `u64` words, bit `p` set if entry `p` has children |
//! | path table: ranks | 4 × ⌈n/64⌉ | `u32` set bits before each bitmap word |
//! | path table: child ranges | 4f | `u32` bounds into the children, one per folder plus the end |
//! | path table: name hashes | 4u | `u32` hash of each distinct case-folded original name |
//! | checksum | 4 | CRC-32 (IEEE) of every preceding byte, padding included |
//!
//! Version 2 (the same parts without padding) and version 1 (two per-entry name arenas, `u64`
//! sizes, `i64` modification times and no creation times) are rejected like any other version,
//! so the app re-walks once after the upgrade.
//!
//! A snapshot whose format or normalizer version differs from this build is rejected, so the
//! caller simply re-walks. Loading validates the whole structure (lengths, offsets, UTF-8
//! boundaries, parent links, flags, checksum) and returns an error rather than panicking on
//! corrupt or hostile input.

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use athrix_core::{Error, Result};

use crate::column::{Column, SharedMap};

use crate::index::{Arena, FLAG_DIR, FLAG_SYMLINK, FileIndex, NO_PARENT, Names, Overflow};
use crate::index::{IndexBuilder, SPILL_FILES};
use crate::live::PathTable;

const MAGIC: [u8; 8] = *b"ATHRXIDX";

/// Version of the on-disk layout. Bump on any change to the format above.
///
/// - 2: distinct names stored once, packed `u32` sizes and times, creation times.
/// - 3: every section starts on an 8-byte boundary, so columns can be read in place from a
///   memory-mapped file.
const FORMAT_VERSION: u32 = 3;

/// Manual epoch mixed into [`normalizer_version`]. Bump it when the name normalization
/// (`athrix_text_ar::normalize_name_into`) changes, even if the probe strings below catch it.
///
/// - 2: names fold ة → ه, ؤ → و, ئ → ي (decision 7). Snapshots of epoch 1 keep those letters
///   in their normalized names, so they are rejected and the index is rebuilt.
/// - 3: nass 0.4.1 no longer leaves a tatweel from presentation forms such as «ﹷ».
const NORMALIZER_EPOCH: u32 = 3;

/// Names covering the normalization rules (diacritics, alef/yaa/taa marbuta/kaf variants,
/// tatweel, ligatures, digits, invisible marks, case folding, separators). Their normalized
/// forms are hashed into [`normalizer_version`], so most behavior changes in the normalizer
/// invalidate old snapshots automatically.
const NORMALIZER_PROBES: &[&str] = &[
    "مُحَاضَرَةُ.PDF",
    "إأآٱا",
    "ى ي ئ ؤ ء",
    "مدرسة مدرسه",
    "فاتورة مسؤول مسئولية",
    "ك ک گ",
    "مـــلف",
    "ﻻ لا",
    "٠١٢٣٤٥٦٧٨٩ ۰۱۲ 0123",
    "\u{200F}a\u{200C}b\u{200D}c\u{FEFF}",
    "Report_2026-final (3).tar.gz",
    "ÉCOLE Straße İstanbul",
    "الفِقْه وَالتَّفْسِير",
    "\u{628}\u{FE77} \u{FE71}",
];

const HEADER_LEN: u64 = 8 + 4 + 4 + 9 * 8;
const CHECKSUM_LEN: u64 = 4;
/// Bytes per overflow item: `u32` id + 8-byte value.
const BYTES_PER_OVERFLOW: u64 = 4 + 8;
/// Entries converted per I/O chunk.
const CHUNK: usize = 16 * 1024;
const IO_BUFFER: usize = 1 << 20;

/// Fingerprint of the name normalizer this build uses, stored in every snapshot.
///
/// It is a CRC-32 over [`NORMALIZER_EPOCH`] and the normalized forms of fixed probe names, so
/// a snapshot written by a build that normalizes names differently is rejected on load.
fn normalizer_version() -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(&NORMALIZER_EPOCH.to_le_bytes());
    let mut buf = String::new();
    for probe in NORMALIZER_PROBES {
        athrix_text_ar::normalize_name_into(probe, &mut buf);
        h.update(buf.as_bytes());
        // The saved path table hashes case-folded names (which differs per platform).
        h.update(&crate::live::short_hash(probe).to_le_bytes());
        h.update(&[0]);
    }
    h.finalize()
}

impl FileIndex {
    /// Saves the index to `path` atomically: the data is written and flushed to `path.tmp`,
    /// which is then renamed over `path`, so a crash never leaves a partial snapshot.
    ///
    /// # Errors
    /// [`Error::Io`] if the file cannot be written or renamed (the temporary file is removed).
    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = tmp_path(path);
        let result = write_snapshot(self, &tmp)
            .map_err(|e| Error::io(&tmp, e))
            .and_then(|()| fs::rename(&tmp, path).map_err(|e| Error::io(path, e)));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Loads an index saved by [`FileIndex::save`].
    ///
    /// # Errors
    /// [`Error::Io`] if the file cannot be read, and [`Error::Io`] with kind
    /// [`io::ErrorKind::InvalidData`] if it is not a snapshot, was written by an incompatible
    /// format or normalizer version, or is corrupt. In every such case the caller should
    /// discard it and rebuild the index.
    pub fn load(path: &Path) -> Result<FileIndex> {
        read_snapshot(path, false).map_err(|e| Error::io(path, e))
    }

    /// Like [`FileIndex::load`], but leaves the columns in the memory-mapped file instead of
    /// copying them: the index then costs almost no private memory, and Windows loads the
    /// pages a search touches and drops them under memory pressure (light memory mode).
    ///
    /// The file is validated in full first, as by `load`. While the index (or any clone of
    /// it) is alive the file stays open and mapped: on Windows it cannot be replaced, so save
    /// a newer index under another name. Changing the index (as builders do) copies the
    /// columns it changes into memory.
    ///
    /// # Errors
    /// As for [`FileIndex::load`].
    pub fn map(path: &Path) -> Result<FileIndex> {
        read_snapshot(path, true).map_err(|e| Error::io(path, e))
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid index snapshot: {}", message.into()),
    )
}

/// Rounds a section length up to the 8-byte alignment every section starts at.
fn pad8(len: u64) -> u64 {
    len.next_multiple_of(8)
}

/// Sections in file order, after the header.
#[derive(Clone, Copy)]
enum Sec {
    NameIds,
    Parents,
    Flags,
    Sizes,
    Mtimes,
    Ctimes,
    BigSizes,
    BigMtimes,
    BigCtimes,
    OrigEnds,
    Orig,
    NormEnds,
    Norm,
    Kids,
    HasKids,
    Ranks,
    Start,
    Hashes,
}

const SECTIONS: usize = 18;

/// The header counts: `n`, `u`, original bytes, normalized bytes, `s`, `m`, `c`, then the
/// path table's `k` (children) and `f` (child-range bounds).
type Counts = [u64; 9];

/// Byte length of each section (before padding).
fn section_lens(c: &Counts) -> [u64; SECTIONS] {
    let [n, u, orig, norm, s, m, t, k, f] = *c;
    let words = n.div_ceil(64);
    [
        4 * n,
        4 * n,
        n,
        4 * n,
        4 * n,
        4 * n,
        BYTES_PER_OVERFLOW * s,
        BYTES_PER_OVERFLOW * m,
        BYTES_PER_OVERFLOW * t,
        4 * u,
        orig,
        4 * u,
        norm,
        4 * k,
        8 * words,
        4 * words,
        4 * f,
        4 * u,
    ]
}

/// Start offset of each section and the total file length (checksum included).
fn layout(c: &Counts) -> ([u64; SECTIONS], u64) {
    let mut starts = [0; SECTIONS];
    let mut at = HEADER_LEN;
    for (start, len) in starts.iter_mut().zip(section_lens(c)) {
        *start = at;
        at += pad8(len);
    }
    (starts, at + CHECKSUM_LEN)
}

/// A buffered writer that checksums everything written through it.
struct HashWriter {
    inner: BufWriter<File>,
    hasher: crc32fast::Hasher,
    buf: Vec<u8>,
    written: u64,
}

impl HashWriter {
    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.hasher.update(bytes);
        self.written += bytes.len() as u64;
        self.inner.write_all(bytes)
    }

    /// Zero bytes up to the next 8-byte boundary.
    fn pad(&mut self) -> io::Result<()> {
        let fill = (pad8(self.written) - self.written) as usize;
        self.put(&[0; 8][..fill])
    }

    /// Writes a column chunk by chunk, converting each value with `to_le`, then pads.
    fn put_col<T: Copy, const N: usize>(
        &mut self,
        col: &[T],
        to_le: impl Fn(T) -> [u8; N],
    ) -> io::Result<()> {
        let mut buf = std::mem::take(&mut self.buf);
        for chunk in col.chunks(CHUNK) {
            buf.clear();
            for &x in chunk {
                buf.extend_from_slice(&to_le(x));
            }
            self.put(&buf)?;
        }
        self.buf = buf;
        self.pad()
    }
}

/// An overflow item as written: `u32` id, then the 8-byte value.
fn pair(id: u32, value: [u8; 8]) -> [u8; 12] {
    let mut out = [0; 12];
    out[..4].copy_from_slice(&id.to_le_bytes());
    out[4..].copy_from_slice(&value);
    out
}

/// True if `ids` increase strictly and stay below `n`.
fn ids_ok(mut ids: impl Iterator<Item = u32>, n: usize) -> bool {
    let mut prev: Option<u32> = None;
    ids.all(|id| {
        let ok = (id as usize) < n && prev.is_none_or(|p| p < id);
        prev = Some(id);
        ok
    })
}

fn write_snapshot(ix: &FileIndex, path: &Path) -> io::Result<()> {
    let file = File::create(path)?;
    let mut w = HashWriter {
        inner: BufWriter::with_capacity(IO_BUFFER, file),
        hasher: crc32fast::Hasher::new(),
        buf: Vec::with_capacity(CHUNK * 8),
        written: 0,
    };
    w.put(&MAGIC)?;
    w.put(&FORMAT_VERSION.to_le_bytes())?;
    w.put(&normalizer_version().to_le_bytes())?;
    let o = &ix.overflow;
    let table = PathTable::of(ix);
    for count in [
        ix.len(),
        ix.names.len(),
        ix.names.orig.text.len(),
        ix.names.norm.text.len(),
        o.sizes.len(),
        o.mtimes.len(),
        o.ctimes.len(),
        table.kids.len(),
        table.start.len(),
    ] {
        w.put(&(count as u64).to_le_bytes())?;
    }
    w.put_col(&ix.name_ids, u32::to_le_bytes)?;
    w.put_col(&ix.parents, u32::to_le_bytes)?;
    w.put(&ix.flags)?;
    w.pad()?;
    w.put_col(&ix.sizes, u32::to_le_bytes)?;
    w.put_col(&ix.mtimes, u32::to_le_bytes)?;
    w.put_col(&ix.ctimes, u32::to_le_bytes)?;
    w.put_col(&o.sizes, |(id, v)| pair(id, v.to_le_bytes()))?;
    w.put_col(&o.mtimes, |(id, v)| pair(id, v.to_le_bytes()))?;
    w.put_col(&o.ctimes, |(id, v)| pair(id, v.to_le_bytes()))?;
    for arena in [&ix.names.orig, &ix.names.norm] {
        w.put_col(&arena.ends, u32::to_le_bytes)?;
        w.put(&arena.text)?;
        w.pad()?;
    }
    w.put_col(&table.kids, u32::to_le_bytes)?;
    w.put_col(&table.has_kids, u64::to_le_bytes)?;
    w.put_col(&table.ranks, u32::to_le_bytes)?;
    w.put_col(&table.start, u32::to_le_bytes)?;
    w.put_col(&table.hashes, u32::to_le_bytes)?;
    let checksum = w.hasher.clone().finalize();
    w.inner.write_all(&checksum.to_le_bytes())?;
    let file = w
        .inner
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    file.sync_all()
}

/// Writes the snapshot of a builder whose per-entry columns were spilled to files
/// ([`crate::walk_to_file`]) to `path` (atomically, like [`FileIndex::save`]), then removes
/// the column files. Only the names, the overflow lists and, briefly, the path table (built
/// from the file mapped so far) are in memory.
pub(crate) fn write_spilled(mut b: IndexBuilder, path: &Path) -> io::Result<()> {
    let mut spill = b.spill.take().expect("a spilling builder");
    let flushed: io::Result<()> = spill.cols.iter_mut().try_for_each(Write::flush);
    spill.cols.clear();
    let tmp = tmp_path(path);
    let result = match spill.error.take() {
        Some(e) => Err(e),
        None => flushed.and_then(|()| assemble(b, spill.len, spill.norm_len, &spill.dir, &tmp)),
    };
    let _ = fs::remove_dir_all(&spill.dir);
    match result.and_then(|()| fs::rename(&tmp, path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn assemble(b: IndexBuilder, n: u32, norm_len: u64, cols: &Path, tmp: &Path) -> io::Result<()> {
    let mut ix = b.index;
    let o = &ix.overflow;
    let mut counts: Counts = [
        u64::from(n),
        ix.names.len() as u64,
        ix.names.orig.text.len() as u64,
        norm_len,
        o.sizes.len() as u64,
        o.mtimes.len() as u64,
        o.ctimes.len() as u64,
        0,
        0,
    ];
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(tmp)?;
    let mut w = HashWriter {
        inner: BufWriter::with_capacity(IO_BUFFER, file),
        hasher: crc32fast::Hasher::new(),
        buf: Vec::with_capacity(CHUNK * 8),
        written: 0,
    };
    w.put(&MAGIC)?;
    w.put(&FORMAT_VERSION.to_le_bytes())?;
    w.put(&normalizer_version().to_le_bytes())?;
    for c in counts {
        w.put(&c.to_le_bytes())?;
    }
    let copy = |w: &mut HashWriter, name: &str| -> io::Result<()> {
        let copied = io::copy(&mut File::open(cols.join(name))?, &mut w.inner)?;
        w.written += copied;
        w.pad()
    };
    for name in &SPILL_FILES[..6] {
        let copied = io::copy(&mut File::open(cols.join(name))?, &mut w.inner)?;
        w.written += copied;
        w.pad()?;
    }
    w.put_col(&o.sizes, |(id, v)| pair(id, v.to_le_bytes()))?;
    w.put_col(&o.mtimes, |(id, v)| pair(id, v.to_le_bytes()))?;
    w.put_col(&o.ctimes, |(id, v)| pair(id, v.to_le_bytes()))?;
    w.put_col(&ix.names.orig.ends, u32::to_le_bytes)?;
    w.put(&ix.names.orig.text)?;
    w.pad()?;
    copy(&mut w, SPILL_FILES[6])?;
    copy(&mut w, SPILL_FILES[7])?;
    let mut written = w.written;
    let mut file = w
        .inner
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    if written != file.metadata()?.len() {
        return Err(io::Error::other(
            "spilled columns have an unexpected length",
        ));
    }

    // The path table needs the parents and name ids: read them from the file written so far.
    let table = {
        let (starts, _) = layout(&counts);
        let map = SharedMap::new(&file)?;
        let col = |s: Sec| {
            Column::mapped(&map, starts[s as usize] as usize, n as usize)
                .ok_or_else(|| io::Error::other("misaligned spilled column"))
        };
        let view = FileIndex {
            name_ids: col(Sec::NameIds)?,
            parents: col(Sec::Parents)?,
            // Already written: moved, not copied.
            names: std::mem::take(&mut ix.names),
            ..FileIndex::default()
        };
        PathTable::of(&view)
    };
    drop(ix);
    let mut w = HashWriter {
        inner: BufWriter::with_capacity(IO_BUFFER, file),
        hasher: crc32fast::Hasher::new(),
        buf: Vec::with_capacity(CHUNK * 8),
        written,
    };
    w.inner.seek(SeekFrom::End(0))?;
    w.put_col(&table.kids, u32::to_le_bytes)?;
    w.put_col(&table.has_kids, u64::to_le_bytes)?;
    w.put_col(&table.ranks, u32::to_le_bytes)?;
    w.put_col(&table.start, u32::to_le_bytes)?;
    w.put_col(&table.hashes, u32::to_le_bytes)?;
    written = w.written;
    counts[7] = table.kids.len() as u64;
    counts[8] = table.start.len() as u64;
    drop(table);
    file = w
        .inner
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    file.seek(SeekFrom::Start(16 + 7 * 8))?;
    file.write_all(&counts[7].to_le_bytes())?;
    file.write_all(&counts[8].to_le_bytes())?;

    // The checksum covers the patched header: hash the whole file once more.
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = vec![0; IO_BUFFER];
    let mut left = written;
    while left > 0 {
        let k = (left as usize).min(buf.len());
        file.read_exact(&mut buf[..k])?;
        hasher.update(&buf[..k]);
        left -= k as u64;
    }
    file.write_all(&hasher.finalize().to_le_bytes())?;
    file.sync_all()
}

fn le_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le_u64(b: &[u8], at: usize) -> u64 {
    let mut a = [0; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// Reads an overflow list: `len` items of `(u32 id, 8-byte value)` at `start`.
fn overflow_list<T>(b: &[u8], start: u64, len: u64, from: fn([u8; 8]) -> T) -> Vec<(u32, T)> {
    b[start as usize..(start + len * BYTES_PER_OVERFLOW) as usize]
        .chunks_exact(BYTES_PER_OVERFLOW as usize)
        .map(|c| {
            let mut v = [0; 8];
            v.copy_from_slice(&c[4..]);
            (le_u32(c, 0), from(v))
        })
        .collect()
}

/// Loads a snapshot. With `mapped`, the columns stay in the memory-mapped file; otherwise they
/// are copied into owned memory and the map is released before returning.
fn read_snapshot(path: &Path, mapped: bool) -> io::Result<FileIndex> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len < HEADER_LEN + CHECKSUM_LEN {
        return Err(invalid(format!("file too short ({file_len} bytes)")));
    }
    let map = SharedMap::new(&file)?;
    let b = map.bytes();
    if b.len() as u64 != file_len {
        return Err(invalid("file changed while it was opened"));
    }

    if b[..8] != MAGIC {
        return Err(invalid("not an Athrix index snapshot (bad magic)"));
    }
    let format = le_u32(b, 8);
    if format != FORMAT_VERSION {
        return Err(invalid(format!(
            "format version {format}, this build reads {FORMAT_VERSION}"
        )));
    }
    if le_u32(b, 12) != normalizer_version() {
        return Err(invalid(
            "written with a different name normalizer; rebuild the index",
        ));
    }
    let mut counts: Counts = [0; 9];
    for (i, c) in counts.iter_mut().enumerate() {
        *c = le_u64(b, 16 + 8 * i);
    }
    let [
        count,
        distinct,
        names_len,
        normalized_len,
        big_sizes,
        big_mtimes,
        big_ctimes,
        kids_len,
        bounds_len,
    ] = counts;
    if count >= u64::from(NO_PARENT) || distinct >= u64::from(u32::MAX) {
        return Err(invalid(format!(
            "entry count {count} or name count {distinct} out of range"
        )));
    }
    for len in [names_len, normalized_len] {
        if len > u64::from(u32::MAX) {
            return Err(invalid(format!("name arena of {len} bytes exceeds 4 GiB")));
        }
    }
    if kids_len > count || bounds_len > count + 1 {
        return Err(invalid(format!(
            "path table of {kids_len} children and {bounds_len} bounds for {count} entries"
        )));
    }
    for len in [big_sizes, big_mtimes, big_ctimes] {
        if len > count {
            return Err(invalid(format!(
                "overflow list of {len} items for {count} entries"
            )));
        }
    }
    // All terms are bounded above, so this cannot overflow; checked before reading any
    // section, so a forged header cannot point outside the file.
    let (starts, expected) = layout(&counts);
    if expected != file_len {
        return Err(invalid(format!(
            "file is {file_len} bytes, header implies {expected}"
        )));
    }
    let body = b.len() - CHECKSUM_LEN as usize;
    if le_u32(b, body) != crc32fast::hash(&b[..body]) {
        return Err(invalid("checksum mismatch (file is corrupt)"));
    }

    let n = count as usize;
    let u = distinct as usize;
    let at = |s: Sec| starts[s as usize] as usize;
    let col32 = |s: Sec, len: usize| -> io::Result<Column<u32>> {
        Column::mapped(&map, at(s), len).ok_or_else(|| invalid("misaligned section"))
    };
    let col8 = |s: Sec, len: usize| -> io::Result<Column<u8>> {
        Column::mapped(&map, at(s), len).ok_or_else(|| invalid("section out of bounds"))
    };
    let name_ids = col32(Sec::NameIds, n)?;
    let parents = col32(Sec::Parents, n)?;
    let flags = col8(Sec::Flags, n)?;
    let overflow = Overflow {
        sizes: overflow_list(
            b,
            starts[Sec::BigSizes as usize],
            big_sizes,
            u64::from_le_bytes,
        ),
        mtimes: overflow_list(
            b,
            starts[Sec::BigMtimes as usize],
            big_mtimes,
            i64::from_le_bytes,
        ),
        ctimes: overflow_list(
            b,
            starts[Sec::BigCtimes as usize],
            big_ctimes,
            i64::from_le_bytes,
        ),
    };

    // The checksum only catches accidental damage; validate every invariant the index
    // accessors rely on so that no later call can panic.
    for (i, &p) in parents.iter().enumerate() {
        // Parents always precede their children (as `IndexBuilder` enforces), which also
        // rules out cycles in `FileIndex::path`.
        if p != NO_PARENT && p as usize >= i {
            return Err(invalid(format!("entry {i} has invalid parent {p}")));
        }
    }
    if let Some(i) = name_ids.iter().position(|&nid| nid as usize >= u) {
        return Err(invalid(format!(
            "entry {i} has invalid name id {}",
            name_ids[i]
        )));
    }
    if let Some(i) = flags
        .iter()
        .position(|&f| f & !(FLAG_DIR | FLAG_SYMLINK) != 0)
    {
        return Err(invalid(format!(
            "entry {i} has unknown flags {:#x}",
            flags[i]
        )));
    }
    if !ids_ok(overflow.sizes.iter().map(|x| x.0), n)
        || !ids_ok(overflow.mtimes.iter().map(|x| x.0), n)
        || !ids_ok(overflow.ctimes.iter().map(|x| x.0), n)
    {
        return Err(invalid("overflow list ids out of order or range"));
    }
    let names = Names {
        orig: arena(
            col8(Sec::Orig, names_len as usize)?,
            col32(Sec::OrigEnds, u)?,
            "names",
        )?,
        norm: arena(
            col8(Sec::Norm, normalized_len as usize)?,
            col32(Sec::NormEnds, u)?,
            "normalized names",
        )?,
    };

    // A loaded index builds its table where it is used (`LiveIndex`), so only a mapped one
    // keeps the saved table, which then costs no private memory either.
    let paths = if mapped {
        let words = n.div_ceil(64);
        let table = PathTable {
            kids: col32(Sec::Kids, kids_len as usize)?,
            has_kids: Column::mapped(&map, at(Sec::HasKids), words)
                .ok_or_else(|| invalid("misaligned section"))?,
            ranks: col32(Sec::Ranks, words)?,
            start: col32(Sec::Start, bounds_len as usize)?,
            hashes: col32(Sec::Hashes, u)?,
        };
        table
            .check(n, u)
            .map_err(|e| invalid(format!("path table: {e}")))?;
        Some(table)
    } else {
        None
    };

    let mut ix = FileIndex {
        paths,
        names,
        name_ids,
        parents,
        flags,
        sizes: col32(Sec::Sizes, n)?,
        mtimes: col32(Sec::Mtimes, n)?,
        ctimes: col32(Sec::Ctimes, n)?,
        overflow,
        memos: Default::default(),
    };
    if !mapped {
        ix.copy_out_of_map();
    }
    Ok(ix)
}

/// Validates a name arena: UTF-8 text, end offsets non-decreasing, on character boundaries,
/// and the last one equal to the text length.
fn arena(text: Column<u8>, ends: Column<u32>, what: &str) -> io::Result<Arena> {
    let s = std::str::from_utf8(&text).map_err(|_| invalid(format!("{what} are not UTF-8")))?;
    let mut prev = 0u32;
    for (i, &end) in ends.iter().enumerate() {
        if end < prev || !s.is_char_boundary(end as usize) {
            return Err(invalid(format!(
                "{what}: bad end offset {end} for entry {i}"
            )));
        }
        prev = end;
    }
    if prev as usize != s.len() {
        return Err(invalid(format!(
            "{what}: offsets end at {prev}, text is {} bytes",
            s.len()
        )));
    }
    Ok(Arena { text, ends })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EntryMeta, IndexBuilder};
    use proptest::prelude::*;

    fn sample() -> FileIndex {
        let dir = EntryMeta {
            is_dir: true,
            ..Default::default()
        };
        let mut b = IndexBuilder::new();
        let root = b.push(None, "D:\\Data", dir);
        let docs = b.push(Some(root), "مُحَاضَرَات", dir);
        b.push(
            Some(docs),
            "تَقْرِير_2026.PDF",
            EntryMeta {
                size: 42,
                modified: Some(1_700_000_000),
                ..Default::default()
            },
        );
        b.push(
            Some(root),
            "link",
            EntryMeta {
                is_symlink: true,
                modified: Some(-5),
                created: Some(1_600_000_000),
                ..Default::default()
            },
        );
        b.push(None, "/other root", dir);
        b.push(Some(4), "", EntryMeta::default());
        b.push(
            Some(4),
            "link",
            EntryMeta {
                size: 1 << 40,
                created: Some(i64::from(u32::MAX) + 7),
                ..Default::default()
            },
        );
        b.finish()
    }

    fn assert_same(a: &FileIndex, b: &FileIndex) {
        assert_eq!(a.names.orig.text, b.names.orig.text);
        assert_eq!(a.names.orig.ends, b.names.orig.ends);
        assert_eq!(a.names.norm.text, b.names.norm.text);
        assert_eq!(a.names.norm.ends, b.names.norm.ends);
        assert_eq!(a.name_ids, b.name_ids);
        assert_eq!(a.parents, b.parents);
        assert_eq!(a.flags, b.flags);
        assert_eq!(a.sizes, b.sizes);
        assert_eq!(a.mtimes, b.mtimes);
        assert_eq!(a.ctimes, b.ctimes);
        assert_eq!(a.overflow, b.overflow);
        for id in 0..a.len() as u32 {
            assert_eq!(a.meta(id), b.meta(id));
        }
    }

    fn sample_bytes() -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ix.bin");
        sample().save(&path).unwrap();
        fs::read(&path).unwrap()
    }

    /// Writes `bytes` to a temporary file and loads it.
    fn load_bytes(bytes: &[u8]) -> Result<FileIndex> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ix.bin");
        fs::write(&path, bytes).unwrap();
        FileIndex::load(&path)
    }

    fn fix_checksum(bytes: &mut [u8]) {
        let body = bytes.len() - 4;
        let crc = crc32fast::hash(&bytes[..body]);
        bytes[body..].copy_from_slice(&crc.to_le_bytes());
    }

    fn load_err(bytes: &[u8]) -> String {
        match load_bytes(bytes) {
            Ok(_) => panic!("corrupt snapshot was accepted"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn round_trips_and_replaces_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.athrix");
        let ix = sample();
        FileIndex::default().save(&path).unwrap();
        ix.save(&path).unwrap();
        assert!(!tmp_path(&path).exists());
        let loaded = FileIndex::load(&path).unwrap();
        assert_same(&ix, &loaded);
        assert_eq!(loaded.path(2), ix.path(2));
        assert_eq!(loaded.meta(3), ix.meta(3));
        assert_eq!(loaded.meta(6).size, 1 << 40);
        assert_eq!(loaded.meta(6).created, Some(i64::from(u32::MAX) + 7));
        assert_eq!(loaded.name(6), "link");
        assert_eq!(loaded.normalized_name(2), ix.normalized_name(2));
    }

    #[test]
    fn mapped_index_reads_the_same_and_copies_only_on_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.athrix");
        let ix = sample();
        ix.save(&path).unwrap();
        let mapped = FileIndex::map(&path).unwrap();
        assert!(mapped.is_mapped());
        assert!(!FileIndex::load(&path).unwrap().is_mapped());
        assert_same(&ix, &mapped);
        assert_eq!(mapped.heap_bytes(), o_heap(&mapped));
        let q = crate::Query::parse("تقرير").unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            mapped.search(&q, 10, &cancel).unwrap(),
            ix.search(&q, 10, &cancel).unwrap()
        );
        let copy = mapped.clone();
        assert!(copy.is_mapped());
        let rebuilt = FileIndex::concat(&[&mapped], |_, _| true);
        assert!(!rebuilt.is_mapped());
        assert_same(&ix, &rebuilt);
        // Saving a mapped index elsewhere works; the mapped file stays readable.
        let other = dir.path().join("index.2.athrix");
        mapped.save(&other).unwrap();
        assert_same(&ix, &FileIndex::load(&other).unwrap());
    }

    /// Heap bytes of a mapped index: only the overflow lists are owned.
    fn o_heap(ix: &FileIndex) -> usize {
        let o = &ix.overflow;
        o.sizes.capacity() * size_of::<(u32, u64)>()
            + (o.mtimes.capacity() + o.ctimes.capacity()) * size_of::<(u32, i64)>()
    }

    #[test]
    fn round_trips_empty_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty");
        FileIndex::default().save(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            // The path table's one child-range bound (padded).
            HEADER_LEN + 8 + CHECKSUM_LEN
        );
        assert!(FileIndex::load(&path).unwrap().is_empty());
    }

    #[test]
    fn missing_file_is_an_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = FileIndex::load(&dir.path().join("nope")).unwrap_err();
        assert!(matches!(err, Error::Io { .. }));
    }

    #[test]
    fn save_failure_reports_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-dir").join("ix");
        let err = sample().save(&path).unwrap_err();
        assert!(err.to_string().contains("missing-dir"), "{err}");
    }

    #[test]
    fn rejects_bad_header_and_checksum() {
        let good = sample_bytes();
        assert!(load_bytes(&good).is_ok());

        let mut b = good.clone();
        b[0] = b'X';
        assert!(load_err(&b).contains("bad magic"));

        let mut b = good.clone();
        b[8] = 1;
        assert!(load_err(&b).contains("format version 1"));

        let mut b = good.clone();
        b[12] ^= 1;
        assert!(load_err(&b).contains("normalizer"));

        let mut b = good.clone();
        b[HEADER_LEN as usize + 1] ^= 0x40;
        assert!(load_err(&b).contains("checksum"));

        assert!(load_err(&good[..good.len() - 1]).contains("header implies"));
        assert!(load_err(&good[..10]).contains("too short"));
        assert!(load_err(b"").contains("too short"));
    }

    #[test]
    fn rejects_structural_damage_even_with_a_valid_checksum() {
        let good = sample_bytes();
        let ix = sample();
        let mut counts: Counts = [0; 9];
        for (i, c) in counts.iter_mut().enumerate() {
            *c = le_u64(&good, 16 + 8 * i);
        }
        let (starts, total) = layout(&counts);
        assert_eq!(total, good.len() as u64);
        let at = |s: Sec| starts[s as usize] as usize;
        let n = ix.len();
        let h = at(Sec::NameIds);

        // Entry 1 pointing at itself.
        let parents = at(Sec::Parents);
        let mut b = good.clone();
        b[parents + 4..parents + 8].copy_from_slice(&1u32.to_le_bytes());
        fix_checksum(&mut b);
        assert!(load_err(&b).contains("invalid parent"));

        // A name id past the distinct names.
        let mut b = good.clone();
        b[h + 4..h + 8].copy_from_slice(&999u32.to_le_bytes());
        fix_checksum(&mut b);
        assert!(load_err(&b).contains("invalid name id"));

        let mut b = good.clone();
        b[at(Sec::Flags)] = 0x80;
        fix_checksum(&mut b);
        assert!(load_err(&b).contains("unknown flags"));

        // The size overflow item's id moved out of range.
        let overflow = at(Sec::BigSizes);
        let mut b = good.clone();
        b[overflow..overflow + 4].copy_from_slice(&(n as u32).to_le_bytes());
        fix_checksum(&mut b);
        assert!(load_err(&b).contains("overflow list"));

        // First name end moved inside a multi-byte character / past the next one.
        let ends = at(Sec::OrigEnds);
        let mut b = good.clone();
        b[ends + 4..ends + 8].copy_from_slice(&10u32.to_le_bytes());
        fix_checksum(&mut b);
        assert!(load_err(&b).contains("bad end offset"));

        let mut b = good.clone();
        b[ends..ends + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        fix_checksum(&mut b);
        assert!(load_err(&b).contains("bad end offset"));

        // Entry count inflated: caught by the size check before any allocation.
        let mut b = good.clone();
        b[16..24].copy_from_slice(&(u64::from(u32::MAX) - 1).to_le_bytes());
        fix_checksum(&mut b);
        assert!(load_err(&b).contains("header implies"));
    }

    #[test]
    fn mapped_index_keeps_the_saved_path_table_and_checks_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ix");
        let ix = sample();
        ix.save(&path).unwrap();
        let mapped = FileIndex::map(&path).unwrap();
        assert_eq!(mapped.paths, Some(PathTable::of(&ix)));
        assert!(FileIndex::load(&path).unwrap().paths.is_none());
        // Windows refuses to overwrite a mapped file: release it first.
        drop(mapped);

        let good = fs::read(&path).unwrap();
        let mut counts: Counts = [0; 9];
        for (i, c) in counts.iter_mut().enumerate() {
            *c = le_u64(&good, 16 + 8 * i);
        }
        let (starts, _) = layout(&counts);
        let map_err = |b: &[u8]| {
            fs::write(&path, b).unwrap();
            match FileIndex::map(&path) {
                Ok(_) => panic!("damaged path table was accepted"),
                Err(e) => e.to_string(),
            }
        };
        // A child id past the entries.
        let mut b = good.clone();
        let kids = starts[Sec::Kids as usize] as usize;
        b[kids..kids + 4].copy_from_slice(&99u32.to_le_bytes());
        fix_checksum(&mut b);
        assert!(map_err(&b).contains("child id"));
        // A folder bit set without a range.
        let mut b = good.clone();
        let bits = starts[Sec::HasKids as usize] as usize;
        b[bits] ^= 0x40;
        fix_checksum(&mut b);
        assert!(map_err(&b).contains("path table"));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// Random byte damage, with or without a recomputed checksum, never panics; the
        /// result is either an error or an index whose accessors all work.
        #[test]
        fn never_panics_on_corruption(
            edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
            cut in any::<prop::sample::Index>(),
            truncate in any::<bool>(),
            fix in any::<bool>(),
        ) {
            let mut b = sample_bytes();
            for (at, byte) in edits {
                let i = at.index(b.len());
                b[i] = byte;
            }
            if truncate {
                b.truncate(cut.index(b.len()));
            }
            if fix && b.len() >= 4 {
                fix_checksum(&mut b);
            }
            if let Ok(ix) = load_bytes(&b) {
                for id in 0..ix.len() as u32 {
                    let _ = (ix.path(id), ix.meta(id), ix.normalized_name(id));
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ix");
            fs::write(&path, &b).unwrap();
            if let Ok(ix) = FileIndex::map(&path) {
                let live = crate::LiveIndex::new(ix, &crate::WalkOptions::new(["D:/Data"])).unwrap();
                let snap = live.snapshot();
                for id in 0..snap.len() as u32 {
                    let _ = snap.path(id);
                }
                live.apply_paths(&["D:/Data/x/y", "D:/Data/مُحَاضَرَات"]);
            }
        }
    }
}
