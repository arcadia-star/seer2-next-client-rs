#![deny(clippy::unwrap_used)]
#![windows_subsystem = "windows"]

mod farx;
mod locale;
mod network_monitor;
mod resource_rules;
mod rule_editor;
mod seer2_virtual_http;

use crate::locale::text;
use crate::network_monitor::NetworkMonitorWindow;
use crate::seer2_virtual_http::{
    SEER2_RELEASES_URL, Seer2VirtualHttp, clear_seer2_file_cache, reset_seer2_version_manifest,
    seer2_cache_metrics,
};
use anyhow::Error;
use clap::Parser;
use egui::{Align2, Button, Grid, Image, Key, RichText, Widget};
use rfd::{MessageButtons, MessageDialog, MessageLevel};
use ruffle_desktop::custom_event::RuffleEvent;
use ruffle_desktop::diagnostics::ProcessMetrics;
use ruffle_desktop::extension::{
    AppBranding, DesktopExtension, ExtensionAppContext, ExtensionMenuContext, NavigatorHookResult,
};
use ruffle_desktop::player::LaunchOptions;
use ruffle_desktop::preferences::GlobalPreferences;
use ruffle_frontend_utils::content::ContentDescriptor;
use std::any::Any;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;
use unic_langid::LanguageIdentifier;
use url::Url;
use winit::event::WindowEvent;
use winit::window::WindowId;

const SEER2_GAME_HOME_URL: &str = "http://seer2.client/seer2/Client.swf";
const SEER2_PROXY_ROOT_PREF_KEY: &str = "seer2_proxy_root";
const SEER2_SHOW_STATUS_OVERLAY_PREF_KEY: &str = "seer2_show_status_overlay";
const SEER2_REPO_URL: &str = "https://github.com/arcadia-star/seer2-next-client-rs";
const SEER2_ISSUES_URL: &str = "https://github.com/arcadia-star/seer2-next-client-rs/issues";
const SEER2_PROJECT_HOME_URL: &str = "http://733702.xyz";

const APP_WINDOW_TITLE: &str = if cfg!(feature = "demo120") {
    concat!(
        "阿卡迪亚:传说 by 改服项目组 v",
        env!("CARGO_PKG_VERSION"),
        " ",
        env!("SEER2_PLATFORM"),
        " [demo120]"
    )
} else {
    concat!(
        "阿卡迪亚:传说 by 改服项目组 v",
        env!("CARGO_PKG_VERSION"),
        " ",
        env!("SEER2_PLATFORM")
    )
};

pub(crate) fn load_app_icon() -> Option<winit::window::Icon> {
    const ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");
    let image = image::load_from_memory(ICON_PNG).ok()?.into_rgba8();
    let (width, height) = image.dimensions();
    winit::window::Icon::from_rgba(image.into_raw(), width, height).ok()
}

#[cfg(feature = "tracy")]
#[global_allocator]
static GLOBAL: tracing_tracy::client::ProfiledAllocator<std::alloc::System> =
    tracing_tracy::client::ProfiledAllocator::new(std::alloc::System, 0);

#[cfg(all(feature = "alloc_stats", not(feature = "tracy")))]
mod counting_alloc {
    use std::alloc::{GlobalAlloc, Layout};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub static RUST_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
    pub static RUST_PEAK_BYTES: AtomicU64 = AtomicU64::new(0);
    pub static RUST_LIVE_ALLOCS: AtomicU64 = AtomicU64::new(0);

    pub struct CountingAllocator<A>(pub A);

    #[inline]
    fn record_add(bytes: u64) {
        let now = RUST_LIVE_BYTES.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let mut peak = RUST_PEAK_BYTES.load(Ordering::Relaxed);
        while now > peak {
            match RUST_PEAK_BYTES.compare_exchange_weak(
                peak,
                now,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => peak = actual,
            }
        }
    }

