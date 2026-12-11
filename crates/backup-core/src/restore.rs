//! Restore: browse a snapshot's file archives and write files back, with the
//! Windows metadata stored by `encode.rs` (see `winmeta.rs` for the names).
//!
//! An archive is read with pxar's random-access [`Accessor`] over
//! [`RemoteArchive`], which maps archive offsets to chunks through the
//! `.didx` index and downloads chunks over a reader session as needed (with a
//! small cache and read-ahead). All of it is blocking: call it from a plain
//! thread or `spawn_blocking`, never from async code.
//!
//! Names from the archive are checked before they are used as paths: a
//! component may not be `.`/`..` or contain a separator, a colon or NUL.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Context;
use std::time::Instant;

use anyhow::{Context as _, Result, anyhow, bail};
use pxar::EntryKind;
use pxar::accessor::sync::{Accessor, FileEntry};
use pxar::accessor::{MaybeReady, ReadAt, ReadAtOperation};
use tracing::{info, warn};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, IsValidSecurityDescriptor, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SetKernelObjectSecurity,
};
use windows::Win32::Storage::FileSystem::{
    FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FileBasicInfo, SetFileInformationByHandle,
};
use windows::Win32::System::IO::DeviceIoControl;

use agent_common::config::Config;
use agent_common::ipc::{EntryType, RestoreEntry};
use agent_common::state::{RestoreProgress, RestoreStats};
use pbs_client::index::DynamicEntry;
use pbs_client::{Manifest, PbsClient, ReaderSession, ServerParams};

use crate::ntfile;
use crate::win::long_path;
use crate::winmeta;

/// The reader type all accessors here use.
pub type SharedReader = Arc<dyn ReadAt + Send + Sync + 'static>;
pub type ArchiveAccessor = Accessor<SharedReader>;
type Entry = FileEntry<SharedReader>;

/// Chunks kept in memory per archive (about 4 MiB each on average).
const CHUNK_CACHE: usize = 8;
/// Chunks fetched ahead while restoring (sequential reads).
pub const RESTORE_READ_AHEAD: usize = 3;
const COPY_BUF: usize = 1024 * 1024;
const MAX_WARNINGS: usize = 20;
const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
/// Attributes that can simply be set again: read-only, hidden, system,
/// archive, temporary, not content indexed. (Not reparse, cloud, sparse or
/// compression state, which describe how the data was stored.)
const SETTABLE_ATTRIBUTES: u32 = 0x1 | 0x2 | 0x4 | 0x20 | 0x100 | 0x2000;
/// 100 ns ticks between 1601-01-01 and 1970-01-01.
const UNIX_EPOCH_AS_FILETIME: i64 = 116_444_736_000_000_000;

/// Keeps a runtime alive for as long as any session or archive uses it.
struct RuntimeGuard(Option<tokio::runtime::Runtime>);

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        // Safe to drop from async code too (unlike dropping a Runtime).
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

impl RuntimeGuard {
    fn rt(&self) -> &tokio::runtime::Runtime {
        self.0.as_ref().expect("runtime alive")
    }
}

/// A snapshot opened for reading.
pub struct RemoteSnapshot {
    // Field order matters for drop: the session before the runtime.
    session: Arc<ReaderSession>,
    manifest: Manifest,
    rt: Arc<RuntimeGuard>,
    pub backup_time: i64,
}

impl RemoteSnapshot {
    /// Open snapshot `backup_time` of this computer's backup group.
    pub fn open(cfg: &Config, backup_time: i64) -> Result<Self> {
        let params = ServerParams::from_config(&cfg.server, cfg.server.secret()?)?;
        let client = PbsClient::new(params)?;
        let backup_id = cfg.backup.effective_backup_id();
        let rt = Arc::new(RuntimeGuard(Some(
            tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?,
        )));
        let (session, manifest) = rt.rt().block_on(async {
            let session = ReaderSession::start(&client, crate::BACKUP_TYPE, &backup_id, backup_time).await?;
            let manifest = session.manifest().await?;
            Ok::<_, anyhow::Error>((session, manifest))
        })?;
        Ok(Self { session: Arc::new(session), manifest, rt, backup_time })
    }

    /// File archives in the snapshot (`*.pxar.didx`).
    pub fn archives(&self) -> Vec<String> {
        self.manifest.files.iter().map(|f| f.filename.clone()).filter(|n| n.ends_with(".pxar.didx")).collect()
    }

    /// Open one archive for random access. `read_ahead`: chunks to fetch
    /// beyond the one needed (0 for browsing, [`RESTORE_READ_AHEAD`] for restoring).
    pub fn open_archive(&self, archive: &str, read_ahead: usize) -> Result<ArchiveAccessor> {
        if !archive.ends_with(".pxar.didx") {
            bail!("{archive} is not a file archive");
        }
        let index = self.rt.rt().block_on(self.session.dynamic_index(&self.manifest, archive))?;
        let size = index.last().map_or(0, |e| e.end);
        let reader: SharedReader = Arc::new(RemoteArchive {
            session: self.session.clone(),
            rt: self.rt.clone(),
            index,
            read_ahead,
            cache: Mutex::new(ChunkCache::default()),
        });
        Ok(Accessor::new(pxar::PxarVariant::Unified(reader), size)?)
    }
}

#[derive(Default)]
struct ChunkCache {
    map: HashMap<usize, Arc<Vec<u8>>>,
    order: VecDeque<usize>,
}

