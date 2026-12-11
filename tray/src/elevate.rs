//! Admin-only actions (saving settings, restoring) from an unelevated window.
//!
//! The window asks for approval once: a short-lived elevated copy of this exe
//! (`--approve <pid> <file>`, no window, started through a UAC prompt) sends
//! `Approve { pid }` for the window's process. The service then accepts admin
//! requests from this process until the window is hidden (`end_approval`), it
//! goes unused for a while, or the process exits (see the service's grants.rs).
//! The pid travels on the command line, which nothing can change once the helper
//! has started; the helper reports its outcome in `<file>.result`.
//!
//! Elevated processes don't inherit the caller's environment, so a dev window
//! adds `--dev-pipe`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use agent_common::ipc::{self, Request, Response};

/// This process has been approved (and should give it up when its window hides).
static APPROVED: AtomicBool = AtomicBool::new(false);

pub fn approved() -> bool {
    APPROVED.load(Ordering::Relaxed)
}

fn result_path(path: &Path) -> PathBuf {
    path.with_extension("result")
}

/// UI side: ask for approval (UAC) for this window. Blocks until done.
pub fn approve(parent_hwnd: isize) -> Result<(), String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let path = std::env::temp_dir().join(format!("pbs-agent-approve-{}-{stamp}", std::process::id()));
    let dev = if ipc::dev_mode() { " --dev-pipe" } else { "" };
    crate::winutil::run_elevated_wait(
        &format!("--approve {} \"{}\"{dev}", std::process::id(), path.display()),
        parent_hwnd,
    )?;
    let result = result_path(&path);
    let text = std::fs::read_to_string(&result).unwrap_or_default();
    let _ = std::fs::remove_file(&result);
    match text.split_once('\n') {
        _ if text.trim() == "ok" => {
            APPROVED.store(true, Ordering::Relaxed);
            Ok(())
        }
        Some(("error", msg)) => Err(msg.trim().to_string()),
        _ => Err("The administrator helper did not report a result.".into()),
    }
}

/// UI side: the window is hidden; give the approval up.
pub fn end_approval() {
    if APPROVED.swap(false, Ordering::Relaxed) {
        std::thread::spawn(|| ipc::call(&Request::EndApproval));
    }
}

fn reply<E: std::fmt::Display>(res: Result<Response, E>) -> Result<(), String> {
    match res {
        Ok(Response::Ok) => Ok(()),
        Ok(Response::Error { message }) | Ok(Response::AccessDenied { message }) => Err(message),
        Ok(_) => Err("Unexpected response from the service.".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// UI side: save settings, asking for approval first if the service wants it.
pub fn save_config(req: &Request, parent_hwnd: isize) -> Result<(), String> {
    match ipc::call(req) {
        Ok(Response::AccessDenied { .. }) => {}
        other => return reply(other),
    }
    approve(parent_hwnd).map_err(|e| {
        if e == crate::winutil::DECLINED { "Not saved: administrator approval was declined.".into() } else { e }
    })?;
    reply(ipc::call(req))
}

/// Elevated helper side (`--approve <pid> <file> [--dev-pipe]`). Returns the exit code.
pub fn run_approve(pid: &str, path: &str, dev_pipe: bool) -> i32 {
    let pipe = if dev_pipe { ipc::DEV_PIPE_NAME } else { ipc::PIPE_NAME };
    let res = match pid.parse() {
        Ok(pid) => reply(ipc::call_pipe(pipe, &Request::Approve { pid })),
        Err(_) => Err("Invalid process id.".into()),
    };
    let out = match &res {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("error\n{e}"),
    };
    let _ = std::fs::write(result_path(Path::new(path)), out);
    if res.is_ok() { 0 } else { 1 }
}
