//! Windows file metadata that pxar has no native slot for: security
//! descriptors, NTFS attributes, creation time, alternate data streams and
//! reparse data (symlinks and junctions).
//!
//! Everything is stored as pxar extended attributes, using the names and
//! layouts of the ntfs-3g driver (`system.ntfs_acl`, `system.ntfs_attrib`,
//! `system.ntfs_crtime`, `system.ntfs_reparse_data`, and `user.<stream>` for
//! alternate data streams, as with `streams_interface=xattr`). A Linux restore
//! onto an ntfs-3g mount can therefore write them back as real NTFS metadata.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_HANDLE_EOF, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, HANDLE};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, GetKernelObjectSecurity, GetSecurityDescriptorLength,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileStreamInfo, GetFileInformationByHandleEx, READ_CONTROL,
};
use windows::Win32::System::IO::DeviceIoControl;

pub const XATTR_ACL: &str = "system.ntfs_acl";
pub const XATTR_ATTRIB: &str = "system.ntfs_attrib";
pub const XATTR_CRTIME: &str = "system.ntfs_crtime";
pub const XATTR_REPARSE: &str = "system.ntfs_reparse_data";
pub const XATTR_STREAM_PREFIX: &str = "user.";

pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
pub const IO_REPARSE_TAG_LX_SYMLINK: u32 = 0xA000_001D;
const SYMLINK_FLAG_RELATIVE: u32 = 1;

pub const FILE_ATTRIBUTE_PINNED: u32 = 0x0008_0000;
pub const FILE_ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;

const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;

/// Largest xattr value pxar accepts once the name is accounted for
/// (`MAX_XATTR_LEN` = 255 + 64 KiB covers name, NUL and value).
pub fn max_xattr_value(name: &str) -> usize {
    (255 + 64 * 1024usize).saturating_sub(name.len() + 1)
}

/// Open `path` itself (reparse points are not followed) for reading its
/// security descriptor, attributes and streams. Works for directories.
pub fn open_meta(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .access_mode((READ_CONTROL | FILE_READ_ATTRIBUTES).0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
}

fn handle(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

/// Self-relative security descriptor (owner, group, DACL; no SACL) of an open
/// handle. The handle needs READ_CONTROL.
pub fn security_descriptor(file: &File) -> std::io::Result<Vec<u8>> {
    let info = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut buf = vec![0u8; 512];
    loop {
        let mut needed = 0u32;
        let res = unsafe {
            GetKernelObjectSecurity(
                handle(file),
                info.0,
                Some(PSECURITY_DESCRIPTOR(buf.as_mut_ptr() as *mut _)),
                buf.len() as u32,
                &mut needed,
            )
        };
        match res {
            Ok(()) => {
                let len = unsafe { GetSecurityDescriptorLength(PSECURITY_DESCRIPTOR(buf.as_mut_ptr() as *mut _)) };
                buf.truncate((len as usize).min(buf.len()));
                return Ok(buf);
            }
            Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && (needed as usize) > buf.len() => {
                buf.resize(needed as usize, 0);
            }
            Err(err) => return Err(std::io::Error::other(err)),
        }
    }
}

/// Alternate data streams of an open handle: `(name, size)`, without the
/// unnamed main stream and without the `:$DATA` suffix.
pub fn streams(file: &File) -> std::io::Result<Vec<(String, u64)>> {
    let mut buf = vec![0u64; 512]; // 4 KiB, 8-byte aligned
    loop {
        let res = unsafe {
            GetFileInformationByHandleEx(handle(file), FileStreamInfo, buf.as_mut_ptr() as *mut _, (buf.len() * 8) as u32)
        };
        match res {
            Ok(()) => break,
            Err(err) if err.code() == ERROR_HANDLE_EOF.to_hresult() => return Ok(Vec::new()),
            Err(err) if err.code() == ERROR_MORE_DATA.to_hresult() && buf.len() < 1 << 20 => {
                let n = buf.len() * 4;
                buf.resize(n, 0);
            }
            Err(err) => return Err(std::io::Error::other(err)),
        }
    }
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf.len() * 8) };
    Ok(parse_stream_info(bytes))
}

