//! Catalog writer (`catalog.pcat1`), lets the PBS web UI browse and restore files.
//!
//! Port of the `CatalogWriter` from `pbs-datastore/src/catalog.rs`
//! (Copyright (C) Proxmox Server Solutions GmbH, AGPL-3.0).
//!
//! Layout: magic, then one table per directory (written when the directory is
//! closed, so children precede parents), then the root table, then the root
//! table offset as little-endian u64.

use anyhow::{Result, bail};

pub const PROXMOX_CATALOG_FILE_MAGIC_1_0: [u8; 8] = [145, 253, 96, 249, 196, 103, 88, 213];

enum Attr {
    Directory { start: u64 },
    File { size: u64, mtime: i64 },
    Symlink,
}

struct Entry {
    name: Vec<u8>,
    attr: Attr,
}

struct Dir {
    name: Vec<u8>,
    entries: Vec<Entry>,
}

pub struct CatalogWriter {
    data: Vec<u8>,
    stack: Vec<Dir>,
}

impl Default for CatalogWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl CatalogWriter {
    pub fn new() -> Self {
        let mut data = Vec::with_capacity(64 * 1024);
        data.extend_from_slice(&PROXMOX_CATALOG_FILE_MAGIC_1_0);
        Self { data, stack: vec![Dir { name: b"/".to_vec(), entries: Vec::new() }] }
    }

    pub fn start_directory(&mut self, name: &str) {
        self.stack.push(Dir { name: name.as_bytes().to_vec(), entries: Vec::new() });
    }

    pub fn end_directory(&mut self) -> Result<()> {
        if self.stack.len() < 2 {
            bail!("catalog: end_directory at root level");
        }
        let dir = self.stack.pop().unwrap();
        let start = self.data.len() as u64;
        let (name, table) = encode_dir(dir, start);
        self.data.extend_from_slice(&table);
        self.stack.last_mut().unwrap().entries.push(Entry { name, attr: Attr::Directory { start } });
        Ok(())
    }

    pub fn add_file(&mut self, name: &str, size: u64, mtime: i64) {
        self.stack
            .last_mut()
            .unwrap()
            .entries
            .push(Entry { name: name.as_bytes().to_vec(), attr: Attr::File { size, mtime } });
    }

    pub fn add_symlink(&mut self, name: &str) {
        self.stack.last_mut().unwrap().entries.push(Entry { name: name.as_bytes().to_vec(), attr: Attr::Symlink });
    }

    /// Finish and return the encoded catalog.
    pub fn finish(mut self) -> Result<Vec<u8>> {
        if self.stack.len() != 1 {
            bail!("catalog: unable to finish at level {}", self.stack.len());
        }
        let root = self.stack.pop().unwrap();
        let start = self.data.len() as u64;
        let (_, table) = encode_dir(root, start);
        self.data.extend_from_slice(&table);
        self.data.extend_from_slice(&start.to_le_bytes());
        Ok(self.data)
    }
}

fn encode_dir(dir: Dir, pos: u64) -> (Vec<u8>, Vec<u8>) {
    let mut table = Vec::new();
    encode_u64(&mut table, dir.entries.len() as u64);
    for e in &dir.entries {
        match e.attr {
            Attr::Directory { start } => {
                table.push(b'd');
                encode_u64(&mut table, e.name.len() as u64);
                table.extend_from_slice(&e.name);
                encode_u64(&mut table, pos - start);
            }
            Attr::File { size, mtime } => {
                table.push(b'f');
                encode_u64(&mut table, e.name.len() as u64);
                table.extend_from_slice(&e.name);
                encode_u64(&mut table, size);
                encode_i64(&mut table, mtime);
            }
            Attr::Symlink => {
                // Type and name only, like every non-file, non-directory entry.
                table.push(b'l');
                encode_u64(&mut table, e.name.len() as u64);
                table.extend_from_slice(&e.name);
            }
        }
    }
    let mut out = Vec::with_capacity(table.len() + 10);
    encode_u64(&mut out, table.len() as u64);
    out.extend_from_slice(&table);
    (dir.name, out)
}

/// Variable length encoding: 7 bits per byte, LSB first, high bit = continuation.
pub fn encode_u64(out: &mut Vec<u8>, mut v: u64) {
    loop {
        if v < 128 {
            out.push(v as u8);
            break;
        }
        out.push((128 | (v & 127)) as u8);
        v >>= 7;
    }
}

/// Like [`encode_u64`]; negative values end with an extra 0 byte.
pub fn encode_i64(out: &mut Vec<u8>, v: i64) {
    let mut d = if v < 0 { (-(v + 1)) as u64 + 1 } else { v as u64 };
    loop {
        if d < 128 {
            if v < 0 {
                out.push(128 | d as u8);
                out.push(0);
            } else {
                out.push(d as u8);
            }
            break;
        }
        out.push((128 | (d & 127)) as u8);
        d >>= 7;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_u64(data: &[u8], pos: &mut usize) -> u64 {
        let mut v = 0u64;
        for i in 0..10 {
            let t = data[*pos];
            *pos += 1;
            v |= ((t & 127) as u64) << (i * 7);
            if t < 128 {
                break;
            }
        }
        v
    }

    #[test]
    fn varint() {
        let mut out = Vec::new();
        encode_u64(&mut out, 300);
        assert_eq!(out, vec![0xac, 0x02]);
        let mut p = 0;
        assert_eq!(decode_u64(&out, &mut p), 300);
        let mut neg = Vec::new();
        encode_i64(&mut neg, -1);
        assert_eq!(neg, vec![0x81, 0x00]);
    }

    #[test]
    fn structure() {
        let mut c = CatalogWriter::new();
        c.start_directory("docs.pxar.didx");
        c.add_file("a.txt", 5, 1_700_000_000);
        c.start_directory("sub");
        c.add_file("b.txt", 7, 1_700_000_001);
        c.end_directory().unwrap();
        c.end_directory().unwrap();
        let data = c.finish().unwrap();

        assert_eq!(&data[..8], &PROXMOX_CATALOG_FILE_MAGIC_1_0);
        let root_start = u64::from_le_bytes(data[data.len() - 8..].try_into().unwrap()) as usize;
        // root table: one directory entry "docs.pxar.didx"
        let mut p = root_start;
        let _table_len = decode_u64(&data, &mut p);
        assert_eq!(decode_u64(&data, &mut p), 1);
        assert_eq!(data[p], b'd');
        p += 1;
        let name_len = decode_u64(&data, &mut p) as usize;
        assert_eq!(&data[p..p + name_len], b"docs.pxar.didx");
        p += name_len;
        let back = decode_u64(&data, &mut p) as usize;
        let child = root_start - back;
        // child table has 2 entries: a.txt, sub
        let mut q = child;
        let _ = decode_u64(&data, &mut q);
        assert_eq!(decode_u64(&data, &mut q), 2);
        assert_eq!(data[q], b'f');
    }
}
