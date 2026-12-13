use crate::locale::text;
use crate::resource_rules::{Action, RuleStore};
use crate::rule_editor::RuleEditor;
use crate::seer2_virtual_http::{
    NetworkRequestRecord, NetworkRequestSource, seer2_network_monitor,
};
use anyhow::{Context as _, Result};
use chrono::{DateTime, Local, Utc};
use egui::{Color32, Label, Sense, TextWrapMode, ViewportId};
use egui_extras::{Column, TableBuilder};
use ruffle_desktop::gui::{ThemePreference, load_system_fonts};
use ruffle_render_wgpu::descriptors::Descriptors;
use std::sync::Arc;
use std::time::{Duration, Instant};
use unic_langid::LanguageIdentifier;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::window::{Theme, Window, WindowAttributes, WindowId};

const REFRESH_INTERVAL: Duration = Duration::from_millis(250);

/// A standalone native window that displays Seer2 virtual HTTP traffic.
pub(crate) struct NetworkMonitorWindow {
    window: Arc<Window>,
    descriptors: Arc<Descriptors>,
    surface: wgpu::Surface<'static>,
    surface_format: wgpu::TextureFormat,
    size: PhysicalSize<u32>,
    egui_winit: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    locale: LanguageIdentifier,
    theme_preference: ThemePreference,
    view: NetworkMonitorView,
    next_refresh: Instant,
}

impl NetworkMonitorWindow {
    pub(crate) fn new(
        event_loop: &ActiveEventLoop,
        descriptors: Arc<Descriptors>,
        font_database: &fontdb::Database,
        locale: LanguageIdentifier,
        theme_preference: ThemePreference,
        rules: RuleStore,
    ) -> Result<Self> {
        let window = Arc::new(
            event_loop
                .create_window(
                    WindowAttributes::default()
                        .with_title(text(&locale, "network-monitor-title"))
                        .with_window_icon(crate::load_app_icon())
                        .with_inner_size(LogicalSize::new(1_050, 560))
                        .with_min_inner_size(LogicalSize::new(620, 320)),
                )
                .context("failed to create the network monitor window")?,
        );
        let surface = descriptors
            .wgpu_instance
            .create_surface(window.clone())
            .context("failed to create the network monitor surface")?;
        let capabilities = surface.get_capabilities(&descriptors.adapter);
        let surface_format = [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Bgra8Unorm,
        ]
        .into_iter()
        .find(|format| capabilities.formats.contains(format))
        .or_else(|| capabilities.formats.first().copied())
        .context("the network monitor surface has no supported formats")?;
        let size = window.inner_size();
        configure_surface(&surface, &descriptors, surface_format, size);

        let egui_context = egui::Context::default();
        let mut fonts = load_system_fonts(font_database, locale.clone());
        // Use the same CJK fallback chain for monospaced headers and XML bodies.
        let fallback = fonts.families[&egui::FontFamily::Proportional].clone();
        let mono = fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default();
        for name in fallback {
            if !mono.contains(&name) {
                mono.push(name);
            }
        }
        egui_context.set_fonts(fonts);
        apply_theme(&egui_context, window.theme(), theme_preference);
        egui_extras::install_image_loaders(&egui_context);
        let mut egui_winit = egui_winit::State::new(
            egui_context,
            ViewportId::ROOT,
            window.as_ref(),
            None,
            None,
            None,
        );
        egui_winit.set_max_texture_side(descriptors.limits.max_texture_dimension_2d as usize);
        let egui_renderer = egui_wgpu::Renderer::new(
            &descriptors.device,
            surface_format,
            egui_wgpu::RendererOptions {
                msaa_samples: 1,
                depth_stencil_format: None,
                dithering: false,
                predictable_texture_filtering: false,
            },
        );

        window.request_redraw();
        Ok(Self {
            window,
            descriptors,
            surface,
            surface_format,
            size,
            egui_winit,
            egui_renderer,
            locale,
            theme_preference,
            view: NetworkMonitorView::new(rules),
            next_refresh: Instant::now() + REFRESH_INTERVAL,
        })
    }

