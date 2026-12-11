//! Windows helpers: privileges, file opening, long paths.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_BACKUP_NAME, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x40000;
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x400000;

pub const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;
pub const IO_REPARSE_TAG_AF_UNIX: u32 = 0x8000_0023;
pub const IO_REPARSE_TAG_LX_FIFO: u32 = 0x8000_0024;
pub const IO_REPARSE_TAG_LX_CHR: u32 = 0x8000_0025;
pub const IO_REPARSE_TAG_LX_BLK: u32 = 0x8000_0026;

/// Reparse points that aren't files with data: app execution aliases
/// (`AppData\Local\Microsoft\WindowsApps\*.exe`), AF_UNIX sockets and WSL
/// device/FIFO entries. Opening them fails with ERROR_CANT_ACCESS_FILE (1920).
/// Other tags (dedup, OneDrive, WOF compression) read like normal files.
pub fn is_special_reparse_tag(tag: u32) -> bool {
    matches!(
        tag,
        IO_REPARSE_TAG_APPEXECLINK
            | IO_REPARSE_TAG_AF_UNIX
            | IO_REPARSE_TAG_LX_FIFO
            | IO_REPARSE_TAG_LX_CHR
            | IO_REPARSE_TAG_LX_BLK
    )
}

/// Reparse tag of `path` itself (the reparse point is not followed).
pub fn reparse_tag(path: &Path) -> std::io::Result<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FileAttributeTagInfo,
        GetFileInformationByHandleEx,
    };

    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)?;
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileAttributeTagInfo,
            &mut info as *mut _ as *mut _,
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(std::io::Error::other)?;
    Ok(info.ReparseTag)
}

/// Enable SeBackupPrivilege so files can be read regardless of their ACLs
/// (only works for administrators / SYSTEM). Returns whether it is enabled.
pub fn enable_backup_privilege() -> bool {
    enable_privilege(SE_BACKUP_NAME)
}

/// Enable SeRestorePrivilege so files can be written regardless of their ACLs
/// and given any owner (administrators / SYSTEM). Returns whether it is enabled.
pub fn enable_restore_privilege() -> bool {
    enable_privilege(windows::Win32::Security::SE_RESTORE_NAME)
}

/// Enable SeTakeOwnershipPrivilege (administrators / SYSTEM).
pub fn enable_take_ownership_privilege() -> bool {
    enable_privilege(windows::Win32::Security::SE_TAKE_OWNERSHIP_NAME)
}

fn enable_privilege(name: windows::core::PCWSTR) -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut luid = LUID::default();
        let ok = LookupPrivilegeValueW(None, name, &mut luid).is_ok() && {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
            };
            AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None).is_ok()
                && windows::Win32::Foundation::GetLastError().0 == 0
        };
        let _ = CloseHandle(token);
        ok
    }
}

/// Open a file for reading with backup semantics and permissive sharing.
pub fn open_for_backup(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_SEQUENTIAL_SCAN).0)
        .open(path)
}

/// Prefix an absolute drive path with `\\?\` to lift the MAX_PATH limit.
pub fn long_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s.starts_with(r"\\?\") {
        path.to_path_buf()
    } else if let Some(unc) = s.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{unc}"))
    } else {
        PathBuf::from(format!(r"\\?\{s}"))
    }
}

/// Whether the current process runs elevated / as SYSTEM.
pub fn is_elevated() -> bool {
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TokenElevation};
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_tags() {
        assert!(is_special_reparse_tag(IO_REPARSE_TAG_APPEXECLINK));
        assert!(is_special_reparse_tag(IO_REPARSE_TAG_AF_UNIX));
        assert!(!is_special_reparse_tag(0x8000_0013)); // dedup: has data, keep it
        assert!(!is_special_reparse_tag(0xA000_000C)); // symlink: handled separately
    }

    /// Uses a real app execution alias when the machine has one (most Windows 11 installs do).
    #[test]
    fn app_execution_alias_is_special() {
        let Some(local) = std::env::var_os("LOCALAPPDATA") else { return };
        let dir = Path::new(&local).join(r"Microsoft\WindowsApps");
        let Ok(entries) = std::fs::read_dir(&dir) else { return };
        let alias = entries.filter_map(|e| e.ok()).find(|e| {
            use std::os::windows::fs::MetadataExt;
            e.file_name().to_string_lossy().ends_with(".exe")
                && e.metadata().is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        });
        let Some(alias) = alias else { return };
        let tag = reparse_tag(&alias.path()).unwrap();
        assert_eq!(tag, IO_REPARSE_TAG_APPEXECLINK, "{}", alias.path().display());
    }
}
