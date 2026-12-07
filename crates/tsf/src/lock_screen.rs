//! Windows lock screen and secure desktop detection.
//!
//! Third-party IMEs should do nothing while the lock screen, the sign-in UI,
//! UAC, or another secure desktop is in front. The foreground process is the
//! reliable signal: LockApp owns the lock screen, LogonUI the sign-in UI, and
//! consent / winlogon the secure desktop.

use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows_core::PWSTR;

pub fn blocked_now() -> bool {
    let hwnd = unsafe { GetForegroundWindow() };
    window_is_blocked(hwnd)
}

pub fn window_is_blocked(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return false;
    }
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return false;
    };
    let mut buffer = [0u16; 1024];
    let mut len = buffer.len() as u32;
    let read = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    };
    unsafe {
        let _ = CloseHandle(process);
    }
    if read.is_err() {
        return false;
    }
    let path = String::from_utf16_lossy(&buffer[..len as usize]);
    blocked_process_name(&path)
}

fn blocked_process_name(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "lockapp.exe" | "logonui.exe" | "credentialuibroker.exe" | "consent.exe" | "winlogon.exe"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lock_and_sign_in_processes_are_blocked() {
        assert!(blocked_process_name(
            r"C:\Windows\SystemApps\Microsoft.LockApp_cw5n1h2txyewy\LockApp.exe"
        ));
        assert!(blocked_process_name(r"C:\Windows\System32\LogonUI.exe"));
        assert!(blocked_process_name(r"C:\Windows\System32\consent.exe"));
        assert!(blocked_process_name(r"C:\Windows\System32\winlogon.exe"));
        assert!(!blocked_process_name(r"C:\Windows\explorer.exe"));
        assert!(!blocked_process_name(r"C:\Program Files\App\app.exe"));
    }
}
