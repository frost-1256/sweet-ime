//! UI Automation fallback for password fields.
//!
//! Chromium exposes a password input as `IS_PRIVATE` through the TSF input
//! scope and marks its TSF context with `GUID_COMPARTMENT_KEYBOARD_DISABLED`.
//! The compartment is the authoritative signal there. A few hosts may not
//! expose context compartments at all, so this module asks UI Automation for
//! `UIA_IsPasswordPropertyId` as a last resort.
//!
//! The TSF thread never calls UI Automation itself. A dedicated MTA thread
//! owns the automation object, and the TSF thread only reads a cached result
//! or waits for at most a few tens of milliseconds. Results are tied to a
//! focus generation so a stale answer cannot hide input in the next field.

use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, UIA_IsPasswordPropertyId};
use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;

/// How long a probe request is considered fresh.
const PENDING_TTL: Duration = Duration::from_millis(250);
/// How long a finished answer is reused before asking again.
const ANSWER_TTL: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy)]
struct Request {
    generation: u64,
    hwnd: isize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Pending,
    Known(bool),
    Unknown,
}

struct Cache {
    generation: u64,
    hwnd: isize,
    state: State,
    at: Instant,
}

struct Shared {
    cache: Mutex<Cache>,
    ready: Condvar,
}

struct Probe {
    tx: SyncSender<Request>,
    shared: Arc<Shared>,
}

static PROBE: OnceLock<Option<Probe>> = OnceLock::new();

fn probe() -> Option<&'static Probe> {
    PROBE
        .get_or_init(|| {
            let (tx, rx) = sync_channel(8);
            let shared = Arc::new(Shared {
                cache: Mutex::new(Cache {
                    generation: 0,
                    hwnd: 0,
                    state: State::Unknown,
                    at: Instant::now(),
                }),
                ready: Condvar::new(),
            });
            let worker = shared.clone();
            // Keep the DLL loaded while the worker exists. The thread lives
            // for the process because the fallback may be needed at any time.
            crate::lock_module(true);
            std::thread::Builder::new()
                .name("sweet-ime-uia".into())
                .spawn(move || run(rx, worker))
                .inspect_err(|e| {
                    crate::debug_log!("uia: worker thread: {e}");
                    crate::lock_module(false);
                })
                .ok()?;
            Some(Probe { tx, shared })
        })
        .as_ref()
}

fn run(rx: Receiver<Request>, shared: Arc<Shared>) {
    unsafe {
        // MTA: UIA must not run on the TSF apartment thread.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let automation = unsafe {
        CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
    }
    .inspect_err(|e| {
        crate::debug_log!("uia: CoCreateInstance: {e}");
    })
    .ok();
    let Some(automation) = automation else {
        crate::lock_module(false);
        return;
    };
    for request in rx {
        let value = unsafe { focused_is_password(&automation) };
        let mut cache = shared.cache.lock().unwrap_or_else(|e| e.into_inner());
        // A result for an old focus generation is stale and must not be
        // applied to the field that has focus now.
        if request.generation >= cache.generation {
            cache.generation = request.generation;
            cache.hwnd = request.hwnd;
            cache.state = match value {
                Some(value) => State::Known(value),
                None => State::Unknown,
            };
            cache.at = Instant::now();
        }
        drop(cache);
        shared.ready.notify_all();
    }
    crate::lock_module(false);
}

/// Whether the focused UIA element is a password field in this process.
unsafe fn focused_is_password(automation: &IUIAutomation) -> Option<bool> {
    unsafe {
        let element = automation.GetFocusedElement().ok()?;
        // GetFocusedElement is system-wide and can briefly name the previous
        // window while focus moves. The TSF runs inside the host process, so
        // a different process cannot be the field we are typing into.
        let pid = element.CurrentProcessId().ok()?;
        if pid != std::process::id() as i32 {
            return None;
        }
        let value = element
            .GetCurrentPropertyValue(UIA_IsPasswordPropertyId)
            .ok()?;
        bool::try_from(&value).ok()
    }
}

/// Starts an asynchronous probe for the focused field `generation`.
pub fn prefetch(generation: u64, hwnd: HWND) {
    let Some(probe) = probe() else { return };
    let mut cache = probe.shared.cache.lock().unwrap_or_else(|e| e.into_inner());
    if cache.generation == generation && cache.state != State::Unknown {
        return;
    }
    cache.generation = generation;
    cache.hwnd = hwnd.0 as isize;
    cache.state = State::Pending;
    cache.at = Instant::now();
    drop(cache);
    let _ = probe.tx.try_send(Request {
        generation,
        hwnd: hwnd.0 as isize,
    });
}

/// Whether a cached result belongs to the field being asked about.
fn same_field(cached_generation: u64, cached_hwnd: isize, generation: u64, hwnd: isize) -> bool {
    cached_generation == generation && cached_hwnd == hwnd
}

/// The cached answer for `generation`, waiting up to `wait` on a cold field.
/// `None` means "not known"; callers must not treat it as a password.
pub fn is_password(generation: u64, hwnd: HWND, wait: Duration) -> Option<bool> {
    let probe = probe()?;
    let deadline = Instant::now() + wait;
    let mut cache = probe.shared.cache.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if !same_field(cache.generation, cache.hwnd, generation, hwnd.0 as isize) {
            return None;
        }
        match cache.state {
            // A password stays a password for this focus generation: do not
            // risk composing in it just to refresh the answer.
            State::Known(true) => return Some(true),
            State::Known(false) if cache.at.elapsed() < ANSWER_TTL => return Some(false),
            State::Known(false) => {
                // Refresh an aged "not a password" answer; a field can change
                // without a new TSF context on hosts that do not report
                // layout changes.
                cache.state = State::Pending;
                cache.at = Instant::now();
                if probe
                    .tx
                    .try_send(Request {
                        generation,
                        hwnd: hwnd.0 as isize,
                    })
                    .is_err()
                {
                    return None;
                }
            }
            // Wait only while the request is fresh; a stuck UIA call must not
            // add a delay to every keystroke.
            State::Pending if cache.at.elapsed() < PENDING_TTL => {}
            _ => return None,
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let (guard, _) = probe
            .shared
            .ready
            .wait_timeout(cache, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        cache = guard;
    }
}

/// Whether `hwnd` belongs to a Chromium or Electron window. Those hosts are
/// the ones known to publish password state only through UIA. Other apps use
/// Win32 password styles, input scopes or context compartments, and a UIA
/// query there would only add a cross-process call.
pub fn chromium_window(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    let mut buffer = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    if len <= 0 {
        return false;
    }
    chromium_class(&String::from_utf16_lossy(&buffer[..len as usize]))
}

fn chromium_class(class: &str) -> bool {
    class.starts_with("Chrome_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_chromium_window_classes() {
        assert!(chromium_class("Chrome_WidgetWin_1"));
        assert!(chromium_class("Chrome_RenderWidgetHostHWND"));
        assert!(!chromium_class("Edit"));
        assert!(!chromium_class("Notepad"));
        assert!(!chromium_class(""));
    }

    #[test]
    fn a_result_for_another_focus_generation_is_stale() {
        assert!(same_field(4, 0x1234, 4, 0x1234));
        assert!(!same_field(4, 0x1234, 5, 0x1234));
        assert!(!same_field(4, 0x1234, 4, 0x5678));
    }
}
