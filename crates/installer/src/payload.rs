//! The files to install, compressed and appended to the installer exe.
//!
//! Layout of a bundled installer:
//!   <plain sweet-setup.exe> <payload> <payload length: u64 LE> <FOOTER_MAGIC>
//! Payload:
//!   PAYLOAD_MAGIC, count: u32, then per file:
//!   name_len: u16, name (UTF-8, `\`-separated relative path),
//!   size: u64, compressed_len: u64, deflate data.
//!
//! The plain exe (everything before the payload) doubles as the
//! uninstaller, so it is small.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const PAYLOAD_MAGIC: &[u8; 8] = b"SWPAY001";
const FOOTER_MAGIC: &[u8; 8] = b"SWSETUP1";

pub struct Entry {
    pub name: String,
    pub data: Vec<u8>,
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            collect(&p, out)?;
        } else {
            out.push(p);
        }
    }
    Ok(())
}

/// Writes `<exe without payload><payload of dir><footer>` to `out`.
pub fn bundle(dir: &Path, out: &Path) -> io::Result<()> {
    let plain = plain_exe()?;
    let mut files = Vec::new();
    collect(dir, &mut files)?;
    files.sort();
    if files.len() > u32::MAX as usize {
        return Err(invalid("too many files"));
    }
    let mut payload = Vec::new();
    payload.extend_from_slice(PAYLOAD_MAGIC);
    payload.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for f in &files {
        let rel = f.strip_prefix(dir).map_err(|_| invalid("path"))?;
        let name = rel.to_string_lossy().replace('/', "\\");
        if name.len() > u16::MAX as usize {
            return Err(invalid("file name too long"));
        }
        let data = std::fs::read(f)?;
        let comp = miniz_oxide::deflate::compress_to_vec(&data, 6);
        println!("  {name}: {} -> {} bytes", data.len(), comp.len());
        payload.extend_from_slice(&(name.len() as u16).to_le_bytes());
        payload.extend_from_slice(name.as_bytes());
        payload.extend_from_slice(&(data.len() as u64).to_le_bytes());
        payload.extend_from_slice(&(comp.len() as u64).to_le_bytes());
        payload.extend_from_slice(&comp);
    }
    let mut w = io::BufWriter::new(std::fs::File::create(out)?);
    w.write_all(&plain)?;
    w.write_all(&payload)?;
    w.write_all(&(payload.len() as u64).to_le_bytes())?;
    w.write_all(FOOTER_MAGIC)?;
    w.flush()
}

/// (offset, length) of the payload in this exe, if bundled.
fn locate(f: &mut std::fs::File) -> io::Result<Option<(u64, u64)>> {
    let len = f.seek(SeekFrom::End(0))?;
    if len < 16 {
        return Ok(None);
    }
    f.seek(SeekFrom::End(-16))?;
    let mut tail = [0u8; 16];
    f.read_exact(&mut tail)?;
    if &tail[8..] != FOOTER_MAGIC {
        return Ok(None);
    }
    let plen = u64::from_le_bytes(tail[..8].try_into().unwrap());
    let start = len
        .checked_sub(16 + plen)
        .ok_or_else(|| invalid("payload length"))?;
    Ok(Some((start, plen)))
}

/// This exe's bytes without any payload.
pub fn plain_exe() -> io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(std::env::current_exe()?)?;
    let end = match locate(&mut f)? {
        Some((start, _)) => start,
        None => f.seek(SeekFrom::End(0))?,
    };
    let mut buf = vec![0u8; end as usize];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// Whether this exe carries files to install.
pub fn has_payload() -> bool {
    std::env::current_exe()
        .and_then(std::fs::File::open)
        .and_then(|mut f| locate(&mut f))
        .is_ok_and(|p| p.is_some())
}

/// A payload name must be a plain relative path: no absolute paths, `..`,
/// drive letters, alternate data streams or NUL.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\0')
        && !name
            .split(['\\', '/'])
            .any(|component| component.contains(':'))
        && Path::new(name)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn take<'a>(data: &'a [u8], pos: &mut usize, n: usize) -> io::Result<&'a [u8]> {
    let end = pos
        .checked_add(n)
        .ok_or_else(|| invalid("truncated payload"))?;
    let s = data
        .get(*pos..end)
        .ok_or_else(|| invalid("truncated payload"))?;
    *pos = end;
    Ok(s)
}

/// Reads and decompresses the payload.
pub fn read() -> io::Result<Vec<Entry>> {
    let mut f = std::fs::File::open(std::env::current_exe()?)?;
    let (start, len) = locate(&mut f)?.ok_or_else(|| invalid("no payload"))?;
    let mut p = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(start))?;
    f.read_exact(&mut p)?;
    if p.len() < 12 || &p[..8] != PAYLOAD_MAGIC {
        return Err(invalid("bad payload"));
    }
    let count = u32::from_le_bytes(p[8..12].try_into().unwrap()) as usize;
    // Each entry needs at least 18 bytes (name length, size, compressed
    // length, and the name/data themselves). Reject a count that cannot fit
    // before reserving memory for it.
    if count > (p.len() - 12) / 18 {
        return Err(invalid("bad payload entry count"));
    }
    let mut pos = 12;
    let mut out = Vec::new();
    out.try_reserve(count)
        .map_err(|_| invalid("payload entry count too large"))?;
    for _ in 0..count {
        let nlen = u16::from_le_bytes(take(&p, &mut pos, 2)?.try_into().unwrap()) as usize;
        let name = String::from_utf8(take(&p, &mut pos, nlen)?.to_vec())
            .map_err(|_| invalid("name"))?;
        let size = u64::from_le_bytes(take(&p, &mut pos, 8)?.try_into().unwrap()) as usize;
        let clen = u64::from_le_bytes(take(&p, &mut pos, 8)?.try_into().unwrap()) as usize;
        let data = miniz_oxide::inflate::decompress_to_vec_with_limit(take(&p, &mut pos, clen)?, size)
            .map_err(|_| invalid("corrupt file data"))?;
        if data.len() != size || !valid_name(&name) {
            return Err(invalid("corrupt payload entry"));
        }
        out.push(Entry { name, data });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_names_must_be_plain_relative_paths() {
        assert!(valid_name("x64\\sweet_tsf.dll"));
        assert!(valid_name("licenses/sweet-ime.txt"));
        assert!(!valid_name(""));
        assert!(!valid_name("..\\evil"));
        assert!(!valid_name("C:\\evil"));
        assert!(!valid_name("x64\\sweet_tsf.dll:stream"));
        assert!(!valid_name("x64\\a\0b"));
    }

    #[test]
    fn take_rejects_length_overflow() {
        let data = [0u8; 4];
        let mut pos = 1;
        assert!(take(&data, &mut pos, usize::MAX).is_err());
        let mut pos = 0;
        assert_eq!(take(&data, &mut pos, 2).unwrap(), &[0, 0]);
        assert_eq!(pos, 2);
    }
}
