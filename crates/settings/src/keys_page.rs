//! "キー" page: edits `%APPDATA%\SweetIME\keymap.txt`.

use eframe::egui::{self, Align, Layout, RichText, Vec2};
use sweet_engine::keymap::{
    ACTIONS, Action, Binding, Chord, KEYS, KeymapPreset, WHENS, When, action_label,
    is_modifier_key, key_label, when_label,
};
use sweet_engine::{Keymap, paths};
use sweet_ui::{
    card_frame, card_group, eframe, keycap, metrics::S, pill_chip, setting_divider, setting_row,
};

pub struct KeysPage {
    map: Keymap,
    /// Row whose editor is open.
    editing: Option<usize>,
    filter: String,
    /// Template waiting for confirmation before overwriting custom bindings.
    pending_preset: Option<KeymapPreset>,
}

impl KeysPage {
    pub fn new() -> Self {
        Self {
            map: paths::load_keymap(),
            editing: None,
            filter: String::new(),
            pending_preset: None,
        }
    }

    fn save(&self) -> (String, bool) {
        match paths::save_keymap(&self.map) {
            Ok(()) => (
                "保存しました。アプリを切り替えると反映されます。".into(),
                true,
            ),
            Err(e) => (format!("保存できませんでした: {e}"), false),
        }
    }

    fn apply_preset(&mut self, preset: KeymapPreset) -> (String, bool) {
        let next = preset.keymap();
        let res = if preset == KeymapPreset::SweetDefault {
            paths::reset_keymap()
        } else {
            paths::save_keymap(&next)
        };
        match res {
            Ok(()) => {
                self.map = next;
                self.editing = None;
                self.pending_preset = None;
                (
                    format!(
                        "「{}」に切り替えました。アプリを切り替えると反映されます。",
                        preset.label()
                    ),
                    true,
                )
            }
            Err(e) => (format!("切り替えられませんでした: {e}"), false),
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, status: &mut Option<(String, bool)>) {
        ui.label(
            RichText::new(
                "キーと動作の組み合わせです。割り当てのない文字キーはそのまま入力されます。\
                 同じキーでは「変換中のみ」→「入力中のみ」→「常に」の順で優先されます。",
            )
            .weak(),
        );
        ui.add_space(S);

        let active_preset = self.map.matching_preset();
        let mut picked = None;
        card_group(ui, |ui| {
            let desc = active_preset.map_or(
                "個別に編集されたカスタム割り当てです。テンプレートを選ぶと一括で切り替えられます。",
                KeymapPreset::description,
            );
            let selected_label = active_preset.map_or("カスタム", KeymapPreset::label);
            setting_row(ui, "キー設定テンプレート", desc, |ui| {
                sweet_ui::dropdown(ui, "keymap-preset", selected_label)
                    .width(210.0)
                    .show_ui(ui, |ui| {
                        for &preset in KeymapPreset::ALL {
                            if ui
                                .selectable_label(active_preset == Some(preset), preset.label())
                                .clicked()
                            {
                                picked = Some(preset);
                            }
                        }
                    });
            });
            if let Some(pending) = self.pending_preset {
                setting_divider(ui);
                setting_row(
                    ui,
                    &format!("「{}」に切り替えますか?", pending.label()),
                    "現在のカスタム割り当ては上書きされます。",
                    |ui| {
                        ui.horizontal(|ui| {
                            if ui.add(sweet_ui::primary_button(ui, "切り替える")).clicked() {
                                *status = Some(self.apply_preset(pending));
                            }
                            if ui
                                .add(egui::Button::new("やめる").min_size(Vec2::new(0.0, 34.0)))
                                .clicked()
                            {
                                self.pending_preset = None;
                            }
                        });
                    },
                );
            }
        });
        if let Some(preset) = picked {
            if active_preset == Some(preset) {
                self.pending_preset = None;
            } else if active_preset.is_none() {
                self.pending_preset = Some(preset);
            } else {
                *status = Some(self.apply_preset(preset));
            }
        }
        ui.add_space(S);

        let mut changed = false;
        ui.horizontal(|ui| {
            if ui
                .add(sweet_ui::primary_button(ui, "割り当てを追加"))
                .clicked()
            {
                self.map.bindings.insert(
                    0,
                    Binding {
                        chord: Chord {
                            vk: 0x20,
                            ctrl: true,
                            shift: false,
                            alt: false,
                        },
                        action: Action::ImeToggle,
                        when: When::Always,
                    },
                );
                self.editing = Some(0);
                self.pending_preset = None;
                self.filter.clear();
                changed = true;
            }
            if ui
                .add(egui::Button::new("初期設定に戻す").min_size(Vec2::new(0.0, 34.0)))
                .clicked()
            {
                *status = Some(match paths::reset_keymap() {
                    Ok(()) => {
                        self.map = Keymap::default();
                        self.editing = None;
                        self.pending_preset = None;
                        ("初期設定に戻しました。".into(), true)
                    }
                    Err(e) => (format!("戻せませんでした: {e}"), false),
                });
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("検索")
                        .desired_width(160.0),
                );
            });
        });
        ui.add_space(4.0);

