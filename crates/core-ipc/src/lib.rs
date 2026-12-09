//! The v2.0.0 core protocol and its per-user local transport.
//!
//! One request per connection, length-prefixed JSON, a 5 second budget and a
//! 1 MiB frame limit. On Windows the pipe DACL grants the current user,
//! SYSTEM, administrators and `ALL APPLICATION PACKAGES` (for UWP /
//! AppContainer hosts), and the client checks the server's image path. On Unix the server
//! checks the peer's effective UID and, on Linux, the server image path.

pub mod sandbox;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use interprocess::local_socket::GenericFilePath;
#[cfg(not(target_os = "macos"))]
use interprocess::local_socket::GenericNamespaced;
#[cfg(unix)]
use interprocess::local_socket::ListenerNonblockingMode;
use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};
use serde::{Deserialize, Serialize};

use sweet_engine::{Conversion, Options, Segment};

/// The largest request or response frame.
pub const MAX_FRAME: usize = 1 << 20;
/// Budget for one request. A watchdog cancels blocking I/O on the server or
/// broker thread when it expires, so a stalled peer cannot hold it forever.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// A client has this long to send a request after connecting. This is shorter
/// than `CALL_TIMEOUT` so idle connections cannot occupy the broker for long.
pub const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// The endpoint file name under the user's data directory.
const ENDPOINT_FILE: &str = "core-endpoint.json";
const LOCK_FILE: &str = "core.lock";

/// Shared slot limiter for concurrent reader threads in `core-server` and `core-broker`.
pub struct ReaderSlot(Arc<AtomicUsize>);

impl ReaderSlot {
    pub fn try_acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut current = counter.load(Ordering::Relaxed);
        while current < limit {
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(Arc::clone(counter))),
                Err(actual) => current = actual,
            }
        }
        None
    }
}

impl Drop for ReaderSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A hard deadline for one blocking IPC operation on the current thread or handle.
///
/// Backed by a single lazy watchdog timer thread that periodically re-cancels
/// stalled I/O until disarmed by dropping the guard.
#[cfg(windows)]
mod watchdog {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::IO::{CancelIoEx, CancelSynchronousIo};

    const RETRY_INTERVAL: Duration = Duration::from_millis(15);

    pub(super) enum WatchdogOp {
        Thread(usize),
        Handle(usize),
    }

    struct WatchdogEntry {
        id: u64,
        op: WatchdogOp,
        next_fire: Instant,
        expired: Arc<AtomicBool>,
    }

    #[derive(Default)]
    struct WatchdogState {
        next_id: u64,
        entries: Vec<WatchdogEntry>,
        started: bool,
    }

    struct Watchdog {
        lock: Mutex<WatchdogState>,
        cv: Condvar,
    }

    static WATCHDOG: OnceLock<Watchdog> = OnceLock::new();

    fn instance() -> &'static Watchdog {
        WATCHDOG.get_or_init(|| Watchdog {
            lock: Mutex::new(WatchdogState::default()),
            cv: Condvar::new(),
        })
    }

    fn watchdog_loop() {
        let watchdog = instance();
        let mut state = watchdog.lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(earliest) = state.entries.iter().map(|e| e.next_fire).min() else {
                state = watchdog.cv.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let now = Instant::now();
            if earliest > now {
                let (next_state, _) = watchdog
                    .cv
                    .wait_timeout(state, earliest - now)
                    .unwrap_or_else(|e| e.into_inner());
                state = next_state;
                continue;
            }
            for entry in &mut state.entries {
                if entry.next_fire <= now {
                    entry.expired.store(true, Ordering::Release);
                    unsafe {
                        match entry.op {
                            WatchdogOp::Thread(handle) => {
                                let _ = CancelSynchronousIo(handle as HANDLE);
                            }
                            WatchdogOp::Handle(handle) => {
                                let _ = CancelIoEx(handle as HANDLE, std::ptr::null());
                            }
                        }
                    }
                    entry.next_fire = now + RETRY_INTERVAL;
                }
            }
            state = watchdog
                .cv
                .wait_timeout(state, RETRY_INTERVAL)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub(super) fn register(
        op: WatchdogOp,
        timeout: Duration,
        expired: Arc<AtomicBool>,
    ) -> Option<u64> {
        let watchdog = instance();
        let mut state = watchdog.lock.lock().unwrap_or_else(|e| e.into_inner());
        if !state.started {
            if std::thread::Builder::new()
                .name("sweet-ime-watchdog".into())
                .spawn(watchdog_loop)
                .is_err()
            {
                return None;
            }
            state.started = true;
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.entries.push(WatchdogEntry {
            id,
            op,
            next_fire: Instant::now() + timeout,
            expired,
        });
        watchdog.cv.notify_one();
        Some(id)
    }

    pub(super) fn unregister(id: u64) {
        let watchdog = instance();
        let mut state = watchdog.lock.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.retain(|entry| entry.id != id);
        watchdog.cv.notify_one();
    }

    pub(super) fn close_handle(handle: usize) {
        if handle != 0 {
            unsafe {
                let _ = CloseHandle(handle as HANDLE);
            }
        }
    }
}

#[cfg(windows)]
pub struct Deadline {
    id: Option<u64>,
    owned_thread: usize,
    expired: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(windows)]
impl Deadline {
    /// Whether the watchdog cancelled the operation.
    pub fn expired(&self) -> bool {
        self.expired.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[cfg(windows)]
impl Drop for Deadline {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            watchdog::unregister(id);
        }
        if self.owned_thread != 0 {
            watchdog::close_handle(self.owned_thread);
        }
    }
}

#[cfg(windows)]
pub fn deadline_after(timeout: Duration) -> Deadline {
    use std::sync::atomic::AtomicBool;
    use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE};

    let expired = Arc::new(AtomicBool::new(false));
    let thread = unsafe { OpenThread(THREAD_TERMINATE, 0, GetCurrentThreadId()) };
    if thread.is_null() {
        return Deadline {
            id: None,
            owned_thread: 0,
            expired,
        };
    }
    let thread = thread as usize;
    let Some(id) = watchdog::register(
        watchdog::WatchdogOp::Thread(thread),
        timeout,
        expired.clone(),
    ) else {
        watchdog::close_handle(thread);
        return Deadline {
            id: None,
            owned_thread: 0,
            expired,
        };
    };
    Deadline {
        id: Some(id),
        owned_thread: thread,
        expired,
    }
}

/// A deadline for pending overlapped I/O on a named-pipe handle.
///
/// `interprocess` opens Windows named pipes in overlapped mode, so
/// `CancelSynchronousIo` does not reach their reads. `CancelIoEx` does.
/// The caller must keep the handle open until the guard is dropped.
#[cfg(windows)]
pub fn deadline_handle(handle: std::os::windows::io::RawHandle, timeout: Duration) -> Deadline {
    use std::sync::atomic::AtomicBool;

    let expired = Arc::new(AtomicBool::new(false));
    let id = watchdog::register(
        watchdog::WatchdogOp::Handle(handle as usize),
        timeout,
        expired.clone(),
    );
    Deadline {
        id,
        owned_thread: 0,
        expired,
    }
}

#[cfg(not(windows))]
pub struct Deadline;

#[cfg(not(windows))]
impl Deadline {
    pub fn expired(&self) -> bool {
        false
    }
}

#[cfg(not(windows))]
pub fn deadline_after(_: Duration) -> Deadline {
    Deadline
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub token: String,
    pub server: PathBuf,
}

/// Validates an IPC token so pipe/socket names cannot contain path traversal
/// or unexpected separators.
pub fn is_valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 64
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Why a checked client connection did not reach a trusted server.
#[derive(Debug)]
pub enum ConnectError {
    /// The pipe itself could not be opened.
    Io(io::Error),
    /// The server image could not be inspected. This is expected for an
    /// AppContainer client talking to a medium-IL broker.
    ImageUnreadable(io::Error),
    /// The pipe server was inspected and is not the expected executable.
    ImageMismatch,
}

impl ConnectError {
    pub fn into_io(self) -> io::Error {
        match self {
            Self::Io(error) | Self::ImageUnreadable(error) => error,
            Self::ImageMismatch => io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the core pipe belongs to another program",
            ),
        }
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) | Self::ImageUnreadable(error) => error.fmt(f),
            Self::ImageMismatch => f.write_str("the core pipe belongs to another program"),
        }
    }
}

