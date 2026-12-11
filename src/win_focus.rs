//! Native Windows focus helper that brings Supp's window forward without
//! synthesizing synthetic `VK_LMENU` (Alt) keypresses.
//!
//! `winit`'s `focus_window` injects `SendInput(VK_LMENU)` before calling
//! `SetForegroundWindow`, which leaves Windows' Alt/menu keyboard state
//! confused at login startup or tray restore until clicking outside the window.

#![allow(unsafe_code)]

/// Brings the window to the foreground and grants keyboard focus.
/// Returns `false` if the window handle is not yet visible (so the caller may
/// retry on the next frame).
pub fn focus_window(frame: &eframe::Frame) -> bool {
    #[cfg(not(windows))]
    {
        let _ = frame;
        true
    }
    #[cfg(windows)]
    {
        windows_impl::focus(frame)
    }
}

#[cfg(windows)]
mod windows_impl {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, HWND_TOP, IsIconic,
        IsWindowVisible, SW_RESTORE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow,
        SetWindowPos, ShowWindow,
    };

    pub(super) fn focus(frame: &eframe::Frame) -> bool {
        let Ok(handle) = frame.window_handle() else {
            return true;
        };
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return true;
        };
        let hwnd = HWND(handle.hwnd.get() as *mut _);
        // SAFETY: `hwnd` belongs to the live `eframe` window on this UI thread.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return false;
            }
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let fg = GetForegroundWindow();
            if fg == hwnd {
                let _ = SetFocus(Some(hwnd));
                return true;
            }
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if fg.0.is_null() {
                0
            } else {
                GetWindowThreadProcessId(fg, None)
            };
            let attached =
                fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = SetForegroundWindow(hwnd);
            let _ = SetActiveWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
            if attached {
                let _ = AttachThreadInput(cur_tid, fg_tid, false);
            }
        }
        true
    }
}
