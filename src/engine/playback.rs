use super::status::{PlaybackTarget, SourceKind};
use super::timeshift;
use super::*;
use crate::podcast::direct::Playlist;
use std::sync::atomic::{AtomicU64, Ordering};

enum TimeshiftPhase {
    StartingIngest(Background<timeshift::TimeshiftIngest>),
    Connecting,
    Prebuffering,
    StartingPlayer {
        initial_volume: u8,
        initial_muted: bool,
        task: Background<(Player, std::process::ChildStdin)>,
    },
    ConfirmingPlayer,
    Playing,
}

struct PendingMuteSync {
    request_id: u64,
    desired_muted: bool,
    sent_at: Instant,
    stdin: std::process::ChildStdin,
}

pub(super) struct TimeshiftSession {
    ingest_id: u64,
    timeline_epoch: u64,
    tuning: timeshift::TimeshiftTuning,
    delay_secs: u8,
    origin_frame: u64,
    playback_frame: Arc<AtomicU64>,
    ingest: Option<timeshift::TimeshiftIngest>,
    ring: Option<Arc<timeshift::SharedRing>>,
    feeder: Option<timeshift::PlaybackFeeder>,
    pending_mute: Option<PendingMuteSync>,
    paused_loaded: bool,
    phase: TimeshiftPhase,
    initial_muted: bool,
    initial_paused: bool,
    pause_overflowed: bool,
    overflow_resumed_notice: bool,
}

impl TimeshiftSession {
    #[cfg(test)]
    pub(super) fn is_paused_loaded_for_test(&self) -> bool {
        self.paused_loaded
    }

    fn is_pause_overflowed(&self) -> bool {
        self.pause_overflowed
            || self
                .feeder
                .as_ref()
                .is_some_and(timeshift::PlaybackFeeder::is_overflowed)
    }

    fn playback_confirmed(&self) -> bool {
        matches!(self.phase, TimeshiftPhase::Playing) && self.pending_mute.is_none()
    }

    fn buffering_progress(&self) -> Option<(u64, u64)> {
        if self.overflow_resumed_notice
            || (self.pending_mute.is_none()
                && !matches!(
                    self.phase,
                    TimeshiftPhase::StartingIngest(_)
                        | TimeshiftPhase::Connecting
                        | TimeshiftPhase::Prebuffering
                        | TimeshiftPhase::StartingPlayer { .. }
                        | TimeshiftPhase::ConfirmingPlayer
                ))
        {
            return None;
        }
        let written = self.ring.as_ref().map_or(0, |ring| {
            ring.written_frames().saturating_sub(self.origin_frame)
        });
        let done = (written / u64::from(timeshift::PLAYBACK_RATE)).min(u64::from(self.delay_secs));
        Some((done, u64::from(self.delay_secs)))
    }

    fn start_feeder(&mut self, stdin: std::process::ChildStdin, paused: bool) {
        let ring = self.ring.as_ref().unwrap().clone();
        let snap = ring.snapshot();
        if self.overflow_resumed_notice || self.origin_frame < snap.oldest_frame {
            let fresh_origin = timeshift::align_down_decimation(
                snap.written_frames
                    .saturating_sub(self.tuning.delay_frames)
                    .max(snap.oldest_frame),
            );
            self.origin_frame = fresh_origin;
            self.playback_frame.store(fresh_origin, Ordering::Release);
        }
        self.feeder = Some(timeshift::PlaybackFeeder::start(
            ring,
            self.origin_frame,
            stdin,
            paused,
        ));
    }

    fn apply_current_title(&self, session: &mut Session) {
        if let Some(ring) = &self.ring {
            let frame = self
                .playback_frame
                .load(Ordering::Acquire)
                .max(self.origin_frame);
            if let Some(title) = ring.title_at_frame(frame)
                && session.status.title != title
            {
                session.artwork.cancel();
                session.status.title = title;
            }
        }
    }

    fn feed(&self, generation: u64) -> Option<timeshift::SyncedAudioFeed> {
        let ring = self.ring.as_ref()?.clone();
        Some(timeshift::SyncedAudioFeed {
            generation,
            ingest_id: self.ingest_id,
            timeline_epoch: self.timeline_epoch,
            ring,
            playback_frame: self.playback_frame.clone(),
            origin_frame: self.origin_frame,
            delay_secs: self.delay_secs,
        })
    }

    fn cancel_background(&self) {
        if let Some(feeder) = &self.feeder {
            feeder.stop();
        }
        if let Some(ingest) = &self.ingest {
            ingest.cancel();
        }
        match &self.phase {
            TimeshiftPhase::StartingIngest(task) => task.cancel(),
            TimeshiftPhase::StartingPlayer { task, .. } => task.cancel(),
            _ => {}
        }
    }
}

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

/// Bounded settle window after the latest volume `set_property` reply arrives.
/// Protects against delayed intermediate `property-change` events that arrive
/// after a reply (for example `80 -> 50 -> 80` where both replies arrive before
/// the `50` observation) while still converging when mpv coalesces away a
/// net-zero or no-op property change so later external changes are adopted.
const VOLUME_SETTLE_WINDOW: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeSync {
    /// No local request is pending; external mpv observations are authoritative.
    Settled,
    /// At least one `set_property volume` command has not yet received its reply.
    /// `burst` counts commands sent in the current unsettled burst;
    /// `confirmed_during_single` is only set when `burst == 1` and an
    /// observation matching `requested` arrived after this request was sent.
    Pending {
        latest_request: u64,
        burst: usize,
        confirmed_during_single: bool,
    },
    /// The latest reply arrived. Ignore conflicting delayed observations until
    /// either the target observation arrives (only for single-request bursts)
    /// or `deadline` expires (covering coalesced events and multi-request bursts).
    Settling {
        deadline: Instant,
        single_request: bool,
    },
}

