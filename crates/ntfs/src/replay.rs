//! Reading the USN journal **without Administrator rights**, to tell which folders changed
//! since a saved [`JournalCursor`] (light memory mode, stage 4 in `docs/LIGHT-MODE.md`).
//!
//! Windows lets any user read the journal through a handle on the volume's root folder with
//! `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`. The records then carry no names, only the file and
//! parent references; the parent references are turned back into folder paths with
//! `OpenFileById`. Folders the user may not open (system folders) are counted and skipped:
//! Athrix cannot index inside them without elevation anyway.

use std::collections::HashSet;
use std::path::PathBuf;

use crate::journal::JournalCursor;
use crate::record::{RecordError, split_output};

/// Upper bounds for one replay; past them a full walk is cheaper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayLimits {
    /// Most journal records to read.
    pub max_records: usize,
    /// Most distinct changed folders to resolve.
    pub max_folders: usize,
}

impl Default for ReplayLimits {
    fn default() -> Self {
        Self {
            max_records: 2_000_000,
            max_folders: 50_000,
        }
    }
}

/// The folders that changed since a cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFolders {
    /// Paths of the folders whose children changed (existing folders only).
    pub folders: Vec<PathBuf>,
    /// Changed folders that could not be opened (no access, or deleted since).
    pub unresolved: usize,
    /// Journal records read.
    pub records: usize,
    /// Where the next replay starts.
    pub next: JournalCursor,
}

/// Adds the parent reference of every record in one read output to `parents`; returns the
/// next USN and the record count.
pub fn parents_in_output(
    buf: &[u8],
    parents: &mut HashSet<u64>,
) -> Result<(i64, usize), RecordError> {
    let (next, records) = split_output(buf)?;
    let mut n = 0;
    for r in records {
        if let Some(r) = r? {
            parents.insert(r.parent_ref);
            n += 1;
        }
    }
    Ok((next as i64, n))
}

/// An unprivileged handle on a volume's journal.
#[derive(Debug)]
pub struct JournalReader {
    inner: imp::Reader,
}

impl JournalReader {
    /// Opens the journal of a local NTFS volume (`"C"`, `"C:"` or `"C:\\"`); no elevation
    /// needed.
    pub fn open(volume: &str) -> crate::Result<Self> {
        Ok(Self {
            inner: imp::Reader::open(volume)?,
        })
    }

    /// The volume name, e.g. `C:`.
    pub fn name(&self) -> &str {
        self.inner.name()
    }

    /// The journal's current state; [`crate::JournalInfo::cursor_at_end`] is the cursor to
    /// save with an index snapshot.
    pub fn query(&self) -> crate::Result<crate::JournalInfo> {
        self.inner.query()
    }

    /// The folders whose children changed after `cursor`, up to the journal end as of now.
    ///
    /// Errors with [`crate::NtfsError::RescanNeeded`] if the cursor cannot be resumed or
    /// `limits` are exceeded.
    pub fn changed_folders(
        &self,
        cursor: &JournalCursor,
        limits: ReplayLimits,
    ) -> crate::Result<ChangedFolders> {
        self.inner.changed_folders(cursor, limits)
    }
}