    unsafe impl<A: GlobalAlloc> GlobalAlloc for CountingAllocator<A> {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { self.0.alloc(layout) };
            if !ptr.is_null() {
                record_add(layout.size() as u64);
                RUST_LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
            }
            ptr
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { self.0.alloc_zeroed(layout) };
            if !ptr.is_null() {
                record_add(layout.size() as u64);
                RUST_LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { self.0.dealloc(ptr, layout) };
            RUST_LIVE_BYTES.fetch_sub(layout.size() as u64, Ordering::Relaxed);
            RUST_LIVE_ALLOCS.fetch_sub(1, Ordering::Relaxed);
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let new_ptr = unsafe { self.0.realloc(ptr, layout, new_size) };
            if !new_ptr.is_null() {
                let old_size = layout.size() as u64;
                let new_sz = new_size as u64;
                if new_sz >= old_size {
                    record_add(new_sz - old_size);
                } else {
                    RUST_LIVE_BYTES.fetch_sub(old_size - new_sz, Ordering::Relaxed);
                }
            }
            new_ptr
        }
    }
}

#[cfg(all(feature = "alloc_stats", not(feature = "tracy")))]
#[global_allocator]
static GLOBAL: counting_alloc::CountingAllocator<mimalloc::MiMalloc> =
    counting_alloc::CountingAllocator(mimalloc::MiMalloc);

#[cfg(not(any(feature = "tracy", feature = "alloc_stats")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(feature = "alloc_stats", not(feature = "tracy")))]
fn rust_heap_stats() -> Option<(u64, u64, u64)> {
    use std::sync::atomic::Ordering;
    Some((
        counting_alloc::RUST_LIVE_BYTES.load(Ordering::Relaxed),
        counting_alloc::RUST_PEAK_BYTES.load(Ordering::Relaxed),
        counting_alloc::RUST_LIVE_ALLOCS.load(Ordering::Relaxed),
    ))
}

#[cfg(not(all(feature = "alloc_stats", not(feature = "tracy"))))]
fn rust_heap_stats() -> Option<(u64, u64, u64)> {
    None
}

#[derive(Parser, Debug)]
#[clap(
    name = "阿卡迪亚:传说 (Seer2 Next Client)",
    author,
    version = env!("CARGO_PKG_VERSION"),
    subcommand_negates_reqs = true
)]
struct Seer2Opt {
    #[clap(flatten)]
    ruffle: ruffle_desktop::cli::Opt,

    /// Intercept Seer2 HTTP requests in-process without opening a local port.
    #[clap(long, action)]
    seer2_virtual_http: bool,

    /// Local resource proxy directory for Seer2 virtual HTTP.
    #[clap(long)]
    seer2_proxy_root: Option<PathBuf>,

    /// Directory used to store compatible Seer2 encrypted cache files.
    #[clap(long)]
    seer2_cache_directory: Option<PathBuf>,
}

enum Seer2Event {
    OpenNetworkMonitor,
    BrowseSeer2ProxyRoot,
    SetSeer2ProxyRoot(Option<PathBuf>),
}

struct Seer2Extension {
    rules: Option<resource_rules::RuleStore>,
    virtual_http_enabled: bool,
    cli_proxy_root: Option<PathBuf>,
    proxy_root_override: Option<Option<PathBuf>>,
    cache_directory_override: Option<PathBuf>,
    active_virtual_http: Option<Seer2VirtualHttp>,
    network_monitor_window: Option<NetworkMonitorWindow>,
    show_status_overlay: Option<bool>,
    show_about_seer2: bool,
    confirm_clear_file_cache: bool,
    focus_clear_file_cache_no: bool,
}

impl Seer2Extension {
    fn new(opt: &Seer2Opt) -> Self {
        Self {
            rules: None,
            virtual_http_enabled: opt.seer2_virtual_http,
            cli_proxy_root: opt.seer2_proxy_root.clone(),
            proxy_root_override: None,
            cache_directory_override: opt.seer2_cache_directory.clone(),
            active_virtual_http: None,
            network_monitor_window: None,
            show_status_overlay: None,
            show_about_seer2: false,
            confirm_clear_file_cache: false,
            focus_clear_file_cache_no: false,
        }
    }

