use crate::custom_event::{OpenType, RuffleEvent};
use crate::diagnostics::{ProcessDiagnosticsSampler, ProcessMetrics};
use crate::frame_deadline::FrameDeadline;
use crate::gui::{GuiController, MENU_HEIGHT, NetworkMonitorWindow};
use crate::performance::PerformanceTracker;
use crate::player::{LaunchOptions, PlayerController};
use crate::preferences::GlobalPreferences;
use crate::util::{
    get_screen_size, gilrs_button_to_gamepad_button, winit_input_to_ruffle_key_descriptor,
    winit_to_ruffle_text_control,
};
use anyhow::Error;
use gilrs::{Event, EventType, Gilrs};
use ruffle_core::events::{ImeEvent, ImeNotification, PlayerNotification};
use ruffle_core::swf::HeaderExt;
use ruffle_core::{FloatDuration, PlayerEvent};
use ruffle_frontend_utils::content::ContentDescriptor;
use ruffle_render::backend::ViewportDimensions;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize, Size};
use winit::event::{ElementState, Ime, KeyEvent, Modifiers, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Fullscreen, Icon, WindowAttributes, WindowId};

struct MainWindow {
    preferences: GlobalPreferences,
    gui: GuiController,
    player: PlayerController,
    minimized: bool,
    /// Set from `WindowEvent::Occluded`, which winit only reports on macOS and X11
    /// (and on X11 only without a compositor). Always false elsewhere.
    occluded: bool,
    mouse_pos: PhysicalPosition<f64>,

    /// Whether `mouse_pos` changed since the last `MouseMove` sent to the player.
    /// Moves are coalesced, so that a movie with slow mouse handlers sees only
    /// the latest position instead of every move queued while it was busy.
    mouse_move_pending: bool,

    modifiers: Modifiers,
    min_window_size: LogicalSize<u32>,
    max_window_size: PhysicalSize<u32>,
    no_gui: bool,
    preferred_width: Option<f64>,
    preferred_height: Option<f64>,
    start_fullscreen: bool,
    loaded: LoadingState,
    time: Instant,
    next_frame_time: Option<Instant>,
    frame_deadline: FrameDeadline,
    performance: PerformanceTracker,
    event_loop_proxy: EventLoopProxy<RuffleEvent>,
    process_diagnostics: ProcessDiagnosticsSampler,
    diagnostics_enabled: bool,
    last_diagnostics_sample: Instant,
    host_ticks: u64,
    rendered_frames: u64,
    movie_size: Option<LogicalSize<f64>>,
    last_player_viewport: Option<ViewportDimensions>,
}

impl MainWindow {
    pub fn window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        if matches!(event, WindowEvent::RedrawRequested) {
            // Don't render when nobody can see the result: while minimized, the
            // surface also keeps the size it had before, as `GuiController::resize`
            // refuses to reconfigure it to a zero size.
            if !self.minimized && !self.occluded {
                let gui_start = Instant::now();
                self.gui.render(self.player.get());
                self.performance.record_gui(gui_start.elapsed());
            }

            // Important that we return here, or we'll get a feedback loop with egui
            // (winit says redraw, egui hears redraw and says redraw, we hear redraw and tell winit to redraw...)
            return;
        }