/// Separates user-requested volume from asynchronous backend observations so
/// delayed `property-change` events from older requests cannot pull the
/// authoritative target backward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VolumeState {
    requested: u8,
    observed: Option<u8>,
    sync: VolumeSync,
}

impl VolumeState {
    pub(super) fn new(initial: u8) -> Self {
        Self {
            requested: initial.min(100),
            observed: None,
            sync: VolumeSync::Settled,
        }
    }

    pub(super) fn requested(self) -> u8 {
        self.requested
    }

    pub(super) fn next_relative(self, delta: i32) -> u8 {
        (i32::from(self.requested) + delta).clamp(0, 100) as u8
    }

    pub(super) fn request_absolute(&mut self, value: u8) -> u8 {
        self.requested = value.min(100);
        self.requested
    }

    pub(super) fn sent(&mut self, request_id: u64, now: Instant) {
        let burst = match self.sync {
            VolumeSync::Settled => 1,
            VolumeSync::Pending { burst, .. } => burst.saturating_add(1),
            VolumeSync::Settling { deadline, .. } if now < deadline => 2,
            VolumeSync::Settling { .. } => 1,
        };
        self.sync = VolumeSync::Pending {
            latest_request: request_id,
            burst,
            confirmed_during_single: false,
        };
    }

    pub(super) fn reset_player(&mut self) {
        self.observed = None;
        self.sync = VolumeSync::Settled;
    }

    /// Reconcile a `set_property volume` reply. Never treats a historical
    /// pre-request observation as confirmation of a newer burst; only a single
    /// request confirmed by an observation received after it was sent settles
    /// immediately. Multi-request bursts and unconfirmed/coalesced requests
    /// enter a bounded `Settling` window.
    pub(super) fn on_reply(&mut self, request_id: u64, ok: bool, now: Instant) -> Option<u8> {
        let VolumeSync::Pending {
            latest_request,
            burst,
            confirmed_during_single,
        } = self.sync
        else {
            return None;
        };
        if latest_request != request_id {
            return None;
        }
        if !ok {
            self.sync = VolumeSync::Settled;
            if let Some(observed) = self.observed {
                self.requested = observed;
                return Some(observed);
            }
            return None;
        }
        if burst == 1 && confirmed_during_single {
            self.sync = VolumeSync::Settled;
        } else {
            self.sync = VolumeSync::Settling {
                deadline: now + VOLUME_SETTLE_WINDOW,
                single_request: burst == 1,
            };
        }
        None
    }

    /// Reconcile an observed `volume` property change from mpv. Observations
    /// arriving while requests are pending or settling never overwrite
    /// `requested`; once settled, external changes are adopted.
    pub(super) fn on_observed(&mut self, volume: u8, now: Instant) -> Option<u8> {
        let volume = volume.min(100);
        self.observed = Some(volume);
        match &mut self.sync {
            VolumeSync::Pending {
                burst,
                confirmed_during_single,
                ..
            } => {
                if *burst == 1 && volume == self.requested {
                    *confirmed_during_single = true;
                }
                None
            }
            VolumeSync::Settling {
                deadline,
                single_request,
            } => {
                if now >= *deadline {
                    self.sync = VolumeSync::Settled;
                    if volume != self.requested {
                        self.requested = volume;
                        Some(volume)
                    } else {
                        None
                    }
                } else {
                    if *single_request && volume == self.requested {
                        self.sync = VolumeSync::Settled;
                    }
                    None
                }
            }
            VolumeSync::Settled => {
                if volume != self.requested {
                    self.requested = volume;
                    Some(volume)
                } else {
                    None
                }
            }
        }
    }
}

