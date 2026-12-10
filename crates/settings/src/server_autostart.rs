//! Per-user login startup for the optional bundled conversion server.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sweet_ui::eframe::egui;
use sweet_ui::{card, toggle};

/// The address the server listens on by default.
const ADDRESS: ([u8; 4], u16) = ([127, 0, 0, 1], 3000);
/// How often the page checks whether the server answers.
const PROBE_INTERVAL: Duration = Duration::from_secs(3);

/// What answers on the server's address.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Probe {
    #[default]
    Unknown,
    /// The bundled server.
    Running,
    /// Another program, such as karukan-server, holds the port.
    Other,
    Stopped,
}

#[derive(Default)]
pub struct ServerAutostart {
    error: Option<String>,
    /// When the last check started; it runs on its own thread.
    probed_at: Option<Instant>,
    probing: Arc<AtomicBool>,
    probe: Arc<Mutex<Probe>>,
}

impl ServerAutostart {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let available = server_path()
            .and_then(|path| path.try_exists())
            .unwrap_or(false);
        let setting = startup_file().and_then(|path| path.try_exists());
        let mut enabled = matches!(&setting, Ok(true));
        card(
            ui,
            "HTTP サーバーを使う",
            "ログイン時に起動します。SKK などから 127.0.0.1:3000 で変換できます。変更は再ログイン後に反映されます。",
            |ui| {
                if ui
                    .add_enabled_ui((available || enabled) && setting.is_ok(), |ui| {
                        toggle(ui, &mut enabled).changed()
                    })
                    .inner
                {
                    self.error = set_enabled(enabled).err().map(|err| err.to_string());
                }
            },
        );
        let error = self
            .error
            .clone()
            .or_else(|| setting.err().map(|err| err.to_string()));
        if let Some(error) = error {
            ui.label(format!("自動起動の設定を確認できませんでした。{error}"));
        } else if !available {
            ui.label("同梱の sweet-server が見つかりません。");
        } else if enabled && let Some(status) = self.status(ui.ctx()) {
            ui.label(status);
        }
    }

    /// Whether the server answers on its address, checked every few
    /// seconds while the page is open.
    fn status(&mut self, ctx: &egui::Context) -> Option<String> {
        struct ProbeGuard(Arc<AtomicBool>);
        impl Drop for ProbeGuard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }

        let now = Instant::now();
        if !self.probing.load(Ordering::Acquire)
            && self
                .probed_at
                .is_none_or(|at| now.duration_since(at) >= PROBE_INTERVAL)
            && self
                .probing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.probed_at = Some(now);
            let (result, probing, ctx) = (
                Arc::clone(&self.probe),
                Arc::clone(&self.probing),
                ctx.clone(),
            );
            std::thread::spawn(move || {
                let _guard = ProbeGuard(probing);
                let probe = probe(SocketAddr::from(ADDRESS));
                *result.lock().unwrap_or_else(|e| e.into_inner()) = probe;
                ctx.request_repaint();
            });
        }
        ctx.request_repaint_after(PROBE_INTERVAL);
        let probe = *self.probe.lock().unwrap_or_else(|e| e.into_inner());
        let mut text = match probe {
            Probe::Unknown => return None,
            Probe::Running => return Some("127.0.0.1:3000 で動いています。".into()),
            Probe::Other => {
                "127.0.0.1:3000 を別のプログラムが使っているため、起動できません。".to_string()
            }
            Probe::Stopped => {
                "今は動いていません。オンにしたあとは、次回のログインから起動します。".to_string()
            }
        };
        if let Some(log) = log_file() {
            text.push_str(&format!(
                "起動しないときは {} を確認してください。",
                log.display()
            ));
        }
        Some(text)
    }
}

/// Asks the address for the server's health, which names the server.
fn probe(address: SocketAddr) -> Probe {
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(200)) else {
        return Probe::Stopped;
    };
    let timeout = Some(Duration::from_secs(1));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let request = b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let mut answer = Vec::new();
    if stream.write_all(request).is_ok() {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut buf = [0u8; 512];
        while answer.len() < 4096 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_secs(1))));
            let limit = (4096 - answer.len()).min(buf.len());
            match stream.read(&mut buf[..limit]) {
                Ok(0) => break,
                Ok(n) => answer.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
    }
    if String::from_utf8_lossy(&answer).contains(r#""server":"sweet-server""#) {
        Probe::Running
    } else {
        Probe::Other
    }
}

/// Where the server started at login writes its messages. Linux desktop
/// sessions keep the output of autostart entries themselves.
fn log_file() -> Option<PathBuf> {
    if cfg!(any(windows, target_os = "macos")) {
        sweet_engine::paths::data_dir().map(|dir| dir.join("sweet-server.log"))
    } else {
        None
    }
}

fn startup_file() -> io::Result<PathBuf> {
    let unavailable = || io::Error::new(io::ErrorKind::NotFound, "設定フォルダーが見つかりません");
    #[cfg(windows)]
    let path = sweet_engine::paths::config_dir().map(|dir| dir.join("server-autostart"));
    #[cfg(target_os = "linux")]
    let path = sweet_engine::paths::config_dir().and_then(|dir| {
        dir.parent()
            .map(|config| config.join("autostart/sweet-ime-server.desktop"))
    });
    #[cfg(target_os = "macos")]
    let path = std::env::var_os("HOME").map(|home| {
        PathBuf::from(home).join("Library/LaunchAgents/io.github.sweetime.server.plist")
    });
    path.ok_or_else(unavailable)
}

