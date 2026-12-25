use super::state::{Focus, Source};
use crate::{
    cli::{Action, Cli},
    model::{Filter, Station},
};
use anyhow::{Result, bail};
use clap::{CommandFactory, Parser};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, mpsc},
    time::{Duration, Instant},
};

struct QueuedCommand {
    seq: u64,
    command: Command,
}

struct CommandQueue {
    capacity: usize,
    normal: VecDeque<QueuedCommand>,
    control: VecDeque<QueuedCommand>,
    next_seq: u64,
    playback_stop_seq: u64,
    recording_stop_seq: u64,
    sender_closed: bool,
    receiver_closed: bool,
    #[cfg(test)]
    waiters: usize,
}

impl CommandQueue {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            normal: VecDeque::with_capacity(capacity),
            control: VecDeque::new(),
            next_seq: 0,
            playback_stop_seq: 0,
            recording_stop_seq: 0,
            sender_closed: false,
            receiver_closed: false,
            #[cfg(test)]
            waiters: 0,
        }
    }

    fn is_cancelled(&self, seq: u64, command: &Command) -> bool {
        (starts_playback(command) && seq < self.playback_stop_seq)
            || (starts_recording(command) && seq < self.recording_stop_seq)
    }

    fn push(&mut self, command: Command) -> bool {
        self.next_seq += 1;
        let seq = self.next_seq;
        let before = self.normal.len();
        match &command {
            Command::Stop => {
                self.playback_stop_seq = self.playback_stop_seq.max(seq);
                self.recording_stop_seq = self.recording_stop_seq.max(seq);
                self.normal.retain(|item| {
                    !starts_playback(&item.command) && !starts_recording(&item.command)
                });
            }
            Command::RecordStop => {
                self.recording_stop_seq = self.recording_stop_seq.max(seq);
                self.normal.retain(|item| !starts_recording(&item.command));
            }
            _ => {}
        }
        let evicted = self.normal.len() < before;
        let item = QueuedCommand { seq, command };
        if priority(&item.command) {
            self.control.push_back(item);
        } else {
            self.normal.push_back(item);
        }
        evicted
    }

    fn pop_next(&mut self, not_full: &Condvar) -> Option<Command> {
        if let Some(item) = self.control.pop_front() {
            return Some(item.command);
        }
        while let Some(item) = self.normal.pop_front() {
            not_full.notify_one();
            if !self.is_cancelled(item.seq, &item.command) {
                return Some(item.command);
            }
        }
        None
    }
}

struct ChannelInner {
    queue: Mutex<CommandQueue>,
    not_empty: Condvar,
    not_full: Condvar,
}

pub(super) struct CommandSender {
    inner: Arc<ChannelInner>,
}
pub(super) struct CommandReceiver {
    inner: Arc<ChannelInner>,
}

impl Drop for CommandSender {
    fn drop(&mut self) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.sender_closed = true;
        self.inner.not_empty.notify_all();
    }
}

impl Drop for CommandReceiver {
    fn drop(&mut self) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.receiver_closed = true;
        self.inner.not_full.notify_all();
    }
}

fn podcast_starts_playback(action: &crate::podcast::Action) -> bool {
    matches!(
        action,
        crate::podcast::Action::Play { .. }
            | crate::podcast::Action::Resume
            | crate::podcast::Action::Jump { .. }
            | crate::podcast::Action::Queue {
                action: crate::podcast::QueueAction::Start { .. }
                    | crate::podcast::QueueAction::Play { .. }
            }
    )
}

fn starts_playback(command: &Command) -> bool {
    match command {
        Command::Play(_)
        | Command::PlayRecording(_)
        | Command::Random(_)
        | Command::PlayOpenedEpisode(_)
        | Command::ShowPodcastSubtitles(_) => true,
        Command::Podcast(action)
        | Command::CurrentPodcast(action)
        | Command::PodcastRequest { action, .. } => podcast_starts_playback(action),
        _ => false,
    }
}

fn starts_recording(command: &Command) -> bool {
    matches!(command, Command::Record { .. } | Command::RecordToggle)
}

