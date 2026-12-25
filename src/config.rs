use crate::error::{DomainError, ErrorCode};
use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub podcasts: PodcastSettings,
    pub subtitles: SubtitleSettings,
    pub artwork: ArtworkMode,
    pub keybindings: Keybindings,
    pub mouse: bool,
    pub theme: Theme,
    pub recording_min_free_mb: u64,
    pub auto_sync_days: u16,
    pub resume: ResumeMode,
    pub language: Option<String>,
    pub api_url: Option<String>,
    pub mpv: String,
    pub normalize_loudness: bool,
    pub asiafm_metadata_patch: bool,
    pub audio_device: Option<String>,
    pub ffmpeg: String,
    pub ffprobe: String,
    pub connect_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub playback_timeout_secs: u64,
    pub probe_timeout_secs: u64,
    pub volume: u8,
    pub recording_dir: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            podcasts: PodcastSettings::default(),
            subtitles: SubtitleSettings::default(),
            artwork: ArtworkMode::Off,
            keybindings: Keybindings::default(),
            mouse: true,
            theme: Theme::Default,
            recording_min_free_mb: 16,
            auto_sync_days: 7,
            resume: ResumeMode::Disabled,
            language: None,
            api_url: None,
            mpv: "mpv".into(),
            normalize_loudness: false,
            asiafm_metadata_patch: false,
            audio_device: None,
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            connect_timeout_secs: 5,
            request_timeout_secs: 20,
            playback_timeout_secs: 12,
            probe_timeout_secs: 5,
            volume: 80,
            recording_dir: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubtitleSyncMode {
    #[default]
    Off,
    Delayed,
}

impl SubtitleSyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Delayed => "delayed",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitleVadProfile {
    #[default]
    Standard,
    HighRecall,
}

impl SubtitleVadProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::HighRecall => "high-recall",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum SubtitleTranslationMode {
    #[default]
    Off,
    Bilingual,
    Translated,
}

impl SubtitleTranslationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Bilingual => "bilingual",
            Self::Translated => "translated",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitleTranslationDirection {
    #[default]
    Auto,
    EnZh,
    ZhEn,
}

impl SubtitleTranslationDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::EnZh => "en-zh",
            Self::ZhEn => "zh-en",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SubtitleTranslationSettings {
    pub mode: SubtitleTranslationMode,
    pub direction: SubtitleTranslationDirection,
    pub model_mirror: Option<String>,
}

impl SubtitleTranslationSettings {
    pub fn validate(&self) -> Result<()> {
        let mirror_valid = self.model_mirror.as_ref().is_none_or(|value| {
            reqwest::Url::parse(value).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
        });
        if !mirror_valid {
            bail!(DomainError::new(ErrorCode::TranslateSettings));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SubtitleSettings {
    pub enabled: bool,
    pub sync: SubtitleSyncMode,
    pub sync_delay_secs: u8,
    pub model: String,
    pub language: String,
    pub threads: u8,
    pub max_segment_secs: u8,
    pub vad_profile: SubtitleVadProfile,
    pub uv: String,
    pub model_mirror: Option<String>,
    pub translation: SubtitleTranslationSettings,
}

impl Default for SubtitleSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            sync: SubtitleSyncMode::Off,
            sync_delay_secs: 8,
            model: "sensevoice-small-int8".into(),
            language: "auto".into(),
            threads: 0,
            max_segment_secs: 8,
            vad_profile: SubtitleVadProfile::Standard,
            uv: "uv".into(),
            model_mirror: None,
            translation: SubtitleTranslationSettings::default(),
        }
    }
}

impl SubtitleSettings {
    pub fn validate(&self) -> Result<()> {
        let mirror_valid = self.model_mirror.as_ref().is_none_or(|value| {
            reqwest::Url::parse(value).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
        });
        if !matches!(
            self.model.as_str(),
            "sensevoice-small-int8" | "sensevoice-small-yue-int8" | "qwen3-asr-0.6b-int8"
        ) || !matches!(
            self.language.as_str(),
            "auto" | "zh" | "yue" | "en" | "ja" | "ko"
        ) || (self.model == "qwen3-asr-0.6b-int8" && self.language != "auto")
            || self.threads > 32
            || !(2..=20).contains(&self.max_segment_secs)
            || !(4..=20).contains(&self.sync_delay_secs)
            || self.uv.trim().is_empty()
            || !mirror_valid
        {
            bail!(DomainError::new(ErrorCode::SubtitleSettings));
        }
        self.translation.validate()?;
        Ok(())
    }

