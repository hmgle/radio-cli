pub(crate) mod artwork;
mod persistence;
mod playback;
mod queue;
mod recording;
mod status;
pub(crate) mod timeshift;
use playback::PlaybackController;
use recording::RecordingController;
pub use status::{PlaybackState, RecordingState};

use crate::error::{DomainError, ErrorCode};
use crate::{
    config::Config,
    directory::Directory,
    model::{Filter, Station},
    player::{Event, Player},
    process::{Background, MediaLock},
    recorder::{self, Recorder},
    store::Store,
};
use anyhow::{Context, Result, bail};
use std::{
    collections::VecDeque,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub sleep_remaining: Option<u64>,
    pub podcast_auto_next: bool,
    pub skip_back: u32,
    pub skip_forward: u32,
    pub episode: Option<crate::podcast::Episode>,
    pub seekable: bool,
    pub speed: f64,
    pub station: Option<Station>,
    pub title: String,
    pub message: String,
    pub playback_state: PlaybackState,
    pub volume: u8,
    pub muted: bool,
    pub recording_state: RecordingState,
    pub recording_ms: u64,
    pub recording_path: String,
    pub source_url: String,
}

impl Status {
    pub(crate) fn control_eq(&self, other: &Self) -> bool {
        self.episode
            .as_ref()
            .map(|e| (&e.id, e.completed, e.observed_duration_ms))
            == other
                .episode
                .as_ref()
                .map(|e| (&e.id, e.completed, e.observed_duration_ms))
            && self.seekable == other.seekable
            && self.sleep_remaining == other.sleep_remaining
            && self.podcast_auto_next == other.podcast_auto_next
            && self.skip_back == other.skip_back
            && self.skip_forward == other.skip_forward
            && self.speed == other.speed
            && self.station == other.station
            && self.title == other.title
            && self.message == other.message
            && self.playback_state == other.playback_state
            && self.recording_state == other.recording_state
            && self.volume == other.volume
            && self.muted == other.muted
            && self.recording_path == other.recording_path
            && self.source_url == other.source_url
    }
    pub(crate) fn ui_eq(&self, other: &Self) -> bool {
        self.control_eq(other)
            && self.recording_ms / 1000 == other.recording_ms / 1000
            && self.episode.as_ref().map(|e| e.position_ms / 1000)
                == other.episode.as_ref().map(|e| e.position_ms / 1000)
    }
    pub fn playing(&self) -> bool {
        matches!(
            self.playback_state,
            PlaybackState::Playing | PlaybackState::Paused
        )
    }
    pub fn paused(&self) -> bool {
        self.playback_state == PlaybackState::Paused
    }
    pub fn recording(&self) -> bool {
        matches!(
            self.recording_state,
            RecordingState::Probing | RecordingState::Recording
        )
    }
}

pub struct Engine {
    podcast_runtime: crate::podcast::Runtime,
    session: Session,
    playback: PlaybackController,
    recording: RecordingController,
}

/// Shared services and published session state owned by the engine.
pub(crate) struct Session {
    persistence: Option<persistence::Writer>,
    pub subtitles: crate::speech::Controller,
    pub translation: crate::translate::Controller,
    pub(crate) artwork: artwork::Controller,
    pub config: Config,
    pub store: Store,
    pub directory: Directory,
    pub status: Status,
    // Session preferences survive playback resets and pending database writes.
    pub podcast_speed: f64,
    pub podcast_auto_next: bool,
    pub stop: Arc<AtomicBool>,
    pub(crate) _lock: Arc<MediaLock>,
    pub(crate) background_media: bool,
    pub(crate) diagnostics: Option<Background<(serde_json::Value, bool)>>,
    pub(crate) library_task: Option<Background<String>>,
    pub playback_failed: bool,
}

impl Session {
    pub(crate) fn save_preference(&self, key: &str, value: &str) -> Result<()> {
        if let Some(writer) = &self.persistence {
            writer.preference(key, value)
        } else {
            if let Some(id) = key.strip_prefix("podcast_progress:") {
                self.store
                    .podcast_save_progress(id, &serde_json::from_str(value)?)
            } else {
                self.store.set_meta(key, value)
            }
        }
    }

    fn remember_play(&self, play: crate::store::Played) -> Result<()> {
        if let Some(writer) = &self.persistence {
            writer.played(play)
        } else {
            self.store
                .save_session(&Default::default(), &[(play, crate::timestamp::now())])
        }
    }
}

impl Engine {
    pub fn status(&self) -> &Status {
        &self.session.status
    }

    pub fn config(&self) -> &Config {
        &self.session.config
    }

    pub fn store(&self) -> &Store {
        &self.session.store
    }

    #[cfg(test)]
    pub(crate) fn test_store_mut(&mut self) -> &mut Store {
        &mut self.session.store
    }

    pub fn subtitles(&self) -> &crate::speech::Snapshot {
        &self.session.subtitles.snapshot
    }

    pub fn playback_failed(&self) -> bool {
        self.session.playback_failed
    }

    /// Add, edit, remove, or change backup URLs without exposing session state.
    pub fn change_station(
        &mut self,
        command: crate::service::StationCommand,
    ) -> Result<crate::service::StationChange> {
        crate::service::change_station(&mut self.session.store, command)
    }

    /// Atomically toggle a favorite and return its new state.
    pub fn toggle_favorite(&mut self, uuid: &str) -> Result<bool> {
        self.session.store.toggle_favorite(uuid)
    }

    pub(crate) fn save_preference(&self, key: &str, value: &str) -> Result<()> {
        self.session.save_preference(key, value)
    }

    pub(crate) fn set_language(&mut self, language: String) {
        crate::messages::init(Some(&language), None);
        self.session.config.settings.language = Some(language.clone());
        self.session.status.message = crate::t!("language_set", "language" => language);
    }

    pub(crate) fn request_artwork(&mut self, station: Option<String>) {
        self.session.artwork.demand = station;
    }

    pub(crate) fn track_artwork(&self) -> &Option<artwork::TrackArtwork> {
        &self.session.artwork.cover
    }

    pub(crate) fn start_diagnostics(&mut self) -> Result<()> {
        if self.session.diagnostics.is_some() {
            bail!(crate::t!("diagnostics_busy"));
        }
        let config = self.session.config.clone();
        self.session.diagnostics = Some(Background::start("radio-doctor", move |cancel| {
            crate::service::doctor_report(&config, &cancel)
        })?);
        Ok(())
    }

    pub(crate) fn poll_diagnostics(&mut self) -> Option<Result<(serde_json::Value, bool)>> {
        let result = self.session.diagnostics.as_ref()?.poll()?;
        self.session.diagnostics = None;
        Some(result)
    }

    pub(crate) fn stop(&mut self) -> Result<()> {
        self.stop_playback()?;
        self.session.status.message = crate::t!("playback_stopped").into();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn test_session(&mut self) -> &mut Session {
        &mut self.session
    }

    pub fn bootstrap(&mut self) -> Result<usize> {
        self.session.directory.bootstrap(&mut self.session.store)
    }

    /// Fetch and publish a full catalog. This call performs blocking I/O.
    pub fn sync(&mut self, progress: impl FnMut(usize)) -> Result<usize> {
        self.sync_with_policy(progress, false)
    }

    /// Sync with explicit permission to accept a catalog shrink over 25%.
    /// This call performs blocking I/O.
    pub fn sync_with_policy(
        &mut self,
        progress: impl FnMut(usize),
        accept_shrink: bool,
    ) -> Result<usize> {
        self.session
            .directory
            .sync_with_policy(&mut self.session.store, progress, accept_shrink)
    }

    /// Fetch current directory metadata without persisting it. Performs I/O.
    pub fn refresh_station(&mut self, uuid: &str) -> Result<Option<Station>> {
        self.session.directory.refresh(uuid)
    }

    /// Report a confirmed play to the directory. This call performs blocking I/O.
    pub fn report_click(&mut self, uuid: &str) -> Result<()> {
        self.session.directory.click(uuid)
    }
    pub fn new(mut config: Config, stop: Arc<AtomicBool>) -> Result<Self> {
        let lock = MediaLock::acquire(&config.runtime_dir)?;
        let store = Store::open(&config.data_dir.join("radio.db"))?;
        if let Some(volume) = store
            .meta("pref_volume")?
            .and_then(|v| v.parse::<u8>().ok())
            .filter(|v| *v <= 100)
        {
            config.settings.volume = volume;
        }
        let podcast_speed = store
            .meta("podcast_speed")?
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|&v| crate::podcast::valid_speed(v).is_ok())
            .unwrap_or(1.);
        let podcast_auto_next = store.meta("podcast_auto_next")?.as_deref() == Some("on");
        let recovery_warnings = recorder::recover_in(&store, Some(&config.runtime_dir))?;
        let directory = Directory::new(&config, stop.clone())?;
        let status = Status {
            skip_back: 15,
            skip_forward: 15,
            speed: 1.,
            message: if recovery_warnings.is_empty() {
                crate::t!("status_ready").into()
            } else {
                recovery_warnings.join("\n")
            },
            volume: config.settings.volume,
            ..Default::default()
        };
        let initial_volume = config.settings.volume;
        Ok(Self {
            podcast_runtime: Default::default(),
            session: Session {
                persistence: None,
                subtitles: crate::speech::Controller::default(),
                translation: crate::translate::Controller::default(),
                artwork: artwork::Controller::default(),
                config,
                store,
                directory,
                status,
                podcast_speed,
                podcast_auto_next,
                stop,
                _lock: Arc::new(lock),
                background_media: false,
                diagnostics: None,
                library_task: None,
                playback_failed: false,
            },
            playback: PlaybackController::new(initial_volume),
            recording: RecordingController::default(),
        })
    }

    pub fn play_episode(&mut self, id: &str, from_start: bool, speed: Option<f64>) -> Result<()> {
        let resolved = self.store().podcast_episode_id(id).ok();
        if self
            .podcast_runtime
            .cleaning(resolved.as_deref().unwrap_or(id))
        {
            anyhow::bail!(crate::t!("podcast_download_busy"));
        }
        self.playback.play_episode(
            &mut self.session,
            &mut self.recording,
            id,
            from_start,
            speed,
        )
    }
    pub fn play_podcast_queue(&mut self, auto_next: bool) -> Result<()> {
        let id = self
            .store()
            .podcast_queue()?
            .first()
            .map(|e| e.id.clone())
            .context(crate::t!("podcast_empty_queue"))?;
        self.play_episode(&id, false, None)?;
        self.playback.queue_mode = true;
        self.playback.auto_next = auto_next;
        Ok(())
    }
    pub fn seek_episode(&mut self, position: u64) -> Result<()> {
        self.playback.seek_episode(&mut self.session, position)
    }
    pub fn podcast_speed(&mut self, rate: f64) -> Result<()> {
        crate::podcast::valid_speed(rate)?;
        if let Some(p) = self.playback.player.as_mut()
            && (self.playback.episode.is_some() || self.playback.direct_episode.is_some())
        {
            p.request(serde_json::json!(["set_property", "speed", rate]))?;
        }
        self.session.podcast_speed = rate;
        self.session.status.speed = rate;
        self.session
            .save_preference("podcast_speed", &rate.to_string())
    }
    pub fn podcast_auto_next(&mut self, on: bool) -> Result<()> {
        self.session.status.podcast_auto_next = on;
        self.session.podcast_auto_next = on;
        self.playback.auto_next = on;
        self.session
            .save_preference("podcast_auto_next", if on { "on" } else { "off" })
    }
    pub(crate) fn start_url_playback(&mut self, url: String, no_probe: bool) -> Result<()> {
        crate::config::validate_url(&url)?;
        let config = self.config().clone();
        self.playback.resolving_url =
            Some(Background::start("radio-resolve-url", move |cancel| {
                let tracks = if no_probe {
                    None
                } else {
                    crate::podcast::direct::resolve(&config, &url, &cancel)?
                };
                Ok((url, tracks))
            })?);
        self.session.status.playback_state = PlaybackState::Connecting;
        self.session.status.message = crate::t!("playback_connecting").into();
        Ok(())
    }

    pub(crate) fn direct_episode(&self) -> Option<&(Arc<crate::podcast::direct::Playlist>, usize)> {
        self.playback.direct_episode.as_ref()
    }

    pub(crate) fn play_direct_episode(
        &mut self,
        playlist: Arc<crate::podcast::direct::Playlist>,
        index: usize,
    ) -> Result<()> {
        self.playback
            .play_direct_episode(&mut self.session, &mut self.recording, playlist, index)
    }

    fn run_playback(&mut self, action: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let result = action(self);
        if let Err(error) = &result
            && !self.playback_active()
        {
            self.session.status.playback_state = PlaybackState::Failed {
                reason: format!("{error:#}"),
            };
        }
        result
    }

    pub fn play(&mut self, uuid: &str) -> Result<()> {
        self.run_playback(|e| e.playback.play(&mut e.session, &mut e.recording, uuid))
    }

    pub fn resume_last_station(&mut self) -> Result<()> {
        self.playback
            .resume_last_station(&mut self.session, &mut self.recording)
    }

    pub fn play_recording(&mut self, id: &str) -> Result<()> {
        self.run_playback(|e| {
            e.playback
                .play_recording(&mut e.session, &mut e.recording, id)
        })
    }

    pub fn random(&mut self, filter: Filter) -> Result<()> {
        self.run_playback(|e| e.playback.random(&mut e.session, &mut e.recording, filter))
    }

    pub(crate) fn current_podcast_action(
        &mut self,
        mut action: crate::podcast::Action,
    ) -> Result<()> {
        let episode = self
            .session
            .status
            .episode
            .as_ref()
            .filter(|_| self.session.status.playing())
            .ok_or_else(|| crate::podcast::error(crate::t!("podcast_current_required")))?;
        let id = action
            .episode_id_mut()
            .ok_or_else(|| crate::podcast::error(crate::t!("podcast_current_required")))?;
        *id = episode.id.clone();
        self.podcast_action(action)
    }