impl std::error::Error for ConnectError {}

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
        /// Optional random non-zero ID that lets the client cancel an
        /// in-flight live conversion via [`Request::Cancel`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_id: Option<u64>,
    },
    /// Requests cooperative cancellation of an in-flight `ConvertBest` with
    /// matching `cancel_id`. On `--serve` pipes/sockets this returns
    /// [`Response::Ok`]; on `--stdio` streams it is a one-way notification
    /// with no response frame so stdout remains strictly 1:1 with requests.
    Cancel {
        id: u64,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget_ms: Option<u32>,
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
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the core endpoint file is too large",
        ));
    }
    let endpoint: Endpoint = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if !is_valid_token(&endpoint.token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid core endpoint token",
        ));
    }
    Ok(endpoint)
}

fn write_endpoint_at(dir: &Path, endpoint: &Endpoint) -> io::Result<()> {
    let path = dir.join(ENDPOINT_FILE);
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let bytes =
        serde_json::to_vec(endpoint).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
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
    #[cfg(unix)]
    wake_read: std::os::fd::OwnedFd,
    #[cfg(unix)]
    wake_write: Arc<std::os::fd::OwnedFd>,
}

/// Handle that wakes a blocked [`Server::accept`] call on shutdown without
/// creating a new client socket inside Unix seccomp sandboxes.
#[derive(Clone)]
pub struct ServerWaker {
    #[cfg(unix)]
    wake_write: Arc<std::os::fd::OwnedFd>,
    #[cfg(windows)]
    endpoint: Endpoint,
}

impl ServerWaker {
    pub fn wake(&self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let byte = [1u8; 1];
            unsafe {
                let _ = libc::write(self.wake_write.as_raw_fd(), byte.as_ptr().cast(), 1);
            }
        }
        #[cfg(windows)]
        {
            let _ = Client::connect_app_container(&self.endpoint);
        }
    }
}