    pub(crate) fn id(&self) -> WindowId {
        self.window.id()
    }

    pub(crate) fn focus(&self) {
        self.window.set_visible(true);
        self.window.set_minimized(false);
        self.window.focus_window();
        self.window.request_redraw();
    }

    pub(crate) fn window_event(&mut self, event: &WindowEvent) {
        if let WindowEvent::RedrawRequested = event {
            self.render();
            return;
        }

        if let WindowEvent::Resized(size) = event
            && size.width > 0
            && size.height > 0
        {
            self.size = *size;
            configure_surface(
                &self.surface,
                &self.descriptors,
                self.surface_format,
                self.size,
            );
        }
        if let WindowEvent::ThemeChanged(theme) = event {
            apply_theme(
                self.egui_winit.egui_ctx(),
                Some(*theme),
                self.theme_preference,
            );
        }

        let response = self.egui_winit.on_window_event(&self.window, event);
        if response.repaint {
            self.window.request_redraw();
        }
    }

    /// Refresh periodically so requests completed in the player appear without
    /// requiring mouse movement inside this window.
    pub(crate) fn about_to_wait(&mut self) -> Instant {
        let now = Instant::now();
        if now >= self.next_refresh {
            self.window.request_redraw();
            self.next_refresh = now + REFRESH_INTERVAL;
        }
        self.next_refresh
    }

    fn render(&mut self) {
        if self.size.width == 0 || self.size.height == 0 {
            return;
        }

        let surface_texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                configure_surface(
                    &self.surface,
                    &self.descriptors,
                    self.surface_format,
                    self.size,
                );
                return;
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => return,
            wgpu::CurrentSurfaceTexture::Validation => {
                tracing::error!("Network monitor surface failed validation");
                return;
            }
        };

        let raw_input = self.egui_winit.take_egui_input(&self.window);
        let context = self.egui_winit.egui_ctx().clone();
        let locale = &self.locale;
        let view = &mut self.view;
        let mut full_output = context.run_ui(raw_input, |ui| {
            ui.painter()
                .rect_filled(ui.max_rect(), 0.0, ui.visuals().panel_fill);
            egui::Frame::NONE.inner_margin(8).show(ui, |ui| {
                view.show(locale, ui);
            });
        });
        self.egui_winit
            .handle_platform_output(&self.window, full_output.platform_output);
        let clipped_primitives =
            context.tessellate(full_output.shapes, full_output.pixels_per_point);
        let screen_descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.size.width, self.size.height],
            pixels_per_point: self.window.scale_factor() as f32,
        };
        let mut encoder =
            self.descriptors
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("network monitor egui encoder"),
                });

        for (id, image_deltas) in full_output.textures_delta.set.drain() {
            for image_delta in &image_deltas {
                self.egui_renderer.update_texture(
                    &self.descriptors.device,
                    &self.descriptors.queue,
                    id,
                    image_delta,
                );
            }
        }
        let mut command_buffers = self.egui_renderer.update_buffers(
            &self.descriptors.device,
            &self.descriptors.queue,
            &mut encoder,
            &clipped_primitives,
            &screen_descriptor,
        );
        {
            let surface_view = surface_texture.texture.create_view(&Default::default());
            let mut render_pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &surface_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    label: Some("network_monitor_egui_render"),
                    ..Default::default()
                })
                .forget_lifetime();
            self.egui_renderer
                .render(&mut render_pass, &clipped_primitives, &screen_descriptor);
        }
        command_buffers.push(encoder.finish());
        self.descriptors.queue.submit(command_buffers);
        for id in full_output.textures_delta.free.drain() {
            self.egui_renderer.free_texture(&id);
        }
        self.window.pre_present_notify();
        self.descriptors.queue.present(surface_texture);
        self.next_refresh = Instant::now() + REFRESH_INTERVAL;
    }
}

