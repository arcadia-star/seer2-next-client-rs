use crate::backends::{
    DesktopExternalInterfaceProvider, DesktopFSCommandProvider, DesktopNavigatorInterface,
    DesktopUiBackend, PathAllowList,
};
use crate::cli::FilesystemAccessMode;
use crate::cli::GameModePreference;
use crate::custom_event::RuffleEvent;
use crate::gui::{FilePicker, MovieView};
use crate::preferences::GlobalPreferences;
use crate::{CALLSTACK, RENDER_INFO, SWF_INFO};
use anyhow::anyhow;
use ruffle_common::url_ext::UrlExt;
use ruffle_core::backend::navigator::{OwnedFuture, SocketMode};
use ruffle_core::config::Letterbox;
use ruffle_core::events::{GamepadButton, KeyCode};
use ruffle_core::font::DefaultFont;
use ruffle_core::{LoadBehavior, Player, PlayerBuilder, PlayerEvent};
use ruffle_frontend_utils::backends::audio::CpalAudioBackend;
use ruffle_frontend_utils::backends::navigator::{ExternalNavigatorBackend, FutureSpawner};
use crate::seer2_virtual_http::Seer2VirtualHttp;
use ruffle_frontend_utils::bundle::source::BundleSourceError;
use ruffle_frontend_utils::bundle::{Bundle, BundleError};
use ruffle_frontend_utils::content::{ContentDescriptor, PlayingContent};
use ruffle_frontend_utils::player_options::PlayerOptions;
use ruffle_frontend_utils::recents::Recent;
use ruffle_render::backend::RenderBackend;
use ruffle_render::quality::StageQuality;
use ruffle_render_wgpu::backend::WgpuRenderBackend;
use ruffle_render_wgpu::clap::PowerPreference;
use ruffle_render_wgpu::descriptors::Descriptors;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use url::Url;
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

/// Options used when creating a Player (& passed through to a PlayerBuilder).
/// These may be primed by command line arguments.
#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub player: PlayerOptions,
    pub custom_title: Option<String>,
    pub proxy: Option<Url>,
    pub socket_allowed: HashSet<String>,
    pub tcp_connections: Option<SocketMode>,
    pub fullscreen: bool,
    pub save_directory: PathBuf,
    pub cache_directory: PathBuf,
    pub seer2_virtual_http: bool,
    pub seer2_proxy_root: Option<PathBuf>,
    pub seer2_cache_directory: Option<PathBuf>,
    pub filesystem_access_mode: FilesystemAccessMode,
    pub gamepad_button_mapping: HashMap<GamepadButton, KeyCode>,
    pub soft_filter_scale: Option<u8>,
    pub avm2_early_binding_enabled: bool,
    pub avm2_dse_enabled: bool,
}

impl From<&GlobalPreferences> for LaunchOptions {
    fn from(value: &GlobalPreferences) -> Self {
        Self {
            player: PlayerOptions {
                parameters: value.cli.parameters().collect(),
                max_execution_duration: value.cli.max_execution_duration,
                base: value.cli.base.clone(),
                quality: value.default_quality(),
                align: value.cli.align,
                force_align: if value.cli.force_align {
                    Some(true)
                } else {
                    None
                },
                scale: value.cli.scale,
                force_scale: if value.cli.force_scale {
                    Some(true)
                } else {
                    None
                },
                upgrade_to_https: if value.cli.upgrade_to_https {
                    Some(true)
                } else {
                    None
                },
                load_behavior: value.cli.load_behavior,
                letterbox: value.cli.letterbox,
                spoof_url: value.cli.spoof_url.clone(),
                referer: value.cli.referer.clone(),
                cookie: value.cli.cookie.clone(),
                player_version: value.cli.player_version,
                player_runtime: value.cli.player_runtime,
                frame_rate: value.default_frame_rate(),
                dummy_external_interface: if value.cli.dummy_external_interface {
                    Some(true)
                } else {
                    None
                },
            },
            proxy: value.cli.proxy.clone(),
            custom_title: None,
            fullscreen: value.cli.fullscreen,
            save_directory: value.cli.save_directory.clone(),
            cache_directory: value.cli.cache_directory.clone(),
            seer2_virtual_http: value.cli.seer2_virtual_http,
            seer2_proxy_root: value.seer2_proxy_root(),
            seer2_cache_directory: value.cli.seer2_cache_directory.clone(),
            filesystem_access_mode: value.cli.filesystem_access_mode,
            socket_allowed: HashSet::from_iter(value.cli.socket_allow.iter().cloned()),
            tcp_connections: value.cli.tcp_connections,
            gamepad_button_mapping: HashMap::from_iter(value.cli.gamepad_button.iter().cloned()),
            soft_filter_scale: value.soft_filter_scale(),
            avm2_early_binding_enabled: !value.cli.disable_avm2_early_binding,
            avm2_dse_enabled: !value.cli.disable_avm2_dse,
        }
    }
}

