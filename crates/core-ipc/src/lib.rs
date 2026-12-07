//! The v2.0.0 core protocol and its per-user local transport.
//!
//! One request per connection, length-prefixed JSON, a 5 second budget and a
//! 1 MiB frame limit. On Windows the pipe DACL grants the current user,
//! SYSTEM, administrators and `ALL APPLICATION PACKAGES` (for WAI / UWP
//! hosts), and the client checks the server's image path. On Unix the server
//! checks the peer's effective UID and, on Linux, the server image path.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use interprocess::local_socket::{GenericNamespaced, ListenerOptions, Stream, prelude::*};
use serde::{Deserialize, Serialize};

use sweet_engine::{Conversion, Options, Segment};

/// The largest request or response frame.
pub const MAX_FRAME: usize = 1 << 20;
/// Budget for retrying `WouldBlock` reads and writes. Blocking transports do
/// not hit this; a follow-up should make the transport nonblocking.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// The endpoint file name under the user's data directory.
const ENDPOINT_FILE: &str = "core-endpoint.json";
const LOCK_FILE: &str = "core.lock";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Endpoint {
    pub token: String,
    pub server: PathBuf,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct CoreOptions {
    pub private_mode: bool,
    pub neural: bool,
    pub learning: bool,
    pub english_words: bool,
    pub english_katakana: bool,
    pub auto_low_load: bool,
}

impl CoreOptions {
    pub fn from_options(options: &Options) -> Self {
        Self {
            private_mode: options.private_mode,
            neural: options.neural,
            learning: options.learning,
            english_words: options.english_words,
            english_katakana: options.english_katakana,
            auto_low_load: options.auto_low_load,
        }
    }

    pub fn apply_to(self, options: &mut Options) {
        options.private_mode = self.private_mode;
        options.neural = self.neural;
        options.learning = self.learning;
        options.english_words = self.english_words;
        options.english_katakana = self.english_katakana;
        options.auto_low_load = self.auto_low_load;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    Hello,
    Status,
    Convert {
        text: String,
        boundaries: Vec<usize>,
        n: usize,
    },
    ConvertBest {
        text: String,
        boundaries: Vec<usize>,
        left_context: String,
    },
    Bunsetsu {
        conversion: Conversion,
    },
    SegmentCandidates {
        reading: String,
        n: usize,
    },
    AppendExactCandidates {
        reading: String,
        candidates: Vec<String>,
    },
    ConvertWithSpans {
        text: String,
        min_step_cost: i32,
    },
    PredictWithConversion {
        text: String,
        n: usize,
        best: Option<Conversion>,
        min_tail_chars: usize,
    },
    Abbreviations {
        reading: String,
    },
    EnglishWordsEnabled,
    LoanwordFor {
        word: String,
    },
    NoteTypedWord {
        reading: String,
        word: String,
    },
    TypoCosts {
        readings: Vec<String>,
    },
    SuspiciousKanaSpans {
        text: String,
        min_step_cost: i32,
    },
    Learn {
        reading: String,
        surface: String,
    },
    ApplyOptions(CoreOptions),
    ReleaseMemory,
    Shutdown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Response {
    Ok,
    Bool(bool),
    Strings(Vec<String>),
    Conversions(Vec<Conversion>),
    Segments(Vec<Segment>),
    ConversionWithSpans(Option<Conversion>, Vec<(usize, usize)>),
    Costs(Vec<i32>),
    Spans(Vec<(usize, usize)>),
    OptionalString(Option<String>),
    Status { reranker: bool, version: String },
    Error(String),
}

pub fn endpoint_path() -> io::Result<PathBuf> {
    sweet_engine::paths::data_dir()
        .map(|dir| dir.join(ENDPOINT_FILE))
        .ok_or_else(|| io::Error::other("no user data directory"))
}

pub fn read_endpoint() -> io::Result<Endpoint> {
    read_endpoint_at(&endpoint_path()?)
}

pub fn read_endpoint_at(path: &Path) -> io::Result<Endpoint> {
    let path = path.to_path_buf();
    let bytes = std::fs::read(&path)?;
    if bytes.len() > 64 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the core endpoint file is too large",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn write_endpoint_at(dir: &Path, endpoint: &Endpoint) -> io::Result<()> {
    let path = dir.join(ENDPOINT_FILE);
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("tmp");
    let bytes =
        serde_json::to_vec(endpoint).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn remove_endpoint_at(dir: &Path, token: &str) {
    let path = dir.join(ENDPOINT_FILE);
    if read_endpoint_at(&path).is_ok_and(|endpoint| endpoint.token == token) {
        let _ = std::fs::remove_file(path);
    }
}

/// A second server loses the lock file. Windows reports this as
/// `ERROR_SHARING_VIOLATION` or `ERROR_LOCK_VIOLATION`, not `WouldBlock`.
fn lock_conflict(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || (cfg!(windows) && matches!(error.raw_os_error(), Some(32) | Some(33)))
}

/// A server-side listener. Only one exists per user thanks to the lock file.
pub struct Server {
    dir: PathBuf,
    listener: interprocess::local_socket::Listener,
    endpoint: Endpoint,
    _lock: std::fs::File,
}

impl Server {
    pub fn bind() -> io::Result<Self> {
        let path = endpoint_path()?;
        let dir = path
            .parent()
            .ok_or_else(|| io::Error::other("no endpoint directory"))?;
        Self::bind_in(dir)
    }

    /// The WAI broker version: also lets AppContainer hosts connect.
    pub fn bind_for_app_container() -> io::Result<Self> {
        let path = endpoint_path()?;
        let dir = path
            .parent()
            .ok_or_else(|| io::Error::other("no endpoint directory"))?;
        Self::bind_in_mode_with_token(dir, true, None)
    }

    pub fn bind_in(dir: &Path) -> io::Result<Self> {
        Self::bind_in_mode_with_token(dir, false, None)
    }

    #[cfg(test)]
    fn bind_in_with_token(dir: &Path, token: &str) -> io::Result<Self> {
        Self::bind_in_mode_with_token(dir, false, Some(token.to_string()))
    }

    fn bind_in_mode_with_token(
        dir: &Path,
        app_container: bool,
        token: Option<String>,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;

        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK_FILE))?;
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => {}
            Err(e) if lock_conflict(&e) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "another core server is running",
                ));
            }
            Err(e) => return Err(e),
        }

        let token = token
            .or_else(default_token)
            .unwrap_or(random_token()?);
        let name_text = format!("sweet-ime-core-{token}");
        let name = name_text
            .as_str()
            .to_ns_name::<GenericNamespaced>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let mut options = ListenerOptions::new().name(name);
        #[cfg(windows)]
        {
            use interprocess::os::windows::local_socket::ListenerOptionsExt;
            options = options.security_descriptor(pipe_security_descriptor(app_container)?);
        }
        #[cfg(not(windows))]
        let _ = app_container;
        let listener = options.create_sync()?;

        let server = std::env::current_exe()?;
        let endpoint = Endpoint { token, server };
        write_endpoint_at(dir, &endpoint)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            listener,
            endpoint,
            _lock: lock,
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn accept(&self) -> io::Result<Connection> {
        let stream = self.listener.accept()?;
        check_peer(&stream)?;
        Ok(Connection { stream })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        remove_endpoint_at(&self.dir, &self.endpoint.token);
    }
}

