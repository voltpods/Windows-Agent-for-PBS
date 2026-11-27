//! Exclusion matching on full Windows paths.
//!
//! Paths are normalised to forward slashes; matching is case-insensitive.
//! `*` matches across directory separators, so `*/AppData/Local/Temp`
//! matches that folder in every profile.

use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use agent_common::config::{BackupConfig, DEFAULT_EXCLUDES};

pub struct Excluder {
    set: GlobSet,
}

impl Excluder {
    pub fn new(cfg: &BackupConfig) -> Result<Self> {
        let mut builder = GlobSetBuilder::new();
        let mut add = |pattern: &str| -> Result<()> {
            let p = normalize(pattern.trim());
            if p.is_empty() {
                return Ok(());
            }
            let glob = GlobBuilder::new(&p)
                .case_insensitive(true)
                .literal_separator(false)
                .backslash_escape(false)
                .build()
                .with_context(|| format!("invalid exclude pattern '{pattern}'"))?;
            builder.add(glob);
            Ok(())
        };
        if cfg.default_excludes {
            for p in DEFAULT_EXCLUDES {
                add(p)?;
            }
        }
        for p in &cfg.exclude {
            add(p)?;
        }
        Ok(Self { set: builder.build()? })
    }

    /// `path` is the logical (live) path, e.g. `C:/Users/x/AppData/Local/Temp`.
    pub fn is_excluded(&self, path: &str) -> bool {
        self.set.is_match(path)
    }
}

/// Backslashes to forward slashes.
pub fn normalize(path: &str) -> String {
    path.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_custom() {
        let cfg = BackupConfig { exclude: vec![r"C:\Users\*\Videos".into(), "*.iso".into()], ..Default::default() };
        let ex = Excluder::new(&cfg).unwrap();
        assert!(ex.is_excluded("C:/pagefile.sys"));
        assert!(ex.is_excluded("C:/Users/Matt/AppData/Local/Temp"));
        assert!(ex.is_excluded("c:/users/matt/appdata/local/temp"));
        assert!(ex.is_excluded("C:/Users/Matt/Videos"));
        assert!(ex.is_excluded("D:/isos/win11.ISO"));
        assert!(!ex.is_excluded("C:/Users/Matt/Documents/report.docx"));
        assert!(!ex.is_excluded("C:/Users/Matt/AppData/Local/Templates"));
    }
}