fn window_title(content_name: &str, custom_title: Option<&str>) -> String {
    let name = custom_title
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(content_name);
    format!("Seer2 Next Client - {name}")
}

/// Represents a current Player and any associated state with that player,
/// which may be lost when this Player is closed (dropped)
struct ActivePlayer {
    id: PlayerId,
    player: Arc<Mutex<Player>>,
    seer2_virtual_http: Option<Seer2VirtualHttp>,

    #[cfg(target_os = "linux")]
    _gamemode_session: crate::dbus::GameModeSession,
}

impl ActivePlayer {
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        opt: &LaunchOptions,
        event_loop: EventLoopProxy<RuffleEvent>,
        content_descriptor: &ContentDescriptor,
        window: Arc<Window>,
        descriptors: Arc<Descriptors>,
        movie_view: MovieView,
        font_database: Rc<fontdb::Database>,
        preferences: GlobalPreferences,
        file_picker: FilePicker,
    ) -> Self {
        let player_id = PlayerId::new();
        let mut builder = PlayerBuilder::new();

        match CpalAudioBackend::new(preferences.output_device_name().as_deref()) {
            Ok(audio) => {
                builder = builder.with_audio(audio);
            }
            Err(e) => {
                tracing::error!("Unable to create audio device: {}", e);
            }
        };

        let mut content = PlayingContent::DirectFile(content_descriptor.clone());
        if let Some(path) = content_descriptor.url.to_local_file_path() {
            match Bundle::from_path(&path) {
                Ok(bundle) => {
                    if bundle.warnings().is_empty() {
                        tracing::info!("Opening bundle at {path:?}");
                    } else {
                        // TODO: Show warnings to user (toast?)
                        tracing::warn!("Opening bundle at {path:?} with warnings");
                        for warning in bundle.warnings() {
                            tracing::warn!("{warning}");
                        }
                    }
                    content = PlayingContent::Bundle(content_descriptor.clone(), Box::new(bundle));
                }
                Err(
                    BundleError::BundleDoesntExist
                    | BundleError::InvalidSource(BundleSourceError::UnknownSource),
                ) => {
                    // Do nothing and carry on opening it as a swf - this likely isn't a bundle at all
                }
                Err(e) => {
                    // TODO: Visible popup when a bundle (or regular file) fails to open
                    tracing::error!("Couldn't open bundle at {path:?}: {e}");
                }
            }
        }

        let recent_limit = preferences.recent_limit();
        if let Err(e) = preferences.write_recents(|writer| {
            writer.push(
                Recent {
                    content_descriptor: content_descriptor.clone(),
                    name: content.name(),
                },
                recent_limit,
            )
        }) {
            tracing::warn!("Couldn't update recents: {e}");
        }

        let opt = match &content {
            PlayingContent::DirectFile(_) => Cow::Borrowed(opt),
            PlayingContent::Bundle(_, bundle) => {
                let player = opt.player.or(&bundle.information().player);

                Cow::Owned(LaunchOptions {
                    player,
                    custom_title: opt.custom_title.clone(),
                    proxy: opt.proxy.clone(),
                    socket_allowed: opt.socket_allowed.clone(),
                    tcp_connections: opt.tcp_connections,
                    fullscreen: opt.fullscreen,
                    save_directory: opt.save_directory.clone(),
                    cache_directory: opt.cache_directory.clone(),
                    seer2_virtual_http: opt.seer2_virtual_http,
                    seer2_proxy_root: opt.seer2_proxy_root.clone(),
                    seer2_cache_directory: opt.seer2_cache_directory.clone(),
                    filesystem_access_mode: opt.filesystem_access_mode,
                    gamepad_button_mapping: opt.gamepad_button_mapping.clone(),
                    soft_filter_scale: opt.soft_filter_scale,
                    avm2_early_binding_enabled: opt.avm2_early_binding_enabled,
                    avm2_dse_enabled: opt.avm2_dse_enabled,
                })
            }
        };

        let future_spawner = WinitExecutor {
            event_loop: event_loop.clone(),
            player_id,
        };
        let movie_url = content.initial_swf_url().clone();
        let readable_name = content.name();
        let initial_allow_list = PathAllowList::new(content_descriptor);
        let mut navigator = ExternalNavigatorBackend::new(
            opt.player
                .base
                .to_owned()
                .unwrap_or_else(|| movie_url.clone()),
            opt.player.referer.clone(),
            opt.player.cookie.clone(),
            future_spawner,
            opt.proxy.clone(),
            opt.player.upgrade_to_https.unwrap_or_default(),
            opt.socket_allowed.clone(),
            opt.tcp_connections.unwrap_or(SocketMode::Ask),
            Rc::new(content),
            DesktopNavigatorInterface::new(
                preferences.clone(),
                event_loop.clone(),
                initial_allow_list,
                opt.filesystem_access_mode,
                opt.seer2_virtual_http
                    && movie_url.scheme() == "http"
                    && movie_url
                        .host_str()
                        .is_some_and(|host| host.eq_ignore_ascii_case("seer2.client")),
            ),
        );

        let mut seer2_virtual_http = None;
        if opt.seer2_virtual_http {
            let cache_directory = opt
                .seer2_cache_directory
                .clone()
                .unwrap_or_else(|| opt.cache_directory.join("seer2"));
            match Seer2VirtualHttp::new(
                &movie_url,
                cache_directory.clone(),
                opt.seer2_proxy_root.clone(),
            ) {
                Ok(interceptor) => {
                    tracing::info!(
                        "Seer2 virtual HTTP enabled for {movie_url}; cache: {}",
                        cache_directory.display()
                    );
                    navigator.set_request_interceptor(Rc::new(interceptor.clone()));
                    seer2_virtual_http = Some(interceptor);
                }
                Err(error) => {
                    tracing::error!("Could not enable Seer2 virtual HTTP: {error}");
                }
            }
        }

        if cfg!(feature = "external_video") && preferences.openh264_enabled() {
            #[cfg(feature = "external_video")]
            {
                use ruffle_video_external::{
                    backend::ExternalVideoBackend, decoder::openh264::OpenH264Codec,
                };
                let openh264 = tokio::task::block_in_place(|| {
                    OpenH264Codec::load(&opt.cache_directory.join("video"))
                });
                let backend = match openh264 {
                    Ok(codec) => ExternalVideoBackend::new_with_openh264(codec),
                    Err(e) => {
                        tracing::error!("Failed to load OpenH264: {}", e);
                        ExternalVideoBackend::new()
                    }
                };
                builder = builder.with_video(backend);
            }
        } else {
            #[cfg(feature = "software_video")]
            {
                builder =
                    builder.with_video(ruffle_video_software::backend::SoftwareVideoBackend::new());
            }
        }

        #[cfg_attr(not(target_os = "linux"), allow(unused))]
        let gamemode_enable = match preferences.gamemode_preference() {
            GameModePreference::Default => {
                preferences.graphics_power_preference() == PowerPreference::High
            }
            GameModePreference::On => {
                if cfg!(not(target_os = "linux")) {
                    tracing::warn!("Cannot enable GameMode, as it is supported only on Linux");
                }
                true
            }
            GameModePreference::Off => false,
        };

        ruffle_render_wgpu::set_configured_max_msaa(preferences.max_msaa());
        descriptors
            .filters
            .set_soft_filter_scale_override(opt.soft_filter_scale);
        let renderer = WgpuRenderBackend::new(descriptors, movie_view)
            .map_err(|e| anyhow!(e.to_string()))
            .expect("Couldn't create wgpu rendering backend");
        RENDER_INFO.with(|i| *i.borrow_mut() = Some(renderer.debug_info().to_string()));

        if opt.player.dummy_external_interface.unwrap_or_default() {
            builder = builder.with_external_interface(Box::new(DesktopExternalInterfaceProvider {
                spoof_url: opt.player.spoof_url.clone(),
            }));
        }

        if !opt.gamepad_button_mapping.is_empty() {
            builder = builder.with_gamepad_button_mapping(opt.gamepad_button_mapping.clone());
        }

        let (notification_sender, notification_recv) = async_channel::unbounded();

        let event_loop2 = event_loop.clone();
        tokio::spawn(async move {
            while let Ok(notification) = notification_recv.recv().await {
                let event = RuffleEvent::PlayerNotification(notification);
                match event_loop2.send_event(event) {
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
        });

        builder = builder
            .with_navigator(navigator)
            .with_renderer(renderer)
            .with_storage(preferences.storage_backend().create_backend(&opt))
            .with_notification_sender(notification_sender)
            .with_fs_commands(Box::new(DesktopFSCommandProvider {
                event_loop: event_loop.clone(),
            }))
            .with_ui(
                DesktopUiBackend::new(
                    window.clone(),
                    event_loop.clone(),
                    font_database.clone(),
                    preferences,
                    file_picker,
                )
                .expect("Couldn't create ui backend"),
            )
            .with_autoplay(true)
            .with_letterbox(opt.player.letterbox.unwrap_or(Letterbox::On))
            .with_max_execution_duration(opt.player.max_execution_duration.unwrap_or(Duration::MAX))
            .with_quality(opt.player.quality.unwrap_or(StageQuality::High))
            .with_align(
                opt.player.align.unwrap_or_default(),
                opt.player.force_align.unwrap_or_default(),
            )
            .with_scale_mode(
                opt.player.scale.unwrap_or_default(),
                opt.player.force_scale.unwrap_or_default(),
            )
            .with_fullscreen(opt.fullscreen)
            .with_load_behavior(opt.player.load_behavior.unwrap_or(LoadBehavior::Streaming))
            .with_spoofed_url(opt.player.spoof_url.clone().map(|url| url.to_string()))
            .with_page_url(opt.player.spoof_url.clone().map(|url| url.to_string()))
            .with_player_version(opt.player.player_version)
            .with_player_runtime(opt.player.player_runtime.unwrap_or_default())
            .with_frame_rate(opt.player.frame_rate)
            .with_avm2_early_binding_enabled(opt.avm2_early_binding_enabled)
            .with_avm2_dse_enabled(opt.avm2_dse_enabled);
        let player = builder.build();

        window.set_title(&window_title(&readable_name, opt.custom_title.as_deref()));

        SWF_INFO.with(|i| *i.borrow_mut() = Some(readable_name));

        let on_metadata = move |swf_header: &ruffle_core::swf::HeaderExt| {
            let _ = event_loop.send_event(RuffleEvent::OnMetadata(swf_header.clone()));
        };

        {
            let mut player_lock = player.lock().expect("Player lock must be available");
            CALLSTACK.with(|callstack| {
                *callstack.borrow_mut() = Some(player_lock.callstack());
            });
            player_lock.fetch_root_movie(
                movie_url.to_string(),
                opt.player.parameters.to_owned(),
                Box::new(on_metadata),
            );

            player_lock.set_default_font(
                DefaultFont::Serif,
                available_default_fonts(
                    &font_database,
                    vec![
                        "Times New Roman".into(),
                        "Tinos".into(),
                        "Liberation Serif".into(),
                        "DejaVu Serif".into(),
                        "SimSun".into(),
                        "NSimSun".into(),
                        "Noto Serif CJK SC".into(),
                        "Source Han Serif SC".into(),
                        "Microsoft YaHei".into(),
                        "Microsoft JhengHei".into(),
                    ],
                ),
            );
            player_lock.set_default_font(
                DefaultFont::Sans,
                available_default_fonts(
                    &font_database,
                    vec![
                        "Arial".into(),
                        "Arimo".into(),
                        "Liberation Sans".into(),
                        "DejaVu Sans".into(),
                        "Microsoft YaHei".into(),
                        "Microsoft YaHei UI".into(),
                        "SimHei".into(),
                        "SimSun".into(),
                        "Noto Sans CJK SC".into(),
                        "Source Han Sans SC".into(),
                        "Noto Sans CJK".into(),
                        "Source Han Sans".into(),
                        "Microsoft JhengHei".into(),
                        "Segoe UI Emoji".into(),
                        "Segoe UI Symbol".into(),
                        "Noto Color Emoji".into(),
                        "Apple Color Emoji".into(),
                    ],
                ),
            );
            player_lock.set_default_font(
                DefaultFont::Typewriter,
                available_default_fonts(
                    &font_database,
                    vec![
                        "Courier New".into(),
                        "Cousine".into(),
                        "Liberation Mono".into(),
                        "DejaVu Sans Mono".into(),
                        "NSimSun".into(),
                        "SimSun".into(),
                        "DengXian".into(),
                        "Noto Sans Mono CJK SC".into(),
                        "Noto Sans CJK SC".into(),
                    ],
                ),
            );
            player_lock.set_default_font(
                DefaultFont::JapaneseGothic,
                available_default_fonts(
                    &font_database,
                    vec![
                        "ヒラギノ角ゴ Pro W3".into(), // Mac with Japanese environment
                        "MS UI Gothic".into(),        // Windows
                        "Noto Sans CJK JP".into(),    // Linux
                        "Microsoft YaHei".into(),     // Windows Chinese fallback
                        "SimHei".into(),              // Windows Chinese fallback
                        "Noto Sans CJK SC".into(),    // Linux Chinese fallback
                        "Arial Unicode MS".into(),    // Mac fallback
                    ],
                ),
            );
            player_lock.set_default_font(
                DefaultFont::JapaneseGothicMono,
                available_default_fonts(
                    &font_database,
                    vec![
                        "Osaka－等幅".into(),      // Mac with Japanese environment
                        "MS Gothic".into(),        // Windows
                        "Noto Sans CJK JP".into(), // Linux
                        "NSimSun".into(),          // Windows Chinese fallback
                        "SimSun".into(),           // Windows Chinese fallback
                        "Noto Sans CJK SC".into(), // Linux Chinese fallback
                        "Arial Unicode MS".into(), // Mac fallback
                    ],
                ),
            );
            player_lock.set_default_font(
                DefaultFont::JapaneseMincho,
                available_default_fonts(
                    &font_database,
                    vec![
                        "ヒラギノ明朝 Pro W3".into(), // Mac with Japanese environment
                        "MS PMincho".into(),          // Windows
                        "Noto Sans CJK JP".into(),    // Linux
                        "SimSun".into(),              // Windows Chinese fallback
                        "NSimSun".into(),             // Windows Chinese fallback
                        "Noto Serif CJK SC".into(),   // Linux Chinese fallback
                        "Noto Sans CJK SC".into(),    // Linux Chinese fallback
                        "Arial Unicode MS".into(),    // Mac fallback
                    ],
                ),
            );
        }

        Self {
            id: player_id,
            player,
            seer2_virtual_http,
            #[cfg(target_os = "linux")]
            _gamemode_session: crate::dbus::GameModeSession::new(gamemode_enable),
        }
    }
}

/// Owner of a Ruffle Player (via ActivePlayer),
/// responsible for either creating, destroying or communicating with that player.
pub struct PlayerController {
    player: Option<ActivePlayer>,
    event_loop: EventLoopProxy<RuffleEvent>,
    window: Arc<Window>,
    descriptors: Arc<Descriptors>,
    font_database: Rc<fontdb::Database>,
    preferences: GlobalPreferences,
    file_picker: FilePicker,
}

impl PlayerController {
    pub fn new(
        event_loop: EventLoopProxy<RuffleEvent>,
        window: Arc<Window>,
        descriptors: Arc<Descriptors>,
        font_database: fontdb::Database,
        preferences: GlobalPreferences,
        file_picker: FilePicker,
    ) -> Self {
        Self {
            player: None,
            event_loop,
            window,
            descriptors,
            font_database: Rc::new(font_database),
            preferences,
            file_picker,
        }
    }

    pub fn create(
        &mut self,
        opt: &LaunchOptions,
        content_descriptor: &ContentDescriptor,
        movie_view: MovieView,
    ) {
        self.player = Some(ActivePlayer::new(
            opt,
            self.event_loop.clone(),
            content_descriptor,
            self.window.clone(),
            self.descriptors.clone(),
            movie_view,
            self.font_database.clone(),
            self.preferences.clone(),
            self.file_picker.clone(),
        ));
    }

    pub fn destroy(&mut self) {
        self.player = None;
    }

    pub fn set_seer2_proxy_root(&self, proxy_root: Option<PathBuf>) -> bool {
        let Some(interceptor) = self
            .player
            .as_ref()
            .and_then(|player| player.seer2_virtual_http.as_ref())
        else {
            return false;
        };
        interceptor.set_proxy_root(proxy_root);
        true
    }

    pub fn get(&self) -> Option<MutexGuard<'_, Player>> {
        match &self.player {
            None => None,
            // We don't want to return None when the lock fails to grab as that's a fatal error, not a lack of player
            Some(player) => Some(
                player
                    .player
                    .try_lock()
                    .expect("Player lock must be available"),
            ),
        }
    }

    pub fn diagnostic_info(&self) -> Option<String> {
        self.get().map(|player| player.diagnostic_info())
    }

    pub fn handle_event(&self, event: PlayerEvent) -> bool {
        if let Some(mut player) = self.get()
            && player.is_playing()
        {
            return player.handle_event(event);
        }

        false
    }

    pub fn poll(&self, task: PlayerRunnable) {
        // Only run the task if it matches our current player;
        // otherwise it is stale, and should be cancelled (which
        // happens implicitly on drop).
        if let Some(player) = &self.player
            && *task.0.metadata() == player.id
        {
            task.0.run();
        }
    }
}

