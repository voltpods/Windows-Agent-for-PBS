//! Agent configuration (`C:\ProgramData\PBSAgent\config.toml`).

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::schedule::Schedule;
use crate::util::{hostname, sanitize_name};

/// Agent configuration.
///
/// There is deliberately no retention/prune setting: agents never delete
/// snapshots. Retention is a PBS prune job on the datastore. (Old config
/// files with a `[retention]` table still load; serde ignores the table.)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub backup: BackupConfig,
    pub schedule: Schedule,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ServerConfig {
    /// Host name or IP address of the Proxmox Backup Server.
    pub host: String,
    pub port: u16,
    /// Datastore name.
    pub datastore: String,
    /// Optional namespace inside the datastore (e.g. `windows/desktops`).
    pub namespace: String,
    /// API token id, e.g. `backup@pbs!winagent`.
    pub auth_id: String,
    /// DPAPI-protected token secret (hex). Never sent to the tray app.
    pub secret_enc: String,
    /// Pinned SHA-256 certificate fingerprint (`aa:bb:...`). Empty = use system trust store.
    pub fingerprint: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 8007,
            datastore: String::new(),
            namespace: String::new(),
            auth_id: String::new(),
            secret_enc: String::new(),
            fingerprint: String::new(),
        }
    }
}

impl ServerConfig {
    pub fn has_secret(&self) -> bool {
        !self.secret_enc.is_empty()
    }

    pub fn secret(&self) -> Result<String> {
        crate::dpapi::unprotect_string(&self.secret_enc).context("unable to decrypt API token secret")
    }

    pub fn set_secret(&mut self, secret: &str) -> Result<()> {
        self.secret_enc = crate::dpapi::protect_string(secret)?;
        Ok(())
    }

    pub fn is_configured(&self) -> bool {
        !self.host.is_empty() && !self.datastore.is_empty() && !self.auth_id.is_empty() && self.has_secret()
    }

    /// Clean up values people commonly paste from the PBS web UI:
    /// `https://host:8007/`, the ACL path `/datastore/NAME`, `/` around namespaces.
    pub fn normalize(&mut self) {
        self.host = normalize_host(&self.host);
        self.datastore = normalize_datastore(&self.datastore);
        self.namespace = self.namespace.trim().trim_matches('/').to_string();
        self.auth_id = self.auth_id.trim().to_string();
        self.fingerprint = self.fingerprint.trim().to_string();
    }
}

/// `https://pbs.lan:8007/` -> `pbs.lan` (the port lives in its own field).
pub fn normalize_host(host: &str) -> String {
    let h = host.trim();
    let h = h.strip_prefix("https://").or_else(|| h.strip_prefix("http://")).unwrap_or(h);
    let h = h.split('/').next().unwrap_or("");
    // Strip a trailing :port, but leave bare IPv6 addresses alone.
    match h.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) && !name.contains(':') => name.to_string(),
        _ => h.to_string(),
    }
}

/// `/datastore/BackupStore` (the ACL path) or `BackupStore/` -> `BackupStore`.
pub fn normalize_datastore(store: &str) -> String {
    let s = store.trim().trim_matches('/');
    s.strip_prefix("datastore/").unwrap_or(s).trim_matches('/').to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BackupConfig {
    /// PBS backup id (group name). Empty = lower-case computer name.
    pub backup_id: String,
    /// Folders to back up. Each becomes one `.pxar.didx` archive.
    pub sources: Vec<Source>,
    /// Glob patterns (matched against the full Windows path, case-insensitive) to skip.
    pub exclude: Vec<String>,
    /// Apply the built-in Windows exclusion list (page file, temp folders, ...).
    pub default_excludes: bool,
    /// Use a VSS snapshot for a consistent point-in-time copy (needs admin / SYSTEM).
    pub use_vss: bool,
    /// Upload chunks in parallel (HTTP/2 streams in flight).
    pub upload_concurrency: usize,
    /// Store each file's security descriptor (owner, group, DACL) as `system.ntfs_acl`.
    pub preserve_acls: bool,
    /// Store alternate data streams (up to 64 KiB each) as `user.<stream>` xattrs.
    pub preserve_streams: bool,
    /// Store symlinks and junctions as links (never followed). Off = skip them.
    pub store_symlinks: bool,
    /// Read cloud "online-only" files (OneDrive etc.) from the live folder,
    /// which downloads them, then free the local copy again. Off = skip them.
    pub download_online_only: bool,
    /// Per-run cap on online-only data downloaded, in MiB.
    pub online_only_limit_mb: u64,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            backup_id: String::new(),
            sources: Vec::new(),
            exclude: Vec::new(),
            default_excludes: true,
            use_vss: true,
            upload_concurrency: 8,
            preserve_acls: true,
            preserve_streams: true,
            store_symlinks: true,
            download_online_only: false,
            online_only_limit_mb: 10 * 1024,
        }
    }
}