/// Parse a `FILE_STREAM_INFO` chain.
fn parse_stream_info(bytes: &[u8]) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 24 <= bytes.len() {
        let next = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let name_len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let size = i64::from_le_bytes(bytes[pos + 8..pos + 16].try_into().unwrap()).max(0) as u64;
        let name_start = pos + 24;
        if name_start + name_len > bytes.len() {
            break;
        }
        let wide: Vec<u16> =
            bytes[name_start..name_start + name_len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let full = String::from_utf16_lossy(&wide);
        // ":name:$DATA"; the main stream is "::$DATA".
        if let Some(name) = full.strip_prefix(':').and_then(|s| s.strip_suffix(":$DATA")) {
            if !name.is_empty() {
                out.push((name.to_string(), size));
            }
        }
        if next == 0 {
            break;
        }
        pos += next;
    }
    out
}

/// `path:stream`.
pub fn stream_path(path: &Path, stream: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(":");
    s.push(stream);
    PathBuf::from(s)
}

/// Read a whole alternate data stream, failing if it is larger than `max`.
pub fn read_stream(path: &Path, stream: &str, max: usize) -> std::io::Result<Vec<u8>> {
    let mut f = crate::win::open_for_backup(&stream_path(path, stream))?;
    let mut data = Vec::new();
    (&mut f).take(max as u64 + 1).read_to_end(&mut data)?;
    if data.len() > max {
        return Err(std::io::Error::other(format!("larger than {max} bytes")));
    }
    Ok(data)
}

/// Raw `REPARSE_DATA_BUFFER` of an open reparse point (opened with
/// FILE_FLAG_OPEN_REPARSE_POINT, e.g. via [`open_meta`]).
pub fn reparse_data(file: &File) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE];
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle(file),
            FSCTL_GET_REPARSE_POINT,
            None,
            0,
            Some(buf.as_mut_ptr() as *mut _),
            buf.len() as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(std::io::Error::other)?;
    buf.truncate(returned as usize);
    Ok(buf)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkKind {
    Symlink { relative: bool },
    Junction,
    Wsl,
}

/// Target of a symlink-like reparse point, with `/` separators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkTarget {
    pub kind: LinkKind,
    pub target: String,
}

