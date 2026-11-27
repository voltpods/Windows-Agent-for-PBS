//! Platform shim (PBS Agent patch, not part of upstream pxar).
//!
//! Upstream pxar uses `std::os::unix::{ffi::OsStrExt, ffi::OsStringExt, fs::FileExt}`
//! unconditionally. On unix we simply re-export those. On Windows we provide
//! traits with the same method names:
//!
//! * `OsStr::as_bytes` returns the WTF-8 encoded bytes (identical to UTF-8 for
//!   every valid Unicode name, which is all the PBS Agent encoder ever feeds in).
//! * `OsStr::from_bytes` validates UTF-8 and never performs unchecked
//!   conversions. Invalid names decode to a fixed replacement name instead of
//!   causing undefined behaviour.
//! * `FileExt::read_at` maps to `seek_read` (positional read).

#[cfg(unix)]
pub use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
pub use std::os::unix::fs::FileExt;

#[cfg(windows)]
mod win {
    use std::ffi::{OsStr, OsString};
    use std::io;

    const INVALID_NAME: &str = "\u{FFFD}invalid-utf8-name";

    pub trait OsStrExt {
        fn as_bytes(&self) -> &[u8];
        fn from_bytes(bytes: &[u8]) -> &Self;
    }

    impl OsStrExt for OsStr {
        fn as_bytes(&self) -> &[u8] {
            self.as_encoded_bytes()
        }

        fn from_bytes(bytes: &[u8]) -> &OsStr {
            match std::str::from_utf8(bytes) {
                Ok(s) => OsStr::new(s),
                Err(_) => OsStr::new(INVALID_NAME),
            }
        }
    }

    pub trait OsStringExt {
        fn from_vec(vec: Vec<u8>) -> Self;
        fn into_vec(self) -> Vec<u8>;
    }

    impl OsStringExt for OsString {
        fn from_vec(vec: Vec<u8>) -> OsString {
            match String::from_utf8(vec) {
                Ok(s) => OsString::from(s),
                Err(err) => OsString::from(String::from_utf8_lossy(err.as_bytes()).into_owned()),
            }
        }

        fn into_vec(self) -> Vec<u8> {
            self.into_encoded_bytes()
        }
    }

    pub trait FileExt {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;

        fn write_at(&self, _buf: &[u8], _offset: u64) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::Unsupported, "write_at not supported"))
        }
    }

    impl FileExt for std::fs::File {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            std::os::windows::fs::FileExt::seek_read(self, buf, offset)
        }

        fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
            std::os::windows::fs::FileExt::seek_write(self, buf, offset)
        }
    }
}

#[cfg(windows)]
pub use win::{FileExt, OsStrExt, OsStringExt};
