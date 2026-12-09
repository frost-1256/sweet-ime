//! Windows lock screen and secure desktop detection.
//!
//! Third-party IMEs should do nothing while the lock screen, the sign-in UI,
//! UAC, or another secure desktop is in front. The foreground process is the
//! reliable signal: LockApp owns the lock screen, LogonUI the sign-in UI, and
//! consent / winlogon the secure desktop.

use std::path::Path;
use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND, MAX_PATH};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation,
    GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, UOI_FLAGS, UOI_NAME,
    USEROBJECTFLAGS,
};

const WSF_VISIBLE: u32 = 0x0001;
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows_core::PWSTR;

fn desktop_name(hdesk: HDESK) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut _),
            std::mem::size_of_val(&buf) as u32,
            Some(&mut needed),
        )
    };
    ok.ok()?;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn is_default_desktop(name: &str) -> bool {
    name.eq_ignore_ascii_case("Default")
}

/// Whether the current host process or its thread desktop belongs to the lock
/// screen, sign-in UI, UAC, or another non-default desktop.
pub fn current_process_or_desktop_blocked() -> bool {
    static BLOCKED_PROCESS: OnceLock<bool> = OnceLock::new();
    let blocked_proc = *BLOCKED_PROCESS.get_or_init(|| {
        let mut buf = [0u16; MAX_PATH as usize * 4];
        let n = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
        if n == 0 || n >= buf.len() {
            return false;
        }
        blocked_process_name(&String::from_utf16_lossy(&buf[..n]))
    });
    if blocked_proc {
        return true;
    }
    if let Ok(hdesk) = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
        && let Some(name) = desktop_name(hdesk)
        && !is_default_desktop(&name)
    {
        return true;
    }
    false
}

fn process_has_visible_window_station() -> bool {
    let Ok(winsta) = (unsafe { GetProcessWindowStation() }) else {
        return false;
    };
    let mut flags = USEROBJECTFLAGS::default();
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(winsta.0),
            UOI_FLAGS,
            Some(&mut flags as *mut _ as *mut _),
            std::mem::size_of::<USEROBJECTFLAGS>() as u32,
            Some(&mut needed),
        )
    };
    ok.is_ok() && (flags.dwFlags & WSF_VISIBLE) != 0
}

pub fn blocked_now() -> bool {
    if current_process_or_desktop_blocked() {
        return true;
    }
    // Check whether an unreachable Secure Desktop (Winlogon / UAC) is currently
    // active. AppContainer processes and non-interactive window stations cannot
    // open the interactive Default desktop handle, so skip this probe there to
    // avoid failing closed.
    if !sweet_core_client::is_app_container() && process_has_visible_window_station() {
        match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
            Ok(hdesk) => {
                let non_default = desktop_name(hdesk).is_some_and(|n| !is_default_desktop(&n));
                unsafe {
                    let _ = CloseDesktop(hdesk);
                }
                if non_default {
                    return true;
                }
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => return true,
            Err(_) => {}
        }
    }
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
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(p) => p,
        Err(_) => {
            // AppContainer hosts under ApplicationFrameHost.exe and Medium-IL
            // hosts when an elevated or PPL window is active legitimately see
            // ERROR_ACCESS_DENIED here. Secure desktops and lock/sign-in hosts
            // are already gated by current_process_or_desktop_blocked() and the
            // OpenInputDesktop probe above.
            return false;
        }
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

    #[test]
    fn non_default_desktop_names_are_blocked() {
        assert!(is_default_desktop("Default"));
        assert!(is_default_desktop("default"));
        assert!(!is_default_desktop("Winlogon"));
        assert!(!is_default_desktop("Screen-saver"));
    }
}
