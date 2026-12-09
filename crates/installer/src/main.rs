//! Sweet IME setup: a graphical installer and uninstaller.
//!
//!   sweet-setup                     install the bundled files (elevates)
//!   sweet-setup --uninstall         uninstall (elevates)
//!   sweet-setup --update            update an existing install without
//!                                   asking (started by the settings app)
//!   sweet-setup --bundle <dir> <out.exe>
//!                                   build a setup exe carrying <dir>
//!   sweet-setup --verify            list the bundled files
//!   sweet-setup --preview [--uninstall]
//!                                   show the UI only (no elevation, no changes)
//!
//! Unattended installs (winget and other package managers):
//!
//!   --silent                        no window
//!   --passive                       show progress, start and close by itself
//!   --log <path>                    append a text log to <path>
//!   --no-keyboard                   don't add Sweet IME to the keyboard list
//!   --no-shortcut                   don't add the Start menu shortcut
//!   --model                         also download the AI conversion model
//!   --remove-data                   with --uninstall: also remove the
//!                                   learning data, settings and model
//!
//! An unattended install over an existing one keeps its choices, like
//! `--update`. The exit code is 0 on success, 1 when a step failed and 1223
//! when the user cancelled or declined the administrator prompt. Without
//! administrator rights the setup restarts itself elevated, waits for that
//! run, and returns its exit code.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cli;
mod ops;
mod payload;
mod workflow;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{Receiver, channel};

use eframe::egui::{self, Color32, RichText, Vec2};
use sweet_ui::eframe;
use sweet_ui::{card, card_frame, toggle};

use cli::{EXIT_CANCELLED, EXIT_FAILED, EXIT_OK, Options, Ui};
use workflow::{
    INSTALL_STEPS, InstallOptions, Log, Msg, Reporter, StepState, UNINSTALL_STEPS, run_install,
    run_uninstall,
};

fn signal_ready_event(args: &[String]) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    use windows::core::HSTRING;

    let cli = Options::parse(args);
    let Some(name) = cli.ready_event else {
        return;
    };
    if let Ok(handle) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(name)) } {
        unsafe {
            let _ = SetEvent(handle);
            let _ = CloseHandle(handle);
        }
    }
}

