//! Light memory mode, stage 4: catching up with the USN journal at start-up instead of
//! walking every root again (see `docs/LIGHT-MODE.md`).
//!
//! Every snapshot is saved with the journal position of each volume it is current at
//! ([`mark`]: taken when the walk starts, so a change made while walking is replayed too;
//! replaying a change twice is harmless). At the next start, [`replay`] reads each volume's
//! journal from there **without Administrator rights**
//! ([`athrix_ntfs::JournalReader`]) and returns the folders under the roots whose children
//! changed; the live index then re-reads just those folders
//! ([`athrix_fs_index::LiveIndex::refresh_folders`]).
//!
//! Anything unusual means "walk as before": a root that is not on a local NTFS volume, no
//! saved position, a journal recreated or wrapped since, or more changes than
//! [`athrix_ntfs::ReplayLimits`] allows.

use std::path::{Path, PathBuf};
use std::time::Instant;

use athrix_ntfs::{JournalReader, ReplayLimits};

use super::snapshot_store::SavedJournal;
use crate::roots::{key_has_prefix, path_key};

/// The volume (`C:`) of a root like `C:\Users`, or `None` for other paths (UNC, relative).
fn volume_of(root: &Path) -> Option<String> {
    let s = root.to_str()?;
    let mut c = s.chars();
    let letter = c.next().filter(char::is_ascii_alphabetic)?;
    (c.next() == Some(':')).then(|| format!("{}:", letter.to_ascii_uppercase()))
}

/// The distinct volumes of `roots`, or `None` if one is not on a drive letter.
fn volumes(roots: &[PathBuf]) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for r in roots {
        let v = volume_of(r)?;
        if !out.contains(&v) {
            out.push(v);
        }
    }
    Some(out)
}

/// The current journal position of every volume of `roots`, or `None` if one has no
/// readable journal (then the snapshot is saved without positions and the next start walks).
pub fn mark(roots: &[PathBuf]) -> Option<Vec<SavedJournal>> {
    if roots.is_empty() {
        return None;
    }
    volumes(roots)?
        .into_iter()
        .map(|v| {
            let info = JournalReader::open(&v).and_then(|j| j.query());
            match info {
                Ok(info) => Some(SavedJournal {
                    volume: v,
                    journal_id: info.journal_id,
                    next_usn: info.next_usn,
                }),
                Err(e) => {
                    tracing::debug!(volume = %v, error = %e, "no USN journal position");
                    None
                }
            }
        })
        .collect()
}

/// What a replay found.
#[derive(Debug)]
pub struct Replayed {
    /// Changed folders under the roots.
    pub folders: Vec<PathBuf>,
    /// The new positions (save them with the next snapshot).
    pub next: Vec<SavedJournal>,
    /// Journal records read.
    pub records: usize,
    /// Changed folders that could not be opened (no access, or deleted since).
    pub unresolved: usize,
}

/// Reads the journals of `roots`' volumes from the `saved` positions. `Err` (a reason, for
/// the log) means: walk instead.
pub fn replay(roots: &[PathBuf], saved: &[SavedJournal]) -> Result<Replayed, String> {
    let volumes = volumes(roots).ok_or("a root is not on a drive letter")?;
    if volumes.is_empty() {
        return Err("no roots".into());
    }
    let keys: Vec<String> = roots.iter().map(|r| path_key(r)).collect();
    let mut out = Replayed {
        folders: Vec::new(),
        next: Vec::new(),
        records: 0,
        unresolved: 0,
    };
    for v in volumes {
        let s = saved
            .iter()
            .find(|s| s.volume == v)
            .ok_or_else(|| format!("no saved journal position for {v}"))?;
        let started = Instant::now();
        let j = JournalReader::open(&v).map_err(|e| e.to_string())?;
        let cursor = athrix_ntfs::JournalCursor {
            journal_id: s.journal_id,
            next_usn: s.next_usn,
        };
        let changed = j
            .changed_folders(&cursor, ReplayLimits::default())
            .map_err(|e| e.to_string())?;
        tracing::info!(
            volume = %v,
            records = changed.records,
            folders = changed.folders.len(),
            unresolved = changed.unresolved,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "USN journal read"
        );
        out.records += changed.records;
        out.unresolved += changed.unresolved;
        out.folders.extend(changed.folders.into_iter().filter(|f| {
            let k = path_key(f);
            keys.iter().any(|r| key_has_prefix(&k, r))
        }));
        out.next.push(SavedJournal {
            volume: v,
            journal_id: changed.next.journal_id,
            next_usn: changed.next.next_usn,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes_of_roots() {
        assert_eq!(volume_of(Path::new(r"c:\Users")), Some("C:".into()));
        assert_eq!(volume_of(Path::new(r"D:\")), Some("D:".into()));
        assert_eq!(volume_of(Path::new(r"\server\share")), None);
        assert_eq!(volume_of(Path::new("data")), None);
        assert_eq!(
            volumes(&[r"C:\a".into(), r"c:\b".into(), r"E:\".into()]),
            Some(vec!["C:".into(), "E:".into()])
        );
        assert_eq!(volumes(&[r"C:\a".into(), "/x".into()]), None);
    }

    /// A file made after the mark shows up as a changed folder, without elevation.
    #[cfg(windows)]
    #[test]
    fn replays_a_change_made_after_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce(dir.path());
        let roots = vec![root.clone()];
        let Some(saved) = mark(&roots) else {
            return; // temp folder not on NTFS
        };
        std::fs::write(root.join("after.txt"), b"x").unwrap();
        let r = replay(&roots, &saved).unwrap();
        assert!(
            r.folders.iter().any(|f| path_key(f) == path_key(&root)),
            "{r:?}"
        );
        assert!(r.next[0].next_usn > saved[0].next_usn);
        // Another journal id means: walk.
        let mut other = saved.clone();
        other[0].journal_id ^= 1;
        assert!(replay(&roots, &other).is_err());
    }

    #[cfg(windows)]
    fn dunce(p: &Path) -> PathBuf {
        let c = std::fs::canonicalize(p).unwrap();
        let s = c.to_string_lossy();
        PathBuf::from(s.strip_prefix(r"\?\").unwrap_or(&s).to_string())
    }
}
