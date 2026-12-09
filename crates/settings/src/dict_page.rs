//! The user dictionary page: add, edit, delete, import and export words.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use sweet_engine::external_dict;
use sweet_engine::text_file::decode_text;
use sweet_engine::user_dict::{DEFAULT_POS, POS, UserWord};
use sweet_engine::{UserDictionary, paths};
use sweet_ui::{card_frame, eframe};

/// The largest dictionary file imported through the settings app.
const MAX_IMPORT_BYTES: u64 = 64 * 1024 * 1024;

pub struct DictPage {
    dict: Option<UserDictionary>,
    reading: String,
    surface: String,
    pos: String,
    comment: String,
    /// Snapshot of the selected word before editing.
    editing: Option<UserWord>,
    filter: String,
    /// Path typed for import or export.
    file: String,
    /// Path typed to add an external dictionary.
    external_file: String,
    /// External dictionaries as (file name, word count, on), read again
    /// every few seconds and after each change.
    external: Vec<(String, Option<usize>, bool)>,
    external_read: Option<Instant>,
}

impl DictPage {
    pub fn new() -> Self {
        Self {
            dict: paths::user_dict_file().map(UserDictionary::with_file),
            reading: String::new(),
            surface: String::new(),
            pos: DEFAULT_POS.into(),
            comment: String::new(),
            editing: None,
            filter: String::new(),
            file: String::new(),
            external_file: String::new(),
            external: Vec::new(),
            external_read: None,
        }
    }

    fn clear_form(&mut self) {
        self.reading.clear();
        self.surface.clear();
        self.comment.clear();
        self.pos = DEFAULT_POS.into();
        self.editing = None;
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        status: &mut Option<(String, bool)>,
        private_mode: bool,
    ) {
        let Some(mut dict) = self.dict.take() else {
            ui.label("辞書の保存場所がわかりません。");
            return;
        };
        self.body(ui, &mut dict, status, private_mode);
        self.dict = Some(dict);
    }

