//! Helper programs the settings app starts.
//!
//! The settings app is not privileged, but a helper must not come from a
//! user-writable directory earlier on `PATH`. Raw distros keep them in
//! `/usr/bin` or `/bin`; NixOS and Guix keep root-owned copies in their store
//! directories on `PATH`, so those are accepted too.

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn command(name: &str) -> std::process::Command {
    if let Some(path) = ["/usr/bin", "/bin"]
        .into_iter()
        .map(|dir| std::path::Path::new(dir).join(name))
        .find(|path| trusted(path))
    {
        return std::process::Command::new(path);
    }
    if let Some(path) = std::env::var_os("PATH").and_then(|dirs| {
        std::env::split_paths(&dirs)
            .map(|dir| dir.join(name))
            .find(|path| trusted(path))
    }) {
        return std::process::Command::new(path);
    }
    // Fail rather than let the OS search PATH for an untrusted copy.
    std::process::Command::new(format!("/usr/bin/{name}"))
}

/// Whether the file is root-owned and not writable by group or others.
#[cfg(not(any(windows, target_os = "macos")))]
fn trusted(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0)
}

/// The updater's curl: the build's pinned copy when the package sets
/// `SWEET_IME_CURL`, then a trusted system copy.
#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn curl() -> std::process::Command {
    match option_env!("SWEET_IME_CURL") {
        Some(path) => std::process::Command::new(path),
        None => command("curl"),
    }
}