pub struct Connection {
    stream: Stream,
}

impl Connection {
    pub fn receive(&mut self) -> io::Result<Request> {
        read_message(&mut self.stream)
    }

    pub fn respond(&mut self, response: &Response) -> io::Result<()> {
        write_message(&mut self.stream, response)
    }
}

pub struct Client {
    stream: Stream,
}

impl Client {
    pub fn connect(endpoint: &Endpoint) -> io::Result<Self> {
        Self::connect_inner(endpoint, true)
    }

    /// An AppContainer host may not be allowed to open the medium-IL broker
    /// process for `check_server_image`. In that case the pipe DACL (the
    /// broker's `ALL APPLICATION PACKAGES` grant) is the boundary.
    pub fn connect_app_container(endpoint: &Endpoint) -> io::Result<Self> {
        Self::connect_inner(endpoint, false)
    }

    fn connect_inner(endpoint: &Endpoint, check_image: bool) -> io::Result<Self> {
        let name_text = format!("sweet-ime-core-{}", endpoint.token);
        let name = name_text
            .as_str()
            .to_ns_name::<GenericNamespaced>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let stream = Stream::connect(name)?;
        #[cfg(windows)]
        if check_image {
            check_server_image(&stream, &endpoint.server)?;
        }
        #[cfg(unix)]
        {
            let _ = check_image;
            check_server_uid(&stream, &endpoint.server)?;
        }
        Ok(Self { stream })
    }