fn configure_surface(
    surface: &wgpu::Surface<'_>,
    descriptors: &Descriptors,
    format: wgpu::TextureFormat,
    size: PhysicalSize<u32>,
) {
    surface.configure(
        &descriptors.device,
        &wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: Default::default(),
            desired_maximum_frame_latency: 2,
            alpha_mode: Default::default(),
            view_formats: Default::default(),
        },
    );
}

fn apply_theme(context: &egui::Context, system_theme: Option<Theme>, preference: ThemePreference) {
    let theme = match preference {
        ThemePreference::Light => Some(Theme::Light),
        ThemePreference::Dark => Some(Theme::Dark),
        ThemePreference::System => system_theme,
    };
    if let Some(theme) = theme {
        context.set_theme(match theme {
            Theme::Light => egui::Theme::Light,
            Theme::Dark => egui::Theme::Dark,
        });
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Detail {
    #[default]
    Overview,
    RequestHeaders,
    RequestBody,
    ResponseHeaders,
    ResponseBody,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Requests,
    Rules,
    Help,
}

struct NetworkMonitorView {
    page: Page,
    editor: RuleEditor,
    filter: String,
    selected_request: Option<u64>,
    detail: Detail,
    hex: Option<bool>,
    detail_height: Option<f32>,
    splitter_offset: Option<f32>,
}

impl NetworkMonitorView {
    fn new(rules: RuleStore) -> Self {
        Self {
            page: Page::Requests,
            editor: RuleEditor::new(rules),
            filter: String::new(),
            selected_request: None,
            detail: Detail::default(),
            hex: None,
            detail_height: None,
            splitter_offset: None,
        }
    }

    fn show(&mut self, locale: &LanguageIdentifier, ui: &mut egui::Ui) {
        let t = |id: &'static str| text(locale, id);
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.page, Page::Requests, t("rules-requests"));
            ui.selectable_value(&mut self.page, Page::Rules, t("rules-title"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.selectable_value(&mut self.page, Page::Help, t("monitor-help"));
            });
        });
        ui.separator();
        match self.page {
            Page::Help => {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.set_max_width(ui.available_width().min(760.0));
                    for (heading, messages) in [(
                        "rules-title",
                        &[
                            "rules-help",
                            "help-match",
                            "help-order",
                            "rules-rewrite-help",
                        ][..],
                    )] {
                        ui.strong(t(heading));
                        ui.add_space(2.0);
                        for &message in messages {
                            ui.label(t(message));
                        }
                        ui.add_space(10.0);
                    }
                    egui::Frame::group(ui.style())
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.strong(t("help-examples"));
                            ui.add_space(2.0);
                            ui.label(t("help-input"));
                            ui.code("http://seer2.client/seer2/res/pet/516.swf?v=123");
                            for (expr, target, key) in [
                                ("/seer2/", "http://example.com/2", "example-fixed"),
                                ("/seer2/(.*)", "http://example.com/2/$1", "example-url"),
                                (
                                    r"regex:/seer2/res/([^/]+)/(\d+)\.swf",
                                    "https://example.com/$2/$1.swf",
                                    "example-groups",
                                ),
                                (
                                    "regex:/seer2/(.*)",
                                    r"D:\sync\seer2.61.com\$1",
                                    "example-file",
                                ),
                            ] {
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.code(expr);
                                    ui.label("→");
                                    ui.code(target);
                                });
                                ui.weak(t(key));
                            }
                        });
                    for (heading, messages) in [
                        ("farx-import", ["help-farx", "help-limit"]),
                        ("rules-requests", ["help-details", "help-privacy"]),
                    ] {
                        ui.add_space(10.0);
                        ui.strong(t(heading));
                        ui.add_space(2.0);
                        for key in messages {
                            ui.label(t(key));
                        }
                    }
                    ui.add_space(10.0);
                    let config_path = self.editor.config_path();
                    ui.horizontal(|ui| {
                        ui.strong(t("help-config"));
                        if ui.button(t("monitor-copy-path")).clicked() {
                            ui.ctx().copy_text(config_path.clone());
                        }
                    });
                    ui.add(
                        Label::new(egui::RichText::new(&config_path).monospace())
                            .selectable(true)
                            .wrap(),
                    );
                });
                return;
            }
            Page::Rules => {
                self.editor.show(locale, ui);
                return;
            }
            Page::Requests => {}
        }
        let records = seer2_network_monitor().snapshot();
        self.requests(locale, ui, &records);
    }

    fn requests(
        &mut self,
        locale: &LanguageIdentifier,
        ui: &mut egui::Ui,
        records: &[Arc<NetworkRequestRecord>],
    ) {
        let t = |id: &'static str| text(locale, id);
        let old_filter = self.filter.clone();
        let filter = self.filter.trim().to_lowercase();
        let visible: Vec<_> = records
            .iter()
            .rev()
            .filter(|record| request_matches(record, &filter))
            .collect();
        let failed = visible
            .iter()
            .filter(|record| {
                record.source == NetworkRequestSource::Error
                    || record.status.is_some_and(|status| status >= 400)
            })
            .count();
        ui.horizontal(|ui| {
            let right_reserve = if failed > 0 { 165.0 } else { 95.0 };
            let input_width = (ui.available_width() - right_reserve - 64.0).clamp(140.0, 440.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .desired_width(input_width)
                    .hint_text(t("network-monitor-filter")),
            );
            if ui.button(t("network-monitor-clear")).clicked() {
                seer2_network_monitor().clear();
                self.selected_request = None;
                self.hex = None;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if failed > 0 {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!("{} {}", t("network-monitor-failed"), failed),
                    );
                }
                ui.weak(format!("{} / {}", visible.len(), records.len()));
            });
        });
        ui.separator();
        if let Some(id) = self.selected_request {
            if let Some(record) = visible.iter().find(|record| record.id == id) {
                self.split_details(locale, ui, record);
            } else {
                self.selected_request = None;
            }
        }

        let row_height = egui::TextStyle::Body
            .resolve(ui.style())
            .size
            .max(ui.spacing().interact_size.y);
        // Clip table paint AND interactions to the remaining area. Egui's
        // minimum scroll height and fractional rows can extend past the splitter.
        let mut bounds = ui.available_rect_before_wrap();
        bounds.max.y -= 2.0;
        ui.shrink_clip_rect(bounds);
        let mut table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .min_scrolled_height(0.0)
            .max_scroll_height((bounds.height() - 26.0).max(0.0))
            .column(Column::exact(56.0))
            .column(Column::exact(58.0))
            .column(Column::exact(82.0))
            .column(Column::exact(92.0))
            .column(Column::exact(74.0))
            .column(Column::remainder());
        if old_filter != self.filter {
            table = table.vertical_scroll_offset(0.0);
        }
        table
            .header(22.0, |mut header| {
                table_header(&mut header, locale, "network-monitor-method");
                table_header(&mut header, locale, "network-monitor-status");
                table_header(&mut header, locale, "network-monitor-source");
                table_header(&mut header, locale, "network-monitor-time");
                table_header(&mut header, locale, "network-monitor-size");
                table_header(&mut header, locale, "network-monitor-url");
            })
            .body(|body| {
                body.rows(row_height, visible.len(), |mut row| {
                    let record = visible[row.index()];
                    row.set_selected(self.selected_request == Some(record.id));
                    row.col(|ui| {
                        ui.label(&record.method);
                    });
                    row.col(|ui| {
                        let status = record
                            .status
                            .map_or_else(|| "-".to_string(), |value| value.to_string());
                        ui.colored_label(status_color(record), status);
                    });
                    row.col(|ui| {
                        ui.label(record.source.as_str());
                    });
                    row.col(|ui| {
                        ui.label(format_duration(record.duration_millis));
                    });
                    row.col(|ui| {
                        ui.label(format_bytes(record.response_bytes));
                    });
                    row.col(|ui| {
                        ui.add(
                            Label::new(&record.url)
                                .selectable(false)
                                .wrap_mode(TextWrapMode::Truncate),
                        )
                        .on_hover_text(&record.url);
                    });
                    let response = row.response();
                    if response.clicked() || response.secondary_clicked() {
                        if self.selected_request != Some(record.id) {
                            self.hex = None;
                        }
                        self.selected_request = Some(record.id);
                    }
                    if self.selected_request == Some(record.id) {
                        response.context_menu(|ui| {
                            if ui.button(t("monitor-copy-url")).clicked() {
                                ui.ctx().copy_text(record.url.clone());
                                ui.close();
                            }
                            ui.separator();
                            if self.rule_actions(locale, ui, record) {
                                ui.close();
                            }
                        });
                    }
                });
            });
    }

    fn split_details(
        &mut self,
        locale: &LanguageIdentifier,
        ui: &mut egui::Ui,
        record: &NetworkRequestRecord,
    ) {
        use egui::{Event, PointerButton};
        let area = ui.available_rect_before_wrap();
        let max = (area.height() - 95.0).max(112.0);
        let mut height = self
            .detail_height
            .unwrap_or(area.height() * 0.48)
            .clamp(112.0, max);
        let grip = |h: f32| {
            egui::Rect::from_min_size(
                egui::pos2(area.left(), area.bottom() - h),
                egui::vec2(area.width(), 10.0),
            )
        };
        let start = grip(height);
        // Windows can batch press, move and release between redraws. Read in
        // order so short drags also resize the panel on the release frame.
        ui.input(|input| {
            for event in &input.events {
                match event {
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        ..
                    } => {
                        self.splitter_offset = start.contains(*pos).then_some(pos.y - start.top());
                    }
                    Event::PointerMoved(pos)
                    | Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: false,
                        ..
                    } => {
                        if let Some(offset) = self.splitter_offset {
                            height = (area.bottom() - pos.y + offset).clamp(112.0, max);
                            self.detail_height = Some(height);
                            if matches!(event, Event::PointerButton { .. }) {
                                self.splitter_offset = None;
                            }
                        }
                    }
                    Event::PointerGone | Event::WindowFocused(false) => self.splitter_offset = None,
                    _ => {}
                }
            }
        });
        egui::Panel::bottom("network-details")
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .exact_size(height)
            .show(ui, |ui| {
                ui.take_available_height();
                let (rect, response) = ui.allocate_exact_size(grip(height).size(), Sense::drag());
                let active = response.hovered() || self.splitter_offset.is_some();
                if active {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                }
                let color = if active {
                    ui.visuals().selection.stroke.color
                } else {
                    ui.visuals().weak_text_color()
                };
                ui.painter().hline(
                    rect.x_range(),
                    rect.center().y,
                    ui.visuals().widgets.noninteractive.bg_stroke,
                );
                ui.painter().rect_filled(
                    egui::Rect::from_center_size(rect.center(), egui::vec2(46.0, 3.0)),
                    1.5,
                    color,
                );
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(6, 0))
                    .show(ui, |ui| self.details(locale, ui, record));
            });
    }

    fn details(
        &mut self,
        locale: &LanguageIdentifier,
        ui: &mut egui::Ui,
        record: &NetworkRequestRecord,
    ) {
        let t = |id: &'static str| text(locale, id);
        ui.horizontal(|ui| {
            for (tab, key) in [
                (Detail::Overview, "monitor-overview"),
                (Detail::RequestHeaders, "monitor-request-headers"),
                (Detail::RequestBody, "monitor-request-body"),
                (Detail::ResponseHeaders, "monitor-response-headers"),
                (Detail::ResponseBody, "monitor-response-body"),
            ] {
                if ui.selectable_value(&mut self.detail, tab, t(key)).changed() {
                    self.hex = None;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("×").on_hover_text(t("monitor-close")).clicked() {
                    self.selected_request = None;
                    self.hex = None;
                }
            });
        });
        ui.separator();
        let scroll = egui::ScrollArea::vertical()
            .min_scrolled_height(0.0)
            .id_salt(("detail", self.detail, record.id));
        if self.detail == Detail::Overview {
            scroll.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(&record.method);
                    if let Some(status) = record.status {
                        ui.colored_label(status_color(record), status.to_string());
                    }
                    ui.weak(record.source.as_str());
                    ui.weak(format_duration(record.duration_millis));
                    if let Some(bytes) = record.response_bytes {
                        ui.weak(format_bytes(Some(bytes)));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        self.rule_actions_rtl(locale, ui, record);
                        if ui.button(t("monitor-copy-url")).clicked() {
                            ui.ctx().copy_text(record.url.clone());
                        }
                    });
                });
                ui.add_space(6.0);
                egui::Grid::new(("overview-grid", record.id))
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.strong(t("network-monitor-url"));
                        ui.add(Label::new(&record.url).selectable(true).wrap());
                        ui.end_row();
                        if let Some(upstream) = &record.upstream_url {
                            let key = if matches!(
                                record.source,
                                NetworkRequestSource::FileRule | NetworkRequestSource::Rewrite
                            ) {
                                "rules-target"
                            } else {
                                "network-monitor-upstream"
                            };
                            ui.strong(t(key));
                            ui.add(Label::new(upstream).selectable(true).wrap());
                            ui.end_row();
                        }
                        ui.strong(t("network-monitor-started"));
                        ui.label(format_started_at(record.started_at_millis));
                        ui.end_row();
                        if let Some(error) = &record.error {
                            ui.strong(t("network-monitor-error"));
                            ui.add(
                                Label::new(
                                    egui::RichText::new(error).color(ui.visuals().error_fg_color),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                            ui.end_row();
                        }
                    });
            });
            return;
        }
        let request = matches!(self.detail, Detail::RequestHeaders | Detail::RequestBody);
        if !request && record.source == NetworkRequestSource::Pending {
            ui.weak(t("network-monitor-pending"));
            return;
        }
        if !request && let Some(err) = &record.error {
            scroll.show(ui, |ui| ui.colored_label(ui.visuals().error_fg_color, err));
            return;
        }
        let Some(preview) = (if request {
            &record.request
        } else {
            &record.response
        }) else {
            ui.weak(t("monitor-expired"));
            return;
        };
        let headers = matches!(
            self.detail,
            Detail::RequestHeaders | Detail::ResponseHeaders
        );
        if headers && preview.headers.is_empty() {
            ui.weak(t(if request {
                "monitor-no-request-headers"
            } else {
                "monitor-no-response-headers"
            }));
            return;
        }
        if !headers && preview.body.is_empty() {
            ui.weak(t("monitor-empty"));
            return;
        }
        let mut hex = self.hex.unwrap_or(preview.binary);
        let mut copy = false;
        ui.horizontal(|ui| {
            if !headers {
                ui.selectable_value(&mut hex, false, t("monitor-text"));
                ui.selectable_value(&mut hex, true, "Hex");
                self.hex = Some(hex);
                let shown = format_bytes(Some(preview.body.len()));
                if preview.len > preview.body.len() {
                    ui.weak(format!(
                        "{} {} / {}",
                        t("monitor-preview"),
                        shown,
                        format_bytes(Some(preview.len))
                    ));
                } else {
                    ui.weak(shown);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                copy = ui.button(t("monitor-copy")).clicked();
            });
        });
        if !headers && hex {
            let rows = preview.body.chunks(16);
            if copy {
                ui.ctx().copy_text(
                    rows.clone()
                        .enumerate()
                        .map(|(i, r)| hex_line(i, r))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            let height = ui.text_style_height(&egui::TextStyle::Monospace);
            scroll.id_salt(("hex", record.id, self.detail)).show_rows(
                ui,
                height,
                rows.len(),
                |ui, range| {
                    for i in range {
                        let start = i * 16;
                        ui.monospace(hex_line(
                            i,
                            &preview.body[start..(start + 16).min(preview.body.len())],
                        ));
                    }
                },
            );
        } else {
            let content = if headers {
                std::borrow::Cow::Borrowed(preview.headers.as_str())
            } else {
                String::from_utf8_lossy(&preview.body)
            };
            if copy {
                ui.ctx().copy_text(content.to_string());
            }
            scroll.show(ui, |ui| {
                ui.add(
                    Label::new(egui::RichText::new(content.as_ref()).monospace())
                        .selectable(true)
                        .wrap(),
                );
            });
        }
    }

    fn rule_actions(
        &mut self,
        locale: &LanguageIdentifier,
        ui: &mut egui::Ui,
        record: &NetworkRequestRecord,
    ) -> bool {
        for (key, action) in [
            ("rules-file-action", Action::File),
            ("rules-rewrite", Action::Rewrite),
        ] {
            if ui.button(text(locale, key)).clicked() {
                self.editor.start(&record.url, &record.method, action);
                self.page = Page::Rules;
                return true;
            }
        }
        false
    }

    fn rule_actions_rtl(
        &mut self,
        locale: &LanguageIdentifier,
        ui: &mut egui::Ui,
        record: &NetworkRequestRecord,
    ) {
        for (key, action) in [
            ("rules-rewrite", Action::Rewrite),
            ("rules-file-action", Action::File),
        ] {
            if ui.button(text(locale, key)).clicked() {
                self.editor.start(&record.url, &record.method, action);
                self.page = Page::Rules;
            }
        }
    }
}

