//! Walk a Windows directory tree and encode it as a pxar archive.

use std::io::{Read, Write};
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result, bail};
use pxar::encoder::sync::{Encoder, StandardWriter};
use pxar::format::mode;
use pxar::{Metadata, MetadataBuilder};
use tracing::{debug, warn};

use agent_common::state::Progress;

use crate::catalog::CatalogWriter;
use crate::exclude::Excluder;
use crate::win::{
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, is_special_reparse_tag, open_for_backup,
    reparse_tag,
};

const READ_BUF: usize = 1024 * 1024;
const MAX_WARNINGS: usize = 200;

#[derive(Debug, Default, Clone)]
pub struct WalkStats {
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub errors: u64,
    pub bytes: u64,
}

pub struct WalkContext<'a> {
    pub excluder: &'a Excluder,
    pub cancel: &'a AtomicBool,
    pub progress: &'a Mutex<Progress>,
    pub catalog: CatalogWriter,
    pub stats: WalkStats,
    pub warnings: Vec<String>,
    buf: Vec<u8>,
    last_progress: Instant,
}

impl<'a> WalkContext<'a> {
    pub fn new(
        excluder: &'a Excluder,
        cancel: &'a AtomicBool,
        progress: &'a Mutex<Progress>,
        catalog: CatalogWriter,
    ) -> Self {
        Self {
            excluder,
            cancel,
            progress,
            catalog,
            stats: WalkStats::default(),
            warnings: Vec::new(),
            buf: vec![0u8; READ_BUF],
            last_progress: Instant::now(),
        }
    }

    fn warn(&mut self, msg: String) {
        warn!("{msg}");
        self.stats.errors += 1;
        if self.warnings.len() < MAX_WARNINGS {
            self.warnings.push(msg);
        }
    }

    fn check_cancel(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            bail!("backup cancelled");
        }
        Ok(())
    }

    fn report(&mut self, logical: &str, force: bool) {
        if force || self.last_progress.elapsed().as_millis() >= 250 {
            self.last_progress = Instant::now();
            let mut p = self.progress.lock().unwrap();
            p.current_path = logical.to_string();
            p.stats.files = self.stats.files;
            p.stats.dirs = self.stats.dirs;
            p.stats.skipped = self.stats.skipped;
            p.stats.errors = self.stats.errors;
        }
    }
}

fn mtime_of(md: &std::fs::Metadata) -> SystemTime {
    md.modified().unwrap_or(SystemTime::UNIX_EPOCH)
}

fn dir_metadata(md: Option<&std::fs::Metadata>) -> Metadata {
    let b = MetadataBuilder::new(mode::IFDIR | 0o755);
    match md {
        Some(md) => b.mtime(mtime_of(md)).build(),
        None => b.mtime(SystemTime::now()).build(),
    }
}

fn file_metadata(md: &std::fs::Metadata) -> Metadata {
    let perm = if md.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 { 0o444 } else { 0o644 };
    MetadataBuilder::new(mode::IFREG | perm).mtime(mtime_of(md)).build()
}

fn unix_secs(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

/// Encode `real_root` (possibly a VSS shadow path) into `out` as one pxar
/// archive. `logical_root` is the live path (forward slashes) used for
/// exclusions and progress. Catalog entries are written below the current
/// catalog directory.
pub fn encode_archive<W: Write>(out: W, real_root: &Path, logical_root: &str, ctx: &mut WalkContext) -> Result<()> {
    let root_md = std::fs::metadata(real_root).ok();
    let entries = read_dir_sorted(real_root).with_context(|| format!("unable to read {logical_root}"))?;

    let mut encoder = Encoder::from_std(out, &dir_metadata(root_md.as_ref()))?;
    encode_entries(&mut encoder, real_root, logical_root, entries, ctx)?;
    encoder.finish()?;
    encoder.close()?;
    ctx.report(logical_root, true);
    Ok(())
}

struct DirEntryInfo {
    name: String,
    md: std::fs::Metadata,
}

fn read_dir_sorted(dir: &Path) -> std::io::Result<Vec<DirEntryInfo>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // DirEntry::metadata does not follow reparse points on Windows.
        match entry.metadata() {
            Ok(md) => out.push(DirEntryInfo { name, md }),
            Err(err) => debug!("metadata of {name} failed: {err}"),
        }
    }
    // Deterministic order keeps archives similar between runs (better dedup).
    out.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    Ok(out)
}