    fn body(
        &mut self,
        ui: &mut egui::Ui,
        dict: &mut UserDictionary,
        status: &mut Option<(String, bool)>,
        private_mode: bool,
    ) {
        dict.reload_if_changed();
        if private_mode {
            ui.label(
                RichText::new(
                    "プライベートモード中は、ユーザー辞書と外部辞書の単語は変換や予測に使われません。",
                )
                .small()
                .weak(),
            );
        }
        ui.label(
            RichText::new("登録した単語は変換候補の上位に出ます。保存するとすぐに使われます。")
                .small()
                .weak(),
        );

        card_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(if self.editing.is_some() {
                    "単語を編集"
                } else {
                    "単語を登録"
                })
                .size(15.5),
            );
            egui::Grid::new("dict_form")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label("読み");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.reading)
                            .hint_text("ひらがな")
                            .desired_width(260.0),
                    );
                    ui.end_row();
                    ui.label("単語");
                    ui.add(egui::TextEdit::singleline(&mut self.surface).desired_width(260.0));
                    ui.end_row();
                    ui.label("品詞");
                    sweet_ui::dropdown(ui, "dict_pos", self.pos.as_str())
                        .width(160.0)
                        .show_ui(ui, |ui| {
                            for (label, _) in POS {
                                ui.selectable_value(&mut self.pos, (*label).to_string(), *label);
                            }
                        });
                    ui.end_row();
                    ui.label("コメント");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.comment)
                            .hint_text("任意")
                            .desired_width(260.0),
                    );
                    ui.end_row();
                    // Under the fields, not the labels.
                    ui.label("");
                    ui.horizontal(|ui| {
                        let label = if self.editing.is_some() {
                            "保存"
                        } else {
                            "登録"
                        };
                        if ui.add(sweet_ui::primary_button(ui, label)).clicked() {
                            let r = match &self.editing {
                                Some(original) => dict.replace_word(
                                    original,
                                    &self.reading,
                                    &self.surface,
                                    &self.pos,
                                    &self.comment,
                                ),
                                None => {
                                    dict.add(&self.reading, &self.surface, &self.pos, &self.comment)
                                }
                            };
                            let ok = r.is_ok();
                            *status = Some(match r {
                                Ok(()) => {
                                    (format!("「{}」を登録しました。", self.surface.trim()), true)
                                }
                                Err(e) => (e.to_string(), false),
                            });
                            if ok {
                                self.clear_form();
                            }
                        }
                        if self.editing.is_some() && ui.button("取り消し").clicked() {
                            self.clear_form();
                        }
                    });
                    ui.end_row();
                });
        });

        card_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(format!("登録した単語({} 件)", dict.len())).size(15.5));
            ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .hint_text("読みや単語で絞り込み")
                    .desired_width(f32::INFINITY),
            );
            let f = self.filter.trim();
            let rows: Vec<usize> = (0..dict.len())
                .filter(|&i| {
                    let w = &dict.words()[i];
                    f.is_empty()
                        || w.reading.contains(f)
                        || w.surface.contains(f)
                        || w.comment.contains(f)
                })
                .collect();
            if rows.is_empty() {
                let message = if dict.is_empty() {
                    "まだありません。"
                } else {
                    "読みや単語、コメントに一致する登録はありません。"
                };
                ui.label(RichText::new(message).weak());
            }
            let (mut remove, mut edit) = (None, None);
            let row_h = 30.0;
            egui::ScrollArea::vertical()
                .id_salt("user_dict_words")
                .max_height(300.0)
                .auto_shrink([false, true])
                .show_rows(ui, row_h, rows.len(), |ui, range| {
                    for &i in &rows[range] {
                        let w = &dict.words()[i];
                        ui.horizontal(|ui| {
                            ui.set_min_height(row_h - 6.0);
                            ui.label(RichText::new(&w.surface).size(16.0));
                            ui.label(RichText::new(&w.reading).weak());
                            ui.label(RichText::new(&w.pos).small().weak());
                            if !w.comment.is_empty() {
                                ui.label(RichText::new(&w.comment).small().weak());
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(sweet_ui::metrics::S);
                                    if ui.small_button("削除").clicked() {
                                        remove = Some(i);
                                    }
                                    if ui.small_button("編集").clicked() {
                                        edit = Some(i);
                                    }
                                },
                            );
                        });
                    }
                });
            if let Some(i) = edit {
                let w = dict.words()[i].clone();
                self.reading.clone_from(&w.reading);
                self.surface.clone_from(&w.surface);
                self.pos.clone_from(&w.pos);
                self.comment.clone_from(&w.comment);
                self.editing = Some(w);
            }
            if let Some(i) = remove {
                let surface = dict.words()[i].surface.clone();
                *status = Some(match dict.remove(i) {
                    Ok(()) => (format!("「{surface}」を削除しました。"), true),
                    Err(e) => (format!("削除できませんでした: {e}"), false),
                });
                self.editing = None;
            }
        });

        card_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("インポート・エクスポート").size(15.5));
            ui.label(
                RichText::new(
                    "タブ区切りのテキスト(読み・単語・品詞・コメント)を読み書きします。\
                     Mozc、Google 日本語入力、Microsoft IME から書き出したファイルも読み込めます(UTF-8 または UTF-16)。",
                )
                .small()
                .weak(),
            );
            ui.add(egui::TextEdit::singleline(&mut self.file).hint_text("ファイルのパス").desired_width(f32::INFINITY));
            ui.horizontal(|ui| {
                let path = self.file.trim().trim_matches('"').to_string();
                if ui.add_enabled(!path.is_empty(), egui::Button::new("インポート")).clicked() {
                    *status = Some(match std::fs::read(&path).and_then(|b| decode_text(&b)) {
                        Ok(text) => match dict.import(&text) {
                            Ok(n) => (format!("{n} 件の単語を追加しました。"), true),
                            Err(e) => (format!("保存できませんでした: {e}"), false),
                        },
                        Err(e) => (format!("読み込めませんでした: {e}"), false),
                    });
                }
                if ui.add_enabled(!path.is_empty(), egui::Button::new("エクスポート")).clicked() {
                    *status = Some(match std::fs::write(&path, dict.export()) {
                        Ok(()) => (format!("{} 件を書き出しました。", dict.len()), true),
                        Err(e) => (format!("書き出せませんでした: {e}"), false),
                    });
                }
            });
        });

        self.external_ui(ui, status);
    }

    fn external_ui(&mut self, ui: &mut egui::Ui, status: &mut Option<(String, bool)>) {
        let (Some(dir), Some(settings)) = (paths::external_dict_dir(), paths::external_dict_settings_file()) else {
            return;
        };
        if self.external_read.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            self.read_external(&dir, &settings);
        }
        card_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("外部辞書").size(15.5));
            ui.label(
                RichText::new(
                    "追加の単語リストを辞書として使います。ユーザー辞書と同じ形式のファイル\
                     (Mozc、Google 日本語入力、Microsoft IME から書き出したものを含みます)を追加できます。\
                     最初に変換するときに読み込み、ユーザー辞書の単語のほうが優先されます。",
                )
                .small()
                .weak(),
            );
            let mut changed = false;
            if self.external.is_empty() {
                ui.label(RichText::new("外部辞書はありません。").weak());
            }
            let mut remove = None;
            for (name, count, on) in &mut self.external {
                ui.horizontal(|ui| {
                    if sweet_ui::toggle(ui, on).changed() {
                        *status = Some(match external_dict::set_enabled(&settings, name, *on) {
                            Ok(()) => (
                                format!("「{name}」を{}にしました。", if *on { "オン" } else { "オフ" }),
                                true,
                            ),
                            Err(e) => (format!("設定を保存できませんでした: {e}"), false),
                        });
                        changed = true;
                    }
                    ui.label(name.as_str());
                    ui.label(
                        RichText::new(count.map_or("読み込めません".to_owned(), |n| format!("{n} 語")))
                            .small()
                            .weak(),
                    );
                    if ui.button("削除").clicked() {
                        remove = Some(name.clone());
                    }
                });
            }
            if let Some(name) = remove {
                *status = Some(remove_external(&dir, &settings, &name));
                changed = true;
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.external_file)
                    .hint_text("追加するファイルのパス")
                    .desired_width(f32::INFINITY),
            );
            ui.horizontal(|ui| {
                let path = self.external_file.trim().trim_matches('"').to_string();
                if ui.add_enabled(!path.is_empty(), egui::Button::new("追加")).clicked() {
                    *status = Some(add_external(&dir, Path::new(&path)));
                    changed = true;
                }
                if ui.button("フォルダを開く").clicked() {
                    let _ = std::fs::create_dir_all(&dir);
                    crate::open_folder(&dir);
                }
            });
            if changed {
                self.external_read = None;
            }
        });
    }

    fn read_external(&mut self, dir: &Path, settings: &Path) {
        let off = external_dict::disabled(settings);
        self.external = external_dict::files(dir)
            .into_iter()
            .map(|path| {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let count = sweet_engine::Dictionary::open(&path)
                    .ok()
                    .filter(|d| d.is_lexicon())
                    .map(|d| d.entry_count());
                let on = !off.contains(&name);
                (name, count, on)
            })
            .collect();
        self.external_read = Some(Instant::now());
    }
}

