//! Where the name-index snapshot lives on disk and which roots it covers (task 1.4).
//!
//! The store is a folder (in the app, `<app_data>/index`) holding:
//! - `names.<n>.snap`: the live entries of an [`IndexSnapshot`], written by
//!   [`IndexSnapshot::save`] in the [`FileIndex::save`] format (atomic, versioned, CRC-checked).
//!   Each save writes the next number and then deletes the older files it can: a snapshot
//!   still open as a memory map ([`FileIndex::map`], light memory mode) cannot be replaced or
//!   deleted on Windows, so it is removed by a later save;
//! - `names.roots.json`: a sidecar `{"version":2,"file":"names.<n>.snap","roots":[...]}`
//!   naming the current snapshot and the walked roots.
//!
//! Version 1 sidecars (one `names.snap`) are ignored, and `names.snap` is deleted on the next
//! save: its format is older than this build reads anyway.
//! A snapshot is only used when the sidecar's roots equal the requested roots exactly (same
//! order, same spelling). Saving deletes the sidecar first and rewrites it last, so a crash
//! in between leaves a snapshot without a sidecar, which is ignored. Nothing here returns an
//! error to the caller: every problem is logged and the caller just walks.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use athrix_fs_index::{FileIndex, IndexSnapshot};
use serde::{Deserialize, Serialize};

/// File name of the snapshot of sidecar version 1 (deleted on save).
const LEGACY_SNAPSHOT_FILE: &str = "names.snap";
/// File name of the roots sidecar inside the store folder.
pub const ROOTS_FILE: &str = "names.roots.json";

/// Version of the sidecar layout.
const SIDECAR_VERSION: u32 = 2;

#[derive(Debug, Serialize, Deserialize)]
struct Sidecar {
    version: u32,
    /// File name of the current snapshot (`names.<n>.snap`).
    #[serde(default)]
    file: String,
    roots: Vec<String>,
}

/// The number `n` of a file named `names.<n>.snap`.
fn snapshot_number(name: &str) -> Option<u64> {
    name.strip_prefix("names.")?
        .strip_suffix(".snap")?
        .parse()
        .ok()
}

/// A folder holding one index snapshot and the roots it covers.
#[derive(Debug, Clone)]
pub struct SnapshotStore {
    dir: PathBuf,
    /// Open snapshots as memory maps instead of loading them (light memory mode).
    mapped: bool,
}

impl SnapshotStore {
    /// A store in `dir` (created on the first save).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            mapped: false,
        }
    }

    /// Opens snapshots as memory maps ([`FileIndex::map`]) when `mapped`, instead of loading
    /// them into memory.
    pub fn with_mapped(mut self, mapped: bool) -> Self {
        self.mapped = mapped;
        self
    }

    /// Path of the current snapshot file, as named by the sidecar (a path that does not
    /// exist when there is none).
    pub fn snapshot_path(&self) -> PathBuf {
        let name = self
            .read_sidecar()
            .map(|s| s.file)
            .filter(|f| snapshot_number(f).is_some())
            .unwrap_or_else(|| "names.0.snap".to_owned());
        self.dir.join(name)
    }

    /// True if snapshots are opened as memory maps.
    pub fn is_mapped(&self) -> bool {
        self.mapped
    }

    fn open(&self) -> athrix_core::Result<FileIndex> {
        let path = self.snapshot_path();
        if self.mapped {
            FileIndex::map(&path)
        } else {
            FileIndex::load(&path)
        }
    }

    /// The numbered snapshot files in the store, with their numbers.
    fn numbered_files(&self) -> Vec<(u64, PathBuf)> {
        let Ok(dir) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|e| {
                let n = snapshot_number(e.file_name().to_str()?)?;
                Some((n, e.path()))
            })
            .collect()
    }

    /// Path of the roots sidecar.
    pub fn roots_path(&self) -> PathBuf {
        self.dir.join(ROOTS_FILE)
    }

    /// Loads the snapshot if it exists and is valid, with the roots it covers, provided they
    /// share at least one root with `roots` (an external drive plugged in or removed since it
    /// was saved changes the roots; the caller hides or walks the difference). Missing,
    /// unrelated, corrupt, old-version or unreadable snapshots give `None` (logged).
    pub fn load_overlapping(&self, roots: &[PathBuf]) -> Option<(FileIndex, Vec<PathBuf>)> {
        let saved = self.saved_roots()?;
        if !saved.iter().any(|r| roots.contains(r)) {
            tracing::info!("index snapshot covers other roots; ignoring it");
            return None;
        }
        match self.open() {
            Ok(index) => Some((index, saved)),
            Err(e) => {
                tracing::warn!(error = %e, "cannot load the index snapshot; ignoring it");
                None
            }
        }
    }

    /// The roots of the stored snapshot, from its sidecar (`None` if missing or unusable).
    fn saved_roots(&self) -> Option<Vec<PathBuf>> {
        self.read_sidecar()
            .map(|s| s.roots.into_iter().map(PathBuf::from).collect())
    }

    /// The sidecar, if present and of this version (problems logged).
    fn read_sidecar(&self) -> Option<Sidecar> {
        let sidecar = match fs::read(self.roots_path()) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                tracing::info!(dir = %self.dir.display(), "no index snapshot");
                return None;
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot read the index snapshot roots; ignoring it");
                return None;
            }
        };
        match serde_json::from_slice::<Sidecar>(&sidecar) {
            Ok(s) if s.version == SIDECAR_VERSION => Some(s),
            Ok(s) => {
                tracing::info!(
                    version = s.version,
                    "index snapshot roots file has another version; ignoring the snapshot"
                );
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "index snapshot roots file is corrupt; ignoring it");
                None
            }
        }
    }

    /// Loads the snapshot if it exists, covers exactly `roots` and is valid. Missing, foreign,
    /// corrupt, old-version or unreadable snapshots give `None` (logged).
    pub fn load(&self, roots: &[PathBuf]) -> Option<FileIndex> {
        if root_strings(&self.saved_roots()?) != root_strings(roots) {
            tracing::info!("index snapshot covers other roots; ignoring it");
            return None;
        }
        match self.open() {
            Ok(index) => Some(index),
            Err(e) => {
                tracing::warn!(error = %e, "cannot load the index snapshot; ignoring it");
                None
            }
        }
    }

    /// Saves the live entries of `snapshot` (base and changes since) as the snapshot of
    /// `roots`. Errors are returned for logging only.
    pub fn save(&self, snapshot: &IndexSnapshot, roots: &[PathBuf]) -> Result<(), String> {
        fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        let roots_path = self.roots_path();
        match fs::remove_file(&roots_path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot remove {}: {e}", roots_path.display())),
        }
        let older = self.numbered_files();
        let next = older.iter().map(|(n, _)| n + 1).max().unwrap_or(0);
        let file = format!("names.{next}.snap");
        snapshot
            .save(&self.dir.join(&file))
            .map_err(|e| e.to_string())?;
        let sidecar = Sidecar {
            version: SIDECAR_VERSION,
            file,
            roots: root_strings(roots),
        };
        let json = serde_json::to_vec(&sidecar).map_err(|e| e.to_string())?;
        write_atomic(&roots_path, &json)?;
        // Older snapshots: one still mapped cannot be deleted yet; a later save retries.
        for path in older
            .into_iter()
            .map(|(_, p)| p)
            .chain([self.dir.join(LEGACY_SNAPSHOT_FILE)])
        {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::info!(path = %path.display(), error = %e, "old index snapshot kept for now")
                }
            }
        }
        Ok(())
    }
}

