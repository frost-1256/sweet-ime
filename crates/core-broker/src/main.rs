//! The AppContainer-backed v2.0.0 core broker: a medium-IL broker owns the named
//! pipe and forwards framed requests to an AppContainer `sweet-core-server
//! --stdio`. The broker never parses dictionaries or models.
//!
//! AppContainer creation, least-privilege ACL grants, and Job-object process
//! management live in [`sweet_core_ipc::sandbox::windows_app_container`].

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("sweet-core-broker is Windows-only");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        eprintln!("sweet-core-broker: {error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use sweet_core_ipc::sandbox::{
        SandboxPaths,
        windows_app_container::{AppContainerProcess, spawn_app_container},
    };
    use sweet_core_ipc::{
        CALL_TIMEOUT, Client, Connection, READ_TIMEOUT, Request, Response, Server, deadline_after,
        deadline_handle, is_app_container_process, read_json, write_json,
    };

    const MAX_DESKTOP_READERS: usize = 16;
    const MAX_APP_CONTAINER_READERS: usize = 4;

    struct ReaderSlot(Arc<AtomicUsize>);

    impl ReaderSlot {
        fn try_acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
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

    pub fn run() -> io::Result<()> {
        let server = match Server::bind_for_app_container() {
            Ok(server) => server,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            Err(error) => return Err(error),
        };
        let self_endpoint = server.endpoint().clone();

        let (ready_tx, ready_rx) = mpsc::sync_channel::<io::Result<Arc<Mutex<File>>>>(1);
        let (tx, rx) = mpsc::sync_channel::<(Connection, Request)>(16);
        let cancel_sink: Arc<Mutex<Option<Arc<Mutex<File>>>>> = Arc::new(Mutex::new(None));
        let worker_sink = Arc::clone(&cancel_sink);

        // Spawn and own the AppContainer child on the worker thread while
        // sharing only its `stdin` pipe so reader threads can forward
        // `Request::Cancel` out-of-band without waiting on an in-flight read.
        let worker = std::thread::Builder::new()
            .name("sweet-broker-worker".into())
            .spawn(move || -> io::Result<()> {
                let mut core = match spawn_core() {
                    Ok(core) => {
                        let stdin = Arc::clone(&core.stdin);
                        *worker_sink.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Arc::clone(&stdin));
                        let _ = ready_tx.send(Ok(stdin));
                        core
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return Ok(());
                    }
                };
                for (mut connection, request) in rx {
                    let shutdown = matches!(request, Request::Shutdown);
                    let core_deadline = deadline_after(CALL_TIMEOUT);
                    let mut replace_core = false;
                    let response = match core.request(&request) {
                        Ok(response) => response,
                        Err(error) if core_deadline.expired() => {
                            replace_core = true;
                            Response::Error(format!("AppContainer core timed out: {error}"))
                        }
                        Err(error) => Response::Error(format!("AppContainer core: {error}")),
                    };
                    drop(core_deadline);
                    let write_deadline = deadline_handle(connection.raw_handle(), CALL_TIMEOUT);
                    let _ = connection.respond(&response);
                    drop(write_deadline);
                    if replace_core {
                        crate::log("AppContainer core timed out; restarting it");
                        let replacement = spawn_core()?;
                        *worker_sink.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Arc::clone(&replacement.stdin));
                        core = replacement;
                    }
                    if shutdown {
                        *worker_sink.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        return Ok(());
                    }
                }
                *worker_sink.lock().unwrap_or_else(|e| e.into_inner()) = None;
                Ok(())
            })?;

        match ready_rx.recv() {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                drop(tx);
                let _ = worker.join();
                return Err(error);
            }
            Err(_) => {
                drop(tx);
                let _ = worker.join();
                return Err(io::Error::other("broker worker exited during startup"));
            }
        }

        let desktop_readers = Arc::new(AtomicUsize::new(0));
        let ac_readers = Arc::new(AtomicUsize::new(0));
        let shutting_down = Arc::new(AtomicBool::new(false));

        loop {
            if shutting_down.load(Ordering::Acquire) {
                break;
            }
            let mut connection = match server.accept() {
                Ok(connection) => connection,
                Err(_) => continue,
            };
            if shutting_down.load(Ordering::Acquire) {
                break;
            }

            // Classify the client immediately on accept so an AppContainer
            // connection flood can never consume desktop reader slots.
            let app_container = connection
                .peer_pid()
                .and_then(is_app_container_process)
                .unwrap_or(false);
            let slot = if app_container {
                ReaderSlot::try_acquire(&ac_readers, MAX_APP_CONTAINER_READERS)
            } else {
                ReaderSlot::try_acquire(&desktop_readers, MAX_DESKTOP_READERS)
            };
            let Some(slot) = slot else {
                crate::log("broker client: dropped connection because reader slots are full");
                continue;
            };

            let tx_clone = tx.clone();
            let cancel_sink = Arc::clone(&cancel_sink);
            let shutting_down = Arc::clone(&shutting_down);
            let wake_endpoint = self_endpoint.clone();
            let _ = std::thread::Builder::new()
                .name("sweet-broker-read".into())
                .spawn(move || {
                    let _slot = slot;
                    let read_deadline = deadline_handle(connection.raw_handle(), READ_TIMEOUT);
                    let request = match connection.receive() {
                        Ok(request) => request,
                        Err(error) => {
                            crate::log(&format!("broker client read: {error}"));
                            return;
                        }
                    };
                    drop(read_deadline);

                    if app_container && sensitive_for_app_container(&request) {
                        let write_deadline = deadline_handle(connection.raw_handle(), CALL_TIMEOUT);
                        let _ = connection.respond(&Response::Error(
                            "this request is not permitted for an AppContainer client".into(),
                        ));
                        drop(write_deadline);
                        crate::log("broker client: rejected a sensitive request from an AppContainer");
                        return;
                    }

                    if let Request::Cancel { id } = request {
                        if id != 0
                            && let Some(stdin) = cancel_sink
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone()
                        {
                            let cancel_deadline = deadline_after(Duration::from_secs(1));
                            let mut guard = stdin.lock().unwrap_or_else(|e| e.into_inner());
                            let _ = write_json(&mut *guard, &Request::Cancel { id });
                            drop(cancel_deadline);
                        }
                        let write_deadline = deadline_handle(connection.raw_handle(), CALL_TIMEOUT);
                        let _ = connection.respond(&Response::Ok);
                        drop(write_deadline);
                        return;
                    }

                    if matches!(request, Request::Shutdown) {
                        shutting_down.store(true, Ordering::Release);
                        let _ = tx_clone.send((connection, request));
                        // Wake the main thread out of `server.accept()`.
                        let _ = Client::connect_app_container(&wake_endpoint);
                        return;
                    }

                    if let Err(mpsc::TrySendError::Full((mut connection, _))) =
                        tx_clone.try_send((connection, request))
                    {
                        let write_deadline = deadline_handle(connection.raw_handle(), CALL_TIMEOUT);
                        let _ = connection
                            .respond(&Response::Error("core broker queue is full".into()));
                        drop(write_deadline);
                    }
                });
        }
        drop(tx);
        match worker.join() {
            Ok(result) => result,
            Err(_) => Err(io::Error::other("broker worker panicked")),
        }
    }

    /// Requests that an AppContainer must not send. Because the pipe DACL
    /// grants every AppContainer (`ALL APPLICATION PACKAGES`), any UWP app can
    /// reach the broker; keep AppContainer clients strictly read-only
    /// (conversions, metadata queries, and own-nonce `Cancel`).
    pub(crate) fn sensitive_for_app_container(request: &Request) -> bool {
        matches!(
            request,
            Request::Shutdown
                | Request::Learn { .. }
                | Request::NoteTypedWord { .. }
                | Request::ApplyOptions(_)
                | Request::ReleaseMemory
        )
    }

    struct Core {
        stdin: Arc<Mutex<File>>,
        stdout: File,
        _process: AppContainerProcess,
    }

    impl Core {
        fn request(&mut self, request: &Request) -> io::Result<Response> {
            {
                let mut stdin = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
                write_json(&mut *stdin, request)?;
            }
            read_json(&mut self.stdout)
        }
    }

    fn spawn_core() -> io::Result<Core> {
        let config = sweet_engine::paths::config_dir()
            .ok_or_else(|| io::Error::other("no config directory"))?;
        let data =
            sweet_engine::paths::data_dir().ok_or_else(|| io::Error::other("no data directory"))?;
        let dictionary = dictionary_paths()
            .into_iter()
            .find(|path| path.is_file())
            .ok_or_else(|| io::Error::other("no system.dict found"))?;
        let core = core_path()?;

        let mut read_only = vec![dictionary.clone(), data.clone()];
        if let Some(dir) = core.parent() {
            read_only.push(dir.to_path_buf());
        }
        if let Some(dir) = sweet_engine::paths::external_dict_dir()
            && dir.exists()
        {
            read_only.push(dir);
        }
        let _ = std::fs::create_dir_all(&data);
        let log_file = data.join("core-server.log");
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file);
        let mut read_write = vec![config.clone(), log_file];
        if let Some(cache) = sweet_engine::paths::zenz_cache_dir()
            && !read_write.contains(&cache)
        {
            read_write.push(cache);
        }
        let sandbox_paths = SandboxPaths {
            read_only,
            read_write,
            unix_socket: None,
            allow_unix_socket: false,
        };
        let args = [
            OsStr::new("--stdio"),
            OsStr::new("--dict"),
            dictionary.as_os_str(),
            OsStr::new("--data-dir"),
            data.as_os_str(),
            OsStr::new("--config-dir"),
            config.as_os_str(),
        ];
        let (stdin, stdout, process) =
            spawn_app_container(&core, &args, &sandbox_paths)?.into_parts();
        Ok(Core {
            stdin: Arc::new(Mutex::new(stdin)),
            stdout,
            _process: process,
        })
    }

    fn core_path() -> io::Result<PathBuf> {
        if let Some(path) = std::env::var_os("SWEET_IME_CORE_BINARY") {
            return Ok(PathBuf::from(path));
        }
        let exe = std::env::current_exe()?;
        let dir = exe
            .parent()
            .ok_or_else(|| io::Error::other("no broker directory"))?;
        let path = dir.join("sweet-core-server.exe");
        if path.is_file() {
            Ok(path)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing {}", path.display()),
            ))
        }
    }

    fn dictionary_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Ok(path) = std::env::var("SWEET_IME_DICT") {
            paths.push(PathBuf::from(path));
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            paths.push(dir.join("system.dict"));
            paths.push(dir.join("data").join("system.dict"));
        }
        if let Some(dir) = sweet_engine::paths::data_dir() {
            paths.push(dir.join("system.dict"));
        }
        if let Some(dir) = option_env!("SWEET_IME_DATADIR") {
            paths.push(PathBuf::from(dir).join("system.dict"));
        }
        paths
    }
}