impl ChunkCache {
    fn get(&mut self, i: usize) -> Option<Arc<Vec<u8>>> {
        let data = self.map.get(&i)?.clone();
        self.order.retain(|x| *x != i);
        self.order.push_back(i);
        Some(data)
    }

    fn insert(&mut self, i: usize, data: Arc<Vec<u8>>) {
        if self.map.insert(i, data).is_none() {
            self.order.push_back(i);
        }
        while self.order.len() > CHUNK_CACHE {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

/// An archive's byte stream, backed by chunks on the server.
struct RemoteArchive {
    session: Arc<ReaderSession>,
    rt: Arc<RuntimeGuard>,
    index: Vec<DynamicEntry>,
    read_ahead: usize,
    cache: Mutex<ChunkCache>,
}

impl RemoteArchive {
    fn chunk_start(&self, i: usize) -> u64 {
        if i == 0 { 0 } else { self.index[i - 1].end }
    }

    fn chunk(&self, i: usize) -> io::Result<Arc<Vec<u8>>> {
        let mut wanted = vec![i];
        {
            let mut cache = self.cache.lock().unwrap();
            if let Some(data) = cache.get(i) {
                return Ok(data);
            }
            let last = (i + self.read_ahead).min(self.index.len() - 1);
            wanted.extend((i + 1..=last).filter(|j| !cache.map.contains_key(j)));
        }
        let jobs: Vec<(usize, [u8; 32])> = wanted.iter().map(|j| (*j, self.index[*j].digest)).collect();
        let session = self.session.clone();
        let results = self.rt.rt().block_on(async move {
            let mut set = tokio::task::JoinSet::new();
            for (j, digest) in jobs {
                let session = session.clone();
                set.spawn(async move { (j, session.chunk(&digest).await) });
            }
            let mut out = Vec::new();
            while let Some(res) = set.join_next().await {
                out.push(res);
            }
            out
        });
        let mut cache = self.cache.lock().unwrap();
        let mut wanted_data = None;
        for res in results {
            let (j, data) = res.map_err(io::Error::other)?;
            match data {
                Ok(data) => {
                    let expected = self.index[j].end - self.chunk_start(j);
                    if data.len() as u64 != expected {
                        return Err(io::Error::other(format!("chunk {j} has {} bytes, the index says {expected}", data.len())));
                    }
                    let data = Arc::new(data);
                    if j == i {
                        wanted_data = Some(data.clone());
                    }
                    cache.insert(j, data);
                }
                Err(err) if j == i => return Err(io::Error::other(format!("{err:#}"))),
                Err(_) => {} // read-ahead only; it is retried when needed
            }
        }
        wanted_data.ok_or_else(|| io::Error::other("chunk download went missing"))
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let size = self.index.last().map_or(0, |e| e.end);
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let i = self.index.partition_point(|e| e.end <= offset);
        let data = self.chunk(i)?;
        let at = (offset - self.chunk_start(i)) as usize;
        let n = buf.len().min(data.len() - at);
        buf[..n].copy_from_slice(&data[at..at + n]);
        Ok(n)
    }
}

impl ReadAt for RemoteArchive {
    fn start_read_at<'a>(
        self: Pin<&'a Self>,
        _cx: &mut Context,
        buf: &'a mut [u8],
        offset: u64,
    ) -> MaybeReady<io::Result<usize>, ReadAtOperation<'a>> {
        MaybeReady::Ready(self.get_ref().read_at(buf, offset))
    }

    fn poll_complete<'a>(
        self: Pin<&'a Self>,
        _op: ReadAtOperation<'a>,
    ) -> MaybeReady<io::Result<usize>, ReadAtOperation<'a>> {
        MaybeReady::Ready(Err(io::Error::other("unexpected poll_complete on a blocking reader")))
    }
}

// ---------------------------------------------------------------- browsing

/// Split an archive path (`a/b/c`) into checked components.
fn components(path: &str) -> Result<Vec<&str>> {
    path.split('/').filter(|c| !c.is_empty()).map(|c| check_name(c).map(|_| c)).collect()
}

/// A name from the archive that is safe to use as one path component.
fn check_name(name: &str) -> Result<()> {
    if name == "." || name == ".." || name.contains(['\\', '/', ':', '\0']) {
        bail!("refusing unsafe name {name:?} in the backup");
    }
    Ok(())
}

fn lookup(acc: &ArchiveAccessor, path: &str) -> Result<Entry> {
    let parts = components(path)?;
    let root = acc.open_root()?;
    if parts.is_empty() {
        return Ok(root.lookup_self()?);
    }
    root.lookup(parts.join("/"))?.ok_or_else(|| anyhow!("{path} is not in this backup"))
}

fn entry_type(kind: &EntryKind) -> EntryType {
    match kind {
        EntryKind::Directory => EntryType::Dir,
        EntryKind::File { .. } => EntryType::File,
        EntryKind::Symlink(_) => EntryType::Link,
        _ => EntryType::Other,
    }
}