fn hex_line(row: usize, data: &[u8]) -> String {
    use std::fmt::Write;
    let mut bytes = String::new();
    for b in data {
        let _ = write!(bytes, "{b:02X} ");
    }
    let ascii: String = data
        .iter()
        .map(|&v| {
            if v.is_ascii_graphic() || v == b' ' {
                v as char
            } else {
                '.'
            }
        })
        .collect();
    format!("{:08X}  {bytes:48} {ascii}", row * 16)
}

fn table_header(
    header: &mut egui_extras::TableRow<'_, '_>,
    locale: &LanguageIdentifier,
    label: &'static str,
) {
    header.col(|ui| {
        ui.strong(text(locale, label));
    });
}

fn request_matches(record: &NetworkRequestRecord, filter: &str) -> bool {
    filter.is_empty()
        || record.url.to_lowercase().contains(filter)
        || record.method.to_lowercase().contains(filter)
        || record.source.as_str().to_lowercase().contains(filter)
        || record
            .status
            .is_some_and(|status| status.to_string().contains(filter))
        || record
            .upstream_url
            .as_ref()
            .is_some_and(|url| url.to_lowercase().contains(filter))
}

fn status_color(record: &NetworkRequestRecord) -> Color32 {
    match record.status {
        Some(200..=299) => Color32::from_rgb(80, 190, 110),
        Some(400..) | None if record.source == NetworkRequestSource::Error => Color32::RED,
        Some(300..=399) => Color32::YELLOW,
        Some(400..) => Color32::RED,
        _ => Color32::GRAY,
    }
}