pub(super) struct PlaybackController {
    pub(super) volume: VolumeState,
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
    pub(super) player_start: Option<(u64, u8, bool, Background<Player>)>,
    pub(super) timeshift: Option<TimeshiftSession>,
    pub(super) delayed_pipeline: bool,
    pub(super) pending_direct_paused: bool,
    pub(super) pending_direct_mute: Option<(u64, bool)>,
    pub(super) next_ingest_id: u64,
    #[cfg(test)]
    pub(super) timeshift_tuning_override: Option<timeshift::TimeshiftTuning>,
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

pub(super) struct SyncedAudioState {
    pub(super) feed: timeshift::SyncedAudioFeed,
    pub(super) buffering: Option<(u64, u64)>,
    pub(super) playback_confirmed: bool,
    pub(super) overflow_notice: bool,
}

impl PlaybackController {
    pub(super) fn new(initial_volume: u8) -> Self {
        let now = Instant::now();
        Self {
            volume: VolumeState::new(initial_volume),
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
            timeshift: None,
            delayed_pipeline: false,
            pending_direct_paused: false,
            pending_direct_mute: None,
            next_ingest_id: 0,
            #[cfg(test)]
            timeshift_tuning_override: None,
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

    pub(super) fn target(&self) -> PlaybackTarget<'_> {
        PlaybackTarget {
            generation: self.generation,
            url: &self.url,
            source_kind: self.source_kind,
        }
    }

    pub(super) fn is_live_radio_kind(&self) -> bool {
        matches!(
            self.source_kind,
            SourceKind::Catalog | SourceKind::Ephemeral
        )
    }

    pub(super) fn is_live_radio_active(&self) -> bool {
        self.is_live_radio_kind()
            && !self.url.is_empty()
            && (self.player.is_some()
                || self.player_start.is_some()
                || self.timeshift.is_some()
                || self.reconnect_due.is_some())
    }

    pub(super) fn timeshift_active(&self) -> bool {
        self.timeshift.is_some() || self.delayed_pipeline
    }

    pub(super) fn synced_audio_state(&self) -> Option<SyncedAudioState> {
        let ts = self.timeshift.as_ref()?;
        let feed = ts.feed(self.generation)?;
        let buffering = ts.buffering_progress();
        let playback_confirmed = ts.playback_confirmed();
        let overflow_notice = ts.pause_overflowed || ts.overflow_resumed_notice;
        Some(SyncedAudioState {
            feed,
            buffering,
            playback_confirmed,
            overflow_notice,
        })
    }

    fn desired_paused(&self, session: &Session) -> bool {
        session.status.paused()
            || self.pending_direct_paused
            || self.timeshift.as_ref().is_some_and(|ts| ts.initial_paused)
    }

    pub(super) fn enter_delayed_sync(&mut self, session: &mut Session) -> Result<()> {
        if !self.is_live_radio_active() || self.timeshift.is_some() {
            return Ok(());
        }
        let keep_muted = session.status.muted;
        let keep_paused = self.desired_paused(session);
        self.delayed_pipeline = true;
        self.reconnect_due = None;
        self.retire_player(session);
        session.status.title.clear();
        self.start_timeshift_url_with_state(session, keep_muted, keep_paused)?;
        let delay = session.config.settings.subtitles.sync_delay_secs;
        session.status.message = crate::t!("playback_sync_entering", "delay" => delay);
        Ok(())
    }

    pub(super) fn exit_delayed_sync(&mut self, session: &mut Session) -> Result<()> {
        self.delayed_pipeline = false;
        if self.timeshift.is_none() {
            return Ok(());
        }
        let keep_muted = session.status.muted;
        let keep_paused = self.desired_paused(session);
        self.reconnect_due = None;
        self.retire_player(session);
        session.status.title.clear();
        self.start_direct_url_with_state(session, keep_muted, keep_paused)?;
        session.status.message = crate::t!("playback_sync_exiting").into();
        Ok(())
    }

    /// Any active delayed session keeps its current delay and ~60-second pause
    /// buffer; a new `sync_delay_secs` takes effect on the next reconnect, mode
    /// re-entry, or station change.
    pub(super) fn active_sync_delay(&self) -> Option<u8> {
        self.timeshift.as_ref().map(|ts| ts.delay_secs)
    }

    fn effective_timeshift_tuning(&self, session: &Session) -> timeshift::TimeshiftTuning {
        #[cfg(test)]
        if let Some(tuning) = self.timeshift_tuning_override {
            return tuning;
        }
        timeshift::TimeshiftTuning::from_delay_secs(
            session.config.settings.subtitles.sync_delay_secs,
        )
    }

    fn should_use_timeshift(&self, session: &Session) -> bool {
        self.is_live_radio_kind()
            && (self.delayed_pipeline
                || (session.config.settings.subtitles.sync
                    == crate::config::SubtitleSyncMode::Delayed
                    && session.subtitles.snapshot.enabled))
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
        self.delayed_pipeline = false;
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
        let keep_muted = self.reconnect_attempts > 0 && session.status.muted;
        if self.should_use_timeshift(session) {
            return self.start_timeshift_url_with_state(session, keep_muted, false);
        }
        self.start_direct_url_with_state(session, keep_muted, false)
    }

    fn start_direct_url_with_state(
        &mut self,
        session: &mut Session,
        muted: bool,
        paused: bool,
    ) -> Result<()> {
        self.loaded = false;
        self.pending_direct_paused = paused;
        self.seek = EpisodeSeek::from_position(self.episode.as_ref().map_or(0, |e| e.position_ms));
        let episode = matches!(
            self.source_kind,
            SourceKind::Episode | SourceKind::DirectPodcast
        );
        if self.is_live_radio_kind() {
            session.status.title.clear();
        }
        session.artwork.cancel();
        let artwork_done = session.artwork.completion();
        self.volume.reset_player();
        let requested_volume = self.volume.requested();
        session.config.settings.volume = requested_volume;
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
                requested_volume,
                muted,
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
                        Player::start_station_with_state(
                            &config,
                            &url,
                            &stationuuid,
                            &cancel,
                            muted,
                            paused,
                        )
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
                Player::start_station_with_state(
                    &session.config,
                    &self.url,
                    &stationuuid,
                    &session.stop,
                    muted,
                    paused,
                )?
            });
        }
        session.status.muted = muted;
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

