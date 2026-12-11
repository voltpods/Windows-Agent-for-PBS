//! Opening files relative to a directory handle (`NtCreateFile` with a
//! `RootDirectory`), for the restore.
//!
//! The restore runs as SYSTEM with SeRestorePrivilege, so it must never be
//! redirected by a link someone plants while it runs. Opening each item by
//! name *inside an open folder handle*, never by full path, means a folder
//! that was checked stays the folder that is written to: renaming it or
//! swapping a junction in at its old path changes nothing for us. Folders are
//! also held open without FILE_SHARE_DELETE, so they can't be renamed while we
//! are inside.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FILE_INFO_BY_HANDLE_CLASS, FILE_NAME_NORMALIZED, FileBasicInfo, GETFINALPATHNAMEBYHANDLE_FLAGS,
    GetFileInformationByHandle, GetFinalPathNameByHandleW, SetFileInformationByHandle, VOLUME_NAME_DOS,
};

// Access rights.
pub const FILE_LIST_DIRECTORY: u32 = 0x0001;
pub const FILE_WRITE_DATA: u32 = 0x0002; // FILE_ADD_FILE on a directory
pub const FILE_APPEND_DATA: u32 = 0x0004; // FILE_ADD_SUBDIRECTORY on a directory
pub const FILE_WRITE_EA: u32 = 0x0010;
pub const FILE_TRAVERSE: u32 = 0x0020;
pub const FILE_READ_ATTRIBUTES: u32 = 0x0080;
pub const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
pub const DELETE: u32 = 0x0001_0000;
pub const READ_CONTROL: u32 = 0x0002_0000;
pub const WRITE_DAC: u32 = 0x0004_0000;
pub const WRITE_OWNER: u32 = 0x0008_0000;
pub const SYNCHRONIZE: u32 = 0x0010_0000;
/// Writing a file's data, attributes and extended attributes.
pub const FILE_WRITE: u32 =
    FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;
/// Working inside a directory: list it and create items in it.
pub const DIR_ACCESS: u32 = FILE_LIST_DIRECTORY
    | FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_TRAVERSE
    | FILE_READ_ATTRIBUTES
    | READ_CONTROL
    | SYNCHRONIZE;

// Share modes.
pub const SHARE_READ: u32 = 0x1;
pub const SHARE_WRITE: u32 = 0x2;
pub const SHARE_DELETE: u32 = 0x4;
pub const SHARE_ALL: u32 = SHARE_READ | SHARE_WRITE | SHARE_DELETE;

// Create dispositions.
pub const FILE_OPEN: u32 = 1;
pub const FILE_CREATE: u32 = 2;
pub const FILE_OPEN_IF: u32 = 3;
pub const FILE_OVERWRITE_IF: u32 = 5;

// Create options.
pub const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
pub const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
const FILE_OPEN_FOR_BACKUP_INTENT: u32 = 0x0000_4000;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

pub const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

const OBJ_CASE_INSENSITIVE: u32 = 0x40;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: *mut c_void,
    object_name: *const UnicodeString,
    attributes: u32,
    security_descriptor: *mut c_void,
    security_quality_of_service: *mut c_void,
}

