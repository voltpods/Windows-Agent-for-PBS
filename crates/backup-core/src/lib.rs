//! Backup engine: VSS, file walking, pxar encoding and upload orchestration.

pub mod catalog;
pub mod encode;
pub mod exclude;
pub mod job;
pub mod ntfile;
pub mod restore;
pub mod vss;
pub mod win;
pub mod winmeta;

pub use job::{BACKUP_TYPE, JobOutcome, run_backup};
