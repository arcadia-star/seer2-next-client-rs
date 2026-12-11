use super::dialogs::export_bundle_dialog::ExportBundleDialogConfiguration;
use super::{DialogDescriptor, FilePicker};
use crate::backends::DesktopUiBackend;
use crate::custom_event::RuffleEvent;
use crate::diagnostics::ProcessMetrics;
use crate::gui::movie::{MovieView, MovieViewRenderer, get_movie_view_layout};
use crate::gui::theme::ThemeController;
use crate::gui::{MENU_HEIGHT, RuffleGui};
use crate::player::{LaunchOptions, PlayerController};
use crate::preferences::GlobalPreferences;
use crate::seer2_virtual_http::seer2_cache_metrics;
use anyhow::anyhow;
use egui::{Context, FontData, FontDefinitions, ViewportId};
use fontdb::{Database, Family, Query, Source};
use ruffle_core::events::{ImeCursorArea, ImePurpose};
use ruffle_core::{Player, PlayerEvent};
use ruffle_frontend_utils::content::ContentDescriptor;
use ruffle_render_wgpu::backend::{
    WgpuRenderBackend, create_wgpu_instance, request_adapter_and_device_with_memory_hints,
};
use ruffle_render_wgpu::descriptors::Descriptors;
use ruffle_render_wgpu::utils::{format_list, get_backend_names};
use std::any::Any;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};
use url::Url;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::EventLoopProxy;
use winit::keyboard::{Key, NamedKey};
use winit::window::{ImePurpose as WinitImePurpose, Theme, Window};

/// Integration layer connecting wgpu+winit to egui.
pub struct GuiController {
    descriptors: Arc<Descriptors>,
    egui_winit: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    gui: RuffleGui,
    window: Arc<Window>,
    last_update: Instant,
    repaint_after: Duration,
    surface: wgpu::Surface<'static>,
    surface_format: wgpu::TextureFormat,
    movie_view_renderer: Arc<MovieViewRenderer>,
    movie_viewport_size: PhysicalSize<u32>,
    game_metrics_text: String,
    // Note that `window.get_inner_size` can change at any point on x11, even between two lines of code.
    // Use this instead.
    size: PhysicalSize<u32>,
    /// If this is set, we should not render the main menu.
    no_gui: bool,
    theme_controller: ThemeController,
    #[cfg(feature = "tracy_images")]
    tracy_frame_captures: crate::tracy::FrameCapturesHolder,
}

