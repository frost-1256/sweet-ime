//! Transport for desktop cloud lookups: Google conversions (the Google CGI
//! API for Japanese Input) and Simeji kaomoji.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

const ENDPOINT: &str =
    "https://cloud.simeji.me/py?ol=1&switch=2&section=0&ver=10.7&api_version=2&web=1";
/// Google CGI API for Japanese Input (https://www.google.co.jp/ime/cgiapi.html).
const GOOGLE_ENDPOINT: &str = "https://www.google.com/transliterate?langpair=ja-Hira%7Cja";
const MAX_BYTES: usize = 1024 * 1024;
const MAX_CANDIDATES: usize = 12;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

pub struct Response {
    pub id: u64,
    pub items: Vec<String>,
}

struct WorkerSlot;

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Relaxed);
    }
}

/// Which cloud services to ask.
#[derive(Clone, Copy)]
pub(crate) struct Sources {
    pub google: bool,
    pub simeji: bool,
}

pub(crate) fn submit(
    reading: String,
    sources: Sources,
    ready: impl FnOnce(Response) + Send + 'static,
) -> Option<u64> {
    let active = ACTIVE.fetch_add(1, Relaxed);
    let slot = WorkerSlot;
    if active >= 4 {
        return None;
    }
    let id = NEXT_ID.fetch_add(1, Relaxed);
    std::thread::Builder::new()
        .name("sweet-ime-simeji".into())
        .spawn(move || {
            let mut items = Vec::new();
            // Conversions first, then kaomoji.
            if sources.google {
                items.extend(google_lookup(&reading).unwrap_or_default());
            }
            if sources.simeji {
                for item in lookup(&reading).unwrap_or_default() {
                    if !items.contains(&item) {
                        items.push(item);
                    }
                }
            }
            drop(slot);
            ready(Response { id, items });
        })
        .ok()?;
    Some(id)
}

fn curl() -> Command {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let mut command = Command::new(std::path::PathBuf::from(root).join("System32/curl.exe"));
        command.creation_flags(0x0800_0000);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/curl");
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = Command::new(option_env!("SWEET_IME_CURL").unwrap_or("/usr/bin/curl"));
    crate::net::secure_curl(&mut command);
    command
}

fn lookup(reading: &str) -> Option<Vec<String>> {
    fetch(reading, "py@-", ENDPOINT).map(|body| parse(reading, &body))
}

/// Google conversions for the whole reading. The trailing comma keeps the
/// server from splitting the reading into segments.
fn google_lookup(reading: &str) -> Option<Vec<String>> {
    fetch(&format!("{reading},"), "text@-", GOOGLE_ENDPOINT).map(|body| parse_google(reading, &body))
}

/// GETs `endpoint` with `text` URL-encoded from stdin as `field` (for
/// example `py@-`), so the reading stays out of the process command line.
fn fetch(text: &str, field: &str, endpoint: &str) -> Option<Vec<u8>> {
    let mut child = curl()
        .args([
            "-q",
            "--silent",
            "--fail",
            "--proto",
            "=https",
            "--connect-timeout",
            "2",
            "--max-time",
            "4",
            "--get",
            "--data-urlencode",
            field,
            endpoint,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Keep the reading out of the process command line.
    let mut body = Vec::new();
    let read = (|| {
        child.stdin.take()?.write_all(text.as_bytes()).ok()?;
        child
            .stdout
            .take()?
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .ok()?;
        Some(())
    })();
    if read.is_none() || body.len() > MAX_BYTES {
        let _ = child.kill();
    }
    if child.wait().ok()?.success() && read.is_some() && body.len() <= MAX_BYTES {
        Some(body)
    } else {
        None
    }
}

/// Whether a candidate from a cloud service can be shown: not blank, not
/// too long, and without characters that hide or reorder what is shown.
pub fn acceptable(word: &str) -> bool {
    !word.trim().is_empty() && word.encode_utf16().count() <= 160 && !word.chars().any(invisible)
}

/// The candidates for `reading` in a Google CGI API response:
/// `[["reading", ["candidate", ...]], ...]`. Only a response with the one
/// segment asked for is used.
fn parse_google(reading: &str, body: &[u8]) -> Vec<String> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some([segment]) = value.as_array().map(Vec::as_slice) else {
        return Vec::new();
    };
    if segment[0].as_str() != Some(reading) {
        return Vec::new();
    }
    let mut items: Vec<String> = Vec::new();
    for word in segment[1].as_array().into_iter().flatten().filter_map(|w| w.as_str()) {
        if acceptable(word) && !items.iter().any(|item| item == word) {
            items.push(word.to_owned());
            if items.len() == MAX_CANDIDATES {
                break;
            }
        }
    }
    items
}

/// Format-control characters that can hide or reorder the visible candidate.
fn invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{2028}' | '\u{2029}' | '\u{FEFF}'
        )
}

fn parse(reading: &str, body: &[u8]) -> Vec<String> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for group in value["data"].as_array().into_iter().flatten() {
        if group["hira"].as_str() != Some(reading) {
            continue;
        }
        for candidate in group["candidates"].as_array().into_iter().flatten() {
            if !matches!(candidate["type"].as_u64(), Some(9 | 10)) {
                continue;
            }
            let Some(word) = candidate["word"].as_str() else {
                continue;
            };
            if word.trim().is_empty()
                || word.encode_utf16().count() > 160
                || word.chars().any(invisible)
                || items.iter().any(|item| item == word)
            {
                continue;
            }
            items.push(word.to_owned());
            if items.len() == MAX_CANDIDATES {
                return items;
            }
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_distinct_kaomoji_for_the_requested_reading() {
        let body = r#"{"data":[
            {"hira":"ねこ","candidates":[{"type":9,"word":"other"}]},
            {"hira":"かお","candidates":[{"type":1,"word":"普通の候補"},
             {"type":9,"word":"(^^)"},{"type":10,"word":"(^^)"},
             {"type":10,"word":"(・ω・)"},{"type":9,"word":"\n"},
             {"type":9,"word":123}]}
        ]}"#;
        assert_eq!(parse("かお", body.as_bytes()), ["(^^)", "(・ω・)"]);
    }

    #[test]
    fn accepts_google_candidates_for_the_requested_reading_only() {
        let body = r#"[["へんかん",["変換","返還","変換","\n",123,"偏官"]]]"#;
        assert_eq!(parse_google("へんかん", body.as_bytes()), ["変換", "返還", "偏官"]);
        // Split into segments, another reading, or not the expected shape.
        assert!(parse_google("へんかん", r#"[["へん",["変"]],["かん",["缶"]]]"#.as_bytes()).is_empty());
        assert!(parse_google("へんかん", r#"[["ねこ",["猫"]]]"#.as_bytes()).is_empty());
        assert!(parse_google("へんかん", br#"{"error":1}"#).is_empty());
        assert!(parse_google("へんかん", b"not json").is_empty());
    }
}
