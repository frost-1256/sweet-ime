//! Per-user file locations shared by the text service and the settings app.

use std::path::PathBuf;
use std::sync::OnceLock;

static CONFIG_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();
static DATA_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();
static CACHE_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// The v2.0.0 core can run in an AppContainer whose view of `%APPDATA%`
/// differs from the desktop, so the broker passes the real paths in.
pub fn set_config_dir_override(path: PathBuf) {
    let _ = CONFIG_DIR_OVERRIDE.set(path);
}

pub fn set_data_dir_override(path: PathBuf) {
    let _ = DATA_DIR_OVERRIDE.set(path);
}

pub fn set_cache_dir_override(path: PathBuf) {
    let _ = CACHE_DIR_OVERRIDE.set(path);
}

#[cfg(windows)]
fn win_dir(fallback: &str, query: impl Fn(*mut u16, u32) -> u32) -> PathBuf {
    let mut buf = [0u16; 260];
    let len = query(buf.as_mut_ptr(), buf.len() as u32);
    if len > 0 && (len as usize) < buf.len() {
        return PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
    }
    if len as usize >= buf.len() {
        let mut large = vec![0u16; len as usize];
        let got = query(large.as_mut_ptr(), large.len() as u32);
        if got > 0 && (got as usize) < large.len() {
            return PathBuf::from(String::from_utf16_lossy(&large[..got as usize]));
        }
    }
    PathBuf::from(fallback)
}

/// Trusted Windows `System32` directory via `GetSystemDirectoryW`.
#[cfg(windows)]
pub fn system_dir() -> PathBuf {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    // SAFETY: `buf` is writable for `size` UTF-16 code units.
    win_dir(r"C:\Windows\System32", |buf, size| unsafe {
        GetSystemDirectoryW(buf, size)
    })
}

/// Trusted Windows directory via `GetSystemWindowsDirectoryW`.
#[cfg(windows)]
pub fn windows_dir() -> PathBuf {
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    // SAFETY: `buf` is writable for `size` UTF-16 code units.
    win_dir(r"C:\Windows", |buf, size| unsafe {
        GetSystemWindowsDirectoryW(buf, size)
    })
}

#[cfg(windows)]
fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).map(|d| PathBuf::from(d).join("SweetIME"))
}

/// `$var/sweet-ime`, or `$HOME/<fallback>/sweet-ime` (XDG base directories).
#[cfg(not(any(windows, target_os = "macos")))]
fn xdg_dir(var: &str, fallback: &str) -> Option<PathBuf> {
    let base = std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback)))?;
    Some(base.join("sweet-ime"))
}

/// Settings directory: `%APPDATA%\SweetIME` on Windows,
/// `~/Library/Application Support/SweetIME` on macOS, XDG elsewhere.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(path) = CONFIG_DIR_OVERRIDE.get() {
        return Some(path.clone());
    }
    #[cfg(windows)]
    return env_dir("APPDATA");
    #[cfg(target_os = "macos")]
    return std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Application Support/SweetIME"));
    #[cfg(not(any(windows, target_os = "macos")))]
    return xdg_dir("XDG_CONFIG_HOME", ".config");
}

/// Directory for large per-user data (the neural model):
/// `%LOCALAPPDATA%\SweetIME` on Windows, the settings directory on macOS, XDG elsewhere.
pub fn data_dir() -> Option<PathBuf> {
    if let Some(path) = DATA_DIR_OVERRIDE.get() {
        return Some(path.clone());
    }
    #[cfg(windows)]
    return env_dir("LOCALAPPDATA");
    #[cfg(target_os = "macos")]
    return config_dir();
    #[cfg(not(any(windows, target_os = "macos")))]
    return xdg_dir("XDG_DATA_HOME", ".local/share");
}

#[cfg(windows)]
fn in_app_container() -> bool {
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenIsAppContainer};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    static APP_CONTAINER: OnceLock<bool> = OnceLock::new();
    *APP_CONTAINER.get_or_init(|| {
        let mut value = 0u32;
        let mut size = 0;
        unsafe {
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let ok = GetTokenInformation(
                token,
                TokenIsAppContainer,
                (&mut value as *mut u32).cast(),
                std::mem::size_of_val(&value) as u32,
                &mut size,
            ) != 0;
            CloseHandle(token);
            ok && value != 0
        }
    })
}