impl BackupConfig {
    pub fn effective_backup_id(&self) -> String {
        if self.backup_id.trim().is_empty() {
            sanitize_name(&hostname())
        } else {
            sanitize_name(self.backup_id.trim())
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Source {
    /// Absolute Windows path of a folder, e.g. `C:\Users\Matt`.
    pub path: String,
    /// Archive name (without `.pxar.didx`). Empty = derived from the path.
    pub archive: String,
}

impl Source {
    pub fn effective_archive(&self) -> String {
        if self.archive.trim().is_empty() {
            sanitize_name(&self.path).to_lowercase()
        } else {
            sanitize_name(self.archive.trim())
        }
    }
}

/// Built-in exclusions (glob syntax, case-insensitive, matched on the full path).
pub const DEFAULT_EXCLUDES: &[&str] = &[
    "*/pagefile.sys",
    "*/hiberfil.sys",
    "*/swapfile.sys",
    "*/DumpStack.log.tmp",
    "*/System Volume Information",
    "*/$Recycle.Bin",
    "*/$WinREAgent",
    "*/Windows/SoftwareDistribution/Download",
    "*/AppData/Local/Temp",
    "*/AppData/Local/Microsoft/Windows/INetCache",
    "*/AppData/Local/Microsoft/Windows/Explorer/thumbcache_*.db",
    "*/AppData/Local/Google/Chrome/User Data/*/Cache",
    "*/AppData/Local/Microsoft/Edge/User Data/*/Cache",
    "*/AppData/Local/Mozilla/Firefox/Profiles/*/cache2",
    "*/AppData/Local/Packages/*/AC/INetCache",
    "*/AppData/Local/CrashDumps",
    "*/NTUSER.DAT.LOG*",
    "*/UsrClass.dat.LOG*",
    "*.tmp",
    "*/~$*",
];

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                // Editors such as Notepad / PowerShell 5.1 may add a UTF-8 BOM.
                let mut cfg: Config = toml::from_str(text.trim_start_matches('\u{feff}'))
                    .with_context(|| format!("invalid config file {path:?}"))?;
                cfg.server.normalize();
                Ok(cfg)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(err) => Err(err).with_context(|| format!("unable to read {path:?}")),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        crate::util_fs::atomic_write(path, text.as_bytes())
    }

    /// Validate the parts needed to run a backup.
    pub fn validate(&self) -> Result<()> {
        let s = &self.server;
        if s.host.trim().is_empty() {
            bail!("no server configured");
        }
        if s.datastore.trim().is_empty() {
            bail!("no datastore configured");
        }
        if !s.auth_id.contains('!') {
            bail!("auth id must be an API token id like 'user@pbs!tokenname'");
        }
        if !s.has_secret() {
            bail!("no API token secret configured");
        }
        if self.backup.sources.is_empty() {
            bail!("no backup sources configured");
        }
        let mut names = std::collections::HashSet::new();
        for src in &self.backup.sources {
            let p = Path::new(&src.path);
            if !p.is_absolute() {
                bail!("source path '{}' is not absolute", src.path);
            }
            if !names.insert(src.effective_archive()) {
                bail!("duplicate archive name '{}' - set distinct archive names", src.effective_archive());
            }
        }
        if !s.fingerprint.is_empty() {
            crate::util_fs::parse_fingerprint(&s.fingerprint)?;
        }
        Ok(())
    }

    /// A copy safe to hand to the (unprivileged) tray app.
    pub fn redacted(&self) -> Config {
        let mut c = self.clone();
        if !c.server.secret_enc.is_empty() {
            c.server.secret_enc = "<stored>".into();
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_toml() {
        let mut c = Config::default();
        c.server.host = "pbs.lan".into();
        c.backup.sources.push(Source { path: r"C:\Users\Matt".into(), archive: String::new() });
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(c, back);
        assert_eq!(back.backup.sources[0].effective_archive(), "c-users-matt");
    }

    #[test]
    fn normalizes_pasted_values() {
        assert_eq!(normalize_datastore("/datastore/BackupStore"), "BackupStore");
        assert_eq!(normalize_datastore("datastore/BackupStore/"), "BackupStore");
        assert_eq!(normalize_datastore(" BackupStore "), "BackupStore");
        assert_eq!(normalize_host("https://backup.lan:8007/"), "backup.lan");
        assert_eq!(normalize_host("192.168.1.5"), "192.168.1.5");
        assert_eq!(normalize_host("fe80::1"), "fe80::1");
    }

    #[test]
    fn load_tolerates_bom() {
        let path = std::env::temp_dir().join(format!("pbs-agent-bom-{}.toml", std::process::id()));
        std::fs::write(&path, "\u{feff}[server]\ndatastore = \"/datastore/X\"\n").unwrap();
        let c = Config::load(&path).unwrap();
        assert_eq!(c.server.datastore, "X");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn partial_toml_uses_defaults() {
        let c: Config = toml::from_str("[server]\nhost = \"x\"\n").unwrap();
        assert_eq!(c.server.port, 8007);
        assert!(c.backup.use_vss);
    }
}
