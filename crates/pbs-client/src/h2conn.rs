//! HTTP/1.1 upgrade to an HTTP/2 protocol session, shared by the backup and
//! reader protocols, plus the request helpers used on such a session.
//!
//! In both protocols every parameter goes in the query string (at most 4096
//! bytes); paths are relative to the session (`chunk`, `download`, ...).

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::task::JoinHandle;
use std::time::Duration;

use tracing::{debug, warn};

use crate::http::{PbsClient, encode_query, parse_api_response};

/// `GET /api2/json/<api_path>?<query>` with `Upgrade: <protocol>`, expecting
/// 101, then an HTTP/2 client on the same TLS stream. The returned task drives
/// the connection; abort it to drop the session.
pub(crate) async fn upgrade(
    client: &PbsClient,
    api_path: &str,
    query: &[(&str, String)],
    protocol: &str,
) -> Result<(h2::client::SendRequest<Bytes>, JoinHandle<()>)> {
    let tls = client.connect_tls().await?;
    let (mut sender, conn) = http1::handshake(TokioIo::new(tls)).await.context("HTTP handshake failed")?;
    let upgrade_conn = tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });

    let req = Request::builder()
        .method("GET")
        .uri(format!("/api2/json/{api_path}?{}", encode_query(query)))
        .header("Host", client.host_header())
        .header("User-Agent", concat!("pbs-agent-windows/", env!("CARGO_PKG_VERSION")))
        .header("Authorization", client.auth_header())
        .header("Connection", "upgrade")
        .header("Upgrade", protocol)
        .body(Full::new(Bytes::new()))?;

    let resp = tokio::time::timeout(crate::http::REQUEST_TIMEOUT, sender.send_request(req))
        .await
        .map_err(|_| anyhow!("{api_path} protocol upgrade timed out"))??;
    if resp.status() != http::StatusCode::SWITCHING_PROTOCOLS {
        let status = resp.status();
        let body = http_body_util::BodyExt::collect(resp.into_body()).await?.to_bytes();
        parse_api_response(status, &body)?;
        bail!("server did not switch to the {api_path} protocol (status {status})");
    }
    let upgraded = hyper::upgrade::on(resp).await.context("protocol upgrade failed")?;
    drop(upgrade_conn);
    session(TokioIo::new(upgraded), api_path, Keepalive::DEFAULT).await
}

/// How a session notices a server that stopped answering: a PING every
/// `interval`, and the session is dropped if no PONG arrives within `timeout`.
/// Without this, a request on a half-open connection (the server went away
/// without closing it) would wait forever, and with it the backup or restore.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Keepalive {
    pub interval: Duration,
    pub timeout: Duration,
}

impl Keepalive {
    /// Generous: a PONG queues behind data already in the socket's send buffer,
    /// which can take a while on a slow uplink.
    pub const DEFAULT: Keepalive = Keepalive { interval: Duration::from_secs(20), timeout: Duration::from_secs(120) };
}

/// HTTP/2 client on an already upgraded stream. The returned task drives the
/// connection and its keepalive; when it ends (connection closed, keepalive
/// failed, task aborted) every pending request fails.
pub(crate) async fn session<IO>(io: IO, label: &str, keepalive: Keepalive) -> Result<(h2::client::SendRequest<Bytes>, JoinHandle<()>)>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let max_window = (1u32 << 31) - 2;
    let (h2, mut connection) = h2::client::Builder::new()
        .initial_connection_window_size(max_window)
        .initial_window_size(max_window)
        .max_frame_size(4 * 1024 * 1024)
        .handshake::<_, Bytes>(io)
        .await
        .context("HTTP/2 handshake failed")?;
    let mut ping_pong = connection.ping_pong().ok_or_else(|| anyhow!("HTTP/2 keepalive unavailable"))?;
    let label = label.to_string();
    let conn_task = tokio::spawn(async move {
        let keepalive = async {
            loop {
                tokio::time::sleep(keepalive.interval).await;
                match tokio::time::timeout(keepalive.timeout, ping_pong.ping(h2::Ping::opaque())).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        debug!("{label} keepalive failed: {err}");
                        return;
                    }
                    Err(_) => {
                        warn!("{label}: the server did not answer for {:?}, closing the connection", keepalive.timeout);
                        return;
                    }
                }
            }
        };
        tokio::select! {
            res = connection => if let Err(err) = res {
                debug!("{label} connection closed: {err}");
            },
            // Dropping the connection fails every request still waiting on it.
            _ = keepalive => {}
        }
    });
    Ok((h2, conn_task))
}

pub(crate) fn request(method: &str, path: &str, query: &[(&str, String)], content_type: Option<&str>) -> Result<Request<()>> {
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

pub(crate) async fn send(
    h2: &h2::client::SendRequest<Bytes>,
    req: Request<()>,
    body: Option<Bytes>,
) -> Result<h2::client::ResponseFuture> {
    let mut h2 = h2.clone().ready().await.context("connection to the server lost")?;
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

/// Largest response body accepted (indexes of very large archives included).
pub(crate) const MAX_RESPONSE: usize = 512 * 1024 * 1024;

pub(crate) async fn read_body(resp: h2::client::ResponseFuture) -> Result<(http::StatusCode, Vec<u8>)> {
    let resp = resp.await.context("connection to the server lost")?;
    let status = resp.status();
    let mut body = resp.into_body();
    let mut data = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.context("connection to the server lost")?;
        let _ = body.flow_control().release_capacity(chunk.len());
        if data.len() + chunk.len() > MAX_RESPONSE {
            bail!("the server sent more than {} MiB", MAX_RESPONSE >> 20);
        }
        data.extend_from_slice(&chunk);
    }
    Ok((status, data))
}

/// GET `path` and return the body, or the server's error.
pub(crate) async fn get(h2: &h2::client::SendRequest<Bytes>, path: &str, query: &[(&str, String)]) -> Result<Vec<u8>> {
    let req = request("GET", path, query, None)?;
    let resp = send(h2, req, None).await?;
    let (status, data) = read_body(resp).await?;
    if !status.is_success() {
        parse_api_response(status, &data)?;
        bail!("download of {path} failed with {status}");
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that takes a request and then goes silent (no answer, no
    /// PONG) must not leave the client waiting forever.
    #[test]
    fn silent_server_fails_pending_requests() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (stalled_tx, stalled_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let mut conn = h2::server::handshake(server_io).await.unwrap();
                let req = conn.accept().await.unwrap().unwrap();
                // Stop polling the connection: no response, no PONG. Keep it alive.
                let _ = stalled_tx.send(());
                tokio::time::sleep(Duration::from_secs(30)).await;
                drop((req, conn));
            });
            let keepalive = Keepalive { interval: Duration::from_millis(100), timeout: Duration::from_millis(300) };
            let (h2, conn_task) = session(client_io, "test", keepalive).await.unwrap();
            let req = request("GET", "chunk", &[], None).unwrap();
            let resp = send(&h2, req, None).await.unwrap();
            stalled_rx.await.unwrap();
            let res = tokio::time::timeout(Duration::from_secs(5), read_body(resp)).await;
            assert!(matches!(res, Ok(Err(_))), "the request must fail once the keepalive gives up");
            assert!(conn_task.await.is_ok());
            server.abort();
        });
    }
}
