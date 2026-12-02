//! What differs by platform under the socket: its stream types, who may
//! connect, and how a socket file is told from its replacement.
//!
//! Every platform listens on a path. Unix has `AF_UNIX` in std; Windows has
//! had it since Windows 10 1803, which std doesn't expose, so `uds_windows`
//! stands in with the same API.

use std::io;
use std::path::Path;

#[cfg(unix)]
pub(crate) use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
pub(crate) use uds_windows::{UnixListener, UnixStream};

/// One socket file's identity, so a replacement at the same path shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileId {
    /// The filesystem it's on: `st_dev`, or the volume's serial number.
    volume: u64,
    /// The file within it: `st_ino`, or the NTFS file index.
    index: u64,
}

/// Make the socket at `path` readable and writable by this user only: a
/// client can call every tool, writes included.
#[cfg(unix)]
pub(crate) fn restrict_to_user(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// On Windows a socket file takes its ACL from its directory, and the
/// default one ([`socket_path`](crate::socket_path)) is under the user's
/// local app data, which only they (and administrators) can open.
#[cfg(windows)]
pub(crate) fn restrict_to_user(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// The file at `path` now, or `None` when there is none.
#[cfg(unix)]
pub(crate) fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(FileId {
        volume: meta.dev(),
        index: meta.ino(),
    })
}

/// The file at `path` now, or `None` when there is none.
///
/// Read from the file's handle: std's stable metadata has no file index,
/// and its creation time won't do, since NTFS hands a file made under a
/// just-deleted name the old file's creation time ("tunneling"), which is
/// exactly what a notedeck rebinding the socket does. A socket file is a
/// reparse point, opened as itself rather than followed.
#[cfg(windows)]
pub(crate) fn file_id(path: &Path) -> Option<FileId> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid value of
    // the plain-data struct the call fills in.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the call's length, and `info` is a
    // live, writable struct of the type it expects.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    Some(FileId {
        volume: u64::from(info.dwVolumeSerialNumber),
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}