/// The contents of folder `path` (`/` separated, empty = top): folders first, then by name.
pub fn list_dir(acc: &ArchiveAccessor, path: &str) -> Result<Vec<RestoreEntry>> {
    let entry = lookup(acc, path)?;
    if !matches!(entry.kind(), EntryKind::Directory) {
        bail!("{path} is not a folder");
    }
    let dir = entry.enter_directory()?;
    let mut out = Vec::new();
    for item in dir.read_dir() {
        let e = item?.decode_entry()?;
        out.push(RestoreEntry {
            name: e.file_name().to_string_lossy().into_owned(),
            kind: entry_type(e.kind()),
            size: match e.kind() {
                EntryKind::File { size, .. } => *size,
                _ => 0,
            },
            mtime: e.metadata().stat.mtime.secs,
        });
    }
    out.sort_by(|a, b| {
        (a.kind != EntryType::Dir)
            .cmp(&(b.kind != EntryType::Dir))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(out)
}

// ---------------------------------------------------------------- restoring
//
// Everything below the destination folder is opened *relative to an open
// folder handle* (see `ntfile.rs`), never by path, and links are never
// followed. A folder that was checked is held open (without FILE_SHARE_DELETE)
// while its contents are written, so nothing can swap a junction in for it.

/// Where restored items go.
#[derive(Debug, Clone)]
pub enum Destination {
    /// The folder the archive was made from: `a/b` goes to `<root>\a\b`.
    Original(PathBuf),
    /// A folder: each selected item goes in by its name (`a/b` to `<folder>\b`).
    Folder(PathBuf),
}

#[derive(Debug, Clone, Copy)]
pub struct RestoreOptions {
    /// Replace existing files and links (otherwise they are left alone).
    pub overwrite: bool,
    /// Apply the stored owner and ACL.
    pub permissions: bool,
}

#[derive(Debug, Default)]
pub struct RestoreOutcome {
    pub stats: RestoreStats,
    pub warnings: Vec<String>,
}

/// An open folder in the destination, and its path for messages.
pub(crate) struct Dir {
    file: File,
    path: PathBuf,
}

impl Dir {
    /// The destination folder itself, created if missing. Its path is the
    /// administrator's choice, but it must not lead somewhere else through a
    /// link: someone who can rename a folder on the way could otherwise point
    /// it at C:\Windows.
    pub(crate) fn open_base(path: &Path) -> Result<Dir> {
        let path = std::path::absolute(path).with_context(|| format!("invalid folder {}", path.display()))?;
        let long = long_path(&path);
        std::fs::create_dir_all(&long).with_context(|| format!("unable to create {}", path.display()))?;
        let file = OpenOptions::new()
            .access_mode(ntfile::DIR_ACCESS)
            .share_mode(ntfile::SHARE_READ | ntfile::SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(&long)
            .with_context(|| format!("unable to open {}", path.display()))?;
        if ntfile::info(&file)?.attributes & ntfile::FILE_ATTRIBUTE_DIRECTORY == 0 {
            bail!("{} is not a folder", path.display());
        }
        let real = ntfile::final_path(&file).with_context(|| format!("unable to resolve {}", path.display()))?;
        if !ntfile::same_path(&real, &long) {
            bail!(
                "{} leads to {} through a link; not restoring through it (choose that folder directly)",
                path.display(),
                real.display()
            );
        }
        Ok(Dir { file, path })
    }

    /// Folder `name` inside this one, created if missing. Refuses links.
    fn child(&self, name: &str) -> Result<Dir> {
        let path = self.path.join(name);
        let file = ntfile::open_at(
            &self.file,
            name,
            ntfile::DIR_ACCESS,
            ntfile::SHARE_READ | ntfile::SHARE_WRITE,
            ntfile::FILE_OPEN_IF,
            ntfile::FILE_DIRECTORY_FILE,
        )
        .map_err(|err| match err.raw_os_error() {
            Some(267) => anyhow!("{} exists and is not a folder", path.display()), // ERROR_DIRECTORY
            _ => anyhow!("unable to create {}: {err}", path.display()),
        })?;
        if ntfile::info(&file)?.attributes & ntfile::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!("{} is a link; not restoring through it", path.display());
        }
        Ok(Dir { file, path })
    }

    /// The existing item `name` (file, folder or link) itself, if there is one.
    fn existing(&self, name: &str) -> Result<Option<File>> {
        let access = ntfile::FILE_READ_ATTRIBUTES | ntfile::FILE_WRITE_ATTRIBUTES;
        match ntfile::open_at(&self.file, name, access, ntfile::SHARE_ALL, ntfile::FILE_OPEN, 0) {
            Ok(f) => Ok(Some(f)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("unable to open {}", self.path.join(name).display())),
        }
    }

    /// Create `name` as a new, empty file or folder (fails if it exists).
    fn create(&self, name: &str, dir: bool) -> Result<File> {
        let (access, options) = if dir {
            (ntfile::DIR_ACCESS | ntfile::FILE_WRITE_ATTRIBUTES, ntfile::FILE_DIRECTORY_FILE)
        } else {
            (ntfile::FILE_WRITE | ntfile::FILE_READ_ATTRIBUTES, ntfile::FILE_NON_DIRECTORY_FILE)
        };
        ntfile::open_at(&self.file, name, access, ntfile::SHARE_READ, ntfile::FILE_CREATE, options)
            .with_context(|| format!("unable to create {}", self.path.join(name).display()))
    }
}

/// Make an existing item deletable and delete it (through its handle).
fn delete_existing(f: &File, path: &Path) -> Result<()> {
    let info = ntfile::info(f)?;
    if info.attributes & ntfile::FILE_ATTRIBUTE_READONLY != 0 {
        let _ = ntfile::set_attributes(f, info.attributes & !ntfile::FILE_ATTRIBUTE_READONLY);
    }
    ntfile::reopen(f, ntfile::DELETE | ntfile::FILE_READ_ATTRIBUTES, ntfile::SHARE_ALL)
        .and_then(|d| ntfile::delete(&d))
        .with_context(|| format!("unable to replace {}", path.display()))
}

struct Restorer<'a> {
    opts: RestoreOptions,
    cancel: &'a AtomicBool,
    progress: &'a Mutex<RestoreProgress>,
    out: RestoreOutcome,
    buf: Vec<u8>,
    last_report: Instant,
}

/// Restore `paths` (archive paths, `/` separated; `""` = the whole archive) to `dest`.
pub fn restore(
    acc: &ArchiveAccessor,
    paths: &[String],
    dest: &Destination,
    opts: RestoreOptions,
    cancel: &AtomicBool,
    progress: &Mutex<RestoreProgress>,
) -> Result<RestoreOutcome> {
    if crate::win::enable_restore_privilege() {
        info!("restore privilege enabled");
    }
    // Listing and opening folders whatever their ACLs.
    crate::win::enable_backup_privilege();
    let mut r = Restorer {
        opts,
        cancel,
        progress,
        out: RestoreOutcome::default(),
        buf: vec![0u8; COPY_BUF],
        last_report: Instant::now(),
    };
    for path in paths {
        let parts = components(path)?;
        let entry = lookup(acc, path)?;
        let (base, below): (&Path, &[&str]) = match dest {
            // Folders between the original root and the item are created as needed.
            Destination::Original(root) => (root, &parts[..parts.len().saturating_sub(1)]),
            Destination::Folder(folder) => (folder, &[]),
        };
        let mut parent = Dir::open_base(base)?;
        for part in below {
            parent = parent.child(part)?;
        }
        match parts.last() {
            Some(name) => r.restore_entry(&parent, name, &entry)?,
            None => {
                // The whole archive, into the folder itself.
                if !matches!(entry.kind(), EntryKind::Directory) {
                    bail!("the top of the archive is not a folder");
                }
                r.restore_contents(&parent, &entry)?;
                r.apply_metadata(&entry, &parent.file, &parent.path);
                r.out.stats.dirs += 1;
            }
        }
    }
    r.report(Path::new(""), true);
    Ok(r.out)
}

fn xattr<'e>(entry: &'e Entry, name: &str) -> Option<&'e [u8]> {
    entry.metadata().xattrs.iter().find(|x| x.name().to_bytes() == name.as_bytes()).map(|x| x.value())
}