/// Decode the target of a symlink, junction or WSL symlink from raw reparse data.
pub fn parse_link(data: &[u8]) -> Option<LinkTarget> {
    if data.len() < 8 {
        return None;
    }
    let tag = u32::from_le_bytes(data[0..4].try_into().unwrap());
    let len = u16::from_le_bytes([data[4], data[5]]) as usize;
    let body = data.get(8..8 + len)?;
    let u16_at = |o: usize| body.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
    let wide = |buf: &[u8], off: usize, len: usize| -> Option<String> {
        let b = buf.get(off..off + len)?;
        let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        Some(OsString::from_wide(&w).to_string_lossy().into_owned())
    };
    let pick = |path_buf: &[u8]| -> Option<String> {
        let (sub_off, sub_len, print_off, print_len) = (u16_at(0)?, u16_at(2)?, u16_at(4)?, u16_at(6)?);
        let print = wide(path_buf, print_off, print_len)?;
        if !print.is_empty() {
            return Some(print);
        }
        let sub = wide(path_buf, sub_off, sub_len)?;
        Some(sub.strip_prefix(r"\??\").map(str::to_string).unwrap_or(sub))
    };
    let (kind, target) = match tag {
        IO_REPARSE_TAG_SYMLINK => {
            let flags = u32::from_le_bytes(body.get(8..12)?.try_into().ok()?);
            let t = pick(body.get(12..)?)?;
            (LinkKind::Symlink { relative: flags & SYMLINK_FLAG_RELATIVE != 0 }, t)
        }
        IO_REPARSE_TAG_MOUNT_POINT => (LinkKind::Junction, pick(body.get(8..)?)?),
        IO_REPARSE_TAG_LX_SYMLINK => {
            // u32 version (2), then the UTF-8 target.
            let t = String::from_utf8_lossy(body.get(4..)?).into_owned();
            return Some(LinkTarget { kind: LinkKind::Wsl, target: t });
        }
        _ => return None,
    };
    if target.is_empty() {
        return None;
    }
    Some(LinkTarget { kind, target: target.replace('\\', "/") })
}

/// Ask the cloud sync engine to free the local copy again, like Explorer's
/// "Free up space": clear "pinned", set "unpinned".
pub fn set_unpinned(path: &Path) -> std::io::Result<()> {
    use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, GetFileAttributesW, SetFileAttributesW};
    use windows::core::HSTRING;
    let p = HSTRING::from(path.as_os_str());
    unsafe {
        let attrs = GetFileAttributesW(&p);
        if attrs == u32::MAX {
            return Err(std::io::Error::last_os_error());
        }
        let new = (attrs & !FILE_ATTRIBUTE_PINNED) | FILE_ATTRIBUTE_UNPINNED;
        SetFileAttributesW(&p, FILE_FLAGS_AND_ATTRIBUTES(new)).map_err(std::io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reparse_buf(tag: u32, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&tag.to_le_bytes());
        v.extend_from_slice(&(body.len() as u16).to_le_bytes());
        v.extend_from_slice(&[0, 0]);
        v.extend_from_slice(body);
        v
    }

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect()
    }

    fn link_body(sub: &str, print: &str, flags: Option<u32>) -> Vec<u8> {
        let (s, p) = (utf16(sub), utf16(print));
        let mut b = Vec::new();
        for v in [0, s.len(), s.len(), p.len()] {
            b.extend_from_slice(&(v as u16).to_le_bytes());
        }
        if let Some(f) = flags {
            b.extend_from_slice(&f.to_le_bytes());
        }
        b.extend_from_slice(&s);
        b.extend_from_slice(&p);
        b
    }

    #[test]
    fn parse_symlinks_and_junctions() {
        let rel = reparse_buf(IO_REPARSE_TAG_SYMLINK, &link_body(r"..\docs", r"..\docs", Some(1)));
        assert_eq!(
            parse_link(&rel),
            Some(LinkTarget { kind: LinkKind::Symlink { relative: true }, target: "../docs".into() })
        );
        let junction = reparse_buf(IO_REPARSE_TAG_MOUNT_POINT, &link_body(r"\??\C:\Users\Matt\Documents", "", None));
        assert_eq!(parse_link(&junction), Some(LinkTarget { kind: LinkKind::Junction, target: "C:/Users/Matt/Documents".into() }));
        let mut wsl = 2u32.to_le_bytes().to_vec();
        wsl.extend_from_slice(b"/usr/bin");
        assert_eq!(parse_link(&reparse_buf(IO_REPARSE_TAG_LX_SYMLINK, &wsl)).unwrap().target, "/usr/bin");
        assert_eq!(parse_link(&reparse_buf(0x8000_001B, b"xxxx")), None);
        assert_eq!(parse_link(&[1, 2]), None);
    }

    #[test]
    fn parse_streams() {
        let mut bytes = Vec::new();
        for (i, (name, size)) in [("::$DATA", 5i64), (":Zone.Identifier:$DATA", 26)].iter().enumerate() {
            let n = utf16(name);
            let entry_len = (24 + n.len() + 7) & !7;
            let next = if i == 0 { entry_len as u32 } else { 0 };
            let start = bytes.len();
            bytes.extend_from_slice(&next.to_le_bytes());
            bytes.extend_from_slice(&(n.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&size.to_le_bytes());
            bytes.extend_from_slice(&size.to_le_bytes());
            bytes.extend_from_slice(&n);
            bytes.resize(start + entry_len, 0);
        }
        assert_eq!(parse_stream_info(&bytes), vec![("Zone.Identifier".to_string(), 26)]);
    }
}