#[cfg(windows)]
fn log(message: &str) {
    use std::io::Write;

    #[cfg(debug_assertions)]
    eprintln!("sweet-core-broker: {message}");
    let Some(dir) = sweet_engine::paths::data_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("core-broker.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{message}");
    }
}

#[cfg(windows)]
use win::run;

#[cfg(all(test, windows))]
mod tests {
    use super::win::sensitive_for_app_container;
    use sweet_core_ipc::{CoreOptions, Request};

    fn options() -> CoreOptions {
        CoreOptions {
            private_mode: false,
            neural: true,
            learning: true,
            english_words: true,
            english_katakana: true,
            auto_low_load: false,
        }
    }

    #[test]
    fn app_container_cannot_stop_or_teach_the_core() {
        assert!(sensitive_for_app_container(&Request::Shutdown));
        assert!(sensitive_for_app_container(&Request::Learn {
            reading: "かな".into(),
            surface: "仮名".into(),
        }));
        assert!(sensitive_for_app_container(&Request::NoteTypedWord {
            reading: "かな".into(),
            word: "仮名".into(),
        }));
        assert!(sensitive_for_app_container(&Request::ApplyOptions(
            options()
        )));
        assert!(sensitive_for_app_container(&Request::ReleaseMemory));
        assert!(!sensitive_for_app_container(&Request::Hello));
        assert!(!sensitive_for_app_container(&Request::Status));
        assert!(!sensitive_for_app_container(&Request::Convert {
            text: "kana".into(),
            boundaries: Vec::new(),
            n: 1,
        }));
        assert!(!sensitive_for_app_container(&Request::Cancel { id: 42 }));
    }