fn settings_read_path(name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    if in_app_container() {
        return Some(
            PathBuf::from(std::env::var_os("USERPROFILE")?)
                .join(r"AppData\Local\SweetIME\app-container-settings")
                .join(name),
        );
    }
    config_dir().map(|dir| dir.join(name))
}

/// The size limit for the small settings files.
const MAX_SETTING_BYTES: u64 = 256 * 1024;

/// Reads a regular file without ever holding more than `limit` bytes.
fn read_limited(path: &std::path::Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file = crate::user_file::open_regular(path)?;
    if file.metadata()?.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the settings file is too large",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the settings file is too large",
        ));
    }
    Ok(bytes)
}

/// Reads a settings file with a size limit. Settings are small; anything
/// larger is treated as unreadable so a planted file cannot exhaust memory.
fn read_setting(path: &std::path::Path) -> std::io::Result<String> {
    read_setting_text(path, MAX_SETTING_BYTES)
}

fn read_setting_text(path: &std::path::Path, limit: u64) -> std::io::Result<String> {
    let bytes = read_limited(path, limit)?;
    String::from_utf8(bytes)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "the file is not UTF-8"))
}

#[cfg(windows)]
const SHARED_SETTINGS: [&str; 6] = [
    "config.txt",
    "keymap.txt",
    "apps.txt",
    "candidate-font.txt",
    "user_theme.txt",
    "romaji.tsv",
];

#[cfg(windows)]
pub fn windows_settings_stamp() -> [Option<std::time::SystemTime>; 6] {
    SHARED_SETTINGS.map(|name| modified(settings_read_path(name)))
}

/// Publishes only the settings read by the Windows text service.
#[cfg(windows)]
pub fn sync_app_container_settings() -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::windows::process::CommandExt;
    use std::sync::Mutex;

    static PREPARED: Mutex<bool> = Mutex::new(false);
    let mut prepared = PREPARED.lock().unwrap_or_else(|e| e.into_inner());
    let source = config_dir().ok_or_else(|| Error::other("no settings directory"))?;
    let shared = data_dir()
        .ok_or_else(|| Error::other("no local data directory"))?
        .join("app-container-settings");
    if !*prepared || !shared.is_dir() {
        std::fs::create_dir_all(&shared)?;
        let icacls = system_dir().join("icacls.exe");
        let status = std::process::Command::new(icacls)
            .arg(&shared)
            .args(["/grant:r", "*S-1-15-2-1:(OI)(CI)RX", "/Q"])
            .creation_flags(0x0800_0000)
            .status()?;
        if !status.success() {
            return Err(Error::other(format!("settings permissions: {status}")));
        }
        *prepared = true;
    }

    for name in SHARED_SETTINGS {
        let dest = shared.join(name);
        // A romaji table may grow to 1 MiB; the other settings stop at 256 KiB.
        let limit = if name == "romaji.tsv" {
            1024 * 1024
        } else {
            MAX_SETTING_BYTES
        };
        match read_limited(&source.join(name), limit) {
            Ok(bytes) => {
                if read_limited(&dest, limit).is_ok_and(|existing| existing == bytes) {
                    continue;
                }
                crate::user_file::write_bytes_synced(&dest, &bytes)?;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => match std::fs::remove_file(dest) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            },
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn settings_saved() -> std::io::Result<()> {
    #[cfg(windows)]
    sync_app_container_settings()?;
    Ok(())
}

/// Folder of the Windows text service's diagnostic log. The settings app
/// lets app containers (UWP apps such as Sticky Notes) write to it, since
/// they cannot reach the rest of the data folder.
pub fn tsf_debug_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("logs"))
}

/// The same folder seen from inside an app container, where
/// `%LOCALAPPDATA%` names the app's own container folder instead.
#[cfg(windows)]
pub fn tsf_debug_dir_from_profile() -> Option<PathBuf> {
    let profile = PathBuf::from(std::env::var_os("USERPROFILE")?);
    Some(profile.join(r"AppData\Local\SweetIME\logs"))
}