impl GuiController {
    pub fn new(
        window: Arc<Window>,
        event_loop: EventLoopProxy<RuffleEvent>,
        preferences: GlobalPreferences,
        font_database: &Database,
        initial_movie_url: Option<Url>,
        no_gui: bool,
    ) -> anyhow::Result<Self> {
        ruffle_render_wgpu::set_configured_max_msaa(preferences.max_msaa());
        let (instance, backend) =
            select_wgpu_backend(preferences.graphics_backends().into(), &window)?;
        let surface = instance.create_surface(window.clone())?;
        let (adapter, device, queue) =
            futures::executor::block_on(request_adapter_and_device_with_memory_hints(
                backend,
                &instance,
                Some(&surface),
                preferences.graphics_power_preference().into(),
                Some(preferences.gpu_memory_hints().into()),
            ))
            .map_err(|e| anyhow!(e.to_string()))?;
        let adapter_info = adapter.get_info();
        tracing::info!(
            "Using graphics API {} on {} (type: {:?})",
            adapter_info.backend.to_str(),
            adapter_info.name,
            adapter_info.device_type
        );
        let preferred_formats = [
            // by egui
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Bgra8Unorm,
        ];
        let supported_formats = surface.get_capabilities(&adapter).formats;
        let surface_format = preferred_formats
            .iter()
            .find(|format| supported_formats.contains(format))
            .copied()
            .unwrap_or_else(|| {
                supported_formats
                    .first()
                    .copied()
                    .expect("At least one format should be supported")
            });
        tracing::info!("Using surface format {:?}", surface_format);
        let size = window.inner_size();
        surface.configure(
            &device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: surface_format,
                color_space: wgpu::SurfaceColorSpace::Auto,
                width: size.width,
                height: size.height,
                present_mode: Default::default(),
                desired_maximum_frame_latency: 2,
                alpha_mode: Default::default(),
                view_formats: Default::default(),
            },
        );
        let descriptors = Descriptors::new(instance, adapter, device, queue);
        let egui_ctx = Context::default();
        // The rest of the desktop UI (menu bar offset, movie viewport, egui-wgpu
        // screen descriptor) assumes egui's pixels_per_point equals the window
        // scale factor, so egui's own UI zoom would break the layout.
        egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);

        let theme_controller = futures::executor::block_on(ThemeController::new(
            window.clone(),
            preferences.clone(),
            egui_ctx.clone(),
        ));
        let mut egui_winit = egui_winit::State::new(
            egui_ctx,
            ViewportId::ROOT,
            window.as_ref(),
            None,
            None,
            None,
        );
        egui_winit.set_max_texture_side(descriptors.limits.max_texture_dimension_2d as usize);

        let show_menu = window.fullscreen().is_none() && !no_gui;
        let movie_viewport_size =
            default_movie_viewport_size(size, show_menu, window.scale_factor());
        let movie_view_renderer = Arc::new(MovieViewRenderer::new(
            &descriptors.device,
            surface_format,
            show_menu,
            size.width,
            size.height,
            window.scale_factor(),
            movie_viewport_size.width,
            movie_viewport_size.height,
        ));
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
        let descriptors = Arc::new(descriptors);
        descriptors
            .filters
            .set_soft_filter_scale_override(preferences.soft_filter_scale());
        let gui = RuffleGui::new(
            Arc::downgrade(&window),
            event_loop,
            initial_movie_url.map(|url| ContentDescriptor {
                url,
                root_content_path: None,
            }),
            LaunchOptions::from(&preferences),
            preferences.clone(),
            descriptors.clone(),
        );
        let system_fonts = load_system_fonts(font_database, preferences.language());
        egui_winit.egui_ctx().set_fonts(system_fonts);

        egui_extras::install_image_loaders(egui_winit.egui_ctx());

        #[cfg(feature = "tracy_images")]
        let tracy_frame_captures = crate::tracy::FrameCapturesHolder::new(&descriptors.device);

        Ok(Self {
            descriptors,
            egui_winit,
            egui_renderer,
            gui,
            window,
            last_update: Instant::now(),
            repaint_after: Duration::ZERO,
            surface,
            surface_format,
            movie_view_renderer,
            movie_viewport_size,
            game_metrics_text: String::new(),
            size,
            no_gui,
            theme_controller,
            #[cfg(feature = "tracy_images")]
            tracy_frame_captures,
        })
    }

    pub fn set_theme(&self, theme: Theme) {
        self.theme_controller.set_theme(theme);
    }

    pub fn descriptors(&self) -> &Arc<Descriptors> {
        &self.descriptors
    }

    pub fn file_picker(&self) -> FilePicker {
        self.gui.dialogs.file_picker()
    }

    pub fn window(&self) -> &Arc<Window> {
        &self.window
    }

    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width > 0 && size.height > 0 {
            self.size = size;
            self.reconfigure_surface();
        }
    }

    pub fn reconfigure_surface(&self) {
        self.surface.configure(
            &self.descriptors.device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: self.surface_format,
                color_space: wgpu::SurfaceColorSpace::Auto,
                width: self.size.width,
                height: self.size.height,
                present_mode: Default::default(),
                desired_maximum_frame_latency: 2,
                alpha_mode: Default::default(),
                view_formats: Default::default(),
            },
        );
        self.update_movie_layout();
    }

    fn show_menu(&self) -> bool {
        self.window.fullscreen().is_none() && !self.no_gui
    }

    fn movie_view_layout(&self) -> crate::gui::movie::MovieViewLayout {
        get_movie_view_layout(
            self.show_menu(),
            self.size.width,
            self.size.height,
            self.window.scale_factor(),
            self.movie_viewport_size.width,
            self.movie_viewport_size.height,
        )
    }

    fn update_movie_layout(&self) {
        self.movie_view_renderer.update_resolution(
            &self.descriptors,
            self.show_menu(),
            self.size.width,
            self.size.height,
            self.window.scale_factor(),
            self.movie_viewport_size.width,
            self.movie_viewport_size.height,
        );
    }

    #[must_use]
    pub fn handle_event(&mut self, event: &WindowEvent) -> bool {
        if let WindowEvent::Resized(size) = &event {
            self.resize(*size);
        }

        if let WindowEvent::ThemeChanged(theme) = &event {
            self.set_theme(*theme);
        }

        if matches!(
            &event,
            WindowEvent::KeyboardInput {
                event: winit::event::KeyEvent {
                    logical_key: Key::Named(NamedKey::Tab),
                    ..
                },
                ..
            }
        ) {
            // Prevent egui from consuming the Tab key.
            return false;
        }

        let response = self.egui_winit.on_window_event(&self.window, event);
        if response.repaint {
            self.window.request_redraw();
        }
        response.consumed
    }

    pub fn close_movie(&mut self, player: &mut PlayerController) {
        self.game_metrics_text.clear();
        player.destroy();
        self.gui.on_player_destroyed();
    }

    pub fn create_movie(
        &mut self,
        player: &mut PlayerController,
        opt: LaunchOptions,
        content_descriptor: ContentDescriptor,
    ) {
        tracing::info!("Opening {}", content_descriptor.describe());

        self.close_movie(player);
        self.movie_viewport_size =
            default_movie_viewport_size(self.size, self.show_menu(), self.window.scale_factor());
        self.update_movie_layout();
        let movie_view = MovieView::new(
            self.movie_view_renderer.clone(),
            &self.descriptors.device,
            self.movie_viewport_size.width,
            self.movie_viewport_size.height,
            #[cfg(feature = "tracy_images")]
            self.tracy_frame_captures.clone(),
        );
        player.create(&opt, &content_descriptor, movie_view);
        self.gui.on_player_created(
            opt,
            content_descriptor,
            player
                .get()
                .expect("Player must exist after being created."),
        );
    }

    pub fn set_seer2_proxy_root(&mut self, proxy_root: Option<PathBuf>) {
        self.gui.set_seer2_proxy_root(proxy_root);
    }

    pub fn height_offset(&self) -> f64 {
        if self.window.fullscreen().is_some() || self.no_gui {
            0.0
        } else {
            MENU_HEIGHT as f64 * self.window.scale_factor()
        }
    }

    pub fn set_movie_viewport_size(&mut self, size: PhysicalSize<u32>) {
        let size = PhysicalSize::new(size.width.max(1), size.height.max(1));
        if self.movie_viewport_size != size {
            self.movie_viewport_size = size;
            self.update_movie_layout();
        }
    }

    /// Computes the physical pixel size of the aspect-fitted movie area inside
    /// the current host window (used for native 2K/4K vector rendering).
    pub fn movie_draw_physical_size(
        &self,
        window_size: PhysicalSize<u32>,
        movie_width: u32,
        movie_height: u32,
    ) -> PhysicalSize<u32> {
        let layout = get_movie_view_layout(
            self.show_menu(),
            window_size.width,
            window_size.height,
            self.window.scale_factor(),
            movie_width,
            movie_height,
        );
        PhysicalSize::new(
            layout.width.round().max(1.0) as u32,
            layout.height.round().max(1.0) as u32,
        )
    }

    pub fn window_to_movie_position(&self, position: PhysicalPosition<f64>) -> (f64, f64) {
        let layout = self.movie_view_layout();
        let x =
            ((position.x - layout.left) / layout.width) * f64::from(self.movie_viewport_size.width);
        let y = ((position.y - layout.top) / layout.height)
            * f64::from(self.movie_viewport_size.height);
        (x, y)
    }

    pub fn movie_to_window_position(&self, x: f64, y: f64) -> PhysicalPosition<f64> {
        let layout = self.movie_view_layout();
        PhysicalPosition::new(
            layout.left + (x / f64::from(self.movie_viewport_size.width)) * layout.width,
            layout.top + (y / f64::from(self.movie_viewport_size.height)) * layout.height,
        )
    }

    fn movie_to_window_size(&self, width: f64, height: f64) -> PhysicalSize<u32> {
        let layout = self.movie_view_layout();
        PhysicalSize::new(
            ((width / f64::from(self.movie_viewport_size.width)) * layout.width)
                .round()
                .max(1.0) as u32,
            ((height / f64::from(self.movie_viewport_size.height)) * layout.height)
                .round()
                .max(1.0) as u32,
        )
    }

    pub fn is_seer2_game(&self) -> bool {
        self.gui.menu_bar.is_seer2_game()
    }

    pub fn update_game_metrics(&mut self, fps: f64, process: Option<ProcessMetrics>) {
        let cpu = process
            .and_then(|p| p.cpu_percent)
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(|| "—".into());
        let memory = process
            .map(|p| format!("{:.0} MiB", p.working_set_bytes as f64 / 1_048_576.0))
            .unwrap_or_else(|| "—".into());
        let cache = seer2_cache_metrics();
        self.game_metrics_text = format!(
            "FPS {fps:.1}   CPU {cpu}   Memory {memory}\n\
             Hit {}   Expired {}   Fetch {}   Cached {}\n\
             Checked {}   Unchanged {}   Changed {}   Proxy {}",
            cache.hit,
            cache.expired,
            cache.fetch,
            cache.cached,
            cache.checked,
            cache.unchanged,
            cache.changed,
            cache.proxy,
        );
    }

    pub fn render(&mut self, mut player: Option<MutexGuard<Player>>) {
        let surface_texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(surface_texture) => surface_texture,
            wgpu::CurrentSurfaceTexture::Suboptimal(surface_texture) => {
                // The acquired texture is still usable - no reason to waste
                // this frame. The surface should ideally be reconfigured
                // before the next acquire; usually a resize event arrives and
                // does that, but not always (e.g. on a display transform
                // change) - we accept staying suboptimal in that case for now.
                surface_texture
            }
            state @ (wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated) => {
                // Reconfigure the surface if lost or outdated.
                // Some sources suggest ignoring `Outdated` and waiting for the next frame,
                // but I suspect this advice is related explicitly to resizing,
                // because the future resize event will reconfigure the surface.
                // However, resizing is not the only possible reason for the surface
                // to become outdated (resolution / refresh rate change, some internal
                // platform-specific reasons, wgpu bugs?).
                // Testing on Vulkan shows that reconfiguring the surface works in that case.
                tracing::warn!("Surface became unavailable: {:?}, reconfiguring", state);
                self.reconfigure_surface();
                return;
            }
            wgpu::CurrentSurfaceTexture::Timeout => {
                // Acquiring the frame took too long (a full second, as of wgpu 29).
                // The best thing we can do is skip a frame and wait.
                tracing::warn!("Surface acquisition timed out, skipping a frame");
                return;
            }
            wgpu::CurrentSurfaceTexture::Occluded => {
                // The window is occluded (e.g. minimized or fully covered by
                // another window), so there is no point in drawing anything.
                // We normally don't even get here, as `WindowEvent::Occluded`
                // makes us skip rendering entirely - but the two can race, and
                // not every platform reports occlusion through winit.
                // Unlike `Timeout`, this returns immediately, so it would repeat
                // at the movie's frame rate: keep it quiet, it's not an error.
                tracing::trace!("Surface is occluded, skipping a frame");
                return;
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                // Generic error, not much we can do.
                panic!("wgpu: Acquiring a texture failed with a validation error");
            }
        };

        #[cfg(feature = "tracy_images")]
        if player.is_none() {
            self.tracy_frame_captures
                .set_target(&self.descriptors.device, None);
        }

        let raw_input = self.egui_winit.take_egui_input(&self.window);
        let show_menu = self.window.fullscreen().is_none() && !self.no_gui;
        let layout = self.movie_view_layout();
        let mut full_output = self.egui_winit.egui_ctx().run_ui(raw_input, |ui| {
            if !self.game_metrics_text.is_empty() {
                paint_game_metrics(ui, layout, &self.game_metrics_text);
            }
            self.gui.update(
                self.egui_winit.egui_ctx(),
                ui,
                show_menu,
                player.as_deref_mut(),
                if show_menu {
                    MENU_HEIGHT as f64 * self.window.scale_factor()
                } else {
                    0.0
                },
            );
        });
        self.repaint_after = full_output
            .viewport_output
            .get(&ViewportId::ROOT)
            .expect("Root viewport must exist")
            .repaint_delay;

        // If we're not in a UI, tell egui which cursor we prefer to use instead
        if !self.egui_winit.egui_ctx().egui_wants_pointer_input()
            && let Some(player) = player.as_deref()
        {
            full_output.platform_output.cursor_icon =
                <dyn Any>::downcast_ref::<DesktopUiBackend>(player.ui())
                    .unwrap_or_else(|| panic!("UI Backend should be DesktopUiBackend"))
                    .cursor();
        }
        self.egui_winit
            .handle_platform_output(&self.window, full_output.platform_output);

        let clipped_primitives = self
            .egui_winit
            .egui_ctx()
            .tessellate(full_output.shapes, full_output.pixels_per_point);

        let scale_factor = self.window.scale_factor() as f32;
        let screen_descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.size.width, self.size.height],
            pixels_per_point: scale_factor,
        };

        let mut encoder =
            self.descriptors
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("egui encoder"),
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

        // Debug tools draw over the movie and can modify it. While any of them
        // is open, show that right away, instead of waiting for the movie to
        // render on its own. This happens after updating the GUI, so that
        // the changes made in this pass are visible.
        //
        // TODO This does not match how Flash renders the movie, maybe put that
        //      behind a setting?
        if let Some(player) = player.as_deref_mut()
            && player.debug_ui().has_open_windows()
        {
            player.render();
        }

        let movie_view = if let Some(player) = player.as_deref_mut() {
            let renderer =
                <dyn Any>::downcast_ref::<WgpuRenderBackend<MovieView>>(player.renderer_mut())
                    .expect("Renderer must be correct type");
            Some(renderer.target())
        } else {
            None
        };

        if let Some(movie_view) = movie_view {
            let movie_viewport_size = PhysicalSize::new(movie_view.width(), movie_view.height());
            if self.movie_viewport_size != movie_viewport_size {
                self.movie_viewport_size = movie_viewport_size;
            }
            self.update_movie_layout();
        }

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
                    label: Some("egui_render"),
                    ..Default::default()
                })
                .forget_lifetime();

            if let Some(movie_view) = movie_view {
                movie_view.render(&self.movie_view_renderer, &mut render_pass);
            }

            self.egui_renderer
                .render(&mut render_pass, &clipped_primitives, &screen_descriptor);

            #[cfg(feature = "tracy_images")]
            {
                drop(render_pass);
                self.tracy_frame_captures
                    .capture_frame(&self.descriptors.device, &mut encoder);
            }
        }

        command_buffers.push(encoder.finish());
        self.descriptors.queue.submit(command_buffers);

        // Free textures only after submitting the command buffer that may still
        // reference them.  Destroying a texture before its usage is submitted
        // causes a wgpu validation panic.
        for id in full_output.textures_delta.free.drain() {
            self.egui_renderer.free_texture(&id);
        }

        self.window.pre_present_notify();
        self.descriptors.queue.present(surface_texture);
        #[cfg(feature = "tracy")]
        tracing_tracy::client::frame_mark();
        #[cfg(feature = "tracy_images")]
        self.tracy_frame_captures.finish_frame();
    }

    pub fn show_context_menu(
        &mut self,
        menu: Vec<ruffle_core::ContextMenuItem>,
        close_event: PlayerEvent,
    ) {
        self.gui.show_context_menu(menu, close_event);
    }

    pub fn is_context_menu_visible(&self) -> bool {
        self.gui.is_context_menu_visible()
    }

    pub fn needs_render(&self) -> bool {
        Instant::now().duration_since(self.last_update) >= self.repaint_after
    }

    pub fn show_open_dialog(&mut self) {
        self.gui.dialogs.open_file_advanced()
    }

    pub fn open_dialog(&mut self, dialog_event: DialogDescriptor) {
        self.gui.dialogs.open_dialog(dialog_event);
    }

    pub fn set_ime_allowed(&self, allowed: bool) {
        self.window.set_ime_allowed(allowed);
    }

    pub fn set_ime_purpose(&self, purpose: ImePurpose) {
        self.window.set_ime_purpose(match purpose {
            ImePurpose::Standard => WinitImePurpose::Normal,
            ImePurpose::Password => WinitImePurpose::Password,
        });
    }

    pub fn set_ime_cursor_area(&self, cursor_area: ImeCursorArea) {
        self.window.set_ime_cursor_area(
            self.movie_to_window_position(cursor_area.x, cursor_area.y),
            self.movie_to_window_size(cursor_area.width, cursor_area.height),
        );
    }

    pub fn export_bundle(&mut self) {
        let Some(content_descriptor) = self.gui.dialogs.saved_content_descriptor() else {
            return;
        };

        let launch_options = self.gui.dialogs.saved_launch_options();
        let player_options = launch_options.player.clone();
        self.gui
            .dialogs
            .open_dialog(DialogDescriptor::ExportBundle(Box::new(
                ExportBundleDialogConfiguration::new(content_descriptor, player_options),
            )));
        self.gui.on_player_destroyed();
    }
}