    fn status_overlay_enabled(&mut self, preferences: &GlobalPreferences) -> bool {
        *self.show_status_overlay.get_or_insert_with(|| {
            preferences
                .custom_string(SEER2_SHOW_STATUS_OVERLAY_PREF_KEY)
                .as_deref()
                != Some("false")
        })
    }

    fn rules(&mut self, preferences: &GlobalPreferences) -> resource_rules::RuleStore {
        self.rules
            .get_or_insert_with(|| {
                resource_rules::RuleStore::open(preferences.cli.config.join("resource-rules.json"))
            })
            .clone()
    }

    fn effective_proxy_root(&self, preferences: &GlobalPreferences) -> Option<PathBuf> {
        if let Some(override_val) = &self.proxy_root_override {
            return override_val.clone();
        }
        self.cli_proxy_root.clone().or_else(|| {
            preferences
                .custom_string(SEER2_PROXY_ROOT_PREF_KEY)
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
        })
    }

    fn is_seer2_game(&self, content: Option<&(ContentDescriptor, LaunchOptions)>) -> bool {
        self.active_virtual_http.is_some()
            && content.is_some_and(|(descriptor, _)| is_seer2_client_url(&descriptor.url))
    }

    fn open_game_home(&mut self, ctx: &ExtensionMenuContext<'_>, local_server_test: bool) {
        self.virtual_http_enabled = true;
        let options = ctx.default_launch_options.clone();
        let mut url = Url::parse(SEER2_GAME_HOME_URL).expect("Seer2 game home URL should be valid");
        if local_server_test {
            url.query_pairs_mut().append_pair("local", "ture");
        }
        let _ = ctx.event_loop.send_event(RuffleEvent::Open(
            ContentDescriptor::new_remote(url),
            Box::new(options),
        ));
    }

    fn cache_metrics_menu(&mut self, locale: &LanguageIdentifier, ui: &mut egui::Ui) {
        ui.menu_button(text(locale, "cache-metrics-menu"), |ui| {
            if ui
                .button(text(locale, "cache-metrics-refresh-manifest"))
                .on_hover_text(text(locale, "cache-metrics-refresh-manifest-tooltip"))
                .clicked()
            {
                reset_seer2_version_manifest();
                tracing::info!("Reset the cached Seer2 version root and Bloom manifest");
                ui.close();
            }
            if ui
                .button(text(locale, "cache-metrics-clear-files"))
                .on_hover_text(text(locale, "cache-metrics-clear-files-tooltip"))
                .clicked()
            {
                ui.close();
                self.confirm_clear_file_cache = true;
                self.focus_clear_file_cache_no = true;
            }
        });
    }

    fn seer2_proxy_button(&self, ctx: &ExtensionMenuContext<'_>, ui: &mut egui::Ui) {
        let locale = ctx.locale;
        let proxy_root = self.effective_proxy_root(ctx.preferences);
        let label = if let Some(proxy_root) = &proxy_root {
            format!(
                "{}({})",
                text(locale, "seer2-proxy-label"),
                proxy_root.display()
            )
        } else {
            text(locale, "seer2-proxy-label").to_string()
        };
        let tooltip = if proxy_root.is_some() {
            text(locale, "seer2-proxy-disable-tooltip")
        } else {
            text(locale, "seer2-proxy-enable-tooltip")
        };
        let can_change = ctx.currently_opened.is_some() && self.active_virtual_http.is_some();

        if ui
            .add_enabled(can_change, Button::new(label))
            .on_hover_text(tooltip)
            .clicked()
        {
            ui.close();
            let event = if proxy_root.is_some() {
                Seer2Event::SetSeer2ProxyRoot(None)
            } else {
                Seer2Event::BrowseSeer2ProxyRoot
            };
            let _ = ctx
                .event_loop
                .send_event(RuffleEvent::Extension(Box::new(event)));
        }
    }