fn xattr_u32(entry: &Entry, name: &str) -> Option<u32> {
    xattr(entry, name).and_then(|v| v.try_into().ok()).map(u32::from_le_bytes)
}

impl Restorer<'_> {
    fn warn(&mut self, msg: String) {
        warn!("{msg}");
        self.out.stats.errors += 1;
        if self.out.warnings.len() < MAX_WARNINGS {
            self.out.warnings.push(msg);
        }
    }

    fn check_cancel(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            bail!("restore cancelled");
        }
        Ok(())
    }

    fn report(&mut self, path: &Path, force: bool) {
        if force || self.last_report.elapsed().as_millis() >= 250 {
            self.last_report = Instant::now();
            let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
            if !path.as_os_str().is_empty() {
                p.current_path = path.display().to_string();
            }
            p.stats = self.out.stats.clone();
        }
    }

    /// Restore one entry as `name` in `parent`. Errors on entries below it
    /// become warnings; an error returned from here is about the entry itself
    /// (or cancellation).
    fn restore_entry(&mut self, parent: &Dir, name: &str, entry: &Entry) -> Result<()> {
        self.check_cancel()?;
        let target = parent.path.join(name);
        self.report(&target, false);
        match entry.kind() {
            EntryKind::Directory => {
                let dir = parent.child(name)?;
                self.restore_contents(&dir, entry)?;
                // After the contents, which change the folder's times.
                self.apply_metadata(entry, &dir.file, &dir.path);
                self.out.stats.dirs += 1;
                Ok(())
            }
            EntryKind::File { .. } => self.restore_file(parent, name, entry),
            EntryKind::Symlink(link) => self.restore_link(parent, name, entry, link.as_os_str()),
            _ => {
                self.out.stats.skipped += 1;
                info!("not restoring special file {}", target.display());
                Ok(())
            }
        }
    }

    fn restore_contents(&mut self, dir: &Dir, entry: &Entry) -> Result<()> {
        let contents = entry.enter_directory()?;
        for item in contents.read_dir() {
            let child = match item.and_then(|i| i.decode_entry()) {
                Ok(c) => c,
                Err(err) => {
                    self.warn(format!("unable to read an entry of {} from the backup: {err}", dir.path.display()));
                    continue;
                }
            };
            let name = child.file_name().to_string_lossy().into_owned();
            if let Err(err) = check_name(&name) {
                self.warn(format!("{err:#} (in {})", dir.path.display()));
                continue;
            }
            if let Err(err) = self.restore_entry(dir, &name, &child) {
                self.check_cancel()?;
                self.warn(format!("{}: {err:#}", dir.path.join(&name).display()));
            }
        }
        Ok(())
    }

    fn restore_file(&mut self, parent: &Dir, name: &str, entry: &Entry) -> Result<()> {
        let target = parent.path.join(name);
        let mut out = match parent.existing(name)? {
            None => parent.create(name, false)?,
            Some(_) if !self.opts.overwrite => {
                self.out.stats.skipped += 1;
                return Ok(());
            }
            Some(old) => {
                let info = ntfile::info(&old)?;
                let link = info.attributes & ntfile::FILE_ATTRIBUTE_REPARSE_POINT != 0;
                if info.attributes & ntfile::FILE_ATTRIBUTE_DIRECTORY != 0 && !link {
                    bail!("{} exists and is a folder", target.display());
                }
                if link || info.links > 1 {
                    // A link, or a file with other names (a hard link could be
                    // another name of a system file): replace the name itself,
                    // never write through it.
                    delete_existing(&old, &target)?;
                    drop(old);
                    parent.create(name, false)?
                } else {
                    if info.attributes & ntfile::FILE_ATTRIBUTE_READONLY != 0 {
                        ntfile::set_attributes(&old, info.attributes & !ntfile::FILE_ATTRIBUTE_READONLY)
                            .with_context(|| format!("unable to replace {}", target.display()))?;
                    }
                    let f = ntfile::reopen(&old, ntfile::FILE_WRITE | ntfile::FILE_READ_ATTRIBUTES, ntfile::SHARE_READ)
                        .with_context(|| format!("unable to replace {}", target.display()))?;
                    f.set_len(0).with_context(|| format!("unable to replace {}", target.display()))?;
                    f
                }
            }
        };
        let mut contents = entry.contents()?;
        let mut since_check = 0usize;
        loop {
            let n = contents.read(&mut self.buf).context("unable to read from the backup")?;
            if n == 0 {
                break;
            }
            out.write_all(&self.buf[..n]).with_context(|| format!("unable to write {}", target.display()))?;
            self.out.stats.bytes += n as u64;
            since_check += n;
            if since_check >= 8 * COPY_BUF {
                since_check = 0;
                self.check_cancel()?;
                self.report(&target, false);
            }
        }
        self.restore_streams(entry, &out, &target);
        // Times are set on a second handle after the writing one is closed,
        // so closing it can't update them again.
        let meta = self.metadata_handle(entry, &out);
        drop(out);
        match meta {
            Ok(m) => self.apply_metadata(entry, &m, &target),
            Err(err) => self.warn(format!("{}: unable to restore its attributes: {err}", target.display())),
        }
        self.out.stats.files += 1;
        Ok(())
    }

    fn restore_streams(&mut self, entry: &Entry, file: &File, target: &Path) {
        for x in &entry.metadata().xattrs {
            let name = x.name().to_string_lossy();
            let Some(stream) = name.strip_prefix(winmeta::XATTR_STREAM_PREFIX) else { continue };
            if stream.is_empty() || stream.contains(['\\', '/', ':', '\0']) {
                self.warn(format!("{}: skipped stream with unsafe name {stream:?}", target.display()));
                continue;
            }
            // Opened relative to the file's own handle: `:name`.
            let res = ntfile::open_at(
                file,
                &format!(":{stream}"),
                ntfile::FILE_WRITE,
                ntfile::SHARE_READ,
                ntfile::FILE_OVERWRITE_IF,
                ntfile::FILE_NON_DIRECTORY_FILE,
            )
            .and_then(|mut s| s.write_all(x.value()));
            if let Err(err) = res {
                self.warn(format!("{}: unable to restore stream {stream}: {err}", target.display()));
            }
        }
    }

    fn restore_link(&mut self, parent: &Dir, name: &str, entry: &Entry, link: &std::ffi::OsStr) -> Result<()> {
        let target = parent.path.join(name);
        if let Some(old) = parent.existing(name)? {
            if !self.opts.overwrite {
                self.out.stats.skipped += 1;
                return Ok(());
            }
            // Removes a link, a file or an empty folder; never a link's target.
            delete_existing(&old, &target)?;
        }
        let is_dir = xattr_u32(entry, winmeta::XATTR_ATTRIB).is_some_and(|a| a & FILE_ATTRIBUTE_DIRECTORY != 0);
        let data = match xattr(entry, winmeta::XATTR_REPARSE) {
            Some(data) => data.to_vec(),
            // No Windows data (e.g. an archive made on Linux): a plain symlink.
            None => symlink_reparse_data(&link.to_string_lossy().replace('/', "\\")),
        };
        let file = parent.create(name, is_dir)?;
        if let Err(err) = set_reparse_point(&file, &data) {
            // Don't leave an empty stand-in behind.
            let _ = ntfile::reopen(&file, ntfile::DELETE, ntfile::SHARE_ALL).and_then(|d| ntfile::delete(&d));
            return Err(err).with_context(|| format!("unable to create the link {}", target.display()));
        }
        match self.metadata_handle(entry, &file) {
            Ok(m) => {
                drop(file);
                self.apply_metadata(entry, &m, &target)
            }
            Err(err) => self.warn(format!("{}: unable to restore its attributes: {err}", target.display())),
        }
        self.out.stats.links += 1;
        Ok(())
    }

    /// A handle to change `file`'s owner, ACL, times and attributes.
    fn metadata_handle(&self, entry: &Entry, file: &File) -> io::Result<File> {
        let mut access = ntfile::FILE_WRITE_ATTRIBUTES;
        if self.opts.permissions && xattr(entry, winmeta::XATTR_ACL).is_some() {
            access |= ntfile::WRITE_DAC | ntfile::WRITE_OWNER;
        }
        ntfile::reopen(file, access, ntfile::SHARE_ALL)
    }

    /// Owner and ACL, times and attributes (in that order: read-only last).
    /// Failures are warnings. `file` must allow changing them (folders are
    /// opened again here; files come from `metadata_handle`).
    fn apply_metadata(&mut self, entry: &Entry, file: &File, target: &Path) {
        let owned;
        let file = if ntfile::info(file).is_ok_and(|i| i.attributes & ntfile::FILE_ATTRIBUTE_DIRECTORY != 0)
            && !xattr(entry, winmeta::XATTR_REPARSE).is_some()
        {
            match self.metadata_handle(entry, file) {
                Ok(f) => {
                    owned = f;
                    &owned
                }
                Err(err) => {
                    self.warn(format!("{}: unable to restore its attributes: {err}", target.display()));
                    return;
                }
            }
        } else {
            file
        };
        if let Some(sd) = xattr(entry, winmeta::XATTR_ACL).filter(|_| self.opts.permissions) {
            if let Err(err) = set_security(file, sd) {
                self.warn(format!("{}: unable to restore permissions: {err}", target.display()));
            }
        }
        let attrib = xattr_u32(entry, winmeta::XATTR_ATTRIB).map(|a| a & SETTABLE_ATTRIBUTES);
        let crtime = xattr(entry, winmeta::XATTR_CRTIME).and_then(|v| v.try_into().ok()).map(i64::from_le_bytes);
        let mtime = &entry.metadata().stat.mtime;
        let info = FILE_BASIC_INFO {
            CreationTime: crtime.unwrap_or(0),
            LastAccessTime: 0,
            LastWriteTime: mtime.secs * 10_000_000 + (mtime.nanos / 100) as i64 + UNIX_EPOCH_AS_FILETIME,
            ChangeTime: 0,
            // 0 = leave unchanged; NORMAL clears what an overwritten file had.
            FileAttributes: match attrib {
                Some(0) => FILE_ATTRIBUTE_NORMAL,
                Some(a) => a,
                None => 0,
            },
        };
        let res = unsafe {
            SetFileInformationByHandle(
                HANDLE(file.as_raw_handle()),
                FileBasicInfo,
                &info as *const _ as *const _,
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
        if let Err(err) = res {
            self.warn(format!("{}: unable to restore times and attributes: {err}", target.display()));
        }
    }
}

/// Apply a self-relative security descriptor (owner, group, DACL). Setting
/// another owner needs SeRestorePrivilege; without it, fall back to the DACL.
fn set_security(file: &File, sd: &[u8]) -> io::Result<()> {
    let psd = PSECURITY_DESCRIPTOR(sd.as_ptr() as *mut _);
    if !unsafe { IsValidSecurityDescriptor(psd) }.as_bool() {
        return Err(io::Error::other("the stored security descriptor is not valid"));
    }
    let h = HANDLE(file.as_raw_handle());
    let all = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    unsafe { SetKernelObjectSecurity(h, all, psd) }
        .or_else(|_| unsafe { SetKernelObjectSecurity(h, DACL_SECURITY_INFORMATION, psd) })
        .map_err(io::Error::other)
}

/// Turn an empty file or folder into the reparse point described by `data`
/// (a raw `REPARSE_DATA_BUFFER`, as stored in `system.ntfs_reparse_data`).
fn set_reparse_point(file: &File, data: &[u8]) -> io::Result<()> {
    if data.len() < 8 {
        return Err(io::Error::other("stored reparse data is too short"));
    }
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            FSCTL_SET_REPARSE_POINT,
            Some(data.as_ptr() as *const _),
            data.len() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .map_err(io::Error::other)
}

/// A symlink `REPARSE_DATA_BUFFER` pointing at `target` (Windows separators).
fn symlink_reparse_data(target: &str) -> Vec<u8> {
    const SYMLINK_FLAG_RELATIVE: u32 = 1;
    let absolute = Path::new(target).is_absolute();
    let subst: Vec<u16> = if absolute { format!(r"\??\{target}") } else { target.to_string() }.encode_utf16().collect();
    let print: Vec<u16> = target.encode_utf16().collect();
    let (s, p) = (subst.len() * 2, print.len() * 2);
    let mut v = Vec::with_capacity(20 + s + p);
    v.extend_from_slice(&winmeta::IO_REPARSE_TAG_SYMLINK.to_le_bytes());
    v.extend_from_slice(&((12 + s + p) as u16).to_le_bytes());
    v.extend_from_slice(&0u16.to_le_bytes());
    for x in [0, s, s, p] {
        v.extend_from_slice(&(x as u16).to_le_bytes());
    }
    v.extend_from_slice(&(if absolute { 0 } else { SYMLINK_FLAG_RELATIVE }).to_le_bytes());
    subst.iter().chain(&print).for_each(|c| v.extend_from_slice(&c.to_le_bytes()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CatalogWriter;
    use crate::encode::{WalkContext, WalkOptions, encode_archive};
    use crate::exclude::Excluder;
    use agent_common::config::BackupConfig;
    use agent_common::state::Progress;
    use std::os::windows::fs::MetadataExt;

    /// An in-memory archive, read through the same `SharedReader` type.
    struct Mem(Vec<u8>);

    impl ReadAt for Mem {
        fn start_read_at<'a>(
            self: Pin<&'a Self>,
            _cx: &mut Context,
            buf: &'a mut [u8],
            offset: u64,
        ) -> MaybeReady<io::Result<usize>, ReadAtOperation<'a>> {
            let data = &self.get_ref().0;
            if offset >= data.len() as u64 {
                return MaybeReady::Ready(Ok(0));
            }
            let at = offset as usize;
            let n = buf.len().min(data.len() - at);
            buf[..n].copy_from_slice(&data[at..at + n]);
            MaybeReady::Ready(Ok(n))
        }

        fn poll_complete<'a>(
            self: Pin<&'a Self>,
            _op: ReadAtOperation<'a>,
        ) -> MaybeReady<io::Result<usize>, ReadAtOperation<'a>> {
            unreachable!()
        }
    }

    fn test_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("pbs-agent-restore-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn encode(root: &Path) -> ArchiveAccessor {
        let excluder = Excluder::new(&BackupConfig::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let progress = Mutex::new(Progress::default());
        let mut catalog = CatalogWriter::new();
        catalog.start_directory("test.pxar.didx");
        let mut ctx = WalkContext::new(&excluder, &cancel, &progress, catalog).with_options(WalkOptions::default());
        let mut data = Vec::new();
        let logical = crate::exclude::normalize(&root.to_string_lossy());
        encode_archive(&mut data, &long_path(root), &logical, &mut ctx).unwrap();
        let size = data.len() as u64;
        let reader: SharedReader = Arc::new(Mem(data));
        Accessor::new(pxar::PxarVariant::Unified(reader), size).unwrap()
    }

    fn run(acc: &ArchiveAccessor, paths: &[&str], dest: Destination, overwrite: bool) -> RestoreOutcome {
        let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
        let opts = RestoreOptions { overwrite, permissions: true };
        restore(acc, &paths, &dest, opts, &AtomicBool::new(false), &Mutex::new(RestoreProgress::default())).unwrap()
    }

    #[test]
    fn browse_and_restore_tree() {
        let src = test_dir("src");
        std::fs::create_dir_all(src.join("docs/deep")).unwrap();
        std::fs::write(src.join("docs/a.txt"), b"alpha").unwrap();
        std::fs::write(src.join("docs/deep/b.bin"), vec![7u8; 3 * 1024 * 1024 + 5]).unwrap();
        std::fs::write(src.join("top.txt"), b"top").unwrap();
        std::fs::write(winmeta::stream_path(&src.join("docs/a.txt"), "Zone.Identifier"), b"[ZoneTransfer]").unwrap();
        let ro = src.join("docs/readonly.txt");
        std::fs::write(&ro, b"ro").unwrap();
        let mut perm = std::fs::metadata(&ro).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&ro, perm).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        File::options().write(true).open(src.join("top.txt")).unwrap().set_modified(old).unwrap();
        // A junction (needs no privilege), pointing into the tree.
        let junction = src.join("link");
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junction)
            .arg(src.join("docs"))
            .output()
            .unwrap();
        assert!(status.status.success());

        let acc = encode(&src);

        // Browsing.
        let top = list_dir(&acc, "").unwrap();
        let names: Vec<_> = top.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert_eq!(names, vec![("docs", EntryType::Dir), ("link", EntryType::Link), ("top.txt", EntryType::File)]);
        let docs = list_dir(&acc, "docs").unwrap();
        assert_eq!(docs.iter().find(|e| e.name == "a.txt").unwrap().size, 5);
        assert!(list_dir(&acc, "top.txt").is_err());
        assert!(list_dir(&acc, "../x").is_err());
        assert!(list_dir(&acc, "missing").is_err());

        // Everything, into a folder.
        let dst = test_dir("dst");
        let out = run(&acc, &[""], Destination::Folder(dst.clone()), false);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert_eq!(std::fs::read(dst.join("docs/a.txt")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(dst.join("docs/deep/b.bin")).unwrap().len(), 3 * 1024 * 1024 + 5);
        assert_eq!(std::fs::read(winmeta::stream_path(&dst.join("docs/a.txt"), "Zone.Identifier")).unwrap(), b"[ZoneTransfer]");
        assert!(std::fs::metadata(dst.join("docs/readonly.txt")).unwrap().permissions().readonly());
        assert_eq!(std::fs::metadata(dst.join("top.txt")).unwrap().modified().unwrap(), old);
        let link_md = std::fs::symlink_metadata(dst.join("link")).unwrap();
        assert!(link_md.file_attributes() & 0x400 != 0, "junction restored as a reparse point");
        assert_eq!(out.stats.files, 4);
        assert_eq!(out.stats.links, 1);

        // Existing files are left alone unless replacing is on.
        std::fs::write(dst.join("top.txt"), b"changed").unwrap();
        let out = run(&acc, &["top.txt", "docs/deep"], Destination::Folder(dst.clone()), false);
        assert_eq!(std::fs::read(dst.join("top.txt")).unwrap(), b"changed");
        assert_eq!(out.stats.skipped, 1, "top.txt exists");
        // A selected folder goes into the destination by name, too.
        assert!(dst.join("deep/b.bin").exists());
        let out = run(&acc, &["top.txt", "docs/readonly.txt"], Destination::Folder(dst.clone()), true);
        assert_eq!(std::fs::read(dst.join("top.txt")).unwrap(), b"top");
        assert_eq!(out.stats.files, 2, "{:?}", out.warnings);
        // Selected items go into the folder by name.
        assert!(dst.join("readonly.txt").exists());

        // Original location: paths keep their place below the root.
        let orig = test_dir("orig");
        run(&acc, &["docs/deep/b.bin"], Destination::Original(orig.clone()), false);
        assert!(orig.join("docs/deep/b.bin").exists());

        for d in [&src, &dst, &orig] {
            let _ = std::process::Command::new("cmd").args(["/c", "attrib", "-r", "/s"]).arg(d.join("*")).output();
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn never_writes_through_links() {
        let src = test_dir("links-src");
        std::fs::create_dir_all(src.join("docs")).unwrap();
        std::fs::write(src.join("docs/a.txt"), b"from backup").unwrap();
        std::fs::write(src.join("b.txt"), b"from backup").unwrap();
        let acc = encode(&src);

        // Where planted links point.
        let victim = test_dir("links-victim");
        std::fs::write(victim.join("a.txt"), b"precious").unwrap();
        std::fs::write(victim.join("b.txt"), b"precious").unwrap();
        let junction = |link: &Path, to: &Path| {
            let ok = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(link).arg(to).output().unwrap();
            assert!(ok.status.success());
        };

        // A junction in place of a parent folder, original location.
        let orig = test_dir("links-orig");
        junction(&orig.join("docs"), &victim);
        let paths = vec!["docs/a.txt".to_string()];
        let opts = RestoreOptions { overwrite: true, permissions: false };
        let progress = Mutex::new(RestoreProgress::default());
        let res = restore(&acc, &paths, &Destination::Original(orig.clone()), opts, &AtomicBool::new(false), &progress);
        assert!(res.is_err(), "must refuse to restore through a junction");
        assert_eq!(std::fs::read(victim.join("a.txt")).unwrap(), b"precious");

        // A junction in place of a restored folder.
        let dst = test_dir("links-dst");
        junction(&dst.join("docs"), &victim);
        let paths = vec!["docs".to_string()];
        let res = restore(&acc, &paths, &Destination::Folder(dst.clone()), opts, &AtomicBool::new(false), &progress);
        assert!(res.is_err(), "a selected folder that is a junction on disk is refused");
        assert_eq!(std::fs::read(victim.join("a.txt")).unwrap(), b"precious");
        let dst2 = test_dir("links-dst2");
        junction(&dst2.join("docs"), &victim);
        let out = run(&acc, &[""], Destination::Folder(dst2.clone()), true);
        assert!(out.stats.errors > 0, "the junction is reported");
        assert_eq!(std::fs::read(victim.join("a.txt")).unwrap(), b"precious");

        // A file symlink in place of a restored file is replaced, not followed
        // (symlinks need a privilege or developer mode; skip if unavailable).
        let dst3 = test_dir("links-dst3");
        if std::os::windows::fs::symlink_file(victim.join("b.txt"), dst3.join("b.txt")).is_ok() {
            run(&acc, &["b.txt"], Destination::Folder(dst3.clone()), true);
            assert_eq!(std::fs::read(victim.join("b.txt")).unwrap(), b"precious");
            assert!(!std::fs::symlink_metadata(dst3.join("b.txt")).unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read(dst3.join("b.txt")).unwrap(), b"from backup");
        }

        for d in [&src, &victim, &orig, &dst, &dst2, &dst3] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn never_writes_through_hard_links() {
        let src = test_dir("hard-src");
        std::fs::write(src.join("b.txt"), b"from backup").unwrap();
        let acc = encode(&src);
        let victim = test_dir("hard-victim");
        std::fs::write(victim.join("system.dll"), b"precious").unwrap();
        let dst = test_dir("hard-dst");
        std::fs::hard_link(victim.join("system.dll"), dst.join("b.txt")).unwrap();

        let out = run(&acc, &["b.txt"], Destination::Folder(dst.clone()), true);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert_eq!(std::fs::read(victim.join("system.dll")).unwrap(), b"precious", "the other name is untouched");
        assert_eq!(std::fs::read(dst.join("b.txt")).unwrap(), b"from backup");
        for d in [&src, &victim, &dst] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn refuses_a_destination_that_leads_elsewhere() {
        let src = test_dir("redirect-src");
        std::fs::write(src.join("a.txt"), b"from backup").unwrap();
        let acc = encode(&src);
        let victim = test_dir("redirect-victim");
        let root = test_dir("redirect-root");
        // The original location itself was swapped for a junction.
        let orig = root.join("Documents");
        let ok = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&orig).arg(&victim).output().unwrap();
        assert!(ok.status.success());
        let opts = RestoreOptions { overwrite: true, permissions: false };
        let progress = Mutex::new(RestoreProgress::default());
        let res = restore(&acc, &["a.txt".to_string()], &Destination::Original(orig), opts, &AtomicBool::new(false), &progress);
        assert!(res.is_err(), "must refuse a destination reached through a junction");
        assert!(!victim.join("a.txt").exists());
        for d in [&src, &victim, &root] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn open_folders_cannot_be_swapped() {
        let base = test_dir("held");
        std::fs::create_dir(base.join("docs")).unwrap();
        let dir = Dir::open_base(&base).unwrap();
        let docs = dir.child("docs").unwrap();
        // While the restore is inside, neither folder can be renamed away
        // (to put a junction at its name).
        assert!(std::fs::rename(base.join("docs"), base.join("moved")).is_err());
        let moved = base.with_file_name(format!("{}-moved", base.file_name().unwrap().to_string_lossy()));
        assert!(std::fs::rename(&base, &moved).is_err());
        drop((docs, dir));
        std::fs::rename(base.join("docs"), base.join("moved")).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn symlink_buffer_layout() {
        let data = symlink_reparse_data(r"..\docs");
        assert_eq!(
            winmeta::parse_link(&data),
            Some(winmeta::LinkTarget { kind: winmeta::LinkKind::Symlink { relative: true }, target: "../docs".into() })
        );
        let abs = winmeta::parse_link(&symlink_reparse_data(r"C:\Data")).unwrap();
        assert_eq!(abs.kind, winmeta::LinkKind::Symlink { relative: false });
        assert_eq!(abs.target, "C:/Data");
    }

    #[test]
    fn rejects_unsafe_names() {
        assert!(components("a/../b").is_err());
        assert!(components("a/b:c").is_err());
        assert!(components("a\\b").is_err());
        assert_eq!(components("/a//b/").unwrap(), vec!["a", "b"]);
    }
}