    #[test]
    fn spawns_real_core_server_in_hardened_app_container() {
        use std::ffi::OsStr;
        use std::path::PathBuf;
        use sweet_core_ipc::sandbox::{SandboxPaths, windows_app_container::spawn_app_container};
        use sweet_core_ipc::{Response, read_json, write_json};

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dict = root.join("data/system.dict");
        let server = root.join("target/debug/sweet-core-server.exe");
        if !dict.is_file() || !server.is_file() {
            return;
        }
        let temp = std::env::temp_dir().join(format!("sweet-broker-ac-e2e-{}", std::process::id()));
        let data = temp.join("data");
        let config = temp.join("config");
        let cache = data.join("cache");
        let _ = std::fs::create_dir_all(&data);
        let log_file = data.join("core-server.log");
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file);
        let sandbox_paths = SandboxPaths {
            read_only: vec![dict.clone(), server.clone(), data.clone()],
            read_write: vec![config.clone(), cache, log_file],
            unix_socket: None,
            allow_unix_socket: false,
        };
        let args = [
            OsStr::new("--stdio"),
            OsStr::new("--dict"),
            dict.as_os_str(),
            OsStr::new("--data-dir"),
            data.as_os_str(),
            OsStr::new("--config-dir"),
            config.as_os_str(),
        ];
        let mut child =
            spawn_app_container(&server, &args, &sandbox_paths).expect("spawn core in AC");
        assert_eq!(
            sweet_core_ipc::is_app_container_process(child.pid()),
            Some(true)
        );
        write_json(&mut child.stdin, &Request::Hello).unwrap();
        let hello: Response = read_json(&mut child.stdout).unwrap();
        assert!(matches!(hello, Response::Status { .. }), "got {hello:?}");