fn paint_game_metrics(ui: &egui::Ui, layout: super::movie::MovieViewLayout, text: &str) {
    let scale = f64::from(ui.ctx().pixels_per_point());
    let rect = egui::Rect::from_min_max(
        egui::pos2((layout.left / scale) as f32, (layout.top / scale) as f32),
        egui::pos2(
            (layout.right() / scale) as f32,
            (layout.bottom() / scale) as f32,
        ),
    )
    .shrink(5.0);
    if !rect.is_positive() {
        return;
    }
    // Paint glyphs directly so this overlay has no hit target or focus.
    let painter = ui.painter().with_clip_rect(rect);
    let color = egui::Color32::from_white_alpha(225);
    let galley = painter.layout(
        text.to_owned(),
        egui::FontId::proportional(12.0),
        color,
        rect.width(),
    );
    let pos = rect.left_bottom() - egui::vec2(0.0, galley.size().y);
    painter.galley_with_override_text_color(
        pos + egui::vec2(1.0, 1.0),
        galley.clone(),
        egui::Color32::from_black_alpha(200),
    );
    painter.galley(pos, galley, color);
}

#[cfg(test)]
mod overlay_tests {
    use super::*;

    #[test]
    fn game_metrics_draw_without_capturing_input() {
        let ctx = Context::default();
        let layout = get_movie_view_layout(false, 640, 480, 1.0, 640, 480);
        let pos = egui::pos2(12.0, 465.0);
        let click = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for event in [egui::Event::PointerMoved(pos), click(true), click(false)] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_max(
                    egui::Pos2::ZERO,
                    egui::pos2(640.0, 480.0),
                )),
                events: vec![event],
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| paint_game_metrics(ui, layout, "FPS 30"));
            assert!(
                output
                    .shapes
                    .iter()
                    .any(|s| matches!(s.shape, egui::Shape::Text(_)))
            );
            assert!(!ctx.egui_wants_pointer_input());
            assert!(!ctx.egui_wants_keyboard_input());
        }
    }
}

