//! The PBS backup protocol session (HTTP/1.1 upgrade -> HTTP/2).
//!
//! Upload pipeline per archive:
//! 1. `POST dynamic_index` -> writer id (`wid`)
//! 2. per chunk: if the digest is already known (previous snapshot or uploaded
//!    earlier in this session) it is only referenced; otherwise it is
//!    compressed and uploaded with `POST dynamic_chunk` (many in flight)
//! 3. chunk references are appended in stream order with `PUT dynamic_index`,
//!    each only after the uploads it depends on have completed
//! 4. `POST dynamic_close` with chunk count, size and index checksum

use std::collections::{HashSet, VecDeque};

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::blob;
use crate::http::{PbsClient, encode_query, parse_api_response};
use crate::index::{dynamic_index_csum, parse_dynamic_index};
use crate::manifest::{MANIFEST_BLOB_NAME, Manifest};

pub const PROTOCOL_ID: &str = "proxmox-backup-protocol-v1";
/// Average chunk size for file archives (same as proxmox-backup-client).
pub const ARCHIVE_CHUNK_SIZE: usize = 4 * 1024 * 1024;
/// Average chunk size for the catalog.
pub const CATALOG_CHUNK_SIZE: usize = 512 * 1024;
const APPEND_BATCH: usize = 256;

pub struct BackupSession {
    h2: h2::client::SendRequest<Bytes>,
    conn_task: JoinHandle<()>,
    pub backup_type: String,
    pub backup_id: String,
    pub backup_time: i64,
    known: HashSet<[u8; 32]>,
    finished: bool,
}

impl Drop for BackupSession {
    fn drop(&mut self) {
        // Dropping the connection without `finish` makes the server discard the snapshot.
        self.conn_task.abort();
    }
}

#[derive(Debug, Clone, Default)]
pub struct UploadStats {
    pub chunks: u64,
    pub new_chunks: u64,
    pub total_bytes: u64,
    pub new_bytes: u64,
    pub uploaded_bytes: u64,
    pub reused_bytes: u64,
}

impl UploadStats {
    pub fn add(&mut self, o: &UploadStats) {
        self.chunks += o.chunks;
        self.new_chunks += o.new_chunks;
        self.total_bytes += o.total_bytes;
        self.new_bytes += o.new_bytes;
        self.uploaded_bytes += o.uploaded_bytes;
        self.reused_bytes += o.reused_bytes;
    }
}

/// Result of a closed archive, to be recorded in the manifest.
#[derive(Debug, Clone)]
pub struct ArchiveResult {
    pub name: String,
    pub size: u64,
    pub csum: [u8; 32],
    pub stats: UploadStats,
}