/// Copies a compiled lexicon, or compiles a word list, into the
/// dictionaries folder under the file's name.
fn add_external(dir: &Path, source: &Path) -> (String, bool) {
    match std::fs::metadata(source) {
        Ok(meta) if meta.len() > MAX_IMPORT_BYTES => {
            return ("辞書ファイルが大きすぎます。".to_owned(), false);
        }
        Err(e) => return (format!("読み込めませんでした: {e}"), false),
        _ => {}
    }
    let bytes = match std::fs::read(source) {
        Ok(bytes) => bytes,
        Err(e) => return (format!("読み込めませんでした: {e}"), false),
    };
    let (lexicon, count) = if external_dict::is_lexicon(&bytes) {
        (bytes, None)
    } else {
        match decode_text(&bytes).and_then(|text| external_dict::compile(&text)) {
            Ok((lexicon, count)) => (lexicon, Some(count)),
            Err(_) => return ("辞書に追加できる単語がありませんでした。".to_owned(), false),
        }
    };
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "dictionary".to_owned());
    let target = unused_name(dir, &stem);
    let written = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&target, &lexicon));
    if let Err(e) = written {
        return (format!("保存できませんでした: {e}"), false);
    }
    if let Err(e) = sweet_engine::trust::write_sidecar(&target) {
        let _ = std::fs::remove_file(&target);
        return (format!("信頼できるハッシュを保存できませんでした: {e}"), false);
    }
    let count = count.or_else(|| sweet_engine::Dictionary::open(&target).ok().map(|d| d.entry_count()));
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match count {
        Some(n) => (format!("「{name}」({n} 語)を追加しました。"), true),
        None => {
            let _ = std::fs::remove_file(&target);
            ("辞書ファイルを読み込めませんでした。".to_owned(), false)
        }
    }
}

fn unused_name(dir: &Path, stem: &str) -> PathBuf {
    let mut target = dir.join(format!("{stem}.{}", external_dict::EXTENSION));
    let mut n = 2;
    while target.exists() {
        target = dir.join(format!("{stem}-{n}.{}", external_dict::EXTENSION));
        n += 1;
    }
    target
}

/// Deletes an external dictionary. Apps that use it keep the file open on
/// Windows, so it is turned off first and can be deleted after they restart.
fn remove_external(dir: &Path, settings: &Path, name: &str) -> (String, bool) {
    if let Err(e) = external_dict::set_enabled(settings, name, false) {
        return (format!("設定を保存できませんでした: {e}"), false);
    }
    match std::fs::remove_file(dir.join(name)) {
        Ok(()) => {
            let _ = external_dict::set_enabled(settings, name, true);
            (format!("「{name}」を削除しました。"), true)
        }
        Err(_) => (
            format!("「{name}」は使用中のため、オフにしました。アプリを再起動してからもう一度削除してください。"),
            false,
        ),
    }
}
