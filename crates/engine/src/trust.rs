//! Integrity sidecars for user-imported external dictionaries and models.
//!
//! When the settings app or `get-zenz.ps1` imports an external dictionary or
//! neural model, it writes a `<file>.sha256` sidecar next to it. Whenever a
//! sidecar is present, [`verify_sidecar`] strictly checks the SHA-256 digest
//! so corrupted or truncated files are rejected. Files imported by earlier
//! versions (which have no sidecar) remain readable unless
//! `SWEET_IME_REQUIRE_SIDECAR=1` is set.

use std::ffi::OsString;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const SIDECAR_SUFFIX: &str = ".sha256";
const MAX_SIDECAR_BYTES: u64 = 4096;

/// Whether missing sidecars should be rejected (opt-in strict mode).
pub fn require_sidecar() -> bool {
    std::env::var("SWEET_IME_REQUIRE_SIDECAR").as_deref() == Ok("1")
}

/// The sidecar path for `path` (`foo.dict` -> `foo.dict.sha256`).
pub fn sidecar_path(path: &Path) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(SIDECAR_SUFFIX);
    PathBuf::from(name)
}

/// Verifies `path` against its `<file>.sha256` sidecar when present.
///
/// - Present and matching: `Ok(())`.
/// - Present and malformed or mismatched: `Err(...)` (even in debug builds).
/// - Missing (`NotFound`): `Ok(())` for pre-upgrade compatibility unless
///   `SWEET_IME_REQUIRE_SIDECAR=1` is set.
pub fn verify_sidecar(path: &Path) -> io::Result<()> {
    verify_sidecar_inner(path, require_sidecar())
}

/// Verifies an already-open regular `file` for `path` against its sidecar and
/// rewinds `file` back to offset 0 afterwards.
pub fn verify_sidecar_file(path: &Path, file: &mut std::fs::File) -> io::Result<()> {
    verify_sidecar_with(path, require_sidecar(), || sha256_open_file(file))
}

fn verify_sidecar_inner(path: &Path, require: bool) -> io::Result<()> {
    verify_sidecar_with(path, require, || sha256_file(path))
}

fn verify_sidecar_with(
    path: &Path,
    require: bool,
    hash_actual: impl FnOnce() -> io::Result<String>,
) -> io::Result<()> {
    let sidecar = sidecar_path(path);
    let file = match crate::user_file::open_regular(&sidecar) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound && !require => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the integrity hash is malformed",
            ));
        }
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the file has no integrity hash; re-import it from the settings app",
            ));
        }
    };
    let mut raw = Vec::new();
    file.take(MAX_SIDECAR_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_SIDECAR_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the integrity hash is malformed",
        ));
    }
    let text = String::from_utf8(raw).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the integrity hash is malformed",
        )
    })?;
    let expected = text.trim();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the integrity hash is malformed",
        ));
    }
    let actual = hash_actual()?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the file does not match its integrity hash",
        ));
    }
    Ok(())
}

/// Writes the sha256 sidecar for a file the settings app just imported.
pub fn write_sidecar(path: &Path) -> io::Result<()> {
    let digest = sha256_file(path)?;
    crate::user_file::write(&sidecar_path(path), &format!("{digest}\n"))
}

fn sha256_open_file(file: &mut std::fs::File) -> io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let digest = sha256_reader(file)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(digest)
}

fn sha256_reader(reader: &mut impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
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

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = crate::user_file::open_regular(path)?;
    sha256_reader(&mut file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_verifies_present_hashes_and_allows_legacy_files_unless_required() {
        let path = std::env::temp_dir().join(format!("sweet-ime-trust-{}", std::process::id()));
        let sidecar = sidecar_path(&path);
        let _ = std::fs::remove_file(&sidecar);
        std::fs::write(&path, b"trusted").unwrap();

        // Pre-upgrade file without a sidecar stays readable unless required.
        assert!(verify_sidecar_inner(&path, false).is_ok());
        assert!(verify_sidecar_inner(&path, true).is_err());

        // Present sidecar is strictly verified.
        write_sidecar(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap().trim().len(), 64);
        assert!(verify_sidecar_inner(&path, false).is_ok());
        assert!(verify_sidecar_inner(&path, true).is_ok());

        // Corrupted file or malformed sidecar is always rejected.
        std::fs::write(&path, b"tampered").unwrap();
        assert!(verify_sidecar_inner(&path, false).is_err());
        std::fs::write(&sidecar, "not-a-hash\n").unwrap();
        assert!(verify_sidecar_inner(&path, false).is_err());

        let _ = std::fs::remove_file(&sidecar);
        let _ = std::fs::remove_file(&path);
    }
}
