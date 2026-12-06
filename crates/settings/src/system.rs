//! Helper programs the settings app starts.
//!
//! The settings app is not privileged, but a helper must not come from a
//! user-writable directory earlier on `PATH`. Raw distros keep them in
//! `/usr/bin` or `/bin`; NixOS and Guix keep root-owned copies in their store
//! directories on `PATH`, so those are accepted too.

#[cfg(not(windows))]
pub(crate) fn command(name: &str) -> std::process::Command {
    // Prefer the fixed system locations. If a copy exists there but fails the
    // check, stop rather than execute it or fall through to a PATH copy that
    // may be less trustworthy.
    for dir in ["/usr/bin", "/bin"] {
        let path = std::path::Path::new(dir).join(name);
        match std::fs::canonicalize(&path) {
            Ok(real) if trusted(&real) => return std::process::Command::new(real),
            Ok(_) => return blocked(),
            Err(_) => {}
        }
    }
    // NixOS and Guix put root-owned store paths on PATH. Spawn the resolved
    // path so replacing a symlink in a writable directory later has no effect.
    if let Some(real) = std::env::var_os("PATH").and_then(|dirs| {
        std::env::split_paths(&dirs).find_map(|dir| {
            std::fs::canonicalize(dir.join(name))
                .ok()
                .filter(|path| trusted(path))
        })
    }) {
        return std::process::Command::new(real);
    }
    blocked()
}

/// A path that does not exist: spawning it fails instead of searching `PATH`
/// for a copy that did not pass the checks.
#[cfg(not(windows))]
fn blocked() -> std::process::Command {
    std::process::Command::new("/nonexistent/sweet-ime-helper")
}

/// Whether the file and its directory are root-owned and not writable by
/// group or others.
#[cfg(not(windows))]
fn trusted(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Some(parent) = path.parent() else {
        return false;
    };
    let root_owned = |m: &std::fs::Metadata| m.uid() == 0 && m.mode() & 0o022 == 0;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && root_owned(&m))
        && std::fs::metadata(parent).is_ok_and(|m| m.is_dir() && root_owned(&m))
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