/// Result of authenticating the remote client on a connected IPC channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerAuth {
    pub is_app_container: bool,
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

    /// Binds an isolated listener using an explicit token (for tests that must
    /// not collide with an installed per-user core).
    pub fn bind_in_with_token(dir: &Path, token: &str) -> io::Result<Self> {
        Self::bind_in_mode_with_token(dir, false, Some(token.to_string()))
    }

    #[cfg(all(test, windows))]
    pub(crate) fn bind_for_app_container_with_token(dir: &Path, token: &str) -> io::Result<Self> {
        Self::bind_in_mode_with_token(dir, true, Some(token.to_string()))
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

        let token = match token.or_else(default_token) {
            Some(token) => token,
            None => random_token()?,
        };
        if !is_valid_token(&token) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid core socket token",
            ));
        }
        #[cfg(target_os = "macos")]
        let sock_path = macos_socket_path(&token, true)?;
        #[cfg(target_os = "macos")]
        let name = sock_path
            .as_path()
            .to_fs_name::<GenericFilePath>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        #[cfg(not(target_os = "macos"))]
        let name_text = format!("sweet-ime-core-{token}");
        #[cfg(not(target_os = "macos"))]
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
        #[cfg(unix)]
        {
            options = options.nonblocking(ListenerNonblockingMode::Accept);
        }
        #[cfg(not(windows))]
        let _ = app_container;
        let listener = options.create_sync()?;
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(sock) = macos_socket_path(&token, false) {
                let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
            }
        }
        #[cfg(unix)]
        let (wake_read, wake_write) = create_wakeup_pipe()?;

        let server = std::env::current_exe()?;
        let endpoint = Endpoint { token, server };
        write_endpoint_at(dir, &endpoint)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            listener,
            endpoint,
            _lock: lock,
            #[cfg(unix)]
            wake_read,
            #[cfg(unix)]
            wake_write: Arc::new(wake_write),
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn waker(&self) -> ServerWaker {
        ServerWaker {
            #[cfg(unix)]
            wake_write: Arc::clone(&self.wake_write),
            #[cfg(windows)]
            endpoint: self.endpoint.clone(),
        }
    }

    /// The filesystem socket path on platforms that bind Unix domain sockets
    /// in a per-user `0700` directory (macOS). Linux uses abstract namespace
    /// sockets (`None`).
    pub fn socket_path(&self) -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            macos_socket_path(&self.endpoint.token, false).ok()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    pub fn accept(&self) -> io::Result<Connection> {
        #[cfg(unix)]
        let stream = {
            use std::os::fd::AsFd;
            use std::os::fd::AsRawFd;
            let interprocess::local_socket::Listener::UdSocket(uds) = &self.listener;
            let listener_fd = uds.as_fd().as_raw_fd();
            let wake_fd = self.wake_read.as_raw_fd();
            loop {
                let mut fds = [
                    libc::pollfd {
                        fd: listener_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if ready < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "server shutting down",
                    ));
                }
                match self.listener.accept() {
                    Ok(stream) => break stream,
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        #[cfg(windows)]
        let stream = self.listener.accept()?;
        check_peer(&stream)?;
        #[cfg(target_os = "macos")]
        set_nosigpipe(&stream);
        #[cfg(unix)]
        {
            let _ = stream.set_recv_timeout(Some(READ_TIMEOUT));
            let _ = stream.set_send_timeout(Some(CALL_TIMEOUT));
        }
        Ok(Connection { stream })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        remove_endpoint_at(&self.dir, &self.endpoint.token);
        if let Some(sock) = self.socket_path() {
            let _ = std::fs::remove_file(sock);
        }
    }
}

pub struct Connection {
    stream: Stream,
}

impl Connection {
    pub fn receive(&mut self) -> io::Result<Request> {
        self.receive_with_timeout(READ_TIMEOUT)
    }

    pub fn receive_with_timeout(&mut self, timeout: Duration) -> io::Result<Request> {
        read_message(&mut self.stream, timeout)
    }

    pub fn respond(&mut self, response: &Response) -> io::Result<()> {
        write_message(&mut self.stream, response, CALL_TIMEOUT)?;
        #[cfg(windows)]
        {
            // Flush briefly with a bounded deadline so normal clients see the
            // response before close while stalled clients cannot wedge `linger_pool`.
            let _flush_deadline = deadline_after(Duration::from_millis(250));
            let _ = unsafe {
                windows_sys::Win32::Storage::FileSystem::FlushFileBuffers(raw_handle(&self.stream))
            };
            evade_limbo(&self.stream);
        }
        Ok(())
    }

    /// Verifies the client's security context. On Windows this must be called
    /// after reading the request frame so `ImpersonateNamedPipeClient` can inspect
    /// the real token rather than a spoofable/dead PID.
    pub fn authenticate_peer(&self) -> io::Result<PeerAuth> {
        #[cfg(windows)]
        {
            authenticate_windows_pipe_peer(self.raw_handle())
        }
        #[cfg(not(windows))]
        {
            Ok(PeerAuth {
                is_app_container: false,
            })
        }
    }

    /// The process at the other end of the pipe, when the platform reports it.
    pub fn peer_pid(&self) -> Option<u32> {
        #[cfg(target_os = "macos")]
        {
            macos_peer_pid(&self.stream)
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use interprocess::local_socket::traits::StreamCommon;
            let pid = self.stream.peer_creds().ok()?.pid()?;
            u32::try_from(pid).ok()
        }
        #[cfg(windows)]
        {
            use interprocess::local_socket::traits::StreamCommon;
            self.stream.peer_creds().ok()?.pid()
        }
    }

    /// The raw pipe handle, used by `deadline_handle` to cancel pending I/O.
    #[cfg(windows)]
    pub fn raw_handle(&self) -> std::os::windows::io::RawHandle {
        raw_handle(&self.stream)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        #[cfg(windows)]
        evade_limbo(&self.stream);
    }
}

pub struct Client {
    stream: Stream,
}

impl Client {
    pub fn connect(endpoint: &Endpoint) -> io::Result<Self> {
        Self::connect_inner(endpoint, true)
    }

    /// Like `connect`, but reports why the image check failed so an
    /// AppContainer client can fall back only when the broker cannot be
    /// inspected, never when the image is readable but wrong.
    #[cfg(windows)]
    pub fn connect_checked(endpoint: &Endpoint) -> Result<Self, ConnectError> {
        let stream = open_stream(endpoint).map_err(ConnectError::Io)?;
        check_server_image(&stream, &endpoint.server)?;
        Ok(Self { stream })
    }

    /// An AppContainer host may not be allowed to open the medium-IL broker
    /// process for `check_server_image`. This skips the check; the caller must
    /// only use it after `connect_checked` returned `ImageUnreadable`.
    pub fn connect_app_container(endpoint: &Endpoint) -> io::Result<Self> {
        Self::connect_inner(endpoint, false)
    }

    fn connect_inner(endpoint: &Endpoint, check_image: bool) -> io::Result<Self> {
        let stream = open_stream(endpoint)?;
        #[cfg(windows)]
        if check_image {
            check_server_image(&stream, &endpoint.server).map_err(ConnectError::into_io)?;
        }
        #[cfg(target_os = "macos")]
        set_nosigpipe(&stream);
        #[cfg(unix)]
        {
            let _ = check_image;
            check_server_uid(&stream, &endpoint.server)?;
            let _ = stream.set_recv_timeout(Some(CALL_TIMEOUT));
            let _ = stream.set_send_timeout(Some(CALL_TIMEOUT));
        }
        Ok(Self { stream })
    }

    pub fn connect_file() -> io::Result<Self> {
        Self::connect(&read_endpoint()?)
    }

    /// The raw pipe handle, used by `deadline_handle` to cancel pending I/O.
    #[cfg(windows)]
    pub fn raw_handle(&self) -> std::os::windows::io::RawHandle {
        raw_handle(&self.stream)
    }

    pub fn call(&mut self, request: &Request) -> io::Result<Response> {
        self.call_with_timeout(request, CALL_TIMEOUT)
    }

    pub fn call_with_timeout(
        &mut self,
        request: &Request,
        timeout: Duration,
    ) -> io::Result<Response> {
        write_message(&mut self.stream, request, timeout)?;
        read_message(&mut self.stream, timeout)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        #[cfg(windows)]
        evade_limbo(&self.stream);
    }
}

#[cfg(windows)]
fn evade_limbo(stream: &Stream) {
    let Stream::NamedPipe(pipe) = stream;
    pipe.inner().assume_flushed();
}

#[cfg(unix)]
fn create_wakeup_pipe() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;

    let mut fds = [-1 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) };
    for fd in [fds[0], fds[1]] {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 {
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
        }
        let status = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if status >= 0 {
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, status | libc::O_NONBLOCK) };
        }
    }
    Ok((read_fd, write_fd))
}