fn encode_entries<T: pxar::encoder::SeqWrite>(
    encoder: &mut Encoder<'_, T>,
    real_dir: &Path,
    logical_dir: &str,
    entries: Vec<DirEntryInfo>,
    ctx: &mut WalkContext,
) -> Result<()> {
    for DirEntryInfo { name, md } in entries {
        ctx.check_cancel()?;
        let logical = format!("{}/{}", logical_dir.trim_end_matches('/'), name);
        let real = real_dir.join(&name);

        if ctx.excluder.is_excluded(&logical) {
            debug!("excluded {logical}");
            ctx.stats.skipped += 1;
            continue;
        }

        let attrs = md.file_attributes();
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            if md.file_type().is_symlink() {
                // Symlinks and junctions (e.g. "Application Data") are not followed.
                debug!("skipping reparse point {logical}");
                ctx.stats.skipped += 1;
                continue;
            }
            // App execution aliases, sockets, WSL special files: nothing to read,
            // and trying would log a warning for each one on every run.
            if let Ok(tag) = reparse_tag(&real) {
                if is_special_reparse_tag(tag) {
                    debug!("skipping special file {logical} (reparse tag {tag:#x})");
                    ctx.stats.skipped += 1;
                    continue;
                }
            }
        }
        if attrs & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_OFFLINE) != 0 {
            // Cloud placeholders (OneDrive "online-only"): reading would download them.
            debug!("skipping cloud placeholder {logical}");
            ctx.stats.skipped += 1;
            continue;
        }

        if md.is_dir() {
            let children = match read_dir_sorted(&real) {
                Ok(c) => c,
                Err(err) => {
                    ctx.warn(format!("unable to read directory {logical}: {err}"));
                    continue;
                }
            };
            encoder.create_directory(&name, &dir_metadata(Some(&md)))?;
            ctx.catalog.start_directory(&name);
            ctx.stats.dirs += 1;
            encode_entries(encoder, &real, &logical, children, ctx)?;
            encoder.finish()?;
            ctx.catalog.end_directory()?;
        } else if md.is_file() {
            encode_file(encoder, &real, &logical, &name, &md, ctx)?;
        } else {
            ctx.stats.skipped += 1;
        }
        ctx.report(&logical, false);
    }
    Ok(())
}

fn encode_file<T: pxar::encoder::SeqWrite>(
    encoder: &mut Encoder<'_, T>,
    real: &Path,
    logical: &str,
    name: &str,
    md: &std::fs::Metadata,
    ctx: &mut WalkContext,
) -> Result<()> {
    let mut file = match open_for_backup(real) {
        Ok(f) => f,
        Err(err) => {
            ctx.warn(format!("unable to open {logical}: {err}"));
            return Ok(());
        }
    };
    // Size from the open handle (VSS: frozen; live: best effort).
    let size = file.metadata().map(|m| m.len()).unwrap_or(md.len());
    let meta = file_metadata(md);

    let mut out = encoder.create_file(&meta, name, size)?;
    let mut remaining = size;
    let mut read_error = None;
    while remaining > 0 {
        if ctx.cancel.load(Ordering::Relaxed) {
            // Must still write the declared size to keep the encoder consistent,
            // but the archive is discarded anyway: fail fast.
            bail!("backup cancelled");
        }
        let want = remaining.min(ctx.buf.len() as u64) as usize;
        let n = match file.read(&mut ctx.buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                read_error = Some(err);
                break;
            }
        };
        out.write_all(&ctx.buf[..n])?;
        remaining -= n as u64;
        ctx.stats.bytes += n as u64;
    }
    if remaining > 0 {
        // File shrank or failed mid-read: pad so the archive stays valid.
        let zeros = vec![0u8; READ_BUF.min(remaining as usize)];
        while remaining > 0 {
            let n = remaining.min(zeros.len() as u64) as usize;
            out.write_all(&zeros[..n])?;
            remaining -= n as u64;
        }
        match read_error {
            Some(err) => ctx.warn(format!("read error in {logical}: {err} (content incomplete)")),
            None => ctx.warn(format!("{logical} shrank while reading (content padded)")),
        }
    }
    drop(out);

    ctx.catalog.add_file(name, size, unix_secs(mtime_of(md)));
    ctx.stats.files += 1;
    Ok(())
}