fn available_default_fonts(database: &fontdb::Database, candidates: Vec<String>) -> Vec<String> {
    let available: Vec<_> = candidates
        .iter()
        .filter(|name| {
            database
                .query(&fontdb::Query {
                    families: &[fontdb::Family::Name(name.as_str())],
                    ..fontdb::Query::default()
                })
                .is_some()
        })
        .cloned()
        .collect();

    if available.is_empty() {
        // Preserve the platform's first conventional fallback if fontdb could
        // not identify any candidate. The UI backend may still know an alias.
        candidates.into_iter().take(1).collect()
    } else {
        available
    }
}

/// A unique identifier for a given `Player` instance.
/// Used to track which player any currently executing future is bound to.
#[derive(Copy, Clone, Eq, PartialEq)]
struct PlayerId(i64);

impl PlayerId {
    fn new() -> Self {
        use std::sync::atomic::{AtomicI64, Ordering};

        static NEXT: AtomicI64 = AtomicI64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(id >= 0, "PlayerId overflowed!");
        Self(id)
    }
}

/// A `Player`-bound future that is currently running.
pub struct PlayerRunnable(async_task::Runnable<PlayerId>);

/// A bare-bones executor that schedules tasks on the winit event loop.
struct WinitExecutor {
    event_loop: EventLoopProxy<RuffleEvent>,
    player_id: PlayerId,
}

