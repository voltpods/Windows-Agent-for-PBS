//! Dynamic index (`.didx`) parsing and checksum helpers.

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};

pub const DYNAMIC_SIZED_CHUNK_INDEX_1_0: [u8; 8] = [28, 145, 78, 165, 25, 186, 179, 205];
const HEADER_SIZE: usize = 4096;
const ENTRY_SIZE: usize = 40;

/// One index entry: end offset of the chunk in the archive stream + digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DynamicEntry {
    pub end: u64,
    pub digest: [u8; 32],
}

/// Parse a `.didx` file.
pub fn parse_dynamic_index(data: &[u8]) -> Result<Vec<DynamicEntry>> {
    if data.len() < HEADER_SIZE {
        bail!("dynamic index too small ({} bytes)", data.len());
    }
    if data[0..8] != DYNAMIC_SIZED_CHUNK_INDEX_1_0 {
        bail!("not a dynamic index (wrong magic)");
    }
    let body = &data[HEADER_SIZE..];
    if body.len() % ENTRY_SIZE != 0 {
        bail!("dynamic index has unexpected size");
    }
    let mut out = Vec::with_capacity(body.len() / ENTRY_SIZE);
    let mut last = 0u64;
    for entry in body.chunks_exact(ENTRY_SIZE) {
        let end = u64::from_le_bytes(entry[0..8].try_into().unwrap());
        if end < last {
            bail!("dynamic index offsets not monotonic");
        }
        last = end;
        out.push(DynamicEntry { end, digest: entry[8..40].try_into().unwrap() });
    }
    Ok(out)
}

/// Checksum over the entries like the server computes it:
/// `SHA256(end_offset_le || digest || ...)`. Returns `(csum, size)`.
pub fn dynamic_index_csum(entries: &[DynamicEntry]) -> ([u8; 32], u64) {
    let mut h = Sha256::new();
    for e in entries {
        h.update(e.end.to_le_bytes());
        h.update(e.digest);
    }
    (h.finalize().into(), entries.last().map(|e| e.end).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_roundtrip() {
        let entries = vec![
            DynamicEntry { end: 100, digest: [1; 32] },
            DynamicEntry { end: 250, digest: [2; 32] },
        ];
        let mut file = vec![0u8; HEADER_SIZE];
        file[0..8].copy_from_slice(&DYNAMIC_SIZED_CHUNK_INDEX_1_0);
        for e in &entries {
            file.extend_from_slice(&e.end.to_le_bytes());
            file.extend_from_slice(&e.digest);
        }
        assert_eq!(parse_dynamic_index(&file).unwrap(), entries);
        let (_, size) = dynamic_index_csum(&entries);
        assert_eq!(size, 250);
    }
}