fn root_strings(roots: &[PathBuf]) -> Vec<String> {
    roots
        .iter()
        .map(|r| r.to_string_lossy().into_owned())
        .collect()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let result = fs::write(&tmp, bytes)
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(|e| format!("cannot write {}: {e}", path.display()));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexing::IndexView;
    use athrix_fs_index::{EntryMeta, IndexBuilder};

    fn sample() -> IndexView {
        IndexView::from_index(0, sample_index())
    }

    fn sample_index() -> FileIndex {
        let mut b = IndexBuilder::new();
        let root = b.push(None, "/data", EntryMeta::default());
        b.push(Some(root), "ملف.txt", EntryMeta::default());
        b.finish()
    }

    #[test]
    fn round_trips_for_the_same_roots_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path().join("index"));
        let roots = vec![PathBuf::from("/data")];
        assert!(store.load(&roots).is_none(), "nothing saved yet");
        store.save(&sample(), &roots).unwrap();
        assert_eq!(store.load(&roots).unwrap().len(), 2);
        assert!(store.load(&[PathBuf::from("/other")]).is_none());
        assert!(store.load(&[]).is_none());
    }

    #[test]
    fn overlapping_roots_load_with_the_saved_roots() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path());
        let saved = vec![PathBuf::from("/data"), PathBuf::from("/media/usb")];
        store.save(&sample(), &saved).unwrap();
        // The stick is gone now: same snapshot, its roots returned for the caller to hide.
        let (index, roots) = store.load_overlapping(&[PathBuf::from("/data")]).unwrap();
        assert_eq!((index.len(), roots), (2, saved.clone()));
        assert!(store.load_overlapping(&[PathBuf::from("/other")]).is_none());
        assert!(
            store.load(&[PathBuf::from("/data")]).is_none(),
            "exact load stays exact"
        );
    }

    #[test]
    fn corrupt_or_unpaired_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path());
        let roots = vec![PathBuf::from("/data")];
        store.save(&sample(), &roots).unwrap();
        fs::write(store.snapshot_path(), b"garbage").unwrap();
        assert!(store.load(&roots).is_none());

        store.save(&sample(), &roots).unwrap();
        fs::write(store.roots_path(), b"{not json").unwrap();
        assert!(store.load(&roots).is_none());

        fs::remove_file(store.roots_path()).unwrap();
        assert!(
            store.load(&roots).is_none(),
            "a snapshot without sidecar is ignored"
        );
    }

    #[test]
    fn saves_numbered_files_and_keeps_a_mapped_one_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path()).with_mapped(true);
        let roots = vec![PathBuf::from("/data")];
        fs::write(dir.path().join(LEGACY_SNAPSHOT_FILE), b"old format").unwrap();
        store.save(&sample(), &roots).unwrap();
        assert_eq!(store.snapshot_path(), dir.path().join("names.0.snap"));
        assert!(!dir.path().join(LEGACY_SNAPSHOT_FILE).exists());

        let mapped = store.load(&roots).unwrap();
        assert!(mapped.is_mapped());
        store.save(&sample(), &roots).unwrap();
        assert_eq!(store.snapshot_path(), dir.path().join("names.1.snap"));
        assert_eq!(store.load(&roots).unwrap().len(), 2);
        // On Windows the mapped file survives this save; either way the next one removes it.
        drop(mapped);
        store.save(&sample(), &roots).unwrap();
        let mut left: Vec<_> = store.numbered_files().into_iter().map(|(n, _)| n).collect();
        left.sort_unstable();
        assert_eq!(left, [2]);
    }

    #[test]
    fn version_1_sidecars_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path());
        let roots = vec![PathBuf::from("/data")];
        fs::write(store.roots_path(), br#"{"version":1,"roots":["/data"]}"#).unwrap();
        assert!(store.load(&roots).is_none());
    }
}