impl<E: std::error::Error + 'static> FutureSpawner<E> for WinitExecutor {
    fn spawn(&self, future: OwnedFuture<(), E>) {
        // Discard any errors.
        let future = async {
            if let Err(e) = future.await {
                tracing::error!("Async error: {}", e);
            }
        };

        let event_loop = self.event_loop.clone();
        let scheduler = move |task| {
            let event = RuffleEvent::TaskPoll(PlayerRunnable(task));
            if event_loop.send_event(event).is_err() {
                tracing::error!("Couldn't schedule task - event loop is closed");
            }
        };

        let (runnable, task) = async_task::Builder::new()
            .metadata(self.player_id)
            .spawn_local(|_| future, scheduler);

        // The future should run in the background.
        task.detach();
        // Immediately schedule the future to be polled for the first time.
        runnable.schedule();
    }
}

#[cfg(test)]
mod tests {
    use super::window_title;

    #[test]
    fn custom_window_title() {
        assert_eq!(
            window_title("viewer.swf", Some("Operations Console")),
            "Seer2 Next Client - Operations Console"
        );
    }

    #[test]
    fn content_window_title() {
        assert_eq!(window_title("viewer.swf", None), "Seer2 Next Client - viewer.swf");
    }

    #[test]
    fn blank_custom_window_title() {
        for name in ["", " \t\n", "\u{2003}"] {
            assert_eq!(
                window_title("viewer.swf", Some(name)),
                "Seer2 Next Client - viewer.swf"
            );
        }
    }

    #[test]
    fn custom_window_title_preserves_name() {
        let name = "  Op\u{e9}rations \u{65e5}\u{672c}  ";
        assert_eq!(
            window_title("viewer.swf", Some(name)),
            format!("Seer2 Next Client - {name}")
        );
    }
}
