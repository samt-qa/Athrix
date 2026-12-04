//! The "memory use" setting: fast (default) or light (see `docs/LIGHT-MODE.md`).
//!
//! Saved in `<app_data>/memory-mode.json` as `{"version":1,"mode":"fast"}`. The mode read at
//! start-up is the *active* one for the whole run; a change is saved and applies at the next
//! start (the content index reads its memory budget only when it opens).
//!
//! In light mode:
//! - the name-index snapshot is opened as a memory map ([`athrix_fs_index::FileIndex::map`]),
//!   and every freshly walked index is saved and mapped again (see `indexing.rs`);
//! - content indexing runs one extraction worker, a 16 MB writer budget and at most 8 MB of
//!   text waiting for the indexing thread.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use serde::{Deserialize, Serialize};

use crate::roots::write_atomic;

/// File name of the setting inside the app data folder.
pub const MEMORY_MODE_FILE: &str = "memory-mode.json";

const VERSION: u32 = 1;

/// How Athrix trades memory for speed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MemoryMode {
    /// Indexes held in memory: always instant.
    #[default]
    Fast,
    /// Name index read from its file on demand, small content-indexing budget.
    Light,
}

/// The saved mode and the one this run uses (they differ until the app restarts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryModeStatus {
    /// The saved choice.
    pub mode: MemoryMode,
    /// The mode this run uses.
    pub active: MemoryMode,
}

#[derive(Debug, Serialize, Deserialize)]
struct MemoryModeFile {
    version: u32,
    mode: MemoryMode,
}

/// The persisted setting.
#[derive(Debug, Default)]
pub struct MemoryModeStore {
    inner: Mutex<(Option<PathBuf>, MemoryMode)>,
    active: OnceLock<MemoryMode>,
}

impl MemoryModeStore {
    /// Points the setting at `file`, loads it and fixes the active mode for this run (only the
    /// first call does). A missing, corrupt or other-version file means fast (logged).
    pub fn load_from(&self, file: PathBuf) -> MemoryMode {
        let mode = read(&file);
        *self.lock() = (Some(file), mode);
        *self.active.get_or_init(|| mode)
    }

    /// The mode this run uses (fast before [`MemoryModeStore::load_from`]).
    pub fn active(&self) -> MemoryMode {
        self.active.get().copied().unwrap_or_default()
    }

    /// The saved and active modes.
    pub fn status(&self) -> MemoryModeStatus {
        MemoryModeStatus {
            mode: self.lock().1,
            active: self.active(),
        }
    }

    /// Saves `mode` for the next start. The new value is kept even if writing fails.
    pub fn set(&self, mode: MemoryMode) -> io::Result<()> {
        let mut s = self.lock();
        s.1 = mode;
        match &s.0 {
            Some(file) => {
                let body = MemoryModeFile {
                    version: VERSION,
                    mode,
                };
                write_atomic(
                    file,
                    &serde_json::to_vec_pretty(&body).map_err(io::Error::other)?,
                )
            }
            None => Ok(()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Option<PathBuf>, MemoryMode)> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn read(file: &Path) -> MemoryMode {
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return MemoryMode::default(),
        Err(e) => {
            tracing::warn!(error = %e, "cannot read the memory-mode setting; using fast");
            return MemoryMode::default();
        }
    };
    match serde_json::from_slice::<MemoryModeFile>(&bytes) {
        Ok(f) if f.version == VERSION => f.mode,
        Ok(f) => {
            tracing::info!(
                version = f.version,
                "memory-mode setting of another version; using fast"
            );
            MemoryMode::default()
        }
        Err(e) => {
            tracing::warn!(error = %e, "memory-mode setting is corrupt; using fast");
            MemoryMode::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_for_the_next_start_and_keeps_the_active_mode() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(MEMORY_MODE_FILE);
        let store = MemoryModeStore::default();
        assert_eq!(store.load_from(file.clone()), MemoryMode::Fast);
        store.set(MemoryMode::Light).unwrap();
        assert_eq!(
            store.status(),
            MemoryModeStatus {
                mode: MemoryMode::Light,
                active: MemoryMode::Fast
            }
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(&file).unwrap()).unwrap(),
            serde_json::json!({"version": 1, "mode": "light"})
        );
        let next_run = MemoryModeStore::default();
        assert_eq!(next_run.load_from(file), MemoryMode::Light);
        assert_eq!(next_run.active(), MemoryMode::Light);
    }

    #[test]
    fn bad_files_mean_fast() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(MEMORY_MODE_FILE);
        for body in [
            &b"{oops"[..],
            br#"{"version":9,"mode":"light"}"#,
            br#"{"version":1,"mode":"tiny"}"#,
        ] {
            std::fs::write(&file, body).unwrap();
            assert_eq!(
                MemoryModeStore::default().load_from(file.clone()),
                MemoryMode::Fast
            );
        }
    }
}
