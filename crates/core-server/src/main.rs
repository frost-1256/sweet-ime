//! The v2.0.0 out-of-process core: dictionary, user data and zenz live here,
//! so the TSF client only sends requests and renders the results.
//!
//! `sweet-core-server --serve` binds the per-user local socket described in
//! `sweet-core-ipc`. `--stdio` is the maximally isolated mode: on Windows the
//! broker launches this process in an AppContainer, and on Linux/macOS the
//! frontend spawns it over a private `socketpair` with all network/socket
//! syscalls denied.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sweet_core_ipc::sandbox::{self, SandboxPaths};

use sweet_core_ipc::{
    CALL_TIMEOUT, Client, Endpoint, READ_TIMEOUT, Request, Response, Server, deadline_after,
    default_token, read_endpoint, read_json, write_json,
};
use sweet_engine::{Converter, ConverterApi, Dictionary, Options, paths};

fn main() {
    let mut stdio = false;
    let mut shutdown = false;
    let mut dict = None;
    let mut data_dir = None;
    let mut config_dir = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" => {
                println!("sweet-core-server {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--stdio" => stdio = true,
            "--shutdown" => shutdown = true,
            "--dict" => dict = args.next().map(PathBuf::from),
            "--data-dir" => data_dir = args.next().map(PathBuf::from),
            "--config-dir" => config_dir = args.next().map(PathBuf::from),
            "--serve" => {}
            other => {
                log(&format!("unknown argument {other}"));
                std::process::exit(2);
            }
        }
    }
    if let Some(path) = config_dir {
        paths::set_config_dir_override(path);
    }
    if let Some(path) = data_dir {
        paths::set_data_dir_override(path);
    }
    if shutdown {
        std::process::exit(shutdown_running());
    }

    if stdio {
        sweet_engine::user_file::warm_key_store();
        let sb = sandbox::apply(&collect_sandbox_paths(dict.as_ref(), None, false));
        log_start("stdio");
        log(&format!("sandbox {}", sb.summary()));
        serve_stdio(&load_or_exit(dict));
        return;
    }
    // Take the per-user lock before loading the dictionary and model: a
    // duplicate start (login task and a TSF racing) must fail cheaply.
    let server = match Server::bind() {
        Ok(server) => server,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return,
        Err(error) => {
            log(&format!(
                "cannot bind: {:?} (os error {:?})",
                error.kind(),
                error.raw_os_error()
            ));
            std::process::exit(1);
        }
    };
    sweet_engine::user_file::warm_key_store();
    let sb = sandbox::apply(&collect_sandbox_paths(
        dict.as_ref(),
        server.socket_path(),
        true,
    ));
    log_start("pipe");
    log(&format!("sandbox {}", sb.summary()));
    serve_pipe(server, &load_or_exit(dict));
}

fn collect_sandbox_paths(
    dict: Option<&PathBuf>,
    unix_socket: Option<PathBuf>,
    allow_unix_socket: bool,
) -> SandboxPaths {
    let mut read_only = Vec::new();
    let mut read_write = Vec::new();
    let push_unique = |list: &mut Vec<PathBuf>, path: PathBuf| {
        if !list.iter().any(|p| p == &path) {
            list.push(path);
        }
    };

    if let Some(dir) = paths::data_dir() {
        let _ = std::fs::create_dir_all(&dir);
        push_unique(&mut read_write, dir);
    }
    if let Some(dir) = paths::config_dir() {
        // Learning history (`history.tsv`) is saved inside `config_dir`.
        let _ = std::fs::create_dir_all(&dir);
        push_unique(&mut read_write, dir);
    }
    if let Some(dir) = paths::zenz_cache_dir() {
        let _ = std::fs::create_dir_all(&dir);
        push_unique(&mut read_write, dir);
    }
    if let Some(dir) = paths::external_dict_dir() {
        push_unique(&mut read_only, dir);
    }
    for path in dictionary_paths(dict.cloned()) {
        if path.exists() {
            if let Some(parent) = path.parent() {
                push_unique(&mut read_only, parent.to_path_buf());
            }
            push_unique(&mut read_only, path);
        }
    }
    for path in zenz_paths() {
        if path.exists() {
            if let Some(parent) = path.parent() {
                push_unique(&mut read_only, parent.to_path_buf());
            }
            push_unique(&mut read_only, path);
        }
    }

    SandboxPaths {
        read_only,
        read_write,
        unix_socket,
        allow_unix_socket,
    }
}

fn log_start(mode: &str) {
    log(&format!(
        "start version={} pid={} mode={mode}",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    ));
}