/// Flag file in [`tsf_debug_dir`] that turns on the diagnostic log while it
/// exists. The settings app creates and removes it.
pub const TSF_DEBUG_FLAG: &str = "tsf-debug";

/// The diagnostic log in [`tsf_debug_dir`].
pub const TSF_DEBUG_LOG: &str = "tsf-debug.log";

/// Settings file (`key = value` lines, see `Options`).
pub fn config_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("config.txt"))
}

/// User-defined theme colors and opacity (`user_theme.txt`).
pub fn user_theme_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("user_theme.txt"))
}

pub fn load_user_theme() -> crate::UserTheme {
    settings_read_path("user_theme.txt")
        .and_then(|p| read_setting(&p).ok())
        .map(|t| crate::UserTheme::parse(&t))
        .unwrap_or_default()
}

pub fn save_user_theme(theme: &crate::UserTheme) -> std::io::Result<()> {
    let p = user_theme_file().ok_or_else(|| std::io::Error::other("no settings directory"))?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    crate::user_file::write(&p, &theme.to_text())?;
    // The local file is the source of truth. A failed shared-copy sync must
    // not make the caller treat the color change as failed and skip saving
    // the selected theme.
    let _ = settings_saved();
    Ok(())
}

/// Named user-theme presets (`user_themes.txt`).
pub fn saved_user_themes_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("user_themes.txt"))
}

pub fn load_saved_user_themes() -> std::io::Result<Vec<crate::theme::SavedUserTheme>> {
    let Some(p) = saved_user_themes_file() else {
        return Ok(Vec::new());
    };
    // Match the 8 MiB write limit in user_file, so a saved preset file is
    // always readable again.
    match read_setting_text(&p, 8 * 1024 * 1024) {
        Ok(text) => Ok(crate::theme::parse_saved_user_themes(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

pub fn save_saved_user_themes(themes: &[crate::theme::SavedUserTheme]) -> std::io::Result<()> {
    let p =
        saved_user_themes_file().ok_or_else(|| std::io::Error::other("no settings directory"))?;
    crate::user_file::write(&p, &crate::theme::format_saved_user_themes(themes))
}

/// The Windows candidate window's font family, one name per file.
#[cfg(windows)]
pub fn candidate_font_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("candidate-font.txt"))
}

#[cfg(windows)]
pub fn load_candidate_font() -> String {
    settings_read_path("candidate-font.txt")
        .and_then(|p| read_setting(&p).ok())
        .and_then(|text| text.lines().next().map(str::trim).map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(windows)]
pub fn save_candidate_font(family: &str) -> std::io::Result<()> {
    let path =
        candidate_font_file().ok_or_else(|| std::io::Error::other("no settings directory"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::user_file::write(&path, family)?;
    settings_saved()
}

/// Learning history.
pub fn history_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("history.tsv"))
}

/// The encrypted learning history that v1.0.0-beta.8 wrote instead of
/// [`history_file`], and that apps still running it may write again.
pub fn legacy_history_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("history.dat"))
}

/// The learning history, with the legacy file merged in.
pub fn user_history() -> Option<crate::UserHistory> {
    let history = crate::UserHistory::with_file(history_file()?);
    Some(match legacy_history_file() {
        Some(legacy) => history.with_legacy_file(legacy),
        None => history,
    })
}

/// Conversions the user reported (see [`crate::reports`]).
pub fn reports_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("reports.tsv"))
}

/// Words the user registered by hand.
pub fn user_dict_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("user_dict.tsv"))
}

/// Folder of external dictionaries (`*.dict` lexicons):
/// `dictionaries` in [`data_dir`].
pub fn external_dict_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("dictionaries"))
}

/// External dictionaries that are turned off (`dictionaries.txt`).
pub fn external_dict_settings_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("dictionaries.txt"))
}

