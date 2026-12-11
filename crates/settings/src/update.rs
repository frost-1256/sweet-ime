//! Update check against GitHub Releases and installation on Windows, macOS,
//! and Linux installs from the release archive.
//!
//! Requests go through `curl`, which ships with Windows 10 and later and is
//! on the PATH of the Linux package.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sweet_engine::paths;
use sweet_ui::eframe::egui;

const REPO: &str = "frost-1256/sweet-ime";
/// The signed checksum list, its Ed25519 signature and its ML-DSA-65
/// signature in each release.
const MANIFEST: &str = "SHA256SUMS";
const MANIFEST_SIG: &str = "SHA256SUMS.sig";
const MANIFEST_P384: &str = "SHA256SUMS.p384";
const MANIFEST_MLDSA: &str = "SHA256SUMS.mldsa";
/// The largest GitHub Releases JSON payload the updater reads.
const MAX_API_BYTES: u64 = 8 * 1024 * 1024;
/// The largest installer or archive the updater downloads.
const MAX_INSTALLER_BYTES: u64 = 512 * 1024 * 1024;
/// The release asset that updates this platform.
pub fn installer() -> String {
    #[cfg(windows)]
    return "SweetIME-Setup.exe".into();
    #[cfg(target_os = "macos")]
    return "SweetIME-macOS.zip".into();
    #[cfg(not(any(windows, target_os = "macos")))]
    format!("SweetIME-Linux-{}.tar.gz", std::env::consts::ARCH)
}
/// The running version. Debug and Linux pre-release builds can pretend to be
/// another one with `SWEET_UPDATE_CURRENT` to try the update flow.
pub fn current() -> String {
    current_from(
        env!("CARGO_PKG_VERSION"),
        cfg!(debug_assertions),
        cfg!(target_os = "linux"),
        std::env::var("SWEET_UPDATE_CURRENT").ok().as_deref(),
    )
}

fn current_from(pkg: &str, debug: bool, linux: bool, override_ver: Option<&str>) -> String {
    if (debug || (linux && is_prerelease(pkg)))
        && let Some(v) = override_ver.map(str::trim).filter(|v| valid_tag(v))
    {
        return v.trim_start_matches('v').to_string();
    }
    pkg.to_string()
}

/// Whether this is a pre-release build, which shows debugging tools on Linux.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn is_prerelease_build() -> bool {
    is_prerelease(env!("CARGO_PKG_VERSION"))
}

/// A published release.
#[derive(Clone, Debug)]
pub struct Release {
    /// The release tag, such as `v1.2.3`.
    pub tag: String,
    /// Version without the leading `v`.
    pub version: String,
    pub notes: String,
    pub page: String,
    pub installer: Option<Asset>,
}

#[derive(Clone, Debug)]
pub struct Asset {
    pub url: String,
    /// The release asset's file name, as listed in `SHA256SUMS`.
    pub name: String,
    pub size: u64,
    pub sha256: Option<String>,
}

/// `1.2.3` style version as numbers; a pre-release suffix is ignored.
fn parse_version(v: &str) -> Vec<u64> {
    let v = v.trim().trim_start_matches('v');
    let core = v.split(['-', '+']).next().unwrap_or("");
    core.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// Orders versions by Semantic Versioning precedence: `1.0.0-beta.2` <
/// `1.0.0-beta.10` < `1.0.0`. Build metadata after `+` is ignored.
fn compare_versions(a: &str, b: &str) -> Ordering {
    fn split(v: &str) -> (Vec<u64>, Option<&str>) {
        let v = v.trim().trim_start_matches('v');
        let v = v.split('+').next().unwrap_or("");
        match v.split_once('-') {
            Some((core, pre)) => (parse_version(core), Some(pre)),
            None => (parse_version(v), None),
        }
    }
    let ((mut x, pa), (mut y, pb)) = (split(a), split(b));
    let n = x.len().max(y.len());
    x.resize(n, 0);
    y.resize(n, 0);
    x.cmp(&y).then_with(|| match (pa, pb) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(p), Some(q)) => compare_prerelease(p, q),
    })
}

/// Dot-separated identifiers: numbers compare numerically and sort before
/// words, and a longer list wins when one is a prefix of the other.
fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let (mut ia, mut ib) = (a.split('.'), b.split('.'));
    loop {
        let order = match (ia.next(), ib.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => match (x.parse::<u64>(), y.parse::<u64>()) {
                (Ok(m), Ok(n)) => m.cmp(&n),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                (Err(_), Err(_)) => x.cmp(y),
            },
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

/// Which releases the update check offers. Each channel includes the more
/// stable ones before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Channel {
    Stable,
    Beta,
    Alpha,
}

impl Channel {
    pub const ALL: [Channel; 3] = [Channel::Stable, Channel::Beta, Channel::Alpha];

    pub fn label(self) -> &'static str {
        match self {
            Channel::Stable => "正式版",
            Channel::Beta => "ベータ版",
            Channel::Alpha => "アルファ版",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Beta => "beta",
            Channel::Alpha => "alpha",
        }
    }

    fn parse(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.key() == key)
    }

    /// The channel a version is published on: alpha pre-releases on alpha,
    /// other pre-releases (beta, rc) on beta.
    pub fn of(version: &str) -> Self {
        let version = version.trim().trim_start_matches('v');
        match version.split('+').next().unwrap_or("").split_once('-') {
            None => Channel::Stable,
            Some((_, pre)) if pre.starts_with("alpha") => Channel::Alpha,
            Some(_) => Channel::Beta,
        }
    }

    pub fn offers(self, version: &str) -> bool {
        Channel::of(version) <= self
    }
}

/// Whether `latest` is a newer version than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    compare_versions(latest, current) == Ordering::Greater
}

fn is_prerelease(version: &str) -> bool {
    version.split('+').next().unwrap_or_default().contains('-')
}

fn curl() -> std::process::Command {
    #[cfg(windows)]
    let mut command = crate::system::hidden_command(crate::system::windows_system_exe("curl.exe"));
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("/usr/bin/curl");
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = crate::system::curl();
    sweet_engine::net::secure_curl(&mut command);
    command
}

fn drain_stderr(stderr: std::process::ChildStderr) -> String {
    use std::io::Read;
    const MAX_STDERR_BYTES: u64 = 8 * 1024;
    let mut buf = Vec::new();
    let _ = stderr.take(MAX_STDERR_BYTES).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).trim().to_string()
}

fn run(c: &mut std::process::Command) -> Result<Vec<u8>, String> {
    use std::io::Read;

    let mut child = c
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl を実行できません: {e}"))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let err_handle = std::thread::spawn(move || drain_stderr(stderr));
    let mut out = Vec::new();
    let read_res = stdout.take(MAX_API_BYTES + 1).read_to_end(&mut out);
    if out.len() as u64 > MAX_API_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        let _ = err_handle.join();
        return Err("応答が大きすぎます".into());
    }
    let status = child
        .wait()
        .map_err(|e| format!("curl を実行できません: {e}"))?;
    let err = err_handle.join().unwrap_or_default();
    read_res.map_err(|e| format!("応答を読めません: {e}"))?;
    if !status.success() {
        return Err(format!("通信に失敗しました: {err}"));
    }
    Ok(out)
}

/// Parses the `releases/latest` API response.
fn parse_release(json: &[u8]) -> Result<Release, String> {
    let v: serde_json::Value =
        serde_json::from_slice(json).map_err(|e| format!("応答を読めません: {e}"))?;
    if v["draft"].as_bool().unwrap_or(false) || v["prerelease"].as_bool().unwrap_or(false) {
        return Err("正式版が見つかりませんでした".into());
    }
    let release = release_from(&v)?;
    if !Channel::Stable.offers(&release.version) {
        return Err("正式版が見つかりませんでした".into());
    }
    Ok(release)
}

/// The newest published release on `channel` in a `releases` API response,
/// preferring one with the installer of this platform.
fn newest_release(json: &[u8], channel: Channel) -> Result<Release, String> {
    let v: serde_json::Value =
        serde_json::from_slice(json).map_err(|e| format!("応答を読めません: {e}"))?;
    let releases: Vec<Release> = v
        .as_array()
        .ok_or("応答にリリースの一覧がありません")?
        .iter()
        .filter(|r| !r["draft"].as_bool().unwrap_or(false))
        .filter_map(|r| release_from(r).ok())
        .filter(|r| channel.offers(&r.version))
        .collect();
    let newest = |with_installer: bool| {
        releases
            .iter()
            .filter(|r| !with_installer || r.installer.is_some())
            .max_by(|a, b| compare_versions(&a.version, &b.version))
            .cloned()
    };
    newest(true)
        .or_else(|| newest(false))
        .ok_or_else(|| "リリースがありません".into())
}

