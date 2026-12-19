use super::status::{PlaybackTarget, SourceKind};
use super::*;
use crate::podcast::direct::Playlist;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SleepTimer {
    #[default]
    Off,
    EndOfEpisode,
    Deadline(Instant),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum EpisodeSeek {
    #[default]
    Idle,
    AwaitingResume,
    ResumeBlocked,
    Resuming(u64),
    Seeking(u64),
}
impl EpisodeSeek {
    pub(super) fn from_position(position: u64) -> Self {
        if position > 0 {
            Self::AwaitingResume
        } else {
            Self::Idle
        }
    }
    fn resuming(self) -> bool {
        matches!(
            self,
            Self::AwaitingResume | Self::ResumeBlocked | Self::Resuming(_)
        )
    }
    fn sent(&mut self, id: u64) {
        *self = if self.resuming() {
            Self::Resuming(id)
        } else {
            Self::Seeking(id)
        };
    }
    fn request(self) -> Option<u64> {
        match self {
            Self::Resuming(id) | Self::Seeking(id) => Some(id),
            _ => None,
        }
    }
    /// Only the latest seek can release a player initially paused for resume.
    fn reply(&mut self, id: u64, ok: bool) -> Option<bool> {
        if self.request() != Some(id) {
            return None;
        }
        let resume = self.resuming();
        *self = if resume && !ok {
            Self::ResumeBlocked
        } else {
            Self::Idle
        };
        Some(resume && ok)
    }
}

pub(super) struct PlaybackController {
    pub(super) resolving_url: Option<Background<ResolvedUrl>>,
    pub(super) direct_episode: Option<(Arc<Playlist>, usize)>,
    pub(super) sleep: SleepTimer,
    pub(super) show_settings: crate::podcast::ShowSettings,
    pub(super) episode: Option<crate::podcast::Episode>,
    pub(super) progress: std::collections::HashMap<String, crate::podcast::Episode>,
    pub(super) seek: EpisodeSeek,
    pub(super) loaded: bool,
    pub(super) last_save: Instant,
    pub(super) queue_mode: bool,
    pub(super) auto_next: bool,
    pub(super) queue_completions: super::queue::Completions,
    pub(super) generation: u64,
    pub(super) refresh_task: Option<(u64, String, Background<Option<Station>>)>,
    pub(super) click_task: Option<Background<()>>,
    pub(super) player: Option<Player>,
    pub(super) player_start: Option<(u64, u8, Background<Player>)>,
    pub(super) retiring: Vec<Background<()>>,
    pub(super) url: String,
    pub(super) candidates: VecDeque<String>,
    pub(super) tried: Vec<String>,
    pub(super) refreshed: bool,
    pub(super) confirmed: bool,
    pub(super) session_started: bool,
    pub(super) source_kind: SourceKind,
    pub(super) local_recording_id: Option<String>,
    pub(super) local_recording_lock: Option<crate::recorder::RecordingLock>,
    pub(super) reconnect_attempts: usize,
    pub(super) reconnect_due: Option<Instant>,
    pub(super) reconnect_window: VecDeque<Instant>,
    pub(super) started: Instant,
    pub(super) random_filter: Option<Filter>,
    pub(super) random_tried: Vec<String>,
    pub(super) failure: Option<DomainError>,
}

type ResolvedUrl = (String, Option<Playlist>);

impl Default for PlaybackController {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            resolving_url: None,
            direct_episode: None,
            sleep: SleepTimer::Off,
            show_settings: Default::default(),
            episode: None,
            progress: Default::default(),
            seek: EpisodeSeek::Idle,
            loaded: false,
            last_save: now,
            queue_mode: false,
            auto_next: false,
            queue_completions: Default::default(),
            generation: 0,
            refresh_task: None,
            click_task: None,
            player: None,
            player_start: None,
            retiring: vec![],
            url: String::new(),
            candidates: VecDeque::new(),
            tried: vec![],
            refreshed: false,
            confirmed: false,
            session_started: false,
            source_kind: SourceKind::Catalog,
            local_recording_id: None,
            local_recording_lock: None,
            reconnect_attempts: 0,
            reconnect_due: None,
            reconnect_window: VecDeque::new(),
            started: now,
            random_filter: None,
            random_tried: vec![],
            failure: None,
        }
    }
}