fn priority(command: &Command) -> bool {
    matches!(
        command,
        Command::Podcast(
            crate::podcast::Action::Seek { .. }
                | crate::podcast::Action::Relative { .. }
                | crate::podcast::Action::Speed { .. }
        ) | Command::Pause
            | Command::Mute
            | Command::Stop
            | Command::RecordStop
            | Command::Volume(_)
            | Command::AdjustVolume(_)
            | Command::Cancel
    )
}
pub(super) fn channel(capacity: usize) -> (CommandSender, CommandReceiver) {
    let inner = Arc::new(ChannelInner {
        queue: Mutex::new(CommandQueue::new(capacity)),
        not_empty: Condvar::new(),
        not_full: Condvar::new(),
    });
    (
        CommandSender {
            inner: inner.clone(),
        },
        CommandReceiver { inner },
    )
}
impl CommandSender {
    pub fn try_send(&self, command: Command) -> Result<(), String> {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.receiver_closed {
            return Err("sending on a closed channel".into());
        }
        if !priority(&command) && queue.normal.len() >= queue.capacity {
            return Err("sending on a full channel".into());
        }
        if queue.push(command) {
            self.inner.not_full.notify_all();
        }
        self.inner.not_empty.notify_one();
        Ok(())
    }
    #[cfg(test)]
    pub fn send(&self, command: Command) -> Result<(), String> {
        let mut queue = self.inner.queue.lock().unwrap();
        if !priority(&command) {
            while !queue.receiver_closed && queue.normal.len() >= queue.capacity {
                queue = self.inner.not_full.wait(queue).unwrap();
            }
        }
        if queue.receiver_closed {
            return Err("sending on a closed channel".into());
        }
        if queue.push(command) {
            self.inner.not_full.notify_all();
        }
        self.inner.not_empty.notify_one();
        Ok(())
    }
    #[cfg(test)]
    fn waiter_count(&self) -> usize {
        self.inner.queue.lock().unwrap().waiters
    }
}
impl CommandReceiver {
    #[cfg(test)]
    pub fn try_recv(&self) -> Result<Command, mpsc::TryRecvError> {
        let mut queue = self.inner.queue.lock().unwrap();
        if let Some(command) = queue.pop_next(&self.inner.not_full) {
            return Ok(command);
        }
        if queue.sender_closed {
            Err(mpsc::TryRecvError::Disconnected)
        } else {
            Err(mpsc::TryRecvError::Empty)
        }
    }
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Command, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut queue = self.inner.queue.lock().unwrap();
        loop {
            if let Some(command) = queue.pop_next(&self.inner.not_full) {
                return Ok(command);
            }
            if queue.sender_closed {
                return Err(mpsc::RecvTimeoutError::Disconnected);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(mpsc::RecvTimeoutError::Timeout);
            }
            #[cfg(test)]
            {
                queue.waiters += 1;
            }
            let (guard, wait_result) = self
                .inner
                .not_empty
                .wait_timeout(queue, deadline.saturating_duration_since(now))
                .unwrap();
            queue = guard;
            #[cfg(test)]
            {
                queue.waiters -= 1;
            }
            if wait_result.timed_out() {
                if let Some(command) = queue.pop_next(&self.inner.not_full) {
                    return Ok(command);
                }
                if queue.sender_closed {
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
                return Err(mpsc::RecvTimeoutError::Timeout);
            }
        }
    }
    #[cfg(test)]
    pub fn recv(&self) -> Result<Command, mpsc::RecvTimeoutError> {
        self.recv_timeout(Duration::from_secs(2))
    }
    #[cfg(test)]
    pub fn try_iter(&self) -> impl Iterator<Item = Command> + '_ {
        std::iter::from_fn(|| self.try_recv().ok())
    }
}

#[derive(Clone)]
pub(super) enum Command {
    PlayOpenedEpisode(usize),
    Podcast(crate::podcast::Action),
    CurrentPodcast(crate::podcast::Action),
    ShowPodcastSubtitles(String),
    CancelPodcastSubtitles(String),
    PodcastRequest {
        action: crate::podcast::Action,
        request: u64,
    },
    RestorePodcast {
        snapshot: super::podcast::Snapshot,
        request: u64,
    },
    Subtitles(String),
    SubtitleModel(String),
    SubtitleVadProfile(crate::config::SubtitleVadProfile),
    SubtitleTranslationMode(Option<crate::config::SubtitleTranslationMode>),
    SubtitleTranslationDirection(crate::config::SubtitleTranslationDirection),
    SubtitleSync {
        mode: Option<crate::config::SubtitleSyncMode>,
        enable_subtitles: bool,
    },
    SubtitleSyncDelay(u8),
    LocateEpisode {
        id: String,
        request: u64,
        limit: usize,
    },
    LocatePlaying {
        uuid: String,
        request: u64,
        limit: usize,
    },
    Mute,
    SetLanguage(String),
    Facets {
        selected: usize,
        prefix: String,
    },
    Backups(String),
    Station(crate::service::StationCommand),
    Search(Filter, u64),
    Play(String),
    PlayRecording(String),
    DeleteRecording {
        id: String,
        index_only: bool,
    },
    OpenRecordings,
    Random(Filter),
    Favorite(String, bool),
    ToggleFavorite(String),
    Pause,
    Stop,
    Volume(u8),
    AdjustVolume(i32),
    RecordToggle,
    RecordStop,
    Record {
        uuid: Option<String>,
        duration: Option<Duration>,
        dir: Option<PathBuf>,
    },
    Sync(bool),
    Cancel,
    Recordings(Filter, u64),
    Info(String, u64),
    Refresh,
    Doctor,
}

