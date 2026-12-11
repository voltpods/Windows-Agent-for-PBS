//! Connection handling and the regular (HTTP/1.1) REST API.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rustls::pki_types::ServerName;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use agent_common::config::ServerConfig;

use crate::tls::{TrustMode, client_config, describe_certificate};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

const TOKEN_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.');

/// Everything needed to talk to one PBS datastore.
#[derive(Clone)]
pub struct ServerParams {
    pub host: String,
    pub port: u16,
    pub datastore: String,
    pub namespace: String,
    pub auth_id: String,
    pub secret: String,
    pub trust: TrustMode,
}

impl ServerParams {
    pub fn from_config(cfg: &ServerConfig, secret: String) -> Result<Self> {
        let trust = if cfg.fingerprint.trim().is_empty() {
            TrustMode::System
        } else {
            TrustMode::Pinned(agent_common::util_fs::parse_fingerprint(&cfg.fingerprint)?)
        };
        Ok(Self {
            host: agent_common::config::normalize_host(&cfg.host),
            port: if cfg.port == 0 { 8007 } else { cfg.port },
            datastore: agent_common::config::normalize_datastore(&cfg.datastore),
            namespace: cfg.namespace.trim().trim_matches('/').to_string(),
            auth_id: cfg.auth_id.trim().to_string(),
            secret,
            trust,
        })
    }

    pub fn display(&self) -> String {
        format!("{}@{}:{}:{}", self.auth_id, self.host, self.port, self.datastore)
    }
}

/// Client for the PBS REST API. Each call uses its own short-lived connection.
#[derive(Clone)]
pub struct PbsClient {
    pub(crate) params: ServerParams,
    tls: Arc<rustls::ClientConfig>,
}

impl PbsClient {
    pub fn new(params: ServerParams) -> Result<Self> {
        let tls = client_config(&params.trust)?;
        Ok(Self { params, tls })
    }

    pub fn params(&self) -> &ServerParams {
        &self.params
    }

    pub(crate) async fn connect_tls(&self) -> Result<TlsStream<TcpStream>> {
        connect_tls(&self.params.host, self.params.port, self.tls.clone()).await
    }

    pub(crate) fn auth_header(&self) -> String {
        format!(
            "PBSAPIToken {}:{}",
            self.params.auth_id,
            utf8_percent_encode(&self.params.secret, TOKEN_ENCODE_SET)
        )
    }

    pub(crate) fn host_header(&self) -> String {
        if self.params.host.contains(':') && !self.params.host.starts_with('[') {
            format!("[{}]:{}", self.params.host, self.params.port)
        } else {
            format!("{}:{}", self.params.host, self.params.port)
        }
    }

    /// Perform one API call. `path` is relative to `/api2/json/`.
    pub async fn call(&self, method: &str, path: &str, query: &[(&str, String)], body: Option<Value>) -> Result<Value> {
        tokio::time::timeout(REQUEST_TIMEOUT, self.call_inner(method, path, query, body))
            .await
            .map_err(|_| anyhow!("request to {path} timed out"))?
    }

    async fn call_inner(&self, method: &str, path: &str, query: &[(&str, String)], body: Option<Value>) -> Result<Value> {
        let tls = self.connect_tls().await?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(tls)).await.context("HTTP handshake failed")?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut uri = format!("/api2/json/{}", path.trim_start_matches('/'));
        if !query.is_empty() {
            uri.push('?');
            uri.push_str(&encode_query(query));
        }
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("Host", self.host_header())
            .header("User-Agent", concat!("pbs-agent-windows/", env!("CARGO_PKG_VERSION")))
            .header("Authorization", self.auth_header())
            .header("Accept", "application/json");
        let body_bytes = match body {
            Some(v) => {
                builder = builder.header("Content-Type", "application/json");
                Bytes::from(serde_json::to_vec(&v)?)
            }
            None => Bytes::new(),
        };
        let req = builder.body(Full::new(body_bytes))?;
        let resp = sender.send_request(req).await.context("request failed")?;
        let status = resp.status();
        let data = resp.into_body().collect().await?.to_bytes();
        parse_api_response(status, &data)
    }

    /// `GET /version` - cheap authenticated call used by "Test connection".
    pub async fn version(&self) -> Result<String> {
        let v = self.call("GET", "version", &[], None).await?;
        Ok(format!(
            "{}.{}",
            v["version"].as_str().unwrap_or("?"),
            v["release"].as_str().unwrap_or("?")
        ))
    }

    /// Datastores the token can access.
    pub async fn list_datastores(&self) -> Result<Vec<String>> {
        let v = self.call("GET", "admin/datastore", &[], None).await?;
        Ok(v.as_array()
            .map(|a| a.iter().filter_map(|d| d["store"].as_str().map(String::from)).collect())
            .unwrap_or_default())
    }

    fn ns_query(&self, q: &mut Vec<(&'static str, String)>) {
        if !self.params.namespace.is_empty() {
            q.push(("ns", self.params.namespace.clone()));
        }
    }

    /// Snapshots of one backup group (newest first).
    pub async fn list_snapshots(&self, backup_type: &str, backup_id: &str) -> Result<Vec<SnapshotInfo>> {
        let mut q = vec![("backup-type", backup_type.to_string()), ("backup-id", backup_id.to_string())];
        self.ns_query(&mut q);
        let path = format!("admin/datastore/{}/snapshots", self.params.datastore);
        let v = self.call("GET", &path, &q, None).await?;
        let mut list: Vec<SnapshotInfo> = serde_json::from_value(v).unwrap_or_default();
        list.sort_by(|a, b| b.backup_time.cmp(&a.backup_time));
        Ok(list)
    }

    // Intentionally no prune/delete calls: agents never remove snapshots.
}

