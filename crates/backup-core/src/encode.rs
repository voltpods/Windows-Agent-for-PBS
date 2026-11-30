//! Walk a Windows directory tree and encode it as a pxar archive.
//!
//! Windows metadata without a pxar equivalent (security descriptor, NTFS
//! attributes, creation time, alternate data streams, reparse data) is stored
//! as extended attributes, see [`crate::winmeta`]. Symlinks and junctions
//! become pxar symlinks and are never followed.

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result, bail};
use pxar::encoder::sync::{Encoder, StandardWriter};
use pxar::format::mode;
use pxar::{Metadata, MetadataBuilder};
use tracing::{debug, warn};

use agent_common::config::BackupConfig;
use agent_common::state::Progress;
use agent_common::util::format_bytes;

use crate::catalog::CatalogWriter;
use crate::exclude::Excluder;
use crate::win::{
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, is_special_reparse_tag, long_path, open_for_backup,
    reparse_tag,
};
use crate::winmeta::{self, FILE_ATTRIBUTE_PINNED};

const READ_BUF: usize = 1024 * 1024;
const MAX_WARNINGS: usize = 200;
/// pxar's limit on symlink targets (`MAX_PATH_LEN`, including the NUL).
const MAX_LINK_TARGET: usize = 4095;

#[derive(Debug, Default, Clone)]
pub struct WalkStats {
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub errors: u64,
    pub bytes: u64,
    /// Symlinks and junctions stored as links.
    pub links: u64,
    /// Cloud placeholders not backed up.
    pub online_only: u64,
    /// Cloud placeholders downloaded and backed up.
    pub online_downloaded: u64,
    pub online_downloaded_bytes: u64,
}

impl WalkStats {
    pub fn add(&mut self, o: &WalkStats) {
        self.files += o.files;
        self.dirs += o.dirs;
        self.skipped += o.skipped;
        self.errors += o.errors;
        self.bytes += o.bytes;
        self.links += o.links;
        self.online_only += o.online_only;
        self.online_downloaded += o.online_downloaded;
        self.online_downloaded_bytes += o.online_downloaded_bytes;
    }
}

/// What to capture besides file contents.
#[derive(Debug, Clone)]
pub struct WalkOptions {
    pub acls: bool,
    pub streams: bool,
    pub symlinks: bool,
    pub download_online_only: bool,
    /// Byte budget for downloading online-only files (per archive walk).
    pub online_only_limit: u64,
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self::from_config(&BackupConfig::default())
    }
}

impl WalkOptions {
    pub fn from_config(b: &BackupConfig) -> Self {
        Self {
            acls: b.preserve_acls,
            streams: b.preserve_streams,
            symlinks: b.store_symlinks,
            download_online_only: b.download_online_only,
            online_only_limit: b.online_only_limit_mb.saturating_mul(1024 * 1024),
        }
    }
}

pub struct WalkContext<'a> {
    pub excluder: &'a Excluder,
    pub cancel: &'a AtomicBool,
    pub progress: &'a Mutex<Progress>,
    pub catalog: CatalogWriter,
    pub stats: WalkStats,
    pub warnings: Vec<String>,
    pub options: WalkOptions,
    buf: Vec<u8>,
    last_progress: Instant,
    limit_logged: bool,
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
            options: WalkOptions::default(),
            buf: vec![0u8; READ_BUF],
            last_progress: Instant::now(),
            limit_logged: false,
        }
    }

    pub fn with_options(mut self, options: WalkOptions) -> Self {
        self.options = options;
        self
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
            p.stats.links = self.stats.links;
            p.stats.online_only = self.stats.online_only;
        }
    }
}

fn mtime_of(md: &std::fs::Metadata) -> SystemTime {
    md.modified().unwrap_or(SystemTime::UNIX_EPOCH)
}

type XAttrs = Vec<(String, Vec<u8>)>;

fn with_xattrs(mut b: MetadataBuilder, mut xattrs: XAttrs) -> Metadata {
    // Sorted by name, like proxmox-backup-client, so archives stay stable.
    xattrs.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, value) in xattrs {
        b = b.xattr(name, value);
    }
    b.build()
}

