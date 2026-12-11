use crate::backends::DeviceFontRenderer;
use crate::cli::{GameModePreference, OpenUrlMode};
use crate::gui::ThemePreference;
use crate::log::FilenamePattern;
use crate::preferences::storage::StorageBackend;
use crate::preferences::{GlobalPreferencesWatchers, SavedGlobalPreferences};
use ruffle_frontend_utils::parse::DocumentHolder;
use ruffle_render::quality::StageQuality;
use ruffle_render_wgpu::clap::{GpuMemoryHints, GraphicsBackend, PowerPreference};
use std::path::PathBuf;
use toml_edit::value;
use unic_langid::LanguageIdentifier;

pub struct PreferencesWriter<'a>(
    &'a mut DocumentHolder<SavedGlobalPreferences>,
    Option<&'a GlobalPreferencesWatchers>,
);

impl<'a> PreferencesWriter<'a> {
    pub(super) fn new(preferences: &'a mut DocumentHolder<SavedGlobalPreferences>) -> Self {
        Self(preferences, None)
    }

    pub(super) fn set_watchers(&mut self, watchers: &'a GlobalPreferencesWatchers) {
        self.1 = Some(watchers);
    }

    pub fn set_graphics_backend(&mut self, backend: GraphicsBackend) {
        self.0.edit(|values, toml_document| {
            toml_document["graphics_backend"] = value(backend.as_str());
            values.graphics_backend = backend;
        })
    }

    pub fn set_graphics_power_preference(&mut self, preference: PowerPreference) {
        self.0.edit(|values, toml_document| {
            toml_document["graphics_power_preference"] = value(preference.as_str());
            values.graphics_power_preference = preference;
        })
    }

    pub fn set_gpu_memory_hints(&mut self, hints: GpuMemoryHints) {
        self.0.edit(|values, toml_document| {
            toml_document["gpu_memory_hints"] = value(hints.as_str());
            values.gpu_memory_hints = hints;
        })
    }

    pub fn set_soft_filter_scale(&mut self, scale: Option<u8>) {
        self.0.edit(|values, toml_document| {
            let normalized = scale.filter(|v| matches!(v, 50 | 75 | 100));
            if let Some(percent) = normalized {
                toml_document["soft_filter_scale"] = value(i64::from(percent));
            } else {
                toml_document.remove("soft_filter_scale");
            }
            values.soft_filter_scale = normalized;
        })
    }

    pub fn set_max_msaa(&mut self, samples: Option<u32>) {
        self.0.edit(|values, toml_document| {
            let normalized = samples.filter(|v| matches!(v, 1 | 2 | 4 | 8 | 16));
            if let Some(count) = normalized {
                toml_document["max_msaa"] = value(i64::from(count));
            } else {
                toml_document.remove("max_msaa");
            }
            values.max_msaa = normalized;
        })
    }

    pub fn set_default_quality(&mut self, quality: Option<StageQuality>) {
        self.0.edit(|values, toml_document| {
            if let Some(quality) = quality {
                toml_document["default_quality"] = value(quality.to_string());
            } else {
                toml_document.remove("default_quality");
            }
            values.default_quality = quality;
        })
    }

    pub fn set_default_frame_rate(&mut self, frame_rate: Option<f64>) {
        self.0.edit(|values, toml_document| {
            let normalized = frame_rate.filter(|v| v.is_finite() && (1.0..=240.0).contains(v));
            if let Some(fps) = normalized {
                toml_document["default_frame_rate"] = value(fps);
            } else {
                toml_document.remove("default_frame_rate");
            }
            values.default_frame_rate = normalized;
        })
    }

    pub fn set_language(&mut self, language: LanguageIdentifier) {
        self.0.edit(|values, toml_document| {
            toml_document["language"] = value(language.to_string());
            values.language = language;
        })
    }

    pub fn set_output_device(&mut self, name: Option<String>) {
        self.0.edit(|values, toml_document| {
            if let Some(name) = &name {
                toml_document["output_device"] = value(name);
            } else {
                toml_document.remove("output_device");
            }
            values.output_device = name;
        })
    }

    pub fn set_mute(&mut self, mute: bool) {
        self.0.edit(|values, toml_document| {
            toml_document["mute"] = value(mute);
            values.mute = mute;
        })
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.0.edit(|values, toml_document| {
            toml_document["volume"] = value(volume as f64);
            values.volume = volume;
        })
    }

    pub fn set_enable_openh264(&mut self, enable: bool) {
        self.0.edit(|values, toml_document| {
            toml_document["enable_openh264"] = value(enable);
            values.enable_openh264 = enable;
        })
    }

    pub fn set_log_filename_pattern(&mut self, pattern: FilenamePattern) {
        self.0.edit(|values, toml_document| {
            toml_document["log"]["filename_pattern"] = value(pattern.as_str());
            values.log.filename_pattern = pattern;
        })
    }

    pub fn set_storage_backend(&mut self, backend: StorageBackend) {
        self.0.edit(|values, toml_document| {
            toml_document["storage"]["backend"] = value(backend.as_str());
            values.storage.backend = backend;
        })
    }

