//! Named-pipe protocol between the tray app and the service.
//!
//! One request per connection: the client writes one JSON line, the server
//! answers with one JSON line and closes the pipe.

use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{Config, ServerConfig};
use crate::state::{Progress, RunRecord};

pub const PIPE_NAME: &str = r"\\.\pipe\pbs-agent";
/// Pipe used by development runs, so a console agent never takes over the
/// installed service's pipe name.
pub const DEV_PIPE_NAME: &str = r"\\.\pipe\pbs-agent-dev";

/// Access the tray asks for on the pipe, and all that Interactive Users are
/// granted: FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES.
/// Deliberately not GENERIC_WRITE: on a pipe that includes
/// FILE_CREATE_PIPE_INSTANCE, which would let any user add server instances.
pub const PIPE_CLIENT_ACCESS: u32 = 0x0012_018B;

/// Development mode: a custom data directory (`PBS_AGENT_DATA_DIR`) is set.
pub fn dev_mode() -> bool {
    std::env::var_os("PBS_AGENT_DATA_DIR").is_some()
}

/// The pipe the service listens on and the tray connects to.
pub fn pipe_name() -> &'static str {
    if dev_mode() { DEV_PIPE_NAME } else { PIPE_NAME }
}

/// Upper bound for a single message (config + logs), protects the service.
pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    GetStatus,
    RunNow,
    Cancel,
    GetConfig,
    /// Replace the configuration. `new_secret = None` keeps the stored secret.
    /// Requires an elevated administrator client.
    SetConfig { config: Config, new_secret: Option<String> },
    GetLogs { lines: usize },
    /// Test a (possibly unsaved) server configuration.
    TestConnection { server: ServerConfig, new_secret: Option<String> },
    /// Retrieve the server certificate fingerprint (trust-on-first-use).
    FetchFingerprint { host: String, port: u16 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Error { message: String },
    /// SetConfig was refused because the client is not an elevated administrator.
    AccessDenied { message: String },
    Status(Box<Status>),
    Config { config: Config, can_edit: bool },
    Logs { lines: Vec<String> },
    TestResult { ok: bool, message: String, datastores: Vec<String> },
    Fingerprint { fingerprint: String, subject: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Status {
    pub version: String,
    pub configured: bool,
    pub config_error: Option<String>,
    pub running: bool,
    pub progress: Option<Progress>,
    pub last_run: Option<RunRecord>,
    pub last_success: Option<RunRecord>,
    pub next_run: Option<DateTime<Utc>>,
    pub schedule: String,
    pub server: String,
    pub history: Vec<RunRecord>,
}

/// Blocking client call (used by the tray app).
#[cfg(windows)]
pub fn call(req: &Request) -> Result<Response> {
    call_timeout(req, Duration::from_secs(60))
}

#[cfg(windows)]
pub fn call_timeout(req: &Request, _timeout: Duration) -> Result<Response> {
    call_pipe(pipe_name(), req)
}

/// Send one request over `pipe` (`PIPE_NAME` or `DEV_PIPE_NAME`).
#[cfg(windows)]
pub fn call_pipe(pipe: &str, req: &Request) -> Result<Response> {
    use std::os::windows::fs::OpenOptionsExt;

    // Retry briefly while all pipe instances are busy.
    let mut attempt = 0;
    let file = loop {
        match std::fs::OpenOptions::new().access_mode(PIPE_CLIENT_ACCESS).open(pipe) {
            Ok(f) => break f,
            Err(err) if err.raw_os_error() == Some(231) && attempt < 20 => {
                // ERROR_PIPE_BUSY
                attempt += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                bail!("the PBS Agent service is not running");
            }
            Err(err) => return Err(err).context("unable to connect to the PBS Agent service"),
        }
    };
    // Check who we're talking to before sending anything (requests can carry
    // the token secret). Dev pipes are served by a console agent, so skip it there.
    if pipe == PIPE_NAME {
        verify_service_server(&file)?;
    }
    let mut writer = &file;
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()?;

    let mut reader = BufReader::new(&file).take(MAX_MESSAGE as u64);
    let mut buf = String::new();
    reader.read_line(&mut buf).context("no response from service")?;
    if buf.trim().is_empty() {
        bail!("empty response from service");
    }
    serde_json::from_str(buf.trim()).context("invalid response from service")
}

/// Fail unless the process serving `pipe` is the PBS Agent service.
#[cfg(windows)]
fn verify_service_server(pipe: &std::fs::File) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;

    let mut server_pid = 0u32;
    unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut server_pid) }
        .context("unable to identify the process behind the service pipe")?;
    match service_process_id()? {
        Some(pid) if pid == server_pid => Ok(()),
        _ => bail!(
            "{PIPE_NAME} is held by another program (process {server_pid}), not the {} service",
            crate::SERVICE_NAME
        ),
    }
}

/// Process id of the running service, `None` if it is stopped.
#[cfg(windows)]
pub fn service_process_id() -> Result<Option<u32>> {
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
        SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
    };
    use windows::core::{HSTRING, PCWSTR};

    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .context("unable to open the service manager")?;
        let name = HSTRING::from(crate::SERVICE_NAME);
        let svc = OpenServiceW(scm, &name, SERVICE_QUERY_STATUS);
        let _ = CloseServiceHandle(scm);
        let svc = svc.context("the PBS Agent service is not installed")?;
        let mut status = SERVICE_STATUS_PROCESS::default();
        let mut needed = 0u32;
        let buf = std::slice::from_raw_parts_mut(
            &mut status as *mut _ as *mut u8,
            std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
        );
        let res = QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(buf), &mut needed);
        let _ = CloseServiceHandle(svc);
        res.context("unable to query the PBS Agent service")?;
        Ok((status.dwProcessId != 0).then_some(status.dwProcessId))
    }
}

use std::io::Read as _;