fn release_from(v: &serde_json::Value) -> Result<Release, String> {
    let tag = v["tag_name"]
        .as_str()
        .ok_or("応答にバージョンがありません")?;
    if !valid_tag(tag) {
        return Err("リリースのタグが不正です".into());
    }
    let name = installer();
    let expected_url = format!("https://github.com/{REPO}/releases/download/{tag}/{name}");
    let installer = v["assets"].as_array().into_iter().flatten().find_map(|a| {
        let url = a["browser_download_url"].as_str()?;
        if a["name"].as_str()? != name || url != expected_url {
            return None;
        }
        Some(Asset {
            url: url.to_string(),
            name: name.clone(),
            size: a["size"].as_u64().unwrap_or(0),
            sha256: a["digest"]
                .as_str()
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(str::to_ascii_lowercase),
        })
    });
    Ok(Release {
        tag: tag.to_string(),
        version: tag.trim_start_matches('v').to_string(),
        notes: v["body"].as_str().unwrap_or("").trim().to_string(),
        page: format!("https://github.com/{REPO}/releases/tag/{tag}"),
        installer,
    })
}

/// A release tag that is safe to put in a URL and a file name: `vX.Y.Z` with
/// an optional `-pre.release` suffix. The version is never used as a path
/// component any more, but the tag still builds the download URL.
fn valid_tag(tag: &str) -> bool {
    let rest = tag.strip_prefix('v').unwrap_or(tag);
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let mut parts = core.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !numeric(major) || !numeric(minor) || !numeric(patch) {
        return false;
    }
    pre.is_none_or(|pre| {
        !pre.is_empty()
            && pre
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    })
}

/// Fetches the newest release on `channel`.
pub fn fetch_latest(channel: Channel) -> Result<Release, String> {
    match channel {
        Channel::Stable => parse_release(&get(&format!(
            "https://api.github.com/repos/{REPO}/releases/latest"
        ))?),
        _ => newest_release(
            &get(&format!(
                "https://api.github.com/repos/{REPO}/releases?per_page=30"
            ))?,
            channel,
        ),
    }
}

fn get(url: &str) -> Result<Vec<u8>, String> {
    run(curl().args([
        "-q",
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "15",
        "--max-time",
        "20",
        "--max-redirs",
        "5",
        "--max-filesize",
        "8388608",
        "-H",
        "Accept: application/vnd.github+json",
        "-H",
        "User-Agent: sweet-ime-updater",
        "--",
        url,
    ]))
}

/// How many times [`get_release_file`] tries one file.
const RELEASE_FILE_ATTEMPTS: usize = 3;

/// Downloads a small release file (the signed manifest and its signatures).
/// The release host can be much slower than the API on some networks
/// (#342), so this allows more time than [`get`] and tries again after a
/// failure.
fn get_release_file(url: &str) -> Result<Vec<u8>, String> {
    retry(RELEASE_FILE_ATTEMPTS, Duration::from_secs(2), || {
        run(curl().args(release_file_args(url)))
    })
}

/// Calls `attempt` until it succeeds, at most `attempts` times, and returns
/// the last result. Each call starts from nothing: curl's own `--retry`
/// would append the retried body to the bytes already written to stdout.
fn retry<T>(
    attempts: usize,
    delay: Duration,
    mut attempt: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let mut result = attempt();
    for _ in 1..attempts {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(delay);
        result = attempt();
    }
    result
}

fn release_file_args(url: &str) -> [&str; 18] {
    [
        "-q",
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "15",
        "--max-time",
        "120",
        "--max-redirs",
        "5",
        "--max-filesize",
        "1048576",
        "-H",
        "User-Agent: sweet-ime-updater",
        "--",
        url,
    ]
}

#[cfg(windows)]
fn sha256_reader(mut r: impl std::io::Read) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    sweet_engine::trust::sha256_file(path)
}

/// The signed list of release asset hashes (`sha256sum` format).
#[derive(Clone, Debug)]
struct Manifest {
    hashes: HashMap<String, String>,
}

/// The first line of a manifest, which binds it to one release tag.
const MANIFEST_HEADER: &str = "# sweet-ime-release ";

/// Parses a manifest only when its signed header names `tag`, so an older
/// signed checksum list cannot authorize a downgrade under a newer tag.
fn parse_manifest(tag: &str, text: &str) -> Option<Manifest> {
    let mut lines = text.lines();
    let signed_tag = lines.next()?.strip_prefix(MANIFEST_HEADER)?.trim();
    if signed_tag != tag {
        return None;
    }
    Some(Manifest {
        hashes: lines
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let hash = fields.next()?;
                let name = fields.next()?;
                (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
                    .then(|| (name.to_string(), hash.to_ascii_lowercase()))
            })
            .collect(),
    })
}

/// The Ed25519 public key (base64) compiled into the updater, if any.
fn manifest_key() -> Option<&'static str> {
    option_env!("SWEET_IME_MANIFEST_PUBKEY").filter(|key| !key.is_empty())
}

/// The ML-DSA-65 public key (base64) compiled into the updater, if any.
fn mldsa_key() -> Option<&'static str> {
    option_env!("SWEET_IME_MLDSA_PUBKEY").filter(|key| !key.is_empty())
}

/// The P-384 public key (base64, uncompressed SEC1 point) compiled into the
/// updater, if any.
fn p384_key() -> Option<&'static str> {
    option_env!("SWEET_IME_P384_PUBKEY").filter(|key| !key.is_empty())
}

/// Whether this build expects a signed manifest. With any key configured a
/// release without the matching signatures is refused, never silently checked
/// against the GitHub API digest alone.
fn manifest_keys_configured() -> bool {
    manifest_key().is_some() || p384_key().is_some() || mldsa_key().is_some()
}

/// Downloads and verifies `SHA256SUMS` and its signatures for `tag`.
///
/// Every configured signature must verify: Ed25519, P-384 and ML-DSA-65.
/// `Ok(None)` means this build has no key. With a key, a manifest that cannot
/// be downloaded or verified is an error that says why, and nothing is
/// installed, so a missing or invalid signature cannot silently fall back to
/// an API digest.
fn fetch_manifest(tag: &str) -> Result<Option<Manifest>, String> {
    let ed25519 = manifest_key();
    let p384 = p384_key();
    let mldsa = mldsa_key();
    if ed25519.is_none() && p384.is_none() && mldsa.is_none() {
        return Ok(None);
    }
    let base = format!("https://github.com/{REPO}/releases/download/{tag}");
    let fetch = |name: &str| {
        get_release_file(&format!("{base}/{name}"))
            .map_err(|e| format!("署名マニフェスト（{name}）を取得できません: {e}"))
    };
    let text =
        |name: &str| String::from_utf8(fetch(name)?).map_err(|_| format!("{name} を読めません"));
    let data = fetch(MANIFEST)?;
    let ed_sig = ed25519.map(|_| text(MANIFEST_SIG)).transpose()?;
    let p384_sig = p384.map(|_| text(MANIFEST_P384)).transpose()?;
    let ml_sig = mldsa.map(|_| text(MANIFEST_MLDSA)).transpose()?;
    verify_manifest_signatures(
        ed25519,
        p384,
        mldsa,
        &data,
        ed_sig.as_deref(),
        p384_sig.as_deref(),
        ml_sig.as_deref(),
    )
    .map_err(|e| format!("署名マニフェストの署名を確認できません: {e}"))?;
    let data = String::from_utf8(data).map_err(|_| format!("{MANIFEST} を読めません"))?;
    parse_manifest(tag, &data)
        .map(Some)
        .ok_or_else(|| format!("署名マニフェストが {tag} のものではありません"))
}

/// Verifies every configured signature. Each must be present and valid when
/// its public key is compiled in; a missing half is an error, never a silent
/// fallback.
fn verify_manifest_signatures(
    ed25519: Option<&str>,
    p384: Option<&str>,
    mldsa: Option<&str>,
    data: &[u8],
    ed25519_signature: Option<&str>,
    p384_signature: Option<&str>,
    mldsa_signature: Option<&str>,
) -> Result<(), String> {
    if let Some(key) = ed25519 {
        let signature = ed25519_signature.ok_or_else(|| "Ed25519 署名がありません".to_string())?;
        verify_manifest(key, data, signature)?;
    }
    if let Some(key) = p384 {
        let signature = p384_signature.ok_or_else(|| "P-384 署名がありません".to_string())?;
        let key = sweet_sign::decode_p384_public_key(key)?;
        sweet_sign::p384_verify(&key, data, signature)?;
    }
    if let Some(key) = mldsa {
        let signature = mldsa_signature.ok_or_else(|| "ML-DSA 署名がありません".to_string())?;
        let key = sweet_sign::decode_public_key(key)?;
        sweet_sign::verify(&key, data, signature)?;
    }
    Ok(())
}

