//! Named-pipe server for the tray app.

use std::os::windows::io::AsRawHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::HANDLE;

use agent_common::config::ServerConfig;
use agent_common::ipc::{MAX_MESSAGE, Request, Response, pipe_name};
use agent_common::state::Trigger;

use crate::agent::Agent;
use crate::security::{PIPE_SDDL, SecurityDescriptor, pipe_client_is_admin};

/// A client that hasn't sent its request line by then is dropped, so stuck
/// clients can't use up the pipe instances.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

fn create_instance(sd: &SecurityDescriptor, pipe: &str, first: bool) -> Result<NamedPipeServer> {
    let mut attrs = sd.attributes();
    let server = unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .max_instances(16)
            .create_with_security_attributes_raw(pipe, &mut attrs as *mut _ as *mut _)
    }
    .with_context(|| format!("unable to create pipe {pipe}"))?;
    Ok(server)
}

/// Decrements the active-client count when a handler finishes.
struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Create the next listening instance, retrying until it works or we shut down.
///
/// While no instance of ours is alive, insist on being the first instance:
/// otherwise we could end up as an extra instance of a pipe someone else made.
async fn listen(
    sd: &SecurityDescriptor,
    pipe: &str,
    active: &AtomicUsize,
    initial: bool,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<NamedPipeServer> {
    let mut delay = RETRY_MIN;
    let mut failing = false;
    loop {
        let first = active.load(Ordering::SeqCst) == 0;
        match create_instance(sd, pipe, first) {
            Ok(server) => {
                if initial || failing {
                    info!("IPC listening on {pipe}");
                }
                return Some(server);
            }
            // A connection was just accepted and its instance is gone again: start over as first.
            Err(_) if !first && active.load(Ordering::SeqCst) == 0 => continue,
            Err(err) => {
                if !failing {
                    let hint = if first {
                        " - another process may own the pipe name (a development agent started with `run`?)"
                    } else {
                        ""
                    };
                    error!("IPC unavailable, the tray can't reach the service: {err:#}{hint}. Retrying.");
                    failing = true;
                } else {
                    debug!("IPC still unavailable: {err:#}");
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown.changed() => return None,
        }
        delay = (delay * 2).min(RETRY_MAX);
    }
}

pub async fn serve(agent: Arc<Agent>, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let sd = SecurityDescriptor::from_sddl(PIPE_SDDL)?;
    let pipe = pipe_name();
    let active = Arc::new(AtomicUsize::new(0));

    let Some(mut server) = listen(&sd, pipe, &active, true, &mut shutdown).await else {
        return Ok(());
    };
    loop {
        tokio::select! {
            res = server.connect() => {
                if let Err(err) = res {
                    warn!("pipe connect failed: {err}");
                    drop(server);
                } else {
                    active.fetch_add(1, Ordering::SeqCst);
                    let guard = ActiveGuard(active.clone());
                    let agent = agent.clone();
                    tokio::spawn(async move {
                        let _guard = guard;
                        if let Err(err) = handle(server, agent).await {
                            debug!("IPC client error: {err:#}");
                        }
                    });
                }
                server = match listen(&sd, pipe, &active, false, &mut shutdown).await {
                    Some(s) => s,
                    None => break,
                };
            }
            _ = shutdown.changed() => break,
        }
    }
    Ok(())
}

async fn handle(pipe: NamedPipeServer, agent: Arc<Agent>) -> Result<()> {
    let raw = pipe.as_raw_handle() as isize; // HANDLE is !Send; keep the integer
    let mut reader = BufReader::new(pipe);
    let mut line = String::new();
    let mut limited = (&mut reader).take(MAX_MESSAGE as u64);
    match tokio::time::timeout(REQUEST_READ_TIMEOUT, limited.read_line(&mut line)).await {
        Ok(res) => {
            res?;
        }
        Err(_) => {
            debug!("IPC client sent no request within {REQUEST_READ_TIMEOUT:?}, dropping it");
            return Ok(());
        }
    }
    if line.trim().is_empty() {
        return Ok(());
    }
    let response = match serde_json::from_str::<Request>(line.trim()) {
        Ok(req) => {
            // Impersonation must happen on this thread with no await in between.
            let is_admin = matches!(req, Request::SetConfig { .. } | Request::GetConfig | Request::TestConnection { .. })
                && pipe_client_is_admin(HANDLE(raw as *mut _));
            dispatch(req, &agent, is_admin).await
        }
        Err(err) => Response::Error { message: format!("invalid request: {err}") },
    };
    let mut pipe = reader.into_inner();
    let mut out = serde_json::to_vec(&response)?;
    out.push(b'\n');
    pipe.write_all(&out).await?;
    pipe.flush().await?;
    // Don't DisconnectNamedPipe here: it discards data the client has not read
    // yet. Wait (bounded) for the client to close its end, then drop the handle.
    let mut buf = [0u8; 64];
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match pipe.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => continue,
            }
        }
    })
    .await;
    Ok(())
}

