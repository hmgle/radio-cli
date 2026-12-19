use super::state::{Focus, Source};
use crate::{
    cli::{Action, Cli},
    model::{Filter, Station},
};
use anyhow::{Result, bail};
use clap::{CommandFactory, Parser};
use std::{path::PathBuf, time::Duration};

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc::{self, Receiver, Sender, SyncSender},
};
use std::time::Instant;

struct QueuedCommand {
    seq: u64,
    command: Command,
}

#[derive(Default)]
struct ChannelState {
    next_seq: AtomicU64,
    playback_stop_seq: AtomicU64,
    recording_stop_seq: AtomicU64,
}

impl ChannelState {
    fn wrap(&self, command: Command) -> QueuedCommand {
        let seq = self.next_seq.fetch_add(1, Ordering::AcqRel) + 1;
        match &command {
            Command::Stop => {
                self.playback_stop_seq.fetch_max(seq, Ordering::Release);
                self.recording_stop_seq.fetch_max(seq, Ordering::Release);
            }
            Command::RecordStop => {
                self.recording_stop_seq.fetch_max(seq, Ordering::Release);
            }
            _ => {}
        }
        QueuedCommand { seq, command }
    }

    fn is_cancelled(&self, seq: u64, command: &Command) -> bool {
        (starts_playback(command) && seq < self.playback_stop_seq.load(Ordering::Acquire))
            || (starts_recording(command) && seq < self.recording_stop_seq.load(Ordering::Acquire))
    }
}

pub(super) struct CommandSender {
    normal: SyncSender<QueuedCommand>,
    control: Sender<QueuedCommand>,
    state: Arc<ChannelState>,
}
pub(super) struct CommandReceiver {
    normal: Receiver<QueuedCommand>,
    control: Receiver<QueuedCommand>,
    state: Arc<ChannelState>,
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
    let (normal, normal_rx) = mpsc::sync_channel(capacity);
    let (control, control_rx) = mpsc::channel();
    let state = Arc::new(ChannelState::default());
    (
        CommandSender {
            normal,
            control,
            state: state.clone(),
        },
        CommandReceiver {
            normal: normal_rx,
            control: control_rx,
            state,
        },
    )
}
impl CommandSender {
    pub fn try_send(&self, command: Command) -> Result<(), String> {
        let is_priority = priority(&command);
        let item = self.state.wrap(command);
        if is_priority {
            self.control.send(item).map_err(|e| e.to_string())
        } else {
            self.normal.try_send(item).map_err(|e| e.to_string())
        }
    }
    #[cfg(test)]
    pub fn send(&self, command: Command) -> Result<(), String> {
        let is_priority = priority(&command);
        let item = self.state.wrap(command);
        if is_priority {
            self.control.send(item).map_err(|e| e.to_string())
        } else {
            self.normal.send(item).map_err(|e| e.to_string())
        }
    }
}
impl CommandReceiver {
    #[cfg(test)]
    pub fn try_recv(&self) -> Result<Command, mpsc::TryRecvError> {
        loop {
            if let Ok(item) = self.control.try_recv() {
                return Ok(item.command);
            }
            match self.normal.try_recv() {
                Ok(item) if !self.state.is_cancelled(item.seq, &item.command) => {
                    return Ok(item.command);
                }
                Ok(_) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    return self.control.try_recv().map(|item| item.command);
                }
                Err(mpsc::TryRecvError::Empty) => return Err(mpsc::TryRecvError::Empty),
            }
        }
    }
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Command, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(item) = self.control.try_recv() {
                return Ok(item.command);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self
                .normal
                .recv_timeout(remaining.min(Duration::from_millis(10)))
            {
                Ok(item) => {
                    if !self.state.is_cancelled(item.seq, &item.command) {
                        return Ok(item.command);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return self
                        .control
                        .try_recv()
                        .map(|item| item.command)
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected);
                }
                Err(_) if Instant::now() >= deadline => {
                    return Err(mpsc::RecvTimeoutError::Timeout);
                }
                Err(_) => {}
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
    "subtitles history",
    "subtitles panel",
    "subtitles follow",
    "subtitles clear",
    "subtitles retry",
    "set subtitles.model sensevoice-small-int8",
    "set subtitles.model sensevoice-small-yue-int8",
    "set subtitles.model qwen3-asr-0.6b-int8",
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

        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(20)),
            Ok(Command::Stop)
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }
}
