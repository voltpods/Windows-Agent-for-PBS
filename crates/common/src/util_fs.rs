//! File and fingerprint helpers.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};

/// Write `data` to `path` atomically (temp file + rename).
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("unable to create {parent:?}"))?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("unable to create {tmp:?}"))?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("unable to replace {path:?}"))?;
    Ok(())
}

/// Parse a SHA-256 fingerprint in `aa:bb:cc...` (or plain hex) notation.
pub fn parse_fingerprint(text: &str) -> Result<[u8; 32]> {
    let cleaned: String = text.chars().filter(|c| !matches!(c, ':' | ' ' | '-')).collect();
    let bytes = hex::decode(&cleaned).context("fingerprint is not valid hex")?;
    if bytes.len() != 32 {
        bail!("fingerprint must be a SHA-256 hash (32 bytes), got {} bytes", bytes.len());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Format a fingerprint the way the PBS web UI shows it (`aa:bb:...`).
pub fn format_fingerprint(fp: &[u8]) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_roundtrip() {
        let fp = [0xabu8; 32];
        let s = format_fingerprint(&fp);
        assert_eq!(parse_fingerprint(&s).unwrap(), fp);
        assert_eq!(parse_fingerprint(&s.to_uppercase()).unwrap(), fp);
        assert!(parse_fingerprint("ab:cd").is_err());
    }
}