impl PlaybackController {
    pub(super) fn target(&self) -> PlaybackTarget<'_> {
        PlaybackTarget {
            generation: self.generation,
            url: &self.url,
            source_kind: self.source_kind,
        }
    }

    pub(super) fn set_sleep(&mut self, session: &mut Session, value: &str) -> Result<()> {
        if value == "off" {
            self.sleep = SleepTimer::Off;
            session.status.sleep_remaining = None;
            return Ok(());
        }
        if self.episode.is_none() {
            bail!(crate::t!("podcast_current_required"));
        }
        if value == "end" {
            self.sleep = SleepTimer::EndOfEpisode;
            session.status.sleep_remaining = Some(u64::MAX);
            return Ok(());
        }
        let minutes: u64 = value
            .strip_prefix('+')
            .unwrap_or(value)
            .parse()
            .map_err(|_| crate::podcast::error(crate::t!("podcast_invalid_time")))?;
        if !(1..=1440).contains(&minutes) {
            bail!(crate::t!("podcast_invalid_time"));
        }
        let now = Instant::now();
        let base = match self.sleep {
            SleepTimer::Deadline(at) if value.starts_with('+') => at.max(now),
            _ => now,
        };
        self.sleep = SleepTimer::Deadline(base + Duration::from_secs(minutes * 60));
        self.sleep_tick(session, now)
    }
    pub(super) fn sleep_tick(&mut self, session: &mut Session, now: Instant) -> Result<()> {
        if let SleepTimer::Deadline(deadline) = self.sleep {
            if now >= deadline {
                self.sleep = SleepTimer::Off;
                session.status.sleep_remaining = None;
                self.auto_next = false;
                if let Some(player) = &mut self.player {
                    player.request(serde_json::json!(["set_property", "pause", true]))?;
                }
                self.save_episode(session, false)?;
            } else {
                let remaining = deadline - now;
                session.status.sleep_remaining =
                    Some(remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0));
            }
        }
        Ok(())
    }
    fn finish_episode(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
    ) -> Result<()> {
        self.save_episode(session, true)?;
        let id = self.episode.as_ref().unwrap().id.clone();
        let advance = self.queue_mode && self.auto_next && self.sleep != SleepTimer::EndOfEpisode;
        let queue_mode = self.queue_mode;
        self.episode = None;
        self.stop_playback(session, recording)?;
        session.status.message = crate::t!("podcast_finished").into();
        if queue_mode {
            self.queue_completions.push(id, self.generation, advance);
        }
        Ok(())
    }
    pub(super) fn play_episode(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        id: &str,
        from_start: bool,
        speed: Option<f64>,
    ) -> Result<()> {
        let resolved = session.store.podcast_episode_id(id)?;
        let id = resolved.as_str();
        let mut e = session.store.podcast_episode(id)?;
        if let Some(p) = self
            .episode
            .as_ref()
            .filter(|p| p.id == id)
            .or_else(|| self.progress.get(id))
            // A feed refresh can clear completion while preserving position.
            // Cached progress belongs to the media metadata it was saved with.
            .filter(|p| p.media() == e.media())
        {
            e.position_ms = p.position_ms;
            e.observed_duration_ms = p.observed_duration_ms;
            e.completed = p.completed;
        }
        let settings = session.store.podcast_settings(&e.feed_id)?;
        let speed =
            crate::podcast::valid_speed(speed.or(settings.speed).unwrap_or(session.podcast_speed))?;
        let feed = session.store.podcast_feed(&e.feed_id)?;
        let input = session
            .store
            .podcast_download(id)?
            .and_then(|d| d.offline_path(&e).map(str::to_owned))
            .unwrap_or_else(|| e.url.clone());
        if from_start || e.completed {
            e.position_ms = 0;
            e.completed = false;
        }
        if !from_start && e.position_ms == 0 {
            e.position_ms = u64::from(settings.skip_intro) * 1000;
        }
        let station = Station {
            stationuuid: e.id.clone(),
            name: format!("{} — {}", feed.title, e.title),
            favicon: feed.image,
            custom: true,
            ..Default::default()
        };
        self.random_filter = None;
        self.random_tried.clear();
        self.play_source(
            session,
            recording,
            station,
            vec![input],
            SourceKind::Episode,
        )?;
        self.apply_show_settings(session, settings);
        session.status.podcast_auto_next = session.podcast_auto_next;
        self.seek = EpisodeSeek::from_position(e.position_ms);
        session.status.episode = Some(e.clone());
        session.status.speed = speed;
        self.episode = Some(e);
        self.auto_next = session.podcast_auto_next;
        Ok(())
    }
    fn apply_show_settings(
        &mut self,
        session: &mut Session,
        settings: crate::podcast::ShowSettings,
    ) {
        session.status.skip_back = settings.skip_back.unwrap_or(15);
        session.status.skip_forward = settings.skip_forward.unwrap_or(15);
        self.show_settings = settings;
    }

    pub(super) fn save_episode(&mut self, session: &mut Session, completed: bool) -> Result<()> {
        if let Some(e) = self.episode.as_mut() {
            e.completed |= completed;
            self.progress.insert(e.id.clone(), e.clone());
            session.save_preference(
                &format!("podcast_progress:{}", e.id),
                &serde_json::to_string(&e.progress())?,
            )?;
            session.status.episode = Some(e.clone());
            self.last_save = Instant::now();
        }
        Ok(())
    }
    pub(super) fn seek_relative(&mut self, session: &mut Session, seconds: f64) -> Result<()> {
        if !session.status.seekable || !self.loaded {
            bail!(crate::podcast::error(crate::t!("podcast_no_seek")));
        }
        self.seek.sent(
            self.player
                .as_mut()
                .context(DomainError::new(ErrorCode::NotPlaying))?
                .request(serde_json::json!(["seek", seconds, "relative+exact"]))?,
        );
        Ok(())
    }
    pub(super) fn seek_episode(&mut self, session: &mut Session, pos: u64) -> Result<()> {
        if !session.status.seekable || !self.loaded {
            bail!(crate::podcast::error(crate::t!("podcast_no_seek")));
        }
        let player = self
            .player
            .as_mut()
            .context(DomainError::new(ErrorCode::NotPlaying))?;
        self.seek.sent(player.request(serde_json::json!([
            "seek",
            pos as f64 / 1000.,
            "absolute+exact"
        ]))?);
        Ok(())
    }
    pub(super) fn play(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        target: &str,
    ) -> Result<()> {
        self.random_filter = None;
        self.random_tried.clear();
        if uuid::Uuid::parse_str(target).is_ok() {
            return self.play_station(session, recording, session.store.station(target)?);
        }
        crate::config::validate_url(target)?;
        let url = reqwest::Url::parse(target)?;
        let station = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: crate::clean_text(&format!("{}{}", url.host_str().unwrap_or(""), url.path()))
                .chars()
                .take(60)
                .collect(),
            url: target.into(),
            custom: true,
            active: true,
            ..Station::default()
        };
        self.play_source(
            session,
            recording,
            station,
            vec![target.into()],
            SourceKind::Ephemeral,
        )
    }

    pub(super) fn play_direct_episode(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        playlist: Arc<Playlist>,
        index: usize,
    ) -> Result<()> {
        let track = playlist
            .tracks
            .get(index)
            .context(DomainError::new(ErrorCode::NoStream))?;
        let station = Station {
            name: crate::clean_text(&playlist.display_title(track)),
            url: track.url.clone(),
            custom: true,
            active: true,
            ..Default::default()
        };
        self.random_filter = None;
        self.random_tried.clear();
        self.play_source(
            session,
            recording,
            station,
            vec![track.url.clone()],
            SourceKind::DirectPodcast,
        )?;
        self.direct_episode = Some((playlist, index));
        self.apply_show_settings(session, Default::default());
        Ok(())
    }

    /// TUI-only opt-in restoration; CLI media commands remain explicit.
    pub(super) fn resume_last_station(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
    ) -> Result<()> {
        if session.config.settings.resume == crate::config::ResumeMode::Playback
            && session.store.meta("pref_last_media")?.as_deref() == Some("episode")
            && let Some(id) = session.store.meta("pref_last_episode")?
        {
            return self.play_episode(session, recording, &id, false, None);
        }
        if session.config.settings.resume == crate::config::ResumeMode::Playback
            && let Some(uuid) = session.store.meta("pref_last_station")?
            && let Ok(station) = session.store.station(&uuid)
            && !station
                .stream_candidates(&session.store.backups(&uuid)?)
                .is_empty()
        {
            self.play(session, recording, &uuid)?;
        }
        Ok(())
    }

    pub(super) fn play_station(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        station: Station,
    ) -> Result<()> {
        let candidates = station.stream_candidates(&session.store.backups(&station.stationuuid)?);
        self.play_source(session, recording, station, candidates, SourceKind::Catalog)
    }

    pub(super) fn play_recording(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        id: &str,
    ) -> Result<()> {
        let rec_lock =
            crate::recorder::RecordingLock::try_acquire_shared(&session.config.runtime_dir, id)?
                .ok_or_else(|| DomainError::new(ErrorCode::RecordingInUse))?;
        let record = session.store.recording(id)?;
        if matches!(record.status.as_str(), "recording" | "finalizing") || record.recovery_pending {
            bail!(DomainError::new(ErrorCode::RecordingInUse));
        }
        let path = std::fs::canonicalize(&record.path)?;
        let station = Station {
            stationuuid: record.stationuuid,
            name: crate::t!("playback_local_name", "name" => record.station_name),
            custom: true,
            ..Station::default()
        };
        self.random_filter = None;
        self.play_source(
            session,
            recording,
            station,
            vec![path.to_string_lossy().into_owned()],
            SourceKind::Local,
        )?;
        self.local_recording_id = Some(id.into());
        self.local_recording_lock = Some(rec_lock);
        Ok(())
    }

    pub(super) fn play_source(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        station: Station,
        candidates: Vec<String>,
        source_kind: SourceKind,
    ) -> Result<()> {
        self.save_episode(session, false)?;
        self.episode = None;
        self.seek = EpisodeSeek::Idle;
        self.loaded = false;
        self.queue_mode = false;
        session.status.episode = None;
        session.status.seekable = false;
        session.status.speed = 1.;
        self.generation = self.generation.wrapping_add(1);
        session.subtitles.clear();
        self.refresh_task = None;
        recording.stop_recording(session, None)?;
        self.retire_player(session);
        self.tried.clear();
        self.candidates.clear();
        self.refreshed = false;
        self.confirmed = false;
        self.session_started = false;
        self.source_kind = source_kind;
        self.resolving_url = None;
        self.direct_episode = None;
        self.local_recording_id = None;
        self.local_recording_lock = None;
        self.reconnect_attempts = 0;
        self.reconnect_window.clear();
        self.reconnect_due = None;
        recording.clear_finished(session);
        session.playback_failed = false;
        self.failure = None;
        session.status.title.clear();
        session.status.muted = false;
        session.status.playback_state = PlaybackState::Idle;
        session.status.station = Some(station.clone());
        self.candidates.extend(candidates);
        self.start_candidate(session)
    }

    fn start_candidate(&mut self, session: &mut Session) -> Result<()> {
        self.reconnect_due = None;
        self.reconnect_attempts = 0;
        self.url = self
            .candidates
            .pop_front()
            .context(DomainError::new(ErrorCode::NoStream))?;
        session.status.source_url = self.url.clone();
        self.tried.push(self.url.clone());
        self.start_url(session)
    }

    fn start_url(&mut self, session: &mut Session) -> Result<()> {
        self.loaded = false;
        self.seek = EpisodeSeek::from_position(self.episode.as_ref().map_or(0, |e| e.position_ms));
        let episode = matches!(
            self.source_kind,
            SourceKind::Episode | SourceKind::DirectPodcast
        );
        session.artwork.cancel();
        let artwork_done = session.artwork.completion();
        session.config.settings.volume = session.status.volume;
        let stationuuid = session
            .status
            .station
            .as_ref()
            .map(|station| station.stationuuid.clone())
            .unwrap_or_default();
        if session.background_media {
            let local = self.source_kind == SourceKind::Local;
            let config = session.config.clone();
            let url = self.url.clone();
            self.player_start = Some((
                self.generation,
                session.status.volume,
                Background::start("radio-player-start", move |cancel| {
                    super::artwork::wait_for_handoff(
                        artwork_done.as_deref(),
                        super::artwork::handoff_deadline(&config),
                        &cancel,
                    )?;
                    if episode {
                        Player::start_episode(&config, &url, &cancel)
                    } else if local {
                        Player::start_local(&config, std::path::Path::new(&url), &cancel)
                    } else {
                        Player::start_station(&config, &url, &stationuuid, &cancel)
                    }
                })?,
            ));
        } else {
            self.player = Some(if episode {
                Player::start_episode(&session.config, &self.url, &session.stop)?
            } else if self.source_kind == SourceKind::Local {
                Player::start_local(
                    &session.config,
                    std::path::Path::new(&self.url),
                    &session.stop,
                )?
            } else {
                Player::start_station(&session.config, &self.url, &stationuuid, &session.stop)?
            });
        }
        session.status.muted = false;
        self.started = Instant::now();
        self.confirmed = false;
        session.status.message = crate::t!("playback_connecting").into();
        session.status.playback_state = if self.reconnect_attempts > 0 {
            PlaybackState::Reconnecting {
                attempt: self.reconnect_attempts,
            }
        } else {
            PlaybackState::Connecting
        };
        Ok(())
    }

    pub(super) fn stream_failed(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        reason: &str,
    ) -> Result<()> {
        self.save_episode(session, false)?;
        // Three bounded attempts span a ten-second outage even when the
        // unavailable source rejects each connection immediately.
        const BACKOFF: [u64; 3] = [1, 3, 7];
        let now = Instant::now();
        while self
            .reconnect_window
            .front()
            .is_some_and(|time| now.saturating_duration_since(*time) >= Duration::from_secs(60))
        {
            self.reconnect_window.pop_front();
        }
        // Successful restarts renew the outage budget, but a flapping stream
        // cannot restart indefinitely (at most six retries per minute).
        if self.session_started
            && self.reconnect_attempts < BACKOFF.len()
            && self.reconnect_window.len() < 6
        {
            self.reconnect_window.push_back(now);
            let delay = BACKOFF[self.reconnect_attempts];
            self.reconnect_attempts += 1;
            self.retire_player(session);
            session.status.playback_state = PlaybackState::Reconnecting {
                attempt: self.reconnect_attempts,
            };
            self.reconnect_due = Some(Instant::now() + Duration::from_secs(delay));
            session.status.message = crate::t!("playback_reconnecting", "attempt" => self.reconnect_attempts,
                "total" => BACKOFF.len(), "delay" => delay, "reason" => reason);
            return Ok(());
        }
        self.fail(session, recording, reason)
    }

    pub(super) fn random(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        filter: Filter,
    ) -> Result<()> {
        self.random_tried = session
            .status
            .station
            .as_ref()
            .map(|s| vec![s.stationuuid.clone()])
            .unwrap_or_default();
        self.random_filter = Some(filter);
        self.pick_random(session, recording)
    }

    pub(super) fn pick_random(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
    ) -> Result<()> {
        let filter = self
            .random_filter
            .as_ref()
            .context(DomainError::new(ErrorCode::RandomDisabled))?;
        let station = session
            .store
            .random(filter, &self.random_tried)?
            .context(DomainError::new(ErrorCode::NoMatchingStation))?;
        self.random_tried.push(station.stationuuid.clone());
        self.play_station(session, recording, station)
    }

    pub(super) fn fail(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        reason: &str,
    ) -> Result<()> {
        self.retire_player(session);
        session.status.muted = false;
        session.status.playback_state = PlaybackState::Idle;
        recording.stop_recording(session, Some(reason))?;
        let station = session
            .status
            .station
            .clone()
            .context(DomainError::new(ErrorCode::NotPlaying))?;
        if !self.candidates.is_empty() {
            return self.start_candidate(session);
        }
        if !self.refreshed && !station.custom {
            self.refreshed = true;
            let mut config = session.config.clone();
            config.settings.request_timeout_secs = config.settings.request_timeout_secs.min(3);
            let uuid = station.stationuuid.clone();
            let task = Background::start("radio-refresh", move |cancel| {
                Directory::new(&config, cancel)?.refresh(&uuid)
            })?;
            self.refresh_task = Some((self.generation, reason.into(), task));
            session.status.message = crate::t!("playback_refreshing").into();
            return Ok(());
        }
        self.exhausted(session, recording, reason)
    }

    fn player_failed(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        error: anyhow::Error,
    ) -> Result<()> {
        // Local player and device failures cannot be repaired by changing
        // stations, retrying streams, or refreshing the network directory.
        let reason = format!("{error:#}");
        self.failure = error.downcast_ref::<DomainError>().cloned();
        self.refresh_task = None;
        self.candidates.clear();
        self.random_filter = None;
        self.retire_player(session);
        recording.stop_recording(session, Some(&reason))?;
        self.exhausted(session, recording, &reason)
    }

    pub(super) fn exhausted(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
        reason: &str,
    ) -> Result<()> {
        if self.random_filter.is_some()
            && self.random_tried.len() < 6
            && self.pick_random(session, recording).is_ok()
        {
            return Ok(());
        }
        self.reconnect_due = None;
        self.reconnect_attempts = 0;
        self.reconnect_window.clear();
        session.status.muted = false;
        session.playback_failed = true;
        session.status.playback_state = PlaybackState::Failed {
            reason: reason.into(),
        };
        session.status.message = crate::t!("playback_failed", "reason" => reason);
        Ok(())
    }

    pub(super) fn tick(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
    ) -> Result<()> {
        if self.reconnect_due.is_some_and(|due| Instant::now() >= due) {
            self.reconnect_due = None;
            if let Err(error) = self.start_url(session) {
                self.player_failed(session, recording, error)?;
            }
        }
        if let Some(player) = self.player.as_mut() {
            let events = player.poll();
            match events {
                Ok(events) => {
                    for event in events {
                        match event {
                            Event::Failed(error) => {
                                self.player_failed(session, recording, error.into())?;
                                break;
                            }
                            Event::Loaded
                                if self.episode.is_some() || self.direct_episode.is_some() =>
                            {
                                self.loaded = true;
                                if let Some(p) = self.player.as_mut() {
                                    p.request(serde_json::json!([
                                        "set_property",
                                        "speed",
                                        session.status.speed
                                    ]))?;
                                }
                                if !self.seek.resuming() {
                                    self.player.as_mut().unwrap().command(serde_json::json!([
                                        "set_property",
                                        "pause",
                                        false
                                    ]))?;
                                }
                            }
                            Event::Seekable(can)
                                if self.episode.is_some() || self.direct_episode.is_some() =>
                            {
                                session.status.seekable = can;
                            }
                            Event::Position(pos) if self.episode.is_some() => {
                                if !self.seek.resuming()
                                    && let Some(pos) = pos
                                {
                                    let previous = self.episode.as_ref().unwrap().position_ms;
                                    let advancing = session.status.playback_state
                                        == PlaybackState::Playing
                                        && self.seek.request().is_none()
                                        && pos > previous
                                        && pos - previous < 5000;
                                    self.episode.as_mut().unwrap().position_ms = pos;
                                    let duration = self
                                        .episode
                                        .as_ref()
                                        .unwrap()
                                        .observed_duration_ms
                                        .or(self.episode.as_ref().unwrap().duration_ms);
                                    if advancing
                                        && !self.episode.as_ref().unwrap().completed
                                        && duration.is_some_and(|d| {
                                            d > 0
                                                && d.saturating_sub(pos)
                                                    <= u64::from(
                                                        self.show_settings.completion_seconds,
                                                    ) * 1000
                                        })
                                        && self.show_settings.completion_seconds > 0
                                    {
                                        self.save_episode(session, true)?;
                                    }
                                    if advancing
                                        && self.show_settings.skip_outro > 0
                                        && duration.is_some_and(|d| {
                                            d > u64::from(self.show_settings.skip_outro) * 1000
                                                && pos
                                                    >= d - u64::from(self.show_settings.skip_outro)
                                                        * 1000
                                        })
                                    {
                                        self.finish_episode(session, recording)?;
                                        break;
                                    }
                                    session.status.episode = self.episode.clone();
                                }
                            }
                            Event::Duration(d) if self.episode.is_some() => {
                                if let Some(d) = d {
                                    self.episode.as_mut().unwrap().observed_duration_ms = Some(d);
                                    session.status.episode = self.episode.clone();
                                }
                            }
                            Event::Reply(id, ok) => {
                                if let Some(unpause) = self.seek.reply(id, ok) {
                                    if !ok {
                                        session.status.message =
                                            crate::t!("podcast_no_seek").into();
                                    } else if unpause {
                                        self.player.as_mut().unwrap().command(
                                            serde_json::json!(["set_property", "pause", false]),
                                        )?;
                                    }
                                }
                            }
                            Event::Loaded
                            | Event::Position(_)
                            | Event::Duration(_)
                            | Event::Seekable(_) => {}
                            Event::Playing => {
                                if let Some(episode) = &self.episode
                                    && !self.session_started
                                    && !self.seek.resuming()
                                {
                                    session.remember_play(crate::store::Played::Episode(
                                        episode.id.clone(),
                                    ))?;
                                    self.session_started = true;
                                }
                                self.reconnect_attempts = 0;
                                self.reconnect_due = None;
                                // A seek can emit playback-restart while mpv remains
                                // paused. Only the pause property changes that state.
                                if !self.confirmed || !session.status.paused() {
                                    session.status.playback_state = PlaybackState::Playing;
                                    session.status.message = crate::t!("playback_playing").into();
                                }
                                if !self.confirmed {
                                    self.confirmed = true;
                                    if let Some(s) = &session.status.station
                                        && !self.session_started
                                        && matches!(
                                            self.source_kind,
                                            SourceKind::Catalog | SourceKind::Ephemeral
                                        )
                                    {
                                        if self.source_kind != SourceKind::Ephemeral {
                                            session.remember_play(
                                                crate::store::Played::Station(
                                                    s.stationuuid.clone(),
                                                ),
                                            )?;
                                        }
                                        self.session_started = true;
                                        if self.source_kind == SourceKind::Catalog
                                            && !s.custom
                                            && self
                                                .click_task
                                                .as_ref()
                                                .is_none_or(|t| t.poll().is_some())
                                        {
                                            let config = session.config.clone();
                                            let uuid = s.stationuuid.clone();
                                            self.click_task = Some(Background::start(
                                                "radio-click",
                                                move |cancel| {
                                                    Directory::new(&config, cancel)?.click(&uuid)
                                                },
                                            )?);
                                        }
                                    }
                                }
                            }
                            Event::Title(title) => {
                                if session.status.title != title {
                                    session.artwork.cancel();
                                    session.status.title = title;
                                }
                            }
                            Event::Paused(paused) => {
                                if paused && self.session_started {
                                    self.save_episode(session, false)?;
                                }
                                if self.confirmed {
                                    session.status.playback_state = if paused {
                                        PlaybackState::Paused
                                    } else {
                                        PlaybackState::Playing
                                    };
                                }
                            }
                            Event::Muted(muted) => session.status.muted = muted,
                            Event::Volume(volume) => {
                                if volume != session.status.volume {
                                    session.status.volume = volume;
                                    session.save_preference("pref_volume", &volume.to_string())?;
                                }
                            }
                            Event::End(reason) if reason == "redirect" => {}
                            Event::End(reason)
                                if self.source_kind == SourceKind::DirectPodcast
                                    && reason == "eof" =>
                            {
                                if let Some((playlist, index)) = self.direct_episode.take()
                                    && index + 1 < playlist.tracks.len()
                                    && !session.stop.load(Ordering::Relaxed)
                                {
                                    self.play_direct_episode(
                                        session,
                                        recording,
                                        playlist,
                                        index + 1,
                                    )?;
                                } else {
                                    self.stop_playback(session, recording)?;
                                    session.status.message = crate::t!("podcast_finished").into();
                                }
                                break;
                            }
                            Event::End(reason)
                                if self.source_kind == SourceKind::Episode && reason == "eof" =>
                            {
                                self.finish_episode(session, recording)?;
                                break;
                            }
                            Event::End(reason)
                                if self.source_kind == SourceKind::Local && reason == "eof" =>
                            {
                                self.stop_playback(session, recording)?;
                                session.status.message =
                                    crate::t!("playback_local_finished").into();
                                break;
                            }
                            Event::End(reason) if matches!(reason.as_str(), "stop" | "quit") => {
                                self.stop_playback(session, recording)?;
                                session.status.message = crate::t!("playback_stopped").into();
                                break;
                            }
                            Event::End(reason) => {
                                if matches!(reason.as_str(), "eof" | "error") {
                                    self.stream_failed(
                                        session,
                                        recording,
                                        &crate::t!("playback_stream_ended", "reason" => reason),
                                    )?;
                                } else {
                                    self.fail(
                                        session,
                                        recording,
                                        &crate::t!("playback_stream_ended", "reason" => reason),
                                    )?;
                                }
                                break;
                            }
                        }
                    }
                }
                Err(e) => self.stream_failed(session, recording, &e.to_string())?,
            }
            if self.player.is_some()
                && !self.confirmed
                && !(self.loaded && self.seek.resuming())
                && self.started.elapsed()
                    > Duration::from_secs(session.config.settings.playback_timeout_secs)
            {
                self.stream_failed(session, recording, crate::t!("playback_timeout"))?;
            }
        }
        if self.loaded && self.seek == EpisodeSeek::AwaitingResume {
            if session.status.seekable {
                let pos = self.episode.as_ref().unwrap().position_ms;
                self.seek_episode(session, pos)?;
            } else {
                session.status.playback_state = PlaybackState::Paused;
                session.status.message = crate::t!("podcast_no_seek").into();
            }
        }
        if self.episode.is_some()
            && self.session_started
            && self.last_save.elapsed() >= Duration::from_secs(5)
        {
            self.save_episode(session, false)?;
        }
        Ok(())
    }

    pub(super) fn pause(&mut self, session: &mut Session) -> Result<()> {
        if self.seek.resuming() {
            bail!(crate::podcast::error(crate::t!("podcast_no_seek")));
        }
        self.save_episode(session, false)?;
        self.player
            .as_mut()
            .context(DomainError::new(ErrorCode::NotPlaying))?
            .toggle_pause()
    }

    pub(super) fn volume(&mut self, session: &mut Session, delta: i32) -> Result<()> {
        let value = (i32::from(session.status.volume) + delta).clamp(0, 100) as u8;
        if let Some(player) = &mut self.player {
            player.volume(i32::from(value) - i32::from(session.status.volume))?;
        }
        session.status.volume = value;
        session.config.settings.volume = value;
        session.save_preference("pref_volume", &value.to_string())?;
        Ok(())
    }

    fn retire_player(&mut self, session: &mut Session) {
        // Requests and load state belong to this player, including when it
        // retires after failure rather than an explicit stop.
        self.sleep = SleepTimer::Off;
        session.status.sleep_remaining = None;
        self.loaded = false;
        self.seek = EpisodeSeek::Idle;
        self.local_recording_id = None;
        self.local_recording_lock = None;
        session.status.seekable = false;
        session.subtitles.cancel();
        session.artwork.cancel();
        if let Some((_, _, task)) = self.player_start.take() {
            // A completed task may already contain a Player. Drop it away
            // from controls so its child reaping cannot block cancellation.
            task.cancel();
            let lock = session._lock.clone();
            if let Ok(cleanup) = Background::start("radio-player-cancel", move |_| {
                let _lock = lock;
                drop(task);
                Ok(())
            }) {
                self.retiring.push(cleanup);
            }
        }
        if let Some(player) = self.player.take() {
            if session.background_media {
                let lock = session._lock.clone();
                if let Ok(task) = Background::start("radio-player-stop", move |_| {
                    let _lock = lock;
                    drop(player);
                    Ok(())
                }) {
                    self.retiring.push(task);
                }
            } else {
                drop(player);
            }
        }
    }

    pub(super) fn stop_playback(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
    ) -> Result<()> {
        self.resolving_url = None;
        self.direct_episode = None;
        self.save_episode(session, false)?;
        self.reconnect_due = None;
        self.reconnect_attempts = 0;
        self.reconnect_window.clear();
        self.generation = self.generation.wrapping_add(1);
        self.refresh_task = None;
        self.retire_player(session);
        self.session_started = false;
        self.confirmed = false;
        session.status.muted = false;
        session.status.playback_state = PlaybackState::Idle;
        recording.stop_recording(session, None)
    }

    pub(super) fn poll_background(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
    ) -> Result<()> {
        self.retiring.retain(|task| task.poll().is_none());
        if let Some(result) = self.resolving_url.as_ref().and_then(Background::poll) {
            self.resolving_url = None;
            let started = result.and_then(|(url, tracks)| match tracks {
                Some(playlist) => {
                    self.play_direct_episode(session, recording, Arc::new(playlist), 0)
                }
                None => self.play(session, recording, &url),
            });
            if let Err(error) = started {
                self.exhausted(session, recording, &format!("{error:#}"))?;
                return Err(error);
            }
        }
        if let Some(completed) = self.queue_completions.poll(
            &session.config.data_dir.join("radio.db"),
            session._lock.clone(),
            &session.store,
        )? && completed.generation == self.generation
            && completed.advance
            && self.auto_next
            && let Some(next) = completed.next
        {
            self.play_episode(session, recording, &next.id, false, None)?;
            self.queue_mode = true;
            self.auto_next = true;
        }
        if let Some(result) = self
            .player_start
            .as_ref()
            .and_then(|(_, _, task)| task.poll())
        {
            let (generation, initial_volume, _) = self.player_start.take().unwrap();
            if generation == self.generation {
                match result {
                    Ok(mut player) => {
                        // Controls accepted while IPC was starting still apply.
                        let delta = i32::from(session.status.volume) - i32::from(initial_volume);
                        if delta != 0 {
                            player.volume(delta)?;
                        }
                        self.player = Some(player);
                        self.started = Instant::now();
                    }
                    Err(error) => {
                        self.player_failed(session, recording, error)?;
                    }
                }
            }
        }
        if let Some(result) = self
            .refresh_task
            .as_ref()
            .and_then(|(_, _, task)| task.poll())
        {
            let (generation, reason, _) = self.refresh_task.take().unwrap();
            if generation == self.generation {
                if let Ok(Some(station)) = result {
                    session.store.upsert(&station)?;
                    self.candidates.extend(
                        station.stream_candidates(&session.store.backups(&station.stationuuid)?),
                    );
                    self.candidates.retain(|url| !self.tried.contains(url));
                }
                if self.candidates.is_empty() {
                    self.exhausted(session, recording, &reason)?;
                } else {
                    self.start_candidate(session)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod sleep_tests {
    use super::*;
    #[test]
    fn sleep_uses_elapsed_time_and_saves_progress_without_queue_advance() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        let p = crate::podcast::Preview {
            feed: crate::podcast::Feed {
                url: "https://sleep.test/feed".into(),
                ..Default::default()
            },
            episodes: vec![crate::podcast::Episode {
                url: "https://sleep.test/audio".into(),
                ..Default::default()
            }],
        };
        let f = engine.store().podcast_subscribe(&p, &p.feed.url).unwrap();
        let mut e = engine.store().podcast_episodes(&f.id).unwrap().remove(0);
        e.position_ms = 1234;
        engine.playback.episode = Some(e.clone());
        engine.session.status.episode = Some(e.clone());
        engine.playback.auto_next = true;
        engine.playback.set_sleep(&mut engine.session, "1").unwrap();
        assert_eq!(engine.status().sleep_remaining, Some(60));
        let SleepTimer::Deadline(deadline) = engine.playback.sleep else {
            panic!("timer not armed")
        };
        engine
            .playback
            .sleep_tick(&mut engine.session, deadline - Duration::from_secs(10))
            .unwrap();
        assert_eq!(engine.status().sleep_remaining, Some(10));
        engine
            .playback
            .sleep_tick(&mut engine.session, deadline - Duration::from_millis(1))
            .unwrap();
        assert_eq!(engine.status().sleep_remaining, Some(1));
        engine
            .playback
            .sleep_tick(&mut engine.session, deadline)
            .unwrap();
        assert_eq!(engine.status().sleep_remaining, None);
        assert!(!engine.playback.auto_next);
        assert_eq!(
            engine.store().podcast_episode(&e.id).unwrap().position_ms,
            1234
        );
        engine
            .playback
            .set_sleep(&mut engine.session, "end")
            .unwrap();
        assert_eq!(engine.playback.sleep, SleepTimer::EndOfEpisode);
        engine
            .playback
            .set_sleep(&mut engine.session, "off")
            .unwrap();
        assert_eq!(engine.playback.sleep, SleepTimer::Off);
    }
}

#[cfg(test)]
mod seek_tests {
    use super::*;
    #[test]
    fn replacing_a_resume_seek_ignores_the_old_reply() {
        let mut seek = EpisodeSeek::from_position(5000);
        seek.sent(10);
        seek.sent(11);
        assert_eq!(seek.reply(10, true), None);
        assert!(seek.resuming());
        assert_eq!(seek.reply(11, false), Some(false));
        assert_eq!(seek, EpisodeSeek::ResumeBlocked);
        seek.sent(12);
        assert_eq!(seek.reply(12, true), Some(true));
        seek.sent(13);
        assert_eq!(seek.reply(13, true), Some(false));
        assert_eq!(seek, EpisodeSeek::Idle);
    }
}