    fn show_about_seer2_dialog(&mut self, locale: &LanguageIdentifier, egui_ctx: &egui::Context) {
        if !self.show_about_seer2 {
            return;
        }
        let mut keep_open = true;
        egui::Window::new(text(locale, "about-seer2-title"))
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut keep_open)
            .show(egui_ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add(
                        Image::new(egui::include_image!("../assets/icon-256.png"))
                            .fit_to_exact_size(egui::vec2(72.0, 72.0)),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(text(locale, "about-seer2-name"))
                            .size(18.0)
                            .strong(),
                    );
                    ui.weak(text(locale, "about-seer2-subtitle"));
                    ui.add_space(10.0);

                    Grid::new("about_seer2_info")
                        .striped(true)
                        .spacing([14.0, 5.0])
                        .show(ui, |ui| {
                            ui.label(text(locale, "about-seer2-version"));
                            let version_text = if cfg!(feature = "demo120") {
                                format!("v{} [demo120]", env!("CARGO_PKG_VERSION"))
                            } else {
                                format!("v{}", env!("CARGO_PKG_VERSION"))
                            };
                            ui.label(version_text);
                            ui.end_row();

                            ui.label(text(locale, "about-seer2-platform"));
                            ui.label(env!("SEER2_PLATFORM"));
                            ui.end_row();

                            ui.label(text(locale, "about-seer2-engine"));
                            ui.label(format!("Ruffle {}", ruffle_desktop::RUFFLE_VERSION));
                            ui.end_row();

                            let git_sha = env!("SEER2_GIT_SHA");
                            if !git_sha.is_empty() {
                                ui.label(text(locale, "about-seer2-commit"));
                                ui.hyperlink_to(
                                    git_sha,
                                    format!("{SEER2_REPO_URL}/commit/{git_sha}"),
                                );
                                ui.end_row();
                            }

                            ui.label(text(locale, "about-seer2-features"));
                            ui.label(text(locale, "about-seer2-features-list"));
                            ui.end_row();

                            ui.label(text(locale, "about-seer2-repo"));
                            ui.hyperlink_to(SEER2_REPO_URL, SEER2_REPO_URL);
                            ui.end_row();
                        });

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.hyperlink_to(text(locale, "about-seer2-visit-github"), SEER2_REPO_URL);
                        ui.separator();
                        ui.hyperlink_to(
                            text(locale, "about-seer2-visit-releases"),
                            SEER2_RELEASES_URL,
                        );
                        ui.separator();
                        ui.hyperlink_to(text(locale, "about-seer2-visit-issues"), SEER2_ISSUES_URL);
                        ui.separator();
                        ui.hyperlink_to(
                            text(locale, "about-seer2-visit-home"),
                            SEER2_PROJECT_HOME_URL,
                        );
                        ui.shrink_width_to_current();
                    });
                });
            });
        if !keep_open || egui_ctx.input(|input| input.key_pressed(Key::Escape)) {
            self.show_about_seer2 = false;
        }
    }

    fn show_clear_file_cache_confirmation(
        &mut self,
        ctx: &ExtensionMenuContext<'_>,
        egui_ctx: &egui::Context,
    ) {
        if !self.confirm_clear_file_cache {
            return;
        }

        let locale = ctx.locale;
        let request_no_focus = std::mem::take(&mut self.focus_clear_file_cache_no);
        let mut keep_open = true;
        let mut confirmed = false;
        let mut rejected = false;
        egui::Window::new(text(locale, "cache-metrics-confirm-title"))
            .open(&mut keep_open)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(egui_ctx, |ui| {
                ui.label(text(locale, "cache-metrics-confirm-body"));
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let no = ui.button(text(locale, "cache-metrics-confirm-no"));
                    if request_no_focus {
                        no.request_focus();
                    }
                    rejected = no.clicked();
                    confirmed = ui
                        .button(text(locale, "cache-metrics-confirm-yes"))
                        .clicked();
                });
            });

        rejected |= egui_ctx.input(|input| input.key_pressed(Key::Escape));
        if confirmed {
            self.confirm_clear_file_cache = false;
            self.clear_file_cache(ctx);
        } else if rejected || !keep_open {
            self.confirm_clear_file_cache = false;
        }
    }

    fn clear_file_cache(&self, ctx: &ExtensionMenuContext<'_>) {
        let options = ctx
            .currently_opened
            .map(|(_, options)| options)
            .unwrap_or(ctx.default_launch_options);
        let directory = self
            .cache_directory_override
            .clone()
            .unwrap_or_else(|| options.cache_directory.join("seer2"));
        match clear_seer2_file_cache(&directory) {
            Ok(result) if result.failed_files == 0 => tracing::info!(
                "Cleared {} Seer2 file-cache entries ({} bytes) from {}",
                result.removed_files,
                result.removed_bytes,
                directory.display()
            ),
            Ok(result) => {
                let error = format!(
                    "Removed {} cache files, but {} files could not be removed.",
                    result.removed_files, result.failed_files
                );
                tracing::warn!("{error}");
                show_cache_error(ctx.locale, &error);
            }
            Err(error) => {
                tracing::error!(
                    "Failed to clear Seer2 file cache {}: {error}",
                    directory.display()
                );
                show_cache_error(ctx.locale, &error.to_string());
            }
        }
    }
}

