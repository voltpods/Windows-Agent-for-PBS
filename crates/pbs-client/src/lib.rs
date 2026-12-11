//! Native Rust client for the Proxmox Backup Server backup protocol.

pub mod backup;
pub mod blob;
pub mod chunker;
mod h2conn;
pub mod http;
pub mod index;
pub mod manifest;
pub mod reader;
pub mod tls;

pub use backup::{ArchiveResult, ArchiveUpload, BackupSession, UploadStats};
pub use http::{PbsClient, ServerParams, fetch_fingerprint};
pub use manifest::Manifest;
pub use reader::ReaderSession;
