//! Well-known file system locations.

use std::path::PathBuf;

/// `%ProgramData%\PBSAgent` (falls back to `C:\ProgramData\PBSAgent`).
pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("PBS_AGENT_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("PBSAgent")
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.toml")
}

pub fn state_path() -> PathBuf {
    data_dir().join("state.json")
}

pub fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

/// Daily rolling log files are named `agent.YYYY-MM-DD.log`.
pub const LOG_FILE_PREFIX: &str = "agent";
pub const LOG_FILE_SUFFIX: &str = "log";

/// Log files, newest first.
pub fn log_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(logs_dir())
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    name.starts_with(&format!("{LOG_FILE_PREFIX}.")) && name.ends_with(&format!(".{LOG_FILE_SUFFIX}"))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files.reverse();
    files
}
