//! Custom title bar.
//!
//! The window stays a normal captioned Windows window, so the taskbar button,
//! Aero snap, Win+arrow keys, the min/max animations, the shadow and edge
//! resizing keep working. A window subclass answers WM_NCCALCSIZE so the
//! caption strip becomes client area, and the app draws its own bar there
//! (see `App::app_bar`): dragging it moves the window, a double-click
//! maximises it, and its own buttons minimise, maximise and close.
//!
//! The same technique as the Homelab Manager client's title bar.
//!
//! The subclass must be installed on the thread that owns the window (the UI
//! thread, from `App::new`). Its window procedure must never lock `Shared`.

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUNDSMALL,
    DwmSetWindowAttribute,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, HTCLIENT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IsZoomed, NCCALCSIZE_PARAMS, SM_CXPADDEDBORDER, SM_CYFRAME,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WM_NCCALCSIZE,
    WM_NCHITTEST,
};

const SUBCLASS_ID: usize = 0x5042_5341; // "PBSA"

/// Hairline drawn by Windows 11 around the window (COLORREF is 0x00BBGGRR).
const BORDER: u32 = 0x002E_2925;

/// Take over the caption. Returns false if the subclass could not be installed
/// (the window then keeps the standard Windows title bar).
pub fn install(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let h = HWND(hwnd as *mut _);
    unsafe {
        if !SetWindowSubclass(h, Some(wndproc), SUBCLASS_ID, 0).as_bool() {
            return false;
        }
        // Recalculate the frame with the subclass in place.
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);

        // Cosmetics. These fail harmlessly on older Windows versions.
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const i32 as _, 4);
        let corner = DWMWCP_ROUNDSMALL;
        let _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as _, 4);
        let border = COLORREF(BORDER);
        let _ = DwmSetWindowAttribute(h, DWMWA_BORDER_COLOR, &border as *const COLORREF as _, 4);
    }
    true
}

unsafe fn metric(h: HWND, index: windows::Win32::UI::WindowsAndMessaging::SYSTEM_METRICS_INDEX) -> i32 {
    unsafe { GetSystemMetricsForDpi(index, GetDpiForWindow(h)) }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, _data: usize) -> LRESULT {
    unsafe {
        match msg {
            // Let Windows compute the normal frame, then give the caption strip
            // back to the client area. A maximised window hangs over the screen
            // edge by the frame thickness, so keep that much off the top.
            WM_NCCALCSIZE if wparam.0 != 0 => {
                let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                let top = params.rgrc[0].top;
                let result = DefSubclassProc(h, msg, wparam, lparam);
                params.rgrc[0].top = top;
                if IsZoomed(h).as_bool() {
                    params.rgrc[0].top += metric(h, SM_CYFRAME) + metric(h, SM_CXPADDEDBORDER);
                }
                result
            }
            // The top resize edge now lies inside the client area: report it.
            WM_NCHITTEST => {
                let hit = DefSubclassProc(h, msg, wparam, lparam);
                if hit.0 as u32 == HTCLIENT && !IsZoomed(h).as_bool() {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let mut rc = RECT::default();
                    if GetWindowRect(h, &mut rc).is_ok() {
                        let edge = metric(h, SM_CYFRAME).max(4);
                        if y < rc.top + edge {
                            let corner = edge * 3;
                            let code = if x < rc.left + corner {
                                HTTOPLEFT
                            } else if x >= rc.right - corner {
                                HTTOPRIGHT
                            } else {
                                HTTOP
                            };
                            return LRESULT(code as isize);
                        }
                    }
                }
                hit
            }
            _ => DefSubclassProc(h, msg, wparam, lparam),
        }
    }
}
