//! Small Win32 helpers for the tray app.

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
};
use windows::core::{HSTRING, PCWSTR, w};

pub const WINDOW_TITLE: &str = "PBS Agent";

/// Returns false if another instance already holds the mutex. A dev window
/// (`PBS_AGENT_DATA_DIR` set) has its own, like its own pipe, so it runs
/// next to an installed tray.
pub fn acquire_single_instance() -> bool {
    unsafe {
        let name = if agent_common::ipc::dev_mode() { "Local\\PBSAgentTrayDev" } else { "Local\\PBSAgentTray" };
        let name = HSTRING::from(name);
        match CreateMutexW(None, true, PCWSTR(name.as_ptr())) {
            Ok(handle) => {
                // The handle is intentionally never closed: held for the life of the process.
                let _ = handle;
                GetLastError() != ERROR_ALREADY_EXISTS
            }
            Err(_) => true,
        }
    }
}

/// Bring the window of an already running instance to the front.
pub fn activate_existing() {
    unsafe {
        let title = HSTRING::from(WINDOW_TITLE);
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) {
            show(hwnd.0 as isize);
        }
    }
}

pub fn show(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let h = HWND(hwnd as *mut _);
        let _ = ShowWindow(h, SW_SHOW);
        let _ = ShowWindow(h, SW_RESTORE);
        let _ = SetForegroundWindow(h);
    }
}

pub fn hide(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = ShowWindow(HWND(hwnd as *mut _), SW_HIDE);
    }
}

/// The user said no to the UAC prompt.
pub const DECLINED: &str = "Administrator approval was declined.";

/// Run this executable elevated (UAC prompt, no window) and wait for it.
/// Returns the exit code, or a user-facing error (including "cancelled").
pub fn run_elevated_wait(args: &str, parent_hwnd: isize) -> Result<u32, String> {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = HSTRING::from(exe.as_os_str());
    let params = HSTRING::from(args);
    unsafe {
        // ShellExecuteEx expects COM on the calling thread (this is a worker thread).
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            hwnd: HWND(parent_hwnd as *mut _),
            lpVerb: w!("runas"),
            lpFile: PCWSTR(exe.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if let Err(err) = ShellExecuteExW(&mut info) {
            // ERROR_CANCELLED: the user declined the UAC prompt.
            return Err(if err.code() == windows::core::HRESULT::from_win32(1223) {
                DECLINED.into()
            } else {
                format!("Could not get administrator approval: {}", err.message())
            });
        }
        if info.hProcess.is_invalid() {
            return Err("The administrator helper did not start.".into());
        }
        let waited = WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        if waited != WAIT_OBJECT_0 {
            return Err("Waiting for the administrator helper failed.".into());
        }
        Ok(code)
    }
}
