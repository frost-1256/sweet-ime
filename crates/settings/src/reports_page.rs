//! Conversions the user reported, and sending them as a GitHub issue.

use std::path::PathBuf;

use sweet_engine::paths;
use sweet_engine::reports::{self, Report};
use sweet_ui::card_frame;
use sweet_ui::eframe::egui::{self, Color32, RichText};

pub struct ReportsSection {
    path: Option<PathBuf>,
    reports: Vec<Report>,
    confirm_clear: bool,
    reading: String,
    wanted: String,
    #[cfg(any(windows, target_os = "linux"))]
    /// Whether the consent checkbox is ticked.
    feedback_agreed: bool,
    /// The shared feedback debug log, newest first, and when it was read.
    #[cfg(any(windows, target_os = "linux"))]
    feedback_log: Option<(std::time::Instant, Vec<String>)>,
}

impl ReportsSection {
    pub fn new() -> Self {
        let path = paths::reports_file();
        let reports = path
            .as_deref()
            .and_then(|p| reports::load(p).ok())
            .unwrap_or_default();
        Self {
            path,
            reports,
            confirm_clear: false,
            reading: String::new(),
            wanted: String::new(),
            #[cfg(any(windows, target_os = "linux"))]
            feedback_agreed: false,
            #[cfg(any(windows, target_os = "linux"))]
            feedback_log: None,
        }
    }

    fn reload(&mut self) {
        self.reports = self
            .path
            .as_deref()
            .and_then(|p| reports::load(p).ok())
            .unwrap_or_default();
    }

    fn save(&mut self, status: &mut Option<(String, bool)>, done: &str) {
        let Some(path) = &self.path else { return };
        *status = Some(match reports::save(path, &self.reports) {
            Ok(()) => (done.to_string(), true),
            Err(e) => (format!("保存できませんでした: {e}"), false),
        });
        self.reload();
    }