fn main() {
    // Restrict DLL loading to System32 so downloaded installers in
    // user-writable folders cannot load untrusted sibling DLLs.
    unsafe {
        let _ = windows::Win32::System::LibraryLoader::SetDefaultDllDirectories(
            windows::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
    }
    // Read the payload through a handle opened before anything else: a
    // process that can write this folder must not be able to swap the file
    // between verification and an elevated run's payload read.
    if let Err(e) = payload::lock_self() {
        eprintln!("cannot open this program: {e}");
        std::process::exit(1);
    }
    let args: Vec<String> = std::env::args().collect();
    // The settings app passes the hash from the signed release manifest, so
    // the elevated run installs exactly the file it verified, even if another
    // process still holds a write handle on it.
    let expected = match args
        .iter()
        .position(|a| a.eq_ignore_ascii_case("--expected-sha256"))
    {
        Some(i) => match args.get(i + 1) {
            Some(value) => Some(value.as_str()),
            None => {
                eprintln!("--expected-sha256 needs a value");
                std::process::exit(2);
            }
        },
        None => None,
    };
    if let Err(e) = payload::verify(expected) {
        eprintln!("installer verification failed: {e}");
        std::process::exit(1);
    }
    signal_ready_event(&args[1..]);
    if args.get(1).map(String::as_str) == Some("--bundle") {
        let (Some(dir), Some(out)) = (args.get(2), args.get(3)) else {
            eprintln!("usage: sweet-setup --bundle <dir> <out.exe>");
            std::process::exit(2);
        };
        match payload::bundle(dir.as_ref(), out.as_ref()) {
            Ok(()) => println!("wrote {out}"),
            Err(e) => {
                eprintln!("bundle failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.get(1).map(String::as_str) == Some("--verify") {
        // Decompress the payload and list it (for build checks).
        match payload::read() {
            Ok(files) => {
                for f in &files {
                    println!("{}	{}", f.name, f.data.len());
                }
            }
            Err(e) => {
                eprintln!("verify failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    std::process::exit(run(&args[1..]));
}

fn relaunch_args(args: &[String], cli: &Options) -> Vec<String> {
    let mut out = cli::elevated_args(args);
    if cli.ui != Ui::Interactive {
        out.retain(|a| {
            !a.eq_ignore_ascii_case("--model") && !a.eq_ignore_ascii_case("--remove-data")
        });
    }
    out
}

/// Runs the installer or uninstaller and returns the process exit code.
fn run(args: &[String]) -> i32 {
    let cli = Options::parse(args);
    let is_elevated = ops::is_elevated();
    let log = cli
        .log
        .as_deref()
        .and_then(|p| Log::create(p, is_elevated).ok().map(Arc::new));
    if let Some(log) = &log {
        log.line(&format!(
            "Sweet IME {} setup: {}",
            env!("CARGO_PKG_VERSION"),
            cli::command_line(args)
        ));
    }
    // --preview: show the UI without elevating or changing anything.
    if !cli.preview && !is_elevated {
        let target = ops::target_dir();
        if !cli.uninstall {
            ops::stop_core_graceful(&target);
        }
        // The elevated run drops `--log` and `--ready-event`; this unelevated
        // parent keeps the log and runs per-user steps after elevation finishes.
        let child_args = relaunch_args(args, &cli);
        let code = relaunch_elevated(&child_args, log.as_deref());
        if code == EXIT_OK {
            if !cli.uninstall {
                if cli.ui != Ui::Interactive && cli.model {
                    let r = ops::download_model(&target, workflow::ZENZ_MODEL, |l| {
                        if let Some(log) = &log {
                            log.line(&format!("  {l}"));
                        }
                    });
                    if let Err(e) = r {
                        if let Some(log) = &log {
                            log.line(&format!("[result] error: {e}"));
                        }
                        ops::start_core(&target);
                        return EXIT_FAILED;
                    }
                }
                // Start the new core from this unelevated process: the broker and
                // server must not inherit administrator rights. This also makes
                // UWP work immediately after an update, not only after sign-in.
                ops::start_core(&target);
            } else if cli.ui != Ui::Interactive
                && cli.remove_data
                && let Err(e) = ops::remove_user_data()
            {
                if let Some(log) = &log {
                    log.line(&format!("[result] error: {e}"));
                }
                return EXIT_FAILED;
            }
        }
        return code;
    }
    // Don't keep the install directory (or user-writable %TEMP%) busy.
    let _ = std::env::set_current_dir(ops::system_dir("System32"));
    if cli.ui == Ui::Silent && !cli.preview {
        return run_silent(&cli, log);
    }
    // A preview changes nothing, so closing it is not a cancel.
    let exit = Arc::new(AtomicI32::new(if cli.preview {
        EXIT_OK
    } else {
        EXIT_CANCELLED
    }));
    let title = if cli.uninstall {
        "Sweet IME のアンインストール"
    } else {
        "Sweet IME のセットアップ"
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_icon(sweet_ui::app_icon())
            .with_inner_size([640.0, 600.0])
            .with_resizable(false)
            .with_maximize_button(false),
        ..Default::default()
    };
    let setup = Setup::new(&cli, log.clone(), exit.clone());
    let shown = eframe::run_native(
        title,
        options,
        Box::new(move |cc| {
            sweet_ui::setup(&cc.egui_ctx);
            Ok(Box::new(setup))
        }),
    );
    let code = exit.load(Ordering::SeqCst);
    // --passive must not fail just because no window can be shown.
    if shown.is_err() && cli.ui == Ui::Passive && !cli.preview && code == EXIT_CANCELLED {
        return run_silent(&cli, log);
    }
    code
}

/// Install choices for an unattended run (and the defaults of the window).
/// An update keeps the existing choices: the keyboard list is already set up
/// and the shortcut stays as it is.
fn install_options(cli: &Options, upgrade: bool, unattended: bool) -> InstallOptions {
    let keep = upgrade && unattended;
    InstallOptions {
        keyboard: !cli.no_keyboard && !keep,
        shortcut: !cli.no_shortcut && (!keep || ops::has_shortcut()),
        model: cli.model,
    }
}

fn exit_code(r: &Result<bool, String>) -> i32 {
    // Ok(false): files in use go at the next restart, which is still a
    // finished uninstall.
    if r.is_ok() { EXIT_OK } else { EXIT_FAILED }
}

/// Runs without a window (`--silent`).
fn run_silent(cli: &Options, log: Option<Arc<Log>>) -> i32 {
    let target = ops::target_dir();
    let (tx, rx) = channel();
    if cli.uninstall {
        let r = Reporter {
            tx,
            ctx: None,
            log,
            labels: UNINSTALL_STEPS,
        };
        run_uninstall(&target, cli.remove_data, &r);
    } else {
        if !payload::has_payload() {
            if let Some(log) = &log {
                log.line("[result] error: this program carries no files to install");
            }
            return EXIT_FAILED;
        }
        let opts = install_options(cli, ops::is_installed(), true);
        let r = Reporter {
            tx,
            ctx: None,
            log,
            labels: INSTALL_STEPS,
        };
        run_install(&target, opts, &r);
    }
    rx.try_iter()
        .find_map(|m| match m {
            Msg::Finished(r) => Some(exit_code(&r)),
            _ => None,
        })
        .unwrap_or(EXIT_FAILED)
}

/// Restarts this exe with administrator rights (UAC prompt), waits for it
/// and returns its exit code, so whoever started the setup (winget, the
/// settings app) sees when it finishes and how.
fn relaunch_elevated(args: &[String], log: Option<&Log>) -> i32 {
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, PCWSTR, w};
    let note = |text: &str| {
        if let Some(log) = log {
            log.line(text);
        }
    };
    note("[elevate] restarting with administrator rights");
    let Ok(exe) = payload::locked_self_path() else {
        note("[result] error: cannot find this program");
        return EXIT_FAILED;
    };
    let file = HSTRING::from(exe.as_os_str());
    // The elevated run must not follow a log path chosen before the prompt:
    // a low-privileged process could have put a link or a startup script
    // there. The unelevated process keeps its own log.
    let params = HSTRING::from(cli::command_line(&cli::elevated_args(args)));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        return if e.code() == ERROR_CANCELLED.to_hresult() {
            note("[result] cancelled: the administrator prompt was declined");
            EXIT_CANCELLED
        } else {
            note(&format!(
                "[result] error: cannot restart with administrator rights: {e}"
            ));
            EXIT_FAILED
        };
    }
    if info.hProcess.is_invalid() {
        note("[result] error: the elevated run did not start");
        return EXIT_FAILED;
    }
    let mut code = EXIT_FAILED as u32;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        if GetExitCodeProcess(info.hProcess, &mut code).is_err() {
            code = EXIT_FAILED as u32;
        }
        let _ = CloseHandle(info.hProcess);
    }
    note(&format!(
        "[elevate] the elevated run exited with {}",
        code as i32
    ));
    code as i32
}

enum Page {
    Welcome,
    Progress,
    Finished(Result<bool, String>),
}

struct Setup {
    uninstall: bool,
    upgrade: bool,
    target: PathBuf,
    page: Page,
    // Install options.
    add_keyboard: bool,
    shortcut: bool,
    model: bool,
    // Uninstall option.
    remove_data: bool,
    steps: Vec<(&'static str, StepState)>,
    detail: String,
    rx: Option<Receiver<Msg>>,
    preview: bool,
    /// Start right away (update from the settings app, `--passive`).
    auto_start: bool,
    /// Close the window when done (`--passive`).
    auto_close: bool,
    log: Option<Arc<Log>>,
    /// The process exit code, read after the window closes.
    exit: Arc<AtomicI32>,
}

impl Setup {
    fn new(cli: &Options, log: Option<Arc<Log>>, exit: Arc<AtomicI32>) -> Self {
        let upgrade = ops::is_installed();
        // An update from the settings app or a --passive run goes ahead
        // without asking.
        let unattended = (cli.update && upgrade) || cli.ui != Ui::Interactive;
        let opts = install_options(cli, upgrade, unattended);
        Self {
            uninstall: cli.uninstall,
            upgrade,
            target: ops::target_dir(),
            page: Page::Welcome,
            add_keyboard: opts.keyboard,
            shortcut: opts.shortcut,
            model: opts.model,
            remove_data: cli.remove_data,
            steps: Vec::new(),
            detail: String::new(),
            rx: None,
            preview: cli.preview,
            auto_start: unattended,
            auto_close: cli.ui != Ui::Interactive,
            log,
            exit,
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        if self.preview {
            // Sample progress screen, every icon state.
            use StepState::*;
            self.steps = [Done, Done, Failed, Skipped, Running, Pending]
                .into_iter()
                .zip(["完了", "完了", "失敗", "スキップ", "実行中", "待機中"])
                .map(|(st, l)| (l, st))
                .collect();
            self.detail = "プレビュー(何も変更していません)".into();
            self.page = Page::Progress;
            return;
        }
        // Closing the window from here on is not a cancel.
        self.exit.store(EXIT_FAILED, Ordering::SeqCst);
        let (tx, rx) = channel();
        self.rx = Some(rx);
        self.page = Page::Progress;
        let target = self.target.clone();
        let ctx = Some(ctx.clone());
        let log = self.log.clone();
        let labels = if self.uninstall {
            UNINSTALL_STEPS
        } else {
            INSTALL_STEPS
        };
        self.steps = labels.iter().map(|&l| (l, StepState::Pending)).collect();
        let r = Reporter {
            tx,
            ctx,
            log,
            labels,
        };
        if self.uninstall {
            let remove_data = self.remove_data;
            std::thread::spawn(move || run_uninstall(&target, remove_data, &r));
        } else {
            let opts = InstallOptions {
                keyboard: self.add_keyboard,
                shortcut: self.shortcut,
                model: self.model,
            };
            std::thread::spawn(move || run_install(&target, opts, &r));
        }
    }
}

fn step_row(ui: &mut egui::Ui, label: &str, state: StepState) {
    ui.horizontal(|ui| {
        ui.add_space(sweet_ui::metrics::XS);
        // Icons are painted: the UI font (Yu Gothic) has no check-mark glyphs.
        let (rect, _) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), egui::Sense::hover());
        if state == StepState::Running {
            egui::Spinner::new()
                .size(16.0)
                .paint_at(ui, rect.shrink(3.0));
        } else {
            paint_step_icon(ui.painter(), rect, state, ui.visuals());
        }
        let text = RichText::new(label);
        ui.label(
            if matches!(state, StepState::Pending | StepState::Skipped) {
                text.weak()
            } else {
                text
            },
        );
    });
}

fn paint_step_icon(p: &egui::Painter, rect: egui::Rect, state: StepState, v: &egui::Visuals) {
    use egui::{Stroke, pos2};
    let c = rect.center();
    let r = 8.0;
    let at = |x: f32, y: f32| pos2(c.x + x, c.y + y);
    match state {
        StepState::Pending => {
            p.circle_stroke(c, r - 1.0, Stroke::new(1.5, v.weak_text_color()));
        }
        StepState::Skipped => {
            p.circle_stroke(c, r - 1.0, Stroke::new(1.5, v.weak_text_color()));
            p.line_segment(
                [at(-3.5, 0.0), at(3.5, 0.0)],
                Stroke::new(1.5, v.weak_text_color()),
            );
        }
        StepState::Done => {
            p.circle_filled(c, r, Color32::from_rgb(16, 150, 80));
            let s = Stroke::new(2.0, Color32::WHITE);
            p.line_segment([at(-4.0, 0.2), at(-1.2, 3.0)], s);
            p.line_segment([at(-1.2, 3.0), at(4.2, -2.8)], s);
        }
        StepState::Failed => {
            p.circle_filled(c, r, v.error_fg_color);
            let s = Stroke::new(2.0, Color32::WHITE);
            p.line_segment([at(-3.0, -3.0), at(3.0, 3.0)], s);
            p.line_segment([at(-3.0, 3.0), at(3.0, -3.0)], s);
        }
        StepState::Running => {}
    }
}

impl eframe::App for Setup {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(rx) = &self.rx {
            while let Ok(m) = rx.try_recv() {
                match m {
                    Msg::Step(i, s) => {
                        if let Some(step) = self.steps.get_mut(i) {
                            step.1 = s;
                        }
                    }
                    Msg::Detail(d) => self.detail = d,
                    Msg::Finished(r) => {
                        self.exit.store(exit_code(&r), Ordering::SeqCst);
                        if self.auto_close {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        self.page = Page::Finished(r);
                    }
                }
            }
        }
        let ctx = ui.ctx().clone();
        if self.auto_start {
            self.auto_start = false;
            self.start(&ctx);
        }
        egui::Panel::bottom("buttons")
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.add_space(sweet_ui::metrics::M);
                let row = Vec2::new(ui.available_width(), 36.0);
                ui.allocate_ui_with_layout(
                    row,
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        ui.add_space(sweet_ui::metrics::S);
                        match &self.page {
                            Page::Welcome => {
                                let label = match (self.uninstall, self.upgrade) {
                                    (true, _) => "アンインストール",
                                    (false, true) => "更新",
                                    (false, false) => "インストール",
                                };
                                if ui.add(sweet_ui::primary_button(ui, label)).clicked() {
                                    self.start(&ctx);
                                }
                                if ui
                                    .add(
                                        egui::Button::new("キャンセル")
                                            .min_size(Vec2::new(100.0, 34.0)),
                                    )
                                    .clicked()
                                {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                            }
                            Page::Progress => {
                                ui.add_enabled(
                                    false,
                                    egui::Button::new("お待ちください…")
                                        .min_size(Vec2::new(120.0, 34.0)),
                                );
                            }
                            Page::Finished(r) => {
                                if ui.add(sweet_ui::primary_button(ui, "閉じる")).clicked() {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                                if !self.uninstall
                                    && r.is_ok()
                                    && ui
                                        .add(
                                            egui::Button::new("設定を開く")
                                                .min_size(Vec2::new(110.0, 34.0)),
                                        )
                                        .clicked()
                                {
                                    ops::open_settings(&self.target);
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                            }
                        }
                    },
                );
                ui.add_space(sweet_ui::metrics::M);
            });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    egui::Frame::new()
                        .inner_margin(sweet_ui::margin(
                            sweet_ui::metrics::XL,
                            sweet_ui::metrics::L,
                        ))
                        .show(ui, |ui| match &self.page {
                            Page::Welcome if self.uninstall => self.uninstall_welcome(ui),
                            Page::Welcome => self.install_welcome(ui),
                            Page::Progress => self.progress(ui),
                            Page::Finished(r) => {
                                let r = r.clone();
                                self.finished(ui, &r);
                            }
                        });
                });
        });
    }
}

impl Setup {
    fn install_welcome(&mut self, ui: &mut egui::Ui) {
        if !payload::has_payload() {
            sweet_ui::title(ui, "Sweet IME");
            ui.colored_label(
                ui.visuals().error_fg_color,
                "このプログラムにはインストールするファイルが含まれていません。",
            );
            return;
        }
        sweet_ui::title(
            ui,
            if self.upgrade {
                "Sweet IME を更新"
            } else {
                "Sweet IME へようこそ"
            },
        );
        ui.label(RichText::new("高精度で高速な日本語入力システムです。").weak());
        ui.add_space(sweet_ui::metrics::S);
        card(
            ui,
            "日本語キーボードに追加",
            "Windows のキーボードの一覧に Sweet IME を追加します。",
            |ui| {
                toggle(ui, &mut self.add_keyboard);
            },
        );
        card(
            ui,
            "スタートメニューに追加",
            "「Sweet IME の設定」をスタートメニューに追加します。",
            |ui| {
                toggle(ui, &mut self.shortcut);
            },
        );
        card(
            ui,
            "AI 変換モデルもダウンロード",
            "文脈に合った候補を選ぶ zenz モデル(約 100 MB、作者: Miwa Keita、CC BY-SA 4.0)を Hugging Face から取得します。あとから設定でも追加できます。",
            |ui| {
                toggle(ui, &mut self.model);
            },
        );
        ui.add_space(sweet_ui::metrics::XS);
        ui.label(
            RichText::new(format!("インストール先: {}", self.target.display()))
                .small()
                .weak(),
        );
        ui.label(
            RichText::new("Sweet IME は MIT ライセンスです。同梱の辞書は Mozc OSS 辞書(IPAdic などを含む)と SudachiDict (Apache License 2.0) のライセンスに従います。")
                .small()
                .weak(),
        );
    }

    fn uninstall_welcome(&mut self, ui: &mut egui::Ui) {
        sweet_ui::title(ui, "Sweet IME をアンインストール");
        ui.label(RichText::new("Sweet IME をこのパソコンから削除します。").weak());
        ui.add_space(sweet_ui::metrics::S);
        card(
            ui,
            "学習データと設定も削除",
            "覚えた単語、設定、ダウンロードした AI 変換モデルを削除します。",
            |ui| {
                toggle(ui, &mut self.remove_data);
            },
        );
    }

    fn progress(&mut self, ui: &mut egui::Ui) {
        let title = match (self.uninstall, self.upgrade) {
            (true, _) => "アンインストールしています…",
            (false, true) => "更新しています…",
            (false, false) => "インストールしています…",
        };
        sweet_ui::title(ui, title);
        ui.add_space(sweet_ui::metrics::S);
        card_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (label, state) in &self.steps {
                step_row(ui, label, *state);
            }
        });
        if !self.detail.is_empty() {
            ui.label(RichText::new(&self.detail).small().weak());
        }
    }

    fn finished(&mut self, ui: &mut egui::Ui, r: &Result<bool, String>) {
        match r {
            Ok(clean) => {
                sweet_ui::title(
                    ui,
                    if self.uninstall {
                        "アンインストールしました"
                    } else {
                        "準備ができました"
                    },
                );
                ui.add_space(sweet_ui::metrics::S);
                card_frame(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if self.uninstall {
                        ui.label("Sweet IME を削除しました。");
                        if !clean {
                            ui.label(RichText::new("使用中のファイルは、次にパソコンを再起動したときに削除されます。").weak());
                        }
                    } else {
                        ui.label("入力方式の切り替え(Win + Space)で Sweet IME を選ぶと使えます。");
                        ui.label(
                            RichText::new(
                                "すでに開いているアプリは、アプリを開き直すと新しい版になります。\
                                 タスクバーの検索などは、サインインし直すと反映されます。",
                            )
                            .weak(),
                        );
                    }
                });
            }
            Err(e) => {
                sweet_ui::title(
                    ui,
                    if self.uninstall {
                        "アンインストールできませんでした"
                    } else {
                        "問題が発生しました"
                    },
                );
                ui.add_space(sweet_ui::metrics::S);
                card_frame(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for (label, state) in &self.steps {
                        step_row(ui, label, *state);
                    }
                });
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
        }
    }
}