pub(super) enum Parsed {
    PodcastMenu,
    PodcastCurrent,
    SubtitleHistory,
    SubtitlePanel,
    SubtitleFollow,
    Mouse(bool),
    HelpText(String),
    Worker(Command),
    Search(Filter),
    Source(Source, crate::cli::Page),
    Focus(Focus),
    Help,
    Quit,
}

pub(super) const COMPLETIONS: &[&str] = &[
    "subtitles",
    "subtitles transcribe",
    "subtitles import",
    "subtitles fetch",
    "subtitles cancel",
    "subtitles on",
    "subtitles off",
    "subtitles toggle",
    "subtitles sync",
    "subtitles sync delayed",
    "subtitles sync off",
    "subtitles sync toggle",
    "subtitles history",
    "subtitles panel",
    "subtitles follow",
    "subtitles clear",
    "subtitles retry",
    "subtitles translate toggle",
    "subtitles translate off",
    "subtitles translate bilingual",
    "subtitles translate translated",
    "subtitles translate direction auto",
    "subtitles translate direction en-zh",
    "subtitles translate direction zh-en",
    "set subtitles.model sensevoice-small-int8",
    "set subtitles.model sensevoice-small-yue-int8",
    "set subtitles.model qwen3-asr-0.6b-int8",
    "set subtitles.sync off",
    "set subtitles.sync delayed",
    "set subtitles.sync_delay_secs 8",
    "set subtitles.vad_profile standard",
    "set subtitles.vad_profile high-recall",
    "set subtitles.translation.mode off",
    "set subtitles.translation.mode bilingual",
    "set subtitles.translation.mode translated",
    "set subtitles.translation.direction auto",
    "set subtitles.translation.direction en-zh",
    "set subtitles.translation.direction zh-en",
    "sync",
    "refresh",
    "sync-cancel",
    "search",
    "play",
    "random",
    "pause",
    "mute",
    "set language en",
    "set language zh-CN",
    "set mouse true",
    "set mouse false",
    "stop",
    "volume",
    "record",
    "record stop",
    "podcast current",
    "podcast browse",
    "podcast charts",
    "podcast categories",
    "podcast library",
    "podcast save",
    "podcast dismiss",
    "podcast mark-batch",
    "podcast resume",
    "podcast relative",
    "podcast chapters",
    "podcast bookmarks",
    "podcast bookmark",
    "podcast bookmark-edit",
    "podcast settings",
    "podcast jump",
    "podcast sleep",
    "podcast queue start",
    "podcast queue next",
    "podcast list",
    "podcast episodes",
    "podcast add",
    "podcast preview",
    "podcast search",
    "podcast discover",
    "podcast refresh",
    "podcast unsubscribe",
    "podcast play",
    "podcast mark",
    "podcast download",
    "podcast subtitles",
    "podcast downloads list",
    "podcast downloads stats",
    "podcast downloads pause",
    "podcast downloads resume",
    "podcast downloads cancel",
    "podcast downloads remove",
    "podcast queue list",
    "podcast queue add",
    "podcast queue remove",
    "podcast queue move",
    "podcast queue clear",
    "podcast queue play",
    "podcast import",
    "podcast export",
    "podcast seek",
    "podcast speed",
    "podcast auto-next",
    "recordings list",
    "recordings play",
    "recordings remove",
    "open recordings",
    "favorites list",
    "favorites add",
    "favorites remove",
    "history",
    "explore",
    "info",
    "current",
    "station add",
    "station list",
    "station edit",
    "station remove",
    "station backups",
    "doctor",
    "help",
    "quit",
    "focus map",
    "focus sources",
    "focus list",
    "focus details",
    "focus player",
    "focus activity",
];