    pub fn podcast_action(&mut self, mut action: crate::podcast::Action) -> Result<()> {
        use crate::podcast::{Action, DownloadAction, QueueAction};
        if let Some(id) = action.episode_id_mut() {
            *id = self.store().podcast_episode_id(id)?;
        }
        if let Action::Queue {
            action: QueueAction::Next { after, .. },
        } = &mut action
        {
            *after = self
                .playback
                .queue_mode
                .then(|| self.playback.episode.as_ref().map(|e| e.id.clone()))
                .flatten();
        }
        self.podcast_runtime
            .follow_captions(self.session.status.episode.as_ref());
        let show = matches!(&action, Action::Subtitles { id, .. } if self.status().playing() && self.status().episode.as_ref().is_some_and(|e| e.id == *id));
        let result = match action {
            Action::Sleep { value } => self.playback.set_sleep(&mut self.session, &value),
            Action::Jump { id, time } => {
                let target = crate::podcast::parse_time(&time)?;
                if self.status().playing()
                    && self.status().episode.as_ref().is_some_and(|e| e.id == id)
                {
                    self.seek_episode(target)
                } else {
                    self.play_episode(&id, false, None)?;
                    self.playback.episode.as_mut().unwrap().position_ms = target;
                    self.session.status.episode = self.playback.episode.clone();
                    self.playback.seek = playback::EpisodeSeek::from_position(target);
                    Ok(())
                }
            }
            Action::Bookmark {
                id,
                time: None,
                note,
            } => {
                let episode = self
                    .status()
                    .episode
                    .as_ref()
                    .filter(|e| e.id == id)
                    .ok_or_else(|| crate::podcast::error(crate::t!("podcast_current_required")))?;
                self.store()
                    .podcast_add_bookmark(&id, episode.position_ms, &note)?;
                Ok(())
            }
            Action::Resume => {
                let id = self
                    .store()
                    .meta("pref_last_episode")?
                    .ok_or_else(|| crate::podcast::error(crate::t!("podcast_current_required")))?;
                self.play_episode(&id, false, None)
            }
            Action::Relative { seconds } => {
                if !seconds.is_finite() || seconds.abs() > 86400. {
                    anyhow::bail!(crate::t!("podcast_invalid_time"));
                }
                self.playback.seek_relative(&mut self.session, seconds)
            }
            Action::Play {
                id,
                from_start,
                speed,
            } => self.play_episode(&id, from_start, speed),
            Action::Queue {
                action: QueueAction::Start { id, auto_next },
            } => {
                if !self.store().podcast_queue()?.iter().any(|e| e.id == id) {
                    anyhow::bail!(crate::t!("podcast_not_found"));
                }
                self.play_episode(&id, false, None)?;
                self.playback.queue_mode = true;
                self.playback.auto_next = auto_next || self.session.podcast_auto_next;
                Ok(())
            }
            Action::Queue {
                action: QueueAction::Play { auto_next },
            } => self.play_podcast_queue(auto_next || self.session.podcast_auto_next),
            Action::Seek { time } => self.seek_episode(crate::podcast::parse_time(&time)?),
            Action::Speed { rate } => self.podcast_speed(rate),
            Action::Mark { id, state } => self.mark_episodes(&[id], state != "played"),
            Action::MarkBatch { ids, unplayed } => self.mark_episodes(&ids, unplayed),
            Action::AutoNext { state } => self.podcast_auto_next(state == "on"),
            Action::Downloads {
                action: DownloadAction::Remove { ref id },
            } if self.podcast_runtime.download_active(id) => {
                Err(crate::podcast::error(crate::t!("podcast_download_busy")))
            }
            Action::Downloads {
                action: DownloadAction::Remove { ref id },
            } if self.playback_active()
                && self
                    .store()
                    .podcast_download(id)?
                    .is_some_and(|d| !d.path.is_empty() && d.path == self.playback.url) =>
            {
                Err(crate::podcast::error(crate::t!("podcast_download_in_use")))
            }
            action => self.podcast_runtime.action(
                &self.session.config,
                action,
                self.session._lock.clone(),
            ),
        };
        if result.is_ok() && show {
            self.set_subtitles(true);
        }
        result
    }
    pub(crate) fn show_podcast_subtitles(&mut self, id: &str) -> Result<()> {
        // Resolve the frozen menu target at execution time. Playback may have
        // advanced after the menu opened or while this command was queued.
        if !self.playback_active() || self.playback.episode.as_ref().is_none_or(|e| e.id != id) {
            self.play_episode(id, false, None)?;
        }
        self.set_subtitles(true);
        Ok(())
    }
    pub(crate) fn subtitle_progress(&self) -> Option<u64> {
        self.podcast_runtime.subtitle_progress()
    }
    pub fn podcast_tasks(&self) -> (usize, bool) {
        self.podcast_runtime.tasks()
    }
    pub(crate) fn poll_podcast_browse(
        &mut self,
    ) -> Option<Result<Option<crate::podcast::BrowsePage>>> {
        self.podcast_runtime.poll_browse()
    }
    pub(crate) fn refresh_podcast_browse(
        &mut self,
        action: crate::podcast::Action,
        previous: Option<Arc<crate::podcast::BrowseSnapshot>>,
    ) -> Result<()> {
        self.podcast_runtime.browse(
            &self.session.config,
            action,
            self.session._lock.clone(),
            previous,
        )
    }
    pub fn poll_podcast(&mut self) -> Option<Result<serde_json::Value>> {
        self.poll_podcast_browse()
            .and_then(|result| result.transpose())
            .map(|page| page.map(|page| page.value))
            .or_else(|| self.podcast_runtime.poll())
    }
    pub(crate) fn poll_podcast_operation(&mut self) -> Option<Result<serde_json::Value>> {
        self.podcast_runtime.poll()
    }
    pub(crate) fn poll_podcast_subtitles(&mut self) -> Option<Result<serde_json::Value>> {
        let current = self
            .session
            .status
            .episode
            .as_ref()
            .is_some_and(|e| self.podcast_runtime.subtitle_target() == Some(e.id.as_str()));
        let result = self.podcast_runtime.poll_subtitles()?;
        if current {
            self.session.subtitles.retry();
        }
        Some(result)
    }
    pub(crate) fn cancel_podcast_subtitles(&mut self) {
        self.podcast_runtime.cancel_subtitles();
        self.session.subtitles.retry();
    }
    pub(crate) fn cancel_podcast_subtitles_for(&mut self, id: &str) -> Result<()> {
        self.podcast_runtime.cancel_subtitles_for(id)?;
        self.session.subtitles.retry();
        Ok(())
    }
    pub(crate) fn cancel_podcast_browse(&mut self) {
        self.podcast_runtime.cancel_browse();
    }
    pub fn cancel_podcast(&mut self) -> bool {
        let cancelled = self.podcast_runtime.cancel();
        if cancelled {
            self.session.subtitles.retry();
        }
        cancelled
    }
    pub fn tick(&mut self) -> Result<()> {
        if self.session.background_media {
            self.podcast_runtime
                .follow_captions(self.session.status.episode.as_ref());
            self.podcast_runtime
                .tick(&self.session.config, self.session._lock.clone())?;
        }
        self.playback
            .sleep_tick(&mut self.session, Instant::now())?;
        self.poll_background()?;
        self.playback.tick(&mut self.session, &mut self.recording)?;
        self.recording.recording_tick(&mut self.session)?;
        self.subtitle_tick();
        self.artwork_tick();
        Ok(())
    }

    fn subtitle_tick(&mut self) {
        if !self.session.background_media {
            return;
        }
        if self.session.subtitles.snapshot.enabled && !self.session.artwork.quiescent() {
            self.session.artwork.cancel();
            return;
        }
        let playing = self.session.status.playback_state == PlaybackState::Playing;
        let paused = self.session.status.paused();
        let local = self.playback.source_kind == status::SourceKind::Local;
        let generation = self.playback.generation;
        if let Some(episode) = &self.session.status.episode {
            self.podcast_runtime.follow_captions(Some(episode));
            self.session.subtitles.update_episode(
                &self.session.config,
                generation,
                episode,
                playing || paused,
            );
            let reset = !self
                .session
                .subtitles
                .incremental_episode(generation, episode);
            if self.session.subtitles.snapshot.enabled
                && let Some(update) = self.podcast_runtime.caption_update(episode, reset)
            {
                self.session
                    .subtitles
                    .publish_episode(generation, episode, update);
            }
            let (source, lang, source_rev) = self.session.subtitles.episode_metadata();
            let source_owned = source;
            let lang_owned = lang.map(str::to_owned);
            let rev_owned = source_rev.map(str::to_owned);
            let asr_active = self.podcast_runtime.is_transcribing_episode(&episode.id);
            self.session.translation.update_episode(
                &self.session.config,
                generation,
                episode,
                self.session.subtitles.snapshot.enabled,
                &self.session.subtitles.snapshot.history,
                source_owned,
                lang_owned.as_deref(),
                rev_owned.as_deref(),
                asr_active,
            );
            self.session
                .subtitles
                .sync_translation(&self.session.translation.snapshot);
            return;
        }
        self.session
            .translation
            .clear_for_non_podcast(&self.session.config);
        self.session
            .subtitles
            .sync_translation(&self.session.translation.snapshot);
        if let Some(state) = self.playback.synced_audio_state() {
            let session = &mut self.session;
            session.subtitles.update_synced(
                &session.config,
                &state.feed,
                state.buffering,
                state.playback_confirmed,
                paused,
                state.overflow_notice,
                &session.stop,
            );
            return;
        }
        if self.playback.timeshift_active() {
            return;
        }
        let session = &mut self.session;
        let key = (generation, session.status.source_url.as_str());
        session
            .subtitles
            .update(&session.config, key, playing, paused, local, &session.stop);
    }

    pub fn set_subtitles(&mut self, enabled: bool) {
        self.session.subtitles.enabled(enabled);
        if enabled
            && self.session.config.settings.subtitles.sync
                == crate::config::SubtitleSyncMode::Delayed
            && self.playback.is_live_radio_active()
            && !self.playback.timeshift_active()
        {
            let _ = self.playback.enter_delayed_sync(&mut self.session);
        }
    }
    pub fn retry_subtitles(&mut self) {
        self.session.subtitles.retry();
    }
    pub fn clear_subtitles(&mut self) {
        self.session.subtitles.clear();
    }
    pub fn set_subtitle_model(&mut self, id: String) -> Result<()> {
        crate::speech::validate_model(&id)?;
        let mut settings = self.session.config.settings.subtitles.clone();
        settings.model = id;
        settings.validate()?;
        self.session.config.settings.subtitles = settings;
        self.session.subtitles.retry();
        self.session.subtitles.clear();
        Ok(())
    }

    pub fn set_subtitle_vad_profile(
        &mut self,
        profile: crate::config::SubtitleVadProfile,
    ) -> Result<()> {
        let mut settings = self.session.config.settings.subtitles.clone();
        settings.vad_profile = profile;
        settings.validate()?;
        self.session.config.settings.subtitles = settings;
        self.session.subtitles.retry();
        Ok(())
    }

    pub fn set_subtitle_translation_mode(
        &mut self,
        mode: Option<crate::config::SubtitleTranslationMode>,
    ) {
        let next = mode.unwrap_or(
            match self.session.config.settings.subtitles.translation.mode {
                crate::config::SubtitleTranslationMode::Off => {
                    crate::config::SubtitleTranslationMode::Bilingual
                }
                _ => crate::config::SubtitleTranslationMode::Off,
            },
        );
        self.session.config.settings.subtitles.translation.mode = next;
        if next == crate::config::SubtitleTranslationMode::Off {
            self.session.translation.cancel();
            self.session.translation.snapshot.mode = next;
            self.session
                .subtitles
                .sync_translation(&self.session.translation.snapshot);
        }
    }

    pub fn set_subtitle_translation_direction(
        &mut self,
        direction: crate::config::SubtitleTranslationDirection,
    ) {
        self.session.config.settings.subtitles.translation.direction = direction;
        self.session.translation.cancel();
        self.session.translation.snapshot.direction = direction;
        self.session
            .subtitles
            .sync_translation(&self.session.translation.snapshot);
    }

    pub fn set_subtitle_sync(
        &mut self,
        mode: Option<crate::config::SubtitleSyncMode>,
        enable_subtitles: bool,
    ) -> Result<()> {
        let next = mode.unwrap_or(match self.session.config.settings.subtitles.sync {
            crate::config::SubtitleSyncMode::Off => crate::config::SubtitleSyncMode::Delayed,
            crate::config::SubtitleSyncMode::Delayed => crate::config::SubtitleSyncMode::Off,
        });
        self.session.config.settings.subtitles.sync = next;
        match next {
            crate::config::SubtitleSyncMode::Delayed => {
                if enable_subtitles && !self.session.subtitles.snapshot.enabled {
                    self.session.subtitles.enabled(true);
                }
                if self.session.subtitles.snapshot.enabled
                    && self.playback.is_live_radio_active()
                    && !self.playback.timeshift_active()
                {
                    self.playback.enter_delayed_sync(&mut self.session)?;
                }
            }
            crate::config::SubtitleSyncMode::Off => {
                if self.playback.timeshift_active() {
                    self.playback.exit_delayed_sync(&mut self.session)?;
                }
            }
        }
        Ok(())
    }

    pub fn set_subtitle_sync_delay(&mut self, delay_secs: u8) -> Result<()> {
        let mut settings = self.session.config.settings.subtitles.clone();
        settings.sync_delay_secs = delay_secs;
        settings.validate()?;
        self.session.config.settings.subtitles = settings;
        self.session.status.message = if let Some(active) = self.playback.active_sync_delay() {
            crate::t!("subtitle_sync_delay_pending", "delay" => delay_secs, "active" => active)
        } else {
            crate::t!("subtitle_sync_delay_updated", "delay" => delay_secs)
        };
        Ok(())
    }

    fn artwork_tick(&mut self) {
        let request = (self.session.background_media
            && !self.session.subtitles.snapshot.enabled
            && self.session.subtitles.quiescent()
            && self.session.config.settings.artwork == crate::config::ArtworkMode::Track
            && self.session.status.playback_state == PlaybackState::Playing
            && !matches!(
                self.session.status.recording_state,
                RecordingState::Probing | RecordingState::Recording | RecordingState::Finalizing
            )
            && !self.recording.busy()
            && self.playback.source_kind != status::SourceKind::Local
            && self.playback.retiring.is_empty()
            && !self.session.status.title.is_empty())
        .then_some(self.session.status.station.as_ref())
        .flatten()
        .filter(|station| {
            station.hls == 0
                && self.session.artwork.demand.as_deref() == Some(station.stationuuid.as_str())
        })
        .filter(|_| crate::config::validate_url(&self.session.status.source_url).is_ok())
        .map(|station| artwork::Request {
            stationuuid: station.stationuuid.clone(),
            source_url: self.session.status.source_url.clone(),
            title: self.session.status.title.clone(),
        });
        let session = &mut self.session;
        session.artwork.update(&session.config, request);
    }

    pub fn pause(&mut self) -> Result<()> {
        self.playback.pause(&mut self.session)
    }
    pub fn mute(&mut self) -> Result<()> {
        self.playback.mute(&mut self.session)
    }

    pub fn volume(&mut self, delta: i32) -> Result<()> {
        self.playback.volume(&mut self.session, delta)
    }

    pub fn set_volume(&mut self, value: u8) -> Result<()> {
        self.playback.set_volume(&mut self.session, value)
    }

    pub fn stop_playback(&mut self) -> Result<()> {
        self.playback
            .stop_playback(&mut self.session, &mut self.recording)
    }

    fn run_recording(&mut self, action: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let result = action(self);
        if let Err(error) = &result
            && !self.recording.busy()
        {
            self.session.status.recording_state = RecordingState::Failed {
                reason: format!("{error:#}"),
            };
        }
        result
    }