/// Turns the user files that v1.0.0-beta.8 encrypted back into plain text
/// (see [`crate::user_file`]). Frontends call it through [`with_user_data`];
/// the settings app calls it at startup.
pub fn unprotect_user_files() {
    crate::user_file::enable_key_store();
    for path in [user_dict_file(), reports_file()].into_iter().flatten() {
        // Best effort: a file that cannot be decrypted yet stays as it is.
        let _ = crate::user_file::unprotect_existing(&path);
    }
}

/// Attaches the learning history and user dictionary in the settings
/// directory.
pub fn with_user_data(mut converter: crate::Converter) -> crate::Converter {
    unprotect_user_files();
    if let Some(history) = user_history() {
        converter = converter.with_history(history);
    }
    if let Some(path) = user_dict_file() {
        converter = converter.with_user_dict(crate::UserDictionary::with_file(path));
    }
    if let (Some(dir), Some(settings)) = (external_dict_dir(), external_dict_settings_file()) {
        converter = converter.with_external_dictionaries(
            crate::external_dict::ExternalDictionaries::new(dir, settings),
        );
    }
    converter
}

/// Last modification time of a user file, if available.
pub fn modified(path: Option<PathBuf>) -> Option<std::time::SystemTime> {
    std::fs::metadata(path?).ok()?.modified().ok()
}

/// Cache of the neural model's quantized weights, which every process using
/// the model maps: `cache` in [`data_dir`] on Windows and macOS,
/// `$XDG_CACHE_HOME/sweet-ime` elsewhere.
pub fn zenz_cache_dir() -> Option<PathBuf> {
    if let Some(path) = CACHE_DIR_OVERRIDE.get() {
        return Some(path.clone());
    }
    #[cfg(any(windows, target_os = "macos"))]
    return data_dir().map(|d| d.join("cache"));
    #[cfg(not(any(windows, target_os = "macos")))]
    return xdg_dir("XDG_CACHE_HOME", ".cache");
}

/// Removes the cached quantized weights (`*.q8` in [`zenz_cache_dir`]), for
/// when the model is gone. Processes that still map a cache keep reading it.
pub fn remove_zenz_cache() {
    let Some(entries) = zenz_cache_dir().and_then(|d| std::fs::read_dir(d).ok()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "q8") {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// User-installed neural model (`zenz.swz` in [`data_dir`]).
pub fn zenz_file() -> Option<PathBuf> {
    data_dir().map(|d| d.join("zenz.swz"))
}

/// Reads the settings file; defaults when missing or unreadable.
pub fn load_options() -> crate::Options {
    settings_read_path("config.txt")
        .and_then(|p| read_options(&p).ok())
        .unwrap_or_default()
}

/// Reads engine options from an explicit settings file.
pub fn read_options(path: &std::path::Path) -> std::io::Result<crate::Options> {
    read_setting(path).map(|text| crate::Options::parse(&text))
}

/// Writes the settings file.
pub fn save_options(o: &crate::Options) -> std::io::Result<()> {
    let p = config_file().ok_or_else(|| std::io::Error::other("no settings directory"))?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    crate::user_file::write_bytes_synced(&p, o.to_text().as_bytes())?;
    settings_saved()
}

/// Turns private mode on or off in the settings file, keeping the other
/// settings as they are on disk. A settings file that exists but cannot be
/// read is left as it is rather than replaced with the defaults.
pub fn save_private_mode(on: bool) -> std::io::Result<()> {
    let path = config_file().ok_or_else(|| std::io::Error::other("no settings directory"))?;
    let mut options = match read_setting(&path) {
        Ok(text) => crate::Options::parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => crate::Options::default(),
        Err(e) => return Err(e),
    };
    options.private_mode = on;
    save_options(&options)
}

/// Asks the settings app to open `page` (for example `about`), whether it
/// starts now or is already running and gets focus.
pub fn request_settings_page(page: &str) -> std::io::Result<()> {
    let path =
        settings_page_file().ok_or_else(|| std::io::Error::other("no settings directory"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::user_file::write(&path, page)
}

/// Per-application modes (see [`crate::app_modes`]).
pub fn apps_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("apps.txt"))
}

/// A settings page the IME asks the next settings launch to open (for example
/// `about` from the taskbar menu). The settings app removes the file.
pub fn settings_page_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("settings-page.txt"))
}