fn default_movie_viewport_size(
    window_size: PhysicalSize<u32>,
    has_menu: bool,
    scale_factor: f64,
) -> PhysicalSize<u32> {
    let menu_height = if has_menu {
        (MENU_HEIGHT as f64 * scale_factor).round() as u32
    } else {
        0
    };

    PhysicalSize::new(
        window_size.width.max(1),
        window_size.height.saturating_sub(menu_height).max(1),
    )
}

fn select_wgpu_backend(
    preferred_backends: wgpu::Backends,
    window: &Arc<Window>,
) -> anyhow::Result<(wgpu::Instance, wgpu::Backends)> {
    for backend in preferred_backends.iter() {
        if let Some(instance) = try_wgpu_backend(backend, window.clone()) {
            tracing::info!(
                "Using preferred backend {}",
                format_list(&get_backend_names(backend), "and")
            );
            return Ok((instance, backend));
        }
    }

    tracing::warn!(
        "Preferred backend(s) of {} not available; falling back to any",
        format_list(&get_backend_names(preferred_backends), "or")
    );

    for backend in wgpu::Backends::all() - preferred_backends {
        if let Some(instance) = try_wgpu_backend(backend, window.clone()) {
            tracing::info!(
                "Using fallback backend {}",
                format_list(&get_backend_names(backend), "and")
            );
            return Ok((instance, backend));
        }
    }

    Err(anyhow!(
        "No compatible graphics backends of any kind were available"
    ))
}

