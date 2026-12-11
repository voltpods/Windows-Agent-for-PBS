//! The PBS reader protocol session (HTTP/1.1 upgrade -> HTTP/2), used to
//! restore from a snapshot.
//!
//! `GET /api2/json/reader?backup-type=&backup-id=&backup-time=&store=[&ns=]`
//! with `Upgrade: proxmox-backup-reader-protocol-v1`, then on the h2 session:
//! * `GET download?file-name=<name>`: a file of the snapshot as stored
//!   (`index.json.blob` is a DataBlob, `.didx` is the raw index)
//! * `GET chunk?digest=<hex>`: one chunk, as a DataBlob
//!
//! Reading needs Datastore.Read, or Datastore.Backup on a group the token owns.

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use tokio::task::JoinHandle;
use tracing::info;

use crate::blob;
use crate::h2conn;
use crate::http::PbsClient;
use crate::index::{DynamicEntry, dynamic_index_csum, parse_dynamic_index};
use crate::manifest::{MANIFEST_BLOB_NAME, Manifest};

pub const READER_PROTOCOL_ID: &str = "proxmox-backup-reader-protocol-v1";

pub struct ReaderSession {
    h2: h2::client::SendRequest<Bytes>,
    conn_task: JoinHandle<()>,
}

impl Drop for ReaderSession {
    fn drop(&mut self) {
        self.conn_task.abort();
    }
}

impl ReaderSession {
    /// Open snapshot `backup_type/backup_id/backup_time` for reading.
    pub async fn start(client: &PbsClient, backup_type: &str, backup_id: &str, backup_time: i64) -> Result<Self> {
        let p = client.params();
        let mut q: Vec<(&str, String)> = vec![
            ("backup-type", backup_type.to_string()),
            ("backup-id", backup_id.to_string()),
            ("backup-time", backup_time.to_string()),
            ("store", p.datastore.clone()),
            ("debug", "false".into()),
        ];
        if !p.namespace.is_empty() {
            q.push(("ns", p.namespace.clone()));
        }
        let (h2, conn_task) = h2conn::upgrade(client, "reader", &q, READER_PROTOCOL_ID).await?;
        let h2 = h2.ready().await?;
        info!("opened snapshot {backup_type}/{backup_id}/{backup_time} on {} for reading", p.display());
        Ok(Self { h2, conn_task })
    }

    /// A file of the snapshot, as stored.
    pub async fn download(&self, file_name: &str) -> Result<Vec<u8>> {
        h2conn::get(&self.h2, "download", &[("file-name", file_name.to_string())])
            .await
            .with_context(|| format!("unable to download {file_name}"))
    }

    /// The snapshot's manifest.
    pub async fn manifest(&self) -> Result<Manifest> {
        let raw = self.download(MANIFEST_BLOB_NAME).await?;
        let data = blob::decode(&raw).context("manifest blob")?;
        serde_json::from_slice(&data).context("manifest JSON")
    }

    /// Download a dynamic index and check it against the manifest.
    pub async fn dynamic_index(&self, manifest: &Manifest, archive: &str) -> Result<Vec<DynamicEntry>> {
        let Some(info) = manifest.lookup(archive) else {
            bail!("the snapshot has no archive named {archive}");
        };
        if info.crypt_mode != "none" {
            bail!("{archive} is encrypted, which this agent can't read");
        }
        let raw = self.download(archive).await?;
        let entries = parse_dynamic_index(&raw)?;
        let (csum, size) = dynamic_index_csum(&entries);
        if csum != info.csum || size != info.size {
            bail!("index {archive} does not match its manifest");
        }
        Ok(entries)
    }

    /// One chunk's data, decoded and checked against its digest.
    pub async fn chunk(&self, digest: &[u8; 32]) -> Result<Vec<u8>> {
        let hex = hex::encode(digest);
        let raw = h2conn::get(&self.h2, "chunk", &[("digest", hex.clone())])
            .await
            .with_context(|| format!("unable to download chunk {hex}"))?;
        let data = blob::decode(&raw).with_context(|| format!("chunk {hex}"))?;
        if blob::chunk_digest(&data) != *digest {
            bail!("chunk {hex} has the wrong digest");
        }
        Ok(data)
    }
}