    pub fn effective_threads(&self) -> usize {
        if self.threads == 0 {
            (std::thread::available_parallelism().map_or(2, usize::from) / 2).clamp(1, 4)
        } else {
            usize::from(self.threads)
        }
    }

    /// Cap VAD segment length to leave headroom for trailing silence and
    /// inference within `delay_secs`, while still respecting shorter explicit
    /// `max_segment_secs` values.
    pub fn effective_sync_max_segment_secs_for(&self, delay_secs: u8) -> u8 {
        let budget = delay_secs.saturating_sub(2).clamp(2, 5);
        self.max_segment_secs.min(budget)
    }

    pub fn effective_sync_max_segment_secs(&self) -> u8 {
        self.effective_sync_max_segment_secs_for(self.sync_delay_secs)
    }

    /// High-recall Silero VAD sensitivity is scoped strictly to the official
    /// `sensevoice-small-int8` model; other models retain conservative defaults.
    pub fn effective_vad_profile(&self) -> SubtitleVadProfile {
        if self.model == "sensevoice-small-int8"
            && self.vad_profile == SubtitleVadProfile::HighRecall
        {
            SubtitleVadProfile::HighRecall
        } else {
            SubtitleVadProfile::Standard
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtworkMode {
    #[default]
    Off,
    Station,
    Track,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResumeMode {
    #[default]
    Disabled,
    Selection,
    Playback,
}

impl Serialize for ResumeMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Disabled => serializer.serialize_bool(false),
            Self::Playback => serializer.serialize_bool(true),
            Self::Selection => serializer.serialize_str("selection"),
        }
    }
}

impl<'de> Deserialize<'de> for ResumeMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Value {
            Boolean(bool),
            Text(String),
        }
        match Value::deserialize(deserializer)? {
            Value::Boolean(false) => Ok(Self::Disabled),
            Value::Boolean(true) => Ok(Self::Playback),
            Value::Text(value) if value == "selection" => Ok(Self::Selection),
            _ => Err(serde::de::Error::custom(
                "expected false, true, or \"selection\"",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Keybindings {
    pub jump_to_playing: String,
}
impl Default for Keybindings {
    fn default() -> Self {
        Self {
            jump_to_playing: "''".into(),
        }
    }
}

/// Printable sequences (up to four keys), or a named key with optional modifiers.
pub(crate) fn parse_keybinding(
    value: &str,
) -> Option<Vec<(crossterm::event::KeyCode, crossterm::event::KeyModifiers)>> {
    use crossterm::event::{KeyCode, KeyModifiers};
    if let Some(named) = value.strip_prefix('<').and_then(|v| v.strip_suffix('>')) {
        let mut parts = named.split('-');
        let mut modifiers = KeyModifiers::NONE;
        while parts.clone().count() > 1 {
            modifiers |= match parts.next()?.to_ascii_lowercase().as_str() {
                "ctrl" => KeyModifiers::CONTROL,
                "alt" => KeyModifiers::ALT,
                "shift" => KeyModifiers::SHIFT,
                _ => return None,
            };
        }
        let name = parts.next()?;
        let code = match name.to_ascii_lowercase().as_str() {
            "space" => KeyCode::Char(' '),
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "enter" => KeyCode::Enter,
            "tab" => KeyCode::Tab,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            s if s.starts_with('f') && s.len() > 1 => {
                let number = s[1..].parse::<u8>().ok()?;
                if !(1..=12).contains(&number) {
                    return None;
                }
                KeyCode::F(number)
            }
            _ if name.chars().count() == 1 => KeyCode::Char(name.chars().next()?),
            _ => return None,
        };
        if matches!(code, KeyCode::Char('c' | 'C')) && modifiers.contains(KeyModifiers::CONTROL) {
            return None;
        }
        if code == KeyCode::Tab && modifiers.contains(KeyModifiers::SHIFT) {
            modifiers.remove(KeyModifiers::SHIFT);
            return Some(vec![(KeyCode::BackTab, modifiers)]);
        }
        if let KeyCode::Char(c) = code {
            let c = if modifiers.contains(KeyModifiers::CONTROL) {
                c.to_ascii_lowercase()
            } else if modifiers.contains(KeyModifiers::SHIFT) {
                c.to_ascii_uppercase()
            } else {
                c
            };
            modifiers.remove(KeyModifiers::SHIFT);
            return Some(vec![(KeyCode::Char(c), modifiers)]);
        }
        Some(vec![(code, modifiers)])
    } else if !value.starts_with('<')
        && (1..=4).contains(&value.chars().count())
        && value.chars().all(|c| !c.is_control() && !c.is_whitespace())
    {
        Some(
            value
                .chars()
                .map(|c| (KeyCode::Char(c), KeyModifiers::NONE))
                .collect(),
        )
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Default,
    Mono,
    Light,
}

impl Theme {
    pub fn effective(self, no_color: bool) -> Self {
        if no_color { Self::Mono } else { self }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub settings: Settings,
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub recording_dir: PathBuf,
}

impl Config {
    pub fn load(
        config_path: Option<&Path>,
        data_dir: Option<&Path>,
        api: Option<&str>,
    ) -> Result<Self> {
        let dirs = ProjectDirs::from("", "", "radio-cli")
            .context(DomainError::new(ErrorCode::DataDirectory))?;
        let path = config_path
            .map(PathBuf::from)
            .unwrap_or_else(|| dirs.config_dir().join("config.toml"));
        let mut settings: Settings = match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).with_context(|| {
                DomainError::new(ErrorCode::InvalidConfig).with("path", path.display())
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && config_path.is_none() => {
                Settings::default()
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    DomainError::new(ErrorCode::ReadConfig).with("path", path.display())
                });
            }
        };
        if let Some(api) = api {
            settings.api_url = Some(api.to_owned());
        }
        settings.subtitles.validate()?;
        if (!settings.keybindings.jump_to_playing.is_empty()
            && parse_keybinding(&settings.keybindings.jump_to_playing).is_none())
            || settings.recording_min_free_mb == 0
            || settings
                .recording_min_free_mb
                .checked_mul(1024 * 1024)
                .is_none()
            || settings.volume > 100
            || settings
                .audio_device
                .as_ref()
                .is_some_and(|value| value.chars().any(char::is_control))
            || settings.connect_timeout_secs == 0
            || settings.request_timeout_secs == 0
            || settings.playback_timeout_secs == 0
            || settings.probe_timeout_secs == 0
            || settings.connect_timeout_secs > 300
            || settings.request_timeout_secs > 300
            || settings.playback_timeout_secs > 300
            || settings.probe_timeout_secs > 300
        {
            bail!(DomainError::new(ErrorCode::InvalidSettings));
        }
        if let Some(api) = &settings.api_url {
            validate_url(api)?;
        }
        let data_dir = data_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| dirs.data_dir().to_path_buf());
        let data_dir = std::path::absolute(data_dir)?;
        let recording_dir = settings
            .recording_dir
            .clone()
            .unwrap_or_else(|| data_dir.join("recordings"));
        let recording_dir = std::path::absolute(recording_dir)?;
        if let Some(directory) = settings.podcasts.directory.as_mut() {
            *directory = std::path::absolute(&*directory)?;
        }
        let runtime_dir = data_dir.join("run");
        Ok(Self {
            settings,
            config_path: path,
            data_dir,
            runtime_dir,
            recording_dir,
        })
    }

    pub fn prepare(&self) -> Result<()> {
        fs::create_dir_all(&self.data_dir)?;
        fs::create_dir_all(&self.runtime_dir)?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&self.runtime_dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
}

pub fn validate_url(value: &str) -> Result<()> {
    normalized_url(value).map(|_| ())
}

pub fn normalized_url(url: &str) -> Result<String> {
    if url.bytes().any(|b| b.is_ascii_control()) {
        bail!(DomainError::new(ErrorCode::InvalidUrl));
    }
    let mut parsed = reqwest::Url::parse(url).context(DomainError::new(ErrorCode::InvalidUrl))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!(DomainError::new(ErrorCode::InvalidUrl));
    }
    parsed.set_fragment(None);
    Ok(parsed.into())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct PodcastSettings {
    pub country: Option<String>,
    pub directory: Option<PathBuf>,
    pub refresh_hours: u16,
}
impl Default for PodcastSettings {
    fn default() -> Self {
        Self {
            country: None,
            directory: None,
            refresh_hours: 6,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_model_defaults_change_without_overriding_explicit_selections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for (text, model) in [
            ("", "sensevoice-small-int8"),
            (
                "[subtitles]\nenabled=true\nlanguage='yue'\n",
                "sensevoice-small-int8",
            ),
            (
                "[subtitles]\nmodel='sensevoice-small-yue-int8'\nlanguage='yue'\n",
                "sensevoice-small-yue-int8",
            ),
            (
                "[subtitles]\nmodel='qwen3-asr-0.6b-int8'\n",
                "qwen3-asr-0.6b-int8",
            ),
        ] {
            fs::write(&path, text).unwrap();
            let config = Config::load(Some(&path), Some(dir.path()), None).unwrap();
            assert_eq!(config.settings.subtitles.model, model);
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            assert!(!dir.path().join("speech").exists());
        }
    }

    #[test]
    fn subtitles_reject_invalid_models_languages_and_resource_limits() {
        for text in [
            "model='unknown'",
            "language='fr'",
            "threads=33",
            "max_segment_secs=1",
            "max_segment_secs=21",
            "sync_delay_secs=3",
            "sync_delay_secs=21",
            "model='qwen3-asr-0.6b-int8'\nlanguage='yue'",
            "model_mirror=''",
            "model_mirror='file:///tmp/models'",
            "model_mirror='https://example.com/models?token=secret'",
            "model_mirror='https://example.com/models#part'",
        ] {
            let settings: Settings = toml::from_str(&format!("[subtitles]\n{text}")).unwrap();
            assert!(settings.subtitles.validate().is_err(), "{text}");
        }
        let settings: Settings = toml::from_str("[subtitles]\nlanguage='yue'\nthreads=2").unwrap();
        settings.subtitles.validate().unwrap();
        assert_eq!(settings.subtitles.effective_threads(), 2);
        let settings: Settings =
            toml::from_str("[subtitles]\nmodel_mirror='https://example.com/radio/models/'")
                .unwrap();
        settings.subtitles.validate().unwrap();
        assert!(toml::from_str::<Settings>("[subtitles]\nthread=2").is_err());
        assert!(toml::from_str::<Settings>("[subtitles]\nsync='live'").is_err());
    }

    #[test]
    fn subtitle_sync_settings_default_validate_and_respect_shorter_vad() {
        let default = SubtitleSettings::default();
        assert_eq!(default.sync, SubtitleSyncMode::Off);
        assert_eq!(default.sync_delay_secs, 8);
        assert_eq!(default.effective_sync_max_segment_secs(), 5);

        for (sync, expected) in [
            ("off", SubtitleSyncMode::Off),
            ("delayed", SubtitleSyncMode::Delayed),
        ] {
            let settings: Settings =
                toml::from_str(&format!("[subtitles]\nsync='{sync}'\nsync_delay_secs=10")).unwrap();
            settings.subtitles.validate().unwrap();
            assert_eq!(settings.subtitles.sync, expected);
            assert_eq!(settings.subtitles.sync_delay_secs, 10);
        }

        let short_vad: Settings =
            toml::from_str("[subtitles]\nsync='delayed'\nmax_segment_secs=3\nsync_delay_secs=8")
                .unwrap();
        short_vad.subtitles.validate().unwrap();
        assert_eq!(short_vad.subtitles.effective_sync_max_segment_secs(), 3);

        for (delay, expected_vad) in [(4, 2), (5, 3), (6, 4), (7, 5), (8, 5), (20, 5)] {
            let settings: Settings = toml::from_str(&format!(
                "[subtitles]\nsync='delayed'\nsync_delay_secs={delay}"
            ))
            .unwrap();
            settings.subtitles.validate().unwrap();
            assert_eq!(
                settings.subtitles.effective_sync_max_segment_secs(),
                expected_vad,
                "delay={delay}"
            );
        }
    }

    #[test]
    fn subtitle_vad_profile_defaults_standard_and_scopes_high_recall_to_official_sensevoice() {
        let default = SubtitleSettings::default();
        assert_eq!(default.vad_profile, SubtitleVadProfile::Standard);
        assert_eq!(
            default.effective_vad_profile(),
            SubtitleVadProfile::Standard
        );

        let official: Settings =
            toml::from_str("[subtitles]\nmodel='sensevoice-small-int8'\nvad_profile='high-recall'")
                .unwrap();
        official.subtitles.validate().unwrap();
        assert_eq!(
            official.subtitles.effective_vad_profile(),
            SubtitleVadProfile::HighRecall
        );

        for model in ["sensevoice-small-yue-int8", "qwen3-asr-0.6b-int8"] {
            let other: Settings = toml::from_str(&format!(
                "[subtitles]\nmodel='{model}'\nvad_profile='high-recall'"
            ))
            .unwrap();
            other.subtitles.validate().unwrap();
            assert_eq!(
                other.subtitles.effective_vad_profile(),
                SubtitleVadProfile::Standard,
                "model={model}"
            );
        }

        assert!(toml::from_str::<Settings>("[subtitles]\nvad_profile='aggressive'").is_err());
    }

    #[test]
    fn subtitle_translation_settings_default_validate_and_reject_invalid_values() {
        let default = SubtitleSettings::default().translation;
        assert_eq!(default.mode, SubtitleTranslationMode::Off);
        assert_eq!(default.direction, SubtitleTranslationDirection::Auto);
        assert!(default.model_mirror.is_none());

        let valid: Settings = toml::from_str(
            "[subtitles.translation]\nmode='bilingual'\ndirection='zh-en'\nmodel_mirror='https://hf-mirror.com'",
        )
        .unwrap();
        valid.subtitles.validate().unwrap();
        assert_eq!(
            valid.subtitles.translation.mode,
            SubtitleTranslationMode::Bilingual
        );
        assert_eq!(
            valid.subtitles.translation.direction,
            SubtitleTranslationDirection::ZhEn
        );

        for bad in [
            "model_mirror=''",
            "model_mirror='file:///tmp/models'",
            "model_mirror='https://user:pass@mirror.example.com'",
            "model_mirror='https://mirror.example.com?token=1'",
            "model_mirror='https://mirror.example.com#frag'",
        ] {
            let parsed: Settings =
                toml::from_str(&format!("[subtitles.translation]\n{bad}")).unwrap();
            assert!(parsed.subtitles.validate().is_err(), "{bad}");
        }
        assert!(toml::from_str::<Settings>("[subtitles.translation]\nmode='dual'").is_err());
        assert!(toml::from_str::<Settings>("[subtitles.translation]\ndirection='ja-zh'").is_err());
    }

    #[test]
    fn asiafm_metadata_patch_is_an_explicit_boolean_and_defaults_off() {
        let example: Settings = toml::from_str(include_str!("../config.example.toml")).unwrap();
        assert!(!example.asiafm_metadata_patch);
        assert!(!Settings::default().asiafm_metadata_patch);
        let settings: Settings = toml::from_str("asiafm_metadata_patch = true").unwrap();
        assert!(settings.asiafm_metadata_patch);
        assert!(
            toml::from_str::<Settings>(&toml::to_string(&settings).unwrap())
                .unwrap()
                .asiafm_metadata_patch
        );
        assert!(toml::from_str::<Settings>("asiafm_metadata_patch = 'true'").is_err());
    }

    #[test]
    fn artwork_modes_are_explicit_and_disabled_by_default() {
        assert_eq!(Settings::default().artwork, ArtworkMode::Off);
        for (value, expected) in [
            ("off", ArtworkMode::Off),
            ("station", ArtworkMode::Station),
            ("track", ArtworkMode::Track),
        ] {
            let settings: Settings = toml::from_str(&format!("artwork = {value:?}")).unwrap();
            assert_eq!(settings.artwork, expected);
            assert_eq!(
                toml::from_str::<Settings>(&toml::to_string(&settings).unwrap())
                    .unwrap()
                    .artwork,
                expected
            );
        }
        assert!(toml::from_str::<Settings>("artwork = true").is_err());
    }

    #[test]
    fn resume_accepts_booleans_or_selection_and_round_trips() {
        for (value, expected) in [
            ("false", ResumeMode::Disabled),
            ("true", ResumeMode::Playback),
            ("\"selection\"", ResumeMode::Selection),
        ] {
            let settings: Settings = toml::from_str(&format!("resume = {value}")).unwrap();
            assert_eq!(settings.resume, expected);
            let saved = toml::to_string(&settings).unwrap();
            assert_eq!(toml::from_str::<Settings>(&saved).unwrap().resume, expected);
        }
        for value in ["\"select\"", "\"true\"", "1", "[]"] {
            assert!(toml::from_str::<Settings>(&format!("resume = {value}")).is_err());
        }
    }

    #[test]
    fn jump_bindings_accept_sequences_and_named_keys_but_reserve_exit() {
        use crossterm::event::{KeyCode, KeyModifiers};
        for binding in [
            "''",
            "gp",
            "<F6>",
            "<Ctrl-p>",
            "<Alt-p>",
            "<Shift-P>",
            "<Space>",
        ] {
            assert!(parse_keybinding(binding).is_some(), "{binding}");
        }
        for binding in [
            "",
            "abcde",
            "a b",
            "\n",
            "<F13>",
            "<Hyper-p>",
            "<Ctrl-c>",
            "<Ctrl-C>",
            "<foo",
        ] {
            assert!(parse_keybinding(binding).is_none(), "{binding}");
        }
        assert_eq!(
            parse_keybinding("<Ctrl-p>"),
            Some(vec![(KeyCode::Char('p'), KeyModifiers::CONTROL)])
        );
        assert_eq!(parse_keybinding("<Ctrl-P>"), parse_keybinding("<Ctrl-p>"));
        assert_eq!(
            parse_keybinding("<Ctrl-Shift-p>"),
            parse_keybinding("<Ctrl-p>")
        );
        assert_eq!(
            parse_keybinding("<Shift-Tab>"),
            Some(vec![(KeyCode::BackTab, KeyModifiers::NONE)])
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.toml");
        fs::write(&path, "[keybindings]\njump_to_playing = '<F6>'\n").unwrap();
        assert_eq!(
            Config::load(Some(&path), Some(dir.path()), None)
                .unwrap()
                .settings
                .keybindings
                .jump_to_playing,
            "<F6>"
        );
        fs::write(&path, "[keybindings]\njump_to_playing = '<Ctrl-c>'\n").unwrap();
        assert!(Config::load(Some(&path), Some(dir.path()), None).is_err());
        fs::write(&path, "[keybindings]\njump_to_playing = ''\n").unwrap();
        assert!(Config::load(Some(&path), Some(dir.path()), None).is_ok());
    }

    #[test]
    fn recording_reserve_rejects_zero_and_byte_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for value in [0_u64, 1_u64 << 44] {
            fs::write(&path, format!("recording_min_free_mb = {value}")).unwrap();
            let error = Config::load(Some(&path), Some(dir.path()), None).unwrap_err();
            assert_eq!(
                error.downcast_ref::<DomainError>().unwrap().code,
                ErrorCode::InvalidSettings
            );
        }
        fs::write(&path, "recording_min_free_mb = 1").unwrap();
        assert_eq!(
            Config::load(Some(&path), Some(dir.path()), None)
                .unwrap()
                .settings
                .recording_min_free_mb,
            1
        );
    }
}