fn verify_manifest(public_key: &str, data: &[u8], signature: &str) -> Result<(), String> {
    use base64::Engine as _;
    use ed25519_dalek::{Signature, VerifyingKey};
    let key = base64::engine::general_purpose::STANDARD
        .decode(public_key.trim())
        .map_err(|e| format!("公開鍵を読めません: {e}"))?;
    let key: [u8; 32] = key
        .try_into()
        .map_err(|_| "公開鍵の長さが違います".to_string())?;
    let verifying = VerifyingKey::from_bytes(&key).map_err(|e| format!("公開鍵が不正です: {e}"))?;
    let signature = base64::engine::general_purpose::STANDARD
        .decode(signature.trim())
        .map_err(|e| format!("署名を読めません: {e}"))?;
    let signature: [u8; 64] = signature
        .try_into()
        .map_err(|_| "署名の長さが違います".to_string())?;
    verifying
        .verify_strict(data, &Signature::from_bytes(&signature))
        .map_err(|_| "署名が一致しません".to_string())
}

/// The trusted SHA-256 for an asset. With a signed manifest, the manifest's
/// hash is the trust anchor; otherwise the GitHub API digest is used.
fn expected_hash(asset: &Asset, manifest: Option<&Manifest>) -> Result<String, String> {
    if let Some(manifest) = manifest {
        manifest
            .hashes
            .get(&asset.name)
            .cloned()
            .ok_or_else(|| "署名マニフェストにこのファイルがありません".to_string())
    } else if manifest_keys_configured() {
        Err("このリリースには署名マニフェストがないため検証できません".into())
    } else {
        asset
            .sha256
            .clone()
            .ok_or_else(|| "このリリースはハッシュが公開されていないため検証できません".to_string())
    }
}

/// Checks the downloaded file's size and SHA-256 against [`expected_hash`].
fn verify_asset(asset: &Asset, path: &Path, manifest: Option<&Manifest>) -> Result<(), String> {
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if asset.size != 0 && size != asset.size {
        return Err(format!(
            "ダウンロードしたファイルのサイズが違います({size} / {} バイト)",
            asset.size
        ));
    }
    let want = expected_hash(asset, manifest)?;
    let got = sha256_file(path).map_err(|e| e.to_string())?;
    if got != want {
        return Err("ダウンロードしたファイルのハッシュが一致しません".into());
    }
    Ok(())
}

/// Opens the downloaded Windows installer with `FILE_SHARE_READ` only (blocking
/// write, delete, and rename by other processes), verifies its size and SHA-256
/// through that handle, and returns the handle so it stays locked across
/// `CreateProcess` in [`launch`].
#[cfg(windows)]
fn verify_and_lock_windows_asset(
    asset: &Asset,
    path: &Path,
    manifest: Option<&Manifest>,
) -> Result<std::fs::File, String> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 0x1;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|e| format!("インストーラーを開けません: {e}"))?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    if asset.size != 0 && size != asset.size {
        return Err(format!(
            "ダウンロードしたファイルのサイズが違います({size} / {} バイト)",
            asset.size
        ));
    }
    let want = expected_hash(asset, manifest)?;
    let got = sha256_reader(&mut file).map_err(|e| e.to_string())?;
    if got != want {
        return Err("ダウンロードしたファイルのハッシュが一致しません".into());
    }
    Ok(file)
}

/// Downloads the installer into the temporary directory and checks it.
fn download(asset: &Asset, dest: &Path, manifest: Option<&Manifest>) -> Result<PathBuf, String> {
    use std::io::{Read, Write};

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("更新用フォルダーを作れません: {e}"))?;
    }
    let _ = std::fs::remove_file(dest);
    let max = if asset.size == 0 {
        MAX_INSTALLER_BYTES
    } else {
        asset.size.min(MAX_INSTALLER_BYTES)
    };
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|e| format!("更新ファイルを作れません: {e}"))?;
    let mut child = curl()
        .args([
            "-q",
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "15",
            "--max-time",
            "900",
            "--max-redirs",
            "5",
            "--max-filesize",
        ])
        .arg(max.to_string())
        .args(["--", &asset.url])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl を実行できません: {e}"))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let err_handle = std::thread::spawn(move || drain_stderr(stderr));
    let mut buf = vec![0u8; 64 * 1024];
    let mut written: u64 = 0;
    let stream_err = loop {
        match stdout.read(&mut buf) {
            Ok(0) => break None,
            Ok(n) => {
                written = written.saturating_add(n as u64);
                if written > max {
                    break Some("ダウンロードしたファイルが大きすぎます".to_string());
                }
                if let Err(e) = file.write_all(&buf[..n]) {
                    break Some(format!("ダウンロードファイルを保存できません: {e}"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => break Some(format!("ダウンロードに失敗しました: {e}")),
        }
    };
    drop(file);
    if let Some(err_msg) = stream_err {
        let _ = child.kill();
        let _ = child.wait();
        let _ = err_handle.join();
        let _ = std::fs::remove_file(dest);
        return Err(err_msg);
    }
    let status = child
        .wait()
        .map_err(|e| format!("curl を実行できません: {e}"))?;
    let stderr_msg = err_handle.join().unwrap_or_default();
    if !status.success() {
        let _ = std::fs::remove_file(dest);
        return Err(format!("通信に失敗しました: {stderr_msg}"));
    }
    if let Err(e) = verify_asset(asset, dest, manifest) {
        let _ = std::fs::remove_file(dest);
        return Err(e);
    }
    Ok(dest.to_path_buf())
}

#[cfg(windows)]
fn create_ready_event() -> Result<(windows::Win32::Foundation::HANDLE, String), String> {
    use std::hash::{BuildHasher, Hasher};
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateEventW;
    use windows::core::HSTRING;

    for _ in 0..8 {
        let random = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let name = format!(
            "Local\\SweetImeUpdateReady-{}-{random:016x}",
            std::process::id()
        );
        let wide = HSTRING::from(&name);
        let handle = unsafe { CreateEventW(None, true, false, &wide) }
            .map_err(|e| format!("インストーラーを起動できません: {e}"))?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            continue;
        }
        return Ok((handle, name));
    }
    Err("インストーラーの準備イベントを作成できません".into())
}

/// Starts the downloaded installer in update mode. Keeps `lock` (`FILE_SHARE_READ`
/// only) held until the child signals `--ready-event` after locking itself and
/// verifying its own payload, preventing any TOCTOU swap before elevation.
#[cfg(windows)]
fn launch(installer: &Path, lock: std::fs::File, expected: &str) -> Result<(), String> {
    use std::time::Instant;
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::WaitForSingleObject;

    struct EventHandle(windows::Win32::Foundation::HANDLE);
    impl Drop for EventHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    let (event, event_name) = create_ready_event()?;
    let event = EventHandle(event);
    let mut child = std::process::Command::new(installer)
        .arg("--update")
        .arg("--expected-sha256")
        .arg(expected)
        .arg("--ready-event")
        .arg(&event_name)
        .spawn()
        .map_err(|e| format!("インストーラーを起動できません: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if unsafe { WaitForSingleObject(event.0, 50) } == WAIT_OBJECT_0 {
            drop(lock);
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(format!("インストーラーが準備前に終了しました ({status})"));
            }
            Ok(None) if Instant::now() >= deadline => {
                if unsafe { WaitForSingleObject(event.0, 0) } == WAIT_OBJECT_0 {
                    drop(lock);
                    return Ok(());
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err("インストーラーの起動がタイムアウトしました".into());
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("インストーラーの状態を確認できません: {e}"));
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn install_macos(asset: &Asset, archive: &Path, manifest: Option<&Manifest>) -> Result<(), String> {
    let archive = download(asset, archive, manifest)?;
    let output = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(include_str!("../../../macos/install.sh"))
        .args(["sweet-ime-install", "--archive"])
        .arg(archive)
        .output()
        .map_err(|e| format!("インストーラーを起動できません: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let message = String::from_utf8_lossy(&output.stderr);
        Err(format!("アップデートに失敗しました: {}", message.trim()))
    }
}

/// Where a Linux install from the release archive lives, so an update can
/// run the new archive's install.sh with the same locations.
#[cfg(not(any(windows, target_os = "macos")))]
#[derive(Debug, PartialEq, Eq)]
pub struct LinuxInstall {
    /// `install.sh` options; empty for the default /usr/local install.
    args: Vec<String>,
}

/// Finds how this copy of the settings app was installed. Copies from Nix
/// or a distribution package are updated by their package manager.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn linux_install() -> Result<LinuxInstall, String> {
    const MANUAL: &str =
        "この環境では自動で更新できません。リリースページから新しいバージョンを入れてください。";
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| format!("設定アプリの場所がわかりません: {e}"))?;
    let record = match exe
        .parent()
        .and_then(Path::parent)
        .map(|prefix| prefix.join("share/sweet-ime/install.conf"))
    {
        Some(path) => match read_install_record(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            // An unreadable or user-controlled record could redirect a
            // privileged install; do not guess the locations.
            Err(_) => return Err(MANUAL.into()),
        },
        None => None,
    };
    // nix/package.nix sets SWEET_IME_PACKAGE=nix when building.
    let nix_build = option_env!("SWEET_IME_PACKAGE") == Some("nix");
    linux_install_from(&exe, record.as_deref(), nix_build)
}

/// Reads the small install record through a nonblocking, no-follow, regular-file
/// handle in a root-controlled directory. A user-writable record or symlink
/// must not choose the addon destination for a privileged update.
#[cfg(not(any(windows, target_os = "macos")))]
fn read_install_record(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // Linux and Android both use this value for O_NONBLOCK.
    const O_NONBLOCK: i32 = 0o4000;
    #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
    const O_NOFOLLOW: i32 = 0o100000;
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
    const O_NOFOLLOW: i32 = 0o400000;
    const MAX_RECORD_BYTES: u64 = 4096;

    if !path.parent().is_some_and(root_controlled) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the install record directory is not root-controlled",
        ));
    }
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the install record is not a regular file",
        ));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK | O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the install record is not root-controlled",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the install record is too large",
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the install record is not UTF-8",
        )
    })
}