/// Reads the per-application modes; none when the file is missing.
pub fn load_app_modes() -> crate::app_modes::AppModes {
    settings_read_path("apps.txt")
        .and_then(|p| read_setting(&p).ok())
        .map(|t| crate::app_modes::AppModes::parse(&t))
        .unwrap_or_default()
}

/// Writes the per-application modes.
pub fn save_app_modes(m: &crate::app_modes::AppModes) -> std::io::Result<()> {
    let p = apps_file().ok_or_else(|| std::io::Error::other("no settings directory"))?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    crate::user_file::write(&p, &m.to_text())?;
    settings_saved()
}

/// Key bindings (see [`crate::keymap`]).
pub fn keymap_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("keymap.txt"))
}

/// Reads the key bindings; the built-in layout when the file is missing.
pub fn load_keymap() -> crate::Keymap {
    settings_read_path("keymap.txt")
        .and_then(|p| read_setting(&p).ok())
        .map(|t| crate::Keymap::parse(&t))
        .unwrap_or_default()
}

/// Writes the key bindings.
pub fn save_keymap(k: &crate::Keymap) -> std::io::Result<()> {
    let p = keymap_file().ok_or_else(|| std::io::Error::other("no settings directory"))?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    crate::user_file::write(&p, &k.to_text())?;
    settings_saved()
}

/// The user's romaji table (see [`crate::romaji::parse_rules`]).
pub fn romaji_table_file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("romaji.tsv"))
}

/// Reads a romaji table file (UTF-8 or UTF-16): its rows and how many rows
/// were skipped (see [`crate::romaji::parse_rules_counted`]). `Ok(None)` when
/// it is missing; an error when it cannot be read or decoded (see
/// [`crate::text_file::decode_text`]) or is larger than
/// [`crate::romaji::MAX_TABLE_BYTES`].
pub fn read_romaji_table(
    path: &std::path::Path,
) -> std::io::Result<Option<(Vec<crate::romaji::Rule>, usize)>> {
    use std::io::Read;

    let file = match crate::user_file::open_regular(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    // Read one byte past the limit to tell a full-size table from a larger one,
    // even if the file grows while it is read.
    let mut bytes = Vec::new();
    file.take(crate::romaji::MAX_TABLE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > crate::romaji::MAX_TABLE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the table is larger than 1 MiB",
        ));
    }
    let text = crate::text_file::decode_text(&bytes)?;
    Ok(Some(crate::romaji::parse_rules_counted(&text)))
}

/// Reads the user's romaji table; `Ok(None)` when there is none or it has no
/// rows (the built-in table applies).
pub fn load_romaji_rules() -> std::io::Result<Option<Vec<crate::romaji::Rule>>> {
    let Some(path) = settings_read_path("romaji.tsv") else {
        return Ok(None);
    };
    Ok(read_romaji_table(&path)?
        .map(|(rules, _)| rules)
        .filter(|rules| !rules.is_empty()))
}

/// Reads the user's romaji table and makes it the one composers use. A table
/// that cannot be read leaves the current one in place.
pub fn apply_romaji_table() {
    if let Ok(rules) = load_romaji_rules() {
        crate::romaji::set_rules(rules.as_deref());
    }
}

/// Writes the user's romaji table. The new file replaces the old one in a
/// single rename, so readers never see a partly written table.
pub fn save_romaji_rules(rules: &[crate::romaji::Rule]) -> std::io::Result<()> {
    let p = romaji_table_file().ok_or_else(|| std::io::Error::other("no settings directory"))?;
    // A table read from UTF-16 can grow in UTF-8. Keep the old file rather
    // than save one that would not load.
    let text = crate::romaji::format_rules(rules);
    if text.len() as u64 > crate::romaji::MAX_TABLE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the table is larger than 1 MiB",
        ));
    }
    crate::user_file::write(&p, &text)?;
    settings_saved()
}

/// Removes the user's romaji table (back to the built-in table).
pub fn reset_romaji_rules() -> std::io::Result<()> {
    match romaji_table_file().map(std::fs::remove_file) {
        Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => settings_saved(),
    }
}

