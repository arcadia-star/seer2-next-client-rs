use crate::farx;
use crate::locale::text;
use crate::resource_rules::{Action, Config, MatchMode, Method, Rule, RuleStore, group_reference};
use egui::{Color32, Key, Margin, RichText, TextEdit, Ui};
use std::sync::mpsc::{self, Receiver};
use unic_langid::LanguageIdentifier;

fn primary_button<'a>(ui: &Ui, label: impl Into<String>) -> egui::Button<'a> {
    let selection = ui.visuals().selection;
    egui::Button::new(
        RichText::new(label.into())
            .color(selection.stroke.color)
            .strong(),
    )
    .fill(selection.bg_fill)
}

fn danger_button<'a>(ui: &Ui, label: impl Into<String>) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label.into()).color(ui.visuals().error_fg_color))
}

fn left_cell(ui: &mut Ui, width: f32, height: f32, text_value: &str, hover: bool) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let response = ui.add(egui::Label::new(text_value).truncate());
            if hover {
                response.on_hover_text(text_value);
            }
        },
    );
}

fn row_frame(ui: &Ui, index: usize) -> egui::Frame {
    egui::Frame::NONE
        .fill(if index % 2 == 1 {
            ui.visuals().faint_bg_color
        } else {
            Color32::TRANSPARENT
        })
        .inner_margin(Margin::symmetric(4, 3))
}

enum Dialog {
    Import(farx::Import),
    Exported,
    File(String),
}

pub struct RuleEditor {
    store: RuleStore,
    draft: Option<(Option<usize>, Rule)>,
    error: Option<String>,
    picker: Option<Receiver<anyhow::Result<Dialog>>>,
    preview: Option<farx::Import>,
    exported: bool,
}

impl RuleEditor {
    pub fn new(store: RuleStore) -> Self {
        Self {
            store,
            draft: None,
            error: None,
            picker: None,
            preview: None,
            exported: false,
        }
    }

    pub fn start(&mut self, request: &str, method: &str, action: Action) {
        let mut rule = Rule::new(request, action);
        rule.method = if method == "POST" {
            Method::Post
        } else {
            Method::Get
        };
        self.preview = None;
        self.exported = false;
        self.error = None;
        self.picker = None;
        self.draft = Some((None, rule));
    }

    fn dialog(&mut self, task: impl FnOnce() -> Option<anyhow::Result<Dialog>> + Send + 'static) {
        self.error = None;
        self.exported = false;
        let (tx, rx) = mpsc::channel();
        self.picker = Some(rx);
        std::thread::spawn(move || {
            if let Some(result) = task() {
                let _ = tx.send(result);
            }
        });
    }