impl BackupSession {
    /// Open a new backup snapshot `backup_type/backup_id/backup_time`.
    pub async fn start(client: &PbsClient, backup_type: &str, backup_id: &str, backup_time: i64) -> Result<Self> {
        let p = client.params();
        let mut q: Vec<(&str, String)> = vec![
            ("backup-type", backup_type.to_string()),
            ("backup-id", backup_id.to_string()),
            ("backup-time", backup_time.to_string()),
            ("store", p.datastore.clone()),
            ("debug", "false".into()),
            ("benchmark", "false".into()),
        ];
        if !p.namespace.is_empty() {
            q.push(("ns", p.namespace.clone()));
        }

        let tls = client.connect_tls().await?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(tls)).await.context("HTTP handshake failed")?;
        let upgrade_conn = tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });

        let req = Request::builder()
            .method("GET")
            .uri(format!("/api2/json/backup?{}", encode_query(&q)))
            .header("Host", client.host_header())
            .header("User-Agent", concat!("pbs-agent-windows/", env!("CARGO_PKG_VERSION")))
            .header("Authorization", client.auth_header())
            .header("Connection", "upgrade")
            .header("Upgrade", PROTOCOL_ID)
            .body(Full::new(Bytes::new()))?;

        let resp = tokio::time::timeout(crate::http::REQUEST_TIMEOUT, sender.send_request(req))
            .await
            .map_err(|_| anyhow!("backup protocol upgrade timed out"))??;
        if resp.status() != http::StatusCode::SWITCHING_PROTOCOLS {
            let status = resp.status();
            let body = http_body_util::BodyExt::collect(resp.into_body()).await?.to_bytes();
            parse_api_response(status, &body)?;
            bail!("server did not switch to the backup protocol (status {status})");
        }
        let upgraded = hyper::upgrade::on(resp).await.context("protocol upgrade failed")?;
        drop(upgrade_conn);

        let max_window = (1u32 << 31) - 2;
        let (h2, connection) = h2::client::Builder::new()
            .initial_connection_window_size(max_window)
            .initial_window_size(max_window)
            .max_frame_size(4 * 1024 * 1024)
            .handshake::<_, Bytes>(TokioIo::new(upgraded))
            .await
            .context("HTTP/2 handshake failed")?;
        let conn_task = tokio::spawn(async move {
            if let Err(err) = connection.await {
                debug!("backup connection closed: {err}");
            }
        });
        let h2 = h2.ready().await?;

        info!("started backup {backup_type}/{backup_id}/{backup_time} on {}", p.display());
        Ok(Self {
            h2,
            conn_task,
            backup_type: backup_type.into(),
            backup_id: backup_id.into(),
            backup_time,
            known: HashSet::new(),
            finished: false,
        })
    }

    fn request(method: &str, path: &str, query: &[(&str, String)], content_type: Option<&str>) -> Result<Request<()>> {
        let mut uri = format!("https://localhost:8007/{}", path.trim_start_matches('/'));
        if !query.is_empty() {
            let q = encode_query(query);
            if q.len() > 4096 {
                bail!("h2 query too large");
            }
            uri.push('?');
            uri.push_str(&q);
        }
        Ok(Request::builder()
            .method(method)
            .uri(uri)
            .header("Content-Type", content_type.unwrap_or("application/x-www-form-urlencoded"))
            .body(())?)
    }

    async fn send(
        h2: &h2::client::SendRequest<Bytes>,
        req: Request<()>,
        body: Option<Bytes>,
    ) -> Result<h2::client::ResponseFuture> {
        let mut h2 = h2.clone().ready().await.context("backup connection lost")?;
        match body {
            Some(data) => {
                let (resp, mut stream) = h2.send_request(req, false)?;
                stream.send_data(data, true)?;
                Ok(resp)
            }
            None => {
                let (resp, _) = h2.send_request(req, true)?;
                Ok(resp)
            }
        }
    }

    async fn read_body(resp: h2::client::ResponseFuture) -> Result<(http::StatusCode, Vec<u8>)> {
        let resp = resp.await.context("backup connection lost")?;
        let status = resp.status();
        let mut body = resp.into_body();
        let mut data = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk?;
            let _ = body.flow_control().release_capacity(chunk.len());
            data.extend_from_slice(&chunk);
        }
        Ok((status, data))
    }

    async fn json_response(resp: h2::client::ResponseFuture) -> Result<Value> {
        let (status, data) = Self::read_body(resp).await?;
        parse_api_response(status, &data)
    }

    async fn call(&self, method: &str, path: &str, query: &[(&str, String)], body: Option<Value>) -> Result<Value> {
        let (ct, body) = match body {
            Some(v) => (Some("application/json"), Some(Bytes::from(serde_json::to_vec(&v)?))),
            None => (None, None),
        };
        let req = Self::request(method, path, query, ct)?;
        let resp = Self::send(&self.h2, req, body).await?;
        Self::json_response(resp).await
    }

    async fn download(&self, path: &str, query: &[(&str, String)]) -> Result<Vec<u8>> {
        let req = Self::request("GET", path, query, None)?;
        let resp = Self::send(&self.h2, req, None).await?;
        let (status, data) = Self::read_body(resp).await?;
        if !status.is_success() {
            parse_api_response(status, &data)?;
            bail!("download of {path} failed with {status}");
        }
        Ok(data)
    }

    /// Manifest of the previous snapshot in this group, if any.
    pub async fn previous_manifest(&self) -> Result<Option<Manifest>> {
        let raw = match self.download("previous", &[("archive-name", MANIFEST_BLOB_NAME.to_string())]).await {
            Ok(raw) => raw,
            Err(err) => {
                debug!("no previous manifest: {err}");
                return Ok(None);
            }
        };
        let data = blob::decode(&raw).context("previous manifest blob")?;
        let manifest: Manifest = serde_json::from_slice(&data).context("previous manifest JSON")?;
        Ok(Some(manifest))
    }

    /// Download the previous snapshot's index for `archive` so its chunks can be
    /// referenced without re-uploading. Returns the number of known chunks.
    pub async fn register_previous_index(&mut self, archive: &str, previous: &Manifest) -> Result<usize> {
        let Some(info) = previous.lookup(archive) else {
            return Ok(0);
        };
        if info.crypt_mode != "none" {
            warn!("previous {archive} is encrypted - not reusing chunks");
            return Ok(0);
        }
        let raw = self.download("previous", &[("archive-name", archive.to_string())]).await?;
        let entries = parse_dynamic_index(&raw)?;
        let (csum, size) = dynamic_index_csum(&entries);
        if csum != info.csum || size != info.size {
            bail!("previous index {archive} does not match its manifest");
        }
        let before = self.known.len();
        self.known.extend(entries.iter().map(|e| e.digest));
        Ok(self.known.len() - before)
    }

    /// Upload a small file as blob (`*.blob`). Returns `(encoded size, sha256 of encoded blob)`.
    pub async fn upload_blob(&self, name: &str, data: &[u8]) -> Result<(u64, [u8; 32])> {
        if !name.ends_with(".blob") {
            bail!("blob name must end with .blob");
        }
        let raw = blob::encode(data, true)?;
        let size = raw.len() as u64;
        let csum = blob::sha256(&raw);
        let q = [("file-name", name.to_string()), ("encoded-size", size.to_string())];
        let req = Self::request("POST", "blob", &q, Some("application/octet-stream"))?;
        let resp = Self::send(&self.h2, req, Some(Bytes::from(raw))).await?;
        Self::json_response(resp).await.with_context(|| format!("upload of {name} failed"))?;
        Ok((size, csum))
    }

    /// Start a new dynamic index archive (`name` must end in `.didx`).
    pub async fn create_archive(&mut self, name: &str, max_inflight: usize) -> Result<ArchiveUpload<'_>> {
        if !name.ends_with(".didx") {
            bail!("archive name must end with .didx");
        }
        let wid = self
            .call("POST", "dynamic_index", &[("archive-name", name.to_string())], None)
            .await
            .with_context(|| format!("unable to create archive {name}"))?
            .as_u64()
            .ok_or_else(|| anyhow!("server returned no writer id"))?;
        Ok(ArchiveUpload {
            session: self,
            wid,
            name: name.to_string(),
            offset: 0,
            csum: Sha256::new(),
            queue: VecDeque::new(),
            in_flight: 0,
            batch_digests: Vec::new(),
            batch_offsets: Vec::new(),
            stats: UploadStats::default(),
            max_inflight: max_inflight.clamp(1, 64),
        })
    }

    /// Upload the manifest and commit the snapshot.
    pub async fn finish(mut self, manifest: &Manifest) -> Result<()> {
        let json = serde_json::to_vec_pretty(manifest)?;
        self.upload_blob(MANIFEST_BLOB_NAME, &json).await?;
        self.call("POST", "finish", &[], None).await.context("finishing the backup failed")?;
        self.finished = true;
        info!("backup {}/{}/{} finished", self.backup_type, self.backup_id, self.backup_time);
        Ok(())
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }
}