fn load_or_exit(dict: Option<PathBuf>) -> Arc<Converter> {
    match load_converter(dict) {
        Ok(converter) => Arc::new(converter),
        Err(error) => {
            log(&format!("error: {error}"));
            std::process::exit(1);
        }
    }
}

/// Asks the running server to exit and waits for its pipe to disappear.
/// Installers use this before replacing files, so the new core takes over
/// without waiting for sign-out.
fn shutdown_running() -> i32 {
    let endpoint = read_endpoint().or_else(|_| {
        let token =
            default_token().ok_or_else(|| std::io::Error::other("no core endpoint found"))?;
        Ok::<Endpoint, std::io::Error>(Endpoint {
            token,
            server: std::env::current_exe()?,
        })
    });
    let Ok(endpoint) = endpoint else {
        log("shutdown: no endpoint");
        return 0;
    };
    let Ok(mut client) = Client::connect(&endpoint) else {
        log("shutdown: not running");
        return 0;
    };
    let _ = client.call(&Request::Shutdown);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if Client::connect(&endpoint).is_err() {
            log("shutdown: stopped");
            return 0;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    log("shutdown: still running");
    1
}

/// The release build has no console, so startup failures go to the user data
/// folder where the settings app can point at them.
fn log(message: &str) {
    #[cfg(debug_assertions)]
    eprintln!("sweet-core-server: {message}");
    let Some(dir) = paths::data_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("core-server.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 512 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    // Windows PowerShell 5.1 reads BOM-less UTF-8 as ANSI, which turns the
    // localized Windows error text into mojibake.
    if file.metadata().is_ok_and(|m| m.len() == 0) {
        let _ = file.write_all(&[0xef, 0xbb, 0xbf]);
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let _ = writeln!(file, "{secs} {message}");
}

/// Windows named pipes use overlapped I/O, so the handle deadline is the one
/// that can cancel a read or write. Other platforms keep the no-op guard.
#[cfg(windows)]
fn pipe_deadline(
    connection: &sweet_core_ipc::Connection,
    timeout: Duration,
) -> sweet_core_ipc::Deadline {
    sweet_core_ipc::deadline_handle(connection.raw_handle(), timeout)
}

#[cfg(not(windows))]
fn pipe_deadline(_: &sweet_core_ipc::Connection, timeout: Duration) -> sweet_core_ipc::Deadline {
    deadline_after(timeout)
}

fn serve_pipe(server: Server, converter: &Arc<Converter>) {
    loop {
        let mut connection = match server.accept() {
            Ok(connection) => connection,
            Err(_) => continue,
        };
        let read_deadline = pipe_deadline(&connection, READ_TIMEOUT);
        let request = match connection.receive() {
            Ok(request) => request,
            Err(_) => continue,
        };
        drop(read_deadline);
        let shutdown = matches!(request, Request::Shutdown);
        let response = handle_guarded(converter, request);
        let write_deadline = pipe_deadline(&connection, CALL_TIMEOUT);
        let _ = connection.respond(&response);
        drop(write_deadline);
        if shutdown {
            log("shutdown by client");
            break;
        }
    }
}

fn serve_stdio(converter: &Arc<Converter>) {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    loop {
        // The broker owns the other end and may be idle between keystrokes;
        // a read deadline here would shut down an idle core.
        let request: Request = match read_json(&mut input) {
            Ok(request) => request,
            Err(_) => {
                log("stdio closed");
                return;
            }
        };
        let shutdown = matches!(request, Request::Shutdown);
        let response = handle_guarded(converter, request);
        let write_deadline = deadline_after(CALL_TIMEOUT);
        let written = write_json(&mut output, &response);
        drop(write_deadline);
        if written.is_err() || shutdown {
            log("stdio shutdown");
            return;
        }
    }
}

fn handle_guarded(converter: &Arc<Converter>, request: Request) -> Response {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(converter, request)))
        .unwrap_or_else(|_| Response::Error("the core failed while handling the request".into()))
}

fn load_converter(dict: Option<PathBuf>) -> Result<Converter, String> {
    let dictionary = dictionary_paths(dict)
        .into_iter()
        .find_map(|path| Dictionary::open(&path).ok())
        .ok_or_else(|| "no system.dict found".to_string())?;
    let converter = paths::with_user_data(Converter::new(dictionary));
    let converter = match load_zenz() {
        Some(reranker) => converter.with_reranker(Box::new(reranker)),
        None => converter,
    };
    converter.apply_options(&paths::load_options());
    Ok(converter)
}

fn dictionary_paths(explicit: Option<PathBuf>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(path) = explicit {
        paths.push(path);
    }
    if let Ok(path) = std::env::var("SWEET_IME_DICT") {
        paths.push(PathBuf::from(path));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.to_path_buf()))
    {
        paths.push(dir.join("system.dict"));
        paths.push(dir.join("data").join("system.dict"));
        // macOS app bundle: Sweet IME.app/Contents/MacOS/sweet-core-server -> ../Resources/system.dict
        if let Some(contents) = dir.parent() {
            paths.push(contents.join("Resources").join("system.dict"));
            // Standard Unix prefix: <prefix>/bin/sweet-core-server -> <prefix>/share/sweet-ime/system.dict
            paths.push(contents.join("share").join("sweet-ime").join("system.dict"));
        }
    }
    if let Some(dir) = paths::data_dir() {
        paths.push(dir.join("system.dict"));
    }
    if let Some(dir) = option_env!("SWEET_IME_DATADIR") {
        paths.push(PathBuf::from(dir).join("system.dict"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dirs =
            std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        for d in dirs.split(':').filter(|d| !d.is_empty()) {
            paths.push(PathBuf::from(d).join("sweet-ime").join("system.dict"));
        }
    }
    paths
}

fn zenz_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(path) = std::env::var("SWEET_IME_ZENZ") {
        paths.push(PathBuf::from(path));
    }
    if let Some(path) = paths::zenz_file() {
        paths.push(path);
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.to_path_buf()))
    {
        paths.push(dir.join("zenz.swz"));
        paths.push(dir.join("data").join("zenz.swz"));
        if let Some(contents) = dir.parent() {
            paths.push(contents.join("Resources").join("zenz.swz"));
        }
    }
    paths
}

