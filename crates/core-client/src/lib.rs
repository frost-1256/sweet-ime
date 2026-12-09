//! Client for the v2.0.0 out-of-process core.
//!
//! The TSF still owns the composition UI, but every dictionary/zenz touch
//! goes through this client. If the core is missing, calls return empty
//! results instead of loading a second dictionary in the host app.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sweet_core_ipc::{Client, CoreOptions, Endpoint, Request, Response};
use sweet_engine::{Conversion, ConverterApi, Options, Segment};

enum Transport {
    Socket(Mutex<Option<Endpoint>>),
    #[cfg(unix)]
    Stdio(Mutex<Option<sweet_core_ipc::UnixStdioClient>>),
}

#[cfg(unix)]
const STDIO_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(unix)]
const STDIO_CALL_TIMEOUT: Duration = Duration::from_secs(6);

/// The remote core used by the TSF when `SWEET_IME_CORE=remote` (medium-IL
/// core) or `wai` (medium-IL broker + AppContainer core), and by Linux/macOS
/// frontends over a private `--stdio` `socketpair`.
pub struct RemoteConverter {
    transport: Transport,
    server_path: PathBuf,
    dict_path: Option<PathBuf>,
    reranker: AtomicBool,
    available: AtomicBool,
}

/// The protocol version the client and server share. An installed update can
/// leave the previous core running, so the client replaces it on first use.
const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

impl RemoteConverter {
    pub fn new() -> Self {
        Self::with_server_path(server_path())
    }

    /// The TSF passes the installed server path; it is next to the core DLL,
    /// not next to the host application that loaded the DLL.
    pub fn with_server_path(server_path: PathBuf) -> Self {
        Self::with_server_and_dict(server_path, None)
    }

    /// Like [`Self::with_server_path`], also forwarding `--dict <path>` when
    /// spawning the server in shared listening-socket (`--serve`) mode.
    pub fn with_server_and_dict(server_path: PathBuf, dict_path: Option<PathBuf>) -> Self {
        let converter = Self {
            transport: Transport::Socket(Mutex::new(None)),
            server_path,
            dict_path,
            reranker: AtomicBool::new(false),
            available: AtomicBool::new(false),
        };
        converter.initialize();
        converter
    }

    /// Spawns a private sandboxed `sweet-core-server --stdio` child over an
    /// unnamed `AF_UNIX` `socketpair` on Unix (zero listening socket, full
    /// network denial in seccomp/Seatbelt, persistent low-latency transport).
    /// On Windows, falls back to [`Self::with_server_and_dict`].
    pub fn with_stdio_server(server_path: PathBuf, dict_path: Option<PathBuf>) -> Self {
        #[cfg(unix)]
        {
            let converter = Self {
                transport: Transport::Stdio(Mutex::new(None)),
                server_path,
                dict_path,
                reranker: AtomicBool::new(false),
                available: AtomicBool::new(false),
            };
            converter.initialize();
            converter
        }
        #[cfg(not(unix))]
        {
            Self::with_server_and_dict(server_path, dict_path)
        }
    }

    fn initialize(&self) {
        let Some(Response::Status { reranker, version }) = self.request(&Request::Hello) else {
            return;
        };
        if version != CORE_VERSION && !is_app_container() && !is_elevated() {
            // The DLLs were updated while the old core kept running. Stop it
            // and start the matching one; a WAI host cannot spawn the broker,
            // and an elevated host must not start an administrator-rights core.
            self.restart_stale_core();
            if let Some(Response::Status { reranker, .. }) = self.request(&Request::Hello) {
                self.reranker.store(reranker, Ordering::Relaxed);
                self.available.store(true, Ordering::Relaxed);
            }
            return;
        }
        self.reranker.store(reranker, Ordering::Relaxed);
        self.available.store(true, Ordering::Relaxed);
    }