enum Pending {
    Upload { task: JoinHandle<Result<u64>>, start: u64, digest: [u8; 32] },
    Known { start: u64, digest: [u8; 32] },
}

/// An archive being uploaded. Feed it chunks in stream order, then `close`.
pub struct ArchiveUpload<'a> {
    session: &'a mut BackupSession,
    wid: u64,
    name: String,
    offset: u64,
    csum: Sha256,
    queue: VecDeque<Pending>,
    in_flight: usize,
    batch_digests: Vec<String>,
    batch_offsets: Vec<u64>,
    pub stats: UploadStats,
    max_inflight: usize,
}

impl ArchiveUpload<'_> {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Add the next chunk of the archive stream.
    pub async fn add_chunk(&mut self, data: Vec<u8>) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > blob::MAX_CHUNK_SIZE {
            bail!("chunk too large ({} bytes)", data.len());
        }
        let len = data.len() as u64;
        let digest = blob::chunk_digest(&data);
        let start = self.offset;
        self.offset += len;
        self.csum.update(self.offset.to_le_bytes());
        self.csum.update(digest);
        self.stats.chunks += 1;
        self.stats.total_bytes += len;

        if self.session.known.contains(&digest) {
            self.stats.reused_bytes += len;
            self.queue.push_back(Pending::Known { start, digest });
        } else {
            self.session.known.insert(digest);
            self.stats.new_chunks += 1;
            self.stats.new_bytes += len;
            let h2 = self.session.h2.clone();
            let wid = self.wid;
            let task = tokio::spawn(async move {
                let raw = tokio::task::spawn_blocking(move || blob::encode(&data, true)).await??;
                let encoded = raw.len() as u64;
                let q = [
                    ("wid", wid.to_string()),
                    ("digest", hex::encode(digest)),
                    ("size", len.to_string()),
                    ("encoded-size", encoded.to_string()),
                ];
                let req = BackupSession::request("POST", "dynamic_chunk", &q, Some("application/octet-stream"))?;
                let resp = BackupSession::send(&h2, req, Some(Bytes::from(raw))).await?;
                BackupSession::json_response(resp).await.context("chunk upload failed")?;
                Ok(encoded)
            });
            self.in_flight += 1;
            self.queue.push_back(Pending::Upload { task, start, digest });
        }
        self.drain(false).await
    }

    /// Move completed entries from the queue into append batches.
    async fn drain(&mut self, all: bool) -> Result<()> {
        loop {
            // Entries leave the queue strictly in stream order. An upload at the
            // front is awaited when forced (`all` / too many in flight) or done.
            let ready = match self.queue.front() {
                None => break,
                Some(Pending::Known { .. }) => true,
                Some(Pending::Upload { task, .. }) => {
                    all || self.in_flight > self.max_inflight || task.is_finished()
                }
            };
            if !ready {
                break;
            }
            match self.queue.pop_front().unwrap() {
                Pending::Known { start, digest } => self.push_append(start, digest),
                Pending::Upload { task, start, digest } => {
                    self.in_flight -= 1;
                    let encoded = task.await.map_err(|e| anyhow!("upload task failed: {e}"))??;
                    self.stats.uploaded_bytes += encoded;
                    self.push_append(start, digest);
                }
            }
            if self.batch_digests.len() >= APPEND_BATCH {
                self.flush_appends().await?;
            }
        }
        if all {
            self.flush_appends().await?;
        }
        Ok(())
    }

    fn push_append(&mut self, start: u64, digest: [u8; 32]) {
        self.batch_offsets.push(start);
        self.batch_digests.push(hex::encode(digest));
    }

    async fn flush_appends(&mut self) -> Result<()> {
        if self.batch_digests.is_empty() {
            return Ok(());
        }
        let body = json!({
            "wid": self.wid,
            "digest-list": std::mem::take(&mut self.batch_digests),
            "offset-list": std::mem::take(&mut self.batch_offsets),
        });
        self.session
            .call("PUT", "dynamic_index", &[], Some(body))
            .await
            .with_context(|| format!("appending chunks to {} failed", self.name))?;
        Ok(())
    }

    /// Finish the archive. Returns the values for the manifest.
    pub async fn close(mut self) -> Result<ArchiveResult> {
        self.drain(true).await?;
        let csum: [u8; 32] = std::mem::take(&mut self.csum).finalize().into();
        let q = [
            ("wid", self.wid.to_string()),
            ("chunk-count", self.stats.chunks.to_string()),
            ("size", self.offset.to_string()),
            ("csum", hex::encode(csum)),
        ];
        self.session
            .call("POST", "dynamic_close", &q, None)
            .await
            .with_context(|| format!("closing {} failed", self.name))?;
        Ok(ArchiveResult { name: self.name.clone(), size: self.offset, csum, stats: self.stats.clone() })
    }
}

impl Drop for ArchiveUpload<'_> {
    fn drop(&mut self) {
        for p in self.queue.drain(..) {
            if let Pending::Upload { task, .. } = p {
                task.abort();
            }
        }
    }
}