    fn mark_episodes(&mut self, ids: &[String], unplayed: bool) -> Result<()> {
        // Validate all targets before changing the player or any progress.
        let mut episodes = ids
            .iter()
            .map(|id| self.store().podcast_episode(id))
            .collect::<Result<Vec<_>>>()?;
        let canonical: Vec<_> = episodes.iter().map(|e| e.id.clone()).collect();
        if self
            .playback
            .episode
            .as_ref()
            .is_some_and(|e| canonical.contains(&e.id))
        {
            self.stop_playback()?;
            self.playback.episode = None;
        }
        let mut rows = Vec::with_capacity(episodes.len());
        for e in &mut episodes {
            e.mark(!unplayed);
            self.playback.progress.insert(e.id.clone(), e.clone());
            if self.status().episode.as_ref().is_some_and(|p| p.id == e.id) {
                self.session.status.episode = Some(e.clone());
            }
            rows.push((e.id.clone(), e.progress()));
        }
        if let Some(writer) = &self.session.persistence {
            let updates = rows
                .iter()
                .map(|(id, progress)| {
                    Ok((
                        format!("podcast_progress:{id}"),
                        serde_json::to_string(progress)?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            writer.preferences(updates)
        } else {
            let tx = rusqlite::Transaction::new_unchecked(
                &self.store().conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            for (id, progress) in rows {
                Store::write_podcast_progress(&tx, &id, &progress)?;
            }
            tx.commit()?;
            Ok(())
        }
    }

    pub fn toggle_recording(&mut self) -> Result<()> {
        self.run_recording(|e| {
            let target = e.playback.target();
            e.recording.toggle_recording(&mut e.session, target)
        })
    }

    pub fn record_current(
        &mut self,
        duration: Option<Duration>,
        dir: Option<&std::path::Path>,
    ) -> Result<()> {
        self.run_recording(|e| {
            let target = e.playback.target();
            e.recording
                .record_current(&mut e.session, target, duration, dir)
        })
    }

    pub fn standalone_record(
        &mut self,
        uuid: &str,
        duration: Option<Duration>,
        dir: Option<&std::path::Path>,
    ) -> Result<()> {
        self.run_recording(|e| {
            e.recording
                .standalone_record(&mut e.session, uuid, duration, dir)
        })
    }

    pub fn stop_recording(&mut self, reason: Option<&str>) -> Result<()> {
        self.recording.stop_recording(&mut self.session, reason)
    }

    pub(crate) fn enable_background_media(&mut self) -> Result<()> {
        if self.session.persistence.is_none() {
            self.session.persistence = Some(persistence::Writer::start(
                self.session.config.data_dir.join("radio.db"),
                self.session._lock.clone(),
            )?);
        }
        self.session.background_media = true;
        let enabled = self.session.config.settings.subtitles.enabled;
        self.session.subtitles.enabled(enabled);
        Ok(())
    }

    pub fn delete_recording(&mut self, id: String, index_only: bool) -> Result<()> {
        if self.session.library_task.is_some() {
            bail!(DomainError::new(ErrorCode::RecordingBusy));
        }
        if self.playback.local_recording_id.as_deref() == Some(&id) {
            self.stop_playback()?;
        }
        let path = self.session.config.data_dir.join("radio.db");
        let config = self.session.config.clone();
        let lock = self.session._lock.clone();
        self.session.library_task = Some(Background::start(
            "radio-recording-delete",
            move |cancel| {
                let _lock = lock;
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    bail!(DomainError::new(ErrorCode::Cancelled));
                }
                crate::service::delete_recording_with_config(
                    &config,
                    &Store::open(&path)?,
                    &id,
                    index_only,
                )?;
                Ok(crate::t!("recording_deleted", "id" => id))
            },
        )?);
        Ok(())
    }

    pub fn open_recordings(&mut self) -> Result<()> {
        if self.session.library_task.is_some() {
            bail!(DomainError::new(ErrorCode::RecordingBusy));
        }
        let dir = self.session.config.recording_dir.clone();
        self.session.library_task =
            Some(Background::start("radio-open-recordings", move |cancel| {
                crate::service::open_recordings(&dir, &cancel)?;
                Ok(crate::t!("recordings_opened", "path" => dir.display()))
            })?);
        Ok(())
    }

    pub fn playback_active(&self) -> bool {
        self.playback.resolving_url.is_some()
            || self.playback.player.is_some()
            || self.playback.player_start.is_some()
            || self.playback.timeshift.is_some()
            || self.playback.refresh_task.is_some()
            || self.playback.reconnect_due.is_some()
            || self
                .playback
                .queue_completions
                .active(self.playback.generation)
    }

    pub fn playback_error(&self) -> Option<&DomainError> {
        self.playback.failure.as_ref()
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.shutdown_with_budget(Duration::from_secs(6))
    }

    fn shutdown_with_budget(&mut self, budget: Duration) -> Result<()> {
        self.podcast_runtime = Default::default();
        let mut failure = self.stop_playback().err();
        self.session.subtitles.enabled(false);
        self.session.translation.cancel();
        self.playback.click_task = None;
        self.session.diagnostics = None;
        self.session.library_task = None;
        let deadline = Instant::now() + budget;
        if let Some(writer) = &self.session.persistence {
            writer.close(deadline);
        }
        // Allow normal finalization, then cancel verification if its budget
        // expires. Outstanding HTTP results never need joining.
        while (self.recording.finalizing.is_some()
            || !self.playback.queue_completions.is_empty()
            || !self.playback.retiring.is_empty()
            || !self.recording.retiring_probes.is_empty()
            || !self.session.artwork.quiescent()
            || !self.session.subtitles.quiescent()
            || self
                .session
                .persistence
                .as_ref()
                .is_some_and(|writer| !writer.finished()))
            && Instant::now() < deadline
        {
            if let Err(error) = self.poll_background() {
                failure.get_or_insert(error);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.recording.finalizing = None;
        if !self.playback.queue_completions.is_empty() {
            failure.get_or_insert_with(|| anyhow::anyhow!(crate::t!("session_save_failed")));
        }
        if let Some(writer) = self.session.persistence.take()
            && let Err(error) = writer.finish().context(crate::t!("session_save_failed"))
        {
            failure.get_or_insert(error);
        }
        failure.map_or(Ok(()), Err)
    }

    fn poll_background(&mut self) -> Result<()> {
        if let Some(writer) = &self.session.persistence {
            writer.poll().context(crate::t!("session_save_failed"))?;
        }
        self.session.subtitles.poll_retiring();
        if let Some(result) = self
            .session
            .library_task
            .as_ref()
            .and_then(Background::poll)
        {
            self.session.library_task = None;
            self.session.status.message = match result {
                Ok(message) => message,
                Err(error) => {
                    crate::t!("recording_operation_failed", "error" => format!("{error:#}"))
                }
            };
        }
        self.playback
            .poll_background(&mut self.session, &mut self.recording)?;
        self.recording
            .record_poll_background(&mut self.session, self.playback.generation)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_episode_captions_follow_mpv_resume_pause_seek_and_speed() {
        use crate::podcast::{Action, Download, Episode, Feed, Preview};
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = std::env::var("RADIO_TEST_MPV").unwrap_or_else(|_| "mpv".into());
        config.settings.audio_device = Some("null".into());
        config.settings.podcasts.refresh_hours = 0;
        if std::process::Command::new(&config.settings.mpv)
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let audio = dir.path().join("audio.wav");
        std::fs::write(&audio, crate::test_support::fixture("pcm_s16le", "wav")).unwrap();
        let file = dir.path().join("captions.vtt");
        std::fs::write(&file, "WEBVTT\n\n00:00.000 --> 00:01.000\nfirst\n\n00:01.000 --> 00:02.000\nsecond\n\n00:02.000 --> 00:05.000\nthird").unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut engine = Engine::new(config.clone(), stop.clone()).unwrap();
        let p = Preview {
            feed: Feed {
                url: "https://example.test/feed".into(),
                title: "show".into(),
                ..Default::default()
            },
            episodes: vec![Episode {
                url: "https://example.test/audio".into(),
                title: "episode".into(),
                ..Default::default()
            }],
        };
        let feed = engine.store().podcast_subscribe(&p, &p.feed.url).unwrap();
        let episode = engine.store().podcast_episodes(&feed.id).unwrap().remove(0);
        engine
            .store()
            .podcast_save_download(&Download {
                episode_id: episode.id.clone(),
                url: episode.url.clone(),
                media: Some(episode.media()),
                path: audio.to_string_lossy().into(),
                state: "complete".into(),
                ..Default::default()
            })
            .unwrap();
        crate::podcast::manage(
            &config,
            engine.store(),
            Action::Subtitles {
                id: episode.id.clone(),
                file: Some(file),
                transcribe: false,
            },
            &stop,
        )
        .unwrap();
        engine
            .store()
            .podcast_progress(&episode, 1200, None, false)
            .unwrap();
        engine.session.background_media = true;
        engine.set_subtitles(true);
        engine.play_episode(&episode.id, false, None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let wait = |engine: &mut Engine, expected: usize| {
            loop {
                engine.tick().unwrap();
                if engine.subtitles().current == [expected] {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{:?} {:?}",
                    engine.status(),
                    engine.subtitles()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait(&mut engine, 1);
        while engine.status().playback_state != PlaybackState::Playing
            || !engine.playback.session_started
            || engine.status().episode.as_ref().unwrap().position_ms <= 1200
        {
            engine.tick().unwrap();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(engine.subtitles().timed);
        engine.pause().unwrap();
        while !engine.status().paused() {
            engine.tick().unwrap();
            assert!(Instant::now() < deadline, "{:?}", engine.status());
            std::thread::sleep(Duration::from_millis(10));
        }
        engine.seek_episode(2500).unwrap();
        engine.podcast_speed(2.).unwrap();
        wait(&mut engine, 2);
        assert!(engine.status().paused());
        assert_eq!(engine.status().speed, 2.);
        let generation = engine.playback.generation;
        let position = engine.status().episode.as_ref().unwrap().position_ms;
        engine.show_podcast_subtitles(&episode.id).unwrap();
        assert!(engine.subtitles().enabled);
        assert_eq!(engine.playback.generation, generation);
        assert_eq!(
            engine.status().episode.as_ref().unwrap().position_ms,
            position
        );
        assert!(engine.status().paused());
        assert_eq!(engine.status().speed, 2.);
        let revision = engine.subtitles().revision;
        for _ in 0..3 {
            engine.tick().unwrap();
        }
        assert_eq!(engine.subtitles().revision, revision);
        engine.seek_episode(250).unwrap();
        wait(&mut engine, 0);
        engine.pause().unwrap();
        wait(&mut engine, 1);
        assert_eq!(engine.status().speed, 2.);
        engine.set_subtitles(false);
        let error = engine
            .show_podcast_subtitles("missing-episode")
            .unwrap_err();
        assert!(!error.to_string().is_empty());
        assert!(!engine.subtitles().enabled);
        assert_eq!(engine.status().episode.as_ref().unwrap().id, episode.id);
        engine.shutdown().unwrap();
    }

    #[test]
    fn direct_episode_seek_steps_reset_after_subscribed_playback() {
        use crate::podcast::{
            Episode, Feed, Preview,
            direct::{Playlist, Track},
        };
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = crate::test_support::fake_mpv(dir.path())
            .to_string_lossy()
            .into_owned();
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        let preview = Preview {
            feed: Feed {
                url: "https://example.test/feed".into(),
                ..Default::default()
            },
            episodes: vec![Episode {
                url: "https://example.test/subscribed.mp3".into(),
                ..Default::default()
            }],
        };
        let feed = engine
            .store()
            .podcast_subscribe(&preview, &preview.feed.url)
            .unwrap();
        engine
            .store()
            .podcast_set_setting(&feed.id, "skip_back", "5")
            .unwrap();
        engine
            .store()
            .podcast_set_setting(&feed.id, "skip_forward", "30")
            .unwrap();
        let episode = engine.store().podcast_episodes(&feed.id).unwrap().remove(0);
        let playlist = Arc::new(Playlist {
            show: "Direct".into(),
            tracks: vec![Track {
                title: "Episode".into(),
                url: "https://example.test/direct.mp3".into(),
            }],
        });
        for _ in 0..2 {
            engine.play_episode(&episode.id, false, None).unwrap();
            assert_eq!(
                (engine.status().skip_back, engine.status().skip_forward),
                (5, 30)
            );
            engine.play_direct_episode(playlist.clone(), 0).unwrap();
            assert_eq!(
                (engine.status().skip_back, engine.status().skip_forward),
                (15, 15)
            );
        }
        engine.shutdown().unwrap();
    }

    #[test]
    fn direct_episode_failure_does_not_resume_random_station_selection() {
        use crate::podcast::direct::{Playlist, Track};

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = crate::test_support::fake_mpv(dir.path())
            .to_string_lossy()
            .into_owned();
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        for name in ["alpha", "beta"] {
            engine
                .store()
                .upsert(&Station {
                    stationuuid: uuid::Uuid::new_v4().to_string(),
                    name: name.into(),
                    url: format!("https://example.test/{name}.mp3"),
                    active: true,
                    ..Default::default()
                })
                .unwrap();
        }
        engine.random(Filter::default()).unwrap();

        let url = "https://example.test/direct.mp3";
        let playlist = Arc::new(Playlist {
            show: "Direct".into(),
            tracks: vec![Track {
                title: "Episode".into(),
                url: url.into(),
            }],
        });
        engine.play_direct_episode(playlist, 0).unwrap();
        engine
            .playback
            .stream_failed(&mut engine.session, &mut engine.recording, "stream error")
            .unwrap();

        assert_eq!(engine.status().source_url, url);
        assert!(engine.playback_failed());
        engine.shutdown().unwrap();
    }

    #[test]
    fn queue_completion_refreshes_candidates_after_concurrent_edits() {
        use crate::podcast::{Episode, Feed, Preview, QueueAction};
        for edit in ["clear", "remove", "move", "readd"] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = crate::test_support::config(dir.path());
            config.settings.mpv = crate::test_support::fake_mpv(dir.path())
                .to_string_lossy()
                .into_owned();
            let path = config.data_dir.join("radio.db");
            let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
            let preview = Preview {
                feed: Feed {
                    url: "https://example.test/feed".into(),
                    ..Default::default()
                },
                episodes: ["episode-eof", "second", "third"]
                    .into_iter()
                    .map(|name| Episode {
                        guid: Some(name.into()),
                        url: format!("https://example.test/{name}"),
                        ..Default::default()
                    })
                    .collect(),
            };
            let feed = engine
                .store()
                .podcast_subscribe(&preview, &preview.feed.url)
                .unwrap();
            let episodes = engine.store().podcast_episodes(&feed.id).unwrap();
            let ids: Vec<_> = ["episode-eof", "second", "third"]
                .into_iter()
                .map(|name| {
                    episodes
                        .iter()
                        .find(|e| e.guid.as_deref() == Some(name))
                        .unwrap()
                        .id
                        .clone()
                })
                .collect();
            engine.store().podcast_queue_set(&ids).unwrap();
            engine.enable_background_media().unwrap();
            engine.play_podcast_queue(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while engine.playback.queue_completions.is_empty() {
                engine.tick().unwrap();
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            // Launch completion, then stop polling until its transaction commits.
            engine.poll_background().unwrap();
            let external = Store::open(&path).unwrap();
            while external.podcast_queue().unwrap().len() != 2 {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            let action = match edit {
                "clear" => QueueAction::Clear,
                "remove" => QueueAction::Remove { id: ids[1].clone() },
                "move" => QueueAction::Move {
                    id: ids[2].clone(),
                    position: 1,
                },
                "readd" => QueueAction::Add { id: ids[0].clone() },
                _ => unreachable!(),
            };
            external.podcast_queue_update(action).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !engine.playback.queue_completions.is_empty() {
                engine.tick().unwrap();
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            match edit {
                "clear" => {
                    assert!(!engine.playback_active());
                    assert_eq!(engine.status().playback_state, PlaybackState::Idle);
                }
                "remove" | "move" => {
                    assert_eq!(engine.status().episode.as_ref().unwrap().id, ids[2])
                }
                "readd" => {
                    assert_eq!(engine.status().episode.as_ref().unwrap().id, ids[1]);
                    assert!(
                        external
                            .podcast_queue()
                            .unwrap()
                            .iter()
                            .any(|e| e.id == ids[0])
                    );
                }
                _ => unreachable!(),
            }
            engine.shutdown().unwrap();
        }
    }

    #[test]
    fn queue_completion_retries_without_blocking_or_overriding_controls() {
        use crate::podcast::{Episode, Feed, Preview};
        for control in ["advance", "stop", "switch", "off", "shutdown"] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = crate::test_support::config(dir.path());
            config.settings.mpv = crate::test_support::fake_mpv(dir.path())
                .to_string_lossy()
                .into_owned();
            let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
            let preview = Preview {
                feed: Feed {
                    url: "https://example.test/feed".into(),
                    ..Default::default()
                },
                episodes: ["episode-eof", "audio"]
                    .into_iter()
                    .map(|name| Episode {
                        guid: Some(name.into()),
                        url: format!("https://example.test/{name}"),
                        ..Default::default()
                    })
                    .collect(),
            };
            let feed = engine
                .store()
                .podcast_subscribe(&preview, &preview.feed.url)
                .unwrap();
            let episodes = engine.store().podcast_episodes(&feed.id).unwrap();
            let first = episodes
                .iter()
                .find(|e| e.guid.as_deref() == Some("episode-eof"))
                .unwrap();
            let next = episodes
                .iter()
                .find(|e| e.guid.as_deref() == Some("audio"))
                .unwrap();
            engine
                .store()
                .podcast_queue_set(&[first.id.clone(), next.id.clone()])
                .unwrap();
            engine.enable_background_media().unwrap();
            engine.play_podcast_queue(true).unwrap();
            let connection = rusqlite::Connection::open(dir.path().join("radio.db")).unwrap();
            connection.execute_batch("BEGIN IMMEDIATE").unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while engine.playback.queue_completions.is_empty() {
                let started = Instant::now();
                engine.tick().unwrap();
                assert!(
                    started.elapsed() < Duration::from_millis(250),
                    "EOF blocked controls"
                );
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            let deadline = Instant::now() + Duration::from_millis(350);
            while Instant::now() < deadline {
                let started = Instant::now();
                engine.tick().unwrap();
                engine.volume(-1).unwrap();
                assert!(
                    started.elapsed() < Duration::from_millis(250),
                    "queue retry blocked controls"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(engine.store().podcast_queue().unwrap().len(), 2);
            assert!(!engine.playback.queue_completions.is_empty());
            if control == "shutdown" {
                let release = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(200));
                    connection.execute_batch("ROLLBACK").unwrap();
                });
                engine.shutdown().unwrap();
                release.join().unwrap();
                assert!(engine.playback.queue_completions.is_empty());
                assert_eq!(engine.status().playback_state, PlaybackState::Idle);
                assert_eq!(engine.store().podcast_queue().unwrap()[0].id, next.id);
                assert!(engine.store().podcast_episode(&first.id).unwrap().completed);
                continue;
            }
            match control {
                "stop" => {
                    engine.stop_playback().unwrap();
                    assert!(!engine.playback_active());
                }
                "switch" => {
                    engine.play("https://example.test/live").unwrap();
                }
                "off" => engine.podcast_auto_next(false).unwrap(),
                _ => assert!(engine.playback_active()),
            }
            connection.execute_batch("ROLLBACK").unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                engine.tick().unwrap();
                if engine.playback.queue_completions.is_empty()
                    && (matches!(control, "stop" | "off")
                        || engine.status().playback_state == PlaybackState::Playing)
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{control}: {:?}",
                    engine.status()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                engine
                    .store()
                    .podcast_queue()
                    .unwrap()
                    .iter()
                    .map(|e| &e.id)
                    .collect::<Vec<_>>(),
                vec![&next.id]
            );
            match control {
                "advance" => assert_eq!(engine.status().episode.as_ref().unwrap().id, next.id),
                "stop" | "off" => assert_eq!(engine.status().playback_state, PlaybackState::Idle),
                "switch" => {
                    assert!(engine.status().episode.is_none());
                    assert_eq!(engine.status().source_url, "https://example.test/live");
                }
                _ => unreachable!(),
            }
            engine.shutdown().unwrap();
            assert!(engine.store().podcast_episode(&first.id).unwrap().completed);
        }
    }

    #[test]
    fn podcast_preferences_apply_before_the_background_write_finishes() {
        use crate::podcast::{Action, Episode, Feed, Preview, QueueAction};
        for (old_speed, old_auto_next, speed, auto_next) in
            [(1., false, 1.5, true), (1.5, true, 1.25, false)]
        {
            let dir = tempfile::tempdir().unwrap();
            let mut config = crate::test_support::config(dir.path());
            // A scheduled feed refresh can hold the session lock across restart.
            config.settings.podcasts.refresh_hours = 0;
            let mpv = crate::test_support::fake_mpv(dir.path());
            config.settings.mpv = mpv.to_string_lossy().into_owned();
            let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
            store
                .set_meta("podcast_speed", &old_speed.to_string())
                .unwrap();
            store
                .set_meta(
                    "podcast_auto_next",
                    if old_auto_next { "on" } else { "off" },
                )
                .unwrap();
            let preview = Preview {
                feed: Feed {
                    url: "https://example.test/feed".into(),
                    ..Default::default()
                },
                episodes: vec![Episode {
                    url: "https://example.test/audio".into(),
                    ..Default::default()
                }],
            };
            let feed = store
                .podcast_subscribe(&preview, &preview.feed.url)
                .unwrap();
            let id = store.podcast_episodes(&feed.id).unwrap().remove(0).id;
            store.podcast_queue_set(std::slice::from_ref(&id)).unwrap();
            let mut engine = Engine::new(config.clone(), Arc::new(AtomicBool::new(false))).unwrap();
            engine.enable_background_media().unwrap();
            let connection = rusqlite::Connection::open(dir.path().join("radio.db")).unwrap();
            connection.execute_batch("BEGIN IMMEDIATE").unwrap();
            engine
                .podcast_action(Action::Speed { rate: speed })
                .unwrap();
            engine
                .podcast_action(Action::AutoNext {
                    state: if auto_next { "on" } else { "off" }.into(),
                })
                .unwrap();
            assert_eq!(
                store.meta("podcast_speed").unwrap(),
                Some(old_speed.to_string())
            );
            assert_eq!(
                store.meta("podcast_auto_next").unwrap().as_deref(),
                Some(if old_auto_next { "on" } else { "off" })
            );
            engine
                .podcast_action(Action::Queue {
                    action: QueueAction::Play { auto_next: false },
                })
                .unwrap();
            assert_eq!(engine.status().speed, speed);
            assert_eq!(engine.playback.auto_next, auto_next);
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                engine.tick().unwrap();
                let commands =
                    std::fs::read_to_string(mpv.with_extension("commands")).unwrap_or_default();
                let speed_sent = commands
                    .lines()
                    .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                    .any(|value| {
                        value["command"] == serde_json::json!(["set_property", "speed", speed])
                    });
                if speed_sent && engine.status().playback_state == PlaybackState::Playing {
                    break;
                }
                assert!(Instant::now() < deadline, "{:?}", engine.status());
                std::thread::sleep(Duration::from_millis(5));
            }
            engine.play("https://example.test/live").unwrap();
            assert_eq!(engine.status().speed, 1.);
            engine.play_episode(&id, false, Some(2.)).unwrap();
            assert_eq!(engine.status().speed, 2.);
            assert!(engine.podcast_speed(f64::NAN).is_err());
            engine.play_episode(&id, false, None).unwrap();
            assert_eq!(engine.status().speed, speed);
            engine
                .podcast_action(Action::Queue {
                    action: QueueAction::Play { auto_next: true },
                })
                .unwrap();
            assert!(engine.playback.auto_next);
            connection.execute_batch("ROLLBACK").unwrap();
            engine.shutdown().unwrap();
            let lock = Arc::downgrade(&engine.session._lock);
            drop(engine);
            // Cancelled player startups finish their cleanup on detached threads.
            let deadline = Instant::now() + Duration::from_secs(3);
            while lock.strong_count() > 0 {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut restored = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
            restored.play_episode(&id, false, None).unwrap();
            assert_eq!(restored.status().speed, speed);
            assert_eq!(restored.playback.auto_next, auto_next);
            restored.shutdown().unwrap();
        }
    }

    #[test]
    fn podcast_marks_apply_before_the_background_write_finishes() {
        use crate::podcast::{Action, Episode, Feed, Preview};
        for active in [false, true] {
            for state in ["unplayed", "played"] {
                let dir = tempfile::tempdir().unwrap();
                let mut config = crate::test_support::config(dir.path());
                config.settings.mpv = crate::test_support::fake_mpv(dir.path())
                    .to_string_lossy()
                    .into_owned();
                let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
                let preview = Preview {
                    feed: Feed {
                        url: "https://example.test/feed".into(),
                        ..Default::default()
                    },
                    episodes: vec![Episode {
                        url: "https://example.test/audio".into(),
                        ..Default::default()
                    }],
                };
                let feed = engine
                    .store()
                    .podcast_subscribe(&preview, &preview.feed.url)
                    .unwrap();
                let episode = engine.store().podcast_episodes(&feed.id).unwrap().remove(0);
                let id = episode.id.clone();
                engine
                    .store()
                    .podcast_progress(&episode, 15000, Some(20000), false)
                    .unwrap();
                engine.enable_background_media().unwrap();
                if active {
                    engine.play_episode(&id, false, None).unwrap();
                }
                let connection = rusqlite::Connection::open(dir.path().join("radio.db")).unwrap();
                connection.execute_batch("BEGIN IMMEDIATE").unwrap();
                engine
                    .podcast_action(Action::Mark {
                        id: id.clone(),
                        state: state.into(),
                    })
                    .unwrap();
                let stored = engine.store().podcast_episode(&id).unwrap();
                assert_eq!(stored.position_ms, 15000);
                assert!(!stored.completed);
                engine.play_episode(&id, false, None).unwrap();
                let playing = engine.status().episode.as_ref().unwrap();
                assert_eq!(playing.position_ms, 0, "{state}, active={active}");
                assert!(!playing.completed);
                connection.execute_batch("ROLLBACK").unwrap();
                engine.shutdown().unwrap();
                assert_eq!(engine.store().podcast_episode(&id).unwrap().position_ms, 0);
            }
        }
    }

    #[test]
    fn replay_preserves_uncommitted_progress_for_unchanged_media() {
        use crate::podcast::{Episode, Feed, Preview};
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = crate::test_support::fake_mpv(dir.path())
            .to_string_lossy()
            .into_owned();
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        let preview = Preview {
            feed: Feed {
                url: "https://example.test/feed".into(),
                ..Default::default()
            },
            episodes: vec![Episode {
                url: "https://example.test/audio".into(),
                duration_ms: Some(20000),
                ..Default::default()
            }],
        };
        let feed = engine
            .store()
            .podcast_subscribe(&preview, &preview.feed.url)
            .unwrap();
        let mut episode = engine.store().podcast_episodes(&feed.id).unwrap().remove(0);
        let id = episode.id.clone();
        engine.enable_background_media().unwrap();
        let connection = rusqlite::Connection::open(dir.path().join("radio.db")).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        episode.position_ms = 8000;
        engine.playback.episode = Some(episode);
        engine
            .playback
            .save_episode(&mut engine.session, false)
            .unwrap();
        engine.playback.episode = None;
        assert_eq!(engine.store().podcast_episode(&id).unwrap().position_ms, 0);
        engine.play_episode(&id, false, None).unwrap();
        assert_eq!(engine.status().episode.as_ref().unwrap().position_ms, 8000);
        connection.execute_batch("ROLLBACK").unwrap();
        engine.shutdown().unwrap();
        assert_eq!(
            engine.store().podcast_episode(&id).unwrap().position_ms,
            8000
        );
    }

    #[test]
    fn download_removal_checks_the_active_input_instead_of_the_saved_episode() {
        use crate::podcast::{self, Action, Episode, Feed, Preview};
        let audio = crate::test_support::fixture("libmp3lame", "mp3");
        let server = crate::test_support::Server::new(move |_, stream| {
            crate::test_support::response(stream, 200, "audio/mpeg", &audio);
        });
        for streaming in [false, true] {
            for background in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut config = crate::test_support::config(dir.path());
                config.settings.mpv = crate::test_support::fake_mpv(dir.path())
                    .to_string_lossy()
                    .into_owned();
                let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
                if background {
                    engine.enable_background_media().unwrap();
                }
                let p = Preview {
                    feed: Feed {
                        url: "https://example.test/rss".into(),
                        ..Default::default()
                    },
                    episodes: vec![Episode {
                        guid: Some("episode".into()),
                        url: format!("{}/audio", server.url),
                        ..Default::default()
                    }],
                };
                let feed = engine.store().podcast_subscribe(&p, &p.feed.url).unwrap();
                let episode = engine.store().podcast_episodes(&feed.id).unwrap().remove(0);
                let path = podcast::download_path(engine.config(), &episode.id);
                let stop = Arc::default();
                // An online player must not reserve a download completed later.
                if !streaming {
                    podcast::download(engine.config(), &episode.id, &stop).unwrap();
                }
                engine.play_episode(&episode.id, false, None).unwrap();
                if streaming {
                    podcast::download(engine.config(), &episode.id, &stop).unwrap();
                }
                assert!(engine.playback_active());
                let remove = Action::Downloads {
                    action: podcast::DownloadAction::Remove {
                        id: episode.id.clone(),
                    },
                };
                if !streaming {
                    assert!(engine.podcast_action(remove.clone()).is_err());
                    assert!(path.exists());
                    engine.stop_playback().unwrap();
                    assert!(!engine.playback_active());
                    assert_eq!(engine.status().episode.as_ref().unwrap().id, episode.id);
                }
                engine.podcast_action(remove).unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                let result = loop {
                    if let Some(result) = engine.poll_podcast() {
                        break result.unwrap();
                    }
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(10));
                };
                assert_eq!(result["state"], "removed");
                assert!(!path.exists());
                if streaming {
                    assert!(engine.playback_active());
                }
                engine.shutdown().unwrap();
            }
        }
    }

    #[test]
    fn background_media_preserves_the_lock_budget_for_catalog_writes() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        let station = crate::service::add_station(
            &mut engine.session.store,
            "Custom".into(),
            "https://example.test/live".into(),
            &[],
        )
        .unwrap();
        engine.enable_background_media().unwrap();
        // Every operation waits through a short publication transaction. The
        // former 20 ms owner budget failed each one while the lock was held.
        for operation in 0..5 {
            let connection = rusqlite::Connection::open(dir.path().join("radio.db")).unwrap();
            connection.execute_batch("BEGIN IMMEDIATE").unwrap();
            let release = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                connection.execute_batch("ROLLBACK").unwrap();
            });
            let result = match operation {
                0 => engine.toggle_favorite(&station.stationuuid).map(|_| ()),
                1 => engine
                    .change_station(crate::service::StationCommand::Backups {
                        uuid: station.stationuuid.clone(),
                        add: vec!["https://example.test/backup".into()],
                        remove: vec![],
                    })
                    .map(|_| ()),
                2 => engine.store().upsert(&station),
                3 => engine.store().save_recording(
                    &serde_json::from_value(serde_json::json!({
                        "id":"record", "stationuuid":station.stationuuid,
                        "station_name":station.name, "source_url_resolved":station.url,
                        "started_at":"2026-11-01T00:00:00Z", "codec":"mp3", "container":"mp3",
                        "path":"record.mp3", "size_bytes":0, "status":"recording"
                    }))
                    .unwrap(),
                ),
                4 => engine
                    .change_station(crate::service::StationCommand::Remove {
                        uuid: station.stationuuid.clone(),
                        keep_references: true,
                    })
                    .map(|_| ()),
                _ => unreachable!(),
            };
            release.join().unwrap();
            result.unwrap();
        }
        engine.shutdown().unwrap();
    }

    #[test]
    fn background_session_writes_keep_controls_responsive_under_a_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        let station = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: "Remembered".into(),
            active: true,
            ..Station::default()
        };
        engine.session.store.upsert(&station).unwrap();
        engine.enable_background_media().unwrap();
        let connection = rusqlite::Connection::open(dir.path().join("radio.db")).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = Instant::now();
        for _ in 0..10 {
            engine.volume(-1).unwrap();
        }
        engine.save_preference("pref_source", "favorites").unwrap();
        engine
            .session
            .remember_play(crate::store::Played::Station(station.stationuuid.clone()))
            .unwrap();
        engine.stop_playback().unwrap();
        engine.tick().unwrap();
        assert!(started.elapsed() < Duration::from_millis(250));
        assert_eq!(engine.session.status.volume, 70);
        // Let the writer hit contention before sending the newer value.
        std::thread::sleep(Duration::from_millis(150));
        engine.volume(-5).unwrap();
        connection.execute_batch("ROLLBACK").unwrap();
        // Closing flushes the latest value even before the debounce expires.
        engine.shutdown().unwrap();
        assert_eq!(
            engine.session.store.meta("pref_volume").unwrap().as_deref(),
            Some("65")
        );
        assert_eq!(
            engine.session.store.meta("pref_source").unwrap().as_deref(),
            Some("favorites")
        );
        assert_eq!(
            engine
                .session
                .store
                .meta("pref_last_station")
                .unwrap()
                .as_deref(),
            Some(station.stationuuid.as_str())
        );
        assert_eq!(
            engine
                .session
                .store
                .search_count(&Filter {
                    history: true,
                    ..Filter::default()
                })
                .unwrap(),
            1
        );
    }

    #[test]
    fn background_session_write_failures_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine
            .session
            .store
            .test_connection()
            .execute_batch(
                "CREATE TRIGGER deny_preferences BEFORE INSERT ON meta
             BEGIN SELECT RAISE(ABORT,'preference denied'); END;",
            )
            .unwrap();
        engine.enable_background_media().unwrap();
        engine.volume(-1).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Err(error) = engine.tick() {
                assert!(format!("{error:#}").contains("preference denied"));
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(engine.shutdown().is_err());
        assert!(engine.session.persistence.is_none());
        engine.shutdown().unwrap();
    }

    #[test]
    fn retiring_recording_probe_blocks_every_start_without_changing_display_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine =
            Engine::new(crate::test_support::config(dir.path()), Arc::default()).unwrap();
        let (done, wait) = std::sync::mpsc::channel();
        engine.recording.retiring_probes.push(
            Background::start("test-retiring", move |_| {
                wait.recv().unwrap();
                Ok(serde_json::Value::Null)
            })
            .unwrap(),
        );
        for result in [
            engine.record_current(None, None),
            engine.standalone_record("absent", None, None),
            engine.toggle_recording(),
        ] {
            assert_eq!(
                result
                    .unwrap_err()
                    .downcast_ref::<DomainError>()
                    .unwrap()
                    .code,
                ErrorCode::RecordingBusy
            );
            assert!(matches!(
                engine.status().recording_state,
                RecordingState::Idle
            ));
        }
        done.send(()).unwrap();
        engine.shutdown().unwrap();
    }

    #[test]
    fn shutdown_drains_finalization_after_a_session_write_failure() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine
            .store()
            .test_connection()
            .execute_batch(
                "CREATE TRIGGER deny_preferences BEFORE INSERT ON meta
             BEGIN SELECT RAISE(ABORT,'preference denied'); END;",
            )
            .unwrap();
        engine.enable_background_media().unwrap();
        engine.volume(-1).unwrap();
        let (completed, receive) = std::sync::mpsc::channel();
        engine.recording.finalizing = Some(
            Background::start("test-finalization", move |_| {
                std::thread::sleep(Duration::from_millis(150));
                completed.send(()).unwrap();
                bail!("finalization fixture");
            })
            .unwrap(),
        );
        let error = engine.shutdown().unwrap_err();
        assert!(format!("{error:#}").contains("preference denied"));
        receive
            .try_recv()
            .expect("finalization must finish before shutdown returns");
        assert!(engine.recording.finalizing.is_none());
        assert!(engine.session.persistence.is_none());
        assert!(matches!(
            engine.status().recording_state,
            RecordingState::Failed { .. }
        ));
        engine.shutdown().unwrap();
    }

    #[test]
    fn shutdown_stops_pending_writes_before_reporting_a_flush_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        let connection = rusqlite::Connection::open(dir.path().join("radio.db")).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        engine.volume(-1).unwrap();
        let (cancelled, receive) = std::sync::mpsc::channel();
        engine.recording.finalizing = Some(
            Background::start("test-finalization", move |cancel| {
                while !cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                cancelled.send(()).unwrap();
                bail!("cancelled finalization fixture");
            })
            .unwrap(),
        );
        assert!(
            engine
                .shutdown_with_budget(Duration::from_millis(150))
                .is_err()
        );
        assert!(engine.session.persistence.is_none());
        assert!(engine.recording.finalizing.is_none());
        receive.recv_timeout(Duration::from_secs(1)).unwrap();
        connection.execute_batch("ROLLBACK").unwrap();
        // The writer has settled, so releasing the lock cannot produce a late
        // successful write after the caller was told that flushing failed.
        assert!(engine.store().meta("pref_volume").unwrap().is_none());
        engine.shutdown().unwrap();
    }

    #[test]
    fn invalid_subtitle_model_reports_id_without_changing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        let original = engine.session.config.settings.subtitles.model.clone();
        for id in ["unknown", "silero-vad", "../../model"] {
            let error = engine.set_subtitle_model(id.into()).unwrap_err();
            let error = error.downcast_ref::<DomainError>().unwrap();
            assert_eq!(error.code, ErrorCode::SubtitleModel);
            assert_eq!(engine.session.config.settings.subtitles.model, original);
        }
    }

    #[test]
    fn device_failure_skips_backups_reconnects_refresh_and_random_fallback() {
        use crate::test_support::{Server, fake_mpv};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let server = Server::new(move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        let dir = tempfile::tempdir().unwrap();
        let mpv = fake_mpv(dir.path());
        for background in [false, true] {
            let data = dir.path().join(background.to_string());
            let mut config = crate::test_support::config_with_api(&data, &server.url);
            config.settings.mpv = mpv.to_string_lossy().into_owned();
            config.settings.audio_device = Some("test/fail".into());
            let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
            engine.session.background_media = background;
            let station = Station {
                stationuuid: uuid::Uuid::new_v4().to_string(),
                name: "Catalog station".into(),
                url: format!("{}/live", server.url),
                active: true,
                ..Station::default()
            };
            engine.session.store.upsert(&station).unwrap();
            engine
                .session
                .store
                .add_backup(&station.stationuuid, &format!("{}/backup", server.url))
                .unwrap();
            engine.play(&station.stationuuid).unwrap();
            engine.playback.random_filter = Some(Filter::default());
            engine.playback.session_started = true;
            let deadline = Instant::now() + Duration::from_secs(3);
            while !engine.session.playback_failed {
                engine.tick().unwrap();
                assert!(
                    Instant::now() < deadline,
                    "{}",
                    engine.session.status.message
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let error = engine.playback_error().unwrap();
            assert_eq!(error.code, ErrorCode::AudioDeviceFailed);
            assert_eq!(error.params["device"], "test/fail");
            assert_eq!(engine.playback.tried.len(), 1);
            assert!(!engine.playback_active());
            assert!(!engine.playback.refreshed);
            assert!(engine.playback.reconnect_window.is_empty());
            engine.shutdown().unwrap();
        }
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        let commands = std::fs::read_to_string(mpv.with_extension("commands")).unwrap();
        assert_eq!(
            commands
                .lines()
                .filter(|s| s.contains("\"loadfile\""))
                .count(),
            2
        );
    }

    #[test]
    fn background_player_startup_preserves_dependency_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = dir
            .path()
            .join("missing-mpv")
            .to_string_lossy()
            .into_owned();
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.play("https://example.com/live").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !engine.session.playback_failed {
            engine.tick().unwrap();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            engine.playback_error().unwrap().code,
            ErrorCode::MissingDependency
        );
        assert!(!engine.playback_active());
    }

    #[test]
    fn failed_recording_finalization_keeps_the_previous_playback_source_kind() {
        use crate::test_support::{Server, config, fixture, response};
        let bytes = fixture("libmp3lame", "mp3");
        let server = Server::new(move |_, stream| response(stream, 200, "audio/mpeg", &bytes));
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new(config(dir.path()), Arc::new(AtomicBool::new(false))).unwrap();
        let station = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: "Saved station".into(),
            url: server.url.clone(),
            active: true,
            custom: true,
            ..Station::default()
        };
        engine.session.store.upsert(&station).unwrap();
        engine.session.status.station = Some(station.clone());
        engine.session.status.playback_state = PlaybackState::Playing;
        engine.playback.url = server.url.clone();
        engine.record_current(None, None).unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("radio.db")).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_recording_update BEFORE UPDATE ON recordings BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        assert!(engine.play("https://example.com/audition").is_err());
        assert_eq!(
            engine.session.status.station.as_ref().unwrap().stationuuid,
            station.stationuuid
        );
        assert_eq!(engine.playback.source_kind, status::SourceKind::Catalog);
    }

    #[test]
    fn recording_track_is_snapshotted_before_probe_and_stays_stable() {
        use crate::test_support::{Server, config, fixture, response};
        let bytes = fixture("libmp3lame", "mp3");
        let server = Server::new(move |_, stream| response(stream, 200, "audio/mpeg", &bytes));
        for background in [false, true] {
            for title in [
                "Björk / 中文\x1b\n".to_owned(),
                String::new(),
                "曲".repeat(100),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let mut engine =
                    Engine::new(config(dir.path()), Arc::new(AtomicBool::new(false))).unwrap();
                if background {
                    engine.enable_background_media().unwrap();
                }
                let station = Station {
                    stationuuid: uuid::Uuid::new_v4().to_string(),
                    name: if title.starts_with('曲') {
                        "台".repeat(60)
                    } else {
                        "Station".into()
                    },
                    url: server.url.clone(),
                    custom: true,
                    active: true,
                    ..Station::default()
                };
                engine.session.store.upsert(&station).unwrap();
                engine.session.status.station = Some(station);
                engine.session.status.playback_state = PlaybackState::Playing;
                engine.session.status.title = title.clone();
                engine.playback.url = server.url.clone();
                engine
                    .record_current(Some(Duration::from_secs(1)), None)
                    .unwrap();
                engine.session.status.title = "Next track".into();
                let deadline = Instant::now() + Duration::from_secs(8);
                while engine.session.status.recording_path.is_empty() {
                    engine.tick().unwrap();
                    assert!(
                        Instant::now() < deadline,
                        "{}",
                        engine.session.status.message
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                let record = engine.session.store.recordings(1).unwrap().remove(0);
                let expected = crate::clean_text(&title).trim().to_owned();
                assert_eq!(
                    record.track.as_deref(),
                    (!expected.is_empty()).then_some(expected.as_str())
                );
                let final_path = record.final_path.clone().unwrap();
                let name = std::path::Path::new(&record.path)
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap();
                assert!(name.len() + ".json.tmp".len() <= 255);
                if title.starts_with("Björk") {
                    assert!(name.contains("-Station-Björk_中文-"));
                }
                if title.is_empty() {
                    assert!(name.contains("-Station-"));
                }
                while engine.session.status.recording()
                    || engine.session.status.recording_state == RecordingState::Finalizing
                {
                    engine.tick().unwrap();
                    assert!(
                        Instant::now() < deadline,
                        "{}",
                        engine.session.status.message
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                let saved = engine.session.store.recording(&record.id).unwrap();
                assert_eq!(saved.status, "complete", "{:?}", saved.error);
                assert_eq!(saved.path, final_path);
                assert_eq!(saved.track, record.track);
                let sidecar: crate::model::Recording =
                    serde_json::from_slice(&std::fs::read(format!("{}.json", saved.path)).unwrap())
                        .unwrap();
                assert_eq!(sidecar.track, saved.track);
                let reopened = Store::open(&dir.path().join("radio.db")).unwrap();
                assert_eq!(reopened.recording(&record.id).unwrap().track, saved.track);
            }
        }
    }

    #[test]
    fn changing_station_clears_finished_recording_status() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        for state in [
            RecordingState::Done,
            RecordingState::Failed {
                reason: "disk".into(),
            },
        ] {
            engine.session.status.recording_state = state;
            engine.session.status.recording_path = "old.mp3".into();
            engine.session.status.recording_ms = 1000;
            // No source reaches mpv; the new station still owns clean status.
            assert!(
                engine
                    .playback
                    .play_source(
                        &mut engine.session,
                        &mut engine.recording,
                        Station::default(),
                        vec![],
                        status::SourceKind::Catalog
                    )
                    .is_err()
            );
            assert_eq!(engine.session.status.recording_state, RecordingState::Idle);
            assert!(engine.session.status.recording_path.is_empty());
            assert_eq!(engine.session.status.recording_ms, 0);
        }
    }

    #[test]
    fn flapping_reconnects_have_a_sliding_window_limit() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.session.status.station = Some(Station {
            custom: true,
            ..Station::default()
        });
        engine.playback.session_started = true;
        engine.playback.reconnect_window = std::iter::repeat_n(Instant::now(), 6).collect();
        engine
            .playback
            .stream_failed(&mut engine.session, &mut engine.recording, "EOF")
            .unwrap();
        assert!(engine.session.playback_failed);
        assert!(!engine.session.status.muted);
        assert_eq!(engine.playback.reconnect_attempts, 0);
        assert!(engine.playback.reconnect_window.is_empty());
        assert!(engine.playback.reconnect_due.is_none());
        let failed_state = engine.session.status.playback_state.clone();
        for _ in 0..3 {
            engine.tick().unwrap();
            assert!(engine.session.playback_failed);
            assert_eq!(engine.session.status.playback_state, failed_state);
            assert!(!engine.playback_active());
        }
        engine.playback.reconnect_window =
            std::iter::repeat_n(Instant::now() - Duration::from_secs(61), 6).collect();
        engine
            .playback
            .stream_failed(&mut engine.session, &mut engine.recording, "EOF")
            .unwrap();
        assert!(engine.playback.reconnect_due.is_some());
        assert_eq!(engine.playback.reconnect_window.len(), 1);
    }

    #[test]
    fn reconnect_budget_is_bounded_and_stop_cancels_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.session.status.station = Some(Station {
            custom: true,
            name: "Test".into(),
            ..Station::default()
        });
        engine.session.status.muted = true;
        engine.playback.session_started = true;
        for delay in [1, 3, 7] {
            engine
                .playback
                .stream_failed(&mut engine.session, &mut engine.recording, "EOF")
                .unwrap();
            let remaining = engine
                .playback
                .reconnect_due
                .unwrap()
                .saturating_duration_since(Instant::now());
            assert!(remaining <= Duration::from_secs(delay));
            assert!(remaining > Duration::from_millis(delay * 1000 - 100));
            assert!(!engine.session.playback_failed);
        }
        engine.playback.reconnect_due = None;
        engine
            .playback
            .stream_failed(&mut engine.session, &mut engine.recording, "EOF")
            .unwrap();
        assert!(engine.session.playback_failed);
        assert!(!engine.session.status.muted);
        assert_eq!(engine.playback.reconnect_attempts, 0);
        assert!(engine.playback.reconnect_window.is_empty());
        assert!(engine.playback.reconnect_due.is_none());
        engine.playback.reconnect_attempts = 0;
        engine
            .playback
            .stream_failed(&mut engine.session, &mut engine.recording, "EOF")
            .unwrap();
        engine.session.status.muted = true;
        engine.stop_playback().unwrap();
        assert!(!engine.session.status.muted);
        assert_eq!(engine.playback.reconnect_attempts, 0);
        assert!(engine.playback.reconnect_window.is_empty());
        assert!(engine.playback.reconnect_due.is_none());
        let generation = engine.playback.generation;
        engine.tick().unwrap();
        assert_eq!(engine.playback.generation, generation);
        assert!(engine.playback.player.is_none() && engine.playback.player_start.is_none());
    }

    fn make_test_mp3(duration_secs: u32) -> Vec<u8> {
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:duration={duration_secs}"),
                "-c:a",
                "libmp3lame",
                "-b:a",
                "64k",
                "-f",
                "mp3",
                "pipe:1",
            ])
            .output()
            .expect("ffmpeg must be available for offline sync tests");
        assert!(
            out.status.success(),
            "ffmpeg mp3 failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn make_test_hls_ts(duration_secs: u32) -> Vec<u8> {
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:duration={duration_secs}"),
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-f",
                "mpegts",
                "pipe:1",
            ])
            .output()
            .expect("ffmpeg must be available for offline HLS tests");
        assert!(
            out.status.success(),
            "ffmpeg mpegts failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn sh_worker(script: &str) -> std::process::Command {
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
    }

    fn tick_until(engine: &mut Engine, timeout: Duration, mut pred: impl FnMut(&Engine) -> bool) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            engine.tick().unwrap();
            if pred(engine) {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        panic!(
            "condition not met within {:?}; playback={:?}, msg={:?}, sub_msg={:?}, sub_hist={:?}, sub_cur={:?}",
            timeout,
            engine.status().playback_state,
            engine.status().message,
            engine.subtitles().message,
            engine.subtitles().history,
            engine.subtitles().current,
        );
    }

    #[test]
    fn delayed_sync_icy_aligns_subtitles_and_titles_on_single_connection() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mp3 = Arc::new(make_test_mp3(12));
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_s = hits.clone();
        let mp3_s = mp3.clone();
        let server = Server::new(move |_req, stream| {
            hits_s.fetch_add(1, Ordering::Relaxed);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nicy-metaint: 1024\r\nConnection: close\r\n\r\n",
            );
            let asiafm_gbk = encoding_rs::GB18030
                .encode("张国荣 (AsiaFM亚洲粤语台)")
                .0
                .into_owned();
            // Send first ~4s with Song 1, then pause briefly so FFmpeg decodes PCM past
            // frame 0 before Song 2's ICY block arrives at a distinct later frame.
            for (idx, chunk) in mp3_s.chunks(1024).enumerate() {
                if chunk.len() < 1024 {
                    break;
                }
                if stream.write_all(chunk).is_err() {
                    break;
                }
                let meta = match idx {
                    0 => {
                        let mut m = b"StreamTitle='".to_vec();
                        m.extend_from_slice(&asiafm_gbk);
                        m.extend_from_slice(b"';");
                        m
                    }
                    50 => b"StreamTitle='Later Track';".to_vec(),
                    _ => Vec::new(),
                };
                if meta.is_empty() {
                    if stream.write_all(&[0]).is_err() {
                        break;
                    }
                } else {
                    let blocks = meta.len().div_ceil(16);
                    let mut packet = vec![0u8; 1 + blocks * 16];
                    packet[0] = blocks as u8;
                    packet[1..1 + meta.len()].copy_from_slice(&meta);
                    if stream.write_all(&packet).is_err() {
                        break;
                    }
                }
                if idx == 35 {
                    let _ = stream.flush();
                    std::thread::sleep(Duration::from_millis(250));
                } else if idx > 50 {
                    std::thread::sleep(Duration::from_millis(12));
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = fake_mpv(dir.path()).to_string_lossy().into_owned();
        config.settings.asiafm_metadata_patch = true;
        config.settings.subtitles.enabled = true;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;
        config.settings.subtitles.sync_delay_secs = 8;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(6),
            pace_readrate: false,
        });
        // Emit two ordered timed cues and one late cue after a short delay.
        engine.session.subtitles.set_synced_worker_factory_for_test(|epoch| {
            let script = format!(
                "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; \
                 printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"segment\",\"start_ms\":200,\"end_ms\":2000,\"lag_ms\":0,\"text\":\"First line\"}}\\n'; \
                 printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"segment\",\"start_ms\":2100,\"end_ms\":11000,\"lag_ms\":0,\"text\":\"Active line\"}}\\n'; \
                 sleep 0.25; \
                 printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"segment\",\"start_ms\":50,\"end_ms\":150,\"lag_ms\":500,\"text\":\"Late cue\"}}\\n'; \
                 cat >/dev/null"
            );
            sh_worker(&script)
        });

        let station = Station {
            stationuuid: "fb1a81c7-cdf2-4ed8-912c-796918d0fa08".into(),
            name: "AsiaFM".into(),
            url: server.url.clone(),
            url_resolved: server.url.clone(),
            ..Station::default()
        };
        engine.session.store.upsert(&station).unwrap();
        engine
            .playback
            .play_station(&mut engine.session, &mut engine.recording, station)
            .unwrap();

        // First verify the initial cleaned AsiaFM title appears BEFORE transitioning to Later Track.
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing && e.status().title == "张国荣"
        });

        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.subtitles().timed
                && e.subtitles().history.iter().any(|s| s.text == "Late cue")
                && e.subtitles()
                    .history
                    .iter()
                    .any(|s| s.text == "Active line")
                && e.status().title == "Later Track"
                && e.playback
                    .synced_audio_state()
                    .is_some_and(|s| s.feed.playback_ms() >= 2500)
        });

        assert_eq!(
            hits.load(Ordering::Relaxed),
            1,
            "delayed sync must use a single remote connection"
        );
        // History must stay sorted by start_ms and the late cue must NOT steal highlight.
        let hist = &engine.subtitles().history;
        assert!(hist.iter().map(|s| s.start_ms).is_sorted());
        let active_idx = hist.iter().position(|s| s.text == "Active line").unwrap();
        let late_idx = hist.iter().position(|s| s.text == "Late cue").unwrap();
        assert!(
            engine.subtitles().current.contains(&active_idx),
            "expected Active line highlighted, got {:?}",
            engine.subtitles().current
        );
        assert!(
            !engine.subtitles().current.contains(&late_idx),
            "late cue must not steal highlight"
        );
        assert_eq!(engine.status().title, "Later Track");
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_hls_degrades_title_cleanly_without_stale_title() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;

        let ts = Arc::new(make_test_hls_ts(4));
        let ts_s = ts.clone();
        let server = Server::new(move |req, stream| {
            if req.starts_with("GET /index.m3u8 ") {
                let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:4.0,\nseg0.ts\n#EXT-X-ENDLIST\n";
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                );
            } else if req.starts_with("GET /seg0.ts ") {
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        ts_s.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.write_all(&ts_s);
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = fake_mpv(dir.path()).to_string_lossy().into_owned();
        config.settings.subtitles.enabled = true;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(4),
            pace_readrate: false,
        });
        engine.session.subtitles.set_synced_worker_factory_for_test(|epoch| {
            let script = format!(
                "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; \
                 printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"segment\",\"start_ms\":100,\"end_ms\":3500,\"lag_ms\":0,\"text\":\"HLS caption\"}}\\n'; \
                 cat >/dev/null"
            );
            sh_worker(&script)
        });
        // Seed a stale title from a previous station to ensure HLS clears it.
        engine.session.status.title = "Stale Previous Track".into();
        let url = format!("{}/index.m3u8", server.url);
        engine.play(&url).unwrap();

        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.subtitles().timed
                && e.subtitles()
                    .history
                    .iter()
                    .any(|s| s.text == "HLS caption")
        });
        assert!(
            engine.status().title.is_empty(),
            "HLS without ICY must degrade to station name (empty title), got {:?}",
            engine.status().title
        );
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_lifecycle_keeps_pipeline_on_subtitles_off_and_model_switch_and_exits_explicitly()
     {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mp3 = Arc::new(make_test_mp3(12));
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_s = hits.clone();
        let mp3_s = mp3.clone();
        let server = Server::new(move |_req, stream| {
            hits_s.fetch_add(1, Ordering::Relaxed);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            for chunk in mp3_s.chunks(1024) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = fake_mpv(dir.path()).to_string_lossy().into_owned();
        config.settings.subtitles.enabled = false;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Off;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(6),
            pace_readrate: false,
        });
        engine
            .session
            .subtitles
            .set_synced_worker_factory_for_test(|epoch| {
                let script = format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                );
                sh_worker(&script)
            });

        // 1. Start in direct live mode.
        engine.play(&server.url).unwrap();
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            e.status().playback_state == PlaybackState::Playing
        });
        assert!(!engine.playback.timeshift_active());

        // 2. First transition into delayed sync rebuffers into timeshift pipeline.
        engine
            .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Delayed), true)
            .unwrap();
        assert!(engine.playback.timeshift_active());
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.playback.synced_audio_state().is_some()
        });
        let ingest_id = engine.playback.synced_audio_state().unwrap().feed.ingest_id;
        let hits_after_enter = hits.load(Ordering::Relaxed);

        // 3. Turning subtitles OFF keeps the delayed playback pipeline without reconnecting.
        engine.set_subtitles(false);
        for _ in 0..5 {
            engine.tick().unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(engine.playback.timeshift_active());
        assert_eq!(
            engine.playback.synced_audio_state().unwrap().feed.ingest_id,
            ingest_id
        );
        assert_eq!(hits.load(Ordering::Relaxed), hits_after_enter);
        assert_eq!(engine.status().playback_state, PlaybackState::Playing);

        // 4. Re-enabling subtitles & switching model keep the exact same playback pipeline.
        engine.set_subtitles(true);
        engine
            .set_subtitle_model("qwen3-asr-0.6b-int8".into())
            .unwrap();
        for _ in 0..5 {
            engine.tick().unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(engine.playback.timeshift_active());
        assert_eq!(
            engine.playback.synced_audio_state().unwrap().feed.ingest_id,
            ingest_id
        );
        assert_eq!(hits.load(Ordering::Relaxed), hits_after_enter);

        // 5. Explicit exit from delayed mode reconnects to direct playback.
        engine
            .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Off), false)
            .unwrap();
        assert!(!engine.playback.timeshift_active());
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            e.status().playback_state == PlaybackState::Playing
        });
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_pause_timeshift_resumes_within_buffer_and_rebuilds_timeline_on_overflow() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mp3 = Arc::new(make_test_mp3(16));
        let hits = Arc::new(AtomicUsize::new(0));
        let release_burst = Arc::new(AtomicBool::new(false));
        let hits_s = hits.clone();
        let mp3_s = mp3.clone();
        let release_s = release_burst.clone();
        let server = Server::new(move |_req, stream| {
            hits_s.fetch_add(1, Ordering::Relaxed);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            // Send first ~3s right away, then hold until the test triggers overflow burst.
            let split = mp3_s.len() / 5;
            if stream.write_all(&mp3_s[..split]).is_err() {
                return;
            }
            let _ = stream.flush();
            while !release_s.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(15));
            }
            for chunk in mp3_s[split..].chunks(4096) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(5));
            }
            // Keep connection open until test ends so EOF does not trigger prematurely.
            for _ in 0..200 {
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = fake_mpv(dir.path()).to_string_lossy().into_owned();
        config.settings.subtitles.enabled = true;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;
        config.settings.subtitles.sync_delay_secs = 4;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        // 1s delay + 2s pause buffer + 2s extra = 5s ring capacity.
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(2),
            pace_readrate: false,
        });
        engine.session.subtitles.set_synced_worker_factory_for_test(|epoch| {
            let script = format!(
                "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; \
                 printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"segment\",\"start_ms\":0,\"end_ms\":800,\"lag_ms\":0,\"text\":\"Stale before pause\"}}\\n'; \
                 printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"segment\",\"start_ms\":13000,\"end_ms\":20000,\"lag_ms\":0,\"text\":\"Fresh after overflow\"}}\\n'; \
                 cat >/dev/null"
            );
            sh_worker(&script)
        });

        engine.play(&server.url).unwrap();
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.subtitles()
                    .history
                    .iter()
                    .any(|s| s.text == "Stale before pause")
        });
        let ingest_id = engine.playback.synced_audio_state().unwrap().feed.ingest_id;
        let epoch_initial = engine
            .playback
            .synced_audio_state()
            .unwrap()
            .feed
            .timeline_epoch;

        // Part A: Short pause within buffer resumes on the same timeline epoch without overflow.
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(3), |e| e.status().paused());
        std::thread::sleep(Duration::from_millis(80));
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(3), |e| {
            e.status().playback_state == PlaybackState::Playing
        });
        assert_eq!(
            engine
                .playback
                .synced_audio_state()
                .unwrap()
                .feed
                .timeline_epoch,
            epoch_initial
        );

        // Part B: Pause and overflow the ring buffer (>5s of audio arrives while paused).
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(3), |e| e.status().paused());
        release_burst.store(true, Ordering::Release);
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.playback
                .synced_audio_state()
                .is_some_and(|s| s.overflow_notice)
        });
        assert_eq!(
            engine.status().message,
            crate::t!("playback_sync_overflow_paused", "delay" => 4)
        );

        // Resume jumps to live - D on the SAME FFmpeg ingest, rebuilding timeline & pruning stale cues.
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.playback
                    .synced_audio_state()
                    .is_some_and(|s| s.feed.timeline_epoch > epoch_initial)
                && e.subtitles()
                    .history
                    .iter()
                    .any(|s| s.text == "Fresh after overflow")
        });
        let after = engine.playback.synced_audio_state().unwrap();
        assert_eq!(
            after.feed.ingest_id, ingest_id,
            "overflow jump must reuse live FFmpeg ingest without remote reconnect"
        );
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert!(
            !engine
                .subtitles()
                .history
                .iter()
                .any(|s| s.text == "Stale before pause"),
            "stale captions from before pause overflow must not remain"
        );
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_isolates_asr_hang_and_crash_from_playback() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mp3 = Arc::new(make_test_mp3(12));
        let mp3_s = mp3.clone();
        let server = Server::new(move |_req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            for chunk in mp3_s.chunks(1024) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = fake_mpv(dir.path()).to_string_lossy().into_owned();
        config.settings.subtitles.enabled = true;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(6),
            pace_readrate: false,
        });

        let mode = Arc::new(AtomicUsize::new(0));
        let mode_f = mode.clone();
        engine
            .session
            .subtitles
            .set_synced_worker_factory_for_test(move |epoch| match mode_f.load(Ordering::Acquire) {
                // Mode 0: ASR hangs after ready without reading stdin at all.
                0 => sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; exec sleep 30"
                )),
                // Mode 1: ASR exits with failure immediately.
                1 => sh_worker("echo 'asr boom' >&2; exit 1"),
                // Mode 2: Healthy ASR emits synced caption.
                _ => sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; \
                     printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"segment\",\"start_ms\":0,\"end_ms\":15000,\"lag_ms\":0,\"text\":\"Recovered caption\"}}\\n'; \
                     cat >/dev/null"
                )),
            });

        engine.play(&server.url).unwrap();
        // Playback must progress smoothly even while ASR is completely stalled reading stdin.
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.playback
                    .synced_audio_state()
                    .is_some_and(|s| s.feed.playback_ms() >= 1500)
        });
        let ingest_id = engine.playback.synced_audio_state().unwrap().feed.ingest_id;

        // Crash ASR -> subtitles fail, playback stays Playing on the same ingest.
        mode.store(1, Ordering::Release);
        engine.retry_subtitles();
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            e.subtitles().failed && e.status().playback_state == PlaybackState::Playing
        });
        assert_eq!(
            engine.playback.synced_audio_state().unwrap().feed.ingest_id,
            ingest_id
        );

        // Retry with healthy ASR -> attaches back to the same ring and produces captions.
        mode.store(2, Ordering::Release);
        engine.retry_subtitles();
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            !e.subtitles().failed
                && e.subtitles()
                    .history
                    .iter()
                    .any(|s| s.text == "Recovered caption")
        });
        assert_eq!(
            engine.playback.synced_audio_state().unwrap().feed.ingest_id,
            ingest_id
        );
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_prebuffer_is_separate_from_playback_timeout_and_reconnects_on_eof() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;

        let mp3 = Arc::new(make_test_mp3(3));
        let mp3_s = mp3.clone();
        let server = Server::new(move |_req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.write_all(&mp3_s);
        });

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = fake_mpv(dir.path()).to_string_lossy().into_owned();
        config.settings.subtitles.enabled = true;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;
        config.settings.subtitles.sync_delay_secs = 4;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(2),
            pause_buffer_frames: timeshift::secs_to_frames(4),
            pace_readrate: true,
        });
        engine
            .session
            .subtitles
            .set_synced_worker_factory_for_test(|epoch| {
                sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                ))
            });

        engine.play(&server.url).unwrap();
        // Wait until first PCM arrives (Prebuffering begins), then tighten
        // playback_timeout_secs to 1s (< 2s paced prebuffer) so the test proves
        // prebuffering is timed separately without flaking on slow FFmpeg launch.
        tick_until(&mut engine, Duration::from_secs(10), |e| {
            e.playback
                .synced_audio_state()
                .is_some_and(|s| s.feed.ring.snapshot().first_audio_at.is_some())
        });
        engine.session.config.settings.playback_timeout_secs = 1;
        // Must survive the 2s prebuffer (> 1s playback_timeout_secs) and reach Playing.
        tick_until(&mut engine, Duration::from_secs(10), |e| {
            e.status().playback_state == PlaybackState::Playing
        });
        // Once the finite 3s stream ends, playback triggers bounded Reconnecting cleanly.
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            matches!(
                e.status().playback_state,
                PlaybackState::Reconnecting { .. }
            )
        });
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_retiring_with_full_pipe_does_not_deadlock() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;

        let mp3 = Arc::new(make_test_mp3(10));
        let mp3_s = mp3.clone();
        let server = Server::new(move |_req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.write_all(&mp3_s);
        });

        for background in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mpv_path = fake_mpv(dir.path());
            // Force fake_mpv to never read stdin so PlaybackFeeder genuinely fills
            // the OS pipe buffer (~64 KiB) and blocks in `pipe_write`.
            std::fs::write(mpv_path.with_extension("rawaudio-hold-stdin"), "1").unwrap();

            let mut config = crate::test_support::config(dir.path());
            config.settings.mpv = mpv_path.to_string_lossy().into_owned();
            config.settings.subtitles.enabled = true;
            config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;

            let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
            if background {
                engine.enable_background_media().unwrap();
            } else {
                // `Engine::new` leaves subtitles disabled until enabled explicitly.
                engine.set_subtitles(true);
            }
            engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
                delay_frames: timeshift::secs_to_frames(1),
                pause_buffer_frames: timeshift::secs_to_frames(4),
                pace_readrate: false,
            });
            engine.session.subtitles.set_synced_worker_factory_for_test(|epoch| {
                sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; exec sleep 30"
                ))
            });

            engine.play(&server.url).unwrap();
            tick_until(&mut engine, Duration::from_secs(8), |e| {
                e.status().playback_state == PlaybackState::Playing
            });
            assert!(
                engine.playback.timeshift_active()
                    && engine.playback.synced_audio_state().is_some(),
                "full-pipe retirement test must exercise timeshift pipeline (background={background})"
            );
            // Give PlaybackFeeder enough time to stuff > 64 KiB into the unread OS pipe.
            std::thread::sleep(Duration::from_millis(120));

            let started_stop = Instant::now();
            engine.stop_playback().unwrap();
            if background {
                tick_until(&mut engine, Duration::from_secs(3), |e| {
                    e.playback.retiring.is_empty()
                });
            }
            assert!(
                started_stop.elapsed() < Duration::from_secs(3),
                "retiring with blocked pipe_write deadlocked (background={background})"
            );
        }
    }

    #[test]
    fn delayed_sync_preserves_mute_and_pause_across_transitions_and_overflow() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;
        use std::sync::atomic::Ordering;

        let mp3 = Arc::new(make_test_mp3(16));
        let release_burst = Arc::new(AtomicBool::new(false));
        let mp3_s = mp3.clone();
        let release_s = release_burst.clone();
        let server = Server::new(move |_req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            let split = mp3_s.len() / 5;
            if stream.write_all(&mp3_s[..split]).is_err() {
                return;
            }
            let _ = stream.flush();
            while !release_s.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(15));
            }
            for chunk in mp3_s[split..].chunks(4096) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(5));
            }
            for _ in 0..200 {
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mpv_path = fake_mpv(dir.path());
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = mpv_path.to_string_lossy().into_owned();
        config.settings.subtitles.enabled = false;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Off;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(2),
            pace_readrate: false,
        });
        engine
            .session
            .subtitles
            .set_synced_worker_factory_for_test(|epoch| {
                sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                ))
            });

        // 1. Start direct playback, mute, and pause.
        engine.play(&server.url).unwrap();
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            e.status().playback_state == PlaybackState::Playing
        });
        engine.mute().unwrap();
        tick_until(&mut engine, Duration::from_secs(3), |e| e.status().muted);
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(3), |e| e.status().paused());

        // 2. Enter delayed sync on the same station: mute and pause survive!
        engine
            .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Delayed), true)
            .unwrap();
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().paused()
                && e.playback
                    .synced_audio_state()
                    .is_some_and(|s| s.playback_confirmed)
        });
        assert!(engine.status().muted, "mute must survive direct->delayed");
        assert!(
            engine.status().paused(),
            "pause must survive direct->delayed"
        );

        // 3. Overflow pause buffer and resume: replacement mpv stays muted (never leaks sound).
        release_burst.store(true, Ordering::Release);
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.playback
                .synced_audio_state()
                .is_some_and(|s| s.overflow_notice)
        });
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.playback
                    .synced_audio_state()
                    .is_some_and(|s| s.playback_confirmed && s.feed.timeline_epoch == 2)
        });
        assert!(
            engine.status().muted,
            "mute must survive pause-overflow mpv replacement"
        );

        // 4. Pause again and explicitly exit delayed sync: mute and pause survive!
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(3), |e| e.status().paused());
        engine
            .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Off), false)
            .unwrap();
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            !e.playback.timeshift_active() && e.status().paused()
        });
        assert!(engine.status().muted, "mute must survive delayed->direct");
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_preserves_paused_across_mid_connecting_mode_toggles() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;
        use std::sync::atomic::Ordering;

        let mp3 = Arc::new(make_test_mp3(12));
        let release_stream = Arc::new(AtomicBool::new(false));
        let mp3_s = mp3.clone();
        let release_s = release_stream.clone();
        let server = Server::new(move |_req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            // Send first ~1s right away (less than the 3s prebuffer target) and hold until released.
            let split = mp3_s.len() / 10;
            if stream.write_all(&mp3_s[..split]).is_err() {
                return;
            }
            let _ = stream.flush();
            while !release_s.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = stream.write_all(&mp3_s[split..]);
            for _ in 0..200 {
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mpv_path = fake_mpv(dir.path());
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = mpv_path.to_string_lossy().into_owned();
        config.settings.subtitles.enabled = false;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Off;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        // 3s prebuffer ensures we stay in Prebuffering (Connecting) after the first ~1s arrives.
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(3),
            pause_buffer_frames: timeshift::secs_to_frames(4),
            pace_readrate: false,
        });
        engine
            .session
            .subtitles
            .set_synced_worker_factory_for_test(|epoch| {
                sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                ))
            });

        // 1. Direct playback -> pause.
        engine.play(&server.url).unwrap();
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            e.status().playback_state == PlaybackState::Playing
        });
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(3), |e| e.status().paused());

        // 2. Switch to delayed while paused -> wait until prebuffering (still Connecting, mpv not spawned).
        engine
            .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Delayed), true)
            .unwrap();
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            e.status().playback_state == PlaybackState::Connecting
                && e.playback
                    .synced_audio_state()
                    .is_some_and(|s| s.buffering.is_some())
        });

        // 3. Immediately exit delayed mode BEFORE prebuffer finishes -> new direct mpv MUST stay paused!
        engine
            .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Off), false)
            .unwrap();
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            !e.playback.timeshift_active() && e.status().paused()
        });

        // 4. Reverse race: hold direct mpv behind IPC startup barrier while paused,
        //    exit->enter delayed before direct mpv finishes loading -> delayed mpv MUST stay paused!
        let gate = dir.path().join("direct-ipc.gate");
        let started_flag = mpv_path.with_extension("ipc-started");
        let _ = std::fs::remove_file(&started_flag);
        std::fs::write(
            mpv_path.with_extension("ipc-wait-file"),
            gate.to_str().unwrap(),
        )
        .unwrap();

        engine
            .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Delayed), true)
            .unwrap();
        tick_until(&mut engine, Duration::from_secs(5), |e| {
            e.playback.synced_audio_state().is_some()
        });
        engine
            .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Off), false)
            .unwrap();
        // Wait deterministically until direct mpv process is blocked before IPC bind (Connecting).
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started_flag.exists() && Instant::now() < deadline {
            engine.tick().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started_flag.exists(), "direct mpv must hit startup barrier");
        assert_eq!(engine.status().playback_state, PlaybackState::Connecting);

        // Switch back to delayed while direct mpv is still Connecting, then release both barriers.
        let _ = std::fs::remove_file(mpv_path.with_extension("ipc-wait-file"));
        std::fs::write(&gate, "1").unwrap();
        release_stream.store(true, Ordering::Release);
        engine
            .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Delayed), true)
            .unwrap();
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.playback
                .synced_audio_state()
                .is_some_and(|s| s.playback_confirmed)
                && e.status().paused()
        });
        assert!(
            engine.status().paused(),
            "paused intent must survive Connecting direct->delayed toggle"
        );
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_applies_mute_toggled_during_mpv_startup_before_first_pcm_frame() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;

        let mp3 = Arc::new(make_test_mp3(12));
        for (start_muted, expected_muted) in [(false, true), (true, false)] {
            let mp3_s = mp3.clone();
            let server = Server::new(move |_req, stream| {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
                );
                for chunk in mp3_s.chunks(1024) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });

            let dir = tempfile::tempdir().unwrap();
            let mpv_path = fake_mpv(dir.path());
            let gate = dir.path().join("mpv-ipc.gate");
            let started_flag = mpv_path.with_extension("ipc-started");
            let first_pcm_muted = mpv_path.with_extension("first-pcm-muted");
            std::fs::write(
                mpv_path.with_extension("ipc-wait-file"),
                gate.to_str().unwrap(),
            )
            .unwrap();

            let mut config = crate::test_support::config(dir.path());
            config.settings.mpv = mpv_path.to_string_lossy().into_owned();
            config.settings.subtitles.enabled = true;
            config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;
            config.settings.subtitles.sync_delay_secs = 4;

            let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
            engine.enable_background_media().unwrap();
            engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
                delay_frames: timeshift::secs_to_frames(1),
                pause_buffer_frames: timeshift::secs_to_frames(4),
                pace_readrate: false,
            });
            engine
                .session
                .subtitles
                .set_synced_worker_factory_for_test(|epoch| {
                    sh_worker(&format!(
                        "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                    ))
                });

            engine.play(&server.url).unwrap();
            if start_muted {
                // Mute while still in Prebuffering so mpv spawns with `--mute=yes`.
                tick_until(&mut engine, Duration::from_secs(5), |e| {
                    e.playback.timeshift.is_some()
                });
                engine.mute().unwrap();
                assert!(engine.status().muted);
            }

            // Wait deterministically until mpv process has launched (captured old CLI mute)
            // and is blocked before IPC bind (`StartingPlayer`).
            let deadline = Instant::now() + Duration::from_secs(8);
            while !started_flag.exists() && Instant::now() < deadline {
                engine.tick().unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                started_flag.exists(),
                "mpv must reach startup barrier (start_muted={start_muted})"
            );
            assert!(
                engine.playback.player.is_none(),
                "mpv IPC must not be ready yet"
            );

            // Toggle mute while mpv IPC is starting (must NOT block control thread).
            let t0 = Instant::now();
            engine.mute().unwrap();
            assert!(t0.elapsed() < Duration::from_millis(200));
            assert_eq!(engine.status().muted, expected_muted);

            // Release the barrier so mpv binds IPC and PlayerReady runs.
            std::fs::write(&gate, "1").unwrap();
            tick_until(&mut engine, Duration::from_secs(8), |e| {
                e.status().playback_state == PlaybackState::Playing
                    && e.playback
                        .synced_audio_state()
                        .is_some_and(|s| s.playback_confirmed)
            });

            // Stale initial Event::Muted must NOT clobber expected_muted, and mpv must have
            // confirmed the updated mute BEFORE reading the first PCM frame!
            assert_eq!(
                engine.status().muted,
                expected_muted,
                "status.muted drifted for start_muted={start_muted}"
            );
            assert_eq!(
                std::fs::read_to_string(&first_pcm_muted).unwrap(),
                expected_muted.to_string(),
                "mpv received first PCM frame with stale mute for start_muted={start_muted}"
            );
            engine.stop_playback().unwrap();
        }
    }

    #[test]
    fn delayed_sync_paused_startup_mute_toggle_survives_early_file_loaded_both_directions() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mp3 = Arc::new(make_test_mp3(12));
        for (start_muted, expected_muted) in [(false, true), (true, false)] {
            let mp3_s = mp3.clone();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_s = hits.clone();
            let server = Server::new(move |_req, stream| {
                hits_s.fetch_add(1, Ordering::Relaxed);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
                );
                for chunk in mp3_s.chunks(1024) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });

            let dir = tempfile::tempdir().unwrap();
            let mpv_path = fake_mpv(dir.path());
            let ipc_gate = dir.path().join("raw-ipc.gate");
            let mute_gate = dir.path().join("mute-ack.gate");
            let ipc_started = mpv_path.with_extension("ipc-started");
            let mute_waiting = mpv_path.with_extension("mute-reply-waiting");
            let first_pcm_muted = mpv_path.with_extension("first-pcm-muted");

            let mut config = crate::test_support::config(dir.path());
            config.settings.mpv = mpv_path.to_string_lossy().into_owned();
            config.settings.subtitles.enabled = true;
            config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Off;
            config.settings.subtitles.sync_delay_secs = 4;

            let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
            engine.enable_background_media().unwrap();
            engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
                delay_frames: timeshift::secs_to_frames(1),
                pause_buffer_frames: timeshift::secs_to_frames(6),
                pace_readrate: false,
            });
            engine
                .session
                .subtitles
                .set_synced_worker_factory_for_test(|epoch| {
                    sh_worker(&format!(
                        "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                    ))
                });

            // 1. Start direct playback, set initial mute if needed, and pause.
            engine.play(&server.url).unwrap();
            tick_until(&mut engine, Duration::from_secs(5), |e| {
                e.status().playback_state == PlaybackState::Playing
            });
            if start_muted {
                engine.mute().unwrap();
                tick_until(&mut engine, Duration::from_secs(3), |e| e.status().muted);
            }
            engine.pause().unwrap();
            tick_until(&mut engine, Duration::from_secs(3), |e| e.status().paused());

            // 2. Arm startup & mute-reply barriers ONLY for the upcoming delayed rawaudio mpv.
            std::fs::write(
                mpv_path.with_extension("ipc-wait-file"),
                ipc_gate.to_str().unwrap(),
            )
            .unwrap();
            std::fs::write(
                mpv_path.with_extension("mute-reply-gate"),
                mute_gate.to_str().unwrap(),
            )
            .unwrap();

            // 3. Enter delayed sync while paused.
            engine
                .set_subtitle_sync(Some(crate::config::SubtitleSyncMode::Delayed), true)
                .unwrap();

            // Wait deterministically until raw mpv is blocked before IPC bind (`StartingPlayer`).
            let deadline = Instant::now() + Duration::from_secs(8);
            while !ipc_started.exists() && Instant::now() < deadline {
                engine.tick().unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                ipc_started.exists(),
                "raw mpv must hit startup barrier (start_muted={start_muted})"
            );
            let ingest_id = engine.playback.synced_audio_state().unwrap().feed.ingest_id;

            // 4. Toggle mute while StartingPlayer is in progress, then release IPC barrier.
            engine.mute().unwrap();
            assert_eq!(engine.status().muted, expected_muted);
            std::fs::write(&ipc_gate, "1").unwrap();

            // Wait deterministically until BOTH `set_property mute` is queued (waiting on ACK)
            // AND `file-loaded` (`Event::Loaded`) has already been processed by Engine!
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                engine.tick().unwrap();
                if mute_waiting.exists()
                    && engine
                        .playback
                        .timeshift
                        .as_ref()
                        .is_some_and(|ts| ts.is_paused_loaded_for_test())
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                mute_waiting.exists(),
                "mpv must be waiting to send set_mute ACK"
            );
            assert!(
                engine
                    .playback
                    .timeshift
                    .as_ref()
                    .is_some_and(|ts| ts.is_paused_loaded_for_test()),
                "file-loaded must have been processed BEFORE set_mute ACK"
            );
            // Zero PCM may be fed before ACK succeeds!
            assert!(
                !first_pcm_muted.exists(),
                "must NOT feed PCM before set_mute ACK"
            );

            // 5. Release mute ACK -> delayed mpv must confirm into Paused with stdin intact!
            std::fs::write(&mute_gate, "1").unwrap();
            tick_until(&mut engine, Duration::from_secs(8), |e| {
                e.status().paused()
                    && e.playback
                        .synced_audio_state()
                        .is_some_and(|s| s.playback_confirmed)
            });
            assert_eq!(engine.status().muted, expected_muted);

            // 6. Unpause -> position advances smoothly on the SAME ingest, zero reconnects!
            engine.pause().unwrap();
            tick_until(&mut engine, Duration::from_secs(8), |e| {
                e.status().playback_state == PlaybackState::Playing
                    && e.playback
                        .synced_audio_state()
                        .is_some_and(|s| s.feed.playback_ms() > 0)
            });
            assert_eq!(
                engine.playback.synced_audio_state().unwrap().feed.ingest_id,
                ingest_id,
                "must stay on single delayed ingest without reconnect"
            );
            assert_eq!(
                hits.load(Ordering::Relaxed),
                1,
                "expected exactly 1 delayed FFmpeg HTTP hit without reconnect (start_muted={start_muted})"
            );
            assert_eq!(
                std::fs::read_to_string(&first_pcm_muted).unwrap(),
                expected_muted.to_string(),
                "first PCM frame must see confirmed mute={expected_muted}"
            );
            engine.stop_playback().unwrap();
        }
    }

    #[test]
    fn delayed_sync_mute_ack_failure_never_feeds_pcm_and_fails_cleanly() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;

        let mp3 = Arc::new(make_test_mp3(8));
        let mp3_s = mp3.clone();
        let server = Server::new(move |_req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.write_all(&mp3_s);
        });

        let dir = tempfile::tempdir().unwrap();
        let mpv_path = fake_mpv(dir.path());
        let ipc_gate = dir.path().join("fail-ipc.gate");
        let ipc_started = mpv_path.with_extension("ipc-started");
        let first_pcm_muted = mpv_path.with_extension("first-pcm-muted");
        std::fs::write(
            mpv_path.with_extension("ipc-wait-file"),
            ipc_gate.to_str().unwrap(),
        )
        .unwrap();
        std::fs::write(mpv_path.with_extension("mute-reply-fail"), "1").unwrap();

        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = mpv_path.to_string_lossy().into_owned();
        config.settings.subtitles.enabled = true;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(4),
            pace_readrate: false,
        });
        engine
            .session
            .subtitles
            .set_synced_worker_factory_for_test(|epoch| {
                sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                ))
            });

        engine.play(&server.url).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        while !ipc_started.exists() && Instant::now() < deadline {
            engine.tick().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ipc_started.exists());

        engine.mute().unwrap();
        std::fs::write(&ipc_gate, "1").unwrap();

        tick_until(&mut engine, Duration::from_secs(8), |e| {
            matches!(e.status().playback_state, PlaybackState::Failed { .. })
        });
        assert!(
            !first_pcm_muted.exists(),
            "failed mute ACK must never feed any PCM to mpv"
        );
    }

    #[test]
    fn delayed_sync_waiting_for_mute_ack_supports_stop_and_times_out_without_pcm() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;

        let mp3 = Arc::new(make_test_mp3(8));
        for stop_early in [true, false] {
            let mp3_s = mp3.clone();
            let server = Server::new(move |_req, stream| {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.write_all(&mp3_s);
            });

            let dir = tempfile::tempdir().unwrap();
            let mpv_path = fake_mpv(dir.path());
            let ipc_gate = dir.path().join("ipc.gate");
            let never_gate = dir.path().join("never-mute-ack.gate");
            let ipc_started = mpv_path.with_extension("ipc-started");
            let mute_waiting = mpv_path.with_extension("mute-reply-waiting");
            let first_pcm_muted = mpv_path.with_extension("first-pcm-muted");
            std::fs::write(
                mpv_path.with_extension("ipc-wait-file"),
                ipc_gate.to_str().unwrap(),
            )
            .unwrap();
            std::fs::write(
                mpv_path.with_extension("mute-reply-gate"),
                never_gate.to_str().unwrap(),
            )
            .unwrap();

            let mut config = crate::test_support::config(dir.path());
            config.settings.mpv = mpv_path.to_string_lossy().into_owned();
            config.settings.subtitles.enabled = true;
            config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;

            let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
            engine.enable_background_media().unwrap();
            engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
                delay_frames: timeshift::secs_to_frames(1),
                pause_buffer_frames: timeshift::secs_to_frames(4),
                pace_readrate: false,
            });
            engine
                .session
                .subtitles
                .set_synced_worker_factory_for_test(|epoch| {
                    sh_worker(&format!(
                        "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                    ))
                });

            engine.play(&server.url).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ipc_started.exists() && Instant::now() < deadline {
                engine.tick().unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(ipc_started.exists());

            engine.mute().unwrap();
            std::fs::write(&ipc_gate, "1").unwrap();

            let deadline = Instant::now() + Duration::from_secs(10);
            while !mute_waiting.exists() && Instant::now() < deadline {
                engine.tick().unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(mute_waiting.exists());

            if stop_early {
                let t0 = Instant::now();
                engine.stop_playback().unwrap();
                tick_until(&mut engine, Duration::from_secs(3), |e| {
                    e.playback.retiring.is_empty()
                });
                assert!(t0.elapsed() < Duration::from_secs(3));
                assert_eq!(engine.status().playback_state, PlaybackState::Idle);
            } else {
                // Tighten timeout only after mute ACK wait starts so slow FFmpeg
                // startup under parallel test load never trips Connecting first.
                engine.session.config.settings.playback_timeout_secs = 1;
                tick_until(&mut engine, Duration::from_secs(5), |e| {
                    matches!(e.status().playback_state, PlaybackState::Failed { .. })
                });
            }
            assert!(
                !first_pcm_muted.exists(),
                "unacknowledged mute must never feed PCM (stop_early={stop_early})"
            );
        }
    }

    #[test]
    fn delayed_sync_keeps_single_asr_worker_across_confirm_wait_and_overflow_swap() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mp3 = Arc::new(make_test_mp3(16));
        let release_burst = Arc::new(AtomicBool::new(false));
        let mp3_s = mp3.clone();
        let release_s = release_burst.clone();
        let server = Server::new(move |_req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            let split = mp3_s.len() / 5;
            if stream.write_all(&mp3_s[..split]).is_err() {
                return;
            }
            let _ = stream.flush();
            while !release_s.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(15));
            }
            for chunk in mp3_s[split..].chunks(4096) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(5));
            }
            for _ in 0..200 {
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mpv_path = fake_mpv(dir.path());
        // Delay mpv's `playback-restart` by 350ms to exercise `ConfirmingPlayer`.
        std::fs::write(mpv_path.with_extension("rawaudio-delay-ms"), "350").unwrap();

        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = mpv_path.to_string_lossy().into_owned();
        config.settings.subtitles.enabled = true;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;
        config.settings.subtitles.sync_delay_secs = 4;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(2),
            pace_readrate: false,
        });

        let spawns = Arc::new(AtomicUsize::new(0));
        let spawns_f = spawns.clone();
        engine
            .session
            .subtitles
            .set_synced_worker_factory_for_test(move |epoch| {
                spawns_f.fetch_add(1, Ordering::Relaxed);
                sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; \
                     printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"segment\",\"start_ms\":0,\"end_ms\":800,\"lag_ms\":0,\"text\":\"Warmed caption\"}}\\n'; \
                     printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"segment\",\"start_ms\":13000,\"end_ms\":20000,\"lag_ms\":0,\"text\":\"Post-overflow caption\"}}\\n'; \
                     cat >/dev/null"
                ))
            });

        engine.play(&server.url).unwrap();

        // Wait until mpv has been spawned and is waiting in ConfirmingPlayer (before playback-restart).
        let mut saw_unconfirmed_with_player = false;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            engine.tick().unwrap();
            if engine.playback.player.is_some()
                && engine
                    .playback
                    .synced_audio_state()
                    .is_some_and(|s| !s.playback_confirmed)
            {
                saw_unconfirmed_with_player = true;
                assert!(
                    engine.subtitles().history.is_empty(),
                    "captions must NOT publish before mpv confirms playback-restart"
                );
            }
            if engine.status().playback_state == PlaybackState::Playing
                && engine
                    .subtitles()
                    .history
                    .iter()
                    .any(|s| s.text == "Warmed caption")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            saw_unconfirmed_with_player,
            "test must observe ConfirmingPlayer before playback-restart"
        );
        assert_eq!(
            spawns.load(Ordering::Relaxed),
            1,
            "ASR worker must NOT restart during playback-restart confirmation wait"
        );

        // Now pause, overflow, and resume (another 350ms ConfirmingPlayer swap): still 1 spawn!
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(3), |e| e.status().paused());
        release_burst.store(true, Ordering::Release);
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.playback
                .synced_audio_state()
                .is_some_and(|s| s.overflow_notice)
        });
        engine.pause().unwrap();
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.subtitles()
                    .history
                    .iter()
                    .any(|s| s.text == "Post-overflow caption")
        });
        assert_eq!(
            spawns.load(Ordering::Relaxed),
            1,
            "ASR worker must NOT restart across pause-overflow mpv swap"
        );
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_reconnect_from_icy_to_non_icy_clears_stale_title() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mp3_short = Arc::new(make_test_mp3(3));
        let mp3_long = Arc::new(make_test_mp3(8));
        let hits = Arc::new(AtomicUsize::new(0));
        let close_first = Arc::new(AtomicBool::new(false));
        let hits_s = hits.clone();
        let close_s = close_first.clone();
        let short_s = mp3_short.clone();
        let long_s = mp3_long.clone();
        let server = Server::new(move |_req, stream| {
            let n = hits_s.fetch_add(1, Ordering::Relaxed);
            if n == 0 {
                // Connection 1: ICY stream with title; hold open until test observes title.
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nicy-metaint: 1024\r\nConnection: close\r\n\r\n",
                );
                for (idx, chunk) in short_s.chunks(1024).enumerate() {
                    if chunk.len() < 1024 {
                        break;
                    }
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    if idx == 0 {
                        let meta = b"StreamTitle='Old ICY Track';";
                        let blocks = meta.len().div_ceil(16);
                        let mut packet = vec![0u8; 1 + blocks * 16];
                        packet[0] = blocks as u8;
                        packet[1..1 + meta.len()].copy_from_slice(meta);
                        if stream.write_all(&packet).is_err() {
                            break;
                        }
                    } else if stream.write_all(&[0]).is_err() {
                        break;
                    }
                }
                let _ = stream.flush();
                while !close_s.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(15));
                }
            } else {
                // Connection 2: plain non-ICY stream (no StreamTitle).
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
                );
                for chunk in long_s.chunks(1024) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = fake_mpv(dir.path()).to_string_lossy().into_owned();
        config.settings.subtitles.enabled = true;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(4),
            pace_readrate: false,
        });
        engine
            .session
            .subtitles
            .set_synced_worker_factory_for_test(|epoch| {
                sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                ))
            });

        engine.play(&server.url).unwrap();
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.status().title == "Old ICY Track"
        });
        let first_ingest = engine.playback.synced_audio_state().unwrap().feed.ingest_id;
        close_first.store(true, Ordering::Release);

        // Wait for EOF -> Reconnecting -> new ingest on Connection 2 (non-ICY).
        tick_until(&mut engine, Duration::from_secs(10), |e| {
            e.status().playback_state == PlaybackState::Playing
                && e.playback
                    .synced_audio_state()
                    .is_some_and(|s| s.feed.ingest_id > first_ingest)
        });
        assert!(
            engine.status().title.is_empty(),
            "reconnecting from ICY to non-ICY must clear stale title, got {:?}",
            engine.status().title
        );
        engine.stop_playback().unwrap();
    }

    #[test]
    fn delayed_sync_runtime_delay_change_keeps_active_delay_until_reconnect() {
        use crate::test_support::{Server, fake_mpv};
        use std::io::Write;

        let mp3 = Arc::new(make_test_mp3(12));
        let mp3_s = mp3.clone();
        let server = Server::new(move |_req, stream| {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n",
            );
            for chunk in mp3_s.chunks(1024) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.mpv = fake_mpv(dir.path()).to_string_lossy().into_owned();
        config.settings.subtitles.enabled = true;
        config.settings.subtitles.sync = crate::config::SubtitleSyncMode::Delayed;
        config.settings.subtitles.sync_delay_secs = 8;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        engine.playback.timeshift_tuning_override = Some(timeshift::TimeshiftTuning {
            delay_frames: timeshift::secs_to_frames(1),
            pause_buffer_frames: timeshift::secs_to_frames(4),
            pace_readrate: false,
        });
        engine
            .session
            .subtitles
            .set_synced_worker_factory_for_test(|epoch| {
                sh_worker(&format!(
                    "printf '{{\"v\":1,\"epoch\":{epoch},\"type\":\"ready\"}}\\n'; cat >/dev/null"
                ))
            });

        engine.play(&server.url).unwrap();
        tick_until(&mut engine, Duration::from_secs(8), |e| {
            e.status().playback_state == PlaybackState::Playing
        });

        // Increasing delay while already playing preserves active delay (8s) and reports pending.
        engine.set_subtitle_sync_delay(16).unwrap();
        assert_eq!(engine.config().settings.subtitles.sync_delay_secs, 16);
        assert_eq!(
            engine
                .playback
                .synced_audio_state()
                .unwrap()
                .feed
                .delay_secs,
            8
        );
        assert_eq!(
            engine.status().message,
            crate::t!("subtitle_sync_delay_pending", "delay" => 16, "active" => 8)
        );
        engine.stop_playback().unwrap();
    }
}
