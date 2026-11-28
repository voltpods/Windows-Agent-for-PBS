//! Saving settings from an unelevated window.
//!
//! The service only accepts `SetConfig` from an elevated administrator. Instead
//! of a second (elevated) settings window, the normal window hands the request
//! to a short-lived elevated copy of this exe (`--apply-config <file>`, no
//! window) via a UAC prompt. The helper forwards exactly one `SetConfig` to
//! the service and reports the outcome in `<file>.result`.
//!
//! The request file can contain the new token secret: the helper deletes it
//! as soon as it has been read, and the caller deletes it if UAC was declined.

use std::path::{Path, PathBuf};

use agent_common::ipc::{self, Request, Response};

fn result_path(path: &Path) -> PathBuf {
    path.with_extension("result")
}

/// UI side: run `req` (a `SetConfig`) through an elevated helper. Blocks until done.
pub fn apply_elevated(req: &Request, parent_hwnd: isize) -> Result<(), String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let path = std::env::temp_dir().join(format!("pbs-agent-apply-{}-{stamp}.json", std::process::id()));
    let data = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    std::fs::write(&path, data).map_err(|e| format!("Could not prepare the settings: {e}"))?;

    // The elevated process doesn't inherit our environment, so pass the pipe choice along.
    let dev = if ipc::dev_mode() { " --dev-pipe" } else { "" };
    let outcome =
        crate::winutil::run_elevated_wait(&format!("--apply-config \"{}\"{dev}", path.display()), parent_hwnd);
    let _ = std::fs::remove_file(&path);
    outcome?;

    let result = result_path(&path);
    let text = std::fs::read_to_string(&result).unwrap_or_default();
    let _ = std::fs::remove_file(&result);
    match text.split_once('\n') {
        _ if text.trim() == "ok" => Ok(()),
        Some(("error", msg)) => Err(msg.trim().to_string()),
        _ => Err("The settings helper did not report a result.".into()),
    }
}

/// Elevated helper side (`--apply-config <file> [--dev-pipe]`). Returns the process exit code.
pub fn run_apply(path: &str, dev_pipe: bool) -> i32 {
    let pipe = if dev_pipe { ipc::DEV_PIPE_NAME } else { ipc::PIPE_NAME };
    let path = Path::new(path);
    let res = (|| -> Result<(), String> {
        let data = std::fs::read(path).map_err(|e| format!("Could not read the settings: {e}"))?;
        let _ = std::fs::remove_file(path);
        let req: Request = serde_json::from_slice(&data).map_err(|e| format!("Invalid settings data: {e}"))?;
        // Only ever forward a settings change: this process runs elevated.
        if !matches!(req, Request::SetConfig { .. }) {
            return Err("Unsupported request.".into());
        }
        match ipc::call_pipe(pipe, &req) {
            Ok(Response::Ok) => Ok(()),
            Ok(Response::Error { message }) | Ok(Response::AccessDenied { message }) => Err(message),
            Ok(_) => Err("Unexpected response from the service.".into()),
            Err(e) => Err(e.to_string()),
        }
    })();
    let out = match &res {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("error\n{e}"),
    };
    let _ = std::fs::write(result_path(path), out);
    if res.is_ok() { 0 } else { 1 }
}
