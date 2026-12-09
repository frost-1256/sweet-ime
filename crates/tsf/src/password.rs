//! Password and PIN field detection for the focused Win32 control.
//!
//! TSF input scopes cover UWP and browsers; classic `Edit` and `RichEdit`
//! controls also expose `ES_PASSWORD` / `EM_GETPASSWORDCHAR`.

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    ES_PASSWORD, GUITHREADINFO, GWL_STYLE, GetClassNameW, GetGUIThreadInfo, GetWindowLongPtrW,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW,
};

/// `EM_GETPASSWORDCHAR`.
const EM_GETPASSWORDCHAR: u32 = 0x00D2;

pub fn focus_hwnd() -> Option<HWND> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        GetGUIThreadInfo(GetCurrentThreadId(), &mut info).ok()?;
    }
    (!info.hwndFocus.is_invalid()).then_some(info.hwndFocus)
}

pub fn is_password_control(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut buffer = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    if len <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&buffer[..len as usize]);
    if !is_edit_class(&class) {
        return false;
    }
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    if style & ES_PASSWORD as u32 != 0 {
        return true;
    }
    // RichEdit and some custom edits set the password character without the
    // ES_PASSWORD style. Ask with a short timeout so a hung control cannot
    // stall the key handler.
    let mut result = 0usize;
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            EM_GETPASSWORDCHAR,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            20,
            Some(&mut result),
        )
    };
    sent.0 != 0 && result != 0
}

fn is_edit_class(name: &str) -> bool {
    name.eq_ignore_ascii_case("Edit") || name.to_ascii_lowercase().contains("richedit")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_edit_and_richedit_classes() {
        assert!(is_edit_class("Edit"));
        assert!(is_edit_class("RichEdit20W"));
        assert!(is_edit_class("RICHEDIT50W"));
        assert!(!is_edit_class("Chrome_WidgetWin_1"));
        assert!(!is_edit_class("Button"));
    }
}
