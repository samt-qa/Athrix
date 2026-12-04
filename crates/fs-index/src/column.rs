//! Index columns that live either in an owned `Vec` or in a memory-mapped snapshot file.
//!
//! A mapped column costs no private memory: Windows loads the pages a search touches from the
//! snapshot file and drops them again when memory is needed (light memory mode, see
//! `docs/LIGHT-MODE.md`). Readers see `&[T]` either way. Writing to a mapped column first
//! copies it into a `Vec` (only builders write, and they always start from owned columns).

// The mapped layout is the on-disk one, which is little-endian.
const _: () = assert!(
    cfg!(target_endian = "little"),
    "mapped snapshot columns assume a little-endian target"
);

use std::fs::File;
use std::ops::Deref;
use std::sync::Arc;

use bytemuck::Pod;
use memmap2::Mmap;

/// A read-only memory map of a snapshot file, shared by all its columns.
#[derive(Debug)]
pub(crate) struct SharedMap(Mmap);

impl SharedMap {
    /// Maps `file` read-only.
    pub(crate) fn new(file: &File) -> std::io::Result<Arc<Self>> {
        // SAFETY: Athrix never writes a snapshot file after it is complete: saving always
        // writes a new temporary file and renames it into place, so the mapped bytes do not
        // change under us. Another program modifying the file is outside what we can defend
        // against with a map (as for any memory-mapped reader); every value read is still
        // bounds-checked, so such damage gives wrong results, never undefined indexing.
        #[allow(unsafe_code)]
        let map = unsafe { Mmap::map(file)? };
        Ok(Arc::new(SharedMap(map)))
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

/// A column of plain values: owned, or a slice of a [`SharedMap`].
pub(crate) enum Column<T: Pod> {
    Owned(Vec<T>),
    Mapped {
        map: Arc<SharedMap>,
        /// Byte offset of the first value; a multiple of `align_of::<T>()`.
        start: usize,
        len: usize,
    },
}

impl<T: Pod> Column<T> {
    /// A column over `len` values at byte `start` of `map`, or `None` if that range is out
    /// of bounds or misaligned.
    pub(crate) fn mapped(map: &Arc<SharedMap>, start: usize, len: usize) -> Option<Self> {
        let end = start.checked_add(len.checked_mul(size_of::<T>())?)?;
        let bytes = map.bytes().get(start..end)?;
        bytemuck::try_cast_slice::<u8, T>(bytes).ok()?;
        Some(Column::Mapped {
            map: Arc::clone(map),
            start,
            len,
        })
    }

    /// True if the values live in the mapped file.
    pub(crate) fn is_mapped(&self) -> bool {
        matches!(self, Column::Mapped { .. })
    }

    /// The owned values, copying a mapped column first.
    pub(crate) fn vec_mut(&mut self) -> &mut Vec<T> {
        if let Column::Mapped { .. } = self {
            *self = Column::Owned(self.to_vec());
        }
        match self {
            Column::Owned(v) => v,
            Column::Mapped { .. } => unreachable!("converted above"),
        }
    }

    pub(crate) fn push(&mut self, x: T) {
        self.vec_mut().push(x);
    }

    pub(crate) fn reserve(&mut self, n: usize) {
        self.vec_mut().reserve(n);
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        if let Column::Owned(v) = self {
            v.shrink_to_fit();
        }
    }

    /// Heap capacity in values (0 for a mapped column).
    pub(crate) fn capacity(&self) -> usize {
        match self {
            Column::Owned(v) => v.capacity(),
            Column::Mapped { .. } => 0,
        }
    }
}

impl<T: Pod> Deref for Column<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        match self {
            Column::Owned(v) => v,
            Column::Mapped { map, start, len } => {
                let bytes = &map.bytes()[*start..*start + *len * size_of::<T>()];
                // Checked in `Column::mapped`; the map never changes.
                bytemuck::cast_slice(bytes)
            }
        }
    }
}

impl<T: Pod> Default for Column<T> {
    fn default() -> Self {
        Column::Owned(Vec::new())
    }
}

impl<T: Pod> Clone for Column<T> {
    /// Cloning a mapped column shares the map (no copy).
    fn clone(&self) -> Self {
        match self {
            Column::Owned(v) => Column::Owned(v.clone()),
            Column::Mapped { map, start, len } => Column::Mapped {
                map: Arc::clone(map),
                start: *start,
                len: *len,
            },
        }
    }
}

impl<T: Pod> From<Vec<T>> for Column<T> {
    fn from(v: Vec<T>) -> Self {
        Column::Owned(v)
    }
}

impl<T: Pod + PartialEq> PartialEq for Column<T> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<T: Pod + std::fmt::Debug> std::fmt::Debug for Column<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = if self.is_mapped() { "mapped" } else { "owned" };
        write!(f, "Column({kind}, {} values)", self.len())
    }
}

/// `bytes[start..end]` as text.
///
/// # Safety contract (checked in debug builds)
/// Callers pass a name arena, whose text is valid UTF-8 and whose offsets are character
/// boundaries: builders only append `&str`, and loading a snapshot validates both.
#[inline]
pub(crate) fn arena_str(bytes: &[u8], start: usize, end: usize) -> &str {
    let b = &bytes[start..end];
    debug_assert!(std::str::from_utf8(b).is_ok());
    // SAFETY: see the contract above. Skipping the check matters: search reads every
    // distinct name on each query.
    #[allow(unsafe_code)]
    unsafe {
        std::str::from_utf8_unchecked(b)
    }
}