#[cfg(windows)]
fn raw_handle(stream: &Stream) -> std::os::windows::io::RawHandle {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    match stream {
        Stream::NamedPipe(pipe) => pipe.as_handle().as_raw_handle(),
        #[allow(unreachable_patterns)]
        _ => std::ptr::null_mut(),
    }
}

#[cfg(windows)]
fn open_stream(endpoint: &Endpoint) -> io::Result<Stream> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, OPEN_EXISTING,
        SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

    // Request client read/write rights explicitly without `GENERIC_WRITE`
    // (which includes `FILE_CREATE_PIPE_INSTANCE`), so AppContainer clients
    // work under a least-privilege pipe DACL that forbids creating rogue pipe
    // instances. `SECURITY_IDENTIFICATION` prevents a rogue server from
    // impersonating an elevated client's token.
    const CLIENT_ACCESS: u32 = FILE_READ_DATA
        | FILE_WRITE_DATA
        | FILE_READ_ATTRIBUTES
        | FILE_WRITE_ATTRIBUTES
        | SYNCHRONIZE;
    const CLIENT_FLAGS: u32 =
        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;

    if !is_valid_token(&endpoint.token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid core socket token",
        ));
    }
    let path_text = format!(r"\\.\pipe\sweet-ime-core-{}", endpoint.token);
    let wide = widestring::U16CString::from_str(&path_text)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                CLIENT_ACCESS,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                CLIENT_FLAGS,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            let owned = unsafe { OwnedHandle::from_raw_handle(handle as _) };
            let pipe =
                interprocess::os::windows::named_pipe::local_socket::Stream::try_from(owned)?;
            return Ok(Stream::NamedPipe(pipe));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && Instant::now() < deadline {
            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 1000) as u32;
            unsafe {
                let _ = WaitNamedPipeW(wide.as_ptr(), remaining_ms);
            }
            continue;
        }
        return Err(err);
    }
}

#[cfg(target_os = "macos")]
fn macos_socket_path(token: &str, create_dir: bool) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    if !is_valid_token(token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid core socket token",
        ));
    }
    let euid = unsafe { libc::geteuid() };
    let file_name = format!("core-{token}");
    let dir = std::env::var_os("TMPDIR")
        .filter(|value| value.as_encoded_bytes().starts_with(b"/"))
        .map(PathBuf::from)
        .map(|base| {
            let trimmed = base.to_string_lossy();
            PathBuf::from(trimmed.trim_end_matches('/')).join("sweet-ime")
        })
        // `sockaddr_un::sun_path` is 104 bytes on macOS (103 + NUL).
        .filter(|candidate| candidate.join(&file_name).as_os_str().len() <= 103)
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/sweet-ime-{euid}")));
    if create_dir && !dir.exists() {
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        let _ = builder.create(&dir);
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.file_type().is_dir() || meta.uid() != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "core socket directory has unexpected owner or type",
        ));
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir.join(file_name))
}

#[cfg(not(windows))]
fn open_stream(endpoint: &Endpoint) -> io::Result<Stream> {
    if !is_valid_token(&endpoint.token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid core socket token",
        ));
    }
    #[cfg(target_os = "macos")]
    {
        let sock = macos_socket_path(&endpoint.token, false)?;
        let name = sock
            .to_fs_name::<GenericFilePath>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        Stream::connect(name)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let name_text = format!("sweet-ime-core-{}", endpoint.token);
        let name = name_text
            .as_str()
            .to_ns_name::<GenericNamespaced>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        Stream::connect(name)
    }
}

/// Generates a random non-zero 64-bit cancellation token so an AppContainer
/// client cannot guess another process's in-flight conversion ID.
pub fn random_cancel_id() -> u64 {
    let mut bytes = [0u8; 8];
    for _ in 0..8 {
        if getrandom::fill(&mut bytes).is_ok() {
            let id = u64::from_ne_bytes(bytes);
            if id != 0 {
                return id;
            }
        }
    }
    static FALLBACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    writer.write_all(&frame)?;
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

struct DeadlineStream<'a> {
    stream: &'a mut Stream,
    deadline: Instant,
}

impl<'a> DeadlineStream<'a> {
    fn new(stream: &'a mut Stream, timeout: Duration) -> Self {
        Self {
            stream,
            deadline: Instant::now() + timeout,
        }
    }

    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            Err(io::Error::new(io::ErrorKind::TimedOut, "core IPC timeout"))
        } else {
            Ok(remaining)
        }
    }
}