        let filter = self.filter.trim().to_lowercase();
        let mut remove = None;
        card_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let n = self.map.bindings.len();
            let mut first = true;
            for i in 0..n {
                let b = self.map.bindings[i];
                let chord_text = b.chord.label();
                let action_text = action_label(b.action);
                if !filter.is_empty()
                    && !chord_text.to_lowercase().contains(&filter)
                    && !action_text.to_lowercase().contains(&filter)
                {
                    continue;
                }
                if !first {
                    setting_divider(ui);
                }
                first = false;
                let duplicate = self
                    .map
                    .bindings
                    .iter()
                    .filter(|x| x.chord == b.chord && x.when == b.when)
                    .count()
                    > 1;
                ui.horizontal(|ui| {
                    // As tall as the buttons, so the labels center beside them.
                    ui.set_min_height(30.0);
                    // Fixed-width keycap column.
                    let w = ui
                        .horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            chord_keycaps(ui, b.chord);
                        })
                        .response
                        .rect
                        .width();
                    ui.add_space((176.0 - w).max(8.0));
                    ui.label(action_text);
                    if b.when != When::Always {
                        pill_chip(ui, when_label(b.when), true);
                    }
                    if duplicate {
                        ui.label(
                            RichText::new("重複")
                                .small()
                                .color(ui.visuals().warn_fg_color),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let small = |t: &str| egui::Button::new(RichText::new(t).size(13.5));
                        if ui.add(small("削除")).clicked() {
                            remove = Some(i);
                        }
                        let open = self.editing == Some(i);
                        if ui
                            .add(small(if open { "閉じる" } else { "変更" }))
                            .clicked()
                        {
                            self.editing = if open { None } else { Some(i) };
                        }
                    });
                });
                if self.editing == Some(i) {
                    changed |= editor(ui, i, &mut self.map.bindings[i]);
                }
            }
            if first {
                ui.label(RichText::new("一致する割り当てはありません。").weak());
            }
        });
        if let Some(i) = remove {
            self.map.bindings.remove(i);
            self.editing = match self.editing {
                Some(e) if e == i => None,
                Some(e) if e > i => Some(e - 1),
                e => e,
            };
            changed = true;
        }
        if changed {
            self.pending_preset = None;
            *status = Some(self.save());
        }
    }
}

/// Renders a key chord as distinct keycap chips without splitting key names on `'+'`.
fn chord_keycaps(ui: &mut egui::Ui, chord: Chord) {
    for (on, name) in [
        (chord.ctrl, "Ctrl"),
        (chord.alt, "Alt"),
        (chord.shift, "Shift"),
    ] {
        if on {
            keycap(ui, name);
            ui.label(RichText::new("+").small().weak());
        }
    }
    keycap(ui, &key_label(chord.vk));
}

/// Inline editor for one binding. Returns whether it changed.
fn editor(ui: &mut egui::Ui, i: usize, b: &mut Binding) -> bool {
    let before = *b;
    egui::Frame::new()
        .fill(ui.visuals().extreme_bg_color)
        .corner_radius(sweet_ui::metrics::RADIUS_CONTROL)
        .inner_margin(sweet_ui::margin(sweet_ui::metrics::M, sweet_ui::metrics::M))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new(("binding-editor", i))
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label("キー");
                    ui.horizontal(|ui| {
                        if !is_modifier_key(b.chord.vk) {
                            for (on, name) in [
                                (&mut b.chord.ctrl, "Ctrl"),
                                (&mut b.chord.shift, "Shift"),
                                (&mut b.chord.alt, "Alt"),
                            ] {
                                let button = if *on {
                                    sweet_ui::accent_button(ui, name)
                                } else {
                                    egui::Button::new(name)
                                };
                                if ui.add(button.min_size(Vec2::new(56.0, 30.0))).clicked() {
                                    *on = !*on;
                                }
                            }
                            ui.label("+");
                        }
                        sweet_ui::dropdown(ui, ("key", i), key_label(b.chord.vk))
                            .width(140.0)
                            .height(360.0)
                            .show_ui(ui, |ui| {
                                for (_, label, vk) in KEYS {
                                    ui.selectable_value(&mut b.chord.vk, *vk, *label);
                                }
                            });
                        if is_modifier_key(b.chord.vk) {
                            b.chord = Chord::key(b.chord.vk);
                            ui.label(RichText::new("単独で離したとき").small().weak());
                        }
                    });
                    ui.end_row();
                    ui.label("動作");
                    sweet_ui::dropdown(ui, ("action", i), action_label(b.action))
                        .width(220.0)
                        .height(360.0)
                        .show_ui(ui, |ui| {
                            for (_, label, a) in ACTIONS {
                                ui.selectable_value(&mut b.action, *a, *label);
                            }
                        });
                    ui.end_row();
                    ui.label("条件");
                    sweet_ui::dropdown(ui, ("when", i), when_label(b.when))
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for (_, label, w) in WHENS {
                                ui.selectable_value(&mut b.when, *w, *label);
                            }
                        });
                    ui.end_row();
                });
        });
    *b != before
}