/// Whether `path` and every existing ancestor are non-symlink, root-owned
/// directories that other users cannot modify. Missing components are allowed:
/// their nearest existing parent is checked instead, while `.`/`..` components
/// are always rejected.
#[cfg(not(any(windows, target_os = "macos")))]
fn root_controlled(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return false;
    }
    for ancestor in path.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if !meta.is_dir()
                    || meta.uid() != 0
                    || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1002 != 0o1000)
                {
                    return false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
    }
    true
}

#[cfg(not(any(windows, target_os = "macos")))]
fn linux_install_from(
    exe: &Path,
    record: Option<&str>,
    nix_build: bool,
) -> Result<LinuxInstall, String> {
    const MANUAL: &str =
        "この環境では自動で更新できません。リリースページから新しいバージョンを入れてください。";
    if nix_build || exe.starts_with("/nix/store") {
        return Err("NixOS では、flake の sweet-ime 入力を更新して再ビルドすると新しいバージョンになります。".into());
    }
    let prefix = exe
        .parent()
        .filter(|bin| bin.file_name().is_some_and(|name| name == "bin"))
        .and_then(Path::parent)
        .ok_or(MANUAL)?;
    // install.sh records the locations it used. Older archives installed
    // to /usr/local without a record.
    let Some(record) = record else {
        return if prefix == Path::new("/usr/local") && root_controlled(prefix) {
            Ok(LinuxInstall { args: Vec::new() })
        } else {
            Err(MANUAL.into())
        };
    };
    let mut prefix_value: Option<&str> = None;
    let mut addon_value: Option<&str> = None;
    let mut ibus_component_value: Option<&str> = None;
    for line in record.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let raw_path = Path::new(value);
        if !value.starts_with('/')
            || raw_path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
        {
            return Err(MANUAL.into());
        }
        match key.trim() {
            "PREFIX" if prefix_value.is_none() => prefix_value = Some(value),
            "ADDON_DIR" if addon_value.is_none() => addon_value = Some(value),
            "IBUS_COMPONENT_DIR" if ibus_component_value.is_none() => {
                ibus_component_value = Some(value);
            }
            "PREFIX" | "ADDON_DIR" | "IBUS_COMPONENT_DIR" => {
                // install.sh takes the last value, so a duplicate would let it
                // install somewhere other than the copy this app checked.
                return Err(MANUAL.into());
            }
            _ => {}
        }
    }
    let Some(prefix_value) = prefix_value else {
        return Err(MANUAL.into());
    };
    // The record may name a symlink to the install root; compare the
    // resolved directories so a legitimate symlinked prefix still updates.
    let recorded_prefix =
        std::fs::canonicalize(prefix_value).unwrap_or_else(|_| PathBuf::from(prefix_value));
    let actual_prefix = std::fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
    if recorded_prefix != actual_prefix || !root_controlled(&actual_prefix) {
        return Err(MANUAL.into());
    }
    // Pass the resolved destinations, not the recorded spellings: a symlink
    // in the record must not be re-resolved after this check.
    let mut args = vec![
        "--prefix".to_string(),
        actual_prefix.to_string_lossy().into_owned(),
    ];
    for (flag, value) in [
        ("--addon-dir", addon_value),
        ("--ibus-component-dir", ibus_component_value),
    ] {
        let Some(value) = value else { continue };
        let path = std::fs::canonicalize(value).unwrap_or_else(|_| PathBuf::from(value));
        if !root_controlled(&path) {
            return Err(MANUAL.into());
        }
        args.extend([flag.to_string(), path.to_string_lossy().into_owned()]);
    }
    Ok(LinuxInstall { args })
}

/// Downloads the release archive, runs its install.sh as root through
/// polkit, and restarts an active fcitx5 instance so it loads the new addon.
#[cfg(not(any(windows, target_os = "macos")))]
fn install_linux(asset: &Asset, archive: &Path, manifest: Option<&Manifest>) -> Result<(), String> {
    run_linux_install(asset, archive, false, manifest)
}