    pub fn set_recent_limit(&mut self, limit: usize) {
        self.0.edit(|values, toml_document| {
            toml_document["recent_limit"] = value(limit as i64);
            values.recent_limit = limit;
        })
    }

    pub fn set_theme_preference(&mut self, theme_preference: ThemePreference) {
        self.0.edit(|values, toml_document| {
            if let Some(theme_preference) = theme_preference.as_str() {
                toml_document["theme"] = value(theme_preference);
            } else {
                toml_document.remove("theme");
            }
            values.theme_preference = theme_preference;
        });
        if let Some(watcher) = self.1.map(|w| &w.theme_preference_watcher) {
            let _ = watcher.send(theme_preference);
        }
    }

    pub fn set_gamemode_preference(&mut self, gamemode_preference: GameModePreference) {
        self.0.edit(|values, toml_document| {
            if let Some(gamemode_preference) = gamemode_preference.as_str() {
                toml_document["gamemode"] = value(gamemode_preference);
            } else {
                toml_document.remove("gamemode");
            }
            values.gamemode_preference = gamemode_preference;
        });
    }

    pub fn set_open_url_mode(&mut self, open_url_mode: OpenUrlMode) {
        self.0.edit(|values, toml_document| {
            if let Some(open_url_mode) = open_url_mode.as_str() {
                toml_document["open_url_mode"] = value(open_url_mode);
            } else {
                toml_document.remove("open_url_mode");
            }
            values.open_url_mode = open_url_mode;
        });
    }

    pub fn set_ime_enabled(&mut self, ime_enabled: Option<bool>) {
        self.0.edit(|values, toml_document| {
            if let Some(ime_enabled) = ime_enabled {
                toml_document["ime"]["enabled"] = value(ime_enabled);
            } else {
                toml_document["ime"]["enabled"] = toml_edit::Item::None;
            }
            values.ime_enabled = ime_enabled;
        });
    }

    pub fn set_device_font_renderer(&mut self, device_font_renderer: Option<DeviceFontRenderer>) {
        self.0.edit(|values, toml_document| {
            if let Some(device_font_renderer) = device_font_renderer {
                toml_document["device_font_renderer"] = value(device_font_renderer.as_str());
            } else {
                toml_document.remove("device_font_renderer");
            }
            values.device_font_renderer = device_font_renderer;
        });
    }