    fn start_timeshift_url_with_state(
        &mut self,
        session: &mut Session,
        muted: bool,
        paused: bool,
    ) -> Result<()> {
        self.delayed_pipeline = true;
        self.loaded = false;
        self.pending_direct_paused = false;
        self.seek = EpisodeSeek::Idle;
        session.status.title.clear();
        session.artwork.cancel();
        let artwork_done = session.artwork.completion();
        self.volume.reset_player();
        let requested_volume = self.volume.requested();
        session.config.settings.volume = requested_volume;
        let stationuuid = session
            .status
            .station
            .as_ref()
            .map(|station| station.stationuuid.clone())
            .unwrap_or_default();
        self.next_ingest_id = self.next_ingest_id.wrapping_add(1).max(1);
        let ingest_id = self.next_ingest_id;
        let delay_secs = session.config.settings.subtitles.sync_delay_secs;
        let tuning = self.effective_timeshift_tuning(session);
        let url = self.url.clone();
        let config = session.config.clone();

        let (ingest, ring, phase) = if session.background_media {
            let task = Background::start("radio-timeshift-start", move |cancel| {
                super::artwork::wait_for_handoff(
                    artwork_done.as_deref(),
                    super::artwork::handoff_deadline(&config),
                    &cancel,
                )?;
                timeshift::TimeshiftIngest::start(&config, &url, &stationuuid, tuning)
            })?;
            (None, None, TimeshiftPhase::StartingIngest(task))
        } else {
            let ingest = timeshift::TimeshiftIngest::start(&config, &url, &stationuuid, tuning)?;
            let ring = ingest.ring();
            (Some(ingest), Some(ring), TimeshiftPhase::Connecting)
        };

        self.timeshift = Some(TimeshiftSession {
            ingest_id,
            timeline_epoch: 1,
            tuning,
            delay_secs,
            origin_frame: 0,
            playback_frame: Arc::new(AtomicU64::new(0)),
            ingest,
            ring,
            feeder: None,
            pending_mute: None,
            paused_loaded: false,
            phase,
            initial_muted: muted,
            initial_paused: paused,
            pause_overflowed: false,
            overflow_resumed_notice: false,
        });
        session.status.muted = muted;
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

    fn spawn_timeshift_player(&mut self, session: &mut Session) -> Result<()> {
        let Some(ts) = self.timeshift.as_mut() else {
            return Ok(());
        };
        let requested_volume = self.volume.requested();
        let muted = ts.initial_muted;
        let paused = ts.initial_paused;
        session.config.settings.volume = requested_volume;
        self.volume.reset_player();
        if session.background_media {
            let config = session.config.clone();
            let task = Background::start("radio-rawaudio-player-start", move |cancel| {
                Player::start_rawaudio(
                    &config,
                    &cancel,
                    timeshift::PLAYBACK_RATE,
                    timeshift::PLAYBACK_CHANNELS,
                    timeshift::PLAYBACK_FORMAT,
                    muted,
                    paused,
                )
            })?;
            ts.phase = TimeshiftPhase::StartingPlayer {
                initial_volume: requested_volume,
                initial_muted: muted,
                task,
            };
        } else {
            let (player, stdin) = Player::start_rawaudio(
                &session.config,
                &session.stop,
                timeshift::PLAYBACK_RATE,
                timeshift::PLAYBACK_CHANNELS,
                timeshift::PLAYBACK_FORMAT,
                muted,
                paused,
            )?;
            ts.start_feeder(stdin, paused);
            ts.phase = TimeshiftPhase::ConfirmingPlayer;
            self.player = Some(player);
            self.started = Instant::now();
        }
        Ok(())
    }

    fn retire_only_mpv_and_feeder(&mut self, session: &mut Session) {
        self.volume.reset_player();
        let feeder = self.timeshift.as_mut().and_then(|ts| ts.feeder.take());
        let pending_mute = self
            .timeshift
            .as_mut()
            .and_then(|ts| ts.pending_mute.take());
        let player = self.player.take();
        if let Some(feeder) = &feeder {
            feeder.stop();
        }
        if feeder.is_some() || pending_mute.is_some() || player.is_some() {
            // Always drop `player` BEFORE `feeder` / `pending_mute` so mpv closes
            // its stdin read end and unblocks any `pipe_write` before joining.
            if session.background_media {
                let lock = session._lock.clone();
                if let Ok(task) = Background::start("radio-timeshift-swap", move |_| {
                    let _lock = lock;
                    drop(player);
                    drop(pending_mute);
                    drop(feeder);
                    Ok(())
                }) {
                    self.retiring.push(task);
                }
            } else {
                drop(player);
                drop(pending_mute);
                drop(feeder);
            }
        }
    }

    fn jump_timeshift_to_live_delay(&mut self, session: &mut Session) -> Result<()> {
        let Some(ring) = self
            .timeshift
            .as_ref()
            .and_then(|ts| ts.ring.as_ref().cloned())
        else {
            return Ok(());
        };
        let keep_muted = session.status.muted;
        let (delay_frames, delay_secs) = {
            let ts = self.timeshift.as_ref().unwrap();
            (ts.tuning.delay_frames, ts.delay_secs)
        };
        self.retire_only_mpv_and_feeder(session);
        let snap = ring.snapshot();
        let new_origin = timeshift::align_down_decimation(
            snap.written_frames
                .saturating_sub(delay_frames)
                .max(snap.oldest_frame),
        );
        if let Some(ts) = self.timeshift.as_mut() {
            ts.origin_frame = new_origin;
            ts.timeline_epoch = ts.timeline_epoch.wrapping_add(1);
            ts.playback_frame.store(new_origin, Ordering::Release);
            ts.initial_muted = keep_muted;
            ts.initial_paused = false;
            ts.paused_loaded = false;
            ts.pause_overflowed = false;
            ts.overflow_resumed_notice = true;
        }
        session.status.muted = keep_muted;
        let next_title = ring.title_at_frame(new_origin).unwrap_or_default();
        if session.status.title != next_title {
            session.artwork.cancel();
            session.status.title = next_title;
        }
        self.confirmed = false;
        session.status.playback_state = PlaybackState::Connecting;
        session.status.message = crate::t!("playback_sync_overflow_resumed", "delay" => delay_secs);
        self.spawn_timeshift_player(session)
    }

    fn tick_timeshift(
        &mut self,
        session: &mut Session,
        recording: &mut RecordingController,
    ) -> Result<()> {
        if self.timeshift.is_none() {
            return Ok(());
        }
        enum Action {
            None,
            IngestReady(timeshift::TimeshiftIngest),
            IngestError(anyhow::Error),
            StreamFailed(String),
            StartPlayer,
            PlayerReady(u8, bool, Player, std::process::ChildStdin),
            PlayerFailed(anyhow::Error),
            PauseOverflowed(u8),
            JumpToLiveDelay,
        }
        let playback_timeout = Duration::from_secs(session.config.settings.playback_timeout_secs);
        let action = {
            let ts = self.timeshift.as_mut().unwrap();
            match &ts.phase {
                TimeshiftPhase::StartingIngest(task) => match task.poll() {
                    Some(Ok(ingest)) => Action::IngestReady(ingest),
                    Some(Err(err)) => Action::IngestError(err),
                    None => Action::None,
                },
                TimeshiftPhase::Connecting => {
                    let snap = ts.ingest.as_ref().unwrap().snapshot();
                    if snap.first_audio_at.is_some() {
                        ts.phase = TimeshiftPhase::Prebuffering;
                        Action::None
                    } else if snap.eof {
                        let detail = snap.error.unwrap_or_else(
                            || crate::t!("playback_stream_ended", "reason" => "eof"),
                        );
                        Action::StreamFailed(detail)
                    } else if ts.ingest.as_ref().unwrap().started_at().elapsed() > playback_timeout
                    {
                        Action::StreamFailed(crate::t!("playback_timeout").into())
                    } else {
                        Action::None
                    }
                }
                TimeshiftPhase::Prebuffering => {
                    let snap = ts.ingest.as_ref().unwrap().snapshot();
                    let buffered = snap.written_frames.saturating_sub(ts.origin_frame);
                    let done = (buffered / u64::from(timeshift::PLAYBACK_RATE))
                        .min(u64::from(ts.delay_secs));
                    session.status.message = crate::t!("playback_buffering_sync", "done" => done, "total" => ts.delay_secs);
                    if buffered >= ts.tuning.delay_frames || (snap.eof && buffered > 0) {
                        Action::StartPlayer
                    } else if snap.eof {
                        let detail = snap.error.unwrap_or_else(
                            || crate::t!("playback_stream_ended", "reason" => "eof"),
                        );
                        Action::StreamFailed(detail)
                    } else if snap
                        .last_audio_at
                        .is_some_and(|last| last.elapsed() > playback_timeout)
                    {
                        Action::StreamFailed(crate::t!("playback_timeout").into())
                    } else {
                        Action::None
                    }
                }
                TimeshiftPhase::StartingPlayer {
                    initial_volume,
                    initial_muted,
                    task,
                } => match task.poll() {
                    Some(Ok((player, stdin))) => {
                        Action::PlayerReady(*initial_volume, *initial_muted, player, stdin)
                    }
                    Some(Err(err)) => Action::PlayerFailed(err),
                    None => Action::None,
                },
                TimeshiftPhase::ConfirmingPlayer => {
                    if let Some(pending) = &ts.pending_mute {
                        if pending.sent_at.elapsed() > playback_timeout {
                            Action::PlayerFailed(DomainError::new(ErrorCode::PlayerStartup).into())
                        } else {
                            Action::None
                        }
                    } else {
                        let overflowed = ts
                            .feeder
                            .as_ref()
                            .is_some_and(timeshift::PlaybackFeeder::is_overflowed);
                        if overflowed && !session.status.paused() {
                            Action::JumpToLiveDelay
                        } else {
                            Action::None
                        }
                    }
                }
                TimeshiftPhase::Playing => {
                    let overflowed = ts
                        .feeder
                        .as_ref()
                        .is_some_and(timeshift::PlaybackFeeder::is_overflowed);
                    if overflowed {
                        if session.status.paused() {
                            if !ts.pause_overflowed {
                                ts.pause_overflowed = true;
                                Action::PauseOverflowed(ts.delay_secs)
                            } else {
                                Action::None
                            }
                        } else {
                            Action::JumpToLiveDelay
                        }
                    } else {
                        Action::None
                    }
                }
            }
        };
        match action {
            Action::None => {}
            Action::IngestReady(ingest) => {
                if let Some(ts) = self.timeshift.as_mut() {
                    ts.ring = Some(ingest.ring());
                    ts.ingest = Some(ingest);
                    ts.phase = TimeshiftPhase::Connecting;
                }
            }
            Action::IngestError(error) => {
                self.stream_failed(session, recording, &format!("{error:#}"))?;
            }
            Action::StreamFailed(reason) => {
                self.stream_failed(session, recording, &reason)?;
            }
            Action::StartPlayer => {
                if let Err(error) = self.spawn_timeshift_player(session) {
                    self.player_failed(session, recording, error)?;
                }
            }
            Action::PlayerReady(initial_volume, initial_muted, mut player, stdin) => {
                let target = self.volume.requested();
                if target != initial_volume {
                    let id = player.set_volume(target)?;
                    self.volume.sent(id, Instant::now());
                }
                if let Some(ts) = self.timeshift.as_mut() {
                    ts.paused_loaded = false;
                    let desired_muted = ts.initial_muted;
                    if desired_muted != initial_muted {
                        // Hold `stdin` independently of `phase` until mpv confirms
                        // the updated mute state so `file-loaded` cannot drop `stdin`
                        // and no PCM frame can leak before mute takes effect.
                        let request_id = player.set_mute(desired_muted)?;
                        ts.pending_mute = Some(PendingMuteSync {
                            request_id,
                            desired_muted,
                            sent_at: Instant::now(),
                            stdin,
                        });
                    } else {
                        ts.start_feeder(stdin, ts.initial_paused);
                    }
                    ts.phase = TimeshiftPhase::ConfirmingPlayer;
                }
                self.player = Some(player);
                self.started = Instant::now();
            }
            Action::PlayerFailed(error) => {
                self.player_failed(session, recording, error)?;
            }
            Action::PauseOverflowed(delay_secs) => {
                session.status.message =
                    crate::t!("playback_sync_overflow_paused", "delay" => delay_secs);
            }
            Action::JumpToLiveDelay => {
                if let Err(error) = self.jump_timeshift_to_live_delay(session) {
                    self.player_failed(session, recording, error)?;
                }
            }
        }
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
        self.tick_timeshift(session, recording)?;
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
                                let mut mute_sync_failed = false;
                                if let Some(ts) = self.timeshift.as_mut()
                                    && ts
                                        .pending_mute
                                        .as_ref()
                                        .is_some_and(|pending| pending.request_id == id)
                                {
                                    let pending = ts.pending_mute.take().unwrap();
                                    if ok {
                                        session.status.muted = pending.desired_muted;
                                        ts.initial_muted = pending.desired_muted;
                                        let paused = ts.initial_paused || ts.paused_loaded;
                                        ts.start_feeder(pending.stdin, paused);
                                        if ts.paused_loaded {
                                            self.loaded = true;
                                            self.confirmed = true;
                                            self.reconnect_attempts = 0;
                                            self.reconnect_due = None;
                                            ts.initial_paused = false;
                                            ts.paused_loaded = false;
                                            ts.phase = TimeshiftPhase::Playing;
                                            ts.apply_current_title(session);
                                            session.status.playback_state = PlaybackState::Paused;
                                        }
                                    } else {
                                        // Never start feeding PCM when mpv failed to apply mute.
                                        drop(pending);
                                        mute_sync_failed = true;
                                    }
                                }
                                if mute_sync_failed {
                                    self.player_failed(
                                        session,
                                        recording,
                                        DomainError::new(ErrorCode::PlayerStartup).into(),
                                    )?;
                                    break;
                                }
                                if let Some((mute_id, desired)) = self.pending_direct_mute
                                    && mute_id == id
                                {
                                    self.pending_direct_mute = None;
                                    if ok {
                                        session.status.muted = desired;
                                    }
                                }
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
                                if let Some(reconciled) =
                                    self.volume.on_reply(id, ok, Instant::now())
                                {
                                    session.status.volume = reconciled;
                                    session.config.settings.volume = reconciled;
                                    session
                                        .save_preference("pref_volume", &reconciled.to_string())?;
                                }
                            }
                            Event::Position(Some(pos_ms)) if self.timeshift.is_some() => {
                                if let Some(ts) = self.timeshift.as_ref() {
                                    let abs_frame = ts.origin_frame.saturating_add(
                                        pos_ms.saturating_mul(u64::from(timeshift::PLAYBACK_RATE))
                                            / 1000,
                                    );
                                    ts.playback_frame.store(abs_frame, Ordering::Release);
                                    if let Some(ring) = &ts.ring
                                        && let Some(title) = ring.title_at_frame(abs_frame)
                                        && session.status.title != title
                                    {
                                        session.artwork.cancel();
                                        session.status.title = title;
                                    }
                                }
                            }
                            Event::Loaded
                                if self.timeshift.as_ref().is_some_and(|ts| ts.initial_paused) =>
                            {
                                if let Some(ts) = self.timeshift.as_mut() {
                                    if ts.pending_mute.is_some() {
                                        // Defer paused confirmation until mute ACK succeeds so
                                        // `pending_mute.stdin` stays intact and no PCM leaks.
                                        ts.paused_loaded = true;
                                    } else {
                                        self.loaded = true;
                                        self.confirmed = true;
                                        self.reconnect_attempts = 0;
                                        self.reconnect_due = None;
                                        ts.initial_paused = false;
                                        ts.paused_loaded = false;
                                        ts.phase = TimeshiftPhase::Playing;
                                        ts.apply_current_title(session);
                                        session.status.playback_state = PlaybackState::Paused;
                                    }
                                }
                            }
                            Event::Loaded if self.pending_direct_paused => {
                                self.pending_direct_paused = false;
                                self.loaded = true;
                                self.confirmed = true;
                                self.reconnect_attempts = 0;
                                self.reconnect_due = None;
                                session.status.playback_state = PlaybackState::Paused;
                            }
                            Event::Loaded
                            | Event::Position(_)
                            | Event::Duration(_)
                            | Event::Seekable(_) => {}
                            Event::Playing => {
                                if self.pending_direct_paused
                                    || self
                                        .timeshift
                                        .as_ref()
                                        .is_some_and(|ts| ts.pending_mute.is_some())
                                {
                                    continue;
                                }
                                if let Some(ts) = self.timeshift.as_mut()
                                    && matches!(ts.phase, TimeshiftPhase::ConfirmingPlayer)
                                {
                                    ts.initial_paused = false;
                                    ts.phase = TimeshiftPhase::Playing;
                                }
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
                                let keep_overflow_notice =
                                    self.timeshift.as_mut().is_some_and(|ts| {
                                        std::mem::take(&mut ts.overflow_resumed_notice)
                                    });
                                if !self.confirmed || !session.status.paused() {
                                    session.status.playback_state = PlaybackState::Playing;
                                    if !keep_overflow_notice {
                                        session.status.message =
                                            crate::t!("playback_playing").into();
                                    }
                                }
                                if let Some(ts) = self.timeshift.as_ref()
                                    && let Some(ring) = &ts.ring
                                {
                                    let frame = ts
                                        .playback_frame
                                        .load(Ordering::Acquire)
                                        .max(ts.origin_frame);
                                    if let Some(title) = ring.title_at_frame(frame)
                                        && session.status.title != title
                                    {
                                        session.artwork.cancel();
                                        session.status.title = title;
                                    }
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
                                if let Some(ts) = self.timeshift.as_ref()
                                    && let Some(feeder) = &ts.feeder
                                {
                                    feeder.set_paused(paused);
                                }
                                if !paused
                                    && session.status.paused()
                                    && self
                                        .timeshift
                                        .as_ref()
                                        .is_some_and(TimeshiftSession::is_pause_overflowed)
                                {
                                    if let Err(error) = self.jump_timeshift_to_live_delay(session) {
                                        self.player_failed(session, recording, error)?;
                                    }
                                    break;
                                }
                                if self.confirmed {
                                    session.status.playback_state = if paused {
                                        PlaybackState::Paused
                                    } else {
                                        PlaybackState::Playing
                                    };
                                }
                            }
                            Event::Muted(muted) => {
                                let syncing_timeshift_mute = self
                                    .timeshift
                                    .as_ref()
                                    .is_some_and(|ts| ts.pending_mute.is_some());
                                if !syncing_timeshift_mute && self.pending_direct_mute.is_none() {
                                    session.status.muted = muted;
                                    if let Some(ts) = self.timeshift.as_mut() {
                                        ts.initial_muted = muted;
                                    }
                                }
                            }
                            Event::Volume(volume) => {
                                if let Some(reconciled) =
                                    self.volume.on_observed(volume, Instant::now())
                                {
                                    session.status.volume = reconciled;
                                    session.config.settings.volume = reconciled;
                                    session
                                        .save_preference("pref_volume", &reconciled.to_string())?;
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
        if self
            .timeshift
            .as_ref()
            .is_some_and(|ts| ts.pending_mute.is_some())
        {
            bail!(DomainError::new(ErrorCode::NotPlaying));
        }
        if session.status.paused()
            && self
                .timeshift
                .as_ref()
                .is_some_and(TimeshiftSession::is_pause_overflowed)
        {
            return self.jump_timeshift_to_live_delay(session);
        }
        if !session.status.paused()
            && let Some(ts) = self.timeshift.as_ref()
            && let Some(feeder) = &ts.feeder
        {
            feeder.set_paused(true);
        }
        self.save_episode(session, false)?;
        self.player
            .as_mut()
            .context(DomainError::new(ErrorCode::NotPlaying))?
            .toggle_pause()
    }

    pub(super) fn mute(&mut self, session: &mut Session) -> Result<()> {
        if let Some(ts) = self.timeshift.as_mut()
            && let Some(pending) = ts.pending_mute.as_mut()
        {
            let next = !pending.desired_muted;
            let id = self
                .player
                .as_mut()
                .context(DomainError::new(ErrorCode::NotPlaying))?
                .set_mute(next)?;
            pending.request_id = id;
            pending.desired_muted = next;
            pending.sent_at = Instant::now();
            ts.initial_muted = next;
            session.status.muted = next;
            return Ok(());
        }
        if let Some((_, desired)) = self.pending_direct_mute {
            let next = !desired;
            let id = self
                .player
                .as_mut()
                .context(DomainError::new(ErrorCode::NotPlaying))?
                .set_mute(next)?;
            self.pending_direct_mute = Some((id, next));
            session.status.muted = next;
            return Ok(());
        }
        if let Some(player) = self.player.as_mut() {
            return player.toggle_mute();
        }
        if let Some(ts) = self.timeshift.as_mut() {
            session.status.muted = !session.status.muted;
            ts.initial_muted = session.status.muted;
            return Ok(());
        }
        if self.player_start.is_some() {
            session.status.muted = !session.status.muted;
            return Ok(());
        }
        bail!(DomainError::new(ErrorCode::NotPlaying))
    }

    pub(super) fn set_volume(&mut self, session: &mut Session, value: u8) -> Result<()> {
        let value = value.min(100);
        if let Some(player) = &mut self.player {
            let id = player.set_volume(value)?;
            self.volume.request_absolute(value);
            self.volume.sent(id, Instant::now());
        } else {
            self.volume.request_absolute(value);
        }
        session.status.volume = value;
        session.config.settings.volume = value;
        session.save_preference("pref_volume", &value.to_string())?;
        Ok(())
    }

    pub(super) fn volume(&mut self, session: &mut Session, delta: i32) -> Result<()> {
        let value = self.volume.next_relative(delta);
        self.set_volume(session, value)
    }

    fn retire_player(&mut self, session: &mut Session) {
        // Requests and load state belong to this player, including when it
        // retires after failure rather than an explicit stop.
        self.sleep = SleepTimer::Off;
        session.status.sleep_remaining = None;
        self.loaded = false;
        self.pending_direct_paused = false;
        self.pending_direct_mute = None;
        self.seek = EpisodeSeek::Idle;
        self.volume.reset_player();
        self.local_recording_id = None;
        self.local_recording_lock = None;
        session.status.seekable = false;
        session.subtitles.cancel();
        session.artwork.cancel();
        if let Some((_, _, _, task)) = self.player_start.take() {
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
        let player = self.player.take();
        let timeshift = self.timeshift.take();
        if let Some(timeshift) = &timeshift {
            timeshift.cancel_background();
        }
        if player.is_some() || timeshift.is_some() {
            // Always drop `player` BEFORE `timeshift` (which owns `PlaybackFeeder`)
            // so mpv closes its stdin pipe read end and unblocks any `pipe_write`
            // before the feeder thread joins.
            if session.background_media {
                let lock = session._lock.clone();
                if let Ok(task) = Background::start("radio-player-stop", move |_| {
                    let _lock = lock;
                    drop(player);
                    drop(timeshift);
                    Ok(())
                }) {
                    self.retiring.push(task);
                }
            } else {
                drop(player);
                drop(timeshift);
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
        self.delayed_pipeline = false;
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
            .and_then(|(_, _, _, task)| task.poll())
        {
            let (generation, initial_volume, initial_muted, _) = self.player_start.take().unwrap();
            if generation == self.generation {
                match result {
                    Ok(mut player) => {
                        // Controls accepted while IPC was starting still apply.
                        let target = self.volume.requested();
                        if target != initial_volume {
                            let id = player.set_volume(target)?;
                            self.volume.sent(id, Instant::now());
                        }
                        if session.status.muted != initial_muted {
                            let desired = session.status.muted;
                            let id = player.set_mute(desired)?;
                            self.pending_direct_mute = Some((id, desired));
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

#[cfg(test)]
mod volume_tests {
    use super::*;

    #[test]
    fn volume_state_reconciles_delayed_observations_replies_and_external_updates() {
        let t0 = Instant::now();
        let after_settle = t0 + VOLUME_SETTLE_WINDOW + Duration::from_millis(1);

        // Delayed observation during in-flight requests (exact #98 sequence).
        let mut state = VolumeState::new(80);
        assert_eq!(state.request_absolute(50), 50);
        state.sent(1, t0);
        assert_eq!(state.request_absolute(70), 70);
        state.sent(2, t0);
        // Reply and observation for request 1 arrive while request 2 is still in flight.
        assert_eq!(state.on_reply(1, true, t0), None);
        assert_eq!(state.on_observed(50, t0), None);
        assert_eq!(state.requested(), 70);
        // Request 90 while 70 is still pending.
        assert_eq!(state.request_absolute(90), 90);
        state.sent(3, t0);
        // Reply and observation for request 2 arrive late.
        assert_eq!(state.on_reply(2, true, t0), None);
        assert_eq!(state.on_observed(70, t0), None);
        assert_eq!(state.requested(), 90);
        // Reply for request 3 arrives BEFORE its property-change observation.
        assert_eq!(state.on_reply(3, true, t0), None);
        // Another stale observation before 90 still cannot pull requested back.
        assert_eq!(state.on_observed(70, t0), None);
        assert_eq!(state.requested(), 90);
        // Target observation arrives; after settle window, external mixer change is adopted.
        assert_eq!(state.on_observed(90, t0), None);
        assert_eq!(state.requested(), 90);
        assert_eq!(state.on_observed(65, after_settle), Some(65));
        assert_eq!(state.requested(), 65);

        // Single request: observation arriving BEFORE reply settles immediately.
        assert_eq!(state.request_absolute(40), 40);
        state.sent(4, after_settle);
        assert_eq!(state.on_observed(40, after_settle), None);
        assert_eq!(state.on_reply(4, true, after_settle), None);
        assert_eq!(state.on_observed(42, after_settle), Some(42));
        assert_eq!(state.requested(), 42);

        // Historical observed value (80) must NOT confirm a subsequent 50 -> 80
        // burst when both replies arrive before the delayed 50 observation.
        let mut state = VolumeState::new(80);
        assert_eq!(state.on_observed(80, t0), None);
        assert_eq!(state.request_absolute(50), 50);
        state.sent(10, t0);
        assert_eq!(state.request_absolute(80), 80);
        state.sent(11, t0);
        assert_eq!(state.on_reply(10, true, t0), None);
        assert_eq!(state.on_reply(11, true, t0), None);
        // Delayed 50 arriving after both replies must be ignored, not revert UI/target to 50.
        assert_eq!(state.on_observed(50, t0 + Duration::from_millis(5)), None);
        assert_eq!(state.requested(), 80);
        assert_eq!(state.next_relative(5), 85);
        // Even if mpv coalesced away the trailing 80 observation, after the settle
        // window expires a genuine external volume change is adopted.
        assert_eq!(state.on_observed(62, after_settle), Some(62));
        assert_eq!(state.requested(), 62);

        // Multi-step duplicate-target burst (90 -> 50 -> 90) where all replies
        // arrive first, followed by [90, 50, 90]: the first 90 must NOT open the
        // door for the trailing 50 to overwrite requested.
        let t1 = after_settle + Duration::from_secs(1);
        let t1_after = t1 + VOLUME_SETTLE_WINDOW + Duration::from_millis(1);
        assert_eq!(state.request_absolute(90), 90);
        state.sent(12, t1);
        assert_eq!(state.request_absolute(50), 50);
        state.sent(13, t1);
        assert_eq!(state.request_absolute(90), 90);
        state.sent(14, t1);
        assert_eq!(state.on_reply(12, true, t1), None);
        assert_eq!(state.on_reply(13, true, t1), None);
        assert_eq!(state.on_reply(14, true, t1), None);
        assert_eq!(state.on_observed(90, t1 + Duration::from_millis(1)), None);
        assert_eq!(state.on_observed(50, t1 + Duration::from_millis(2)), None);
        assert_eq!(state.requested(), 90);
        assert_eq!(state.on_observed(90, t1 + Duration::from_millis(3)), None);
        assert_eq!(state.on_observed(88, t1_after), Some(88));

        // Rejected set_property reconciles back to last observed value.
        assert_eq!(state.request_absolute(20), 20);
        state.sent(15, t1_after);
        assert_eq!(state.on_reply(15, false, t1_after), Some(88));
        assert_eq!(state.requested(), 88);
    }

    #[test]
    fn volume_changes_during_background_player_startup_apply() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.volume = 80;
        let fake = crate::test_support::fake_mpv(dir.path());
        let mpv_started = dir.path().join("mpv-started");
        let mpv_release = dir.path().join("mpv-release");
        let slow_mpv = dir.path().join("slow-mpv");
        std::fs::write(
            &slow_mpv,
            format!(
                "#!/bin/sh\ntouch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.01; done\nexec '{}' \"$@\"\n",
                mpv_started.display(),
                mpv_release.display(),
                fake.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&slow_mpv, std::fs::Permissions::from_mode(0o700)).unwrap();
        config.settings.mpv = slow_mpv.to_string_lossy().into();

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        engine.enable_background_media().unwrap();
        let station = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: "Startup Volume Station".into(),
            url: "https://example.com/live".into(),
            custom: true,
            active: true,
            ..Default::default()
        };
        engine.store().upsert(&station).unwrap();
        engine.play(&station.stationuuid).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while !mpv_started.exists() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Apply both absolute and relative volume changes while mpv is still starting.
        engine.set_volume(50).unwrap();
        engine.volume(15).unwrap();
        assert_eq!(engine.status().volume, 65);
        std::fs::write(&mpv_release, b"go").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while !engine.status().playing()
            || std::fs::read_to_string(fake.with_extension("volume"))
                .ok()
                .as_deref()
                != Some("65")
        {
            assert!(
                Instant::now() < deadline,
                "expected volume 65, status={} backend={:?}",
                engine.status().volume,
                std::fs::read_to_string(fake.with_extension("volume"))
            );
            engine.tick().unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        engine.shutdown().unwrap();
        assert_eq!(engine.status().volume, 65);
        assert_eq!(
            engine.store().meta("pref_volume").unwrap().as_deref(),
            Some("65")
        );
        let log = std::fs::read_to_string(fake.with_extension("commands")).unwrap();
        assert!(log.contains("[\"set_property\",\"volume\",65]"));
    }
}
