//! Trusted external inputs (v2.0.0 prototype).
//!
//! Dictionaries and neural models live in the user's data directory, so the
//! settings app writes a `<file>.sha256` sidecar next to each file it imports.
//! Release builds refuse a file without a matching sidecar; debug builds and
//! tests may set `SWEET_IME_ALLOW_UNTRUSTED=1` (or simply run in debug).

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const SIDECAR_SUFFIX: &str = ".sha256";

/// Whether the process may read external inputs without a sidecar.
pub fn allow_untrusted() -> bool {
    cfg!(debug_assertions) || std::env::var("SWEET_IME_ALLOW_UNTRUSTED").as_deref() == Ok("1")
}

/// The sidecar path for `path` (`foo.dict` -> `foo.dict.sha256`).
pub fn sidecar_path(path: &Path) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(SIDECAR_SUFFIX);
    PathBuf::from(name)
}

/// Refuses an external dictionary or model unless its sidecar matches.
pub fn verify_sidecar(path: &Path) -> io::Result<()> {
    if allow_untrusted() {
        return Ok(());
    }
    let sidecar = sidecar_path(path);
    let text = std::fs::read_to_string(&sidecar).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the file has no trusted hash; re-import it from the settings app",
        )
    })?;
    let expected = text.trim();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the trusted hash is malformed",
        ));
    }
    let actual = sha256_file(path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the file does not match its trusted hash",
        ));
    }
    Ok(())
}

/// Writes the sha256 sidecar for a file the settings app just imported.
pub fn write_sidecar(path: &Path) -> io::Result<()> {
    let digest = sha256_file(path)?;
    crate::user_file::write(&sidecar_path(path), &format!("{digest}\n"))
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = crate::user_file::open_regular(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_names_and_hashes_are_stable() {
        let path = std::env::temp_dir().join(format!(
            "sweet-ime-trust-{}",
            std::process::id()
        ));
        std::fs::write(&path, b"trusted").unwrap();
        write_sidecar(&path).unwrap();
        let sidecar = std::fs::read_to_string(sidecar_path(&path)).unwrap();
        assert_eq!(sidecar.trim().len(), 64);
        assert_eq!(sha256_file(&path).unwrap().len(), 64);
        let _ = std::fs::remove_file(sidecar_path(&path));
        let _ = std::fs::remove_file(&path);
    }
}