fn try_wgpu_backend(backend: wgpu::Backends, window: Arc<Window>) -> Option<wgpu::Instance> {
    let instance = create_wgpu_instance(
        backend,
        wgpu::BackendOptions::default(),
        Some(Box::new(window)),
    );
    if futures::executor::block_on(instance.enumerate_adapters(backend)).is_empty() {
        None
    } else {
        Some(instance)
    }
}

// Load fallback fonts
pub(crate) fn load_system_fonts(
    font_database: &Database,
    locale: unic_langid::LanguageIdentifier,
) -> egui::FontDefinitions {
    let mut fd: FontDefinitions = egui::FontDefinitions::default();

    let lang = locale.language.as_str();
    let is_ja = lang == "ja";
    let is_ko = lang == "ko";
    let is_zh = lang == "zh";
    let is_sc = is_zh && locale.to_string().as_str() == "zh-CN";
    let is_tc = is_zh && !is_sc;

    let mut queries: PrioritizedQueries = Vec::new();

    // The main font
    queries.push((1, vec![Family::SansSerif]));

    // Pan-CJK fonts
    queries.push((
        2,
        vec![
            Family::Name("Noto Sans CJK"),      // Open font
            Family::Name("Source Han Sans"),    // Open font, same as Noto Sans CJK
            Family::Name("WenQuanYi Zen Hei"),  // Open font
            Family::Name("Arial Unicode MS"),   // MacOS
            Family::Name("Microsoft YaHei"),    // Windows Simplified Chinese
            Family::Name("Microsoft JhengHei"), // Windows Traditional Chinese
        ],
    ));

    // Korean
    queries.push((
        3 + if is_ko { 0 } else { 1 },
        vec![
            Family::Name("Noto Sans CJK KR"), // Open font
            Family::Name("Malgun Gothic"),    // Windows
        ],
    ));

    // Japanese
    queries.push((
        3 + if is_ja { 0 } else { 1 },
        vec![
            Family::Name("Noto Sans CJK JP"), // Open font
            Family::Name("MS UI Gothic"),     // Windows
        ],
    ));

    // Chinese Simplified
    queries.push((
        3 + if is_sc { 0 } else { 1 },
        vec![Family::Name("Noto Sans CJK SC")], // Open font
    ));

    // Chinese Traditional
    queries.push((
        3 + if is_tc { 0 } else { 1 },
        vec![Family::Name("Noto Sans CJK TC")], // Open font
    ));

    // Hebrew
    queries.push((
        4,
        vec![
            Family::Name("Noto Sans Hebrew"), // Open font
            Family::Name("Tahoma"),           // Windows
        ],
    ));

    // Arabic
    queries.push((
        5,
        vec![
            Family::Name("Noto Sans Arabic"), // Open font
            Family::Name("Tahoma"),           // Windows
        ],
    ));

    // Thai
    queries.push((
        6,
        vec![
            Family::Name("Noto Sans Thai"), // Open font
            Family::Name("Tahoma"),         // Windows
        ],
    ));

    register_family(
        font_database,
        &mut fd,
        egui::FontFamily::Proportional,
        queries,
    );

    fd
}