        let is_resize = matches!(event, WindowEvent::Resized(_));
        if self.gui.handle_event(&event) && !is_resize {
            // Event consumed by GUI.
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                // How minimizing shows up on Windows; winit still has no
                // `WindowEvent::Minimize`. (`Window::is_minimized` does exist by
                // now, but it has to be polled, and it wouldn't tell us anything
                // new: macOS reports minimized windows as occluded instead, and
                // on Wayland it always returns `None`.)
                self.minimized = size.width == 0 && size.height == 0;

                self.sync_player_viewport(size);
                self.frame_deadline.force_immediate_redraw();
                self.gui.window().request_redraw();
                if matches!(self.loaded, LoadingState::WaitingForResize) {
                    self.loaded = LoadingState::Loaded;
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                if !occluded {
                    // Nothing repaints us on its own if the movie is paused.
                    self.frame_deadline.force_immediate_redraw();
                    self.gui.window().request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if self.gui.is_context_menu_visible() {
                    return;
                }

                // This is needed because some platforms (like macOS)
                // will fire this event at the same time as WindowEvent::MouseInput,
                // which may cause inaccurate behavior in the movie
                if position == self.mouse_pos {
                    return;
                }

                self.mouse_pos = position;

                // We can't handle mouse move here, doing so would put Ruffle in
                // a busy loop processing every queued CursorMoved event. Flash
                // Player does not queue mouse moves and instead skips them
                // if they happen when the movie is busy.
                self.mouse_move_pending = true;
            }
            WindowEvent::DroppedFile(file) => {
                if let Some(content_descriptor) = ContentDescriptor::new_local(&file, None) {
                    self.movie_size = None;
                    self.last_player_viewport = None;
                    self.gui.create_movie(
                        &mut self.player,
                        LaunchOptions::from(&self.preferences),
                        content_descriptor,
                    );
                }
            }
            WindowEvent::Focused(true) => {
                self.handle_player_event(PlayerEvent::FocusGained);
            }
            WindowEvent::Focused(false) => {
                self.handle_player_event(PlayerEvent::FocusLost);
            }
            WindowEvent::MouseInput { button, state, .. } => {
                if self.gui.is_context_menu_visible() {
                    return;
                }

                use ruffle_core::events::MouseButton as RuffleMouseButton;
                use winit::event::MouseButton;
                let (x, y) = self.gui.window_to_movie_position(self.mouse_pos);
                let button = match button {
                    MouseButton::Left => RuffleMouseButton::Left,
                    MouseButton::Right => RuffleMouseButton::Right,
                    MouseButton::Middle => RuffleMouseButton::Middle,
                    _ => RuffleMouseButton::Unknown,
                };
                let event = match state {
                    // TODO We should get information about click index from the OS,
                    //   but winit does not support that yet.
                    ElementState::Pressed => PlayerEvent::MouseDown {
                        x,
                        y,
                        button,
                        index: None,
                    },
                    ElementState::Released => PlayerEvent::MouseUp { x, y, button },
                };
                let handled = self.handle_player_event(event);
                if !handled && state == ElementState::Pressed && button == RuffleMouseButton::Right
                {
                    // Show context menu.
                    if let Some(mut player) = self.player.get() {
                        let context_menu = player.prepare_context_menu();

                        // MouseUp event will be ignored when the context menu is shown,
                        // but it has to be dispatched when the menu closes.
                        let close_event = PlayerEvent::MouseUp {
                            x,
                            y,
                            button: RuffleMouseButton::Right,
                        };
                        self.gui.show_context_menu(context_menu, close_event);
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.gui.is_context_menu_visible() {
                    return;
                }

                use ruffle_core::events::MouseWheelDelta;
                use winit::event::MouseScrollDelta;
                let delta = match delta {
                    MouseScrollDelta::LineDelta(_, dy) => MouseWheelDelta::Lines(dy.into()),
                    MouseScrollDelta::PixelDelta(pos) => MouseWheelDelta::Pixels(pos.y),
                };
                let event = PlayerEvent::MouseWheel { delta };
                self.handle_player_event(event);
            }
            WindowEvent::CursorEntered { .. } => {
                if let Some(mut player) = self.player.get() {
                    player.set_mouse_in_stage(true);
                }
            }
            WindowEvent::CursorLeft { .. } => {
                // The movie has to see the latest position while the mouse
                // is still in the stage.
                self.flush_mouse_move();
                if let Some(mut player) = self.player.get() {
                    player.set_mouse_in_stage(false);
                }
                self.handle_player_event(PlayerEvent::MouseLeave);
            }
            WindowEvent::ModifiersChanged(new_modifiers) => {
                self.modifiers = new_modifiers;
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if self.gui.is_context_menu_visible() {
                    return;
                }

                // Handle escaping from fullscreen.
                if let KeyEvent {
                    state: ElementState::Pressed,
                    logical_key: Key::Named(NamedKey::Escape),
                    ..
                } = event
                {
                    let _ = self
                        .event_loop_proxy
                        .send_event(RuffleEvent::ExitFullScreen);
                }

                let key = winit_input_to_ruffle_key_descriptor(&event);
                match event.state {
                    ElementState::Pressed => {
                        self.handle_player_event(PlayerEvent::KeyDown { key });
                        if let Some(control_code) =
                            winit_to_ruffle_text_control(&event, self.modifiers)
                        {
                            self.handle_player_event(PlayerEvent::TextControl {
                                code: control_code,
                            });
                        } else if let Some(text) = event.text {
                            for codepoint in text.chars() {
                                self.handle_player_event(PlayerEvent::TextInput { codepoint });
                            }
                        }
                    }
                    ElementState::Released => {
                        self.handle_player_event(PlayerEvent::KeyUp { key });
                    }
                };
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Enabled => {}
                Ime::Preedit(text, cursor) => {
                    self.handle_player_event(PlayerEvent::Ime(ImeEvent::Preedit(text, cursor)));
                }
                Ime::Commit(text) => {
                    self.handle_player_event(PlayerEvent::Ime(ImeEvent::Commit(text)));
                }
                Ime::Disabled => {}
            },
            _ => (),
        }
    }

    fn on_metadata(&mut self, swf_header: HeaderExt) {
        let height_offset = if self.gui.window().fullscreen().is_some() || self.no_gui {
            0.0
        } else {
            MENU_HEIGHT as f64
        };
        let movie_width = swf_header.stage_size().width().to_pixels();
        let movie_height = swf_header.stage_size().height().to_pixels();
        self.movie_size = Some(LogicalSize::new(movie_width, movie_height));

        // To prevent issues like waiting on resize indefinitely (#11364) or desyncing the window state on Windows,
        // do not resize while window is maximized.
        let should_resize = !self.gui.window().is_maximized();

        let (viewport_size, state) = if should_resize {
            let window_size: Size = match (self.preferred_width, self.preferred_height) {
                (None, None) => LogicalSize::new(movie_width, movie_height + height_offset).into(),
                (Some(width), None) => {
                    let scale = width / movie_width;
                    let height = movie_height * scale;
                    PhysicalSize::new(
                        width.max(1.0),
                        height.max(1.0) + height_offset * self.gui.window().scale_factor(),
                    )
                    .into()
                }
                (None, Some(height)) => {
                    let scale = height / movie_height;
                    let width = movie_width * scale;
                    PhysicalSize::new(
                        width.max(1.0),
                        height.max(1.0) + height_offset * self.gui.window().scale_factor(),
                    )
                    .into()
                }
                (Some(width), Some(height)) => PhysicalSize::new(
                    width.max(1.0),
                    height.max(1.0) + height_offset * self.gui.window().scale_factor(),
                )
                .into(),
            };

            let window_size = Size::clamp(
                window_size,
                self.min_window_size.into(),
                self.max_window_size.into(),
                self.gui.window().scale_factor(),
            );

            let viewport_size = self.gui.window().inner_size();
            let mut window_resize_denied = false;

            if let Some(new_viewport_size) = self.gui.window().request_inner_size(window_size) {
                if new_viewport_size != viewport_size {
                    self.gui.resize(new_viewport_size);
                } else {
                    tracing::warn!("Unable to resize window");
                    window_resize_denied = true;
                }
            }

            let viewport_size = self.gui.window().inner_size();

            // On X11 (and possibly other platforms), the window size is not updated immediately.
            // On a successful resize request, wait for the window to be resized to the requested size
            // before we start running the SWF (which can observe the viewport size in "noScale" mode)
            let state = if !window_resize_denied && window_size != viewport_size.into() {
                LoadingState::WaitingForResize
            } else {
                LoadingState::Loaded
            };

            (viewport_size, state)
        } else {
            (self.gui.window().inner_size(), LoadingState::Loaded)
        };

        self.loaded = state;

        self.gui.window().set_fullscreen(if self.start_fullscreen {
            Some(Fullscreen::Borderless(None))
        } else {
            None
        });
        self.gui.window().set_visible(true);

        self.sync_player_viewport(viewport_size);
    }

    fn sync_player_viewport(&mut self, viewport_size: PhysicalSize<u32>) {
        let window_scale_factor = self.gui.window().scale_factor();
        // Render at the physical pixel resolution of the host window's movie
        // area (e.g. native 2K/4K vector rasterization) while passing the
        // matching effective `scale_factor` so `StageScaleMode::NoScale` movies
        // keep their exact logical `stageWidth`/`stageHeight`.
        let (width, height, effective_scale_factor) = if let Some(movie_size) = self.movie_size {
            let draw_size = self.gui.movie_draw_physical_size(
                viewport_size,
                movie_size.width.round().max(1.0) as u32,
                movie_size.height.round().max(1.0) as u32,
            );
            let max_dim = self
                .gui
                .descriptors()
                .limits
                .max_texture_dimension_2d
                .min(4096) as f64;
            let raw_scale = (f64::from(draw_size.width) / movie_size.width)
                .min(f64::from(draw_size.height) / movie_size.height)
                .max(1.0);
            let max_scale = (max_dim / movie_size.width).min(max_dim / movie_size.height);
            let effective_scale = raw_scale.min(max_scale).max(1.0);
            (
                (movie_size.width * effective_scale).round().max(1.0) as u32,
                (movie_size.height * effective_scale).round().max(1.0) as u32,
                effective_scale,
            )
        } else {
            (
                viewport_size.width.max(1),
                viewport_size
                    .height
                    .saturating_sub(self.gui.height_offset() as u32)
                    .max(1),
                window_scale_factor,
            )
        };

        let dimensions = ViewportDimensions {
            width,
            height,
            scale_factor: effective_scale_factor,
        };
        self.gui
            .set_movie_viewport_size(PhysicalSize::new(width, height));

        let should_update = self.last_player_viewport.is_none_or(|previous| {
            previous.width != dimensions.width
                || previous.height != dimensions.height
                || (previous.scale_factor - dimensions.scale_factor).abs() > 1e-4
        });

        if !should_update {
            return;
        }

        if let Some(mut player) = self.player.get() {
            player.set_viewport_dimensions(dimensions);
            self.last_player_viewport = Some(dimensions);
        }
    }

    fn set_player_fullscreen(&mut self, is_fullscreen: bool) {
        let updated = {
            if let Some(mut player) = self.player.get()
                && player.is_playing()
            {
                player.set_fullscreen(is_fullscreen);
                true
            } else {
                false
            }
        };

        if updated {
            let viewport_size = self.gui.window().inner_size();
            self.sync_player_viewport(viewport_size);
            self.frame_deadline.force_immediate_redraw();
            self.gui.window().request_redraw();
        }
    }

    fn about_to_wait(&mut self, gilrs: Option<&mut Gilrs>) {
        // When we don't have any more pending events, flush any pending mouse
        // moves, so that they can get coalesced properly.
        self.flush_mouse_move();

        if let Some(Event { event, .. }) = gilrs.and_then(|gilrs| gilrs.next_event()) {
            match event {
                EventType::ButtonPressed(button, _) => {
                    if let Some(button) = gilrs_button_to_gamepad_button(button) {
                        self.handle_player_event(PlayerEvent::GamepadButtonDown { button });
                    }
                }
                EventType::ButtonReleased(button, _) => {
                    if let Some(button) = gilrs_button_to_gamepad_button(button) {
                        self.handle_player_event(PlayerEvent::GamepadButtonUp { button });
                    }
                }
                _ => {}
            }
        }

        // Core loop
        // [NA] This used to be called `MainEventsCleared`, but I think the behaviour is different now.
        // We should look at changing our tick to happen somewhere else if we see any behavioural problems.
        if matches!(self.loaded, LoadingState::Loaded) {
            let new_time = Instant::now();
            let dt = FloatDuration::from_std(new_time.duration_since(self.time));
            if dt.as_millis() > 0.0 {
                self.time = new_time;
                self.host_ticks = self.host_ticks.saturating_add(1);
                self.next_frame_time = self.player.get().map(|mut player| {
                    let tick_start = Instant::now();
                    player.tick(dt);
                    self.performance.record_tick(tick_start.elapsed());
                    new_time + player.time_til_next_frame()
                });
            }
        }

        self.render_movie_if_needed();
        self.update_diagnostics_if_due();
    }

    fn handle_player_event(&mut self, event: PlayerEvent) -> bool {
        // Apply any pending mouse moves, so that the movie sees the latest
        // position before e.g. a click.
        self.flush_mouse_move();
        let handled = self.player.handle_event(event);

        // Handling an event may have made the movie need rendering (on demand).
        self.render_movie_if_needed();
        handled
    }

    fn flush_mouse_move(&mut self) {
        if !std::mem::take(&mut self.mouse_move_pending) {
            return;
        }

        let (x, y) = self.gui.window_to_movie_position(self.mouse_pos);
        self.player.handle_event(PlayerEvent::MouseMove { x, y });
        self.render_movie_if_needed();
    }

    fn render_movie_if_needed(&mut self) {
        let mut player = self.player.get();
        let player_needs_render = player.as_ref().is_some_and(|p| p.needs_render());
        let gui_needs_render = self.gui.needs_render();
        if !player_needs_render && !gui_needs_render {
            return;
        }

        let now = Instant::now();
        let mut should_request_redraw = gui_needs_render;

        if player_needs_render
            && !self.minimized
            && !self.occluded
            && self.frame_deadline.should_redraw(now)
            && let Some(player) = player.as_deref_mut()
        {
            let target_fps = player.frame_rate();
            let render_start = Instant::now();
            player.render();
            self.performance.record_render(render_start.elapsed());
            self.rendered_frames = self.rendered_frames.saturating_add(1);
            self.frame_deadline.mark_rendered(now, target_fps);
            should_request_redraw = true;
        }

        if should_request_redraw {
            self.gui.window().request_redraw();
        }
    }

    fn next_wake_time(&self) -> Option<Instant> {
        let mut wake = self.next_frame_time;
        if self.show_game_metrics() {
            let sample_at = self.last_diagnostics_sample + Duration::from_secs(1);
            wake = Some(wake.map_or(sample_at, |w| w.min(sample_at)));
        }
        let player_waiting_for_redraw = !self.minimized
            && !self.occluded
            && self.player.get().is_some_and(|p| p.needs_render());
        if player_waiting_for_redraw && let Some(deadline) = self.frame_deadline.next_deadline() {
            wake = Some(wake.map_or(deadline, |w| w.min(deadline)));
        }
        wake
    }

    fn show_game_metrics(&self) -> bool {
        !self.minimized && !self.occluded && self.gui.is_seer2_game() && self.player.get().is_some()
    }

    fn update_diagnostics_if_due(&mut self) {
        if self.last_diagnostics_sample.elapsed() < Duration::from_secs(1) {
            return;
        }
        let show_metrics = self.show_game_metrics();
        if !show_metrics && !self.diagnostics_enabled {
            return;
        }
        let now = Instant::now();
        self.last_diagnostics_sample = now;

        let metrics = self.process_diagnostics.sample();
        let perf_snapshot = self.performance.snapshot_and_reset_window(now);
        if show_metrics {
            self.gui
                .update_game_metrics(perf_snapshot.render_hz, metrics);
            self.gui.window().request_redraw();
        }
        if !self.diagnostics_enabled {
            return;
        }
        let renderer_info = self.player.diagnostic_info().unwrap_or_default();

        match metrics {
            Some(metrics) => tracing::info!(
                target: "ruffle_desktop::diagnostics",
                "perf {} {} host_ticks={} rendered_frames={} {}",
                format_process_metrics(metrics),
                perf_snapshot,
                self.host_ticks,
                self.rendered_frames,
                renderer_info,
            ),
            None => tracing::info!(
                target: "ruffle_desktop::diagnostics",
                "perf process_metrics=unavailable {} host_ticks={} rendered_frames={} {}",
                perf_snapshot,
                self.host_ticks,
                self.rendered_frames,
                renderer_info,
            ),
        }
    }
}

fn format_process_metrics(metrics: ProcessMetrics) -> String {
    let cpu = metrics
        .cpu_percent
        .map(|value| format!("{value:.1}"))
        .unwrap_or_else(|| "n/a".to_string());
    let (rust_live_bytes, rust_peak_bytes, rust_allocs) = crate::rust_heap_stats();

    format!(
        "rss_mb={:.1} peak_rss_mb={:.1} private_mb={:.1} rust_live_mb={:.1} rust_peak_mb={:.1} rust_allocs={} cpu_percent={}",
        bytes_to_mb(metrics.working_set_bytes),
        bytes_to_mb(metrics.peak_working_set_bytes),
        bytes_to_mb(metrics.private_bytes),
        bytes_to_mb(rust_live_bytes),
        bytes_to_mb(rust_peak_bytes),
        rust_allocs,
        cpu,
    )
}

fn bytes_to_mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

pub struct App {
    main_window: Option<MainWindow>,
    network_monitor_window: Option<NetworkMonitorWindow>,
    runtime: Option<tokio::runtime::Runtime>,
    gilrs: Option<Gilrs>,
    event_loop_proxy: EventLoopProxy<RuffleEvent>,
    preferences: GlobalPreferences,
    font_database: fontdb::Database,
}

/// Enters the tokio runtime context.
/// This cannot be a method, as the borrow-checker would complain.
macro_rules! enter_runtime {
    ($this:expr) => {
        let _guard = $this.runtime.as_ref().map(|runtime| runtime.enter());
    };
}

impl App {
    pub fn new(preferences: GlobalPreferences) -> Result<(Self, EventLoop<RuffleEvent>), Error> {
        let event_loop = EventLoop::with_user_event().build()?;

        let mut font_database = fontdb::Database::default();
        font_database.load_system_fonts();

        let gilrs = Gilrs::new()
            .inspect_err(|err| {
                tracing::warn!("Gamepad support could not be initialized: {err}");
            })
            .ok();
        let event_loop_proxy = event_loop.create_proxy();
        let runtime = tokio::runtime::Runtime::new()?;

        Ok((
            Self {
                main_window: None,
                network_monitor_window: None,
                runtime: Some(runtime),
                gilrs,
                event_loop_proxy,
                font_database,
                preferences,
            },
            event_loop,
        ))
    }
}

impl ApplicationHandler<RuffleEvent> for App {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        enter_runtime!(self);

        if cause == StartCause::Init {
            let movie_url = self.preferences.cli.movie_url.clone();
            let icon_bytes = include_bytes!("../assets/favicon-32.rgba");
            let icon =
                Icon::from_rgba(icon_bytes.to_vec(), 32, 32).expect("App icon should be correct");

            let no_gui = self.preferences.cli.no_gui;
            let min_window_size = if no_gui {
                (16, 16)
            } else {
                (350, MENU_HEIGHT + 16)
            }
            .into();
            let preferred_width = self.preferences.cli.width;
            let preferred_height = self.preferences.cli.height;
            let start_fullscreen = self.preferences.cli.fullscreen;

            #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
            let mut window_attributes = WindowAttributes::default()
                .with_visible(false)
                .with_title("Seer2 Next Client")
                .with_window_icon(Some(icon))
                .with_min_inner_size(min_window_size);

            #[cfg(target_os = "linux")]
            {
                use winit::platform::startup_notify::{
                    self, EventLoopExtStartupNotify, WindowAttributesExtStartupNotify,
                };
                use winit::platform::wayland::WindowAttributesExtWayland;
                window_attributes = window_attributes.with_name("rs.ruffle.Ruffle", "main");
                if let Some(token) = event_loop.read_token_from_env() {
                    startup_notify::reset_activation_token_env();
                    window_attributes = window_attributes.with_activation_token(token);
                }
            }

            let event_loop_proxy = self.event_loop_proxy.clone();
            let preferences = self.preferences.clone();
            let window = event_loop
                .create_window(window_attributes)
                .expect("Window should be created");
            let max_window_size = get_screen_size(&window);
            window.set_max_inner_size(Some(max_window_size));
            let window = Arc::new(window);
            let font_database = self.font_database.clone();

            let mut gui = GuiController::new(
                window.clone(),
                event_loop_proxy.clone(),
                preferences.clone(),
                &font_database,
                movie_url.clone(),
                no_gui,
            )
            .expect("GUI controller should be created");

            let mut player = PlayerController::new(
                event_loop_proxy.clone(),
                window.clone(),
                gui.descriptors().clone(),
                font_database,
                preferences.clone(),
                gui.file_picker(),
            );

            if let Some(movie_url) = &movie_url {
                gui.create_movie(
                    &mut player,
                    LaunchOptions::from(&preferences),
                    ContentDescriptor {
                        url: movie_url.clone(),
                        root_content_path: None,
                    },
                );
            } else {
                gui.show_open_dialog();
            }

            let mut loaded = LoadingState::Loading;

            if movie_url.is_none() {
                // No SWF provided on command line; show window with dummy movie immediately.
                window.set_visible(true);
                loaded = LoadingState::Loaded;
            }

            let diagnostics_enabled = preferences.cli.diagnostics;
            let now = Instant::now();

            self.main_window = Some(MainWindow {
                diagnostics_enabled,
                preferences,
                gui,
                player,
                min_window_size,
                max_window_size,
                no_gui,
                preferred_width,
                preferred_height,
                start_fullscreen,
                loaded,
                minimized: false,
                occluded: false,
                mouse_pos: PhysicalPosition::new(0.0, 0.0),
                mouse_move_pending: false,
                modifiers: Modifiers::default(),
                time: now,
                next_frame_time: None,
                frame_deadline: FrameDeadline::new(),
                performance: PerformanceTracker::new(now),
                event_loop_proxy,
                process_diagnostics: ProcessDiagnosticsSampler::new(),
                last_diagnostics_sample: now,
                host_ticks: 0,
                rendered_frames: 0,
                movie_size: None,
                last_player_viewport: None,
            });
        }
    }

    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: RuffleEvent) {
        enter_runtime!(self);

        match (&mut self.main_window, event) {
            (Some(main_window), RuffleEvent::TaskPoll(task)) => main_window.player.poll(task),

            (Some(main_window), RuffleEvent::OnMetadata(swf_header)) => {
                main_window.on_metadata(swf_header)
            }

            (Some(main_window), RuffleEvent::ContextMenuItemClicked(index)) => {
                if let Some(mut player) = main_window.player.get() {
                    player.run_context_menu_callback(index);
                }
            }

            (Some(main_window), RuffleEvent::BrowseAndOpen(options, open_type)) => {
                let event_loop = main_window.event_loop_proxy.clone();
                let picker = main_window.gui.file_picker();
                tokio::spawn(async move {
                    let picked = match open_type {
                        OpenType::File => {
                            picker.pick_ruffle_file(None).await.map(|file| (file, None))
                        }
                        OpenType::Directory => picker
                            .pick_ruffle_directory_and_content(None)
                            .await
                            .map(|(dir, file)| (file, Some(dir))),
                    };

                    if let Some(desc) =
                        picked.and_then(|(file, dir)| ContentDescriptor::new_local(&file, dir))
                    {
                        let _ = event_loop.send_event(RuffleEvent::Open(desc, options));
                    }
                });
            }

            (Some(main_window), RuffleEvent::Open(desc, options)) => {
                main_window.movie_size = None;
                main_window.last_player_viewport = None;
                main_window
                    .gui
                    .create_movie(&mut main_window.player, *options, desc);
            }

            (Some(main_window), RuffleEvent::OpenDialog(descriptor)) => {
                main_window.gui.open_dialog(descriptor);
            }

            (Some(main_window), RuffleEvent::CloseFile) => {
                main_window.gui.window().set_title("Ruffle"); // Reset title since file has been closed.
                main_window.movie_size = None;
                main_window.last_player_viewport = None;
                main_window.gui.close_movie(&mut main_window.player);
            }

            (Some(main_window), RuffleEvent::ExportBundle) => {
                main_window.gui.export_bundle();
            }

            (Some(main_window), RuffleEvent::OpenNetworkMonitor) => {
                if let Some(window) = &self.network_monitor_window {
                    window.focus();
                } else {
                    match NetworkMonitorWindow::new(
                        event_loop,
                        main_window.gui.descriptors().clone(),
                        &self.font_database,
                        main_window.preferences.language(),
                        main_window.preferences.theme_preference(),
                    ) {
                        Ok(window) => self.network_monitor_window = Some(window),
                        Err(error) => {
                            tracing::error!("Unable to open the network monitor: {error:#}")
                        }
                    }
                }
            }

            (Some(main_window), RuffleEvent::BrowseSeer2ProxyRoot) => {
                let event_loop = main_window.event_loop_proxy.clone();
                let picker = main_window.gui.file_picker();
                tokio::spawn(async move {
                    if let Some(directory) = picker.pick_seer2_proxy_directory().await {
                        let _ =
                            event_loop.send_event(RuffleEvent::SetSeer2ProxyRoot(Some(directory)));
                    }
                });
            }

            (Some(main_window), RuffleEvent::SetSeer2ProxyRoot(proxy_root)) => {
                if let Err(error) = main_window.preferences.write_preferences(|writer| {
                    writer.set_seer2_proxy_root(proxy_root.clone());
                }) {
                    tracing::warn!("Unable to persist the Seer2 proxy directory: {error:#}");
                }
                main_window.gui.set_seer2_proxy_root(proxy_root.clone());
                main_window.player.set_seer2_proxy_root(proxy_root.clone());
                if let Some(proxy_root) = proxy_root {
                    tracing::info!(
                        "Enabled the Seer2 local resource proxy at {}",
                        proxy_root.display()
                    );
                } else {
                    tracing::info!("Disabled the Seer2 local resource proxy");
                }
            }

            (Some(main_window), RuffleEvent::EnterFullScreen) => {
                main_window.set_player_fullscreen(true);
            }

            (Some(main_window), RuffleEvent::ExitFullScreen) => {
                main_window.set_player_fullscreen(false);
            }

            (Some(main_window), RuffleEvent::PlayerNotification(notification)) => {
                match notification {
                    PlayerNotification::ImeNotification(ImeNotification::ImeReady {
                        purpose,
                        cursor_area,
                    }) => {
                        let ime_enabled = main_window.preferences.ime_enabled().unwrap_or(false);
                        main_window.gui.set_ime_allowed(ime_enabled);
                        main_window.gui.set_ime_purpose(purpose);
                        main_window.gui.set_ime_cursor_area(cursor_area);
                    }
                    PlayerNotification::ImeNotification(ImeNotification::ImePurposeUpdated(
                        purpose,
                    )) => {
                        main_window.gui.set_ime_purpose(purpose);
                    }
                    PlayerNotification::ImeNotification(ImeNotification::ImeCursorAreaUpdated(
                        cursor_area,
                    )) => {
                        main_window.gui.set_ime_cursor_area(cursor_area);
                    }
                    PlayerNotification::ImeNotification(ImeNotification::ImeNotReady) => {
                        main_window.gui.set_ime_allowed(false);
                    }
                }
            }

            (_, RuffleEvent::ExitRequested) => {
                event_loop.exit();
            }

            _ => {}
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        enter_runtime!(self);

        if self
            .network_monitor_window
            .as_ref()
            .is_some_and(|window| window.id() == window_id)
        {
            if matches!(event, WindowEvent::CloseRequested) {
                self.network_monitor_window = None;
            } else if let Some(window) = &mut self.network_monitor_window {
                window.window_event(&event);
            }
            return;
        }

        if let Some(main_window) = &mut self.main_window
            && main_window.gui.window().id() == window_id
        {
            main_window.window_event(event_loop, event);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        enter_runtime!(self);

        let mut next_wake = None;
        if let Some(main_window) = &mut self.main_window {
            main_window.about_to_wait(self.gilrs.as_mut());
            next_wake = main_window.next_wake_time();
        }
        if let Some(window) = &mut self.network_monitor_window {
            let monitor_refresh = window.about_to_wait();
            next_wake = Some(next_wake.map_or(monitor_refresh, |wake| wake.min(monitor_refresh)));
        }

        // The event loop is finished; choose the earliest player frame or
        // network-monitor refresh. Any incoming event cancels the wait.
        if let Some(next_wake) = next_wake {
            event_loop.set_control_flow(ControlFlow::WaitUntil(next_wake));
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // `MainWindow` needs a tokio context to properly drop.
        {
            enter_runtime!(self);
            let _ = self.network_monitor_window.take();
            let _ = self.main_window.take();
        }

        // Manually stop the tokio runtime: this makes sure that any pending Player-bound futures
        // are properly cancelled and put back on the winit event loop before it closes, preventing
        // them from being dropped on the wrong thread and causing a panic.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(std::time::Duration::from_secs(1));
        }
    }
}

enum LoadingState {
    Loading,
    WaitingForResize,
    Loaded,
}