fn format_duration(duration_millis: Option<u128>) -> String {
    duration_millis.map_or_else(
        || "Pending".to_string(),
        |duration| {
            if duration < 1_000 {
                format!("{duration} ms")
            } else {
                format!("{:.2} s", duration as f64 / 1_000.0)
            }
        },
    )
}

fn format_bytes(bytes: Option<usize>) -> String {
    bytes.map_or_else(
        || "-".to_string(),
        |bytes| {
            if bytes < 1_024 {
                format!("{bytes} B")
            } else if bytes < 1024 * 1024 {
                format!("{:.1} KiB", bytes as f64 / 1024.0)
            } else {
                format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
            }
        },
    )
}

fn format_started_at(started_at_millis: u128) -> String {
    i64::try_from(started_at_millis)
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map(|timestamp| {
            timestamp
                .with_timezone(&Local)
                .format("%H:%M:%S%.3f")
                .to_string()
        })
        .unwrap_or_else(|| "-".to_string())
}

// Exercise the real table, splitter and preview without a native window or GPU.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::seer2_virtual_http::HttpPreview;
    use egui::{Event, Pos2, RawInput, Rect, Shape, pos2, vec2};

    #[test]
    fn scrolling_and_resizing_keep_rows_above_detail_tabs() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let locale = "zh-CN".parse::<LanguageIdentifier>()?;
        let body = Arc::new(HttpPreview {
            body: vec![0; 2048],
            len: 2048,
            binary: true,
            ..Default::default()
        });
        let records: Vec<_> = (0..25)
            .map(|id| {
                Arc::new(NetworkRequestRecord {
                    id,
                    started_at_millis: 0,
                    duration_millis: Some(20),
                    method: "GET".into(),
                    url: format!(
                        "http://seer2.client/seer2/res/{}/{id}.swf",
                        if id < 11 { "equip" } else { "pet" }
                    ),
                    status: Some(if id == 2 { 404 } else { 200 }),
                    source: NetworkRequestSource::Cache,
                    request: None,
                    response: Some(body.clone()),
                    response_bytes: Some(body.len),
                    upstream_url: None,
                    error: None,
                })
            })
            .collect();
        for (scale, width, height) in [(1., 1050., 560.), (1.5, 1050., 550.), (1.5, 620., 320.)] {
            let ctx = egui::Context::default();
            let mut view = NetworkMonitorView::new(RuleStore::open(dir.path().join("rules.json")));
            view.filter = "ip".into();
            view.detail = Detail::ResponseBody;
            view.selected_request = Some(9);
            let mut frame = |events: Vec<Event>| {
                let mut input = RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, height))),
                    ..Default::default()
                };
                input
                    .viewports
                    .entry(ViewportId::ROOT)
                    .or_default()
                    .native_pixels_per_point = Some(scale);
                let mut out = ctx.run_ui(input, |ui| {
                    egui::Frame::NONE
                        .inner_margin(8)
                        .show(ui, |ui| view.requests(&locale, ui, &records));
                });
                out.textures_delta.clear();
                assert_eq!(out.pixels_per_point, scale);
                let mut bottom = 0f32;
                let mut top = height;
                let mut tabs = 0;
                for item in &out.shapes {
                    if let Shape::Text(label) = &item.shape {
                        let s = label.galley.text();
                        if s == "GET" {
                            bottom = bottom.max(item.clip_rect.bottom());
                        }
                        if ["概览", "请求头", "请求体", "响应头", "响应体"].contains(&s)
                        {
                            top = top.min(label.pos.y);
                            tabs += 1;
                        }
                    }
                }
                assert_eq!(tabs, 5);
                assert!(bottom > 0.0 && bottom < top, "row clip {bottom}, tab {top}");
                bottom
            };
            frame(vec![]);
            let p = pos2(310., 116.);
            frame(vec![
                Event::PointerMoved(p),
                Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0., -200.),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: Default::default(),
                },
            ]);
            let bottom = frame(vec![]);
            let start = pos2(305., bottom + 7.);
            let end = start - vec2(0., 32.);
            let button = |pos, pressed| Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            frame(vec![Event::PointerMoved(start)]);
            if scale == 1.0 {
                frame(vec![
                    button(start, true),
                    Event::PointerMoved(end),
                    button(end, false),
                ]);
            } else {
                frame(vec![button(start, true)]);
                frame(vec![Event::PointerMoved(end)]);
                frame(vec![button(end, false)]);
            }
            let after = frame(vec![]);
            assert!(
                after < bottom - 15.0,
                "splitter did not move: {bottom} -> {after} ({width}, {height}, {scale})"
            );
        }
        Ok(())
    }
}