impl Read for DeadlineStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let remaining = self.remaining()?;
            #[cfg(unix)]
            {
                let _ = self
                    .stream
                    .set_recv_timeout(Some(remaining.max(Duration::from_millis(1))));
            }
            #[cfg(not(unix))]
            let _ = remaining;
            match self.stream.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= self.deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "core read timeout"));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Write for DeadlineStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let remaining = self.remaining()?;
            #[cfg(unix)]
            {
                let _ = self
                    .stream
                    .set_send_timeout(Some(remaining.max(Duration::from_millis(1))));
            }
            #[cfg(not(unix))]
            let _ = remaining;
            #[cfg(target_os = "linux")]
            let result = {
                use std::os::fd::AsRawFd;
                let Stream::UdSocket(uds) = &*self.stream;
                let n = unsafe {
                    libc::send(
                        uds.inner().as_raw_fd(),
                        buf.as_ptr().cast(),
                        buf.len(),
                        libc::MSG_NOSIGNAL,
                    )
                };
                if n >= 0 {
                    Ok(n as usize)
                } else {
                    Err(io::Error::last_os_error())
                }
            };
            #[cfg(not(target_os = "linux"))]
            let result = self.stream.write(buf);
            match result {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= self.deadline {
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
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn write_message<T: Serialize>(
    stream: &mut Stream,
    value: &T,
    timeout: Duration,
) -> io::Result<()> {
    let mut wrapped = DeadlineStream::new(stream, timeout);
    write_json(&mut wrapped, value)
}

fn read_message<T: for<'de> Deserialize<'de>>(
    stream: &mut Stream,
    timeout: Duration,
) -> io::Result<T> {
    let mut wrapped = DeadlineStream::new(stream, timeout);
    read_json(&mut wrapped)
}

/// The server rejects a connection from another user or session, even if the
/// pipe DACL was misconfigured.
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
        use windows_sys::Win32::System::Pipes::GetNamedPipeClientSessionId;
        let expected_session = current_process_session_id()?;
        let mut client_session = 0u32;
        if unsafe { GetNamedPipeClientSessionId(raw_handle(stream), &mut client_session) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if client_session != expected_session {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the core client belongs to another session",
            ));
        }
    }
    Ok(())
}

/// On Windows, the client verifies that the pipe belongs to the image it
/// expects, not to a squatter that owns the random pipe name.
#[cfg(windows)]
fn check_server_image(stream: &Stream, expected: &Path) -> Result<(), ConnectError> {
    use interprocess::local_socket::traits::StreamCommon;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    let pid = stream
        .peer_creds()
        .map_err(ConnectError::ImageUnreadable)?
        .pid()
        .ok_or_else(|| {
            ConnectError::ImageUnreadable(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no core server pid",
            ))
        })?;
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(ConnectError::ImageUnreadable(io::Error::last_os_error()));
    }
    let mut buffer = [0u16; 1024];
    let mut len = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return Err(ConnectError::ImageUnreadable(io::Error::last_os_error()));
    }
    let actual = PathBuf::from(String::from_utf16_lossy(&buffer[..len as usize]));
    if !same_path(&actual, expected) {
        return Err(ConnectError::ImageMismatch);
    }
    Ok(())
}

#[cfg(windows)]
fn same_path(a: &Path, b: &Path) -> bool {
    let clean = |p: &Path| {
        let resolved = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let text = resolved.to_string_lossy().replace('/', "\\");
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        text.to_ascii_lowercase()
    };
    clean(a) == clean(b)
}

#[cfg(target_os = "macos")]
fn set_nosigpipe(stream: &Stream) {
    use std::os::fd::AsRawFd;
    let Stream::UdSocket(uds) = stream;
    let one: libc::c_int = 1;
    unsafe {
        let _ = libc::setsockopt(
            uds.inner().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(target_os = "macos")]
fn macos_peer_pid(stream: &Stream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    const SOL_LOCAL: libc::c_int = 0;
    let Stream::UdSocket(uds) = stream;
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            uds.inner().as_raw_fd(),
            SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    };
    if rc == 0 && pid > 0 {
        u32::try_from(pid).ok()
    } else {
        None
    }
}

#[cfg(unix)]
fn check_server_uid(stream: &Stream, expected: &Path) -> io::Result<()> {
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
        use std::os::unix::ffi::OsStrExt;
        let pid = stream
            .peer_creds()?
            .pid()
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "no core server pid"))?;
        let raw_exe = std::fs::read_link(format!("/proc/{pid}/exe"))?;
        let actual = raw_exe
            .as_os_str()
            .as_bytes()
            .strip_suffix(b" (deleted)")
            .map(|stripped| PathBuf::from(std::ffi::OsStr::from_bytes(stripped)))
            .unwrap_or(raw_exe);
        if !same_file(&actual, expected) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the core socket belongs to another program",
            ));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let pid = macos_peer_pid(stream)
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "no core server pid"))?;
        let actual = macos_pid_path(pid as libc::c_int)?;
        if !same_file(&actual, expected) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the core socket belongs to another program",
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_pid_path(pid: libc::c_int) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    unsafe extern "C" {
        fn proc_pidpath(
            pid: libc::c_int,
            buffer: *mut libc::c_void,
            buffersize: u32,
        ) -> libc::c_int;
    }
    // `PROC_PIDPATHINFO_MAXSIZE` is `4 * MAXPATHLEN` (4096 bytes) on macOS.
    let mut buf = vec![0u8; 4096];
    let len = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len <= 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(len as usize);
    Ok(PathBuf::from(OsString::from_vec(buf)))
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(a) == canon(b)
}

/// Private parent-owned bidirectional connection to a child `sweet-core-server
/// --stdio` over an unnamed `AF_UNIX` `socketpair`.
///
/// No filesystem path or abstract name is bound, so no other process (even
/// under the same UID) can connect to or spoof requests against the core.
/// Because the connection is persistent, each keystroke pays a single framed
/// read/write instead of a per-request connect handshake.
#[cfg(unix)]
pub struct UnixStdioClient {
    reader: std::os::unix::net::UnixStream,
    writer: std::sync::Arc<std::sync::Mutex<std::os::unix::net::UnixStream>>,
    child: std::process::Child,
    failed: bool,
}

/// Cloneable sender that can write a one-way [`Request::Cancel`] to a running
/// `sweet-core-server --stdio` child while another thread waits on a response.
#[cfg(unix)]
#[derive(Clone)]
pub struct UnixStdioCanceller {
    writer: std::sync::Arc<std::sync::Mutex<std::os::unix::net::UnixStream>>,
}

