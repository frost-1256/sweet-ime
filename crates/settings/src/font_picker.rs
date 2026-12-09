use sweet_ui::eframe::egui;
use sweet_ui::setting_row;
#[cfg(not(windows))]
use sweet_ui::{setting_divider, toggle};

pub struct FontPicker {
    family: String,
    families: Vec<String>,
    /// Installed fonts being listed on another thread; listing them takes
    /// long enough to stall the first frame of the page.
    loading: Option<std::sync::mpsc::Receiver<Vec<String>>>,
    filter: String,
    #[cfg(not(windows))]
    font_size: u32,
    #[cfg(not(windows))]
    font_size_px: bool,
    #[cfg(not(windows))]
    vertical: bool,
}

impl FontPicker {
    pub fn new() -> Self {
        #[cfg(windows)]
        let family = sweet_engine::paths::load_candidate_font();
        #[cfg(not(windows))]
        let family = crate::fcitx_theme::candidate_font();
        #[cfg(not(windows))]
        let (font_size, font_size_px) = crate::fcitx_theme::candidate_font_size();
        let (sender, loading) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut families = installed_fonts();
            families.sort_by_cached_key(|name| name.to_lowercase());
            families.dedup();
            let _ = sender.send(families);
        });
        Self {
            family,
            families: Vec::new(),
            loading: Some(loading),
            filter: String::new(),
            #[cfg(not(windows))]
            font_size,
            #[cfg(not(windows))]
            font_size_px,
            #[cfg(not(windows))]
            vertical: crate::fcitx_theme::vertical_candidate_list(),
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, status: &mut Option<(String, bool)>) {
        if let Some(loading) = &self.loading {
            match loading.try_recv() {
                Ok(families) => {
                    self.families = families;
                    self.loading = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(50));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.loading = None,
            }
        }
        #[cfg(windows)]
        let note = "インストール済みのフォントを選びます。アプリを切り替えると候補ウィンドウに反映されます。";
        #[cfg(not(windows))]
        let note = "fcitx5 の候補ウィンドウに適用されます。";
        setting_row(ui, "候補のフォント", note, |ui| {
            let current = if self.family.is_empty() {
                "標準"
            } else {
                &self.family
            };
            let mut selected = None;
            let combo_max_width = (ui.available_width() - 140.0).clamp(0.0, 200.0);
            ui.allocate_ui_with_layout(
                egui::vec2(combo_max_width, ui.spacing().interact_size.y),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    sweet_ui::dropdown(ui, "candidate-font", current)
                        .truncate()
                        .height(300.0)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .show_ui(ui, |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.filter)
                                    .hint_text("フォント名で絞り込み"),
                            );
                            ui.add_space(sweet_ui::metrics::S);
                            if ui
                                .selectable_label(self.family.is_empty(), "標準")
                                .clicked()
                            {
                                selected = Some(String::new());
                                ui.close();
                            }
                            let filter = self.filter.trim().to_lowercase();
                            for family in &self.families {
                                if family.to_lowercase().contains(&filter)
                                    && ui
                                        .selectable_label(&self.family == family, family)
                                        .clicked()
                                {
                                    selected = Some(family.clone());
                                    ui.close();
                                }
                            }
                        });
                },
            );
            if self.families.is_empty() && self.loading.is_none() {
                ui.label("インストール済みフォントを取得できませんでした。");
            }
            if let Some(family) = selected.filter(|family| family != &self.family) {
                *status = Some(match save_font(&family) {
                    Ok(()) => {
                        self.family = family;
                        self.filter.clear();
                        ("候補のフォントを保存しました。".into(), true)
                    }
                    Err(error) => (error, false),
                });
            }
        });

        #[cfg(not(windows))]
        {
            setting_divider(ui);
            setting_row(
                ui,
                "候補の文字サイズ",
                "fcitx5 の候補ウィンドウの文字サイズを変えます。",
                |ui| {
                    let unit = if self.font_size_px { "px" } else { "pt" };
                    let resp = sweet_ui::slider(
                        ui,
                        egui::Slider::new(&mut self.font_size, 8..=24).suffix(unit),
                    );
                    if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                        *status = Some(
                            match crate::fcitx_theme::apply_candidate_font_size(self.font_size) {
                                Ok(()) => ("候補の文字サイズを保存しました。".into(), true),
                                Err(error) => (error, false),
                            },
                        );
                    }
                },
            );
            setting_divider(ui);
            setting_row(
                ui,
                "候補を縦に並べる",
                "オフにすると候補を横並びで表示します。",
                |ui| {
                    if toggle(ui, &mut self.vertical).changed() {
                        *status = Some(
                            match crate::fcitx_theme::apply_vertical_candidate_list(self.vertical) {
                                Ok(()) => ("候補の並べ方を保存しました。".into(), true),
                                Err(error) => (error, false),
                            },
                        );
                    }
                },
            );
        }
    }
}

#[cfg(windows)]
fn save_font(name: &str) -> Result<(), String> {
    sweet_engine::paths::save_candidate_font(name)
        .map_err(|e| format!("候補のフォントを保存できませんでした: {e}"))
}

#[cfg(not(windows))]
fn save_font(name: &str) -> Result<(), String> {
    crate::fcitx_theme::apply_candidate_font(name)
}

#[cfg(windows)]
fn installed_fonts() -> Vec<String> {
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory, IDWriteFactory,
    };
    use windows::core::w;

    unsafe {
        let Ok(dwrite): windows::core::Result<IDWriteFactory> =
            DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
        else {
            return Vec::new();
        };
        let mut collection = None;
        if dwrite
            .GetSystemFontCollection(&mut collection, true)
            .is_err()
        {
            return Vec::new();
        }
        let Some(collection) = collection else {
            return Vec::new();
        };
        (0..collection.GetFontFamilyCount())
            .filter_map(|i| {
                let names = collection.GetFontFamily(i).ok()?.GetFamilyNames().ok()?;
                let mut index = 0;
                for locale in [w!("ja-jp"), w!("en-us")] {
                    let mut found = false.into();
                    if names.FindLocaleName(locale, &mut index, &mut found).is_ok()
                        && found.as_bool()
                    {
                        break;
                    }
                    index = 0;
                }
                let length = names.GetStringLength(index).ok()? as usize;
                let mut value = vec![0; length + 1];
                names.GetString(index, &mut value).ok()?;
                String::from_utf16(&value[..length]).ok()
            })
            .collect()
    }
}

#[cfg(not(windows))]
fn installed_fonts() -> Vec<String> {
    let Ok(output) = crate::system::command("fc-list")
        .args(["-f", "%{family[0]}\n"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}
