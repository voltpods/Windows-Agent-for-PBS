//! Named-pipe server for the tray app.

use std::os::windows::io::AsRawHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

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
use crate::grants::{GRANTS, Identity, Process, check_approvable, tray_program};
use crate::security::{PIPE_SDDL, SecurityDescriptor, pipe_client_is_admin, pipe_client_user};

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
            let pipe = HANDLE(raw as *mut _);
            let admin_req = matches!(
                req,
                Request::SetConfig { .. }
                    | Request::GetConfig
                    | Request::TestConnection { .. }
                    | Request::ListSnapshots
                    | Request::BrowseSnapshot { .. }
                    | Request::StartRestore(_)
                    | Request::Approve { .. }
            );
            // Impersonation must happen on this thread with no await in between.
            let elevated = admin_req && pipe_client_is_admin(pipe);
            // A tray window an elevated administrator approved counts as one
            // (see grants.rs), except for approving other processes.
            let approved = admin_req
                && !elevated
                && !matches!(req, Request::Approve { .. })
                && Process::pipe_client(pipe).is_some_and(|p| GRANTS.lock().unwrap().check(p, Instant::now()));
            if matches!(req, Request::EndApproval)
                && let Some(p) = Process::pipe_client(pipe)
            {
                GRANTS.lock().unwrap().end(p);
            }
            // Who is approving (the elevated helper's user), for `Approve`.
            let approver = if matches!(req, Request::Approve { .. }) && elevated { pipe_client_user(pipe) } else { None };
            dispatch(req, &agent, elevated || approved, elevated, approver).await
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

/// `is_admin`: an elevated admin or an approved window; `elevated`: the former
/// only; `approver`: the elevated client's user SID, for `Approve`.
async fn dispatch(req: Request, agent: &Arc<Agent>, is_admin: bool, elevated: bool, approver: Option<Vec<u8>>) -> Response {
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
                Response::Error { message: "no backup or restore is running".into() }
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
        // Restore lists every user's files and writes anywhere as SYSTEM:
        // elevated administrators, or a window one of them approved.
        Request::ListSnapshots | Request::BrowseSnapshot { .. } | Request::StartRestore(_) if !is_admin => {
            Response::AccessDenied { message: "Restoring files requires administrator rights.".into() }
        }
        Request::Approve { pid } => {
            if !elevated {
                return Response::AccessDenied { message: "Approving requires administrator rights.".into() };
            }
            let (Some(approver), Some(tray)) = (approver, tray_program()) else {
                return Response::Error { message: "Unable to identify the approving administrator.".into() };
            };
            let Some(target) = Identity::of(pid) else {
                return Response::Error { message: format!("process {pid} is not running") };
            };
            match check_approvable(&target, &approver, &tray) {
                Ok(()) => {
                    GRANTS.lock().unwrap().allow(target.process, Instant::now());
                    info!("process {pid} approved for settings and restore until its window closes");
                    Response::Ok
                }
                Err(message) => {
                    warn!("approval of process {pid} refused: {message}");
                    Response::AccessDenied { message }
                }
            }
        }
        Request::EndApproval => Response::Ok,
        Request::ListSnapshots => match agent.list_snapshots().await {
            Ok((snapshots, originals)) => Response::Snapshots { snapshots, originals },
            Err(err) => Response::Error { message: format!("{err:#}") },
        },
        Request::BrowseSnapshot { time, archive, path } => {
            let agent = agent.clone();
            match tokio::task::spawn_blocking(move || agent.browse(time, &archive, &path)).await {
                Ok(Ok(entries)) => Response::Listing { entries },
                Ok(Err(err)) => Response::Error { message: format!("{err:#}") },
                Err(err) => Response::Error { message: format!("browsing failed: {err}") },
            }
        }
        Request::StartRestore(req) => match agent.start_restore(req) {
            Ok(()) => Response::Ok,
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