fn server_path() -> io::Result<PathBuf> {
    let settings = std::env::current_exe()?;
    let name = if cfg!(windows) {
        "sweet-server.exe"
    } else {
        "sweet-server"
    };
    Ok(settings.with_file_name(name))
}

fn set_enabled(enabled: bool) -> io::Result<()> {
    let path = startup_file()?;
    if enabled {
        let server = server_path()?;
        if !server.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "sweet-server"));
        }
        // launchd does not create the log's folder.
        if let Some(dir) = log_file().as_deref().and_then(Path::parent) {
            std::fs::create_dir_all(dir)?;
        }
        let contents = registration(&server)?;
        sweet_engine::user_file::write(&path, &contents)
    } else {
        match std::fs::remove_file(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

#[cfg(windows)]
fn registration(_server: &Path) -> io::Result<String> {
    // The installer already registers the settings app to run at sign-in.
    Ok(String::new())
}

#[cfg(windows)]
pub fn start_at_sign_in() -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if !startup_file()?.try_exists()? {
        return Ok(());
    }
    // The settings app has no console, so keep the server's messages, such
    // as a port already in use, where the settings page points to.
    let log = log_file().and_then(|path| {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::File::create(path).ok()
    });
    let stderr = match &log {
        Some(file) => Stdio::from(file.try_clone()?),
        None => Stdio::null(),
    };
    let spawned = Command::new(server_path()?)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn();
    if let (Err(error), Some(mut file)) = (&spawned, log) {
        use std::io::Write;
        let _ = writeln!(
            file,
            "sweet-settings: could not start sweet-server: {error}"
        );
    }
    spawned.map(drop)
}

#[cfg(unix)]
fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|value| !value.chars().any(char::is_control))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "実行ファイルのパスを登録できません",
            )
        })
}

#[cfg(target_os = "linux")]
fn registration(server: &Path) -> io::Result<String> {
    // Prefer a profile link to the same binary so Nix updates keep the login entry.
    let server = profile_path(server).unwrap_or_else(|| server.to_path_buf());
    let path = path_text(&server)?;
    let try_exec = path.replace('\\', "\\\\");
    // Each reserved character in a quoted Exec argument has a quoting and
    // a Desktop Entry escape layer. Percent signs are field codes.
    let mut exec = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '\\' => exec.push_str("\\\\\\\\"),
            '"' | '`' | '$' => {
                exec.push_str("\\\\");
                exec.push(ch);
            }
            '%' => exec.push_str("%%"),
            _ => exec.push(ch),
        }
    }
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=Sweet IME HTTP Server\nTryExec={try_exec}\nExec=\"{exec}\"\n"
    ))
}

#[cfg(any(test, target_os = "linux"))]
fn per_user_profile_dir(user: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let name = user?;
    let mut comps = Path::new(&name).components();
    if !matches!(comps.next(), Some(std::path::Component::Normal(_))) || comps.next().is_some() {
        return None;
    }
    Some(
        PathBuf::from("/etc/profiles/per-user")
            .join(name)
            .join("bin"),
    )
}

#[cfg(target_os = "linux")]
fn profile_path(server: &Path) -> Option<PathBuf> {
    let expected = server.canonicalize().ok()?;
    let system = std::iter::once(PathBuf::from("/run/current-system/sw/bin"));
    let user = per_user_profile_dir(std::env::var_os("USER"));
    let home = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".nix-profile/bin"));
    system
        .chain(user)
        .chain(home)
        .map(|dir| dir.join("sweet-server"))
        .find(|path| path.canonicalize().is_ok_and(|actual| actual == expected))
}

#[cfg(target_os = "macos")]
fn registration(server: &Path) -> io::Result<String> {
    let xml = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let exec = xml(path_text(server)?);
    let log = match log_file() {
        Some(log) => format!(
            "\n  <key>StandardErrorPath</key><string>{}</string>",
            xml(path_text(&log)?)
        ),
        None => String::new(),
    };
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "https://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>io.github.sweetime.server</string>
  <key>ProgramArguments</key><array><string>{exec}</string></array>
  <key>RunAtLoad</key><true/>
  <key>LimitLoadToSessionType</key><string>Aqua</string>{log}
</dict>
</plist>
"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Answers one connection with `body` after reading its request.
    fn answer_once(body: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        address
    }

    #[test]
    fn tells_the_bundled_server_from_another_on_the_port() {
        let ours = answer_once(r#"{"status":"ok","server":"sweet-server"}"#);
        assert!(probe(ours) == Probe::Running);
        let karukan = answer_once(r#"{"status":"ok"}"#);
        assert!(probe(karukan) == Probe::Other);
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(probe(closed) == Probe::Stopped);
    }

    #[test]
    fn per_user_profile_dir_rejects_traversal() {
        use std::ffi::OsString;
        assert_eq!(
            per_user_profile_dir(Some(OsString::from("alice"))),
            Some(PathBuf::from("/etc/profiles/per-user/alice/bin"))
        );
        assert_eq!(per_user_profile_dir(Some(OsString::from("../etc"))), None);
        assert_eq!(per_user_profile_dir(Some(OsString::from("/tmp/x"))), None);
        assert_eq!(per_user_profile_dir(Some(OsString::from("a/b"))), None);
        assert_eq!(per_user_profile_dir(Some(OsString::from(""))), None);
    }
}