fn load_zenz() -> Option<sweet_zenz::ZenzReranker> {
    let cache = paths::zenz_cache_dir();
    zenz_paths().into_iter().find_map(|path| {
        if sweet_engine::trust::verify_sidecar(&path).is_err() {
            return None;
        }
        match &cache {
            Some(cache) => sweet_zenz::Zenz::load_cached(&path, cache).ok(),
            None => sweet_zenz::Zenz::load(&path).ok(),
        }
        .map(sweet_zenz::ZenzReranker::new)
    })
}

fn handle(converter: &Arc<Converter>, request: Request) -> Response {
    match request {
        Request::Hello | Request::Status => Response::Status {
            reranker: converter.has_reranker(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
        Request::Convert {
            text,
            boundaries,
            n,
        } => Response::Conversions(converter.convert(&text, &boundaries, n)),
        Request::ConvertBest {
            text,
            boundaries,
            left_context,
        } => Response::Conversions(converter.convert_best(&text, &boundaries, &left_context)),
        Request::Bunsetsu { conversion } => Response::Segments(converter.bunsetsu(&conversion)),
        Request::SegmentCandidates { reading, n } => {
            Response::Strings(converter.segment_candidates(&reading, n))
        }
        Request::AppendExactCandidates {
            reading,
            mut candidates,
        } => {
            converter.append_exact_candidates(&reading, &mut candidates);
            Response::Strings(candidates)
        }
        Request::ConvertWithSpans {
            text,
            min_step_cost,
        } => {
            let (conversion, spans) = converter.convert_with_suspicious_spans(&text, min_step_cost);
            Response::ConversionWithSpans(conversion, spans)
        }
        Request::PredictWithConversion {
            text,
            n,
            best,
            min_tail_chars,
        } => Response::Strings(converter.predict_with_conversion(
            &text,
            n,
            best.as_ref(),
            min_tail_chars,
        )),
        Request::Abbreviations { reading } => Response::Strings(converter.abbreviations(&reading)),
        Request::EnglishWordsEnabled => Response::Bool(converter.english_words_enabled()),
        Request::LoanwordFor { word } => Response::OptionalString(converter.loanword_for(&word)),
        Request::NoteTypedWord { reading, word } => {
            converter.note_typed_word(&reading, &word);
            Response::Ok
        }
        Request::TypoCosts { readings } => Response::Costs(converter.typo_costs(&readings)),
        Request::SuspiciousKanaSpans {
            text,
            min_step_cost,
        } => Response::Spans(converter.suspicious_kana_spans(&text, min_step_cost)),
        Request::Learn { reading, surface } => {
            converter.learn(&reading, &surface);
            Response::Ok
        }
        Request::ApplyOptions(options) => {
            let mut engine_options = Options::default();
            options.apply_to(&mut engine_options);
            converter.apply_options(&engine_options);
            Response::Ok
        }
        Request::ReleaseMemory => {
            converter.release_memory();
            Response::Ok
        }
        Request::Shutdown => Response::Ok,
    }
}