impl DesktopExtension for Seer2Extension {
    fn branding(&self) -> AppBranding {
        AppBranding {
            app_name: APP_WINDOW_TITLE,
            dir_name: "seer2-next-client-rs",
            default_log_filter: "warn,ruffle=info,seer2_next_client_rs=info,avm_trace=info",
        }
    }

    fn window_icon(&self) -> Option<winit::window::Icon> {
        load_app_icon()
    }

    fn window_title(
        &self,
        movie_url: &Url,
        _content_name: &str,
        _custom_title: Option<&str>,
    ) -> Option<String> {
        is_seer2_client_url(movie_url).then(|| APP_WINDOW_TITLE.to_string())
    }

    fn extra_process_metrics(&self) -> Option<String> {
        let (rust_live_bytes, rust_peak_bytes, rust_allocs) = rust_heap_stats()?;
        Some(format!(
            "rust_live_mb={:.1} rust_peak_mb={:.1} rust_allocs={}",
            rust_live_bytes as f64 / 1_048_576.0,
            rust_peak_bytes as f64 / 1_048_576.0,
            rust_allocs,
        ))
    }

    fn configure_navigator(
        &mut self,
        movie_url: &Url,
        opt: &LaunchOptions,
        preferences: &GlobalPreferences,
    ) -> NavigatorHookResult {
        self.status_overlay_enabled(preferences);
        self.active_virtual_http = None;
        let is_seer2_host = is_seer2_client_url(movie_url);
        if movie_url.scheme() == "http" && (self.virtual_http_enabled || is_seer2_host) {
            let cache_directory = self
                .cache_directory_override
                .clone()
                .unwrap_or_else(|| opt.cache_directory.join("seer2"));
            let proxy_root = self.effective_proxy_root(preferences);
            match Seer2VirtualHttp::new(movie_url, cache_directory.clone(), proxy_root) {
                Ok(mut interceptor) => {
                    interceptor.set_rules(self.rules(preferences));
                    tracing::info!(
                        "Seer2 virtual HTTP enabled for {movie_url}; cache: {}",
                        cache_directory.display()
                    );
                    self.active_virtual_http = Some(interceptor.clone());
                    return NavigatorHookResult {
                        request_interceptor: Some(Rc::new(interceptor)),
                        auto_allow_sockets: is_seer2_host,
                    };
                }
                Err(error) => {
                    tracing::error!("Could not enable Seer2 virtual HTTP: {error}");
                }
            }
        }
        let cache = self
            .cache_directory_override
            .clone()
            .unwrap_or_else(|| opt.cache_directory.join("seer2"));
        match Seer2VirtualHttp::rules_only(movie_url, cache, self.rules(preferences)) {
            Ok(server) => NavigatorHookResult {
                request_interceptor: Some(Rc::new(server)),
                auto_allow_sockets: false,
            },
            Err(err) => {
                tracing::warn!("Failed to install resource rules: {err}");
                NavigatorHookResult::default()
            }
        }
    }