/// Does everything [`install_linux`] does up to polkit, but runs
/// `install.sh --help` instead of installing and leaves fcitx5 running.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn rehearse_linux_install(asset: &Asset, tag: &str) -> Result<(), String> {
    let staging = StagingDir::create().map_err(|e| format!("更新用フォルダーを作れません: {e}"))?;
    let archive = staging.path().join(installer());
    let manifest = fetch_manifest(tag)?;
    run_linux_install(asset, &archive, true, manifest.as_ref())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn run_linux_install(
    asset: &Asset,
    archive: &Path,
    rehearse: bool,
    manifest: Option<&Manifest>,
) -> Result<(), String> {
    let args = if rehearse {
        vec!["--help".to_string()]
    } else {
        linux_install()?.args
    };
    // Take the expected hash from the signed manifest or the API digest, not
    // from the downloaded file, so a file swapped after verification cannot
    // change what the root helper accepts.
    let expected = expected_hash(asset, manifest)?;
    download(asset, archive, manifest)?;
    // Copy, verify, and unpack the archive again as root. The downloaded
    // copy is in a directory this user can write to, so the privileged
    // step must not trust anything unpacked there.
    let helper = linux_update_helper();
    let output = crate::system::command("pkexec")
        .args(["/bin/sh", "-c", helper.as_str(), "sweet-ime-update"])
        .arg(archive)
        .arg(&expected)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("pkexec を実行できません(polkit が必要です): {e}"))?;
    match output.status.code() {
        Some(0) => {}
        // pkexec: the dialog was dismissed or authorization failed.
        Some(126 | 127) => {
            return Err("管理者の認証ができなかったため、更新を中止しました".into());
        }
        _ => {
            let message = String::from_utf8_lossy(&output.stderr);
            return Err(format!("アップデートに失敗しました: {}", message.trim()));
        }
    }
    if rehearse {
        return Ok(());
    }
    // Reload fcitx5 if it is already running. IBus users reload at sign-in.
    let fcitx_running = crate::system::command("dbus-send")
        .args([
            "--session",
            "--print-reply=literal",
            "--dest=org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus.NameHasOwner",
            "string:org.fcitx.Fcitx5",
        ])
        .output()
        .is_ok_and(|output| {
            output.status.success() && output.stdout.trim_ascii() == b"boolean true"
        });
    if fcitx_running {
        let _ = crate::system::command("fcitx5")
            .args(["-r", "-d"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    Ok(())
}

/// The root-side half of a Linux update. It re-checks the archive hash,
/// unpacks it into a root-owned directory, and only then runs `install.sh`.
#[cfg(not(any(windows, target_os = "macos")))]
fn linux_update_helper() -> String {
    format!(
        r#"set -eu
PATH=/usr/bin:/bin
archive=$1
want=$2
shift 2
[ ! -L "$archive" ] && [ -f "$archive" ] || {{ echo "invalid update archive" >&2; exit 1; }}
dir=$(mktemp -d) || exit 1
trap 'rm -rf "$dir"' EXIT
head -c {limit} < "$archive" > "$dir/update.tar.gz" || exit 1
bytes=$(wc -c < "$dir/update.tar.gz")
[ "$bytes" -le {max_bytes} ] || {{ echo "update archive too large" >&2; exit 1; }}
got=$(sha256sum "$dir/update.tar.gz" | cut -d' ' -f1)
[ "$got" = "$want" ] || {{ echo "update archive hash mismatch" >&2; exit 1; }}
tar --no-same-owner --no-same-permissions -xzf "$dir/update.tar.gz" -C "$dir" || exit 1
script="$dir/sweet-ime-linux-{arch}/install.sh"
[ ! -L "$script" ] && [ -f "$script" ] || {{ echo "update archive has no install.sh" >&2; exit 1; }}
/bin/bash "$script" "$@"
"#,
        arch = std::env::consts::ARCH,
        limit = MAX_INSTALLER_BYTES + 1,
        max_bytes = MAX_INSTALLER_BYTES,
    )
}

/// Runs `true` through pkexec to check that polkit can authorize the user.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn try_pkexec() -> Result<(), String> {
    let program = ["/usr/bin/true", "/bin/true"]
        .into_iter()
        .find(|path| Path::new(path).exists())
        .ok_or("true コマンドが見つかりません")?;
    let status = crate::system::command("pkexec")
        .arg(program)
        .stdin(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("pkexec を実行できません: {e}"))?;
    match status.code() {
        Some(0) => Ok(()),
        Some(126) => Err("認証ダイアログが閉じられたか、認証に失敗しました(終了コード 126)".into()),
        Some(127) => Err("認証できませんでした。polkit の認証エージェントが動いていない可能性があります(終了コード 127)".into()),
        code => Err(format!("pkexec が失敗しました(終了コード {code:?})")),
    }
}

/// Checks what the Linux notification and update need, one line per item.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn linux_diagnostics() -> Vec<(&'static str, Result<String, String>)> {
    let version = |program: &str| {
        crate::system::command(program)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("見つかりません: {e}"))
            .and_then(|output| {
                let text = String::from_utf8_lossy(&output.stdout);
                let line = text.lines().next().unwrap_or("").trim().to_string();
                if output.status.success() {
                    Ok(line)
                } else {
                    Err(format!("--version が失敗しました: {line}"))
                }
            })
    };
    let install = linux_install().map(|install| {
        if install.args.is_empty() {
            "tar.gz 版(/usr/local、記録なし)".to_string()
        } else {
            format!("tar.gz 版(install.sh {})", install.args.join(" "))
        }
    });
    let temp = StagingDir::create()
        .map(|staging| {
            let dir = staging.path();
            dir.parent().unwrap_or(dir).display().to_string()
        })
        .map_err(|e| format!("作れません: {e}"));
    vec![
        ("自動更新", install),
        ("アセット", Ok(installer())),
        ("notify-send", version("notify-send")),
        ("pkexec", version("pkexec")),
        ("tar", version("tar")),
        ("curl", version("curl")),
        ("fcitx5", version("fcitx5")),
        ("一時フォルダー", temp),
    ]
}

#[cfg(not(any(windows, target_os = "macos")))]
#[derive(Debug, PartialEq, Eq)]
pub enum NotifyChoice {
    Open,
    Skip,
    Dismissed,
}

/// Shows a desktop notification about `r` and waits for the user's choice.
/// Returns `None` when no notification could be shown.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn notify(r: &Release) -> Option<NotifyChoice> {
    let title = "Sweet IME のアップデート";
    let body = format!(
        "Sweet IME {} が公開されています(いまは {})。",
        r.version,
        current()
    );
    let base = || {
        let mut c = crate::system::command("notify-send");
        c.args(["--app-name=Sweet IME", "--icon=sweet-ime"]);
        c.stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        c
    };
    let open = if linux_install().is_ok() && r.installer.is_some() {
        "更新する"
    } else {
        "詳しく見る"
    };
    let output = base()
        .arg("--wait")
        .arg(format!("--action=open={open}"))
        .arg("--action=skip=このバージョンはスキップ")
        .args([title, body.as_str()])
        .output()
        .ok()?;
    if output.status.success() {
        return Some(match String::from_utf8_lossy(&output.stdout).trim() {
            "open" => NotifyChoice::Open,
            "skip" => NotifyChoice::Skip,
            _ => NotifyChoice::Dismissed,
        });
    }
    // libnotify before 0.7.9 has no actions.
    base()
        .args([title, body.as_str()])
        .status()
        .ok()
        .filter(|status| status.success())
        .map(|_| NotifyChoice::Dismissed)
}

// --- Remembered state (last check, skipped version) ---

#[derive(Default)]
pub struct Remembered {
    pub last_check: u64,
    pub skip: String,
    /// The channel the user chose.
    pub channel: Option<Channel>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// An unpredictable, per-update staging folder in the temporary directory.
/// The name must not be guessable: another local user on a shared `/tmp`
/// could otherwise pre-create it and redirect the download.
fn staging_dir() -> std::path::PathBuf {
    use std::hash::{BuildHasher, Hasher};
    let r1 = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let r2 = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    std::env::temp_dir().join(format!("sweet-ime-update-{r1:016x}{r2:016x}"))
}

struct StagingDir {
    path: Option<PathBuf>,
}

impl StagingDir {
    fn create() -> std::io::Result<Self> {
        for _ in 0..8 {
            let dir = staging_dir();
            match create_staging_dir(&dir) {
                Ok(()) => return Ok(Self { path: Some(dir) }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a fresh staging folder",
        ))
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("staging dir already kept")
    }

    #[cfg(windows)]
    fn keep(&mut self) {
        self.path = None;
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if let Some(dir) = self.path.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Creates the staging folder, failing if anything already exists at the
/// path. On Unix only the user can enter it.
fn create_staging_dir(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::DirBuilder::new().create(dir)
    }
}

impl Remembered {
    pub fn load() -> Self {
        let state = paths::load_update_state();
        Self {
            last_check: state.last_check,
            skip: state.skip,
            channel: state.channel.as_deref().and_then(Channel::parse),
        }
    }

    fn save(&self) {
        let state = sweet_engine::config_toml::UpdateState {
            last_check: self.last_check,
            skip: self.skip.clone(),
            channel: self.channel.map(|c| c.key().to_owned()),
        };
        let _ = paths::save_update_state(&state);
    }

    /// Whether a background check is due (at most about once a day).
    #[cfg(not(target_os = "macos"))]
    pub fn due(&self) -> bool {
        now().saturating_sub(self.last_check) >= Duration::from_secs(20 * 3600).as_secs()
    }

    /// The channel to check: by default the one of the running build, so a
    /// beta updates to the next beta and a release stays on releases.
    pub fn channel(&self) -> Channel {
        self.channel
            .unwrap_or_else(|| Channel::of(env!("CARGO_PKG_VERSION")))
    }

    /// Reloads, changes one field, and saves, so a long-running check or a
    /// notification cannot write back an older channel or skip value.
    fn update(&mut self, f: impl FnOnce(&mut Self)) {
        let mut current = Self::load();
        f(&mut current);
        current.save();
        *self = current;
    }

    pub fn checked(&mut self) {
        self.update(|r| r.last_check = now());
    }

    pub fn set_channel(&mut self, channel: Channel) {
        self.update(|r| r.channel = Some(channel));
    }

    #[cfg(not(target_os = "macos"))]
    pub fn skip(&mut self, version: &str) {
        self.update(|r| r.skip = version.to_string());
    }

    /// Forgets the last check and the skipped version for a test run.
    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn reset_check(&mut self) {
        self.update(|r| {
            r.last_check = 0;
            r.skip.clear();
        });
    }
}

// --- UI state machine ---

pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading(Release),
    /// The installer is running; the caller should close.
    #[cfg(windows)]
    Launched,
    #[cfg(not(windows))]
    Installed,
    Failed(String),
}

enum Event {
    Checked(Result<Release, String>),
    #[cfg(windows)]
    Launched(Result<(), String>),
    #[cfg(not(windows))]
    Installed(Result<(), String>),
}

pub struct Updater {
    pub state: State,
    /// The channel to check (see [`Remembered::channel`]).
    pub channel: Channel,
    rx: Option<Receiver<Event>>,
    download_path: Option<(PathBuf, u64)>,
    /// Set by the install worker once the signed manifest is verified.
    manifest_ready: Arc<AtomicBool>,
}

impl Updater {
    pub fn new() -> Self {
        Self {
            state: State::Idle,
            channel: Remembered::load().channel(),
            rx: None,
            download_path: None,
            manifest_ready: Arc::default(),
        }
    }