    fn restart_stale_core(&self) {
        let _ = self.request(&Request::Shutdown);
        match &self.transport {
            Transport::Socket(endpoint_lock) => {
                if let Some(endpoint) = self.current_endpoint() {
                    // The installer waits for the same pipe; wait here too so the
                    // replacement can take the lock and pipe name.
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < deadline {
                        if Client::connect(&endpoint).is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                *endpoint_lock.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            #[cfg(unix)]
            Transport::Stdio(client_lock) => {
                *client_lock.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
    }

    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::Relaxed)
    }

    /// On Windows the name is derived from the user SID, so an AppContainer
    /// client can connect without reading the medium-IL endpoint file.
    fn current_endpoint(&self) -> Option<Endpoint> {
        if let Some(token) = sweet_core_ipc::default_token() {
            return Some(Endpoint {
                token,
                server: self.server_path.clone(),
            });
        }
        sweet_core_ipc::read_endpoint().ok()
    }

    /// One request with a hard timeout. The broker gives up after
    /// `CALL_TIMEOUT`; this is slightly longer so the broker's error arrives
    /// before the client cancels the pipe.
    fn call(client: &mut Client, request: &Request) -> io::Result<Response> {
        #[cfg(windows)]
        let _deadline =
            sweet_core_ipc::deadline_handle(client.raw_handle(), Duration::from_secs(6));
        client.call(request)
    }

    /// AppContainer hosts may not be allowed to inspect the medium-IL pipe
    /// server's image; fall back to the pipe DACL only when the image is
    /// unreadable. A readable but mismatched image must not fall back.
    fn connect(endpoint: &Endpoint) -> io::Result<Client> {
        #[cfg(windows)]
        {
            use sweet_core_ipc::ConnectError;
            match Client::connect_checked(endpoint) {
                Ok(client) => Ok(client),
                Err(ConnectError::ImageUnreadable(_)) if is_app_container() => {
                    Client::connect_app_container(endpoint)
                }
                Err(error) => Err(error.into_io()),
            }
        }
        #[cfg(not(windows))]
        {
            Client::connect(endpoint)
        }
    }

    /// Asks the core to exit. Used by the prototype tests; the installed
    /// server normally runs until the user signs out.
    pub fn shutdown(&self) {
        let _ = self.request(&Request::Shutdown);
    }

    fn request(&self, request: &Request) -> Option<Response> {
        match &self.transport {
            Transport::Socket(endpoint_lock) => self.request_socket(endpoint_lock, request),
            #[cfg(unix)]
            Transport::Stdio(client_lock) => self.request_stdio(client_lock, request),
        }
    }

    #[cfg(unix)]
    fn request_stdio(
        &self,
        client_lock: &Mutex<Option<sweet_core_ipc::UnixStdioClient>>,
        request: &Request,
    ) -> Option<Response> {
        let mut guard = client_lock.lock().unwrap_or_else(|e| e.into_inner());
        let shutdown = matches!(request, Request::Shutdown);
        if let Some(client) = guard.as_mut() {
            if let Ok(response) = client.call(request) {
                if shutdown {
                    *guard = None;
                    self.available.store(false, Ordering::Relaxed);
                } else {
                    self.available.store(true, Ordering::Relaxed);
                }
                return Some(response);
            }
            *guard = None;
        }
        self.available.store(false, Ordering::Relaxed);
        if shutdown {
            return None;
        }
        let mut child = sweet_core_ipc::UnixStdioClient::spawn(
            &self.server_path,
            self.dict_path.as_deref(),
            STDIO_STARTUP_TIMEOUT,
        )
        .ok()?;
        let response = child.call(request).ok()?;
        let _ = child.set_timeout(STDIO_CALL_TIMEOUT);
        *guard = Some(child);
        self.available.store(true, Ordering::Relaxed);
        Some(response)
    }

    fn request_socket(
        &self,
        endpoint_lock: &Mutex<Option<Endpoint>>,
        request: &Request,
    ) -> Option<Response> {
        let mut endpoint = endpoint_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = endpoint.as_ref()
            && let Ok(mut client) = Self::connect(current)
            && let Ok(response) = Self::call(&mut client, request)
        {
            self.available.store(true, Ordering::Relaxed);
            return Some(response);
        }
        *endpoint = self.current_endpoint();
        if let Some(current) = endpoint.as_ref()
            && let Ok(mut client) = Self::connect(current)
            && let Ok(response) = Self::call(&mut client, request)
        {
            self.available.store(true, Ordering::Relaxed);
            return Some(response);
        }
        self.available.store(false, Ordering::Relaxed);
        // Starting the core from an elevated host would give the dictionary
        // parser administrator rights. The login task starts it at medium IL;
        // an elevated app waits for that core instead of spawning its own.
        if is_app_container()
            || is_elevated()
            || !spawn_server(&self.server_path, self.dict_path.as_deref())
        {
            return None;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(found) = sweet_core_ipc::read_endpoint()
                && let Ok(mut client) = Self::connect(&found)
                && let Ok(response) = Self::call(&mut client, request)
            {
                *endpoint = Some(found);
                self.available.store(true, Ordering::Relaxed);
                return Some(response);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}

impl Default for RemoteConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl ConverterApi for RemoteConverter {
    fn convert(&self, text: &str, boundaries: &[usize], n: usize) -> Vec<Conversion> {
        match self.request(&Request::Convert {
            text: text.to_string(),
            boundaries: boundaries.to_vec(),
            n,
        }) {
            Some(Response::Conversions(items)) => items,
            _ => Vec::new(),
        }
    }

    fn convert_best(
        &self,
        text: &str,
        boundaries: &[usize],
        left_context: &str,
    ) -> Vec<Conversion> {
        match self.request(&Request::ConvertBest {
            text: text.to_string(),
            boundaries: boundaries.to_vec(),
            left_context: left_context.to_string(),
        }) {
            Some(Response::Conversions(items)) => items,
            _ => Vec::new(),
        }
    }

    fn convert_best_while(
        &self,
        text: &str,
        boundaries: &[usize],
        left_context: &str,
        _still_needed: &dyn Fn() -> bool,
    ) -> Vec<Conversion> {
        // The wire protocol has no cancellation token yet; the call still
        // returns the same result, just without an early exit.
        self.convert_best(text, boundaries, left_context)
    }

    fn bunsetsu(&self, c: &Conversion) -> Vec<Segment> {
        match self.request(&Request::Bunsetsu {
            conversion: c.clone(),
        }) {
            Some(Response::Segments(items)) => items,
            _ => Vec::new(),
        }
    }

    fn segment_candidates(&self, reading: &str, n: usize) -> Vec<String> {
        match self.request(&Request::SegmentCandidates {
            reading: reading.to_string(),
            n,
        }) {
            Some(Response::Strings(items)) => items,
            _ => Vec::new(),
        }
    }

    fn append_exact_candidates(&self, reading: &str, candidates: &mut Vec<String>) {
        if let Some(Response::Strings(items)) = self.request(&Request::AppendExactCandidates {
            reading: reading.to_string(),
            candidates: candidates.clone(),
        }) {
            *candidates = items;
        }
    }

    fn convert_with_suspicious_spans(
        &self,
        text: &str,
        min_step_cost: i32,
    ) -> (Option<Conversion>, Vec<(usize, usize)>) {
        match self.request(&Request::ConvertWithSpans {
            text: text.to_string(),
            min_step_cost,
        }) {
            Some(Response::ConversionWithSpans(conversion, spans)) => (conversion, spans),
            _ => (None, Vec::new()),
        }
    }

    fn predict_with_conversion(
        &self,
        text: &str,
        n: usize,
        best: Option<&Conversion>,
        min_tail_chars: usize,
    ) -> Vec<String> {
        match self.request(&Request::PredictWithConversion {
            text: text.to_string(),
            n,
            best: best.cloned(),
            min_tail_chars,
        }) {
            Some(Response::Strings(items)) => items,
            _ => Vec::new(),
        }
    }

    fn abbreviations(&self, reading: &str) -> Vec<String> {
        match self.request(&Request::Abbreviations {
            reading: reading.to_string(),
        }) {
            Some(Response::Strings(items)) => items,
            _ => Vec::new(),
        }
    }

    fn english_words_enabled(&self) -> bool {
        matches!(
            self.request(&Request::EnglishWordsEnabled),
            Some(Response::Bool(true))
        )
    }

    fn loanword_for(&self, word: &str) -> Option<String> {
        match self.request(&Request::LoanwordFor {
            word: word.to_string(),
        }) {
            Some(Response::OptionalString(value)) => value,
            _ => None,
        }
    }

    fn note_typed_word(&self, reading: &str, word: &str) {
        let _ = self.request(&Request::NoteTypedWord {
            reading: reading.to_string(),
            word: word.to_string(),
        });
    }

    fn typo_cost(&self, reading: &str) -> i32 {
        self.typo_costs(&[reading.to_string()])
            .first()
            .copied()
            .unwrap_or(0)
    }

    fn typo_costs(&self, readings: &[String]) -> Vec<i32> {
        match self.request(&Request::TypoCosts {
            readings: readings.to_vec(),
        }) {
            Some(Response::Costs(costs)) => costs,
            _ => Vec::new(),
        }
    }

    fn typo_choose(
        &self,
        typed: &str,
        readings: &[String],
        penalties: &[i32],
        min_gains: &[i64],
    ) -> Option<(usize, i64)> {
        let mut all = Vec::with_capacity(readings.len() + 1);
        all.push(typed.to_string());
        all.extend(readings.iter().cloned());
        let costs = self.typo_costs(&all);
        if costs.len() != all.len() {
            return None;
        }
        let base = costs[0];
        let mut best = None;
        let mut best_gain = i64::MIN;
        for index in 0..readings.len() {
            let gain = i64::from(base)
                - i64::from(costs[index + 1])
                - i64::from(penalties.get(index).copied().unwrap_or(0));
            if gain > min_gains.get(index).copied().unwrap_or(i64::MAX) && gain > best_gain {
                best_gain = gain;
                best = Some((index, gain));
            }
        }
        best
    }

    fn suspicious_kana_spans(&self, text: &str, min_step_cost: i32) -> Vec<(usize, usize)> {
        match self.request(&Request::SuspiciousKanaSpans {
            text: text.to_string(),
            min_step_cost,
        }) {
            Some(Response::Spans(spans)) => spans,
            _ => Vec::new(),
        }
    }

    fn learn(&self, reading: &str, surface: &str) {
        let _ = self.request(&Request::Learn {
            reading: reading.to_string(),
            surface: surface.to_string(),
        });
    }

    fn apply_options(&self, options: &Options) {
        let _ = self.request(&Request::ApplyOptions(CoreOptions::from_options(options)));
    }

    fn has_reranker(&self) -> bool {
        self.reranker.load(Ordering::Relaxed)
    }

    fn release_memory(&self) {
        let _ = self.request(&Request::ReleaseMemory);
    }
}

fn server_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SWEET_IME_CORE_SERVER") {
        return PathBuf::from(path);
    }
    let wai = std::env::var("SWEET_IME_CORE").is_ok_and(|value| value.eq_ignore_ascii_case("wai"));
    let name = if cfg!(windows) && wai {
        "sweet-core-broker.exe"
    } else if cfg!(windows) {
        "sweet-core-server.exe"
    } else {
        "sweet-core-server"
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    sweet_engine::paths::data_dir()
        .map(|dir| dir.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

fn spawn_server(path: &Path, dict: Option<&Path>) -> bool {
    if !path.is_file() {
        return false;
    }
    let mut command = std::process::Command::new(path);
    command.arg("--serve");
    if let Some(dict_path) = dict {
        command.arg("--dict").arg(dict_path);
    }
    command.stdin(std::process::Stdio::null());
    command.stdout(std::process::Stdio::null());
    command.stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    match command.spawn() {
        Ok(mut child) => {
            #[cfg(unix)]
            let _ = std::thread::Builder::new()
                .name("sweet-core-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
            #[cfg(not(unix))]
            let _ = &mut child;
            true
        }
        Err(_) => false,
    }
}

/// Whether the current process is running inside a Windows AppContainer.
pub use sweet_core_ipc::sandbox::is_current_process_app_container as is_app_container;

/// Whether this process runs with an elevated administrator token. An
/// elevated host must not start the core itself; it waits for the medium-IL
/// core started at sign-in.
pub use sweet_core_ipc::sandbox::is_current_process_elevated as is_elevated;
