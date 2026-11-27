//! PBS DataBlob encoding (`magic[8] | crc32_le[4] | payload`).
//!
//! Format constants from the Proxmox Backup Server file format documentation.

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};

pub const UNCOMPRESSED_BLOB_MAGIC_1_0: [u8; 8] = [66, 171, 56, 7, 190, 131, 112, 161];
pub const COMPRESSED_BLOB_MAGIC_1_0: [u8; 8] = [49, 185, 88, 66, 111, 182, 163, 127];
pub const ENCRYPTED_BLOB_MAGIC_1_0: [u8; 8] = [123, 103, 133, 190, 34, 45, 76, 240];
pub const ENCR_COMPR_BLOB_MAGIC_1_0: [u8; 8] = [230, 89, 27, 191, 11, 191, 216, 11];

const HEADER_LEN: usize = 12;
/// Server-side limit on the raw (uncompressed) chunk size.
pub const MAX_CHUNK_SIZE: usize = 16 * 1024 * 1024;
const MAX_BLOB_SIZE: usize = 128 * 1024 * 1024;

/// SHA-256 digest of plain (unencrypted) chunk data, as used by PBS to identify chunks.
pub fn chunk_digest(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Encode `data` as an unencrypted DataBlob, zstd-compressed if that makes it smaller.
pub fn encode(data: &[u8], compress: bool) -> Result<Vec<u8>> {
    if data.len() > MAX_BLOB_SIZE {
        bail!("data blob too large ({} bytes)", data.len());
    }

    let mut out = Vec::with_capacity(HEADER_LEN + data.len());
    out.extend_from_slice(&UNCOMPRESSED_BLOB_MAGIC_1_0);
    out.extend_from_slice(&[0u8; 4]);

    let mut compressed = false;
    if compress && !data.is_empty() {
        // Level 1 like proxmox-backup-client: fast, good enough with dedup.
        if let Ok(comp) = zstd::bulk::compress(data, 1) {
            if comp.len() <= data.len() {
                out[0..8].copy_from_slice(&COMPRESSED_BLOB_MAGIC_1_0);
                out.extend_from_slice(&comp);
                compressed = true;
            }
        }
    }
    if !compressed {
        out.extend_from_slice(data);
    }

    let crc = crc32fast::hash(&out[HEADER_LEN..]);
    out[8..12].copy_from_slice(&crc.to_le_bytes());
    Ok(out)
}

/// Decode an unencrypted DataBlob, verifying its CRC.
pub fn decode(raw: &[u8]) -> Result<Vec<u8>> {
    if raw.len() < HEADER_LEN {
        bail!("blob too short");
    }
    let magic: [u8; 8] = raw[0..8].try_into().unwrap();
    let crc = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    match magic {
        UNCOMPRESSED_BLOB_MAGIC_1_0 | COMPRESSED_BLOB_MAGIC_1_0 => {}
        ENCRYPTED_BLOB_MAGIC_1_0 | ENCR_COMPR_BLOB_MAGIC_1_0 => bail!("blob is encrypted"),
        _ => bail!("invalid blob magic"),
    }
    if crc32fast::hash(&raw[HEADER_LEN..]) != crc {
        bail!("blob has wrong CRC checksum");
    }
    if magic == COMPRESSED_BLOB_MAGIC_1_0 {
        Ok(zstd::bulk::decompress(&raw[HEADER_LEN..], MAX_BLOB_SIZE)?)
    } else {
        Ok(raw[HEADER_LEN..].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_compressible() {
        let data = vec![7u8; 100_000];
        let blob = encode(&data, true).unwrap();
        assert_eq!(&blob[0..8], &COMPRESSED_BLOB_MAGIC_1_0);
        assert!(blob.len() < 1000);
        assert_eq!(decode(&blob).unwrap(), data);
    }

    #[test]
    fn roundtrip_incompressible() {
        // pseudo random bytes
        let mut x: u32 = 12345;
        let data: Vec<u8> = (0..10_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let blob = encode(&data, true).unwrap();
        assert_eq!(&blob[0..8], &UNCOMPRESSED_BLOB_MAGIC_1_0);
        assert_eq!(blob.len(), data.len() + 12);
        assert_eq!(decode(&blob).unwrap(), data);
    }

    #[test]
    fn crc_detects_corruption() {
        let mut blob = encode(b"hello world", false).unwrap();
        let last = blob.len() - 1;
        blob[last] ^= 1;
        assert!(decode(&blob).is_err());
    }

    #[test]
    fn empty() {
        let blob = encode(b"", true).unwrap();
        assert_eq!(blob.len(), 12);
        assert_eq!(decode(&blob).unwrap(), b"");
    }
}