/// Encoder output type used by the job (pxar over a chunking writer).
pub type ArchiveWriter<'a, W> = StandardWriter<&'a mut W>;

#[cfg(test)]
mod tests {
    use super::*;
    use agent_common::config::BackupConfig;
    use pbs_client::chunker::ChunkingWriter;
    use std::io::Read;

    #[test]
    fn encode_and_decode_tree() {
        let root = std::env::temp_dir().join(format!("pbs-agent-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
        std::fs::write(root.join("a.txt"), b"hello").unwrap();
        std::fs::write(root.join("sub/b.bin"), vec![42u8; 3 * 1024 * 1024 + 17]).unwrap();
        std::fs::write(root.join("sub/deeper/c.txt"), b"").unwrap();
        std::fs::write(root.join("skip.tmp"), b"excluded").unwrap();

        let excluder = Excluder::new(&BackupConfig::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let progress = Mutex::new(Progress::default());
        let mut catalog = CatalogWriter::new();
        catalog.start_directory("test.pxar.didx");
        let mut ctx = WalkContext::new(&excluder, &cancel, &progress, catalog);

        let mut chunks: Vec<Vec<u8>> = Vec::new();
        {
            let mut writer = ChunkingWriter::new(64 * 1024, |c| {
                chunks.push(c);
                Ok(())
            });
            let logical = crate::exclude::normalize(&root.to_string_lossy());
            encode_archive(&mut writer, &crate::win::long_path(&root), &logical, &mut ctx).unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(ctx.stats.files, 3);
        assert_eq!(ctx.stats.dirs, 2);
        assert_eq!(ctx.stats.skipped, 1);
        assert_eq!(ctx.stats.errors, 0);
        ctx.catalog.end_directory().unwrap();
        assert!(ctx.catalog.finish().unwrap().len() > 16);

        let data = chunks.concat();
        let mut dec = pxar::decoder::Decoder::from_std(pxar::PxarVariant::Unified(&data[..])).unwrap();
        let mut seen = Vec::new();
        while let Some(entry) = dec.next() {
            let entry = entry.unwrap();
            let path = entry.path().to_string_lossy().replace('\\', "/");
            if let pxar::EntryKind::File { size, .. } = entry.kind() {
                let mut content = Vec::new();
                dec.contents().unwrap().unwrap().read_to_end(&mut content).unwrap();
                assert_eq!(content.len() as u64, *size);
                if path.ends_with("b.bin") {
                    assert!(content.iter().all(|&b| b == 42));
                }
                if path.ends_with("a.txt") {
                    assert_eq!(content, b"hello");
                }
            }
            seen.push(path);
        }
        assert!(seen.iter().any(|p| p.ends_with("/a.txt")), "{seen:?}");
        assert!(seen.iter().any(|p| p.ends_with("sub/deeper/c.txt")), "{seen:?}");
        assert!(!seen.iter().any(|p| p.contains("skip.tmp")), "{seen:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