    fn on_movie_closed(&mut self) {
        self.active_virtual_http = None;
        self.confirm_clear_file_cache = false;
        self.focus_clear_file_cache_no = false;
    }

    fn file_menu_top_items(&mut self, ctx: &ExtensionMenuContext<'_>, ui: &mut egui::Ui) {
        if Button::new(text(ctx.locale, "file-menu-game-home"))
            .ui(ui)
            .clicked()
        {
            ui.close();
            self.open_game_home(ctx, false);
        }
        if Button::new(text(ctx.locale, "file-menu-game-home-local"))
            .ui(ui)
            .clicked()
        {
            ui.close();
            self.open_game_home(ctx, true);
        }
        ui.separator();
    }

    fn view_menu_items(&mut self, ctx: &ExtensionMenuContext<'_>, ui: &mut egui::Ui) {
        ui.separator();
        let mut enabled = self.status_overlay_enabled(ctx.preferences);
        if ui
            .checkbox(&mut enabled, text(ctx.locale, "view-menu-status-overlay"))
            .changed()
        {
            self.show_status_overlay = Some(enabled);
            if let Err(error) = ctx.preferences.write_preferences(|writer| {
                writer.set_custom_string(
                    SEER2_SHOW_STATUS_OVERLAY_PREF_KEY,
                    Some(if enabled { "true" } else { "false" }.to_string()),
                );
            }) {
                tracing::warn!("Unable to persist status overlay preference: {error:#}");
            }
        }
    }

    fn debug_menu_items(&mut self, ctx: &ExtensionMenuContext<'_>, ui: &mut egui::Ui) {
        ui.separator();
        if Button::new(text(ctx.locale, "debug-menu-network-monitor"))
            .ui(ui)
            .clicked()
        {
            ui.close();
            let _ = ctx.event_loop.send_event(RuffleEvent::Extension(Box::new(
                Seer2Event::OpenNetworkMonitor,
            )));
        }
    }

    fn help_menu_items(&mut self, ctx: &ExtensionMenuContext<'_>, ui: &mut egui::Ui) {
        if ui
            .button(text(ctx.locale, "help-menu-about-seer2"))
            .clicked()
        {
            self.show_about_seer2 = true;
            ui.close();
        }
    }

    fn extra_menu_bar_items(&mut self, ctx: &ExtensionMenuContext<'_>, ui: &mut egui::Ui) {
        if !ctx.player_active || !self.is_seer2_game(ctx.currently_opened) {
            self.confirm_clear_file_cache = false;
            self.focus_clear_file_cache_no = false;
            return;
        }
        self.cache_metrics_menu(ctx.locale, ui);
        self.seer2_proxy_button(ctx, ui);
    }

    fn show_extra_overlays(&mut self, ctx: &ExtensionMenuContext<'_>, egui_ctx: &egui::Context) {
        self.show_about_seer2_dialog(ctx.locale, egui_ctx);
        if ctx.player_active && self.is_seer2_game(ctx.currently_opened) {
            self.show_clear_file_cache_confirmation(ctx, egui_ctx);
        }
    }

    fn should_show_metrics_overlay(
        &self,
        content: Option<&(ContentDescriptor, LaunchOptions)>,
    ) -> bool {
        self.show_status_overlay.unwrap_or(true) && self.is_seer2_game(content)
    }

    fn metrics_overlay_text(
        &self,
        fps: f64,
        process: Option<ProcessMetrics>,
        _content: Option<&(ContentDescriptor, LaunchOptions)>,
    ) -> Option<String> {
        let cpu = process
            .and_then(|p| p.cpu_percent)
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(|| "—".into());
        let memory = process
            .map(|p| format!("{:.0} MiB", p.working_set_bytes as f64 / 1_048_576.0))
            .unwrap_or_else(|| "—".into());
        let cache = seer2_cache_metrics();
        let fps_label = if cfg!(feature = "demo120") {
            "Render"
        } else {
            "FPS"
        };
        Some(format!(
            "{fps_label} {fps:.1}   CPU {cpu}   Memory {memory}\n\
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
        ))
    }