        write_json(
            &mut child.stdin,
            &Request::Convert {
                text: "かな".into(),
                boundaries: Vec::new(),
                n: 3,
            },
        )
        .unwrap();
        let conv: Response = read_json(&mut child.stdout).unwrap();
        match conv {
            Response::Conversions(items) => assert!(!items.is_empty()),
            other => panic!("expected conversions, got {other:?}"),
        }

        // One-way Cancel before ConvertBest must cancel the conversion and
        // preserve 1:1 request/response framing on stdout.
        write_json(&mut child.stdin, &Request::Cancel { id: 99 }).unwrap();
        write_json(
            &mut child.stdin,
            &Request::ConvertBest {
                text: "かな".into(),
                boundaries: Vec::new(),
                left_context: String::new(),
                cancel_id: Some(99),
            },
        )
        .unwrap();
        let cancelled: Response = read_json(&mut child.stdout).unwrap();
        match cancelled {
            Response::Conversions(items) => assert!(items.is_empty()),
            other => panic!("expected empty cancelled conversions, got {other:?}"),
        }

        // Verify DPAPI-protected learning history persists from inside the
        // hardened AppContainer.
        write_json(
            &mut child.stdin,
            &Request::Learn {
                reading: "かな".into(),
                surface: "仮名".into(),
            },
        )
        .unwrap();
        let learned: Response = read_json(&mut child.stdout).unwrap();
        assert!(matches!(learned, Response::Ok), "got {learned:?}");
        let history_bytes =
            std::fs::read(config.join("history.tsv")).expect("history.tsv not written in AC");
        assert!(
            sweet_engine::user_file::is_encrypted_bytes(&history_bytes),
            "AppContainer history.tsv must be DPAPI-encrypted"
        );

        write_json(&mut child.stdin, &Request::Shutdown).unwrap();
        let _: Response = read_json(&mut child.stdout).unwrap();
        drop(child);
        let _ = std::fs::remove_dir_all(&temp);
    }
}