    fn add(&mut self, status: &mut Option<(String, bool)>) {
        let Some(path) = &self.path else { return };
        let report = Report {
            reading: self.reading.trim().to_string(),
            text: self.wanted.trim().to_string(),
        };
        *status = Some(match reports::add(path, report) {
            Ok(added) => {
                self.reading.clear();
                self.wanted.clear();
                let message = if added {
                    "報告に追加しました。"
                } else {
                    "同じ報告がすでにあります。"
                };
                (message.to_string(), true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                ("読みと期待する変換を入力してください。".to_string(), false)
            }
            Err(e) => (format!("保存できませんでした: {e}"), false),
        });
        self.reload();
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, status: &mut Option<(String, bool)>) {
        #[cfg(any(windows, target_os = "linux"))]
        self.alpha_feedback_ui(ui, status);
        card_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("変換の報告({} 件)", self.reports.len())).size(15.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.confirm_clear {
                        if ui.button("取り消し").clicked() {
                            self.confirm_clear = false;
                        }
                        let danger = egui::Button::new(RichText::new("本当にすべて消去").color(Color32::WHITE))
                            .fill(Color32::from_rgb(196, 43, 28));
                        if ui.add(danger).clicked() {
                            self.confirm_clear = false;
                            self.reports.clear();
                            self.save(status, "報告を消去しました。");
                        }
                    } else if ui.add_enabled(!self.reports.is_empty(), egui::Button::new("すべて消去")).clicked() {
                        self.confirm_clear = true;
                    }
                    if ui.add_enabled(!self.reports.is_empty(), egui::Button::new("GitHub に送る")).clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(reports::issue_url(&self.reports)));
                    }
                    if ui.button("更新").clicked() {
                        self.reload();
                    }
                });
            });
            ui.label(
                RichText::new(
                    "うまく変換できなかった言葉の読みと期待する変換を書いて追加してください。変換を直して確定した\
                     直後に Ctrl+F12 を押しても追加できます(キーは「キー」で変えられます)。報告はこの PC の中だけに\
                     保存され、「GitHub に送る」で開く画面で内容を確かめて送信するまで、どこにも送られません。",
                )
                .small()
                .weak(),
            );
            ui.horizontal(|ui| {
                // The two fields share the row beside the button.
                let add_w = ui.spacing().interact_size.y * 2.0;
                let field_w = ((ui.available_width() - add_w) / 2.0 - ui.spacing().item_spacing.x).max(120.0);
                let reading = egui::TextEdit::singleline(&mut self.reading).hint_text("読み(例: ほかにあんある)");
                ui.add(reading.desired_width(field_w));
                let wanted = egui::TextEdit::singleline(&mut self.wanted).hint_text("期待する変換(例: 他に案ある)");
                ui.add(wanted.desired_width(field_w));
                let ready = !self.reading.trim().is_empty() && !self.wanted.trim().is_empty();
                if ui
                    .add_enabled(ready, sweet_ui::accent_button(ui, "追加"))
                    .clicked()
                {
                    self.add(status);
                }
            });
            if self.reports.is_empty() {
                ui.label(RichText::new("まだありません。").weak());
            }
            let mut remove = None;
            egui::ScrollArea::vertical()
                .id_salt("conversion_reports")
                .max_height(240.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                for (i, r) in self.reports.iter().enumerate() {
                    ui.horizontal(|ui| {
                        // In the order of the fields above and of the report sent to GitHub.
                        ui.label(RichText::new(&r.reading).weak());
                        ui.label(RichText::new("→").weak());
                        ui.label(RichText::new(&r.text).size(16.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(sweet_ui::metrics::S);
                            if ui.small_button("削除").clicked() {
                                remove = Some(i);
                            }
                        });
                    });
                }
            });
            if let (Some(i), Some(path)) = (remove, &self.path) {
                *status = Some(match reports::remove(path, &self.reports[i]) {
                    Ok(true) => ("報告を 1 件消しました。".into(), true),
                    Ok(false) => ("報告はすでに変更または削除されています。".into(), false),
                    Err(e) => (format!("削除できませんでした: {e}"), false),
                });
                self.reload();
            }
        });
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn alpha_feedback_ui(&mut self, ui: &mut egui::Ui, status: &mut Option<(String, bool)>) {
        use sweet_engine::alpha_feedback as feedback;
        let Some(endpoint) = feedback::endpoint() else {
            return;
        };
        card_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.heading("変換データの提供");
            for line in feedback::NOTICE {
                ui.label(line);
            }
            ui.hyperlink_to("プライバシーポリシーを読む", feedback::POLICY_URL);
            ui.label(RichText::new(endpoint).weak());
            if feedback::consent().is_some() {
                ui.label(format!(
                    "データの提供に同意済み(プライバシーポリシー 第{}版)",
                    feedback::POLICY_VERSION
                ));
                if ui.button("同意を取り消す").clicked() {
                    *status = Some(match feedback::disable() {
                        Ok(()) => ("データの提供を停止しました。".into(), true),
                        Err(e) => (format!("データの提供を停止できませんでした: {e}"), false),
                    });
                }
            } else {
                sweet_ui::checkbox(
                    ui,
                    &mut self.feedback_agreed,
                    "上の内容とプライバシーポリシーを読み、同意します",
                );
                if ui
                    .add_enabled(
                        self.feedback_agreed,
                        egui::Button::new("同意して提供を開始"),
                    )
                    .clicked()
                {
                    *status = Some(match feedback::enable() {
                        Ok(()) => {
                            self.feedback_agreed = false;
                            ("データの提供を開始しました。".into(), true)
                        }
                        Err(e) => (format!("設定を保存できませんでした: {e}"), false),
                    });
                }
            }
            self.feedback_debug_ui(ui, status);
        });
    }

    /// The events the IME processes logged while collecting and
    /// sending, and buttons to send now or send a fixed test record.
    #[cfg(any(windows, target_os = "linux"))]
    fn feedback_debug_ui(&mut self, ui: &mut egui::Ui, status: &mut Option<(String, bool)>) {
        use sweet_engine::alpha_feedback as feedback;
        egui::CollapsingHeader::new("送信のデバッグ").show(ui, |ui| {
            ui.label(RichText::new(
                "IME を使っているアプリが記録した、収集と送信の出来事です。変換した文章そのものは記録しません。",
            ).weak());
            let mut reload = false;
            ui.horizontal(|ui| {
                if ui.button("状態を更新").clicked() {
                    reload = true;
                }
                if ui.button("今すぐ送信").clicked() {
                    *status = Some(match feedback::request_flush() {
                        Ok(()) => ("送信待ちのデータを数秒以内に送ります。".into(), true),
                        Err(e) => (format!("送信を要求できませんでした: {e}"), false),
                    });
                    reload = true;
                }
                if ui.button("テスト値を送信").clicked() {
                    let (reading, text) = feedback::TEST_RECORD;
                    *status = Some(if feedback::send_test() {
                        (format!("「{reading} → {text}」を送ります。"), true)
                    } else {
                        ("先にデータ提供に同意してください。".into(), false)
                    });
                    reload = true;
                }
            });
            let stale = self
                .feedback_log
                .as_ref()
                .is_none_or(|(at, _)| at.elapsed() >= std::time::Duration::from_secs(2));
            if reload || stale {
                self.feedback_log = Some((std::time::Instant::now(), feedback::debug_log(30)));
            }
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(2));
            let lines = self.feedback_log.as_ref().map(|(_, l)| l.as_slice()).unwrap_or_default();
            if lines.is_empty() {
                ui.label(RichText::new("まだ記録はありません").weak());
            }
            for line in lines {
                ui.label(RichText::new(line).monospace().size(12.0));
            }
        });
    }
}