pub(super) fn parse(
    line: &str,
    selected: Option<&Station>,
    current: Option<&Station>,
    filter: &Filter,
) -> Result<Parsed> {
    let mut words = shell_words::split(line)?;
    let Some(name) = words.first().cloned() else {
        bail!(crate::t!("command_empty"));
    };
    let selected_id = || {
        selected
            .map(|s| s.stationuuid.clone())
            .ok_or_else(|| anyhow::anyhow!(crate::t!("command_need_station")))
    };
    match name.as_str() {
        "podcast" if words.get(1).map(String::as_str) == Some("current") && words.len() == 2 => {
            return Ok(Parsed::PodcastCurrent);
        }
        "podcast" if words.len() == 1 => return Ok(Parsed::PodcastMenu),
        "subtitles" => {
            return match words.get(1).map(String::as_str) {
                None => Ok(Parsed::PodcastMenu),
                Some("transcribe" | "fetch") if words.len() == 2 => Ok(Parsed::Worker(
                    Command::CurrentPodcast(crate::podcast::Action::Subtitles {
                        id: String::new(),
                        file: None,
                        transcribe: words[1] == "transcribe",
                    }),
                )),
                Some("import") if words.len() == 3 => Ok(Parsed::Worker(Command::CurrentPodcast(
                    crate::podcast::Action::Subtitles {
                        id: String::new(),
                        file: Some(PathBuf::from(&words[2])),
                        transcribe: false,
                    },
                ))),
                Some("panel") if words.len() == 2 => Ok(Parsed::SubtitlePanel),
                Some("follow") if words.len() == 2 => Ok(Parsed::SubtitleFollow),
                Some("history") if words.len() == 2 => Ok(Parsed::SubtitleHistory),
                Some("on" | "off" | "toggle" | "clear" | "retry" | "cancel")
                    if words.len() == 2 =>
                {
                    Ok(Parsed::Worker(Command::Subtitles(words[1].clone())))
                }
                Some("sync") if words.len() == 2 => Ok(Parsed::Worker(Command::SubtitleSync {
                    mode: None,
                    enable_subtitles: true,
                })),
                Some("sync") if words.len() == 3 => match words[2].as_str() {
                    "delayed" | "on" => Ok(Parsed::Worker(Command::SubtitleSync {
                        mode: Some(crate::config::SubtitleSyncMode::Delayed),
                        enable_subtitles: true,
                    })),
                    "off" => Ok(Parsed::Worker(Command::SubtitleSync {
                        mode: Some(crate::config::SubtitleSyncMode::Off),
                        enable_subtitles: false,
                    })),
                    "toggle" => Ok(Parsed::Worker(Command::SubtitleSync {
                        mode: None,
                        enable_subtitles: true,
                    })),
                    _ => bail!(crate::t!("subtitle_usage")),
                },
                Some("translate") if words.len() == 2 => {
                    Ok(Parsed::Worker(Command::SubtitleTranslationMode(None)))
                }
                Some("translate") if words.len() == 3 => match words[2].as_str() {
                    "off" => Ok(Parsed::Worker(Command::SubtitleTranslationMode(Some(
                        crate::config::SubtitleTranslationMode::Off,
                    )))),
                    "bilingual" => Ok(Parsed::Worker(Command::SubtitleTranslationMode(Some(
                        crate::config::SubtitleTranslationMode::Bilingual,
                    )))),
                    "translated" => Ok(Parsed::Worker(Command::SubtitleTranslationMode(Some(
                        crate::config::SubtitleTranslationMode::Translated,
                    )))),
                    "toggle" => Ok(Parsed::Worker(Command::SubtitleTranslationMode(None))),
                    _ => bail!(crate::t!("subtitle_usage")),
                },
                Some("translate")
                    if words.len() == 4 && matches!(words[2].as_str(), "direction" | "dir") =>
                {
                    let dir = match words[3].as_str() {
                        "auto" => crate::config::SubtitleTranslationDirection::Auto,
                        "en-zh" => crate::config::SubtitleTranslationDirection::EnZh,
                        "zh-en" => crate::config::SubtitleTranslationDirection::ZhEn,
                        _ => bail!(crate::t!("subtitle_usage")),
                    };
                    Ok(Parsed::Worker(Command::SubtitleTranslationDirection(dir)))
                }
                _ => bail!(crate::t!("subtitle_usage")),
            };
        }
        "refresh" if words.len() == 1 => return Ok(Parsed::Worker(Command::Refresh)),
        "open" if words.get(1).map(String::as_str) == Some("recordings") && words.len() == 2 => {
            return Ok(Parsed::Worker(Command::OpenRecordings));
        }
        "current" if words.len() == 1 => {
            return Ok(Parsed::Worker(Command::Info(
                current
                    .ok_or_else(|| anyhow::anyhow!(crate::t!("command_nothing_playing")))?
                    .stationuuid
                    .clone(),
                0,
            )));
        }
        "q" | "quit" if words.len() == 1 => return Ok(Parsed::Quit),
        "help" if words.len() == 1 => return Ok(Parsed::Help),
        "help" => {
            let mut root = Cli::command();
            let mut selected = &mut root;
            for word in &words[1..] {
                selected = selected.find_subcommand_mut(word).ok_or_else(|| {
                    anyhow::anyhow!(crate::t!("command_unknown_help", "word" => word))
                })?;
            }
            return Ok(Parsed::HelpText(selected.render_long_help().to_string()));
        }
        "set" if words.len() == 3 => match words[1].as_str() {
            "subtitles.model" => {
                return Ok(Parsed::Worker(Command::SubtitleModel(words[2].clone())));
            }
            "subtitles.sync" => {
                let mode = match words[2].as_str() {
                    "off" => crate::config::SubtitleSyncMode::Off,
                    "delayed" => crate::config::SubtitleSyncMode::Delayed,
                    _ => bail!(crate::t!("command_usage_set")),
                };
                return Ok(Parsed::Worker(Command::SubtitleSync {
                    mode: Some(mode),
                    enable_subtitles: false,
                }));
            }
            "subtitles.sync_delay_secs" => {
                let delay = words[2]
                    .parse::<u8>()
                    .ok()
                    .filter(|n| (4..=20).contains(n))
                    .ok_or_else(|| anyhow::anyhow!(crate::t!("command_usage_set")))?;
                return Ok(Parsed::Worker(Command::SubtitleSyncDelay(delay)));
            }
            "subtitles.vad_profile" => {
                let profile = match words[2].as_str() {
                    "standard" => crate::config::SubtitleVadProfile::Standard,
                    "high-recall" => crate::config::SubtitleVadProfile::HighRecall,
                    _ => bail!(crate::t!("command_usage_set")),
                };
                return Ok(Parsed::Worker(Command::SubtitleVadProfile(profile)));
            }
            "subtitles.translation.mode" => {
                let mode = match words[2].as_str() {
                    "off" => crate::config::SubtitleTranslationMode::Off,
                    "bilingual" => crate::config::SubtitleTranslationMode::Bilingual,
                    "translated" => crate::config::SubtitleTranslationMode::Translated,
                    _ => bail!(crate::t!("command_usage_set")),
                };
                return Ok(Parsed::Worker(Command::SubtitleTranslationMode(Some(mode))));
            }
            "subtitles.translation.direction" => {
                let dir = match words[2].as_str() {
                    "auto" => crate::config::SubtitleTranslationDirection::Auto,
                    "en-zh" => crate::config::SubtitleTranslationDirection::EnZh,
                    "zh-en" => crate::config::SubtitleTranslationDirection::ZhEn,
                    _ => bail!(crate::t!("command_usage_set")),
                };
                return Ok(Parsed::Worker(Command::SubtitleTranslationDirection(dir)));
            }
            "language" if matches!(words[2].as_str(), "en" | "zh-CN") => {
                return Ok(Parsed::Worker(Command::SetLanguage(words[2].clone())));
            }
            "mouse" if matches!(words[2].as_str(), "true" | "false") => {
                return Ok(Parsed::Mouse(words[2] == "true"));
            }
            _ => bail!(crate::t!("command_usage_set")),
        },
        "sync-cancel" if words.len() == 1 => return Ok(Parsed::Worker(Command::Cancel)),
        "pause" if words.len() == 1 => return Ok(Parsed::Worker(Command::Pause)),
        "mute" if words.len() == 1 => return Ok(Parsed::Worker(Command::Mute)),
        "stop" if words.len() == 1 => return Ok(Parsed::Worker(Command::Stop)),
        "volume" => {
            let value = words
                .get(1)
                .filter(|_| words.len() == 2)
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|n| *n <= 100)
                .ok_or_else(|| anyhow::anyhow!(crate::t!("command_usage_volume")))?;
            return Ok(Parsed::Worker(Command::Volume(value)));
        }
        "explore" if words.len() == 1 => {
            return Ok(Parsed::Source(
                Source::Explore,
                crate::cli::Page {
                    limit: 100,
                    offset: 0,
                    all: false,
                },
            ));
        }
        "focus" => {
            let panel = match words
                .get(1)
                .map(String::as_str)
                .filter(|_| words.len() == 2)
            {
                Some("sources" | "1") => Focus::Sources,
                Some("list" | "2") => Focus::List,
                Some("details" | "3") => Focus::Details,
                Some("player" | "4") => Focus::Player,
                Some("activity" | "5") => Focus::Activity,
                Some("map" | "6") => Focus::Map,
                _ => bail!(crate::t!("command_usage_focus")),
            };
            return Ok(Parsed::Focus(panel));
        }
        "record" if words.get(1).is_some_and(|s| s == "stop") && words.len() == 2 => {
            return Ok(Parsed::Worker(Command::RecordStop));
        }
        "random" if words.len() == 1 => return Ok(Parsed::Worker(Command::Random(filter.clone()))),
        "play" | "info" if words.len() == 1 => words.push(selected_id()?),
        "favorites" if words.len() == 2 && matches!(words[1].as_str(), "add" | "remove") => {
            words.push(selected_id()?)
        }
        _ => {}
    }
    // Record without UUID targets the actual playing source, including an active backup.
    let current_record =
        name == "record" && (words.len() == 1 || words.get(1).is_some_and(|s| s.starts_with('-')));
    if current_record {
        words.insert(
            1,
            current
                .map(|s| s.stationuuid.clone())
                .ok_or_else(|| anyhow::anyhow!(crate::t!("command_nothing_playing_uuid")))?,
        );
    }
    // The CLI retains explicit IDs; the TUI resolves omitted episode targets
    // against its live player, never persisted last-played preferences.
    let current_podcast = if name == "podcast" {
        match words.get(1).map(String::as_str) {
            Some(
                "play" | "download" | "subtitles" | "chapters" | "bookmarks" | "bookmark" | "save"
                | "dismiss",
            ) if words.len() == 2 || words[2].starts_with('-') => {
                words.insert(2, "@current".into());
                true
            }
            Some("mark")
                if words.len() == 3 && matches!(words[2].as_str(), "played" | "unplayed") =>
            {
                words.insert(2, "@current".into());
                true
            }
            Some("queue") if words.len() == 3 && matches!(words[2].as_str(), "add" | "remove") => {
                words.push("@current".into());
                true
            }
            Some("downloads")
                if words.len() == 3
                    && matches!(words[2].as_str(), "pause" | "resume" | "cancel" | "remove") =>
            {
                words.push("@current".into());
                true
            }
            _ => false,
        }
    } else {
        false
    };
    let cli = Cli::try_parse_from(std::iter::once("radio".to_owned()).chain(words))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Global process/config flags have no meaning inside an existing session.
    if cli.config.is_some()
        || cli.lang.is_some()
        || cli.data_dir.is_some()
        || cli.api_url.is_some()
        || cli.json
        || cli.json_v2
    {
        bail!(crate::t!("command_process_options"));
    }
    let parsed = match cli.command {
        Some(Action::Podcast {
            action: crate::podcast::Action::Add { url },
        }) => Parsed::Worker(Command::Podcast(crate::podcast::Action::Preview { url })),
        Some(Action::Podcast { action }) if current_podcast => {
            Parsed::Worker(Command::CurrentPodcast(action))
        }
        Some(Action::Podcast { action }) => Parsed::Worker(Command::Podcast(action)),
        Some(Action::Sync { accept_shrink }) => Parsed::Worker(Command::Sync(accept_shrink)),
        Some(Action::Search(search)) => Parsed::Search(search.filter()),
        Some(Action::Play { uuid, .. }) => Parsed::Worker(Command::Play(uuid)),
        Some(Action::Random(search)) => Parsed::Worker(Command::Random(search.filter())),
        Some(Action::Info { uuid }) => Parsed::Worker(Command::Info(uuid, 0)),
        Some(Action::History(page)) => Parsed::Source(Source::History, page),
        Some(Action::Favorites { action }) => match action {
            crate::cli::Favorite::List(page) => Parsed::Source(Source::Favorites, page),
            crate::cli::Favorite::Add { uuid } => Parsed::Worker(Command::Favorite(uuid, true)),
            crate::cli::Favorite::Remove { uuid } => Parsed::Worker(Command::Favorite(uuid, false)),
        },
        Some(Action::Recordings {
            action: crate::cli::RecordingAction::List(page),
        }) => Parsed::Source(Source::Recordings, page),
        Some(Action::Recordings {
            action: crate::cli::RecordingAction::Play { id },
        }) => Parsed::Worker(Command::PlayRecording(id)),
        Some(Action::Recordings {
            action: crate::cli::RecordingAction::Remove { id, index_only },
        }) => Parsed::Worker(Command::DeleteRecording { id, index_only }),
        Some(Action::Recordings {
            action: crate::cli::RecordingAction::Open,
        }) => Parsed::Worker(Command::OpenRecordings),
        Some(Action::Record {
            uuid,
            duration,
            until: None,
            id: None,
            output_dir,
        }) => Parsed::Worker(Command::Record {
            uuid: (!current_record).then_some(uuid),
            duration,
            dir: output_dir,
        }),
        Some(Action::Doctor) => Parsed::Worker(Command::Doctor),
        Some(Action::Station { action }) => match action.into_request() {
            crate::cli::StationRequest::List(page) => {
                if page.all {
                    bail!(crate::t!("command_paging"));
                }
                Parsed::Search(Filter {
                    custom: true,
                    limit: usize::from(page.limit),
                    offset: page.offset,
                    ..Filter::default()
                })
            }
            crate::cli::StationRequest::Change(command) => {
                Parsed::Worker(Command::Station(command))
            }
        },
        _ => bail!(crate::t!("command_unknown")),
    };
    if matches!(&parsed, Parsed::Source(_, page) if page.all) {
        bail!(crate::t!("command_paging"));
    }
    Ok(parsed)
}