fn dir_metadata(md: Option<&std::fs::Metadata>, xattrs: XAttrs) -> Metadata {
    let b = MetadataBuilder::new(mode::IFDIR | 0o755);
    let b = match md {
        Some(md) => b.mtime(mtime_of(md)),
        None => b.mtime(SystemTime::now()),
    };
    with_xattrs(b, xattrs)
}

fn file_metadata(md: &std::fs::Metadata, xattrs: XAttrs) -> Metadata {
    let perm = if md.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 { 0o444 } else { 0o644 };
    with_xattrs(MetadataBuilder::new(mode::IFREG | perm).mtime(mtime_of(md)), xattrs)
}

fn link_metadata(md: &std::fs::Metadata, xattrs: XAttrs) -> Metadata {
    with_xattrs(MetadataBuilder::new(mode::IFLNK | 0o777).mtime(mtime_of(md)), xattrs)
}

/// Windows metadata of one entry as ntfs-3g style xattrs. `handle` is an open
/// handle with READ_CONTROL (a file's data handle); without one, a metadata
/// handle is opened. Alternate data streams are read from `path`.
fn windows_xattrs(
    md: Option<&std::fs::Metadata>,
    handle: Option<&File>,
    path: &Path,
    logical: &str,
    with_streams: bool,
    ctx: &mut WalkContext,
) -> XAttrs {
    let mut out: XAttrs = Vec::new();
    if let Some(md) = md {
        out.push((winmeta::XATTR_ATTRIB.into(), md.file_attributes().to_le_bytes().to_vec()));
        out.push((winmeta::XATTR_CRTIME.into(), md.creation_time().to_le_bytes().to_vec()));
    }
    let want_streams = with_streams && ctx.options.streams;
    if !ctx.options.acls && !want_streams {
        return out;
    }
    let opened;
    let file = match handle {
        Some(f) => f,
        None => match winmeta::open_meta(path) {
            Ok(f) => {
                opened = f;
                &opened
            }
            Err(err) => {
                ctx.warn(format!("unable to read permissions of {logical}: {err}"));
                return out;
            }
        },
    };
    if ctx.options.acls {
        match winmeta::security_descriptor(file) {
            Ok(sd) => out.push((winmeta::XATTR_ACL.into(), sd)),
            Err(err) => ctx.warn(format!("unable to read permissions of {logical}: {err}")),
        }
    }
    if want_streams {
        let streams = winmeta::streams(file).unwrap_or_else(|err| {
            ctx.warn(format!("unable to list alternate data streams of {logical}: {err}"));
            Vec::new()
        });
        for (stream, size) in streams {
            let name = format!("{}{stream}", winmeta::XATTR_STREAM_PREFIX);
            let max = winmeta::max_xattr_value(&name);
            if name.len() > 255 || size > max as u64 {
                ctx.warn(format!(
                    "alternate data stream {logical}:{stream} ({}) is too large to keep - skipped",
                    format_bytes(size)
                ));
                continue;
            }
            match winmeta::read_stream(path, &stream, max) {
                Ok(data) => out.push((name, data)),
                Err(err) => ctx.warn(format!("unable to read alternate data stream {logical}:{stream}: {err}")),
            }
        }
    }
    out
}