    pub fn connect_file() -> io::Result<Self> {
        Self::connect(&read_endpoint()?)
    }

    pub fn call(&mut self, request: &Request) -> io::Result<Response> {
        write_message(&mut self.stream, request)?;
        read_message(&mut self.stream)
    }
}

fn random_token() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    let mut out = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

pub fn write_json<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let body =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the core request is too large",
        ));
    }
    writer.write_all(&(body.len() as u32).to_le_bytes())?;
    writer.write_all(&body)?;
    writer.flush()
}

pub fn read_json<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> io::Result<T> {
    let mut head = [0u8; 4];
    reader.read_exact(&mut head)?;
    let len = u32::from_le_bytes(head) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid core frame length",
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn write_message<T: Serialize>(stream: &mut Stream, value: &T) -> io::Result<()> {
    let body =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the core request is too large",
        ));
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    write_all_timeout(stream, &frame)
}

fn read_message<T: for<'de> Deserialize<'de>>(stream: &mut Stream) -> io::Result<T> {
    let mut head = [0u8; 4];
    read_exact_timeout(stream, &mut head)?;
    let len = u32::from_le_bytes(head) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid core frame length",
        ));
    }
    let mut body = vec![0u8; len];
    read_exact_timeout(stream, &mut body)?;
    serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn read_exact_timeout(stream: &mut Stream, buf: &mut [u8]) -> io::Result<()> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    let mut pos = 0;
    while pos < buf.len() {
        match stream.read(&mut buf[pos..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the core connection closed",
                ));
            }
            Ok(n) => pos += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "core read timeout"));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn write_all_timeout(stream: &mut Stream, buf: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    let mut pos = 0;
    while pos < buf.len() {
        match stream.write(&buf[pos..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the core connection closed",
                ));
            }
            Ok(n) => pos += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "core write timeout",
                    ));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The server rejects a connection from another user, even if the pipe DACL
/// was misconfigured.
fn check_peer(stream: &Stream) -> io::Result<()> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::traits::StreamCommon;
        let euid = unsafe { libc::geteuid() };
        if stream.peer_creds()?.euid() != Some(euid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the core client belongs to another user",
            ));
        }
    }
    #[cfg(windows)]
    {
        let _ = stream;
    }
    Ok(())
}

/// On Windows, the client verifies that the pipe belongs to the image it
/// expects, not to a squatter that owns the random pipe name.
#[cfg(windows)]
fn check_server_image(stream: &Stream, expected: &Path) -> io::Result<()> {
    use interprocess::local_socket::traits::StreamCommon;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    let pid = stream
        .peer_creds()?
        .pid()
        .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "no core server pid"))?;
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = [0u16; 1024];
    let mut len = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let actual = PathBuf::from(String::from_utf16_lossy(&buffer[..len as usize]));
    if !same_path(&actual, expected) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the core pipe belongs to another program",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn same_path(a: &Path, b: &Path) -> bool {
    let clean = |p: &Path| {
        let text = p.to_string_lossy();
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        text.to_ascii_lowercase()
    };
    clean(a) == clean(b)
}

#[cfg(unix)]
fn check_server_uid(stream: &Stream, expected: &Path) -> io::Result<()> {
    #[cfg(not(target_os = "linux"))]
    let _ = expected;
    use interprocess::local_socket::traits::StreamCommon;
    let euid = unsafe { libc::geteuid() };
    if stream.peer_creds()?.euid() != Some(euid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the core server belongs to another user",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let pid = stream
            .peer_creds()?
            .pid()
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "no core server pid"))?;
        let actual = std::fs::read_link(format!("/proc/{pid}/exe"))?;
        if !same_file(&actual, expected) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the core socket belongs to another program",
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(a) == canon(b)
}