    pub fn set_seer2_proxy_root(&mut self, proxy_root: Option<PathBuf>) {
        self.0.edit(|values, toml_document| {
            if let Some(proxy_root) = &proxy_root {
                toml_document["seer2_proxy_root"] =
                    value(proxy_root.to_string_lossy().into_owned());
            } else {
                toml_document.remove("seer2_proxy_root");
            }
            values.seer2_proxy_root = proxy_root;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preferences::read::read_preferences;
    use fluent_templates::loader::langid;

    ruffle_frontend_utils::define_serialization_test_helpers!(
        read_preferences,
        SavedGlobalPreferences,
        PreferencesWriter
    );

    #[test]
    fn set_graphics_backend() {
        test(
            "",
            |writer| writer.set_graphics_backend(GraphicsBackend::Default),
            "graphics_backend = \"default\"\n",
        );

        test(
            "graphics_backend = \"fast\"",
            |writer| writer.set_graphics_backend(GraphicsBackend::Vulkan),
            "graphics_backend = \"vulkan\"\n",
        );
    }

    #[test]
    fn set_graphics_power_preference() {
        test(
            "",
            |writer| writer.set_graphics_power_preference(PowerPreference::High),
            "graphics_power_preference = \"high\"\n",
        );

        test(
            "graphics_power_preference = \"fast\"",
            |writer| writer.set_graphics_power_preference(PowerPreference::Low),
            "graphics_power_preference = \"low\"\n",
        );
    }

    #[test]
    fn set_language() {
        test(
            "",
            |writer| writer.set_language(langid!("en-US")),
            "language = \"en-US\"\n",
        );

        test(
            "language = \"???\"",
            |writer| writer.set_language(langid!("en-Latn-US-valencia")),
            "language = \"en-Latn-US-valencia\"\n",
        );
    }

    #[test]
    fn set_output_device() {
        test(
            "",
            |writer| writer.set_output_device(Some("Speakers".to_string())),
            "output_device = \"Speakers\"\n",
        );

        test(
            "output_device = \"Speakers\"",
            |writer| writer.set_output_device(None),
            "",
        );
    }

    #[test]
    fn set_volume() {
        test("", |writer| writer.set_volume(0.5), "volume = 0.5\n");
    }

    #[test]
    fn set_mute() {
        test("", |writer| writer.set_mute(true), "mute = true\n");
        test(
            "mute = true",
            |writer| writer.set_mute(false),
            "mute = false\n",
        );
    }

    #[test]
    fn set_enable_openh264() {
        test(
            "",
            |writer| writer.set_enable_openh264(false),
            "enable_openh264 = false\n",
        );
        test(
            "enable_openh264 = false",
            |writer| writer.set_enable_openh264(true),
            "enable_openh264 = true\n",
        );
    }

    #[test]
    fn set_log_filename_pattern() {
        test(
            "",
            |writer| writer.set_log_filename_pattern(FilenamePattern::WithTimestamp),
            "log = { filename_pattern = \"with_timestamp\" }\n",
        );
        test(
            "log = { filename_pattern = \"with_timestamp\" }\n",
            |writer| writer.set_log_filename_pattern(FilenamePattern::SingleFile),
            "log = { filename_pattern = \"single_file\" }\n",
        );
        test(
            "[log]\nfilename_pattern = \"with_timestamp\"\n",
            |writer| writer.set_log_filename_pattern(FilenamePattern::SingleFile),
            "[log]\nfilename_pattern = \"single_file\"\n",
        );
    }

    #[test]
    fn set_storage_backend() {
        test(
            "",
            |writer| writer.set_storage_backend(StorageBackend::Disk),
            "storage = { backend = \"disk\" }\n",
        );
        test(
            "storage = { backend = \"disk\" }\n",
            |writer| writer.set_storage_backend(StorageBackend::Memory),
            "storage = { backend = \"memory\" }\n",
        );
        test(
            "[storage]\nbackend = \"disk\"\n",
            |writer| writer.set_storage_backend(StorageBackend::Memory),
            "[storage]\nbackend = \"memory\"\n",
        );
    }

    #[test]
    fn set_recent_limit() {
        test(
            "",
            |writer| writer.set_recent_limit(40),
            "recent_limit = 40\n",
        );
        test(
            "recent_limit = 5",
            |writer| writer.set_recent_limit(15),
            "recent_limit = 15\n",
        );
    }

    #[test]
    fn set_theme() {
        test(
            "theme = 6\n",
            |writer| writer.set_theme_preference(ThemePreference::Dark),
            "theme = \"dark\"\n",
        );
        test(
            "theme = \"dark\"",
            |writer| writer.set_theme_preference(ThemePreference::System),
            "",
        );
    }

    #[test]
    fn set_gamemode() {
        test(
            "gamemode = 6\n",
            |writer| writer.set_gamemode_preference(GameModePreference::Off),
            "gamemode = \"off\"\n",
        );
        test(
            "gamemode = \"on\"",
            |writer| writer.set_gamemode_preference(GameModePreference::Default),
            "",
        );
    }

    #[test]
    fn set_open_url_mode() {
        test(
            "open_url_mode = 6\n",
            |writer| writer.set_open_url_mode(OpenUrlMode::Allow),
            "open_url_mode = \"allow\"\n",
        );
        test(
            "open_url_mode = \"deny\"",
            |writer| writer.set_open_url_mode(OpenUrlMode::Confirm),
            "",
        );
    }

    #[test]
    fn set_ime_enabled() {
        test(
            "ime.enabled = true\n",
            |writer| writer.set_ime_enabled(Some(false)),
            "ime.enabled = false\n",
        );
        test(
            "ime = {}",
            |writer| writer.set_ime_enabled(Some(true)),
            "ime = { enabled = true }\n",
        );
        test(
            "ime.enabled = false",
            |writer| writer.set_ime_enabled(None),
            "",
        );
    }

    #[test]
    fn set_device_font_renderer() {
        test(
            "",
            |writer| writer.set_device_font_renderer(Some(DeviceFontRenderer::Embedded)),
            "device_font_renderer = \"embedded\"\n",
        );
        test(
            "device_font_renderer = \"embedded\"",
            |writer| writer.set_device_font_renderer(Some(DeviceFontRenderer::Freetype)),
            "device_font_renderer = \"freetype\"\n",
        );
        test(
            "device_font_renderer = \"freetype\"",
            |writer| writer.set_device_font_renderer(None),
            "",
        );
    }

    #[test]
    fn set_seer2_proxy_root() {
        test(
            "",
            |writer| writer.set_seer2_proxy_root(Some(PathBuf::from("D:/seer2-proxy"))),
            "seer2_proxy_root = \"D:/seer2-proxy\"\n",
        );
        test(
            "seer2_proxy_root = \"D:/seer2-proxy\"",
            |writer| writer.set_seer2_proxy_root(None),
            "",
        );
    }

    #[test]
    fn set_performance_and_display_preferences() {
        test(
            "",
            |writer| {
                writer.set_gpu_memory_hints(GpuMemoryHints::Compact);
                writer.set_soft_filter_scale(Some(50));
                writer.set_max_msaa(Some(2));
                writer.set_default_quality(Some(StageQuality::Best));
                writer.set_default_frame_rate(Some(60.0));
            },
            "gpu_memory_hints = \"compact\"\nsoft_filter_scale = 50\nmax_msaa = 2\ndefault_quality = \"best\"\ndefault_frame_rate = 60.0\n",
        );
        test(
            "soft_filter_scale = 50\nmax_msaa = 2\ndefault_quality = \"best\"\ndefault_frame_rate = 60.0\n",
            |writer| {
                writer.set_soft_filter_scale(None);
                writer.set_max_msaa(None);
                writer.set_default_quality(None);
                writer.set_default_frame_rate(None);
            },
            "",
        );
    }
}