#[repr(C)]
struct IoStatusBlock {
    status: usize,
    information: usize,
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtCreateFile(
        file_handle: *mut *mut c_void,
        desired_access: u32,
        object_attributes: *const ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *const c_void,
        ea_length: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}

/// Open or create `name` inside the directory (or, for a stream name like
/// `:Zone.Identifier`, the file) `root`. Never follows a reparse point at
/// `name`: a link is opened as itself. An empty `name` opens `root` again with
/// other access (like `ReOpenFile`). `options` adds `FILE_DIRECTORY_FILE` or
/// `FILE_NON_DIRECTORY_FILE`.
pub fn open_at(root: &File, name: &str, access: u32, share: u32, disposition: u32, options: u32) -> io::Result<File> {
    let wide: Vec<u16> = name.encode_utf16().collect();
    let bytes = u16::try_from(wide.len() * 2).map_err(|_| io::Error::other("name too long"))?;
    let uname = UnicodeString { length: bytes, maximum_length: bytes, buffer: wide.as_ptr() };
    let attrs = ObjectAttributes {
        length: std::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: root.as_raw_handle() as *mut c_void,
        object_name: &uname,
        attributes: OBJ_CASE_INSENSITIVE,
        security_descriptor: std::ptr::null_mut(),
        security_quality_of_service: std::ptr::null_mut(),
    };
    let mut handle: *mut c_void = std::ptr::null_mut();
    let mut iosb = IoStatusBlock { status: 0, information: 0 };
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access | SYNCHRONIZE,
            &attrs,
            &mut iosb,
            std::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            share,
            disposition,
            options | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    if status < 0 {
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
}

/// The same file or directory, opened again with `access`.
pub fn reopen(file: &File, access: u32, share: u32) -> io::Result<File> {
    open_at(file, "", access, share, FILE_OPEN, 0)
}

fn handle(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

pub struct Info {
    pub attributes: u32,
    pub links: u32,
}

pub fn info(file: &File) -> io::Result<Info> {
    let mut i = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(handle(file), &mut i) }.map_err(io::Error::other)?;
    Ok(Info { attributes: i.dwFileAttributes, links: i.nNumberOfLinks })
}

/// Set file attributes (times left alone). `0` would mean "unchanged", so an
/// empty set becomes FILE_ATTRIBUTE_NORMAL.
pub fn set_attributes(file: &File, attributes: u32) -> io::Result<()> {
    let info = FILE_BASIC_INFO {
        FileAttributes: if attributes == 0 { FILE_ATTRIBUTE_NORMAL } else { attributes },
        ..Default::default()
    };
    unsafe {
        SetFileInformationByHandle(
            handle(file),
            FileBasicInfo,
            &info as *const _ as *const c_void,
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    }
    .map_err(io::Error::other)
}

/// Delete the item `file` refers to (a file, a link, or an empty folder). The
/// handle needs DELETE access. The name is freed right away where the file
/// system supports POSIX delete semantics, so it can be created again at once.
pub fn delete(file: &File) -> io::Result<()> {
    const FILE_DISPOSITION_INFO_EX: FILE_INFO_BY_HANDLE_CLASS = FILE_INFO_BY_HANDLE_CLASS(21);
    const FILE_DISPOSITION_INFO: FILE_INFO_BY_HANDLE_CLASS = FILE_INFO_BY_HANDLE_CLASS(4);
    // DELETE | POSIX_SEMANTICS | IGNORE_READONLY_ATTRIBUTE
    let ex: u32 = 0x1 | 0x2 | 0x10;
    let res = unsafe {
        SetFileInformationByHandle(handle(file), FILE_DISPOSITION_INFO_EX, &ex as *const u32 as *const c_void, 4)
    };
    if res.is_ok() {
        return Ok(());
    }
    let plain: u8 = 1; // FILE_DISPOSITION_INFO { DeleteFile: TRUE }
    unsafe { SetFileInformationByHandle(handle(file), FILE_DISPOSITION_INFO, &plain as *const u8 as *const c_void, 1) }
        .map_err(io::Error::other)
}

/// Where an open handle really is, as a `\\?\` path.
pub fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 1024];
    loop {
        let n = unsafe { GetFinalPathNameByHandleW(handle(file), &mut buf, GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0)) }
            as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n < buf.len() {
            return Ok(PathBuf::from(String::from_utf16_lossy(&buf[..n])));
        }
        buf.resize(n + 1, 0);
    }
}

/// Whether two `\\?\` paths name the same place (case-insensitive, trailing
/// separators ignored).
pub fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches('\\').to_lowercase();
    norm(a) == norm(b)
}