pub(super) fn completion_candidates(
    text: &str,
    stations: &[String],
    recordings: &[String],
) -> Vec<String> {
    let mut result: Vec<String> = COMPLETIONS
        .iter()
        .filter(|s| s.starts_with(text))
        .map(|s| (*s).into())
        .collect();
    let Ok(words) = shell_words::split(text) else {
        return result;
    };
    let Some(command) = words.first().map(String::as_str) else {
        return result;
    };
    let start = text
        .char_indices()
        .rfind(|&(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let base = &text[..start];
    let prefix = &text[start..];
    let mut values: Vec<String> = vec![];
    let preceding = if prefix.is_empty() {
        words.last()
    } else {
        words.iter().rev().nth(1)
    }
    .map(String::as_str);
    if command == "podcast" && preceding == Some("--category") {
        values.extend(
            crate::podcast::directory::CATEGORIES
                .iter()
                .map(|(_, slug, _, _)| (*slug).into()),
        );
    } else if preceding == Some("--duration") {
        values.extend(["10m", "30m", "1h"].map(String::from));
    } else if preceding == Some("--sort") {
        values.extend(["name", "bitrate", "votes", "clickcount", "random"].map(String::from));
    } else {
        let options: &[&str] = match command {
            "podcast" if words.get(1).is_some_and(|s| s == "charts") => {
                &["--country", "--category", "--limit", "--random"]
            }
            "podcast"
                if words
                    .get(1)
                    .is_some_and(|s| matches!(s.as_str(), "browse" | "categories" | "search")) =>
            {
                &["--country"]
            }
            "record" => &["--duration", "--output-dir"],
            "search" | "random" => &[
                "--country",
                "--language",
                "--tag",
                "--min-bitrate",
                "--limit",
                "--offset",
                "--sort",
            ],
            "station" if words.get(1).map(String::as_str) == Some("add") => &["--backup-url"],
            "station" if words.get(1).map(String::as_str) == Some("edit") => {
                &["--name", "--url", "--backup-url"]
            }
            "station" if words.get(1).map(String::as_str) == Some("remove") => {
                &["--keep-references"]
            }
            "station" if words.get(1).map(String::as_str) == Some("backups") => {
                &["--add", "--remove"]
            }
            "recordings" if words.get(1).map(String::as_str) == Some("remove") => &["--index-only"],
            "history" | "favorites" | "recordings" => &["--limit", "--offset"],
            _ => &[],
        };
        values.extend(options.iter().map(|s| (*s).into()));
        if matches!(command, "record" | "play" | "info")
            && words.len() <= if prefix.is_empty() { 1 } else { 2 }
        {
            values.extend_from_slice(stations);
        }
        if command == "recordings"
            && matches!(words.get(1).map(String::as_str), Some("play" | "remove"))
        {
            values.extend_from_slice(recordings);
        }
        if text == "station add " {
            values.push("'Station name' https://example.com/live".into());
        }
    }
    result.extend(
        values
            .into_iter()
            .filter(|value| value.starts_with(prefix))
            .map(|value| format!("{base}{value}")),
    );
    let mut unique = std::collections::HashSet::new();
    result.retain(|candidate| unique.insert(candidate.clone()));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_invalidates_earlier_playback_and_recording_starts_but_allows_later_ones() {
        let (sender, receiver) = channel(16);
        sender.send(Command::Play("station-a".into())).unwrap();
        sender.send(Command::PlayRecording("rec-1".into())).unwrap();
        sender.send(Command::Random(Filter::default())).unwrap();
        sender.send(Command::PlayOpenedEpisode(0)).unwrap();
        sender
            .send(Command::ShowPodcastSubtitles("ep-1".into()))
            .unwrap();
        sender
            .send(Command::Podcast(crate::podcast::Action::Play {
                id: "ep-1".into(),
                from_start: false,
                speed: None,
            }))
            .unwrap();
        sender
            .send(Command::Podcast(crate::podcast::Action::Resume))
            .unwrap();
        sender
            .send(Command::Podcast(crate::podcast::Action::Jump {
                id: "ep-1".into(),
                time: "00:10".into(),
            }))
            .unwrap();
        sender
            .send(Command::Podcast(crate::podcast::Action::Queue {
                action: crate::podcast::QueueAction::Start {
                    id: "ep-1".into(),
                    auto_next: false,
                },
            }))
            .unwrap();
        sender
            .send(Command::Podcast(crate::podcast::Action::Queue {
                action: crate::podcast::QueueAction::Play { auto_next: true },
            }))
            .unwrap();
        sender
            .send(Command::Record {
                uuid: None,
                duration: None,
                dir: None,
            })
            .unwrap();
        sender.send(Command::RecordToggle).unwrap();
        sender.send(Command::Search(Filter::default(), 7)).unwrap();
        sender.send(Command::Stop).unwrap();
        sender.send(Command::Play("station-b".into())).unwrap();

        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(50)),
            Ok(Command::Stop)
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(50)),
            Ok(Command::Search(_, 7))
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(50)),
            Ok(Command::Play(ref id)) if id == "station-b"
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
    }

    #[test]
    fn record_stop_invalidates_earlier_recording_starts_without_cancelling_playback() {
        let (sender, receiver) = channel(16);
        sender.send(Command::Play("station-a".into())).unwrap();
        sender
            .send(Command::Record {
                uuid: None,
                duration: None,
                dir: None,
            })
            .unwrap();
        sender.send(Command::RecordToggle).unwrap();
        sender.send(Command::RecordStop).unwrap();
        sender
            .send(Command::Record {
                uuid: Some("station-a".into()),
                duration: None,
                dir: None,
            })
            .unwrap();

        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(50)),
            Ok(Command::RecordStop)
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(50)),
            Ok(Command::Play(ref id)) if id == "station-a"
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(50)),
            Ok(Command::Record {
                uuid: Some(ref id),
                ..
            }) if id == "station-a"
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn stop_remains_responsive_under_full_normal_backlog() {
        let (sender, receiver) = channel(4);
        for i in 0..4 {
            sender
                .try_send(Command::Play(format!("station-{i}")))
                .unwrap();
        }
        assert!(sender.try_send(Command::Play("overflow".into())).is_err());
        sender.try_send(Command::Stop).unwrap();
        // Evicting invalidated starts frees capacity immediately for a new start.
        sender.try_send(Command::Play("station-b".into())).unwrap();

        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(20)),
            Ok(Command::Stop)
        ));
        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(20)),
            Ok(Command::Play(ref id)) if id == "station-b"
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));

        // RecordStop evicts queued recording starts while preserving unrelated items in order.
        let (sender, receiver) = channel(4);
        sender
            .try_send(Command::Search(Filter::default(), 1))
            .unwrap();
        sender.try_send(Command::RecordToggle).unwrap();
        sender.try_send(Command::Play("station-a".into())).unwrap();
        sender
            .try_send(Command::Record {
                uuid: None,
                duration: None,
                dir: None,
            })
            .unwrap();
        assert!(sender.try_send(Command::Refresh).is_err());
        sender.try_send(Command::RecordStop).unwrap();
        sender.try_send(Command::Refresh).unwrap();

        assert!(matches!(receiver.try_recv(), Ok(Command::RecordStop)));
        assert!(matches!(receiver.try_recv(), Ok(Command::Search(_, 1))));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::Play(ref id)) if id == "station-a"
        ));
        assert!(matches!(receiver.try_recv(), Ok(Command::Refresh)));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn control_arriving_during_recv_timeout_precedes_following_start() {
        for _ in 0..32 {
            // Stop followed immediately by Play(B) while consumer is blocked in recv_timeout.
            let (sender, receiver) = channel(16);
            let consumer = std::thread::spawn(move || {
                let first = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
                let second = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
                (first, second)
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while sender.waiter_count() == 0 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            // Hold the lock across both pushes to deterministically test the
            // simultaneous wake case, and also test back-to-back unlocked sends.
            sender.send(Command::Stop).unwrap();
            sender.send(Command::Play("station-b".into())).unwrap();
            let (first, second) = consumer.join().unwrap();
            assert!(matches!(first, Command::Stop));
            assert!(matches!(second, Command::Play(ref id) if id == "station-b"));

            // RecordStop followed immediately by Record while consumer is blocked.
            let (sender, receiver) = channel(16);
            let consumer = std::thread::spawn(move || {
                let first = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
                let second = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
                (first, second)
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while sender.waiter_count() == 0 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            sender.send(Command::RecordStop).unwrap();
            sender
                .send(Command::Record {
                    uuid: None,
                    duration: None,
                    dir: None,
                })
                .unwrap();
            let (first, second) = consumer.join().unwrap();
            assert!(matches!(first, Command::RecordStop));
            assert!(matches!(second, Command::Record { .. }));
        }

        // Deterministic simultaneous-arrival test: push Stop + Play(B) atomically
        // while consumer is blocked in wait_timeout, verifying control wins and
        // Play(B) is preserved afterward.
        let (sender, receiver) = channel(16);
        let consumer = std::thread::spawn(move || {
            let first = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
            let second = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
            (first, second)
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while sender.waiter_count() == 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        {
            let mut queue = sender.inner.queue.lock().unwrap();
            queue.push(Command::Play("stale-a".into()));
            queue.push(Command::Stop);
            queue.push(Command::Play("fresh-b".into()));
            sender.inner.not_empty.notify_one();
        }
        let (first, second) = consumer.join().unwrap();
        assert!(matches!(first, Command::Stop));
        assert!(matches!(second, Command::Play(ref id) if id == "fresh-b"));
    }
}
