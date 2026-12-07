//! The v2.0.0 out-of-process core: dictionary, user data and zenz live here,
//! so the TSF client only sends requests and renders the results.
//!
//! `sweet-core-server --serve` binds the per-user local socket described in
//! `sweet-core-ipc` and handles one request per connection.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;

use sweet_core_ipc::{Request, Response, Server};
use sweet_engine::{Converter, ConverterApi, Dictionary, Options, paths};

fn main() {
    if std::env::args().any(|arg| arg == "--version") {
        println!("sweet-core-server {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let converter = match load_converter() {
        Ok(converter) => Arc::new(converter),
        Err(error) => {
            eprintln!("sweet-core-server: {error}");
            std::process::exit(1);
        }
    };

    let server = match Server::bind() {
        Ok(server) => server,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return,
        Err(error) => {
            eprintln!("sweet-core-server: cannot bind: {error}");
            std::process::exit(1);
        }
    };

    loop {
        let mut connection = match server.accept() {
            Ok(connection) => connection,
            Err(_) => continue,
        };
        let Ok(request) = connection.receive() else {
            continue;
        };
        let shutdown = matches!(request, Request::Shutdown);
        let response =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(&converter, request)))
                .unwrap_or_else(|_| {
                    Response::Error("the core failed while handling the request".into())
                });
        let _ = connection.respond(&response);
        if shutdown {
            break;
        }
    }
}

fn load_converter() -> Result<Converter, String> {
    let dictionary = dictionary_paths()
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

fn dictionary_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(path) = std::env::var("SWEET_IME_DICT") {
        paths.push(PathBuf::from(path));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.to_path_buf()))
    {
        paths.push(dir.join("system.dict"));
        paths.push(dir.join("data").join("system.dict"));
    }
    if let Some(dir) = paths::data_dir() {
        paths.push(dir.join("system.dict"));
    }
    if let Some(dir) = option_env!("SWEET_IME_DATADIR") {
        paths.push(PathBuf::from(dir).join("system.dict"));
    }
    paths
}

fn load_zenz() -> Option<sweet_zenz::ZenzReranker> {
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
    }
    let cache = paths::zenz_cache_dir();
    paths.into_iter().find_map(|path| {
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