/// Removes the key bindings file (back to the built-in layout).
pub fn reset_keymap() -> std::io::Result<()> {
    match keymap_file().map(std::fs::remove_file) {
        Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => settings_saved(),
    }
}

/// Reads a settings file for export. A missing file counts as defaults; any
/// other read error is returned, so an export never silently drops settings.
fn read_setting_or_default<T: Default>(
    name: &str,
    parse: impl Fn(&str) -> T,
) -> std::io::Result<T> {
    match settings_read_path(name) {
        Some(path) => match read_setting(&path) {
            Ok(text) => Ok(parse(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(e) => Err(e),
        },
        None => Ok(T::default()),
    }
}

/// Writes the current theme (display settings, user theme and saved presets)
/// to `path` as a theme bundle.
pub fn export_theme(
    path: &std::path::Path,
    selection: crate::theme_bundle::Selection,
) -> std::io::Result<()> {
    // Read only the parts that are selected, so an unreadable part the user
    // left out cannot block the export.
    let bundle = crate::theme_bundle::ThemeBundle {
        display: if selection.appearance {
            Some(read_setting_or_default(
                "config.txt",
                crate::Options::parse,
            )?)
        } else {
            None
        },
        user_theme: if selection.appearance {
            Some(read_setting_or_default(
                "user_theme.txt",
                crate::UserTheme::parse,
            )?)
        } else {
            None
        },
        presets: if selection.presets {
            load_saved_user_themes()?
        } else {
            Vec::new()
        },
    };
    let text = crate::theme_bundle::export_text(&bundle);
    if text.len() > crate::theme_bundle::MAX_BUNDLE_BYTES {
        return Err(std::io::Error::other("the theme is too large to export"));
    }
    crate::user_file::write(path, &text)
}

/// Reads a theme bundle from `path` and applies it. The display settings and
/// user theme in the bundle replace the current ones, and its presets are
/// added to the saved list. Settings that are not part of a theme are kept.
pub fn import_theme(
    path: &std::path::Path,
    selection: crate::theme_bundle::Selection,
) -> std::io::Result<crate::theme_bundle::ImportSummary> {
    let text = read_setting_text(path, crate::theme_bundle::MAX_BUNDLE_BYTES as u64)?;
    let mut bundle = crate::theme_bundle::parse(&text)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    bundle.keep_only(selection);
    let mut summary = crate::theme_bundle::ImportSummary::default();

    if let Some(display) = bundle.display {
        let mut options = match settings_read_path("config.txt") {
            Some(p) => match read_setting(&p) {
                Ok(text) => crate::Options::parse(&text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => crate::Options::default(),
                Err(e) => return Err(e),
            },
            None => crate::Options::default(),
        };
        options.theme = display.theme;
        options.window_fade = display.window_fade;
        options.animation_speed = display.animation_speed;
        options.gaming_mode = display.gaming_mode;
        options.candidate_corner_radius = display.candidate_corner_radius;
        options.candidate_selection_corner_radius = display.candidate_selection_corner_radius;
        options.candidate_row_gap = display.candidate_row_gap;
        options.candidate_separator = display.candidate_separator;
        options.candidate_number_label_style = display.candidate_number_label_style;
        options.candidate_font_weight = display.candidate_font_weight;
        options.candidate_accent_bar = display.candidate_accent_bar;
        options.candidate_accent_bar_width = display.candidate_accent_bar_width;
        options.candidate_reading_size = display.candidate_reading_size;
        options.candidate_reading_color = display.candidate_reading_color;
        options.candidate_border_width = display.candidate_border_width;
        options.candidate_shadow = display.candidate_shadow;
        options.candidate_gaming_border_width = display.candidate_gaming_border_width;
        save_options(&options)?;
    }
    if let Some(user_theme) = bundle.user_theme {
        save_user_theme(&user_theme)?;
    }
    if !bundle.presets.is_empty() {
        let (merged, merge_summary) =
            crate::theme_bundle::merge_presets(&load_saved_user_themes()?, &bundle.presets);
        summary = merge_summary;
        if summary.presets_added > 0 {
            save_saved_user_themes(&merged)?;
        }
    }
    Ok(summary)
}