#[cfg(unix)]
impl UnixStdioCanceller {
    pub fn cancel(&self, id: u64) -> io::Result<()> {
        let mut stream = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let mut transport = NoSigpipeUnixStream(&mut stream);
        write_json(&mut transport, &Request::Cancel { id })
    }
}

#[cfg(unix)]
impl UnixStdioClient {
    /// Spawns `server_path --stdio [--dict <dict_path>]` wired to a private
    /// `socketpair` with `SO_RCVTIMEO`/`SO_SNDTIMEO` set to `timeout`.
    pub fn spawn(
        server_path: &Path,
        dict_path: Option<&Path>,
        timeout: Duration,
    ) -> io::Result<Self> {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::process::{Command, Stdio};

        if !server_path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing {}", server_path.display()),
            ));
        }

        let (parent, child_end) = UnixStream::pair()?;
        parent.set_read_timeout(Some(timeout))?;
        parent.set_write_timeout(Some(timeout))?;
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            let one: libc::c_int = 1;
            let _ = unsafe {
                libc::setsockopt(
                    parent.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&one as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
        }

        let parent_writer = parent.try_clone()?;
        let child_in = child_end.try_clone()?;
        let mut command = Command::new(server_path);
        command.arg("--stdio");
        if let Some(dict) = dict_path {
            command.arg("--dict").arg(dict);
        }
        command.stdin(Stdio::from(OwnedFd::from(child_in)));
        command.stdout(Stdio::from(OwnedFd::from(child_end)));
        command.stderr(Stdio::null());

        let child = command.spawn()?;
        Ok(Self {
            reader: parent,
            writer: std::sync::Arc::new(std::sync::Mutex::new(parent_writer)),
            child,
            failed: false,
        })
    }

    /// Returns a handle that can send one-way `Request::Cancel` frames without
    /// blocking on an in-flight response read.
    pub fn canceller(&self) -> UnixStdioCanceller {
        UnixStdioCanceller {
            writer: std::sync::Arc::clone(&self.writer),
        }
    }

    /// Updates both read and write timeouts on the private socketpair.
    pub fn set_timeout(&self, timeout: Duration) -> io::Result<()> {
        self.reader.set_read_timeout(Some(timeout))?;
        self.reader.set_write_timeout(Some(timeout))?;
        let writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        writer.set_read_timeout(Some(timeout))?;
        writer.set_write_timeout(Some(timeout))
    }

    /// Sends one framed request and waits for the matching framed response.
    pub fn call(&mut self, request: &Request) -> io::Result<Response> {
        {
            let mut stream = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            let mut transport = NoSigpipeUnixStream(&mut stream);
            if let Err(err) = write_json(&mut transport, request) {
                self.failed = true;
                return Err(err);
            }
        }
        let mut transport = NoSigpipeUnixStream(&mut self.reader);
        let result = read_json(&mut transport);
        if result.is_err() {
            self.failed = true;
        }
        result
    }
}

#[cfg(unix)]
impl Drop for UnixStdioClient {
    fn drop(&mut self) {
        let _ = self.reader.shutdown(std::net::Shutdown::Both);
        if !self.failed {
            let deadline = Instant::now() + Duration::from_millis(200);
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    _ => break,
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Wrapper around `UnixStream` that avoids `SIGPIPE` in shared-library hosts
/// (`fcitx5`, `ibus`, macOS IMK) without mutating process-wide signal handlers.
#[cfg(unix)]
struct NoSigpipeUnixStream<'a>(&'a mut std::os::unix::net::UnixStream);

#[cfg(unix)]
impl Read for NoSigpipeUnixStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.0.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

#[cfg(unix)]
impl Write for NoSigpipeUnixStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            loop {
                let n = unsafe {
                    libc::send(
                        self.0.as_raw_fd(),
                        buf.as_ptr().cast(),
                        buf.len(),
                        libc::MSG_NOSIGNAL,
                    )
                };
                if n >= 0 {
                    return Ok(n as usize);
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.0.write(buf)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
fn current_process_session_id() -> io::Result<u32> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenSessionId};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut session = 0u32;
    let mut needed = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            (&mut session as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
            &mut needed,
        )
    };
    unsafe { CloseHandle(token) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(session)
    }
}

#[cfg(windows)]
fn token_user_buffer(token: windows_sys::Win32::Foundation::HANDLE) -> io::Result<Vec<u8>> {
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser};

    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(io::Error::last_os_error());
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
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

#[cfg(windows)]
fn authenticate_windows_pipe_peer(pipe: std::os::windows::io::RawHandle) -> io::Result<PeerAuth> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, RevertToSelf, TOKEN_QUERY, TOKEN_USER, TokenIsAppContainer,
    };
    use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken,
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct RevertGuard;
    impl Drop for RevertGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RevertToSelf();
            }
        }
    }

    let mut self_token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let self_token = HandleGuard(self_token);
    let our_user = token_user_buffer(self_token.0)?;

    if unsafe { ImpersonateNamedPipeClient(pipe as HANDLE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let revert = RevertGuard;
    let mut client_token = std::ptr::null_mut();
    let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut client_token) };
    let open_err = io::Error::last_os_error();
    drop(revert);
    if opened == 0 {
        return Err(open_err);
    }
    let client_token = HandleGuard(client_token);

    let peer_user = token_user_buffer(client_token.0)?;
    let our_sid = unsafe { &*(our_user.as_ptr() as *const TOKEN_USER) }
        .User
        .Sid;
    let peer_sid = unsafe { &*(peer_user.as_ptr() as *const TOKEN_USER) }
        .User
        .Sid;
    if unsafe { EqualSid(our_sid, peer_sid) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the core client belongs to another user",
        ));
    }

    let mut is_ac = 0u32;
    let mut needed = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            client_token.0,
            TokenIsAppContainer,
            (&mut is_ac as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(PeerAuth {
        is_app_container: is_ac != 0,
    })
}

