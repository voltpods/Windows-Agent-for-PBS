//! Shared types for the PBS Agent service and tray application.

pub mod config;
pub mod dpapi;
pub mod icon;
pub mod ipc;
pub mod paths;
pub mod schedule;
pub mod state;
pub mod util;
pub mod util_fs;

pub const APP_NAME: &str = "PBS Agent";
pub const SERVICE_NAME: &str = "PBSAgent";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