#[derive(Debug, Clone, serde::Deserialize, Default)]
#[serde(rename_all = "kebab-case", default)]
pub struct SnapshotInfo {
    pub backup_time: i64,
    pub size: Option<u64>,
    pub protected: bool,
    /// Files of the snapshot (objects with `filename`, or plain names).
    files: Vec<serde_json::Value>,
}

impl SnapshotInfo {
    /// Names of the files in the snapshot, e.g. `users.pxar.didx`.
    pub fn file_names(&self) -> Vec<String> {
        self.files
            .iter()
            .filter_map(|f| f.get("filename").and_then(|n| n.as_str()).or_else(|| f.as_str()))
            .map(String::from)
            .collect()
    }
}

pub(crate) fn encode_query(query: &[(&str, String)]) -> String {
    let mut s = form_urlencoded::Serializer::new(String::new());
    for (k, v) in query {
        s.append_pair(k, v);
    }
    s.finish()
}

/// Turn a PBS JSON response into its `data` member or a readable error.
pub(crate) fn parse_api_response(status: http::StatusCode, data: &[u8]) -> Result<Value> {
    let text = String::from_utf8_lossy(data);
    if status.is_success() {
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        let mut v: Value = serde_json::from_str(&text).context("invalid JSON from server")?;
        return Ok(v.get_mut("data").map(Value::take).unwrap_or(Value::Null));
    }
    // Error bodies are either JSON {"message": ...} / {"errors": ...} or plain text.
    let msg = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| {
            v.get("message").and_then(|m| m.as_str()).map(String::from).or_else(|| {
                v.get("errors").map(|e| e.to_string())
            })
        })
        .unwrap_or_else(|| text.trim().to_string());
    match status.as_u16() {
        401 => bail!("authentication failed (401): check the API token id and secret - {msg}"),
        403 => bail!("permission denied (403): the token lacks privileges on the datastore - {msg}"),
        _ => bail!("server returned {status}: {msg}"),
    }
}

pub(crate) async fn connect_tls(host: &str, port: u16, tls: Arc<rustls::ClientConfig>) -> Result<TlsStream<TcpStream>> {
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| anyhow!("connection to {host}:{port} timed out"))?
        .with_context(|| format!("unable to connect to {host}:{port}"))?;
    tcp.set_nodelay(true)?;
    let name = ServerName::try_from(host.to_string()).context("invalid server name")?;
    let tls = tokio::time::timeout(CONNECT_TIMEOUT, TlsConnector::from(tls).connect(name, tcp))
        .await
        .map_err(|_| anyhow!("TLS handshake with {host}:{port} timed out"))?
        .map_err(|err| {
            let s = err.to_string();
            if s.contains("UnknownIssuer") || s.contains("invalid peer certificate") {
                anyhow!("TLS certificate not trusted ({s}). Pin the server fingerprint in Settings.")
            } else {
                anyhow!("TLS handshake failed: {s}")
            }
        })?;
    Ok(tls)
}

/// Connect without verification and return the server's certificate fingerprint
/// (`aa:bb:..`) and subject, for trust-on-first-use pinning.
pub async fn fetch_fingerprint(host: &str, port: u16) -> Result<(String, String)> {
    let slot = Arc::new(Mutex::new(None));
    let tls = client_config(&TrustMode::Capture(slot.clone()))?;
    let host = host.trim().trim_start_matches("https://").trim_end_matches('/');
    let _stream = connect_tls(host, port, tls).await?;
    let der = slot.lock().unwrap().take().ok_or_else(|| anyhow!("server sent no certificate"))?;
    let fp = agent_common::util_fs::format_fingerprint(&crate::blob::sha256(&der));
    Ok((fp, describe_certificate(&der)))
}
