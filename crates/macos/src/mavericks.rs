//! Settings for the OS X 10.9 build, which ships without the Settings app.
//! The input method shows a small AppKit window (`macos/settings_window.m`)
//! that reads and writes the shared settings file through these functions.

use std::ffi::{CStr, c_char};
use std::io;

use sweet_engine::{Options, paths};

/// The on/off settings the window offers, by their key in `config.txt`.
fn flag<'a>(options: &'a mut Options, key: &str) -> Option<&'a mut bool> {
    Some(match key {
        "neural" => &mut options.neural,
        "live_conversion" => &mut options.live_conversion,
        "suggestions" => &mut options.suggestions,
        "always_show_suggestions" => &mut options.always_show_suggestions,
        "halfwidth_space" => &mut options.halfwidth_space,
        "english_words" => &mut options.english_words,
        "english_katakana" => &mut options.english_katakana,
        "shift_one_word" => &mut options.shift_one_word,
        "dates" => &mut options.dates,
        "emoji" => &mut options.emoji,
        "calculator" => &mut options.calculator,
        "show_typed_input" => &mut options.show_typed_input,
        "undo_commit" => &mut options.undo_commit,
        "learning" => &mut options.learning,
        "private_fields" => &mut options.private_fields,
        "private_mode" => &mut options.private_mode,
        _ => return None,
    })
}

/// The settings on disk. A missing file means the defaults; a file that
/// exists but cannot be read is an error, so it is never overwritten.
fn read_options() -> io::Result<Options> {
    let path = paths::config_file().ok_or_else(|| io::Error::other("no settings directory"))?;
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Options::parse(&text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Options::default()),
        Err(e) => Err(e),
    }
}

fn set_flag(key: &str, on: bool) -> io::Result<()> {
    let mut options = read_options()?;
    let value = flag(&mut options, key).ok_or_else(|| io::Error::other("unknown setting"))?;
    *value = on;
    paths::save_options(&options)?;
    // Running contexts pick the change up within half a second.
    super::forget_cached_settings();
    Ok(())
}

fn key<'a>(key: *const c_char) -> Option<&'a str> {
    if key.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(key) }.to_str().ok()
}

/// Reads the setting `key` into `value`. Returns false for an unknown key or
/// an unreadable settings file.
///
/// # Safety
/// `key` is NUL-terminated and `value` points to a `bool`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sweet_macos_get_flag(key_ptr: *const c_char, value: *mut bool) -> bool {
    if value.is_null() {
        return false;
    }
    super::guard(false, || {
        let Some(key) = key(key_ptr) else {
            return false;
        };
        let Ok(mut options) = read_options() else {
            return false;
        };
        match flag(&mut options, key) {
            Some(on) => {
                unsafe { *value = *on };
                true
            }
            None => false,
        }
    })
}

/// Saves the setting `key`. Returns whether it was saved.
///
/// # Safety
/// `key` is NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sweet_macos_set_flag(key_ptr: *const c_char, on: bool) -> bool {
    super::guard(false, || {
        key(key_ptr).is_some_and(|k| set_flag(k, on).is_ok())
    })
}

/// How many words the learning history holds, or -1 when it cannot be read.
#[unsafe(no_mangle)]
pub extern "C" fn sweet_macos_learned_count() -> i64 {
    super::guard(-1, || paths::user_history().map_or(-1, |h| h.len() as i64))
}

/// Forgets everything learned. The running converter rereads the file.
#[unsafe(no_mangle)]
pub extern "C" fn sweet_macos_forget_learning() -> bool {
    super::guard(false, || {
        paths::user_history().is_some_and(|mut h| h.clear().is_ok())
    })
}

/// The version, as a static NUL-terminated string.
#[unsafe(no_mangle)]
pub extern "C" fn sweet_macos_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_key_round_trips_through_the_settings_text() {
        let keys = [
            "neural",
            "live_conversion",
            "suggestions",
            "always_show_suggestions",
            "halfwidth_space",
            "english_words",
            "english_katakana",
            "shift_one_word",
            "dates",
            "emoji",
            "calculator",
            "show_typed_input",
            "undo_commit",
            "learning",
            "private_fields",
            "private_mode",
        ];
        for key in keys {
            for on in [true, false] {
                let mut options = Options::default();
                *flag(&mut options, key).unwrap() = on;
                let mut parsed = Options::parse(&options.to_text());
                assert_eq!(*flag(&mut parsed, key).unwrap(), on, "{key}");
            }
        }
        assert!(flag(&mut Options::default(), "theme").is_none());
    }
}