/// Live (non-snapshot) long path of a logical path.
fn live_path(logical: &str) -> PathBuf {
    long_path(Path::new(&logical.replace('/', "\\")))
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

    let xattrs = windows_xattrs(root_md.as_ref(), None, real_root, logical_root, true, ctx);
    let mut encoder = Encoder::from_std(out, &dir_metadata(root_md.as_ref(), xattrs))?;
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
                // Symlinks and junctions (e.g. "Application Data") are stored, never followed.
                encode_link(encoder, &real, &logical, &name, &md, ctx)?;
                ctx.report(&logical, false);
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
            encode_online_only(encoder, &logical, &name, &md, ctx)?;
            ctx.report(&logical, false);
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
            let xattrs = windows_xattrs(Some(&md), None, &real, &logical, true, ctx);
            encoder.create_directory(&name, &dir_metadata(Some(&md), xattrs))?;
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

/// Cloud placeholders (OneDrive "online-only"). Reading one downloads it, and
/// that can't happen inside a VSS snapshot, so when downloading is enabled the
/// file is read from the live folder and freed again afterwards. Otherwise
/// (and for placeholder directories) it is counted and left out.
fn encode_online_only<T: pxar::encoder::SeqWrite>(
    encoder: &mut Encoder<'_, T>,
    logical: &str,
    name: &str,
    md: &std::fs::Metadata,
    ctx: &mut WalkContext,
) -> Result<()> {
    if md.is_file() && ctx.options.download_online_only {
        let size = md.len();
        if ctx.stats.online_downloaded_bytes.saturating_add(size) <= ctx.options.online_only_limit {
            let live = live_path(logical);
            if encode_file(encoder, &live, logical, name, md, ctx)? {
                ctx.stats.online_downloaded += 1;
                ctx.stats.online_downloaded_bytes += size;
                if md.file_attributes() & FILE_ATTRIBUTE_PINNED == 0 {
                    if let Err(err) = winmeta::set_unpinned(&live) {
                        debug!("unable to free the local copy of {logical}: {err}");
                    }
                }
            } else {
                ctx.stats.online_only += 1;
            }
            return Ok(());
        }
        if !ctx.limit_logged {
            ctx.limit_logged = true;
            warn!("online-only download limit reached - further online-only files are not backed up");
        }
    }
    debug!("not backing up online-only {logical}");
    ctx.stats.online_only += 1;
    Ok(())
}

/// Store a symlink, junction or WSL symlink as a pxar symlink. The raw
/// reparse data is kept as well, so a Windows restore can recreate the exact
/// link type (file symlink, directory symlink or junction).
fn encode_link<T: pxar::encoder::SeqWrite>(
    encoder: &mut Encoder<'_, T>,
    real: &Path,
    logical: &str,
    name: &str,
    md: &std::fs::Metadata,
    ctx: &mut WalkContext,
) -> Result<()> {
    if !ctx.options.symlinks {
        debug!("skipping link {logical}");
        ctx.stats.skipped += 1;
        return Ok(());
    }
    let (file, data) = match winmeta::open_meta(real).and_then(|f| winmeta::reparse_data(&f).map(|d| (f, d))) {
        Ok(v) => v,
        Err(err) => {
            ctx.warn(format!("unable to read link {logical}: {err}"));
            return Ok(());
        }
    };
    let Some(link) = winmeta::parse_link(&data) else {
        debug!("skipping unknown link type {logical}");
        ctx.stats.skipped += 1;
        return Ok(());
    };
    if link.target.len() > MAX_LINK_TARGET || link.target.contains('\0') {
        ctx.warn(format!("link {logical} has an unsupported target - skipped"));
        return Ok(());
    }
    let mut xattrs = windows_xattrs(Some(md), Some(&file), real, logical, false, ctx);
    xattrs.push((winmeta::XATTR_REPARSE.into(), data));
    encoder.add_symlink(&link_metadata(md, xattrs), name, &link.target)?;
    ctx.catalog.add_symlink(name);
    ctx.stats.links += 1;
    Ok(())
}

/// `read`, retrying on EINTR.
fn read_some(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match file.read(buf) {
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// Store one file. Returns whether it was stored: a file that can't be opened,
/// or whose first read fails, is left out with a warning.
fn encode_file<T: pxar::encoder::SeqWrite>(
    encoder: &mut Encoder<'_, T>,
    real: &Path,
    logical: &str,
    name: &str,
    md: &std::fs::Metadata,
    ctx: &mut WalkContext,
) -> Result<bool> {
    let mut file = match open_for_backup(real) {
        Ok(f) => f,
        Err(err) => {
            ctx.warn(format!("unable to open {logical}: {err}"));
            return Ok(false);
        }
    };
    // Size from the open handle (VSS: frozen; live: best effort).
    let size = file.metadata().map(|m| m.len()).unwrap_or(md.len());

    // Read the first block before committing the entry, so a file that can't
    // be read at all (locked range, cloud file that can't be downloaded) is
    // skipped instead of being stored as zeros.
    let mut buf = std::mem::take(&mut ctx.buf);
    let first_want = size.min(buf.len() as u64) as usize;
    let first = read_some(&mut file, &mut buf[..first_want]);
    ctx.buf = buf;
    let first = match first {
        Ok(n) => n,
        Err(err) => {
            ctx.warn(format!("unable to read {logical}: {err}"));
            return Ok(false);
        }
    };

    let xattrs = windows_xattrs(Some(md), Some(&file), real, logical, true, ctx);
    let meta = file_metadata(md, xattrs);

    let mut out = encoder.create_file(&meta, name, size)?;
    out.write_all(&ctx.buf[..first])?;
    let mut remaining = size - first as u64;
    ctx.stats.bytes += first as u64;
    let mut read_error = None;
    let mut eof = first == 0;
    while remaining > 0 && !eof {
        if ctx.cancel.load(Ordering::Relaxed) {
            // Must still write the declared size to keep the encoder consistent,
            // but the archive is discarded anyway: fail fast.
            bail!("backup cancelled");
        }
        let want = remaining.min(ctx.buf.len() as u64) as usize;
        let n = match read_some(&mut file, &mut ctx.buf[..want]) {
            Ok(0) => {
                eof = true;
                continue;
            }
            Ok(n) => n,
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
    Ok(true)
}

/// Encoder output type used by the job (pxar over a chunking writer).
pub type ArchiveWriter<'a, W> = StandardWriter<&'a mut W>;

#[cfg(test)]
mod tests {
    use super::*;
    use pbs_client::chunker::ChunkingWriter;
    use std::collections::HashMap;
    use std::io::Read;

    struct Seen {
        path: String,
        kind: &'static str,
        xattrs: HashMap<String, Vec<u8>>,
        content: Vec<u8>,
        target: String,
    }

    fn encode_tree(root: &Path, options: WalkOptions) -> (WalkStats, Vec<Seen>) {
        let excluder = Excluder::new(&BackupConfig::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let progress = Mutex::new(Progress::default());
        let mut catalog = CatalogWriter::new();
        catalog.start_directory("test.pxar.didx");
        let mut ctx = WalkContext::new(&excluder, &cancel, &progress, catalog).with_options(options);

        let mut chunks: Vec<Vec<u8>> = Vec::new();
        {
            let mut writer = ChunkingWriter::new(64 * 1024, |c| {
                chunks.push(c);
                Ok(())
            });
            let logical = crate::exclude::normalize(&root.to_string_lossy());
            encode_archive(&mut writer, &long_path(root), &logical, &mut ctx).unwrap();
            writer.finish().unwrap();
        }
        ctx.catalog.end_directory().unwrap();
        assert!(ctx.catalog.finish().unwrap().len() > 16);

        let data = chunks.concat();
        let mut dec = pxar::decoder::Decoder::from_std(pxar::PxarVariant::Unified(&data[..])).unwrap();
        let mut seen = Vec::new();
        while let Some(entry) = dec.next() {
            let entry = entry.unwrap();
            let path = entry.path().to_string_lossy().replace('\\', "/");
            let xattrs = entry
                .metadata()
                .xattrs
                .iter()
                .map(|x| (x.name().to_string_lossy().into_owned(), x.value().to_vec()))
                .collect();
            let (kind, target) = match entry.kind() {
                pxar::EntryKind::File { .. } => ("file", String::new()),
                pxar::EntryKind::Directory => ("dir", String::new()),
                pxar::EntryKind::Symlink(l) => ("link", l.as_os_str().to_string_lossy().into_owned()),
                _ => ("other", String::new()),
            };
            let mut content = Vec::new();
            if kind == "file" {
                dec.contents().unwrap().unwrap().read_to_end(&mut content).unwrap();
                if let pxar::EntryKind::File { size, .. } = entry.kind() {
                    assert_eq!(content.len() as u64, *size);
                }
            }
            seen.push(Seen { path, kind, xattrs, content, target });
        }
        (ctx.stats, seen)
    }

    fn find<'a>(seen: &'a [Seen], suffix: &str) -> &'a Seen {
        let names: Vec<_> = seen.iter().map(|s| s.path.as_str()).collect();
        seen.iter().find(|s| s.path.ends_with(suffix)).unwrap_or_else(|| panic!("{suffix} not in {names:?}"))
    }

    fn test_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("pbs-agent-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn encode_and_decode_tree() {
        let root = test_dir("tree");
        std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
        std::fs::write(root.join("a.txt"), b"hello").unwrap();
        std::fs::write(root.join("sub/b.bin"), vec![42u8; 3 * 1024 * 1024 + 17]).unwrap();
        std::fs::write(root.join("sub/deeper/c.txt"), b"").unwrap();
        std::fs::write(root.join("skip.tmp"), b"excluded").unwrap();

        let (stats, seen) = encode_tree(&root, WalkOptions::default());
        assert_eq!(stats.files, 3);
        assert_eq!(stats.dirs, 2);
        assert_eq!(stats.skipped, 1);
        assert_eq!(stats.errors, 0);
        assert_eq!(find(&seen, "/a.txt").content, b"hello");
        assert!(find(&seen, "sub/b.bin").content.iter().all(|&b| b == 42));
        assert!(find(&seen, "sub/deeper/c.txt").content.is_empty());
        assert!(!seen.iter().any(|s| s.path.contains("skip.tmp")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_metadata_streams_and_junctions() {
        let root = test_dir("meta");
        std::fs::create_dir_all(root.join("target/inner")).unwrap();
        std::fs::write(root.join("target/inner/x.txt"), b"x").unwrap();
        std::fs::write(root.join("doc.txt"), b"main data").unwrap();
        std::fs::write(winmeta::stream_path(&root.join("doc.txt"), "Zone.Identifier"), b"[ZoneTransfer]\r\nZoneId=3\r\n")
            .unwrap();
        std::fs::write(winmeta::stream_path(&root.join("doc.txt"), "big"), vec![1u8; 70 * 1024]).unwrap();
        std::fs::write(winmeta::stream_path(&root.join("target"), "dirstream"), b"on a dir").unwrap();
        // A junction needs no elevation, unlike a symlink.
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(root.join("junction"))
            .arg(root.join("target"))
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());

        let (stats, seen) = encode_tree(&root, WalkOptions::default());

        let doc = find(&seen, "/doc.txt");
        assert_eq!(doc.kind, "file");
        assert_eq!(doc.content, b"main data");
        assert_eq!(doc.xattrs["user.Zone.Identifier"], b"[ZoneTransfer]\r\nZoneId=3\r\n");
        assert!(!doc.xattrs.contains_key("user.big"), "oversized stream must be skipped");
        let sd = &doc.xattrs[winmeta::XATTR_ACL];
        assert!(sd.len() >= 20 && sd[0] == 1, "self-relative SD revision 1");
        assert_eq!(doc.xattrs[winmeta::XATTR_ATTRIB].len(), 4);
        assert_eq!(doc.xattrs[winmeta::XATTR_CRTIME].len(), 8);

        assert_eq!(find(&seen, "/target").xattrs["user.dirstream"], b"on a dir");

        let junction = find(&seen, "/junction");
        assert_eq!(junction.kind, "link");
        let expected = crate::exclude::normalize(&root.join("target").to_string_lossy());
        assert!(junction.target.eq_ignore_ascii_case(&expected), "{} vs {expected}", junction.target);
        let reparse = &junction.xattrs[winmeta::XATTR_REPARSE];
        assert_eq!(u32::from_le_bytes(reparse[0..4].try_into().unwrap()), winmeta::IO_REPARSE_TAG_MOUNT_POINT);
        // Not followed: the target's contents appear once, under target/.
        assert_eq!(seen.iter().filter(|s| s.path.ends_with("/x.txt")).count(), 1);

        assert_eq!(stats.links, 1);
        assert_eq!(stats.errors, 1, "only the oversized stream warning");

        // Everything off: plain files, link skipped.
        let off = WalkOptions { acls: false, streams: false, symlinks: false, ..WalkOptions::default() };
        let (stats, seen) = encode_tree(&root, off);
        let doc = find(&seen, "/doc.txt");
        assert!(!doc.xattrs.contains_key(winmeta::XATTR_ACL));
        assert!(!doc.xattrs.contains_key("user.Zone.Identifier"));
        assert!(doc.xattrs.contains_key(winmeta::XATTR_ATTRIB));
        assert!(!seen.iter().any(|s| s.path.ends_with("/junction")));
        assert_eq!((stats.links, stats.errors), (0, 0));

        let _ = std::fs::remove_dir_all(&root);
    }
}