    fn handle_extension_event(
        &mut self,
        event: Box<dyn Any + Send>,
        ctx: &mut ExtensionAppContext<'_>,
    ) {
        let Ok(event) = event.downcast::<Seer2Event>() else {
            return;
        };
        match *event {
            Seer2Event::OpenNetworkMonitor => {
                if let Some(window) = &self.network_monitor_window {
                    window.focus();
                } else {
                    match NetworkMonitorWindow::new(
                        ctx.event_loop,
                        ctx.descriptors.clone(),
                        ctx.font_database,
                        ctx.preferences.language(),
                        ctx.preferences.theme_preference(),
                        self.rules(ctx.preferences),
                    ) {
                        Ok(window) => self.network_monitor_window = Some(window),
                        Err(error) => {
                            tracing::error!("Unable to open the network monitor: {error:#}")
                        }
                    }
                }
            }
            Seer2Event::BrowseSeer2ProxyRoot => {
                let event_loop = ctx.event_loop_proxy.clone();
                let picker = ctx.file_picker.clone();
                let title =
                    text(&ctx.preferences.language(), "seer2-proxy-picker-title").into_owned();
                tokio::spawn(async move {
                    if let Some(directory) = picker.pick_directory_with_title(&title).await {
                        let _ = event_loop.send_event(RuffleEvent::Extension(Box::new(
                            Seer2Event::SetSeer2ProxyRoot(Some(directory)),
                        )));
                    }
                });
            }
            Seer2Event::SetSeer2ProxyRoot(proxy_root) => {
                let stored = proxy_root
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned());
                if let Err(error) = ctx.preferences.write_preferences(|writer| {
                    writer.set_custom_string(SEER2_PROXY_ROOT_PREF_KEY, stored);
                }) {
                    tracing::warn!("Unable to persist the Seer2 proxy directory: {error:#}");
                }
                self.proxy_root_override = Some(proxy_root.clone());
                if let Some(virtual_http) = &self.active_virtual_http {
                    virtual_http.set_proxy_root(proxy_root.clone());
                }
                if let Some(proxy_root) = proxy_root {
                    tracing::info!(
                        "Enabled the Seer2 local resource proxy at {}",
                        proxy_root.display()
                    );
                } else {
                    tracing::info!("Disabled the Seer2 local resource proxy");
                }
            }
        }
    }

    fn handle_secondary_window_event(&mut self, window_id: WindowId, event: &WindowEvent) -> bool {
        if self
            .network_monitor_window
            .as_ref()
            .is_some_and(|window| window.id() == window_id)
        {
            if matches!(event, WindowEvent::CloseRequested) {
                self.network_monitor_window = None;
            } else if let Some(window) = &mut self.network_monitor_window {
                window.window_event(event);
            }
            return true;
        }
        false
    }

    fn about_to_wait(&mut self) -> Option<Instant> {
        self.network_monitor_window
            .as_mut()
            .map(|window| window.about_to_wait())
    }

    fn on_exit(&mut self) {
        let _ = self.network_monitor_window.take();
    }
}

fn is_seer2_client_url(url: &Url) -> bool {
    url.scheme() == "http"
        && url.host_str().is_some_and(|host| {
            host.trim_end_matches('.')
                .eq_ignore_ascii_case("seer2.client")
        })
}

fn show_cache_error(locale: &LanguageIdentifier, error: &str) {
    MessageDialog::new()
        .set_level(MessageLevel::Error)
        .set_title(text(locale, "cache-metrics-error-title"))
        .set_description(error)
        .set_buttons(MessageButtons::Ok)
        .show();
}

fn main() -> Result<(), Error> {
    let mut opt = Seer2Opt::parse();
    if opt.ruffle.movie_url.is_none() {
        opt.ruffle.movie_url = Some(Url::parse(SEER2_GAME_HOME_URL)?);
        opt.seer2_virtual_http = true;
    }

    let extension = Box::new(Seer2Extension::new(&opt));
    ruffle_desktop::run_with_extension(opt.ruffle, extension)
}
