//! The WAI version of the v2.0.0 core: a medium-IL broker owns the named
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
    use std::io;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use sweet_core_ipc::sandbox::{
        SandboxPaths,
        windows_app_container::{AppContainerChild, spawn_app_container},
    };
    use sweet_core_ipc::{
        CALL_TIMEOUT, READ_TIMEOUT, Request, Response, Server, deadline_after, deadline_handle,
        is_app_container_process, read_json, write_json,
    };

    pub fn run() -> io::Result<()> {
        let server = match Server::bind_for_app_container() {
            Ok(server) => server,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            Err(error) => return Err(error),
        };
        let core = Mutex::new(spawn_core()?);
        loop {
            let mut connection = match server.accept() {
                Ok(connection) => connection,
                Err(_) => continue,
            };
            // A client that connects and sends nothing must not hold the
            // broker. The guard cancels this thread's blocking read.
            let read_deadline = deadline_handle(connection.raw_handle(), READ_TIMEOUT);
            let request = match connection.receive() {
                Ok(request) => request,
                Err(error) => {
                    crate::log(&format!("WAI client read: {error}"));
                    continue;
                }
            };
            drop(read_deadline);

            // The pipe DACL grants every AppContainer. The TSF runs inside
            // the host app, so an AppContainer cannot prove that it is the
            // TSF; keep the dangerous requests away from that boundary.
            let app_container = connection
                .peer_pid()
                .and_then(is_app_container_process)
                .unwrap_or(false);
            if app_container && sensitive_for_app_container(&request) {
                let write_deadline = deadline_handle(connection.raw_handle(), CALL_TIMEOUT);
                let _ = connection.respond(&Response::Error(
                    "this request is not permitted for an AppContainer client".into(),
                ));
                drop(write_deadline);
                crate::log("WAI client: rejected a sensitive request from an AppContainer");
                continue;
            }

            let shutdown = matches!(request, Request::Shutdown);
            let core_deadline = deadline_after(CALL_TIMEOUT);
            let mut replace_core = false;
            let response = {
                let mut core = core.lock().unwrap_or_else(|e| e.into_inner());
                match core.request(&request) {
                    Ok(response) => response,
                    Err(error) if core_deadline.expired() => {
                        replace_core = true;
                        Response::Error(format!("WAI core timed out: {error}"))
                    }
                    Err(error) => Response::Error(format!("WAI core: {error}")),
                }
            };
            drop(core_deadline);
            let write_deadline = deadline_handle(connection.raw_handle(), CALL_TIMEOUT);
            let _ = connection.respond(&response);
            drop(write_deadline);
            if replace_core {
                crate::log("WAI core timed out; restarting it");
                let mut core = core.lock().unwrap_or_else(|e| e.into_inner());
                *core = spawn_core()?;
            }
            if shutdown {
                return Ok(());
            }
        }
    }

    /// Requests that an AppContainer must not send. The TSF also sends
    /// `Learn`; UWP learning is disabled by this policy. `ApplyOptions` stays
    /// allowed so UWP settings still reach the core; it can only change
    /// conversion options, not stop the core or write learning data.
    pub(crate) fn sensitive_for_app_container(request: &Request) -> bool {
        matches!(request, Request::Shutdown | Request::Learn { .. })
    }

    struct Core {
        child: AppContainerChild,
    }

    impl Core {
        fn request(&mut self, request: &Request) -> io::Result<Response> {
            write_json(&mut self.child.stdin, request)?;
            read_json(&mut self.child.stdout)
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

        let mut read_only = vec![dictionary.clone()];
        if let Some(dir) = core.parent() {
            read_only.push(dir.to_path_buf());
        }
        if let Some(dir) = sweet_engine::paths::external_dict_dir()
            && dir.exists()
        {
            read_only.push(dir);
        }
        let mut read_write = vec![config.clone(), data.clone()];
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
        let child = spawn_app_container(&core, &args, &sandbox_paths)?;
        Ok(Core { child })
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
        assert!(!sensitive_for_app_container(&Request::ApplyOptions(
            options()
        )));
        assert!(!sensitive_for_app_container(&Request::Hello));
        assert!(!sensitive_for_app_container(&Request::Status));
        assert!(!sensitive_for_app_container(&Request::Convert {
            text: "kana".into(),
            boundaries: Vec::new(),
            n: 1,
        }));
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
        let sandbox_paths = SandboxPaths {
            read_only: vec![dict.clone(), server.clone()],
            read_write: vec![data.clone(), config.clone()],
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

        write_json(&mut child.stdin, &Request::Shutdown).unwrap();
        let _: Response = read_json(&mut child.stdout).unwrap();
        drop(child);
        let _ = std::fs::remove_dir_all(&temp);
    }
}