#[cfg(windows)]
mod imp {
    use std::collections::HashSet;
    use std::io;
    use std::path::PathBuf;

    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_JOURNAL_DELETE_IN_PROGRESS,
        ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE,
    };
    use windows_sys::Win32::System::Ioctl::{
        FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1,
    };

    use super::{ChangedFolders, ReplayLimits, parents_in_output};
    use crate::journal::{JournalCursor, JournalInfo, RescanReason};
    use crate::sys::{self, AlignedBuf, Handle};
    use crate::volume::parse_drive_letter;
    use crate::{NtfsError, Result};

    const DRIVE_UNKNOWN: u32 = 0;
    const DRIVE_NO_ROOT_DIR: u32 = 1;
    const DRIVE_REMOTE: u32 = 4;

    #[derive(Debug)]
    pub(super) struct Reader {
        name: String,
        root: Handle,
    }

    fn code(e: &io::Error) -> Option<u32> {
        e.raw_os_error().map(|c| c as u32)
    }

    impl Reader {
        pub(super) fn open(volume: &str) -> Result<Self> {
            let letter = parse_drive_letter(volume)
                .ok_or_else(|| NtfsError::InvalidVolume(volume.to_string()))?;
            let name = format!("{letter}:");
            let root = format!("{letter}:\\");
            match sys::drive_type(&root) {
                DRIVE_UNKNOWN | DRIVE_NO_ROOT_DIR => {
                    return Err(NtfsError::InvalidVolume(volume.to_string()));
                }
                DRIVE_REMOTE => return Err(NtfsError::NetworkDrive { volume: name }),
                _ => {}
            }
            let fs = sys::filesystem_name(&root).map_err(|source| NtfsError::Io {
                volume: name.clone(),
                op: "GetVolumeInformationW",
                source,
            })?;
            if !fs.eq_ignore_ascii_case("NTFS") {
                return Err(NtfsError::NotNtfs {
                    volume: name,
                    filesystem: fs,
                });
            }
            let root = sys::open_dir(&root).map_err(|e| err(&name, "CreateFileW(X:\\)", e))?;
            Ok(Self { name, root })
        }

        pub(super) fn name(&self) -> &str {
            &self.name
        }

        pub(super) fn query(&self) -> Result<JournalInfo> {
            let mut out = [0u8; 128];
            let n = sys::ioctl::<()>(&self.root, FSCTL_QUERY_USN_JOURNAL, None, &mut out)
                .map_err(|e| err(&self.name, "FSCTL_QUERY_USN_JOURNAL", e))?;
            JournalInfo::parse(&out[..n]).map_err(|source| NtfsError::Parse {
                volume: self.name.clone(),
                source,
            })
        }

        fn rescan(&self, reason: RescanReason) -> NtfsError {
            NtfsError::RescanNeeded {
                volume: self.name.clone(),
                reason,
            }
        }

        pub(super) fn changed_folders(
            &self,
            cursor: &JournalCursor,
            limits: ReplayLimits,
        ) -> Result<ChangedFolders> {
            let info = self.query()?;
            info.check(cursor).map_err(|r| self.rescan(r))?;
            let mut buf = AlignedBuf::new(1 << 20);
            let mut parents = HashSet::new();
            let mut next = cursor.next_usn;
            let mut records = 0usize;
            while next < info.next_usn {
                let input = READ_USN_JOURNAL_DATA_V1 {
                    StartUsn: next,
                    ReasonMask: u32::MAX,
                    ReturnOnlyOnClose: 0,
                    Timeout: 0,
                    BytesToWaitFor: 0,
                    UsnJournalID: cursor.journal_id,
                    MinMajorVersion: 2,
                    MaxMajorVersion: 2,
                };
                let n = sys::ioctl(
                    &self.root,
                    FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                    Some(&input),
                    buf.bytes_mut(),
                )
                .map_err(|e| match code(&e) {
                    Some(ERROR_JOURNAL_ENTRY_DELETED) => self.rescan(RescanReason::JournalWrapped),
                    Some(ERROR_INVALID_PARAMETER) => self.rescan(RescanReason::CursorRejected),
                    _ => err(&self.name, "FSCTL_READ_UNPRIVILEGED_USN_JOURNAL", e),
                })?;
                let (after, count) =
                    parents_in_output(&buf.bytes()[..n], &mut parents).map_err(|source| {
                        NtfsError::Parse {
                            volume: self.name.clone(),
                            source,
                        }
                    })?;
                records += count;
                if records > limits.max_records || parents.len() > limits.max_folders {
                    return Err(self.rescan(RescanReason::TooManyChanges));
                }
                let progressed = after > next;
                next = next.max(after);
                if count == 0 || !progressed {
                    break;
                }
            }
            let mut folders = Vec::with_capacity(parents.len());
            let mut unresolved = 0;
            for frn in parents {
                match sys::path_by_id(&self.root, frn) {
                    Ok(p) => folders.push(PathBuf::from(p)),
                    Err(_) => unresolved += 1,
                }
            }
            folders.sort();
            Ok(ChangedFolders {
                folders,
                unresolved,
                records,
                next: JournalCursor {
                    journal_id: cursor.journal_id,
                    next_usn: next,
                },
            })
        }
    }

    fn err(volume: &str, op: &'static str, e: io::Error) -> NtfsError {
        match code(&e) {
            Some(ERROR_ACCESS_DENIED) => NtfsError::AccessDenied {
                volume: volume.to_string(),
                elevated: sys::is_elevated().unwrap_or(false),
            },
            Some(ERROR_JOURNAL_NOT_ACTIVE | ERROR_JOURNAL_DELETE_IN_PROGRESS) => {
                NtfsError::JournalInactive {
                    volume: volume.to_string(),
                }
            }
            _ => NtfsError::Io {
                volume: volume.to_string(),
                op,
                source: e,
            },
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{ChangedFolders, ReplayLimits};
    use crate::journal::{JournalCursor, JournalInfo};
    use crate::{NtfsError, Result};

    #[derive(Debug)]
    pub(super) struct Reader {
        never: std::convert::Infallible,
    }

    impl Reader {
        pub(super) fn open(_volume: &str) -> Result<Self> {
            Err(NtfsError::Unsupported)
        }
        pub(super) fn name(&self) -> &str {
            match self.never {}
        }
        pub(super) fn query(&self) -> Result<JournalInfo> {
            match self.never {}
        }
        pub(super) fn changed_folders(
            &self,
            _cursor: &JournalCursor,
            _limits: ReplayLimits,
        ) -> Result<ChangedFolders> {
            match self.never {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::build::{output, v2};

    #[test]
    fn collects_distinct_parents() {
        let buf = output(
            900,
            &[
                v2(10, 5, 1, 0, 0x10, ""),
                v2(11, 5, 2, 0, 0, ""),
                v2(12, 10, 3, 0, 0, ""),
            ],
        );
        let mut parents = HashSet::new();
        let (next, n) = parents_in_output(&buf, &mut parents).unwrap();
        assert_eq!((next, n), (900, 3));
        assert_eq!(parents, HashSet::from([5, 10]));
    }

    /// Works without elevation: a file created now shows up as a change in its folder.
    #[cfg(windows)]
    #[test]
    fn sees_a_new_file_without_elevation() {
        let dir = tempfile_dir();
        let drive = &dir.to_string_lossy()[..2];
        let Ok(j) = JournalReader::open(drive) else {
            return; // not NTFS here
        };
        let Ok(info) = j.query() else { return };
        std::fs::write(dir.join("new.txt"), b"x").unwrap();
        let changed = j
            .changed_folders(&info.cursor_at_end(), ReplayLimits::default())
            .unwrap();
        let want = std::fs::canonicalize(&dir).unwrap();
        let want = want
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_lowercase();
        assert!(
            changed
                .folders
                .iter()
                .any(|f| f.to_string_lossy().to_lowercase() == want),
            "{changed:?}"
        );
        assert!(changed.next.next_usn > info.next_usn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    fn tempfile_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("athrix-replay-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