    /// Starts with a known release (from a check done before the window opened).
    #[cfg(not(target_os = "macos"))]
    pub fn with_release(r: Release) -> Self {
        Self {
            state: State::Available(r),
            channel: Remembered::load().channel(),
            rx: None,
            download_path: None,
            manifest_ready: Arc::default(),
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.state, State::Checking | State::Downloading(_))
    }

    pub fn check(&mut self, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        self.start_check(ctx);
    }

    pub fn select_channel(&mut self, channel: Channel, ctx: &egui::Context) {
        if matches!(self.state, State::Downloading(_)) {
            return;
        }
        self.channel = channel;
        Remembered::load().set_channel(channel);
        // Replacing the receiver discards any result from the old channel.
        self.start_check(ctx);
    }

    fn start_check(&mut self, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        let channel = self.channel;
        std::thread::spawn(move || {
            let _ = tx.send(Event::Checked(fetch_latest(channel)));
            ctx.request_repaint();
        });
        self.rx = Some(rx);
        self.state = State::Checking;
    }

    /// Downloads and launches the installer of the available release.
    pub fn install(&mut self, ctx: &egui::Context) {
        let State::Available(r) = &self.state else {
            return;
        };
        let Some(asset) = r.installer.clone() else {
            self.state = State::Failed("このリリースにはインストーラーがありません".into());
            return;
        };
        let r = r.clone();
        let tag = r.tag.clone();
        let staging = match StagingDir::create() {
            Ok(dir) => dir,
            Err(e) => {
                self.state = State::Failed(format!("更新用フォルダーを作れません: {e}"));
                return;
            }
        };
        let dest = staging.path().join(installer());
        self.download_path = Some((dest.clone(), asset.size));
        let manifest_ready = Arc::new(AtomicBool::new(false));
        self.manifest_ready = manifest_ready.clone();
        let (tx, rx) = channel();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            #[cfg(windows)]
            let mut staging = staging;
            #[cfg(not(windows))]
            let _staging = staging;
            let manifest = fetch_manifest(&tag);
            manifest_ready.store(true, AtomicOrdering::Relaxed);
            #[cfg(windows)]
            {
                let res = manifest.and_then(|manifest| {
                    let path = download(&asset, &dest, manifest.as_ref())?;
                    let want = expected_hash(&asset, manifest.as_ref())?;
                    let lock = verify_and_lock_windows_asset(&asset, &path, manifest.as_ref())?;
                    launch(&path, lock, &want)
                });
                if res.is_ok() {
                    staging.keep();
                }
                let _ = tx.send(Event::Launched(res));
            }
            #[cfg(target_os = "macos")]
            let _ =
                tx.send(Event::Installed(manifest.and_then(|manifest| {
                    install_macos(&asset, &dest, manifest.as_ref())
                })));
            #[cfg(not(any(windows, target_os = "macos")))]
            let _ =
                tx.send(Event::Installed(manifest.and_then(|manifest| {
                    install_linux(&asset, &dest, manifest.as_ref())
                })));
            ctx2.request_repaint();
        });
        self.rx = Some(rx);
        self.state = State::Downloading(r);
    }

    /// Whether the signed manifest is still being fetched, before the
    /// download starts.
    pub fn fetching_manifest(&self) -> bool {
        matches!(self.state, State::Downloading(_))
            && !self.manifest_ready.load(AtomicOrdering::Relaxed)
    }

    /// Download progress as a fraction.
    pub fn progress(&self) -> Option<f32> {
        let (p, total) = self.download_path.as_ref()?;
        let have = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        (*total > 0).then(|| (have as f32 / *total as f32).min(1.0))
    }

    /// Handles finished background work.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.rx else { return };
        if matches!(self.state, State::Downloading(_)) {
            // Keep the progress bar moving.
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        let ev = match rx.try_recv() {
            Ok(ev) => ev,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                self.state = State::Failed("アップデート処理が中断されました".into());
                return;
            }
        };
        self.rx = None;
        self.state = match ev {
            Event::Checked(Ok(r)) => {
                let mut m = Remembered::load();
                m.checked();
                if is_newer(&r.version, &current()) {
                    State::Available(r)
                } else {
                    State::UpToDate
                }
            }
            Event::Checked(Err(e)) => State::Failed(e),
            #[cfg(windows)]
            Event::Launched(Ok(())) => State::Launched,
            #[cfg(windows)]
            Event::Launched(Err(e)) => State::Failed(e),
            #[cfg(not(windows))]
            Event::Installed(Ok(())) => State::Installed,
            #[cfg(not(windows))]
            Event::Installed(Err(e)) => State::Failed(e),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_update_worker_leaves_the_busy_state() {
        let (tx, rx) = channel();
        let mut updater = Updater {
            state: State::Checking,
            channel: Channel::Stable,
            rx: Some(rx),
            download_path: None,
            manifest_ready: Arc::default(),
        };
        let ctx = egui::Context::default();
        updater.poll(&ctx);
        assert!(updater.busy());
        drop(tx);
        updater.poll(&ctx);
        assert!(matches!(updater.state, State::Failed(_)));
        assert!(!updater.busy());
    }

    #[test]
    fn manifest_is_not_fetched_without_a_key() {
        if manifest_keys_configured() {
            return;
        }
        assert!(matches!(fetch_manifest("v0.0.0"), Ok(None)));
    }

    #[test]
    fn release_files_get_more_time_and_retries() {
        // A slow release host (#342) took 30 seconds for a 4 KB signature,
        // past the 20 seconds API calls get.
        let args = release_file_args("https://example.invalid/SHA256SUMS");
        let value = |flag: &str| {
            let at = args.iter().position(|a| *a == flag).unwrap();
            args[at + 1]
        };
        assert_eq!(value("--max-time"), "120");
        assert_eq!(value("--proto"), "=https");
        // A retry inside curl would append to the partial body on stdout.
        assert!(!args.contains(&"--retry"));
        assert_eq!(args.last(), Some(&"https://example.invalid/SHA256SUMS"));
    }

    #[test]
    fn retry_returns_only_the_successful_attempt() {
        let mut calls = 0;
        let result = retry(3, Duration::ZERO, || {
            calls += 1;
            if calls == 1 {
                Err("curl: (28) timed out".to_string())
            } else {
                Ok(vec![calls])
            }
        });
        assert_eq!(result, Ok(vec![2]));
        assert_eq!(calls, 2);
    }

    #[test]
    fn retry_gives_up_with_the_last_error() {
        let mut calls = 0;
        let result: Result<(), String> = retry(3, Duration::ZERO, || {
            calls += 1;
            Err(format!("attempt {calls}"))
        });
        assert_eq!(result, Err("attempt 3".to_string()));
        assert_eq!(calls, 3);
    }

    #[test]
    fn staging_directory_names_are_unpredictable_and_fresh() {
        let a = staging_dir();
        let b = staging_dir();
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(std::env::temp_dir().as_path()));
        // Creating it twice must not reuse an existing directory.
        let _ = std::fs::remove_dir(&a);
        create_staging_dir(&a).unwrap();
        assert!(create_staging_dir(&a).is_err());
        let _ = std::fs::remove_dir(&a);
    }