async fn dispatch(req: Request, agent: &Arc<Agent>, is_admin: bool) -> Response {
    match req {
        Request::GetStatus => Response::Status(Box::new(agent.status())),
        Request::RunNow => match agent.start_job(Trigger::Manual) {
            Ok(()) => Response::Ok,
            Err(err) => Response::Error { message: format!("{err:#}") },
        },
        Request::Cancel => {
            if agent.cancel() {
                Response::Ok
            } else {
                Response::Error { message: "no backup is running".into() }
            }
        }
        Request::GetConfig => Response::Config { config: agent.config().redacted(), can_edit: is_admin },
        Request::SetConfig { config, new_secret } => {
            if !is_admin {
                return Response::AccessDenied {
                    message: "Changing settings requires administrator rights.".into(),
                };
            }
            match agent.set_config(config, new_secret) {
                Ok(()) => Response::Ok,
                Err(err) => Response::Error { message: format!("{err:#}") },
            }
        }
        Request::GetLogs { lines } => Response::Logs { lines: crate::logging::tail(lines) },
        Request::TestConnection { server, new_secret } => test_connection(agent, server, new_secret, is_admin).await,
        Request::FetchFingerprint { host, port } => match pbs_client::fetch_fingerprint(&host, port).await {
            Ok((fingerprint, subject)) => Response::Fingerprint { fingerprint, subject },
            Err(err) => Response::Error { message: format!("{err:#}") },
        },
    }
}

fn effective_port(port: u16) -> u16 {
    if port == 0 { 8007 } else { port }
}

/// Pinned fingerprint as bytes (`None` = system trust store). `Err` if it doesn't parse.
fn pinned(fingerprint: &str) -> Result<Option<[u8; 32]>> {
    let fp = fingerprint.trim();
    if fp.is_empty() { Ok(None) } else { agent_common::util_fs::parse_fingerprint(fp).map(Some) }
}

/// Whether `server` points at the saved server with the saved trust settings,
/// i.e. whether the stored secret may be sent there by a non-admin. The
/// fingerprint matters as much as the host: with a fingerprint of their own,
/// a user who can redirect the host name would receive the token.
fn same_target(saved: &ServerConfig, server: &ServerConfig) -> bool {
    let same_fingerprint = match (pinned(&saved.fingerprint), pinned(&server.fingerprint)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    saved.host.eq_ignore_ascii_case(&agent_common::config::normalize_host(&server.host))
        && effective_port(saved.port) == effective_port(server.port)
        && saved.auth_id == server.auth_id.trim()
        && same_fingerprint
}

/// Test a server configuration. The stored secret is only used against the
/// stored server, so a non-admin cannot send it to a host of their choice.
async fn test_connection(agent: &Agent, server: ServerConfig, new_secret: Option<String>, is_admin: bool) -> Response {
    let saved = agent.config().server;
    let secret = match new_secret.filter(|s| !s.trim().is_empty()) {
        Some(s) => s.trim().to_string(),
        None => {
            if !is_admin && !same_target(&saved, &server) {
                return Response::Error {
                    message: "Enter the token secret to test a different server or certificate.".into(),
                };
            }
            match saved.secret() {
                Ok(s) => s,
                Err(_) => return Response::Error { message: "No token secret stored - enter it first.".into() },
            }
        }
    };
    let result = async {
        let params = pbs_client::ServerParams::from_config(&server, secret)?;
        let client = pbs_client::PbsClient::new(params)?;
        let version = client.version().await?;
        let stores = client.list_datastores().await.unwrap_or_default();
        anyhow::Ok((version, stores))
    }
    .await;
    match result {
        Ok((version, datastores)) => {
            let wanted = agent_common::config::normalize_datastore(&server.datastore);
            let ds_ok = wanted.is_empty() || datastores.iter().any(|d| *d == wanted);
            let user = server.auth_id.trim().split('!').next().unwrap_or("").to_string();
            let message = if ds_ok {
                format!("Connected to Proxmox Backup Server {version}")
            } else if datastores.is_empty() {
                // A token's effective rights are its own ACL entries AND its user's.
                format!(
                    "Connected to PBS {version}, but this token can't see any datastore. In PBS, give \
                     DatastoreBackup on /datastore/{wanted} to both the user {user} and the token {}, \
                     or turn off Privilege Separation on the token.",
                    server.auth_id.trim()
                )
            } else {
                format!(
                    "Connected to PBS {version}, but datastore '{wanted}' isn't visible to this token. \
                     It can see: {}.",
                    datastores.join(", ")
                )
            };
            Response::TestResult { ok: ds_ok, message, datastores }
        }
        Err(err) => {
            error!("connection test failed: {err:#}");
            Response::TestResult { ok: false, message: format!("{err:#}"), datastores: vec![] }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved() -> ServerConfig {
        ServerConfig {
            host: "pbs.lan".into(),
            port: 8007,
            auth_id: "backup@pbs!agent".into(),
            fingerprint: "ab:".repeat(31) + "ab",
            ..Default::default()
        }
    }

    #[test]
    fn same_target_requires_same_fingerprint() {
        let s = saved();
        let mut other = s.clone();
        assert!(same_target(&s, &other));

        other.fingerprint = "AB".repeat(32); // same bytes, different notation
        assert!(same_target(&s, &other));

        other.fingerprint = "cd:".repeat(31) + "cd";
        assert!(!same_target(&s, &other), "a different pinned certificate must not get the stored secret");

        other.fingerprint = String::new();
        assert!(!same_target(&s, &other), "dropping the pin must not get the stored secret");

        other.fingerprint = "not hex".into();
        assert!(!same_target(&s, &other));
    }

    #[test]
    fn same_target_normalizes_host_and_port() {
        let s = saved();
        let mut other = s.clone();
        other.host = "https://PBS.lan:8007/".into();
        other.port = 0;
        assert!(same_target(&s, &other));
        other.host = "evil.lan".into();
        assert!(!same_target(&s, &other));
    }
}