type FamilyQuery<'a> = Vec<Family<'a>>;
type PrioritizedQueries<'a> = Vec<(usize, FamilyQuery<'a>)>;

fn register_family(
    font_database: &Database,
    fd: &mut FontDefinitions,
    family: egui::FontFamily,
    mut queries: PrioritizedQueries<'_>,
) {
    queries.sort_by_key(|(priority, _)| *priority);
    for (_, query) in queries {
        register_family_font(font_database, fd, family.clone(), &query);
    }
}

fn register_family_font(
    font_database: &Database,
    fd: &mut FontDefinitions,
    family: egui::FontFamily,
    query: &FamilyQuery<'_>,
) {
    let (name, fontdata) = match load_system_font(font_database, query) {
        Ok((name, fontdata)) => (name, fontdata),
        Err(e) => {
            // Each query is an optional fallback; missing platform-specific
            // families are expected and should not pollute normal logs.
            tracing::debug!("Failed to register optional {query:?} as {family}: {e}");
            return;
        }
    };

    tracing::debug!("Registering font {name} as {family}");

    fd.font_data.insert(name.clone(), fontdata.into());
    fd.families.entry(family).or_default().push(name);
}

fn load_system_font(
    font_database: &Database,
    families: &Vec<Family<'_>>,
) -> anyhow::Result<(String, FontData)> {
    let system_unicode_fonts = Query {
        families,
        ..Query::default()
    };

    let id = font_database
        .query(&system_unicode_fonts)
        .ok_or(anyhow!("no unicode fonts found!"))?;
    let (name, src, index) = font_database
        .face(id)
        .map(|f| (f.post_script_name.clone(), f.source.clone(), f.index))
        .expect("id not found in font database");

    let mut fontdata = match src {
        Source::File(path) | Source::SharedFile(path, _) => {
            let data = mmap_system_font(&path)?;

            // egui accepts only static data, so we have to leak mmapped fonts.
            // This is acceptable, as we're doing it only once.
            let data = Box::leak(Box::new(data));

            egui::FontData::from_static(data)
        }
        Source::Binary(bin) => {
            let data = bin.as_ref().as_ref().to_vec();
            egui::FontData::from_owned(data)
        }
    };
    fontdata.index = index;

    Ok((name, fontdata))
}

fn mmap_system_font(path: &Path) -> anyhow::Result<memmap2::Mmap> {
    let file = File::open(path).map_err(|e| anyhow!("Couldn't open font file at {path:?}: {e}"))?;

    // SAFETY: We have to assume that the font file won't change.
    // This assumption is realistic, as we're using system fonts only.
    let mmap = unsafe { memmap2::Mmap::map(&file) };

    let mmap = mmap.map_err(|e| anyhow!("Failed to mmap font file at {path:?}: {e}"))?;
    Ok(mmap)
}