    #[test]
    fn rejects_unsafe_release_tags() {
        assert!(valid_tag("v1.2.3"));
        assert!(valid_tag("1.2.3-beta.1"));
        assert!(!valid_tag("v1.2"));
        assert!(!valid_tag("v1.2.3/../../x"));
        assert!(!valid_tag("v1.2.3\\x"));
        assert!(!valid_tag("v1.2.3:stream"));
        assert!(!valid_tag("v1.2.3-alpha/../../x"));
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("v0.1.3", "0.1.2"));
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(is_newer("0.1.10", "0.1.9"));
        assert!(!is_newer("v0.1.2", "0.1.2"));
        assert!(!is_newer("0.1.1", "0.1.2"));
        assert!(!is_newer("0.1.2-rc1", "0.1.2"));
        assert!(is_newer("0.5.0", "0.5.0-alpha.1"));
        assert!(!is_newer("0.5.0+build-info", "0.5.0"));
        assert!(is_newer("1.0.0-beta.5", "1.0.0-beta.4"));
        assert!(is_newer("1.0.0-beta.10", "1.0.0-beta.9"));
        assert!(!is_newer("1.0.0-beta.4", "1.0.0-beta.5"));
        assert!(is_newer("1.0.0-beta.1", "1.0.0-alpha.3"));
        assert!(is_newer("1.0.0-beta.1", "1.0.0-beta"));
        assert!(is_newer("1.0.0-rc.1", "1.0.0-beta.11"));
        assert!(is_newer("1.0.1-beta.1", "1.0.0"));
        assert!(!is_newer("1.0.0-beta.6", "1.0.0"));
    }

    #[test]
    fn picks_the_newest_release_with_an_installer() {
        let release = |tag: &str, draft: bool, with_installer: bool| {
            let assets = if with_installer {
                let name = installer();
                format!(
                    r#"[{{"name": "{name}", "size": 1, "browser_download_url": "https://github.com/{REPO}/releases/download/{tag}/{name}"}}]"#
                )
            } else {
                "[]".to_string()
            };
            format!(r#"{{"tag_name": "{tag}", "draft": {draft}, "assets": {assets}}}"#)
        };
        let json = format!(
            "[{}, {}, {}, {}, {}]",
            release("v1.1.0-alpha.1", false, true),
            release("v1.0.0-beta.10", true, true),
            release("v1.0.0-beta.9", false, false),
            release("v1.0.0-beta.8", false, true),
            release("v0.9.0", false, true),
        );
        let newest = |channel| newest_release(json.as_bytes(), channel).unwrap().version;
        assert_eq!(newest(Channel::Alpha), "1.1.0-alpha.1");
        assert_eq!(newest(Channel::Beta), "1.0.0-beta.8");
        assert_eq!(newest(Channel::Stable), "0.9.0");
        let json = format!("[{}]", release("v1.0.0-beta.9", false, false));
        assert_eq!(
            newest_release(json.as_bytes(), Channel::Beta)
                .unwrap()
                .version,
            "1.0.0-beta.9"
        );
        assert!(newest_release(json.as_bytes(), Channel::Stable).is_err());
    }

    #[test]
    fn sorts_versions_into_channels() {
        assert_eq!(Channel::of("v1.0.0"), Channel::Stable);
        assert_eq!(Channel::of("1.0.0+build"), Channel::Stable);
        assert_eq!(Channel::of("1.0.0-beta.5"), Channel::Beta);
        assert_eq!(Channel::of("1.0.0-rc.1"), Channel::Beta);
        assert_eq!(Channel::of("1.0.0-alpha.9"), Channel::Alpha);
        assert!(Channel::Beta.offers("1.0.0"));
        assert!(!Channel::Beta.offers("1.1.0-alpha.1"));
        assert!(!Channel::Stable.offers("1.0.0-beta.5"));
        assert!(Channel::Alpha.offers("1.0.0-beta.5"));
    }

    #[test]
    fn parses_release_json() {
        let json = r###"{
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/frost-1256/sweet-ime/releases/tag/v0.2.0",
            "body": "## What's Changed\n* Things\n",
            "assets": [
                {"name": "other.zip", "size": 1, "browser_download_url": "https://github.com/frost-1256/sweet-ime/releases/download/v0.2.0/other.zip"},
                {"name": "@installer@", "size": 123, "digest": "sha256:ABCDEF",
                 "browser_download_url": "https://github.com/frost-1256/sweet-ime/releases/download/v0.2.0/@installer@"}
            ]
        }"###.replace("@installer@", &installer());
        let r = parse_release(json.as_bytes()).unwrap();
        assert_eq!(r.version, "0.2.0");
        assert_eq!(r.notes, "## What's Changed\n* Things");
        let a = r.installer.unwrap();
        assert_eq!(a.size, 123);
        assert_eq!(a.sha256.as_deref(), Some("abcdef"));
    }

    /// Talks to GitHub: `cargo test -p sweet-settings -- --ignored`.
    #[test]
    #[ignore]
    fn fetches_latest_release() {
        let r = fetch_latest(Channel::Stable).unwrap();
        assert!(!parse_version(&r.version).is_empty());
        let a = r.installer.expect("installer asset");
        assert!(a.size > 1_000_000);
        assert_eq!(a.sha256.as_ref().map(String::len), Some(64));
    }

    /// Talks to GitHub: `cargo test -p sweet-settings -- --ignored`.
    #[test]
    #[ignore]
    fn fetches_newest_release_with_betas() {
        let newest = fetch_latest(Channel::Beta).unwrap();
        let latest = fetch_latest(Channel::Stable).unwrap();
        assert!(!is_newer(&latest.version, &newest.version));
        assert!(newest.installer.is_some());
    }

    /// Downloads the current installer (about 30 MB) and checks its hash.
    #[test]
    #[ignore]
    fn downloads_and_verifies_installer() {
        let a = fetch_latest(Channel::Stable).unwrap().installer.unwrap();
        let dest = std::env::temp_dir().join(format!("sweet-update-test-{}", installer()));
        download(&a, &dest, None).unwrap();
        let _ = std::fs::remove_file(&dest);
        let bad = Asset {
            sha256: Some("0".repeat(64)),
            ..a
        };
        assert!(download(&bad, &dest, None).is_err());
        assert!(!dest.exists());
    }

    #[test]
    fn refuses_installs_without_a_published_hash() {
        let path = std::env::temp_dir().join(format!("sweet-verify-{}", std::process::id()));
        std::fs::write(&path, b"installer").unwrap();
        let asset = Asset {
            url: "https://example.com/installer".into(),
            name: "installer".into(),
            size: 9,
            sha256: None,
        };
        assert!(verify_asset(&asset, &path, None).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn verifies_an_ed25519_manifest_signature() {
        use base64::Engine as _;
        // RFC 8032 test vector for an empty message.
        let public_key: [u8; 32] = [
            0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64,
            0x07, 0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68,
            0xf7, 0x07, 0x51, 0x1a,
        ];
        let signature: [u8; 64] = [
            0xe5, 0x56, 0x43, 0x00, 0xc3, 0x60, 0xac, 0x72, 0x90, 0x86, 0xe2, 0xcc, 0x80, 0x6e,
            0x82, 0x8a, 0x84, 0x87, 0x7f, 0x1e, 0xb8, 0xe5, 0xd9, 0x74, 0xd8, 0x73, 0xe0, 0x65,
            0x22, 0x49, 0x01, 0x55, 0x5f, 0xb8, 0x82, 0x15, 0x90, 0xa3, 0x3b, 0xac, 0xc6, 0x1e,
            0x39, 0x70, 0x1c, 0xf9, 0xb4, 0x6b, 0xd2, 0x5b, 0xf5, 0xf0, 0x59, 0x5b, 0xbe, 0x24,
            0x65, 0x51, 0x41, 0x43, 0x8e, 0x7a, 0x10, 0x0b,
        ];
        let engine = base64::engine::general_purpose::STANDARD;
        let public_key = engine.encode(public_key);
        let signature = engine.encode(signature);
        assert!(verify_manifest(&public_key, b"", &signature).is_ok());
        assert!(verify_manifest(&public_key, b"x", &signature).is_err());
    }

    #[test]
    fn verifies_an_mldsa_manifest_signature() {
        let seed = sweet_sign::generate_seed();
        let public_key = sweet_sign::public_key_for_seed(&seed);
        let data = b"# sweet-ime-release v1.2.3\n";
        let signature = sweet_sign::sign(&seed, data);
        let key = sweet_sign::decode_public_key(&public_key).unwrap();
        assert!(sweet_sign::verify(&key, data, &signature).is_ok());
        assert!(sweet_sign::verify(&key, b"# sweet-ime-release v1.2.4\n", &signature).is_err());
    }

    #[test]
    fn requires_all_configured_manifest_signatures() {
        use base64::Engine as _;
        use ed25519_dalek::Signer as _;
        let engine = base64::engine::general_purpose::STANDARD;
        let ed = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let ed_pub = engine.encode(ed.verifying_key().to_bytes());
        let ed_sig = engine.encode(ed.sign(b"manifest").to_bytes());
        let (p384_secret, p384_pub) = sweet_sign::p384_generate();
        let p384_sig = sweet_sign::p384_sign(&p384_secret, b"manifest").unwrap();
        let seed = sweet_sign::generate_seed();
        let ml_pub = sweet_sign::public_key_for_seed(&seed);
        let ml_sig = sweet_sign::sign(&seed, b"manifest");
        assert!(
            verify_manifest_signatures(
                Some(&ed_pub),
                Some(&p384_pub),
                Some(&ml_pub),
                b"manifest",
                Some(&ed_sig),
                Some(&p384_sig),
                Some(&ml_sig)
            )
            .is_ok()
        );
        assert!(
            verify_manifest_signatures(
                Some(&ed_pub),
                Some(&p384_pub),
                Some(&ml_pub),
                b"manifest",
                Some(&ed_sig),
                None,
                Some(&ml_sig)
            )
            .is_err()
        );
        assert!(
            verify_manifest_signatures(
                Some(&ed_pub),
                Some(&p384_pub),
                Some(&ml_pub),
                b"manifest",
                Some(&ed_sig),
                Some(&p384_sig),
                None
            )
            .is_err()
        );
        assert!(
            verify_manifest_signatures(
                Some(&ed_pub),
                Some(&p384_pub),
                Some(&ml_pub),
                b"manifest",
                None,
                Some(&p384_sig),
                Some(&ml_sig)
            )
            .is_err()
        );
        assert!(
            verify_manifest_signatures(
                Some(&ed_pub),
                Some(&p384_pub),
                Some(&ml_pub),
                b"other",
                Some(&ed_sig),
                Some(&p384_sig),
                Some(&ml_sig)
            )
            .is_err()
        );
    }

    #[test]
    fn manifest_is_bound_to_its_release_tag() {
        let hash = "a".repeat(64);
        let sums = format!("# sweet-ime-release v1.2.3\n{hash}  SweetIME-Setup.exe\n");
        let manifest = parse_manifest("v1.2.3", &sums).unwrap();
        assert_eq!(manifest.hashes.get("SweetIME-Setup.exe"), Some(&hash));
        assert!(parse_manifest("v1.2.4", &sums).is_none());
        assert!(parse_manifest("v1.2.3", "no header\n").is_none());
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn finds_how_the_linux_archive_was_installed() {
        let exe = Path::new("/usr/local/bin/sweet-settings");
        assert_eq!(
            linux_install_from(exe, None, false),
            Ok(LinuxInstall { args: vec![] })
        );
        let record = "PREFIX=/usr/local\nADDON_DIR=/usr/lib/x86_64-linux-gnu/fcitx5\n";
        assert_eq!(
            linux_install_from(exe, Some(record), false).unwrap().args,
            [
                "--prefix",
                "/usr/local",
                "--addon-dir",
                "/usr/lib/x86_64-linux-gnu/fcitx5"
            ]
        );
        let opt = Path::new("/opt/sweet/bin/sweet-settings");
        assert!(linux_install_from(opt, None, false).is_err());
        assert!(linux_install_from(opt, Some("PREFIX=/opt/sweet\n"), false).is_ok());
        // The record must describe this copy.
        assert!(linux_install_from(opt, Some(record), false).is_err());
        assert!(linux_install_from(exe, Some("PREFIX=relative\n"), false).is_err());
        // A duplicate would let install.sh use a different prefix.
        assert!(linux_install_from(exe, Some("PREFIX=/usr/local\nPREFIX=/etc\n"), false).is_err());
        assert!(
            linux_install_from(
                exe,
                Some("PREFIX=/usr/local\nADDON_DIR=/usr/lib/fcitx5\nADDON_DIR=/etc\n"),
                false
            )
            .is_err()
        );
        let record = "PREFIX=/usr/local\nIBUS_COMPONENT_DIR=/usr/share/ibus/component\n";
        assert_eq!(
            linux_install_from(exe, Some(record), false).unwrap().args,
            [
                "--prefix",
                "/usr/local",
                "--ibus-component-dir",
                "/usr/share/ibus/component"
            ]
        );
        let duplicate = format!("{record}IBUS_COMPONENT_DIR=/etc\n");
        assert!(linux_install_from(exe, Some(&duplicate), false).is_err());
        let nix = Path::new("/nix/store/abc-sweet-ime/bin/.sweet-settings-wrapped");
        assert!(
            linux_install_from(nix, None, false)
                .unwrap_err()
                .contains("NixOS")
        );
        // Nix builds say so even outside /nix/store.
        assert!(
            linux_install_from(exe, None, true)
                .unwrap_err()
                .contains("NixOS")
        );
        let package = Path::new("/usr/bin/sweet-settings");
        assert!(linux_install_from(package, None, false).is_err());
    }

    #[test]
    fn ignores_installers_hosted_elsewhere() {
        let json = r#"{"tag_name": "v9.0.0", "assets": [
            {"name": "@installer@", "size": 1, "browser_download_url": "https://example.com/@installer@"}]}"#
            .replace("@installer@", &installer());
        assert!(parse_release(json.as_bytes()).unwrap().installer.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn verify_and_lock_windows_asset_blocks_modification_and_deletion() {
        let dir = std::env::temp_dir().join(format!(
            "sweet-ime-lock-test-{}-{}",
            std::process::id(),
            now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SweetIME-Setup-test.exe");
        let payload = b"sweet-ime-installer-payload";
        std::fs::write(&path, payload).unwrap();
        let hash = sha256_file(&path).unwrap();
        let asset = Asset {
            name: "SweetIME-Setup.exe".into(),
            url: "https://github.com/frost-1256/sweet-ime/releases/download/v1.0.0/SweetIME-Setup.exe".into(),
            size: payload.len() as u64,
            sha256: Some(hash.clone()),
        };
        let manifest = Manifest {
            hashes: HashMap::from([(asset.name.clone(), hash)]),
        };

        let lock = verify_and_lock_windows_asset(&asset, &path, Some(&manifest)).unwrap();
        // While locked with FILE_SHARE_READ only, writing and deleting must fail,
        // while read-only opening (as CreateProcess needs) still succeeds.
        assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
        assert!(std::fs::remove_file(&path).is_err());
        assert!(std::fs::File::open(&path).is_ok());

        drop(lock);
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn pins_release_page_url_and_rejects_stable_prereleases() {
        let json = r#"{
            "tag_name": "v1.2.3",
            "html_url": "file:///C:/Windows/System32/calc.exe",
            "body": "notes",
            "assets": []
        }"#;
        let release = parse_release(json.as_bytes()).unwrap();
        assert_eq!(
            release.page,
            format!("https://github.com/{REPO}/releases/tag/v1.2.3")
        );

        let pre_tag = r#"{"tag_name": "v1.2.3-rc.1", "assets": []}"#;
        assert!(parse_release(pre_tag.as_bytes()).is_err());

        let pre_flag = r#"{"tag_name": "v1.2.3", "prerelease": true, "assets": []}"#;
        assert!(parse_release(pre_flag.as_bytes()).is_err());

        let draft_flag = r#"{"tag_name": "v1.2.3", "draft": true, "assets": []}"#;
        assert!(parse_release(draft_flag.as_bytes()).is_err());
    }

    #[test]
    fn current_from_scopes_and_validates_override() {
        assert_eq!(current_from("1.6.1", false, true, Some("0.0.0")), "1.6.1");
        assert_eq!(
            current_from("2.0.0-alpha.1", false, false, Some("0.0.0")),
            "2.0.0-alpha.1"
        );
        assert_eq!(
            current_from("2.0.0-alpha.1", false, true, Some("0.0.0")),
            "0.0.0"
        );
        assert_eq!(current_from("1.6.1", true, false, Some("foo")), "1.6.1");
        assert_eq!(current_from("1.6.1", true, false, Some("v0.1.0")), "0.1.0");
    }

    #[test]
    fn select_channel_ignored_while_downloading() {
        let release = Release {
            tag: "v9.9.9".into(),
            version: "9.9.9".into(),
            notes: String::new(),
            page: String::new(),
            installer: None,
        };
        let mut updater = Updater {
            state: State::Downloading(release),
            channel: Channel::Stable,
            rx: None,
            download_path: None,
            manifest_ready: Arc::default(),
        };
        let ctx = egui::Context::default();
        updater.select_channel(Channel::Alpha, &ctx);
        assert_eq!(updater.channel, Channel::Stable);
        assert!(matches!(updater.state, State::Downloading(_)));
    }
}
