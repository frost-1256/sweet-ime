//! Helper programs the settings app starts.
//!
//! The settings app is not privileged, but a helper must not come from a
//! user-writable directory earlier on `PATH`. Raw distros keep them in
//! `/usr/bin` or `/bin`; NixOS and Guix keep root-owned copies in their store
//! directories on `PATH`, so those are accepted too.

/// Opens a regular file, failing on directories, FIFOs, or device nodes.
/// On Unix `O_NONBLOCK` prevents blocking before `is_file()` runs.
pub(crate) fn open_regular(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(target_os = "macos")]
        const O_NONBLOCK: i32 = 0x0004;
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        const O_NONBLOCK: i32 = 0;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(path)?
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the file is not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(windows)]
pub(crate) fn windows_system_exe(rel: &str) -> std::path::PathBuf {
    sweet_engine::paths::system_dir().join(rel)
}

#[cfg(windows)]
pub(crate) fn windows_dir_exe(name: &str) -> std::path::PathBuf {
    sweet_engine::paths::windows_dir().join(name)
}

#[cfg(windows)]
pub(crate) fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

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

/// Whether `path` is a root-owned regular file not writable by group or others,
/// and all ancestor directories up to `/` are root-owned and not user-writable.
#[cfg(not(windows))]
fn trusted(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Some(parent) = path.parent() else {
        return false;
    };
    let root_file = |m: &std::fs::Metadata| m.uid() == 0 && m.mode() & 0o022 == 0;
    let root_dir = |m: &std::fs::Metadata| {
        m.is_dir()
            && m.uid() == 0
            // Allow sticky group-writable system stores such as Nix's 01775 /nix/store,
            // while rejecting any world-writable directory (such as /tmp).
            && (m.mode() & 0o022 == 0 || m.mode() & 0o1002 == 0o1000)
    };
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || !root_file(&meta) {
        return false;
    }
    parent
        .ancestors()
        .all(|ancestor| std::fs::symlink_metadata(ancestor).is_ok_and(|m| root_dir(&m)))
}

/// The updater's curl: the build's pinned copy when the package sets
/// `SWEET_IME_CURL`, then a trusted system copy.
#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn curl() -> std::process::Command {
    match option_env!("SWEET_IME_CURL").filter(|path| !path.is_empty()) {
        Some(path) => std::process::Command::new(path),
        None => command("curl"),
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn trusted_rejects_paths_under_world_writable_ancestors() {
        let dir = std::env::temp_dir().join(format!("sweet-system-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("fake-bin");
        let _ = std::fs::write(&file, b"");
        assert!(!trusted(&file));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