#[cfg(windows)]
fn current_user_sid() -> io::Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let buffer = token_user_buffer(token);
    unsafe { CloseHandle(token) };
    let buffer = buffer?;
    let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
    let mut sid_string = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_string) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid = unsafe { widestring::U16CStr::from_ptr_str(sid_string) }.to_string_lossy();
    unsafe { LocalFree(sid_string as *mut _) };
    Ok(sid)
}

/// Whether `pid` belongs to an AppContainer process. `None` means the process
/// could not be inspected (for example, an elevated desktop client from a
/// medium-IL broker); callers must not treat that as an AppContainer.
#[cfg(windows)]
pub use sandbox::is_process_app_container as is_app_container_process;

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
        // grant this, so a sandboxed process cannot reach it. Grant ONLY
        // client read/write rights (`0x0012019b`: excludes
        // `FILE_CREATE_PIPE_INSTANCE` `0x0004`, `WRITE_DAC`, and `WRITE_OWNER`)
        // so a malicious AppContainer cannot register a competing pipe
        // instance (MITM) or modify the DACL. The low label lets sandboxed
        // hosts write to the pipe.
        sddl.push_str("(A;;0x0012019b;;;AC)S:(ML;;NW;;;LW)");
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
            assert_eq!(connection.peer_pid(), Some(std::process::id()));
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
        assert!(wai.contains("(A;;0x0012019b;;;AC)"));
        assert!(!wai.contains("(A;;GA;;;AC)"));
        assert!(wai.contains("S:(ML;;NW;;;LW)"));
    }

    #[cfg(windows)]
    #[test]
    fn a_stalled_client_does_not_block_the_next_connection() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "sweet-core-ipc-stall-{}-{nanos}",
            std::process::id()
        ));
        let server = Server::bind_in_with_token(&dir, "test-stall").unwrap();
        let endpoint = server.endpoint().clone();
        let handle = std::thread::spawn(move || {
            let mut stalled = server.accept().unwrap();
            let deadline = deadline_handle(stalled.raw_handle(), Duration::from_millis(100));
            assert!(stalled.receive().is_err());
            assert!(deadline.expired());
            drop(stalled);

            let mut next = server.accept().unwrap();
            assert!(matches!(next.receive(), Ok(Request::Status)));
            next.respond(&Response::Ok).unwrap();
        });

        let stalled = Client::connect(&endpoint).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let mut client = Client::connect(&endpoint).unwrap();
        assert!(matches!(client.call(&Request::Status), Ok(Response::Ok)));
        drop(stalled);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_client_deadline_cancels_a_stalled_response() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "sweet-core-ipc-stalled-response-{}-{nanos}",
            std::process::id()
        ));
        let server = Server::bind_in_with_token(&dir, "test-stalled-response").unwrap();
        let endpoint = server.endpoint().clone();
        let handle = std::thread::spawn(move || {
            let mut connection = server.accept().unwrap();
            assert!(matches!(connection.receive(), Ok(Request::Status)));
            std::thread::sleep(Duration::from_millis(400));
            drop(connection);
        });

        let mut client = Client::connect(&endpoint).unwrap();
        let deadline = deadline_handle(client.raw_handle(), Duration::from_millis(100));
        assert!(client.call(&Request::Status).is_err());
        assert!(deadline.expired());
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn deadline_cancels_a_blocking_anonymous_pipe_read() {
        use std::os::windows::io::FromRawHandle;

        let mut read = std::ptr::null_mut();
        let mut write = std::ptr::null_mut();
        let created = unsafe {
            windows_sys::Win32::System::Pipes::CreatePipe(
                &mut read,
                &mut write,
                std::ptr::null(),
                0,
            )
        };
        assert_ne!(created, 0);
        let mut file = unsafe { std::fs::File::from_raw_handle(read) };
        let reader = std::thread::spawn(move || {
            let deadline = deadline_after(Duration::from_millis(100));
            let mut byte = [0u8; 1];
            let result = std::io::Read::read(&mut file, &mut byte);
            assert!(result.is_err());
            assert!(deadline.expired());
        });
        // The write end stays open, so the read blocks until the deadline.
        std::thread::sleep(Duration::from_millis(300));
        reader.join().unwrap();
        unsafe {
            let _ = windows_sys::Win32::Foundation::CloseHandle(write);
        }
    }

    #[cfg(windows)]
    #[test]
    fn deadline_expires_and_disarms() {
        let deadline = deadline_after(Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(200));
        assert!(deadline.expired());

        let deadline = deadline_after(Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!deadline.expired());
    }

    #[cfg(windows)]
    #[test]
    fn checked_connect_rejects_an_image_mismatch() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "sweet-core-ipc-mismatch-{}-{nanos}",
            std::process::id()
        ));
        let server = Server::bind_in_with_token(&dir, "test-mismatch").unwrap();
        let mut endpoint = server.endpoint().clone();
        endpoint.server = PathBuf::from(r"C:\definitely-not-this\core.exe");
        let result = Client::connect_checked(&endpoint);
        assert!(matches!(result, Err(ConnectError::ImageMismatch)));
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn current_process_is_not_an_app_container() {
        assert_eq!(is_app_container_process(std::process::id()), Some(false));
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

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn app_container_pipe_dacl_probe() {
        use std::io::Write;
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows_sys::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
            PIPE_WAIT,
        };

        assert!(sandbox::is_current_process_app_container());
        let token = std::env::var("SWEET_TEST_PIPE_TOKEN").expect("missing SWEET_TEST_PIPE_TOKEN");
        let pipe_path = format!(r"\\.\pipe\sweet-ime-core-{token}");
        let wide = widestring::U16CString::from_str(&pipe_path).unwrap();

        // 1. Creating a competing pipe instance from an AppContainer must fail
        //    with ERROR_ACCESS_DENIED (`0x0012019b` omits FILE_CREATE_PIPE_INSTANCE).
        let rogue = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                std::ptr::null(),
            )
        };
        assert_eq!(
            rogue, INVALID_HANDLE_VALUE,
            "AppContainer created rogue pipe"
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(ERROR_ACCESS_DENIED as i32)
        );

        // 2. Normal client connection from the same AppContainer must succeed.
        let endpoint = Endpoint {
            token,
            server: PathBuf::from(r"C:\nonexistent\broker.exe"),
        };
        let mut client =
            Client::connect_app_container(&endpoint).expect("AppContainer client connect failed");
        assert!(matches!(client.call(&Request::Status), Ok(Response::Ok)));

        let mut stdout = io::stdout().lock();
        stdout.write_all(b"dacl-ok\n").unwrap();
        stdout.flush().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn app_container_can_connect_but_cannot_hijack_wai_pipe() {
        use std::ffi::OsStr;
        use std::io::Read;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let token = format!("test-ac-dacl-{}-{nanos}", std::process::id());
        let dir = std::env::temp_dir().join(format!("sweet-core-ipc-ac-dacl-{token}"));
        let server = Server::bind_for_app_container_with_token(&dir, &token).unwrap();

        let accept_thread = std::thread::spawn(move || {
            let mut conn = server.accept().unwrap();
            assert_eq!(
                conn.peer_pid().and_then(is_app_container_process),
                Some(true)
            );
            assert!(matches!(conn.receive(), Ok(Request::Status)));
            assert_eq!(
                conn.authenticate_peer().unwrap(),
                PeerAuth {
                    is_app_container: true
                }
            );
            conn.respond(&Response::Ok).unwrap();
        });

        let exe = std::env::current_exe().unwrap();
        let paths = sandbox::SandboxPaths {
            read_only: vec![exe.clone()],
            read_write: Vec::new(),
            unix_socket: None,
            allow_unix_socket: false,
        };
        // Pass the test pipe token via the process environment inherited by the child.
        unsafe { std::env::set_var("SWEET_TEST_PIPE_TOKEN", &token) };
        let mut child = sandbox::windows_app_container::spawn_app_container(
            &exe,
            &[
                OsStr::new("--exact"),
                OsStr::new("tests::app_container_pipe_dacl_probe"),
                OsStr::new("--ignored"),
                OsStr::new("--nocapture"),
            ],
            &paths,
        )
        .expect("spawn AppContainer DACL probe");
        unsafe { std::env::remove_var("SWEET_TEST_PIPE_TOKEN") };

        let mut output = String::new();
        child.stdout.read_to_string(&mut output).unwrap();
        assert!(
            output.contains("dacl-ok"),
            "AppContainer DACL probe failed: {output:?}"
        );
        accept_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unix_socketpair_round_trips_times_out_and_avoids_sigpipe() {
        use std::os::unix::net::UnixStream;

        let (mut parent, mut child) = UnixStream::pair().unwrap();
        parent
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        parent
            .set_write_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            let one: libc::c_int = 1;
            unsafe {
                libc::setsockopt(
                    parent.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&one as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
        }

        // Persistent multi-request round trip over one socketpair.
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let req: Request = read_json(&mut child).unwrap();
                assert!(matches!(req, Request::Status));
                write_json(&mut child, &Response::Ok).unwrap();
            }
            // Third request: stall past the parent's read timeout, then exit.
            let _req: Request = read_json(&mut child).unwrap();
            std::thread::sleep(Duration::from_millis(250));
        });

        for _ in 0..2 {
            let mut io = NoSigpipeUnixStream(&mut parent);
            write_json(&mut io, &Request::Status).unwrap();
            let resp: Response = read_json(&mut io).unwrap();
            assert!(matches!(resp, Response::Ok));
        }

        {
            let mut io = NoSigpipeUnixStream(&mut parent);
            write_json(&mut io, &Request::Status).unwrap();
            let err = read_json::<_, Response>(&mut io).unwrap_err();
            assert!(matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ));
        }

        handle.join().unwrap();

        // Peer is closed now; writing must return an error rather than SIGPIPE.
        let mut io = NoSigpipeUnixStream(&mut parent);
        assert!(write_json(&mut io, &Request::Status).is_err());
    }

    #[test]
    fn rejects_invalid_tokens_and_oversized_endpoint_files() {
        assert!(!is_valid_token(""));
        assert!(!is_valid_token("..\\evil"));
        assert!(!is_valid_token("bad/token"));
        assert!(!is_valid_token(&"a".repeat(65)));
        assert!(is_valid_token("abc-123_DEF"));

        let dir = std::env::temp_dir().join(format!("sweet-endpoint-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.json");
        std::fs::write(&big, vec![b' '; 64 * 1024 + 10]).unwrap();
        assert!(read_endpoint_at(&big).is_err());

        let bad_tok = dir.join("bad.json");
        std::fs::write(&bad_tok, r#"{"token":"../escape","server":"x"}"#).unwrap();
        assert!(read_endpoint_at(&bad_tok).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn server_respond_does_not_hang_when_client_never_reads() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "sweet-core-ipc-no-linger-{}-{nanos}",
            std::process::id()
        ));
        let server = Server::bind_in_with_token(&dir, "test-no-linger").unwrap();
        let endpoint = server.endpoint().clone();
        let _client = Client::connect(&endpoint).unwrap();
        let mut conn = server.accept().unwrap();
        let start = Instant::now();
        // Responding to an unread client cancels flush after 250ms and evades linger_pool.
        let _ = conn.respond(&Response::Ok);
        drop(conn);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "respond + drop hung for {:?}",
            start.elapsed()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn authenticate_peer_succeeds_for_current_user_and_recognizes_app_container() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "sweet-core-ipc-auth-{}-{nanos}",
            std::process::id()
        ));
        let server = Server::bind_in_with_token(&dir, "test-auth").unwrap();
        let endpoint = server.endpoint().clone();
        let handle = std::thread::spawn(move || {
            let mut conn = server.accept().unwrap();
            let req = conn.receive().unwrap();
            assert!(matches!(req, Request::Status));
            let auth = conn.authenticate_peer().unwrap();
            assert!(!auth.is_app_container);
            conn.respond(&Response::Ok).unwrap();
        });
        let mut client = Client::connect(&endpoint).unwrap();
        assert!(matches!(client.call(&Request::Status), Ok(Response::Ok)));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