#[cfg(windows)]
fn current_user_sid() -> io::Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
    }
    let mut buffer = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
    let mut sid_string = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_string) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid = unsafe { widestring::U16CStr::from_ptr_str(sid_string) }.to_string_lossy();
    unsafe { LocalFree(sid_string as *mut _) };
    Ok(sid)
}

/// The pipe name is stable per user so an AppContainer TIP (whose
/// `%LOCALAPPDATA%` is redirected) can find it without reading the endpoint
/// file. The DACL and the server image check are the security boundary.
#[cfg(windows)]
pub fn default_token() -> Option<String> {
    use sha2::{Digest, Sha256};

    let sid = current_user_sid().ok()?;
    let mut hasher = Sha256::new();
    hasher.update(b"SweetIME.Core");
    hasher.update(sid.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Some(out)
}

#[cfg(not(windows))]
pub fn default_token() -> Option<String> {
    None
}

#[cfg(windows)]
fn pipe_security_descriptor(
    app_container: bool,
) -> io::Result<interprocess::os::windows::security_descriptor::SecurityDescriptor> {
    let sid = current_user_sid()?;
    let sddl = pipe_sddl(&sid, app_container);
    let wide = widestring::U16CString::from_str(&sddl)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    interprocess::os::windows::security_descriptor::SecurityDescriptor::deserialize(&wide)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

#[cfg(windows)]
fn pipe_sddl(sid: &str, app_container: bool) -> String {
    let mut sddl = format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{sid})");
    if app_container {
        // WAI / UWP hosts run in an AppContainer; the WAI-free core does not
        // grant this, so a sandboxed process cannot reach it. The low label
        // lets sandboxed hosts write to the pipe.
        sddl.push_str("(A;;GA;;;AC)S:(ML;;NW;;;LW)");
    }
    sddl
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn round_trips_a_request_over_the_per_user_transport() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "sweet-core-ipc-test-{}-{nanos}",
            std::process::id()
        ));
        // A developer machine may already run the installed per-user core.
        // Use a test token so this listener does not collide with it.
        let server = Server::bind_in_with_token(&dir, "test-round-trip").unwrap();
        let endpoint = server.endpoint().clone();
        let handle = std::thread::spawn(move || {
            let mut connection = server.accept().unwrap();
            let request = connection.receive().unwrap();
            assert!(matches!(request, Request::Status));
            connection.respond(&Response::Ok).unwrap();
        });
        let mut client = Client::connect(&endpoint).unwrap();
        assert!(matches!(client.call(&Request::Status), Ok(Response::Ok)));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn wai_free_pipe_does_not_grant_app_containers() {
        let sid = "S-1-5-21-1";
        let desktop = pipe_sddl(sid, false);
        assert!(desktop.contains(sid));
        assert!(!desktop.contains(";;;AC)"));
        assert!(!desktop.contains("ML;;NW"));
        let wai = pipe_sddl(sid, true);
        assert!(wai.contains("(A;;GA;;;AC)"));
        assert!(wai.contains("S:(ML;;NW;;;LW)"));
    }

    #[cfg(windows)]
    #[test]
    fn app_container_connect_skips_the_server_image_check() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "sweet-core-ipc-skip-image-{}-{nanos}",
            std::process::id()
        ));
        let server = Server::bind_in_with_token(&dir, "test-app-container").unwrap();
        let mut endpoint = server.endpoint().clone();
        endpoint.server = std::path::PathBuf::from(r"C:\definitely-not-this\core.exe");
        let handle = std::thread::spawn(move || {
            let mut connection = server.accept().unwrap();
            let request = connection.receive().unwrap();
            assert!(matches!(request, Request::Status));
            connection.respond(&Response::Ok).unwrap();
        });
        let mut client = Client::connect_app_container(&endpoint).unwrap();
        assert!(matches!(client.call(&Request::Status), Ok(Response::Ok)));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_conflicts_mean_another_server_is_running() {
        assert!(lock_conflict(&io::Error::from(io::ErrorKind::WouldBlock)));
        assert!(!lock_conflict(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
        if cfg!(windows) {
            assert!(lock_conflict(&io::Error::from_raw_os_error(32)));
            assert!(lock_conflict(&io::Error::from_raw_os_error(33)));
        }
    }
}