    fn apply(&mut self, config: Config) {
        match self.store.save(config) {
            Ok(()) => {
                self.draft = None;
                self.preview = None;
                self.error = None;
                self.exported = false;
                self.picker = None;
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }

    pub fn config_path(&self) -> String {
        self.store.path().display().to_string()
    }

    pub fn show(&mut self, locale: &LanguageIdentifier, ui: &mut Ui) {
        // Reserve the scrollbar's own lane rather than painting it over Delete.
        ui.scope(|ui| {
            ui.spacing_mut().scroll.floating = false;
            egui::ScrollArea::vertical()
                .id_salt("rules-scroll")
                .show(ui, |ui| self.contents(locale, ui));
        });
    }

    fn contents(&mut self, locale: &LanguageIdentifier, ui: &mut Ui) {
        let t = |id: &'static str| text(locale, id);
        let mut config = self.store.snapshot();
        if let Some(message) = &self.store.load_error {
            ui.colored_label(Color32::RED, message);
            return;
        }
        if let Some(rx) = &self.picker {
            match rx.try_recv() {
                Ok(res) => {
                    self.picker = None;
                    match res {
                        Ok(Dialog::Import(data)) => self.preview = Some(data),
                        Ok(Dialog::Exported) => self.exported = true,
                        Ok(Dialog::File(path)) => {
                            if let Some((_, r)) = &mut self.draft {
                                r.target = path;
                            }
                        }
                        Err(err) => self.error = Some(err.to_string()),
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.picker = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(err) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, err);
        }
        if let Some(import) = &self.preview {
            let mut append = false;
            let mut replace = false;
            let mut cancel = false;
            ui.horizontal(|ui| {
                ui.strong(format!(
                    "{} {}   {} {}",
                    t("farx-ready"),
                    import.config.rules.len(),
                    t("farx-skipped"),
                    import.skipped.len()
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    cancel = ui.button(t("rules-cancel")).clicked();
                    ui.add_enabled_ui(!import.config.rules.is_empty(), |ui| {
                        replace = ui.add(danger_button(ui, t("farx-replace"))).clicked();
                        append = ui.add(primary_button(ui, t("farx-append"))).clicked();
                    });
                });
            });
            ui.add_space(2.0);
            ui.weak(t("farx-review"));
            ui.separator();
            if !import.skipped.is_empty() {
                egui::Frame::group(ui.style())
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        for message in &import.skipped {
                            ui.colored_label(ui.visuals().error_fg_color, message);
                        }
                    });
                ui.add_space(6.0);
            }
            let row_h = ui.spacing().interact_size.y;
            for (idx, rule) in import.config.rules.iter().enumerate() {
                row_frame(ui, idx).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        left_cell(ui, 18.0, row_h, if rule.enabled { "✓" } else { "–" }, false);
                        left_cell(ui, 38.0, row_h, rule.method.label(), false);
                        left_cell(ui, 82.0, row_h, &t(rule.mode.label()), false);
                        let col_w = ((ui.available_width() - 26.0) * 0.5).max(40.0);
                        left_cell(ui, col_w, row_h, &rule.source, true);
                        ui.weak("→");
                        left_cell(ui, col_w, row_h, &rule.target, true);
                    });
                });
            }
            cancel |= ui.input(|input| input.key_pressed(Key::Escape));
            if append {
                config.rules.extend(import.config.rules.clone());
                self.apply(config);
            } else if replace {
                self.apply(import.config.clone());
            } else if cancel {
                self.preview = None;
                self.error = None;
            }
            return;
        }
        if let Some((index, rule)) = &mut self.draft {
            let mut save = false;
            let mut cancel = false;
            let mut browse = false;
            ui.horizontal(|ui| {
                ui.strong(t(if index.is_some() {
                    "rules-edit"
                } else {
                    "rules-new-title"
                }));
                ui.add_space(6.0);
                ui.checkbox(&mut rule.enabled, t("rules-enabled"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("×").on_hover_text(t("monitor-close")).clicked() {
                        cancel = true;
                    }
                });
            });
            ui.add_space(6.0);
            egui::Frame::group(ui.style())
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(t("rules-section-match"));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.checkbox(&mut rule.match_query, t("rules-query"));
                            ui.separator();
                            for method in [Method::Any, Method::Post, Method::Get] {
                                ui.selectable_value(&mut rule.method, method, method.label());
                            }
                        });
                    });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        for mode in [
                            MatchMode::Auto,
                            MatchMode::Exact,
                            MatchMode::Contains,
                            MatchMode::Wildcard,
                            MatchMode::Regex,
                        ] {
                            ui.selectable_value(&mut rule.mode, mode, t(mode.label()));
                        }
                    });
                    ui.add_space(6.0);
                    ui.add(
                        TextEdit::singleline(&mut rule.source)
                            .hint_text(rule.mode.hint())
                            .desired_width(f32::INFINITY),
                    );
                });
            ui.add_space(8.0);
            egui::Frame::group(ui.style())
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(t("rules-section-action"));
                        ui.separator();
                        let previous = rule.action;
                        ui.selectable_value(&mut rule.action, Action::Rewrite, t("rules-rewrite"));
                        ui.selectable_value(&mut rule.action, Action::File, t("rules-file"));
                        if previous != rule.action {
                            rule.target.clear();
                            self.picker = None;
                        }
                    });
                    ui.add_space(6.0);
                    let hint = if rule.action == Action::Rewrite {
                        "https://example.com/2/$1"
                    } else {
                        r"D:\sync\seer2.61.com\$1"
                    };
                    if rule.action == Action::File {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            browse = ui
                                .add_enabled(
                                    self.picker.is_none(),
                                    egui::Button::new(t("rules-browse")),
                                )
                                .clicked();
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        TextEdit::singleline(&mut rule.target)
                                            .hint_text(hint)
                                            .desired_width(ui.available_width()),
                                    );
                                },
                            );
                        });
                    } else {
                        ui.add(
                            TextEdit::singleline(&mut rule.target)
                                .hint_text(hint)
                                .desired_width(f32::INFINITY),
                        );
                    }
                });
            ui.add_space(10.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                cancel |= ui.button(t("rules-cancel")).clicked();
                save = ui.add(primary_button(ui, t("rules-save"))).clicked();
            });
            cancel |= ui.input(|input| input.key_pressed(Key::Escape));
            if save {
                if rule.enabled
                    && rule.action == Action::File
                    && !group_reference().is_match(&rule.target)
                    && !std::path::Path::new(rule.target.trim()).is_file()
                {
                    self.error = Some(t("rules-missing").into_owned());
                    return;
                }
                if let Some(i) = *index {
                    config.rules[i] = rule.clone();
                } else {
                    config.rules.push(rule.clone());
                }
                self.apply(config);
            } else if cancel {
                self.draft = None;
                self.error = None;
                self.picker = None;
            } else if browse {
                self.dialog(|| {
                    Some(Ok(Dialog::File(
                        rfd::FileDialog::new().pick_file()?.display().to_string(),
                    )))
                });
            }
            return;
        }
        let mut changed = false;
        let mut delete = None;
        let mut reorder = None;
        let count = config.rules.len();
        ui.horizontal(|ui| {
            changed = ui
                .checkbox(&mut config.enabled, t("rules-master"))
                .changed();
            if count > 0 {
                ui.weak(format!("({count})"));
            }
            if self.exported {
                ui.weak(t("farx-done"));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(self.picker.is_none(), |ui| {
                    if ui.add(primary_button(ui, t("rules-new"))).clicked() {
                        self.start("", "GET", Action::Rewrite);
                    }
                    if ui
                        .add_enabled(count > 0, egui::Button::new(t("farx-export")))
                        .clicked()
                    {
                        let data = config.clone();
                        self.dialog(move || {
                            let mut path = rfd::FileDialog::new()
                                .add_filter("Fiddler Classic", &["farx"])
                                .set_file_name("Seer2.farx")
                                .save_file()?;
                            if path.extension().is_none() {
                                path.set_extension("farx");
                            }
                            Some(farx::save(&path, &data).map(|_| Dialog::Exported))
                        });
                    }
                    if ui.button(t("farx-import")).clicked() {
                        self.dialog(|| {
                            Some(
                                farx::load(
                                    &rfd::FileDialog::new()
                                        .add_filter("Fiddler Classic", &["farx"])
                                        .pick_file()?,
                                )
                                .map(Dialog::Import),
                            )
                        });
                    }
                });
            });
        });
        ui.separator();
        if config.rules.is_empty() {
            ui.add_space(6.0);
            ui.weak(t("rules-empty"));
            return;
        }
        let row_h = ui.spacing().interact_size.y;
        egui::Frame::NONE
            .inner_margin(Margin::symmetric(4, 2))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(24.0);
                    left_cell(ui, 40.0, row_h, &t("network-monitor-method"), false);
                    left_cell(ui, 88.0, row_h, &t("rules-col-match"), false);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.weak(t("rules-col-actions"));
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.weak(format!(
                                "{} → {}",
                                t("rules-col-source"),
                                t("rules-col-target")
                            ));
                        });
                    });
                });
            });
        ui.separator();
        for (i, rule) in config.rules.iter_mut().enumerate() {
            ui.push_id(i, |ui| {
                row_frame(ui, i).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        changed |= ui.checkbox(&mut rule.enabled, "").changed();
                        left_cell(ui, 40.0, row_h, rule.method.label(), false);
                        let mode_text = format!(
                            "{}{}",
                            t(rule.mode.label()),
                            if rule.match_query { " +?" } else { "" }
                        );
                        left_cell(ui, 88.0, row_h, &mode_text, false);
                        // Allocate the localized actions from the right first. Only the
                        // two paths may shrink, regardless of button or font metrics.
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(danger_button(ui, t("rules-delete"))).clicked() {
                                delete = Some(i);
                            }
                            if ui.button(t("rules-edit-action")).clicked() {
                                self.draft = Some((Some(i), rule.clone()));
                                self.error = None;
                            }
                            if ui
                                .add_enabled(
                                    i + 1 < count,
                                    egui::Button::new("↓").min_size(egui::vec2(22.0, 0.0)),
                                )
                                .on_hover_text(t("rules-move-down"))
                                .clicked()
                            {
                                reorder = Some((i, i + 1));
                            }
                            if ui
                                .add_enabled(
                                    i > 0,
                                    egui::Button::new("↑").min_size(egui::vec2(22.0, 0.0)),
                                )
                                .on_hover_text(t("rules-move-up"))
                                .clicked()
                            {
                                reorder = Some((i, i - 1));
                            }
                            ui.separator();
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let col_w = ((ui.available_width() - 26.0) * 0.5).max(32.0);
                                    left_cell(ui, col_w, row_h, &rule.source, true);
                                    ui.weak("→");
                                    left_cell(ui, col_w, row_h, &rule.target, true);
                                },
                            );
                        });
                    });
                });
            });
        }
        if let Some((a, b)) = reorder {
            config.rules.swap(a, b);
            changed = true;
        }
        if let Some(i) = delete {
            config.rules.remove(i);
            changed = true;
        }
        if changed {
            self.apply(config);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Pos2, RawInput, Rect, Shape, vec2};

    #[test]
    fn rule_actions_stay_visible_and_clickable() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut rule = Rule::new("/seer2/res/login/moreUserLogin.swf", Action::Rewrite);
        rule.target = format!(
            "https://example.com/{}/replacement.swf",
            "long-path/".repeat(20)
        );
        for (locale, scale, width, rows) in [
            ("zh-CN", 1.5, 830., 1),
            ("zh-CN", 1.5, 620., 28),
            ("en-US", 1., 620., 28),
            ("en-US", 1.5, 830., 1),
            ("zh-CN", 1., 1050., 1),
        ] {
            let locale = locale.parse::<LanguageIdentifier>()?;
            let ctx = egui::Context::default();
            let store = RuleStore::open(dir.path().join("test-rules.json"));
            store.save(Config {
                enabled: true,
                rules: vec![rule.clone(); rows],
            })?;
            let mut editor = RuleEditor::new(store.clone());
            let mut render = |events| {
                let mut input = RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 320.))),
                    ..Default::default()
                };
                input
                    .viewports
                    .entry(egui::ViewportId::ROOT)
                    .or_default()
                    .native_pixels_per_point = Some(scale);
                let mut out = ctx.run_ui(input, |ui| {
                    egui::Frame::NONE.inner_margin(8).show(ui, |ui| {
                        editor.show(&locale, ui);
                    });
                });
                out.textures_delta.clear();
                out
            };
            render(vec![]);
            for _ in 0..16 {
                render(vec![]);
            }
            let out = render(vec![]);
            let mut right = 0.;
            let mut delete = Pos2::ZERO;
            for caption in [
                "↑",
                "↓",
                text(&locale, "rules-edit-action").as_ref(),
                text(&locale, "rules-delete").as_ref(),
            ] {
                let rect = out
                    .shapes
                    .iter()
                    .find_map(|item| match &item.shape {
                        Shape::Text(t) if t.galley.text() == caption => {
                            Some(Rect::from_min_size(t.pos, t.galley.size()))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing {caption} at {width}"));
                assert!(
                    rect.left() >= right
                        && rect.right() <= width - 8.0 - if rows > 1 { 10.0 } else { 0.0 },
                    "{caption} {rect:?} at {width} / {scale}"
                );
                right = rect.right();
                delete = rect.center();
            }
            // Click only the throwaway store to check that the row's hit box is reachable.
            render(vec![Event::PointerMoved(delete)]);
            for pressed in [true, false] {
                render(vec![Event::PointerButton {
                    pos: delete,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                }]);
            }
            assert_eq!(store.snapshot().rules.len(), rows - 1);
        }
        Ok(())
    }
}
