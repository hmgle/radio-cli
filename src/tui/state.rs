use super::{
    command::{self, Command, CommandSender, Parsed},
    worker::View,
};
use crate::model::{Filter, Station};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{layout::Rect, widgets::ListState};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Focus {
    Sources,
    List,
    Details,
    Player,
    Activity,
    Map,
}
impl Focus {
    pub const ALL: [Self; 6] = [
        Self::Sources,
        Self::List,
        Self::Details,
        Self::Player,
        Self::Activity,
        Self::Map,
    ];
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|f| *f == self).unwrap()
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Sources => crate::t!("focus_sources"),
            Self::List => crate::t!("focus_list"),
            Self::Details => crate::t!("focus_details"),
            Self::Player => crate::t!("focus_player"),
            Self::Activity => crate::t!("focus_activity"),
            Self::Map => crate::t!("focus_map"),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Stations,
    Favorites,
    History,
    Recordings,
    Explore,
    Podcasts,
    PodcastDownloads,
    PodcastQueue,
}
impl Source {
    pub fn is_podcast(self) -> bool {
        matches!(
            self,
            Self::Podcasts | Self::PodcastDownloads | Self::PodcastQueue
        )
    }
    pub fn preference(self) -> &'static str {
        match self {
            Self::Stations => "stations",
            Self::Favorites => "favorites",
            Self::History => "history",
            Self::Recordings => "recordings",
            Self::Explore => "explore",
            Self::Podcasts => "podcasts",
            Self::PodcastDownloads => "podcast_downloads",
            Self::PodcastQueue => "podcast_queue",
        }
    }
    pub fn restore(
        store: &crate::store::Store,
        resume: crate::config::ResumeMode,
    ) -> anyhow::Result<Self> {
        if resume == crate::config::ResumeMode::Disabled {
            return Ok(Self::Stations);
        }
        Ok(match store.meta("pref_source")?.as_deref() {
            Some("favorites") => Self::Favorites,
            Some("history") => Self::History,
            Some("recordings") => Self::Recordings,
            Some("explore") => Self::Explore,
            Some("podcasts") => Self::Podcasts,
            Some("podcast_downloads") => Self::PodcastDownloads,
            Some("podcast_queue") => Self::PodcastQueue,
            _ => Self::Stations,
        })
    }
    pub fn initial_filter(
        self,
        store: &crate::store::Store,
        resume: crate::config::ResumeMode,
    ) -> anyhow::Result<(Filter, Option<String>)> {
        let mut filter = Filter {
            favorites: self == Self::Favorites,
            history: self == Self::History,
            recordings: self == Self::Recordings,
            limit: 100,
            ..Filter::default()
        };
        let mut selected = None;
        if resume == crate::config::ResumeMode::Selection
            && self != Self::Recordings
            && !self.is_podcast()
            && let Some(uuid) = store.meta("pref_last_station")?
            && let Some(position) = store.station_position(&uuid, &filter)?
        {
            filter.offset = position / filter.limit * filter.limit;
            selected = Some(uuid);
        }
        Ok((filter, selected))
    }
    pub const ALL: [Self; 8] = [
        Self::Stations,
        Self::Favorites,
        Self::History,
        Self::Recordings,
        Self::Explore,
        Self::Podcasts,
        Self::PodcastDownloads,
        Self::PodcastQueue,
    ];
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap()
    }
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Stations => crate::t!("source_stations_short"),
            Self::Favorites => crate::t!("source_favorites_short"),
            Self::History => crate::t!("source_history_short"),
            Self::Recordings => crate::t!("source_recordings_short"),
            Self::Explore => crate::t!("source_explore_short"),
            Self::Podcasts => crate::t!("podcast_source"),
            Self::PodcastDownloads => crate::t!("podcast_downloads"),
            Self::PodcastQueue => crate::t!("podcast_queue"),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Stations => crate::t!("source_stations"),
            Self::Favorites => crate::t!("source_favorites"),
            Self::History => crate::t!("source_history"),
            Self::Recordings => crate::t!("source_recordings"),
            Self::Explore => crate::t!("source_explore"),
            Self::Podcasts => crate::t!("podcast_source"),
            Self::PodcastDownloads => crate::t!("podcast_downloads"),
            Self::PodcastQueue => crate::t!("podcast_queue"),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Normal,
    Search,
    Command,
}

/// Largest command, search or filter line the editor accepts, in bytes.
const EDITOR_LIMIT: usize = 2048;
/// How long a plain notice stays in place of the context hint.
const MESSAGE_TTL: Duration = Duration::from_secs(4);

/// Wrapped length and visible height of a scrolling text area, as measured by
/// the most recent frame; the scroll offset may never pass `max`.
#[derive(Clone, Copy, Default)]
pub(super) struct ScrollExtent {
    pub total: usize,
    pub visible: usize,
}
impl ScrollExtent {
    pub fn max(self) -> usize {
        self.total.saturating_sub(self.visible)
    }
    /// The 1-based first and last visible line, or `None` when everything fits.
    pub fn span(self, scroll: u16) -> Option<(usize, usize)> {
        (self.max() > 0).then(|| {
            let first = usize::from(scroll).min(self.max());
            (first + 1, (first + self.visible).min(self.total))
        })
    }
}

#[derive(Clone, Copy)]
enum PopupMove {
    Lines(isize),
    Pages(isize),
    Top,
    Bottom,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Remembered {
    Kept,
    WithheldCredentials,
}

#[derive(Default)]
pub(super) struct Editor {
    pub station_ids: Vec<String>,
    pub recording_ids: Vec<String>,
    history_path: Option<std::path::PathBuf>,
    pub text: String,
    /// Byte offset, always at a UTF-8 boundary.
    pub cursor: usize,
    history: VecDeque<String>,
    history_index: Option<usize>,
    draft: String,
    completion: Option<(Vec<String>, usize)>,
}
impl Editor {
    pub fn set(&mut self, text: &str) {
        self.text = text.into();
        self.cursor = self.text.len();
        self.completion = None;
    }
    pub fn begin(&mut self, text: &str) {
        self.set(text);
        self.history_index = None;
        self.draft.clear();
    }
    /// Records a submitted line for Up/Down recall and the history file. A line
    /// holding URL credentials is withheld from both, never rewritten.
    pub fn remember(&mut self) -> anyhow::Result<Remembered> {
        if crate::redact::has_url_credentials(&self.text) {
            return Ok(Remembered::WithheldCredentials);
        }
        if !self.text.trim().is_empty() && self.history.back() != Some(&self.text) {
            self.history.push_back(self.text.clone());
        }
        while self.history.len() > 100 {
            self.history.pop_front();
        }
        self.save_history()?;
        Ok(Remembered::Kept)
    }
    pub fn load_history(&mut self, path: std::path::PathBuf) -> anyhow::Result<()> {
        use std::io::Read;
        self.history_path = Some(path.clone());
        match std::fs::File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(512 * 1024).read_to_end(&mut bytes)?;
                let entries: Vec<String> = serde_json::from_slice(&bytes)?;
                self.history = entries
                    .into_iter()
                    .filter(|s| s.len() <= 4096)
                    .rev()
                    .take(100)
                    .collect();
                self.history.make_contiguous().reverse();
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.history_path = Some(path);
        Ok(())
    }
    fn save_history(&self) -> anyhow::Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let Some(path) = &self.history_path else {
            return Ok(());
        };
        let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> anyhow::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(&serde_json::to_vec(&self.history)?)?;
            std::fs::rename(&temp, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(temp);
        }
        result
    }
    pub fn key(&mut self, key: KeyEvent, command: bool) {
        if command && matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.complete(key.code == KeyCode::BackTab);
            return;
        }
        self.completion = None;
        match key.code {
            KeyCode::Left => self.cursor = super::text::prev_boundary(&self.text, self.cursor),
            KeyCode::Right => self.cursor = super::text::next_boundary(&self.text, self.cursor),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => self.cursor = 0,
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor = self.text.len()
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => self.set(""),
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let prefix = &self.text[..self.cursor];
                let end = prefix
                    .trim_end()
                    .char_indices()
                    .rev()
                    .find(|(_, c)| c.is_whitespace())
                    .map(|(i, c)| i + c.len_utf8())
                    .unwrap_or(0);
                self.text.drain(end..self.cursor);
                self.cursor = end;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                let start = super::text::prev_boundary(&self.text, self.cursor);
                self.text.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Delete => {
                let end = super::text::next_boundary(&self.text, self.cursor);
                self.text.drain(self.cursor..end);
            }
            KeyCode::Up if command => {
                if self.history.is_empty() {
                    return;
                }
                let index = match self.history_index {
                    Some(i) => i.saturating_sub(1),
                    None => {
                        self.draft = self.text.clone();
                        self.history.len() - 1
                    }
                };
                self.history_index = Some(index);
                let value = self.history[index].clone();
                self.set(&value);
            }
            KeyCode::Down if command => {
                if let Some(index) = self.history_index {
                    let value = if index + 1 < self.history.len() {
                        self.history_index = Some(index + 1);
                        self.history[index + 1].clone()
                    } else {
                        self.history_index = None;
                        self.draft.clone()
                    };
                    self.set(&value);
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control()
                    && self.text.len() < EDITOR_LIMIT =>
            {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            _ => {}
        }
    }
    /// Insert pasted text at the cursor. Line breaks and tabs become spaces so a
    /// paste can never submit the line, other control characters are dropped,
    /// and the result honors the same size limit as typing.
    pub fn paste(&mut self, text: &str) {
        let mut clean = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' => {
                    chars.next_if_eq(&'\n');
                    clean.push(' ');
                }
                '\n' | '\t' => clean.push(' '),
                c if c.is_control() => {}
                c => clean.push(c),
            }
            if clean.len() >= EDITOR_LIMIT {
                break;
            }
        }
        let room = EDITOR_LIMIT.saturating_sub(self.text.len());
        let clean = super::text::prefix_bytes(&clean, room);
        if clean.is_empty() {
            return;
        }
        self.completion = None;
        self.text.insert_str(self.cursor, clean);
        self.cursor += clean.len();
    }
    fn complete(&mut self, reverse: bool) {
        if let Some((choices, index)) = &mut self.completion {
            *index = if reverse {
                (*index + choices.len() - 1) % choices.len()
            } else {
                (*index + 1) % choices.len()
            };
            self.text = choices[*index].clone();
            self.cursor = self.text.len();
            return;
        }
        if self.cursor != self.text.len() {
            return;
        }
        let choices =
            command::completion_candidates(&self.text, &self.station_ids, &self.recording_ids);
        if choices.is_empty() {
            return;
        }
        let index = if reverse { choices.len() - 1 } else { 0 };
        self.text = choices[index].clone();
        self.cursor = self.text.len();
        self.completion = Some((choices, index));
    }
}

pub(super) struct Confirmation {
    command: Command,
    pub id: String,
    pub summary: String,
    pub scope: &'static str,
    pub error: String,
}
impl Confirmation {
    fn new(command: Command, view: &View) -> Option<Self> {
        let (id, summary, scope) = match &command {
            Command::DeleteRecording { id, index_only } => (
                id.clone(),
                view.recordings
                    .iter()
                    .find(|r| &r.id == id)
                    .map(|r| r.station_name.as_str()),
                if *index_only {
                    crate::t!("confirm_index_scope")
                } else {
                    crate::t!("confirm_recording_scope")
                },
            ),
            Command::Station(crate::service::StationCommand::Remove {
                uuid,
                keep_references,
            }) => (
                uuid.clone(),
                view.rows
                    .iter()
                    .chain(view.inspected.iter())
                    .chain(view.status.station.iter())
                    .find(|s| &s.stationuuid == uuid)
                    .map(|s| s.name.as_str()),
                if *keep_references {
                    crate::t!("confirm_station_keep_scope")
                } else {
                    crate::t!("confirm_station_scope")
                },
            ),
            Command::Podcast(crate::podcast::Action::MarkBatch { ids, .. }) => {
                return Some(Self {
                    command: command.clone(),
                    id: ids
                        .iter()
                        .take(8)
                        .map(|id| {
                            view.podcast_items
                                .iter()
                                .find(|i| i.id == *id)
                                .map(|i| i.title.as_str())
                                .unwrap_or(id)
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    summary: crate::t!("podcast_bulk_count", "count" => ids.len()),
                    scope: crate::t!("podcast_bulk_scope"),
                    error: String::new(),
                });
            }
            Command::Podcast(crate::podcast::Action::BookmarkEdit { id, note: None }) => {
                (id.clone(), None, crate::t!("podcast_bookmark_remove"))
            }
            Command::Podcast(crate::podcast::Action::Unsubscribe { id }) => {
                (id.clone(), None, crate::t!("podcast_unsubscribe_scope"))
            }
            Command::Podcast(crate::podcast::Action::Downloads {
                action: crate::podcast::DownloadAction::Remove { id },
            }) => (id.clone(), None, crate::t!("podcast_remove_scope")),
            Command::Podcast(crate::podcast::Action::Queue {
                action: crate::podcast::QueueAction::Clear,
            }) => (String::new(), None, crate::t!("podcast_clear_scope")),
            _ => return None,
        };
        Some(Self {
            command,
            id,
            summary: crate::clean_text(summary.unwrap_or_default()),
            scope,
            error: String::new(),
        })
    }
    fn command(&self) -> Command {
        self.command.clone()
    }
}

/// Where the list was when `/` opened the search box, so Esc can put it back.
struct SearchOrigin {
    filter: Filter,
    selected_id: Option<String>,
    index: usize,
    edited: bool,
}

/// Where a source's list was when the user switched away from it; kept for the
/// session only and unrelated to the `resume` setting.
struct SourcePosition {
    filter: Filter,
    selected_id: Option<String>,
}

#[derive(Clone)]
struct PlaybackOrigin {
    opened_feed: bool,
    source: Source,
    feed: Option<String>,
    filter: Filter,
    selected_id: Option<String>,
    list: ListState,
    collection: Option<crate::podcast::LibraryQuery>,
    snapshot: Option<super::podcast::Snapshot>,
}
enum PendingJump {
    Station { request: u64, uuid: String },
    Episode { request: u64, id: String },
}

enum PageIntent {
    Navigate,
    LoadCurrent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenedFeedView {
    Hidden,
    Waiting,
    Showing,
}

pub(super) struct App {
    pub opened_feed_view: OpenedFeedView,
    podcast_sequence: u64,
    playback_origin: Option<(PlaybackOrigin, Focus)>,
    pub podcast_feed: Option<String>,
    pub podcast_selected: std::collections::BTreeSet<String>,
    podcast_selected_titles: std::collections::HashMap<String, String>,
    podcast_stack: Vec<PlaybackOrigin>,
    podcast_positions: std::collections::HashMap<
        String,
        (Filter, ListState, Option<crate::podcast::LibraryQuery>),
    >,
    pub podcast_collection: Option<crate::podcast::LibraryQuery>,
    // Updated at submission so queued commands already invalidate old rows.
    podcast_request: Option<u64>,
    podcast_directory: Option<crate::podcast::Action>,
    podcast_directory_input: bool,
    pub map: super::map::State,
    last_click: Option<(Instant, u16, u16, String, u64)>,
    pub jump_binding: String,
    jump_progress: usize,
    jump_last: Option<Instant>,
    catalog_request: u64,
    jump_request: u64,
    pending_jump: Option<PendingJump>,
    jump_selection: Option<String>,
    pub mouse_enabled: bool,
    pub clipboard: Option<String>,
    pub filter_input: Editor,
    pub theme: crate::config::Theme,
    pub artwork: super::artwork::ImageState,
    pub details_cache: std::cell::RefCell<super::render::DetailsCache>,
    pub recording_error_expanded: bool,
    pub confirmation: Option<Confirmation>,
    pub podcast_menu: Option<super::podcast::Menu>,
    pub podcast_input_target: Option<(String, String)>,
    pub focus: Focus,
    pub source: Source,
    pub mode: Mode,
    pub filter: Filter,
    pub list: ListState,
    pub editor: Editor,
    pub message: String,
    message_clock: Option<(String, Instant)>,
    pub search_due: Option<Instant>,
    search_origin: Option<SearchOrigin>,
    pub filter_edit: Option<(usize, [String; 4])>,
    pub facet_index: Option<usize>,
    pub facet_prefix: String,
    backups_request: Option<(String, u64, Instant, u32)>,
    facets_request: Option<(usize, String)>,
    facet_due: Option<Instant>,
    pub help: bool,
    pub subtitle_history: bool,
    pub subtitle_follow: bool,
    pub help_content: Option<String>,
    pub help_title: Option<&'static str>,
    pub help_scroll: u16,
    pub popup: ScrollExtent,
    pub details_scroll: u16,
    pub subtitle_details: bool,
    pub subtitle_details_follow: bool,
    pub subtitle_scroll: usize,
    pub subtitle_cache: std::cell::RefCell<super::render::SubtitleCache>,
    pub inspect_info: bool,
    pub inspect_playing: bool,
    pub info_request: u64,
    pub activity_scroll: u16,
    activity_anchor: Option<u64>,
    activity_seen_scroll: u16,
    activity_tail: u64,
    pub activity_new: u64,
    pub activity_removed: bool,
    pub rects: [Rect; 6],
    pub filter_summary: Rect,
    pub source_rows: [Rect; 8],
    positions: [Option<SourcePosition>; 8],
    pub quit: bool,
    pub too_small: bool,
    size: (u16, u16),
    pub dismissed_error: u64,
    pending_nav: Option<(char, Instant)>,
    rows_revision: u64,
    selected_id: Option<String>,
    restore_selection: Option<String>,
}
impl Default for App {
    fn default() -> Self {
        let mut list = ListState::default();
        list.select(Some(0));
        Self {
            opened_feed_view: OpenedFeedView::Hidden,
            podcast_sequence: 0,
            playback_origin: None,
            map: Default::default(),
            last_click: None,
            jump_binding: "''".into(),
            jump_progress: 0,
            jump_last: None,
            catalog_request: 0,
            jump_request: 0,
            pending_jump: None,
            jump_selection: None,
            mouse_enabled: true,
            clipboard: None,
            filter_input: Editor::default(),
            confirmation: None,
            podcast_menu: None,
            podcast_input_target: None,
            theme: crate::config::Theme::Default,
            artwork: Default::default(),
            details_cache: Default::default(),
            recording_error_expanded: false,
            focus: Focus::List,
            podcast_feed: None,
            podcast_selected: Default::default(),
            podcast_selected_titles: Default::default(),
            podcast_collection: None,
            podcast_stack: Vec::new(),
            podcast_positions: Default::default(),
            podcast_request: None,
            podcast_directory: None,
            podcast_directory_input: false,
            source: Source::Stations,
            mode: Mode::Normal,
            filter: Filter {
                limit: 100,
                ..Filter::default()
            },
            list,
            editor: Editor::default(),
            message: String::new(),
            message_clock: None,
            search_due: None,
            search_origin: None,
            filter_edit: None,
            facet_index: None,
            facet_prefix: String::new(),
            backups_request: None,
            facets_request: None,
            facet_due: None,
            help: false,
            subtitle_history: false,
            subtitle_follow: true,
            help_content: None,
            help_title: None,
            help_scroll: 0,
            popup: ScrollExtent::default(),
            details_scroll: 0,
            subtitle_details: true,
            subtitle_details_follow: true,
            subtitle_scroll: 0,
            subtitle_cache: Default::default(),
            inspect_info: false,
            inspect_playing: false,
            info_request: 0,
            activity_scroll: 0,
            activity_anchor: None,
            activity_seen_scroll: 0,
            activity_tail: 0,
            activity_new: 0,
            activity_removed: false,
            rects: [Rect::default(); 6],
            filter_summary: Rect::default(),
            source_rows: [Rect::default(); 8],
            positions: Default::default(),
            quit: false,
            too_small: false,
            size: (0, 0),
            dismissed_error: 0,
            pending_nav: None,
            rows_revision: 0,
            selected_id: None,
            restore_selection: None,
        }
    }
}
impl App {
    pub fn restore(
        store: &crate::store::Store,
        resume: crate::config::ResumeMode,
    ) -> anyhow::Result<Self> {
        let source = if resume != crate::config::ResumeMode::Disabled
            && store.meta("pref_last_media")?.as_deref() == Some("episode")
        {
            Source::Podcasts
        } else {
            Source::restore(store, resume)?
        };
        let (mut filter, mut restore_selection) = source.initial_filter(store, resume)?;
        let episode = if source == Source::Podcasts && resume != crate::config::ResumeMode::Disabled
        {
            store
                .meta("pref_last_episode")?
                .and_then(|id| store.podcast_episode(&id).ok())
        } else {
            None
        };
        if let Some(e) = &episode
            && let Some(position) = store.podcast_episode_position(&e.feed_id, &e.id)?
        {
            filter.offset = position / filter.limit * filter.limit;
            restore_selection = Some(e.id.clone());
        }
        let podcast_feed = episode.map(|e| e.feed_id);
        Ok(Self {
            source,
            filter,
            podcast_feed,
            search_due: source.is_podcast().then(Instant::now),
            restore_selection,
            ..Self::default()
        })
    }
    pub fn set_rects(&mut self, rects: [Rect; 6]) {
        if self.rects != rects {
            self.last_click = None;
        }
        self.rects = rects;
    }
    /// Moves the text popup within the bounds measured by the last frame. Until a
    /// frame has measured it the bound is open and the renderer clamps afterwards.
    fn move_popup(&mut self, movement: PopupMove) {
        if self.subtitle_history {
            self.subtitle_follow = matches!(movement, PopupMove::Bottom);
        }
        let limit = usize::from(u16::MAX);
        let max = if self.popup.visible == 0 {
            limit
        } else {
            self.popup.max().min(limit)
        };
        let page = isize::try_from(self.popup.visible.max(1)).unwrap_or(isize::MAX);
        let current = usize::from(self.help_scroll);
        let next = match movement {
            PopupMove::Lines(count) => current.saturating_add_signed(count),
            PopupMove::Pages(count) => current.saturating_add_signed(count.saturating_mul(page)),
            PopupMove::Top => 0,
            PopupMove::Bottom => max,
        };
        self.help_scroll = next.min(max) as u16;
    }
    /// Clears an ordinary notice after `MESSAGE_TTL` of being on screen and
    /// reports whether it did. Notices that belong to an open dialog or an
    /// unfinished locate stay until their owner clears them, and the clock only
    /// starts once the notice is actually visible.
    pub fn expire_message(&mut self, now: Instant) -> bool {
        let visible = self.mode == Mode::Normal
            && !self.help
            && !self.too_small
            && self.confirmation.is_none()
            && self.filter_edit.is_none()
            && self.pending_jump.is_none()
            && self.jump_selection.is_none();
        if self.message.is_empty() || !visible {
            self.message_clock = None;
            return false;
        }
        match &self.message_clock {
            Some((text, since)) if *text == self.message => {
                if now.saturating_duration_since(*since) < MESSAGE_TTL {
                    return false;
                }
                self.message.clear();
                self.message_clock = None;
                true
            }
            _ => {
                self.message_clock = Some((self.message.clone(), now));
                false
            }
        }
    }
    pub fn update_size(&mut self, width: u16, height: u16) {
        if self.size != (width, height) {
            self.last_click = None;
            self.rects = [Rect::default(); 6];
            self.source_rows = [Rect::default(); 8];
            self.filter_summary = Rect::default();
            self.size = (width, height);
        }
        self.too_small = width < 40 || height < 16;
        if self.too_small {
            self.confirmation = None;
            self.podcast_menu = None;
            self.message.clear();
            // Preserve editor/filter drafts and deferred searches until visible.
            self.pending_nav = None;
            self.jump_progress = 0;
            self.jump_last = None;
            self.last_click = None;
        }
    }

    pub fn selected<'a>(&self, view: &'a View) -> Option<&'a Station> {
        if self.source == Source::Recordings || self.source.is_podcast() {
            None
        } else {
            view.stations_for(&self.filter)
                .get(self.list.selected().unwrap_or(0))
        }
    }
    pub fn podcast_items<'a>(&self, view: &'a View) -> Vec<&'a super::podcast::Item> {
        let rows = if self.showing_opened_feed() {
            view.opened_feed
                .as_ref()
                .map_or(&[][..], |feed| feed.items.as_slice())
        } else {
            view.podcast_items.as_slice()
        };
        rows.iter()
            .filter(|i| {
                // Feed and episode pages have already been filtered before
                // pagination. Other podcast views return their full lists.
                matches!(i.kind.as_str(), "feed" | "episode") && self.source == Source::Podcasts
                    || self.filter.query.is_empty()
                    || i.title
                        .to_lowercase()
                        .contains(&self.filter.query.to_lowercase())
            })
            .collect()
    }
    pub fn length(&self, view: &View) -> usize {
        if self.source.is_podcast() {
            return self.podcast_items(view).len();
        }
        if self.source == Source::Recordings {
            view.recordings_for(&self.filter).len()
        } else {
            view.stations_for(&self.filter).len()
        }
    }
    fn list_ready(&self, view: &View) -> bool {
        if self.showing_opened_feed() {
            return true;
        }
        if self.source.is_podcast() {
            if self
                .podcast_request
                .is_some_and(|request| view.podcast_request != Some(request))
            {
                return false;
            }
            view.podcast_page.as_ref().is_some_and(|action| {
                use crate::podcast::{Action, DownloadAction, QueueAction};
                match (self.source, action) {
                    (
                        Source::Podcasts,
                        Action::Search { .. }
                        | Action::Discover { .. }
                        | Action::Preview { .. }
                        | Action::Add { .. }
                        | Action::Chapters { .. }
                        | Action::Bookmarks { .. },
                    ) => self.podcast_feed.is_none(),
                    (
                        Source::Podcasts,
                        Action::Browse { .. } | Action::Categories { .. } | Action::Charts { .. },
                    ) => self.podcast_feed.is_none(),
                    (Source::Podcasts, action) => {
                        super::podcast::page_matches(action, &self.podcast_feed, &self.filter)
                    }
                    (
                        Source::PodcastDownloads,
                        Action::Downloads {
                            action: DownloadAction::List,
                        },
                    )
                    | (
                        Source::PodcastQueue,
                        Action::Queue {
                            action: QueueAction::List,
                        },
                    ) => true,
                    _ => false,
                }
            }) && (!view.podcast_browse || !view.podcast_items.is_empty())
        } else {
            view.page_ready(&self.filter)
        }
    }
    fn next_podcast_request(&mut self) -> u64 {
        self.podcast_sequence = self.podcast_sequence.wrapping_add(1);
        self.podcast_sequence
    }
    fn cancel_feed_wait(&mut self) {
        if self.opened_feed_view == OpenedFeedView::Waiting {
            self.opened_feed_view = OpenedFeedView::Hidden;
        }
    }
    pub(super) fn showing_opened_feed(&self) -> bool {
        self.opened_feed_view == OpenedFeedView::Showing
    }
    fn show_opened_episode(&mut self, index: usize) {
        self.opened_feed_view = OpenedFeedView::Showing;
        self.source = Source::Podcasts;
        self.focus = Focus::List;
        self.filter = Filter {
            limit: self.filter.limit,
            ..Filter::default()
        };
        self.podcast_request = None;
        self.podcast_feed = None;
        self.podcast_collection = None;
        self.podcast_directory = None;
        self.search_due = None;
        self.pending_jump = None;
        self.reset_selection();
        self.list.select(Some(index));
    }

    pub fn reconcile(&mut self, view: &View) {
        if self.opened_feed_view == OpenedFeedView::Waiting
            && let Some(index) = view.opened_index
        {
            self.show_opened_episode(index);
        }
        if let Some(PendingJump::Episode { request, id }) = &self.pending_jump
            && let Some((response, result)) = &view.located_episode
            && request == response
        {
            let id = id.clone();
            self.pending_jump = None;
            match result {
                Ok((feed, offset)) => {
                    self.opened_feed_view = OpenedFeedView::Hidden;
                    self.source = Source::Podcasts;
                    self.podcast_collection = None;
                    self.podcast_directory = None;
                    self.podcast_feed = Some(feed.clone());
                    self.filter = Filter {
                        limit: self.filter.limit,
                        offset: *offset,
                        ..Default::default()
                    };
                    self.reset_selection();
                    self.restore_selection = Some(id);
                    self.focus = Focus::List;
                    self.search_due = Some(Instant::now());
                }
                Err(error) => self.message = crate::clean_text(error),
            }
        }
        if let Some(PendingJump::Station { request, uuid }) = &self.pending_jump
            && let Some(located) = &view.located
            && *request == located.request
        {
            let uuid = uuid.clone();
            self.pending_jump = None;
            match &located.filter {
                Ok(filter) => {
                    self.show_station_page();
                    self.filter = filter.clone();
                    self.reset_selection();
                    self.jump_selection = Some(uuid);
                    self.rows_revision = u64::MAX;
                    self.search_due = Some(Instant::now());
                    self.message = crate::t!("jump_loading").into();
                }
                Err(error) => self.message = crate::clean_text(error),
            }
        }

        if self.showing_opened_feed() {
            let len = self.length(view);
            self.list
                .select((len > 0).then(|| self.list.selected().unwrap_or(0).min(len - 1)));
            return;
        }
        if self.source.is_podcast() {
            // Pending navigation must not clamp a restored cursor to old rows.
            if self.podcast_request.is_some() && !self.list_ready(view) {
                return;
            }
            if view.podcast_page.as_ref().is_some_and(|action| {
                super::podcast::page_matches(action, &self.podcast_feed, &self.filter)
                    || super::podcast::is_transient(action) && self.list_ready(view)
            }) && let Some(id) = self.restore_selection.take()
            {
                self.selected_id = Some(id.clone());
                self.list
                    .select(view.podcast_items.iter().position(|item| item.id == id));
                if self.message == crate::t!("jump_loading") {
                    self.message.clear();
                }
            }
            if let Some(id) = self.selected_id.as_ref()
                && let Some(index) = view.podcast_items.iter().position(|i| &i.id == id)
            {
                self.list.select(Some(index));
            }
            let len = self.length(view);
            self.list.select(if len == 0 {
                None
            } else {
                Some(self.list.selected().unwrap_or(0).min(len - 1))
            });
            if self.list_ready(view) {
                self.selected_id = self.selection_id(view);
            }
            return;
        }
        // Refreshes can replace a clamped page before the UI observes it.
        // Each explicit search has one identity across all its refreshes.
        let current_page =
            self.search_due.is_none() && view.catalog_page_returned(self.catalog_request);
        if current_page
            && view.filter.offset < self.filter.offset
            && (Filter {
                offset: view.filter.offset,
                ..self.filter.clone()
            }) == view.filter
        {
            self.filter.offset = view.filter.offset;
            if self.jump_selection.is_none() {
                self.reset_selection();
            }
        }
        if let Some((selected, values)) = &self.filter_edit
            && *selected < 3
            && self.facet_index.is_some()
        {
            self.facet_index =
                matching_facets(&view.facets[*selected], &self.facet_prefix, *selected == 0)
                    .iter()
                    .position(|facet| facet.value == values[*selected]);
        }

        if self.jump_selection.is_some() {
            if !current_page || view.filter != self.filter {
                return;
            }
            let uuid = self.jump_selection.take().unwrap();
            if let Some(index) = view.rows.iter().position(|row| row.stationuuid == uuid) {
                self.list.select(Some(index));
                self.selected_id = Some(uuid);
                if self.message == crate::t!("jump_loading") {
                    self.message = located_notice(view);
                }
            } else {
                self.message = crate::t!("jump_unavailable").into();
            }
        }
        let len = self.length(view);
        if !self.source.is_podcast() && !view.page_ready(&self.filter) {
            return;
        }
        let revision = if self.source == Source::Recordings {
            view.recordings_revision
        } else {
            view.rows_revision
        };
        if revision != self.rows_revision {
            if let Some(id) = &self.selected_id
                && let Some(i) = if self.source == Source::Recordings {
                    view.recordings.iter().position(|r| &r.id == id)
                } else {
                    view.rows.iter().position(|s| &s.stationuuid == id)
                }
            {
                self.list.select(Some(i));
            }
            self.rows_revision = revision;
        }
        self.list.select(if len == 0 {
            None
        } else {
            Some(self.list.selected().unwrap_or(0).min(len - 1))
        });
        if view.rows_revision > 0
            && let Some(uuid) = self.restore_selection.take()
            && let Some(index) = view.rows.iter().position(|row| row.stationuuid == uuid)
        {
            self.list.select(Some(index));
        }
        self.selected_id = self.selection_id(view);
    }
    fn selection_id(&self, view: &View) -> Option<String> {
        if self.source.is_podcast() {
            return self
                .podcast_items(view)
                .get(self.list.selected().unwrap_or(0))
                // Search and discovery rows have no local ID. Preserve their
                // index rather than restoring every row to the first empty ID.
                .and_then(|item| match item.opened_index {
                    Some(index) => Some(format!("opened:{index}")),
                    None => (!item.id.is_empty()).then(|| item.id.clone()),
                });
        }
        if self.source == Source::Recordings {
            view.recordings_for(&self.filter)
                .get(self.list.selected().unwrap_or(0))
                .map(|r| r.id.clone())
        } else {
            self.selected(view).map(|s| s.stationuuid.clone())
        }
    }
    pub fn request_selected_backups(&mut self, view: &View, sender: &CommandSender) {
        if !self.too_small {
            self.request_selected_backups_at(view, sender, Instant::now());
        }
    }
    pub(super) fn request_selected_backups_at(
        &mut self,
        view: &View,
        sender: &CommandSender,
        now: Instant,
    ) {
        let station = if self.inspect_info && view.inspected_request == self.info_request {
            view.inspected.as_ref()
        } else {
            self.selected(view)
        };
        if let Some(station) = station {
            let request = (station.stationuuid.clone(), view.rows_revision);
            let previous = self
                .backups_request
                .as_ref()
                .filter(|(uuid, revision, _, _)| (uuid, *revision) == (&request.0, request.1));
            let attempt = previous.map_or(0, |(_, _, _, attempt)| attempt.saturating_add(1));
            if !view.backups.contains_key(&station.stationuuid)
                && previous.is_none_or(|(uuid, _, sent, previous_attempt)| {
                    // Back off persistent storage failures, up to one query per 30s.
                    let delay = Duration::from_secs((2_u64 << (*previous_attempt).min(4)).min(30));
                    view.backups_errors.contains_key(uuid)
                        && now.saturating_duration_since(*sent) >= delay
                })
                && self.send(sender, Command::Backups(station.stationuuid.clone()))
            {
                self.backups_request = Some((request.0, request.1, now, attempt));
            }
        }
    }
    pub fn facet_candidates<'a>(
        &self,
        view: &'a View,
        selected: usize,
    ) -> Vec<&'a crate::model::Facet> {
        matching_facets(&view.facets[selected], &self.facet_prefix, selected == 0)
    }
    pub fn request_facets(&mut self, sender: &CommandSender) {
        if self.too_small {
            return;
        }
        let Some((selected, _)) = &self.filter_edit else {
            return;
        };
        if *selected >= 3 || self.facet_due.is_some_and(|due| Instant::now() < due) {
            return;
        }
        let request = (*selected, self.facet_prefix.trim().to_lowercase());
        if self.facets_request.as_ref() != Some(&request)
            && self.send(
                sender,
                Command::Facets {
                    selected: request.0,
                    prefix: request.1.clone(),
                },
            )
        {
            self.facets_request = Some(request);
            self.facet_due = None;
        }
    }
    pub(super) fn backups_pending(&self, uuid: &str, revision: u64) -> bool {
        self.backups_request
            .as_ref()
            .is_some_and(|(id, rev, _, _)| id == uuid && *rev == revision)
    }
    fn request_info(&mut self, uuid: String, playing: bool, sender: &CommandSender) {
        self.info_request = self.info_request.wrapping_add(1);
        self.inspect_info = self.send(sender, Command::Info(uuid, self.info_request));
        self.inspect_playing = playing;
        self.subtitle_details = false;
        self.focus = Focus::Details;
        self.details_scroll = 0;
    }
    fn send(&mut self, sender: &CommandSender, command: Command) -> bool {
        self.submit(sender, command, PageIntent::Navigate)
    }
    fn submit(&mut self, sender: &CommandSender, command: Command, intent: PageIntent) -> bool {
        let mut podcast_request = None;
        let mut directory = None;
        let command = match command {
            Command::Podcast(action) if super::podcast::is_browse(&action) => {
                let request = self.next_podcast_request();
                podcast_request = Some(request);
                directory = Some(super::podcast::is_transient(&action).then(|| action.clone()));
                Command::PodcastRequest { action, request }
            }
            command => command,
        };
        let browsing = matches!(
            command,
            Command::PodcastRequest { .. }
                | Command::Search(..)
                | Command::Recordings(..)
                | Command::RestorePodcast { .. }
        );
        match sender.try_send(command) {
            Ok(()) => {
                if browsing {
                    self.cancel_feed_wait();
                    match intent {
                        PageIntent::Navigate => self.cancel_jump(),
                        PageIntent::LoadCurrent => self.pending_jump = None,
                    }
                }
                if let Some(request) = podcast_request {
                    self.opened_feed_view = OpenedFeedView::Hidden;
                    self.podcast_request = Some(request);
                }
                if let Some(directory) = directory {
                    self.podcast_directory = directory;
                }
                true
            }
            Err(error) => {
                self.message = crate::t!("command_submit_failed", "detail" => error);
                false
            }
        }
    }
    pub fn flush_search(&mut self, sender: &CommandSender) {
        if self.showing_opened_feed() {
            self.search_due = None;
            return;
        }
        if self.too_small {
            return;
        }
        let next_request = self.catalog_request.wrapping_add(1);
        let command = if self.source.is_podcast() {
            if let Some(action) = self
                .podcast_directory
                .clone()
                .filter(|_| self.source == Source::Podcasts && self.podcast_feed.is_none())
            {
                Command::Podcast(action)
            } else if let Some(mut options) = self.podcast_collection.clone() {
                options.query = self.filter.query.clone();
                options.page.offset = self.filter.offset;
                options.page.limit = self.filter.limit as u16;
                Command::Podcast(crate::podcast::Action::Library { options })
            } else {
                Command::Podcast(super::podcast::browse(
                    self.source,
                    &self.podcast_feed,
                    &self.filter.query,
                    self.filter.offset,
                    self.filter.limit,
                ))
            }
        } else if self.source == Source::Recordings {
            Command::Recordings(self.filter.clone(), next_request)
        } else {
            Command::Search(self.filter.clone(), next_request)
        };
        // Loading the page returned by a lookup must preserve its target row.
        if self.submit(sender, command, PageIntent::LoadCurrent) {
            if !self.source.is_podcast() {
                self.catalog_request = next_request;
            }
            self.search_due = None;
        } else {
            self.search_due = Some(Instant::now() + Duration::from_millis(200));
        }
    }
    fn open_podcast_menu(&mut self, view: &View, selected: bool) {
        if selected
            && self.source.is_podcast()
            && self.list_ready(view)
            && let Some(item) = self
                .podcast_items(view)
                .get(self.list.selected().unwrap_or(0))
                .copied()
            && item.kind == "bookmark"
        {
            self.podcast_menu = Some(super::podcast::Menu {
                id: item.id.clone(),
                title: item.title.clone(),
                current: false,
                selected: 0,
                rows: vec![],
                actions: vec![44, 45],
                bookmark_id: item.bookmark_id.clone(),
                feed_id: None,
            });
            return;
        }
        let target = if !selected && view.status.playing() {
            view.status
                .episode
                .as_ref()
                .map(|e| (e.id.clone(), e.title.clone(), true))
        } else {
            None
        };
        let target = target.or_else(|| {
            if !self.source.is_podcast() || !self.list_ready(view) {
                return None;
            }
            self.podcast_items(view)
                .get(self.list.selected().unwrap_or(0))
                .filter(|i| matches!(i.kind.as_str(), "episode" | "download"))
                .map(|i| (i.id.clone(), i.title.clone(), false))
        });
        if let Some((id, title, current)) = target {
            let item = view.podcast_items.iter().find(|i| i.id == id);
            let mut actions: Vec<_> = (0..44)
                .filter(|n| ![30, 31, 32].contains(n))
                .chain(46..49)
                .collect();
            if let Some(item) = item {
                actions.retain(|n| match n {
                    3 => !matches!(
                        item.download_state.as_deref(),
                        Some("complete" | "queued" | "downloading")
                    ),
                    4 => !item.queued,
                    10 | 34 | 35 => {
                        item.queued && (self.source == Source::PodcastQueue || *n == 10)
                    }
                    11 => matches!(
                        item.download_state.as_deref(),
                        Some("queued" | "downloading")
                    ),
                    12 => matches!(
                        item.download_state.as_deref(),
                        Some("paused" | "cancelled" | "failed")
                    ),
                    13 => !item.saved,
                    14 => item.saved,
                    36 => matches!(
                        item.download_state.as_deref(),
                        Some("queued" | "downloading" | "paused")
                    ),
                    37 => item
                        .download_state
                        .as_deref()
                        .is_some_and(|s| s != "removed"),
                    _ => true,
                });
            } else {
                actions.retain(|n| ![10, 11, 12, 14, 34, 35, 36, 37].contains(n));
            }
            self.help = false;
            self.podcast_menu = Some(super::podcast::Menu {
                id: id.clone(),
                title,
                current,
                selected: 0,
                rows: vec![],
                feed_id: view
                    .status
                    .episode
                    .as_ref()
                    .filter(|e| e.id == id)
                    .map(|e| e.feed_id.clone())
                    .or_else(|| {
                        self.podcast_items(view)
                            .iter()
                            .find(|i| i.id == id)
                            .and_then(|i| i.feed_id.clone())
                    }),
                bookmark_id: None,
                actions,
            });
        } else if !selected && self.source.is_podcast() {
            let item = self
                .list_ready(view)
                .then(|| self.podcast_items(view))
                .and_then(|items| items.get(self.list.selected().unwrap_or(0)).copied());
            let feed = item.filter(|i| i.kind == "feed");
            self.podcast_menu = Some(super::podcast::Menu {
                id: feed.map(|i| i.id.clone()).unwrap_or_default(),
                title: feed
                    .map(|i| i.title.clone())
                    .unwrap_or_else(|| crate::t!("podcast_all").into()),
                current: false,
                selected: 0,
                rows: vec![],
                feed_id: feed.map(|i| i.id.clone()),
                bookmark_id: None,
                actions: if feed.is_some() {
                    vec![
                        46, 47, 48, 30, 31, 32, 15, 16, 17, 18, 19, 33, 39, 40, 41, 42, 43,
                    ]
                } else {
                    vec![46, 47, 48, 15, 16, 17, 18, 19, 33, 38, 39, 40, 41, 42, 43]
                },
            });
        } else {
            self.message = crate::t!("podcast_current_required").into();
        }
    }
    fn podcast_menu_key(&mut self, key: KeyEvent, view: &View, sender: &CommandSender) {
        let mut menu = self.podcast_menu.take().unwrap();
        let selection = match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return,
            KeyCode::Char(c @ '1'..='9') => Some(c as usize - '1' as usize),
            KeyCode::Enter => Some(menu.selected),
            KeyCode::Up | KeyCode::Char('k') => {
                menu.selected = menu.selected.saturating_sub(1);
                None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                menu.selected = (menu.selected + 1).min(menu.actions.len() - 1);
                None
            }
            _ => None,
        };
        let Some(choice) = selection else {
            self.podcast_menu = Some(menu);
            return;
        };
        let Some(choice) = menu.actions.get(choice).copied() else {
            return;
        };
        use crate::podcast::{Action, QueueAction};
        if (46..49).contains(&choice) {
            let country = self.discovery_country();
            self.push_podcast_origin(view);
            self.editor.begin(&format!(
                "podcast {} --country {}{}",
                ["browse", "categories", "charts"][choice - 46],
                shell_words::quote(&country),
                if choice == 48 { " --random" } else { "" }
            ));
            self.run_line(view, sender);
            return;
        }
        if choice == 1 && menu.current {
            self.show_subtitle_panel();
        }
        if choice == 7 {
            self.locate_episode(menu.id, view, sender);
            return;
        }
        if (15..=19).contains(&choice) {
            let view_name = ["all", "inbox", "continue", "history", "saved"][choice - 15];
            self.editor.begin(&format!("podcast library {view_name}"));
            self.run_line(view, sender);
            return;
        }
        let command = match choice {
            0 => {
                self.show_subtitle_panel();
                Command::ShowPodcastSubtitles(menu.id.clone())
            }
            1 => Command::Podcast(Action::Subtitles {
                id: menu.id.clone(),
                file: None,
                transcribe: true,
            }),
            2 => {
                self.mode = Mode::Command;
                self.editor.begin("subtitles import ");
                self.podcast_input_target = Some((menu.id, menu.title.clone()));
                self.message =
                    crate::t!("podcast_import_for", "title" => crate::clean_text(&menu.title));
                return;
            }
            3 => Command::Podcast(Action::Download {
                id: menu.id.clone(),
            }),
            4 => Command::Podcast(Action::Queue {
                action: QueueAction::Add {
                    id: menu.id.clone(),
                },
            }),
            5 => Command::Podcast(Action::Play {
                id: menu.id.clone(),
                from_start: true,
                speed: None,
            }),
            6 => Command::CancelPodcastSubtitles(menu.id.clone()),
            8 => Command::Podcast(Action::Mark {
                id: menu.id.clone(),
                state: "played".into(),
            }),
            9 => Command::Podcast(Action::Mark {
                id: menu.id.clone(),
                state: "unplayed".into(),
            }),
            10 => Command::Podcast(Action::Queue {
                action: QueueAction::Remove {
                    id: menu.id.clone(),
                },
            }),
            11 => Command::Podcast(Action::Downloads {
                action: crate::podcast::DownloadAction::Pause {
                    id: menu.id.clone(),
                },
            }),
            12 => Command::Podcast(Action::Downloads {
                action: crate::podcast::DownloadAction::Resume {
                    id: menu.id.clone(),
                },
            }),
            44 => {
                self.mode = Mode::Command;
                self.editor.begin(&format!(
                    "podcast bookmark-edit {} --note ",
                    menu.bookmark_id.as_deref().unwrap_or("")
                ));
                return;
            }
            45 => Command::Podcast(Action::BookmarkEdit {
                id: menu.bookmark_id.clone().unwrap_or_default(),
                note: None,
            }),
            30 => Command::Podcast(Action::Refresh {
                id: menu.feed_id.clone(),
            }),
            31 | 33 | 39..=42 => {
                let prefix = match choice {
                    31 => format!(
                        "podcast settings {} ",
                        menu.feed_id.as_deref().unwrap_or(&menu.id)
                    ),
                    33 => format!(
                        "podcast library all{} --status ",
                        menu.feed_id
                            .as_ref()
                            .map(|f| format!(" --feed {f}"))
                            .unwrap_or_default()
                    ),
                    39 => "podcast import ".into(),
                    40 => "podcast export ".into(),
                    41 => "podcast search ".into(),
                    _ => "podcast add ".into(),
                };
                self.mode = Mode::Command;
                self.editor.begin(&prefix);
                return;
            }
            32 => Command::Podcast(Action::Unsubscribe {
                id: menu.feed_id.clone().unwrap_or_else(|| menu.id.clone()),
            }),
            34 | 35 => Command::Podcast(Action::Queue {
                action: QueueAction::MoveAdjacent {
                    id: menu.id.clone(),
                    up: choice == 34,
                },
            }),
            36 => Command::Podcast(Action::Downloads {
                action: crate::podcast::DownloadAction::Cancel {
                    id: menu.id.clone(),
                },
            }),
            37 => Command::Podcast(Action::Downloads {
                action: crate::podcast::DownloadAction::Remove {
                    id: menu.id.clone(),
                },
            }),
            38 => Command::Podcast(Action::Queue {
                action: QueueAction::Clear,
            }),
            43 => Command::Podcast(Action::Refresh { id: None }),
            20 | 21 => {
                self.push_podcast_origin(view);
                self.source = Source::Podcasts;
                self.podcast_feed = None;
                self.podcast_collection = None;
                self.filter.query.clear();
                self.filter.offset = 0;
                self.reset_selection();
                self.focus = Focus::List;
                Command::Podcast(if choice == 20 {
                    Action::Chapters {
                        id: menu.id.clone(),
                    }
                } else {
                    Action::Bookmarks {
                        id: menu.id.clone(),
                    }
                })
            }
            22 if !menu.current => {
                self.mode = Mode::Command;
                self.editor
                    .begin(&format!("podcast bookmark {} --time ", menu.id));
                return;
            }
            22 => Command::Podcast(Action::Bookmark {
                id: menu.id.clone(),
                time: None,
                note: String::new(),
            }),
            23..=25 => Command::Podcast(Action::Sleep {
                value: ["30", "end", "off"][choice - 23].into(),
            }),
            26 => Command::Podcast(Action::Queue {
                action: QueueAction::Next {
                    id: menu.id.clone(),
                    after: None,
                },
            }),
            27 | 28 => Command::Podcast(Action::AutoNext {
                state: if choice == 27 { "on" } else { "off" }.into(),
            }),
            29 => {
                self.mode = Mode::Command;
                self.editor.begin("podcast speed ");
                return;
            }
            13 => Command::Podcast(Action::Save {
                id: menu.id.clone(),
                remove: false,
            }),
            14 => Command::Podcast(Action::Save {
                id: menu.id.clone(),
                remove: true,
            }),
            _ => return,
        };
        if matches!(
            &command,
            Command::Podcast(
                Action::Unsubscribe { .. }
                    | Action::BookmarkEdit { note: None, .. }
                    | Action::Downloads {
                        action: crate::podcast::DownloadAction::Remove { .. }
                    }
                    | Action::Queue {
                        action: QueueAction::Clear
                    }
            )
        ) {
            self.confirmation = Confirmation::new(command, view);
            return;
        }
        if self.send(sender, command) {
            self.message =
                crate::t!("podcast_action_for", "title" => crate::clean_text(&menu.title));
        } else {
            self.podcast_menu = Some(menu);
        }
    }
    fn show_subtitle_panel(&mut self) {
        self.subtitle_details = true;
        self.subtitle_details_follow = true;
        self.inspect_info = false;
        self.focus = Focus::Details;
    }

    fn remember_podcast(&mut self) {
        if let Some(feed) = &self.podcast_feed {
            self.podcast_positions.insert(
                feed.clone(),
                (
                    self.filter.clone(),
                    self.list,
                    self.podcast_collection.clone(),
                ),
            );
        }
    }
    fn browsing_origin(&self, view: &View) -> PlaybackOrigin {
        let snapshot = self
            .source
            .is_podcast()
            .then_some(())
            .filter(|_| !self.showing_opened_feed() && self.list_ready(view))
            .and(view.podcast_page.as_ref())
            .filter(|action| super::podcast::is_transient(action))
            .map(|action| super::podcast::Snapshot {
                action: action.clone(),
                items: view.podcast_items.clone(),
                total: view.podcast_total,
                title: view.podcast_feed_title.clone(),
            });
        PlaybackOrigin {
            opened_feed: self.showing_opened_feed(),
            source: self.source,
            feed: self.podcast_feed.clone(),
            filter: self.filter.clone(),
            list: self.list,
            selected_id: self.selection_id(view),
            collection: self.podcast_collection.clone(),
            snapshot,
        }
    }
    fn discovery_country(&self) -> String {
        let country = |action: &crate::podcast::Action| match action {
            crate::podcast::Action::Browse { country }
            | crate::podcast::Action::Categories { country }
            | crate::podcast::Action::Charts { country, .. }
            | crate::podcast::Action::Search { country, .. } => Some(country.clone()),
            _ => None,
        };
        self.podcast_directory
            .as_ref()
            .and_then(country)
            .or_else(|| {
                self.podcast_stack
                    .iter()
                    .rev()
                    .filter_map(|origin| origin.snapshot.as_ref())
                    .find_map(|snapshot| country(&snapshot.action))
            })
            .unwrap_or_default()
    }
    fn push_podcast_origin(&mut self, view: &View) {
        // Keep memory bounded even across long directory browsing sessions.
        if self.podcast_stack.len() == 32 {
            self.podcast_stack.remove(0);
        }
        self.podcast_stack.push(self.browsing_origin(view));
    }
    fn restore_origin(&mut self, origin: PlaybackOrigin, sender: &CommandSender) -> bool {
        if let Some(snapshot) = origin.snapshot {
            let action = snapshot.action.clone();
            let request = self.next_podcast_request();
            if !self.send(sender, Command::RestorePodcast { snapshot, request }) {
                return false;
            }
            self.podcast_request = Some(request);
            self.podcast_directory = Some(action);
            self.search_due = None;
        } else {
            self.podcast_directory = None;
            self.search_due = (!origin.opened_feed).then(Instant::now);
        }
        self.opened_feed_view = if origin.opened_feed {
            OpenedFeedView::Showing
        } else {
            OpenedFeedView::Hidden
        };
        if origin.opened_feed {
            self.podcast_request = None;
        }
        self.cancel_jump();
        self.source = origin.source;
        self.podcast_feed = origin.feed;
        self.filter = origin.filter;
        self.list = origin.list;
        self.selected_id = None;
        self.restore_selection = origin.selected_id;
        self.podcast_collection = origin.collection;
        self.focus = Focus::List;
        self.inspect_info = false;
        self.details_scroll = 0;
        if self.search_due.is_some() {
            self.flush_search(sender);
        }
        true
    }
    fn activate_podcast(&mut self, view: &View, sender: &CommandSender) {
        if !self.list_ready(view) {
            return;
        }
        if let Some(item) = self
            .podcast_items(view)
            .get(self.list.selected().unwrap_or(0))
            .copied()
            .cloned()
        {
            if let Some(line) = &item.command {
                if item.input {
                    self.podcast_directory_input = true;
                    self.editor.begin(line);
                    self.mode = Mode::Command;
                } else {
                    self.push_podcast_origin(view);
                    self.editor.begin(line);
                    self.run_line(view, sender);
                }
                return;
            }
            if let Some(index) = item.opened_index {
                self.send(sender, Command::PlayOpenedEpisode(index));
                return;
            }
            let kind = if item.local_feed_id.is_some() {
                "feed"
            } else {
                item.kind.as_str()
            };
            let action = match kind {
                "feed" => {
                    let id = item
                        .local_feed_id
                        .clone()
                        .unwrap_or_else(|| item.id.clone());
                    let sort = item.sort.clone();
                    self.push_podcast_origin(view);
                    self.podcast_directory = None;
                    self.podcast_feed = Some(id.clone());
                    self.filter.query.clear();
                    self.filter.offset = 0;
                    self.reset_selection();
                    self.podcast_collection = sort.map(|sort| crate::podcast::LibraryQuery {
                        feed: Some(id.clone()),
                        sort,
                        ..Default::default()
                    });
                    if let Some((filter, list, collection)) =
                        self.podcast_positions.get(&id).cloned()
                    {
                        self.filter = filter;
                        self.list = list;
                        self.podcast_collection = collection;
                    }
                    self.flush_search(sender);
                    return;
                }
                "chapter" | "bookmark" => crate::podcast::Action::Jump {
                    id: item.id.clone(),
                    time: format!("{}", item.position_ms.unwrap_or(0) as f64 / 1000.),
                },
                "episode" if self.source == Source::PodcastQueue => crate::podcast::Action::Queue {
                    action: crate::podcast::QueueAction::Start {
                        id: item.id.clone(),
                        auto_next: false,
                    },
                },
                "episode" | "download" => crate::podcast::Action::Play {
                    id: item.id.clone(),
                    from_start: false,
                    speed: None,
                },
                "url" => {
                    if item.url.is_empty() {
                        self.message = crate::t!("podcast_no_public_feed").into();
                        return;
                    }
                    self.push_podcast_origin(view);
                    self.filter.query.clear();
                    self.filter.offset = 0;
                    self.reset_selection();
                    crate::podcast::Action::Preview {
                        url: item.url.clone(),
                    }
                }
                "preview" => crate::podcast::Action::Add {
                    url: item.url.clone(),
                },
                _ => return,
            };
            self.send(sender, Command::Podcast(action));
        }
    }

    fn reset_selection(&mut self) {
        self.restore_selection = None;
        self.jump_selection = None;
        self.list = ListState::default().with_selected(Some(0));
        self.selected_id = None;
        self.details_scroll = 0;
        self.inspect_info = false;
    }

    fn cancel_jump(&mut self) {
        self.pending_jump = None;
        self.jump_selection = None;
        self.restore_selection = None;
        self.playback_origin = None;
        if self.message == crate::t!("jump_loading") {
            self.message.clear();
        }
    }

    fn begin_filter_edit(&mut self) {
        self.cancel_feed_wait();
        if self.pending_jump.is_some()
            || self.jump_selection.is_some()
            || self.playback_origin.is_some()
        {
            self.cancel_jump();
        }
    }

    fn clear_filters(&mut self, sender: &CommandSender) {
        if let Some(options) = self.podcast_collection.as_mut() {
            options.status = "all".into();
            options.downloaded = false;
        }
        self.filter = Filter {
            geo: self.filter.geo,
            favorites: self.source == Source::Favorites,
            history: self.source == Source::History,
            recordings: self.source == Source::Recordings,
            limit: self.filter.limit,
            sort: self.filter.sort,
            ..Filter::default()
        };
        self.filter_edit = None;
        self.reset_selection();
        self.flush_search(sender);
        self.message = crate::t!("filters_cleared").into();
    }
    fn switch_source(
        &mut self,
        source: Source,
        page: Option<crate::cli::Page>,
        sender: &CommandSender,
    ) {
        self.remember_podcast();
        if self.showing_opened_feed() {
            self.filter.query.clear();
        }
        self.opened_feed_view = OpenedFeedView::Hidden;
        self.cancel_jump();
        self.positions[self.source.index()] = Some(SourcePosition {
            filter: self.filter.clone(),
            selected_id: self.selected_id.clone(),
        });
        if let Some(country) = self.map.country_origin.take() {
            self.filter.country = country;
        }
        self.source = source;
        self.podcast_directory = None;
        self.podcast_collection = None;
        self.podcast_feed = None;
        self.filter.geo = if source == Source::Explore {
            Some(crate::geo::GeoFilter::Cell(self.map.cell()))
        } else {
            None
        };
        if source == Source::Explore && self.focus != Focus::Sources {
            self.focus = Focus::Map;
        } else if self.focus == Focus::Map {
            self.focus = Focus::List;
        }
        self.map.chooser = false;
        self.filter.favorites = source == Source::Favorites;
        self.filter.history = source == Source::History;
        self.filter.recordings = source == Source::Recordings;
        // An explicit page starts at its first row; otherwise the source comes
        // back where it was, as long as it is still the same query.
        let mut remembered = None;
        match page {
            Some(page) => {
                self.filter.offset = page.offset;
                self.filter.limit = usize::from(page.limit);
            }
            None => {
                remembered = self.positions[source.index()].take().filter(|saved| {
                    let same = |filter: &Filter| Filter {
                        offset: 0,
                        ..filter.clone()
                    };
                    same(&saved.filter) == same(&self.filter)
                });
                self.filter.offset = remembered.as_ref().map_or(0, |saved| saved.filter.offset);
            }
        }
        self.selected_id = remembered.and_then(|saved| saved.selected_id);
        self.list = ListState::default().with_selected(Some(0));
        // The first page to arrive looks the row up by its ID, even if the
        // revision counter happens to match the previous source's.
        self.rows_revision = u64::MAX;
        self.details_scroll = 0;
        self.inspect_info = false;
        self.flush_search(sender);
    }
    fn focus_direction(&mut self, dx: i32, dy: i32) {
        if self.rects[Focus::List.index()] == self.rects[Focus::Details.index()] && dy == 0 {
            match (self.focus, dx) {
                (Focus::List, 1) => {
                    self.focus = Focus::Details;
                    return;
                }
                (Focus::Details, -1) => {
                    self.focus = Focus::List;
                    return;
                }
                _ => {}
            }
        }
        let origin = self.rects[self.focus.index()];
        let x = i32::from(origin.x) * 2 + i32::from(origin.width);
        let y = i32::from(origin.y) * 2 + i32::from(origin.height);
        if let Some((_, focus)) = Focus::ALL
            .iter()
            .filter(|f| **f != self.focus)
            .filter(|f| {
                if self.source == Source::Explore {
                    // Details replace the map only while explicitly focused.
                    **f != if self.focus == Focus::Details {
                        Focus::Map
                    } else {
                        Focus::Details
                    }
                } else {
                    **f != Focus::Map
                }
            })
            .filter_map(|f| {
                let rect = self.rects[f.index()];
                let a = i32::from(rect.x) * 2 + i32::from(rect.width) - x;
                let b = i32::from(rect.y) * 2 + i32::from(rect.height) - y;
                // A wide player/activity panel can have its center to the right
                // of the list, but it is above/below it rather than beside it.
                let forward = match (dx, dy) {
                    (1, 0) => i32::from(rect.x) - i32::from(origin.right()),
                    (-1, 0) => i32::from(origin.x) - i32::from(rect.right()),
                    (0, 1) => i32::from(rect.y) - i32::from(origin.bottom()),
                    _ => i32::from(origin.y) - i32::from(rect.bottom()),
                };
                let gap = if dx != 0 {
                    origin.y.saturating_sub(rect.bottom()) + rect.y.saturating_sub(origin.bottom())
                } else {
                    origin.x.saturating_sub(rect.right()) + rect.x.saturating_sub(origin.right())
                };
                let lateral = (a * dy - b * dx).abs();
                (forward >= 0 && rect.width > 0 && rect.height > 0)
                    .then_some(((gap, forward, lateral), *f))
            })
            .min_by_key(|(distance, _)| *distance)
        {
            self.focus = focus;
        }
    }
    fn move_selection(&mut self, delta: i32, view: &View) {
        match self.focus {
            Focus::Sources | Focus::Map => {}
            Focus::List => {
                // Loading and failed queries have no actionable rows. Keep the
                // last selection identity so recovery can restore it.
                if !self.list_ready(view) || self.length(view) == 0 {
                    return;
                }
                let index = (self.list.selected().unwrap_or(0) as i64 + i64::from(delta))
                    .clamp(0, self.length(view).saturating_sub(1) as i64)
                    as usize;
                self.list.select(Some(index));
                self.selected_id = self.selection_id(view);
                self.details_scroll = 0;
                self.inspect_info = false;
            }
            Focus::Details
                if self.subtitle_details && view.subtitles.enabled && !self.inspect_info =>
            {
                if delta >= 10000 {
                    self.subtitle_details_follow = true;
                } else {
                    self.subtitle_details_follow = false;
                    self.subtitle_scroll = if delta <= -10000 {
                        0
                    } else {
                        self.subtitle_scroll.saturating_add_signed(delta as isize)
                    };
                }
            }
            Focus::Details => {
                self.details_scroll = (i32::from(self.details_scroll) + delta).clamp(0, 4096) as u16
            }
            Focus::Activity => {
                self.activity_scroll =
                    (i32::from(self.activity_scroll) - delta).clamp(0, 199) as u16
            }
            Focus::Player => {}
        }
    }
    /// Scroll the viewport rather than the selection. As in Vim, move the
    /// selected row only when it would otherwise leave the visible area.
    fn scroll_panel(&mut self, delta: i32, view: &View) {
        if self.focus != Focus::List {
            self.move_selection(delta, view);
            return;
        }
        let rect = self.rects[Focus::List.index()];
        let height = usize::from(rect.height.saturating_sub(2));
        let len = self.length(view);
        if !self.list_ready(view) || rect.width <= 2 || height == 0 || len == 0 {
            return;
        }
        // Allow the last row to reach the top, including on short pages.
        let offset = self
            .list
            .offset()
            .saturating_add_signed(delta as isize)
            .min(len - 1);
        if offset == self.list.offset() {
            return;
        }
        *self.list.offset_mut() = offset;
        if let Some(selected) = self.list.selected() {
            let last = offset.saturating_add(height - 1).min(len - 1);
            let index = selected.clamp(offset, last);
            if index != selected {
                self.list.select(Some(index));
                self.selected_id = self.selection_id(view);
                self.details_scroll = 0;
                self.inspect_info = false;
            }
        }
    }
    /// Keep the same end-of-viewport log sequence while new messages arrive.
    pub(super) fn anchor_activity(&mut self, tail: u64, len: usize, visible: usize) {
        if self.activity_scroll == 0 {
            self.activity_anchor = None;
            self.activity_new = 0;
            self.activity_removed = false;
        } else {
            if self.activity_anchor.is_some() {
                self.activity_new += tail.saturating_sub(self.activity_tail);
            }
            if self.activity_anchor.is_none() || self.activity_scroll != self.activity_seen_scroll {
                self.activity_anchor = Some(tail.saturating_sub(u64::from(self.activity_scroll)));
            }
            let first = tail.saturating_sub(len as u64);
            let minimum = first + visible.min(len) as u64;
            let anchor = self.activity_anchor.as_mut().unwrap();
            if *anchor < minimum {
                self.activity_removed = true;
                *anchor = minimum;
            }
            self.activity_scroll = tail.saturating_sub(*anchor).min(u64::from(u16::MAX)) as u16;
        }
        self.activity_tail = tail;
        self.activity_seen_scroll = self.activity_scroll;
    }
    /// Select a visible row or align the selection within the viewport.
    /// Like line scrolling, alignment may leave empty rows below the last item.
    fn viewport(&mut self, key: KeyCode, view: &View, align: bool) {
        if self.focus != Focus::List || !self.list_ready(view) {
            return;
        }
        let height = usize::from(self.rects[Focus::List.index()].height.saturating_sub(2));
        let len = self.length(view);
        if height == 0 || len == 0 {
            return;
        }
        if align {
            let selected = self.list.selected().unwrap_or(0).min(len - 1);
            let above = match key {
                KeyCode::Char('t') => 0,
                KeyCode::Char('b') => height - 1,
                _ => (height - 1) / 2,
            };
            *self.list.offset_mut() = selected.saturating_sub(above);
        } else {
            let first = self.list.offset().min(len - 1);
            let last = (first + height - 1).min(len - 1);
            let index = match key {
                KeyCode::Char('H') => first,
                KeyCode::Char('L') => last,
                _ => first + (last - first) / 2,
            };
            self.list.select(Some(index));
            self.selected_id = self.selection_id(view);
            self.inspect_info = false;
            self.details_scroll = 0;
        }
    }

    fn page(&mut self, forward: bool, view: &View, sender: &CommandSender) {
        if self.focus != Focus::List {
            self.move_selection(if forward { 10 } else { -10 }, view);
            return;
        }
        if !self.list_ready(view) {
            return;
        }
        if self.showing_opened_feed()
            || self.source.is_podcast() && self.podcast_directory.is_some()
        {
            self.move_selection(if forward { 10 } else { -10 }, view);
            return;
        }
        let total = if self.source.is_podcast() {
            view.podcast_total
        } else if self.source == Source::Recordings {
            view.recordings_total
        } else {
            view.total
        };
        let next = self.filter.offset.saturating_add(self.filter.limit);
        if forward && next < total {
            self.filter.offset = next;
        } else if !forward {
            self.filter.offset = self.filter.offset.saturating_sub(self.filter.limit);
        } else {
            return;
        }
        self.reset_selection();
        self.flush_search(sender);
    }
    fn execute_line(&mut self, view: &View, sender: &CommandSender) {
        if self.run_line(view, sender) {
            let notice = crate::t!("history_withheld");
            self.message = if self.message.is_empty() {
                notice.into()
            } else {
                format!("{} · {notice}", self.message)
            };
        }
    }
    /// Runs the command line; returns whether it was kept out of the history
    /// because it contains credentials, so the user can be told why.
    fn run_line(&mut self, view: &View, sender: &CommandSender) -> bool {
        let mut line = self.editor.text.clone();
        if let Ok(mut words) = shell_words::split(&line)
            && words.first().is_some_and(|s| s == "podcast")
            && words.iter().any(|s| s == "--selected")
        {
            if !self.source.is_podcast() || !self.list_ready(view) {
                self.message = crate::t!("podcast_current_required").into();
                return false;
            }
            let Some(item) = self
                .podcast_items(view)
                .get(self.list.selected().unwrap_or(0))
                .copied()
            else {
                self.message = crate::t!("podcast_current_required").into();
                return false;
            };
            let feed_command = words.get(1).is_some_and(|s| {
                matches!(
                    s.as_str(),
                    "unsubscribe" | "settings" | "episodes" | "refresh"
                )
            });
            let id = if feed_command {
                if item.kind == "feed" {
                    Some(item.id.as_str())
                } else {
                    item.local_feed_id.as_deref()
                }
            } else {
                Some(item.id.as_str())
            };
            let Some(id) = id.filter(|id| !id.is_empty()) else {
                self.message = crate::t!("podcast_library_selection_required").into();
                return false;
            };
            words.retain(|s| s != "--selected");
            let index = if words
                .get(1)
                .is_some_and(|s| matches!(s.as_str(), "queue" | "downloads"))
            {
                3
            } else {
                2
            };
            if words.len() < index {
                self.message = crate::t!("podcast_current_required").into();
                return false;
            }
            words.insert(index, id.to_owned());
            line = shell_words::join(words);
        }
        match command::parse(
            &line,
            self.selected(view),
            view.status.station.as_ref(),
            &self.filter,
        ) {
            Ok(parsed) => {
                if std::mem::take(&mut self.podcast_directory_input) {
                    self.push_podcast_origin(view);
                }
                self.mode = Mode::Normal;
                self.message.clear();
                let withheld = match self.editor.remember() {
                    Ok(Remembered::Kept) => false,
                    Ok(Remembered::WithheldCredentials) => true,
                    Err(error) => {
                        self.message = crate::t!("history_save_failed", "detail" => error);
                        false
                    }
                };
                // A command supersedes any pending incremental search.
                if self.search_due.is_some()
                    && !matches!(
                        &parsed,
                        Parsed::Search(_) | Parsed::Source(..) | Parsed::Quit
                    )
                {
                    self.flush_search(sender);
                }
                let input_target = self.podcast_input_target.take();
                match parsed {
                    Parsed::PodcastCurrent => self.jump_to_playing(view, sender),
                    Parsed::PodcastMenu => self.open_podcast_menu(view, false),
                    Parsed::SubtitlePanel => {
                        self.inspect_info = false;
                        self.subtitle_details = !self.subtitle_details;
                        self.focus = Focus::Details;
                    }
                    Parsed::SubtitleFollow => {
                        self.inspect_info = false;
                        self.subtitle_details = true;
                        self.subtitle_details_follow = true;
                        self.focus = Focus::Details;
                    }
                    Parsed::SubtitleHistory => {
                        self.subtitle_history = true;
                        self.subtitle_follow = true;
                        self.help = true;
                        self.help_content = None;
                        self.help_title = Some(crate::t!("subtitle_history"));
                        self.help_scroll = u16::MAX;
                    }
                    Parsed::Mouse(enabled) => {
                        self.mouse_enabled = enabled;
                        self.message = if enabled {
                            crate::t!("mouse_capture_on")
                        } else {
                            crate::t!("mouse_capture_off")
                        }
                        .into();
                    }
                    Parsed::HelpText(text) => {
                        self.subtitle_history = false;
                        self.help = true;
                        self.help_content = Some(text);
                        self.help_title = Some(crate::t!("command_help_title"));
                        self.help_scroll = 0;
                    }
                    Parsed::Quit => self.quit = true,
                    Parsed::Help => {
                        self.subtitle_history = false;
                        self.help_content = None;
                        self.help_title = None;
                        self.help = true;
                        self.help_scroll = 0;
                    }
                    Parsed::Focus(focus) => {
                        if focus == Focus::Map && self.source != Source::Explore {
                            self.switch_source(Source::Explore, None, sender);
                        }
                        self.focus = focus;
                    }
                    Parsed::Source(source, page) => {
                        self.switch_source(source, Some(page), sender);
                        self.focus = if source == Source::Explore {
                            Focus::Map
                        } else {
                            Focus::List
                        };
                    }
                    Parsed::Search(mut filter) => {
                        self.cancel_jump();
                        filter.favorites = self.source == Source::Favorites;
                        filter.history = self.source == Source::History;
                        if self.source == Source::Recordings {
                            self.source = Source::Stations;
                        }
                        filter.geo = self.filter.geo;
                        self.filter = filter;
                        self.reset_selection();
                        self.focus = Focus::List;
                        self.flush_search(sender);
                    }
                    Parsed::Worker(Command::Refresh) if self.showing_opened_feed() => {
                        self.message = crate::t!("podcast_opened_refresh").into();
                    }
                    Parsed::Worker(mut command) => {
                        if matches!(&command, Command::Subtitles(action) if action == "on" || action == "toggle" && !view.subtitles.enabled)
                        {
                            self.show_subtitle_panel();
                        }
                        if let Command::CurrentPodcast(mut action) = command {
                            let import_target = if matches!(
                                &action,
                                crate::podcast::Action::Subtitles { file: Some(_), .. }
                            ) {
                                input_target.map(|(id, _)| id)
                            } else {
                                None
                            };
                            let target = import_target.or_else(|| {
                                view.status
                                    .episode
                                    .as_ref()
                                    .filter(|_| view.status.playing())
                                    .map(|e| e.id.clone())
                            });
                            if let Some(id) = target {
                                *action.episode_id_mut().unwrap() = id;
                                command = Command::Podcast(action);
                            } else {
                                self.message = crate::t!("podcast_current_required").into();
                                return withheld;
                            }
                        }
                        if matches!(&command, Command::Podcast(crate::podcast::Action::Subtitles { id,.. }) if view.status.episode.as_ref().is_some_and(|e| e.id == *id))
                        {
                            self.show_subtitle_panel();
                        }
                        if let Command::Podcast(action) = &command
                            && super::podcast::is_browse(action)
                        {
                            use crate::podcast::{Action, DownloadAction, QueueAction};
                            if !self.send(sender, command.clone()) {
                                return withheld;
                            }
                            match action {
                                Action::Library { options } => {
                                    self.source = Source::Podcasts;
                                    self.podcast_feed = options.feed.clone();
                                    self.filter.query = options.query.clone();
                                    self.filter.offset = options.page.offset;
                                    self.filter.limit = usize::from(options.page.limit);
                                    self.podcast_collection = Some(options.clone());
                                    self.reset_selection();
                                    self.focus = Focus::List;
                                }
                                Action::List { .. }
                                | Action::Search { .. }
                                | Action::Browse { .. }
                                | Action::Categories { .. }
                                | Action::Charts { .. }
                                | Action::Discover { .. }
                                | Action::Preview { .. }
                                | Action::Episodes { .. }
                                | Action::Chapters { .. }
                                | Action::Bookmarks { .. } => {
                                    self.podcast_collection = None;
                                    self.source = Source::Podcasts;
                                    self.filter.query.clear();
                                    self.filter.offset = 0;
                                    if let Action::List { query, page }
                                    | Action::Episodes { query, page, .. } = action
                                    {
                                        self.filter.query = query.clone();
                                        self.filter.offset = page.offset;
                                        self.filter.limit = usize::from(page.limit);
                                    }
                                    self.podcast_feed = if let Action::Episodes { id, .. } = action
                                    {
                                        Some(id.clone())
                                    } else {
                                        None
                                    };
                                    self.reset_selection();
                                    self.focus = Focus::List;
                                }
                                Action::Downloads {
                                    action: DownloadAction::List,
                                } => {
                                    self.source = Source::PodcastDownloads;
                                    self.filter.query.clear();
                                    self.filter.offset = 0;
                                    self.podcast_feed = None;
                                    self.reset_selection();
                                    self.focus = Focus::List;
                                }
                                Action::Queue {
                                    action: QueueAction::List,
                                } => {
                                    self.source = Source::PodcastQueue;
                                    self.filter.query.clear();
                                    self.filter.offset = 0;
                                    self.podcast_feed = None;
                                    self.reset_selection();
                                    self.focus = Focus::List;
                                }
                                _ => {}
                            }
                            self.message = crate::t!("command_submitted").into();
                            return withheld;
                        }
                        if matches!(
                            command,
                            Command::Station(crate::service::StationCommand::Remove { .. })
                                | Command::DeleteRecording { .. }
                                | Command::Podcast(
                                    crate::podcast::Action::Unsubscribe { .. }
                                        | crate::podcast::Action::MarkBatch { .. }
                                        | crate::podcast::Action::Downloads {
                                            action: crate::podcast::DownloadAction::Remove { .. }
                                        }
                                        | crate::podcast::Action::Queue {
                                            action: crate::podcast::QueueAction::Clear
                                        }
                                )
                        ) {
                            self.confirmation = Confirmation::new(command, view);
                            return withheld;
                        }
                        if let Command::Info(uuid, _) = command {
                            let playing =
                                shell_words::split(&self.editor.text).is_ok_and(|words| {
                                    words.first().is_some_and(|name| name == "current")
                                });
                            self.request_info(uuid, playing, sender);
                            return withheld;
                        }
                        if matches!(command, Command::Random(_))
                            && self.source == Source::Recordings
                        {
                            if let Command::Random(filter) = &mut command {
                                filter.recordings = false;
                            }
                            self.switch_source(Source::Stations, None, sender);
                        }
                        if matches!(command, Command::Doctor) {
                            self.focus = Focus::Activity;
                        }
                        if self.send(sender, command) {
                            self.message = crate::t!("command_submitted").into();
                        }
                    }
                }
                withheld
            }
            Err(error) => {
                self.message = crate::clean_text(&format!("{error}"));
                false
            }
        }
    }
    fn locate_episode(&mut self, id: String, view: &View, sender: &CommandSender) {
        let request = self.jump_request.wrapping_add(1);
        if self.send(
            sender,
            Command::LocateEpisode {
                id: id.clone(),
                request,
                limit: self.filter.limit,
            },
        ) {
            if self.playback_origin.is_none() {
                self.playback_origin = Some((self.browsing_origin(view), self.focus));
            }
            self.jump_request = request;
            self.pending_jump = Some(PendingJump::Episode { request, id });
            self.jump_selection = None;
            self.cancel_feed_wait();
            self.search_due = None;
            self.message = crate::t!("jump_loading").into();
        }
    }
    fn show_station_page(&mut self) {
        self.source = Source::Stations;
        self.opened_feed_view = OpenedFeedView::Hidden;
        self.podcast_request = None;
        self.podcast_feed = None;
        self.podcast_collection = None;
        self.podcast_directory = None;
        self.pending_jump = None;
        self.restore_selection = None;
        self.search_due = None;
    }

    fn jump_to_playing(&mut self, view: &View, sender: &CommandSender) {
        if let Some(index) = view.opened_index {
            if !self.showing_opened_feed() && self.playback_origin.is_none() {
                self.playback_origin = Some((self.browsing_origin(view), self.focus));
            }
            self.show_opened_episode(index);
            return;
        }
        if let Some(episode) = &view.status.episode {
            self.locate_episode(episode.id.clone(), view, sender);
            return;
        }
        // A failed station is still the one the player header names, so it can
        // be located (never replayed); only an idle player has nothing to find.
        let Some(station) = view
            .status
            .station
            .as_ref()
            .filter(|_| view.status.playback_state != crate::engine::PlaybackState::Idle)
        else {
            self.message = crate::t!("jump_not_playing").into();
            return;
        };
        if self.source.is_podcast() && self.playback_origin.is_none() {
            self.playback_origin = Some((self.browsing_origin(view), self.focus));
        }
        self.pending_jump = None;
        self.jump_selection = None;
        self.focus = Focus::List;
        self.inspect_info = false;
        self.details_scroll = 0;
        if self.source != Source::Recordings
            && let Some(index) = view
                .stations_for(&self.filter)
                .iter()
                .position(|row| row.stationuuid == station.stationuuid)
        {
            if self.source.is_podcast() {
                self.show_station_page();
            }
            self.list.select(Some(index));
            self.selected_id = Some(station.stationuuid.clone());
            self.message = located_notice(view);
            return;
        }
        let request = self.jump_request.wrapping_add(1);
        if self.send(
            sender,
            Command::LocatePlaying {
                uuid: station.stationuuid.clone(),
                request,
                limit: self.filter.limit,
            },
        ) {
            self.jump_request = request;
            self.pending_jump = Some(PendingJump::Station {
                request,
                uuid: station.stationuuid.clone(),
            });
            self.search_due = None;
            self.message = crate::t!("jump_loading").into();
        }
    }
    fn jump_key(&mut self, key: KeyEvent, view: &View, sender: &CommandSender) -> bool {
        let Some(sequence) = crate::config::parse_keybinding(&self.jump_binding) else {
            return false;
        };
        if self
            .jump_last
            .is_some_and(|time| time.elapsed() > Duration::from_secs(1))
        {
            self.jump_progress = 0;
        }
        let mut modifiers = key.modifiers;
        let code = if modifiers.contains(KeyModifiers::CONTROL)
            && let KeyCode::Char(c) = key.code
        {
            KeyCode::Char(c.to_ascii_lowercase())
        } else {
            key.code
        };
        if matches!(key.code, KeyCode::Char(_) | KeyCode::BackTab) {
            modifiers.remove(KeyModifiers::SHIFT);
        }
        let stroke = (code, modifiers);
        if sequence.get(self.jump_progress) != Some(&stroke) {
            self.jump_progress = 0;
        }
        if sequence.get(self.jump_progress) == Some(&stroke) {
            self.pending_nav = None;
            self.jump_progress += 1;
            self.jump_last = Some(Instant::now());
            if self.jump_progress == sequence.len() {
                self.jump_progress = 0;
                self.jump_to_playing(view, sender);
            }
            return true;
        }
        false
    }
    fn search_edited(&mut self) {
        // Cursor-only keys leave the query alone and must not re-query or
        // reset the selection and page.
        if self.filter.query == self.editor.text {
            return;
        }
        self.filter.query = self.editor.text.clone();
        self.filter.offset = 0;
        self.reset_selection();
        if let Some(origin) = &mut self.search_origin {
            origin.edited = true;
        }
        self.search_due = Some(Instant::now() + Duration::from_millis(200));
    }
    /// Esc in the search box. Nothing changes until the text was edited; after
    /// that the query, page and selected row from before the search return.
    fn cancel_search(&mut self) {
        let Some(origin) = self.search_origin.take() else {
            return;
        };
        if !origin.edited {
            return;
        }
        self.filter = origin.filter;
        self.list = ListState::default().with_selected(Some(origin.index));
        self.selected_id = origin.selected_id;
        self.details_scroll = 0;
        self.inspect_info = false;
        self.search_due = Some(Instant::now());
    }
    /// Bracketed paste only ever edits an open text input; it is never
    /// interpreted as shortcuts and never submits anything.
    pub fn paste(&mut self, text: &str) {
        self.last_click = None;
        self.message_clock = None;
        if self.too_small
            || self.podcast_menu.is_some()
            || self.confirmation.is_some()
            || (self.mode == Mode::Normal && self.help)
        {
            return;
        }
        if self.mode != Mode::Normal {
            self.editor.paste(text);
            if self.mode == Mode::Search {
                self.search_edited();
            }
            self.message.clear();
        } else if let Some((selected, values)) = &mut self.filter_edit {
            if self.filter_input.text != values[*selected] {
                self.filter_input.set(&values[*selected]);
            }
            self.filter_input.paste(text);
            values[*selected] = self.filter_input.text.clone();
            self.facet_prefix = self.filter_input.text.clone();
            self.facet_due = Some(Instant::now() + Duration::from_millis(200));
            self.facet_index = None;
        } else {
            self.message = crate::t!("paste_ignored").into();
        }
    }
    /// Whether an auto-repeated key may act. Navigation, volume and text editing
    /// may repeat; anything that starts, stops, toggles, submits or deletes needs
    /// a fresh press.
    fn repeat_allowed(&self, key: &KeyEvent) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let commits = matches!(
            key.code,
            KeyCode::Enter | KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab
        );
        if self.confirmation.is_some() || self.podcast_menu.is_some() {
            false
        } else if self.mode != Mode::Normal {
            !commits
        } else if self.help {
            matches!(
                key.code,
                KeyCode::Char('j' | 'k')
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::PageUp
                    | KeyCode::PageDown
            ) || control && matches!(key.code, KeyCode::Char('e' | 'y' | 'f' | 'b'))
        } else if self.filter_edit.is_some() {
            !commits && !(control && key.code == KeyCode::Char('u'))
        } else if control {
            matches!(
                key.code,
                KeyCode::Char('h' | 'j' | 'k' | 'l' | 'u' | 'd' | 'e' | 'y' | 'f' | 'b')
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Up
                    | KeyCode::Down
            )
        } else {
            matches!(
                key.code,
                KeyCode::Char('j' | 'k' | 'h' | 'l' | '+' | '=' | '-')
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::PageUp
                    | KeyCode::PageDown
            )
        }
    }
    pub fn key(&mut self, key: KeyEvent, view: &View, sender: &CommandSender) {
        self.last_click = None;
        // A repeated identical notice must get a fresh lifetime.
        self.message_clock = None;
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c')
            || self.too_small && key.code == KeyCode::Char('q')
        {
            self.quit = true;
            return;
        }
        if key.kind == crossterm::event::KeyEventKind::Repeat && !self.repeat_allowed(&key) {
            return;
        }
        if self.too_small {
            if key.code == KeyCode::Esc {
                if self.mode == Mode::Search {
                    self.cancel_search();
                }
                self.mode = Mode::Normal;
                self.help = false;
                self.subtitle_history = false;
                self.podcast_input_target = None;
                self.podcast_directory_input = false;
                self.filter_edit = None;
                self.message.clear();
            }
            return;
        }
        if self.podcast_menu.is_some() {
            self.podcast_menu_key(key, view, sender);
            return;
        }
        if let Some(mut confirmation) = self.confirmation.take() {
            match key.code {
                KeyCode::Char('y') if key.kind == crossterm::event::KeyEventKind::Press => {
                    if self.send(sender, confirmation.command()) {
                        if matches!(
                            confirmation.command,
                            Command::Podcast(crate::podcast::Action::MarkBatch { .. })
                        ) {
                            self.podcast_selected.clear();
                            self.podcast_selected_titles.clear();
                        }
                        self.message = crate::t!("delete_submitted").into();
                    } else {
                        confirmation.error = self.message.clone();
                        self.confirmation = Some(confirmation);
                    }
                }
                KeyCode::Enter | KeyCode::Char('n' | 'q') | KeyCode::Esc => self.message.clear(),
                _ => self.confirmation = Some(confirmation),
            }
            return;
        }
        if self.mode != Mode::Normal {
            if key.code == KeyCode::Esc {
                if self.mode == Mode::Search {
                    self.cancel_search();
                }
                self.mode = Mode::Normal;
                self.podcast_input_target = None;
                self.podcast_directory_input = false;
                self.message.clear();
                return;
            }
            if key.code == KeyCode::Enter {
                if self.mode == Mode::Command {
                    self.execute_line(view, sender);
                } else {
                    self.search_origin = None;
                    self.flush_search(sender);
                    self.mode = Mode::Normal;
                }
                return;
            }
            if self.mode == Mode::Command && matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
                self.editor.station_ids = self
                    .selected(view)
                    .into_iter()
                    .chain(view.status.station.as_ref())
                    .map(|s| s.stationuuid.clone())
                    .collect();
                self.editor.recording_ids = view
                    .recordings_for(&self.filter)
                    .iter()
                    .take(20)
                    .map(|r| r.id.clone())
                    .collect();
            }
            self.editor.key(key, self.mode == Mode::Command);
            if self.mode == Mode::Search {
                self.search_edited();
            }
            self.message.clear();
            return;
        }
        if self.help {
            let control = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') => {
                    self.help = false;
                    self.subtitle_history = false;
                }
                KeyCode::Char('e') if control => self.move_popup(PopupMove::Lines(1)),
                KeyCode::Char('y') if control => self.move_popup(PopupMove::Lines(-1)),
                KeyCode::Char('f') if control => self.move_popup(PopupMove::Pages(1)),
                KeyCode::Char('b') if control => self.move_popup(PopupMove::Pages(-1)),
                KeyCode::Down | KeyCode::Char('j') => self.move_popup(PopupMove::Lines(1)),
                KeyCode::Up | KeyCode::Char('k') => self.move_popup(PopupMove::Lines(-1)),
                KeyCode::PageDown => self.move_popup(PopupMove::Pages(1)),
                KeyCode::PageUp => self.move_popup(PopupMove::Pages(-1)),
                KeyCode::Home | KeyCode::Char('g') => self.move_popup(PopupMove::Top),
                KeyCode::End | KeyCode::Char('G') => self.move_popup(PopupMove::Bottom),
                // Failure details and command usage replace the keyboard help
                // that `?` would otherwise open, so offer a way back to it.
                KeyCode::Char('h') if !control && self.help_content.is_some() => {
                    self.help_content = None;
                    self.help_title = None;
                    self.help_scroll = 0;
                }
                _ => {}
            }
            return;
        }
        if self.filter_edit.is_some()
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char('u')
        {
            self.clear_filters(sender);
            return;
        }
        if let Some((selected, values)) = &mut self.filter_edit {
            if self.filter_input.text != values[*selected] {
                self.filter_input.set(&values[*selected]);
            }
            match key.code {
                KeyCode::Down | KeyCode::Up if *selected < 3 => {
                    let candidates = matching_facets(
                        &view.facets[*selected],
                        &self.facet_prefix,
                        *selected == 0,
                    );
                    if !candidates.is_empty() {
                        let index = match self.facet_index {
                            Some(index) if key.code == KeyCode::Down => {
                                (index + 1) % candidates.len()
                            }
                            Some(index) => (index + candidates.len() - 1) % candidates.len(),
                            None if key.code == KeyCode::Down => 0,
                            None => candidates.len() - 1,
                        };
                        self.facet_index = Some(index);
                        values[*selected] = candidates[index].value.clone();
                        self.filter_input.set(&values[*selected]);
                    }
                }
                KeyCode::Esc => self.filter_edit = None,
                KeyCode::Tab => {
                    *selected = (*selected + 1) % 4;
                    self.facet_index = None;
                    self.filter_input.set(&values[*selected]);
                    self.facet_prefix = values[*selected].clone();
                    self.facet_due = None;
                }
                KeyCode::BackTab => {
                    *selected = (*selected + 3) % 4;
                    self.facet_index = None;
                    self.filter_input.set(&values[*selected]);
                    self.facet_prefix = values[*selected].clone();
                    self.facet_due = None;
                }
                KeyCode::Enter => match values[3].parse::<u32>() {
                    Ok(bitrate) => {
                        self.filter.country = nonempty(&values[0]);
                        self.filter.language = nonempty(&values[1]);
                        self.filter.tag = nonempty(&values[2]);
                        self.filter.min_bitrate = bitrate;
                        self.filter.offset = 0;
                        self.filter_edit = None;
                        self.reset_selection();
                        self.flush_search(sender);
                    }
                    Err(_) => self.message = crate::t!("invalid_min_bitrate").into(),
                },
                _ => {
                    self.filter_input.key(key, false);
                    values[*selected] = self.filter_input.text.clone();
                    self.facet_prefix = self.filter_input.text.clone();
                    self.facet_due = Some(Instant::now() + Duration::from_millis(200));
                    self.facet_index = None;
                }
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Left | KeyCode::Right)
        {
            if view.status.episode.is_some() || view.opened_index.is_some() {
                self.send(
                    sender,
                    Command::Podcast(crate::podcast::Action::Relative {
                        seconds: if key.code == KeyCode::Left {
                            -f64::from(view.status.skip_back)
                        } else {
                            f64::from(view.status.skip_forward)
                        },
                    }),
                );
            }
            return;
        }
        if key.code == KeyCode::Esc
            && let Some((origin, focus)) = self.playback_origin.clone()
        {
            if self.restore_origin(origin, sender) {
                self.playback_origin = None;
                self.focus = focus;
            }
            return;
        }
        if self.showing_opened_feed() && key.code == KeyCode::Esc {
            self.switch_source(Source::Podcasts, None, sender);
            return;
        }
        if self.source.is_podcast() && key.code == KeyCode::Esc && !self.podcast_stack.is_empty() {
            self.remember_podcast();
            let origin = self.podcast_stack.last().unwrap().clone();
            if self.restore_origin(origin, sender) {
                self.podcast_stack.pop();
            }
            return;
        }
        if self.source.is_podcast() && self.focus == Focus::List && self.list_ready(view) {
            if key.code == KeyCode::Char('x') {
                if let Some(item) = self
                    .podcast_items(view)
                    .get(self.list.selected().unwrap_or(0))
                    .copied()
                    && matches!(item.kind.as_str(), "episode" | "download")
                {
                    let id = item.id.clone();
                    if !self.podcast_selected.remove(&id) {
                        self.podcast_selected.insert(id.clone());
                        self.podcast_selected_titles.insert(id, item.title.clone());
                    } else {
                        self.podcast_selected_titles.remove(&id);
                    }
                }
                return;
            }
            if matches!(key.code, KeyCode::Char('X' | 'U')) && !self.podcast_selected.is_empty() {
                let command = Command::Podcast(crate::podcast::Action::MarkBatch {
                    ids: self.podcast_selected.iter().cloned().collect(),
                    unplayed: key.code == KeyCode::Char('U'),
                });
                self.confirmation = Confirmation::new(command, view);
                if let Some(confirmation) = self.confirmation.as_mut() {
                    confirmation.summary =
                        crate::t!("podcast_bulk_count", "count" => self.podcast_selected.len());
                    confirmation.id = self
                        .podcast_selected
                        .iter()
                        .take(8)
                        .map(|id| {
                            crate::clean_text(self.podcast_selected_titles.get(id).unwrap_or(id))
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if self.podcast_selected.len() > 8 {
                        confirmation
                            .id
                            .push_str(&format!("\n… (+{})", self.podcast_selected.len() - 8));
                    }
                }
                return;
            }
        }
        if self.source.is_podcast() {
            if key.code == KeyCode::Char('R')
                && let Some(crate::podcast::Action::Charts {
                    country,
                    category,
                    limit,
                    ..
                }) = self.podcast_directory.clone()
            {
                self.send(
                    sender,
                    Command::Podcast(crate::podcast::Action::Charts {
                        country,
                        category,
                        limit,
                        random: true,
                    }),
                );
                self.reset_selection();
                return;
            }
            if key.code == KeyCode::Char('D') {
                let country = self.discovery_country();
                self.push_podcast_origin(view);
                self.editor.begin(&shell_words::join([
                    "podcast",
                    "browse",
                    "--country",
                    &country,
                ]));
                self.run_line(view, sender);
                return;
            }
            if key.code == KeyCode::F(5) {
                if self.showing_opened_feed() {
                    self.message = crate::t!("podcast_opened_refresh").into();
                } else {
                    self.flush_search(sender);
                }
                return;
            }
            if key.code == KeyCode::Esc && self.podcast_feed.take().is_some() {
                self.filter.query.clear();
                self.filter.offset = 0;
                self.reset_selection();
                self.flush_search(sender);
                return;
            }
            if key.code == KeyCode::Enter && self.focus == Focus::List {
                self.activate_podcast(view, sender);
                return;
            }
            if matches!(key.code, KeyCode::Char('f' | 'F' | 'r' | 'y' | 'Y')) {
                self.message = crate::t!("podcast_hint").into();
                return;
            }
        }
        if key.code == KeyCode::F(5) {
            // Keep the matching image visible until the replacement arrives.
            self.map.refresh_requested = true;
        }
        if self.jump_key(key, view, sender) {
            return;
        }
        let previous_message = std::mem::take(&mut self.message);
        let pending = self
            .pending_nav
            .take()
            .filter(|(_, time)| time.elapsed() <= Duration::from_secs(1));
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => self.quit = true,
                KeyCode::Char('h') | KeyCode::Left => self.focus_direction(-1, 0),
                KeyCode::Char('l') | KeyCode::Right => self.focus_direction(1, 0),
                KeyCode::Char('j') | KeyCode::Down => self.focus_direction(0, 1),
                KeyCode::Char('k') | KeyCode::Up => self.focus_direction(0, -1),
                KeyCode::Char('u') => self.move_selection(-10, view),
                KeyCode::Char('d') => self.move_selection(10, view),
                KeyCode::Char('e') => self.scroll_panel(1, view),
                KeyCode::Char('y') => self.scroll_panel(-1, view),
                KeyCode::Char('f') => self.page(true, view, sender),
                KeyCode::Char('b') => self.page(false, view, sender),
                _ => {}
            }
            return;
        }
        if self.map_key(key, view, sender) {
            return;
        }
        let gg = pending.is_some_and(|(key, _)| key == 'g') && key.code == KeyCode::Char('g');
        if pending.is_some_and(|(key, _)| key == 'z')
            && matches!(key.code, KeyCode::Char('z' | 't' | 'b'))
        {
            self.viewport(key.code, view, true);
            return;
        }
        match key.code {
            KeyCode::Char(':') => {
                self.mode = Mode::Command;
                self.editor.begin("");
            }
            KeyCode::Char('/') if self.source != Source::Recordings => {
                self.begin_filter_edit();
                self.mode = Mode::Search;
                self.search_origin = Some(SearchOrigin {
                    filter: self.filter.clone(),
                    selected_id: self.selected_id.clone(),
                    index: self.list.selected().unwrap_or(0),
                    edited: false,
                });
                self.editor.begin(&self.filter.query);
                self.focus = Focus::List;
            }
            KeyCode::Char('?') => {
                self.subtitle_history = false;
                let mut errors: Vec<(&'static str, String)> = vec![];
                if view.operation_error_id > self.dismissed_error {
                    errors.push((
                        crate::t!("operation_error_title"),
                        view.operation_error.clone(),
                    ));
                }
                if let crate::engine::PlaybackState::Failed { reason } = &view.status.playback_state
                {
                    errors.push((
                        crate::t!("playback_error_title"),
                        crate::t!("playback_failed", "reason" => reason),
                    ));
                }
                if let crate::engine::RecordingState::Failed { reason } =
                    &view.status.recording_state
                {
                    errors.push((
                        crate::t!("recording_error_title"),
                        crate::t!("recording_failed_detail", "reason" => reason),
                    ));
                }
                // A single failure names itself; several share the generic title.
                self.help_title = match errors.as_slice() {
                    [] => None,
                    [(title, _)] => Some(*title),
                    _ => Some(crate::t!("error_details_title")),
                };
                let mut details: Vec<String> =
                    errors.into_iter().map(|(_, detail)| detail).collect();
                if !details.is_empty() && !previous_message.is_empty() {
                    details.push(previous_message);
                }
                self.help_content = (!details.is_empty()).then(|| details.join("\n\n"));
                self.help = true;
                self.help_scroll = 0;
            }
            KeyCode::Char('p') => self.open_podcast_menu(view, false),
            KeyCode::Char('P') => self.open_podcast_menu(view, true),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc => self.dismissed_error = view.operation_error_id,
            KeyCode::Tab => {
                self.focus = Focus::ALL
                    [(self.focus.index() + 1) % if self.source == Source::Explore { 6 } else { 5 }]
            }
            KeyCode::BackTab => {
                let n = if self.source == Source::Explore { 6 } else { 5 };
                self.focus = Focus::ALL[(self.focus.index() + n - 1) % n];
            }
            KeyCode::Char('6') if self.source == Source::Explore => self.focus = Focus::Map,
            KeyCode::Char(c @ '1'..='5') => self.focus = Focus::ALL[c as usize - '1' as usize],
            KeyCode::Char('[') => self.switch_source(
                Source::ALL[(self.source.index() + Source::ALL.len() - 1) % Source::ALL.len()],
                None,
                sender,
            ),
            KeyCode::Char(']') => self.switch_source(
                Source::ALL[(self.source.index() + 1) % Source::ALL.len()],
                None,
                sender,
            ),
            KeyCode::Up | KeyCode::Char('k') if self.focus == Focus::Sources => self.switch_source(
                Source::ALL[(self.source.index() + Source::ALL.len() - 1) % Source::ALL.len()],
                None,
                sender,
            ),
            KeyCode::Down | KeyCode::Char('j') if self.focus == Focus::Sources => self
                .switch_source(
                    Source::ALL[(self.source.index() + 1) % Source::ALL.len()],
                    None,
                    sender,
                ),
            KeyCode::Char('v') if self.focus == Focus::Details => {
                self.subtitle_details = !self.subtitle_details;
                self.inspect_info = false;
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1, view),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1, view),
            KeyCode::Char('h') | KeyCode::Left => self.focus_direction(-1, 0),
            KeyCode::Char('l') | KeyCode::Right => self.focus_direction(1, 0),
            KeyCode::Home => self.move_selection(-10000, view),
            KeyCode::Char('g') if gg => self.move_selection(-10000, view),
            KeyCode::Char('g') => self.pending_nav = Some(('g', Instant::now())),
            KeyCode::Char('z') if self.focus == Focus::List && pending.is_none() => {
                self.pending_nav = Some(('z', Instant::now()))
            }
            KeyCode::Char('H' | 'M' | 'L') if self.focus == Focus::List => {
                self.viewport(key.code, view, false)
            }
            KeyCode::End | KeyCode::Char('G') => self.move_selection(10000, view),
            KeyCode::PageDown => self.page(true, view, sender),
            KeyCode::PageUp => self.page(false, view, sender),
            KeyCode::Enter
                if self.focus == Focus::List
                    && !self.source.is_podcast()
                    && view.page_error(&self.filter).is_some() =>
            {
                self.help_content = view.page_error(&self.filter).map(str::to_owned);
                self.help_title = Some(crate::t!("list_error_title"));
                self.subtitle_history = false;
                self.help = true;
                self.help_scroll = 0;
            }
            KeyCode::Enter if self.focus == Focus::Sources => {
                self.focus = if self.source == Source::Explore {
                    Focus::Map
                } else {
                    Focus::List
                }
            }
            KeyCode::Enter if self.focus == Focus::Player => {
                if let Some(station) = &view.status.station {
                    self.request_info(station.stationuuid.clone(), true, sender);
                }
            }
            KeyCode::Enter if self.focus == Focus::List => {
                if self.source == Source::Recordings {
                    if let Some(r) = view
                        .recordings_for(&self.filter)
                        .get(self.list.selected().unwrap_or(0))
                    {
                        self.send(sender, Command::PlayRecording(r.id.clone()));
                    }
                } else if let Some(s) = self.selected(view) {
                    self.send(sender, Command::Play(s.stationuuid.clone()));
                }
            }
            KeyCode::Char('D') if self.source == Source::Recordings => {
                if let Some(r) = view
                    .recordings_for(&self.filter)
                    .get(self.list.selected().unwrap_or(0))
                {
                    self.confirmation = Confirmation::new(
                        Command::DeleteRecording {
                            id: r.id.clone(),
                            index_only: false,
                        },
                        view,
                    );
                }
            }
            KeyCode::Char('o') if self.source == Source::Recordings => {
                self.send(sender, Command::OpenRecordings);
            }
            KeyCode::Char('e') if self.source == Source::Recordings => {
                self.recording_error_expanded = !self.recording_error_expanded;
                self.focus = Focus::Details;
                self.details_scroll = 0;
            }
            KeyCode::Char('F') if self.source.is_podcast() => {
                self.mode = Mode::Command;
                self.editor.begin(&format!(
                    "podcast library all{} --status ",
                    self.podcast_feed
                        .as_ref()
                        .map(|id| format!(" --feed {id}"))
                        .unwrap_or_default()
                ));
            }
            KeyCode::Char('f') if self.source.is_podcast() => {
                if self.list_ready(view)
                    && let Some(item) = self
                        .podcast_items(view)
                        .get(self.list.selected().unwrap_or(0))
                    && matches!(item.kind.as_str(), "episode" | "download")
                {
                    self.send(
                        sender,
                        Command::Podcast(crate::podcast::Action::Save {
                            id: item.id.clone(),
                            remove: item.saved,
                        }),
                    );
                }
            }
            KeyCode::Char('f') if self.source != Source::Recordings => {
                if let Some(s) = self.selected(view) {
                    self.send(sender, Command::ToggleFavorite(s.stationuuid.clone()));
                } else {
                    self.message = crate::t!("no_station_selected").into();
                }
            }
            KeyCode::Char('f') => self.message = crate::t!("recordings_no_favorite").into(),
            KeyCode::Char('F') if self.source != Source::Recordings => {
                self.begin_filter_edit();
                self.filter_input
                    .set(self.filter.country.as_deref().unwrap_or(""));
                self.facet_index = None;
                self.facet_prefix = self.filter_input.text.clone();
                self.facets_request = None;
                self.facet_due = None;
                self.filter_edit = Some((
                    0,
                    [
                        self.filter.country.clone().unwrap_or_default(),
                        self.filter.language.clone().unwrap_or_default(),
                        self.filter.tag.clone().unwrap_or_default(),
                        self.filter.min_bitrate.to_string(),
                    ],
                ))
            }
            KeyCode::Char('/') | KeyCode::Char('F') => {
                self.message = crate::t!("recordings_no_search").into();
            }
            KeyCode::F(5) => {
                self.flush_search(sender);
            }
            KeyCode::Char('n') => {
                if self.source == Source::Recordings || self.source.is_podcast() {
                    self.switch_source(Source::Stations, None, sender);
                }
                self.send(sender, Command::Random(self.filter.clone()));
            }
            KeyCode::Char('r') => {
                self.send(sender, Command::RecordToggle);
            }
            KeyCode::Char('m') => {
                self.send(sender, Command::Mute);
            }
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let whole = key.code == KeyCode::Char('Y');
                let copied = if self.source == Source::Recordings {
                    view.recordings_for(&self.filter)
                        .get(self.list.selected().unwrap_or(0))
                        .map(|r| {
                            let name = target_name(&r.station_name, &r.id);
                            if whole {
                                (
                                    r.path.clone(),
                                    crate::t!("clipboard_recording_path", "name" => name),
                                )
                            } else {
                                (
                                    r.id.clone(),
                                    crate::t!("clipboard_recording_id", "name" => name),
                                )
                            }
                        })
                } else {
                    self.selected(view).map(|s| {
                        let name = target_name(&s.name, &s.stationuuid);
                        if whole {
                            (
                                s.primary_url().to_owned(),
                                crate::t!("clipboard_station_url", "name" => name),
                            )
                        } else {
                            (
                                s.stationuuid.clone(),
                                crate::t!("clipboard_station_uuid", "name" => name),
                            )
                        }
                    })
                };
                match copied {
                    Some((value, notice)) => {
                        self.message = if super::output::clipboard_truncated(&value) {
                            crate::t!("clipboard_truncated", "notice" => notice)
                        } else {
                            notice
                        };
                        self.clipboard = Some(value);
                    }
                    None => {
                        self.clipboard = None;
                        self.message = if self.source == Source::Recordings {
                            crate::t!("no_recording_selected")
                        } else {
                            crate::t!("no_station_selected")
                        }
                        .into();
                    }
                }
            }
            KeyCode::Char(' ') => {
                self.send(sender, Command::Pause);
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                self.send(sender, Command::AdjustVolume(5));
            }
            KeyCode::Char('-') => {
                self.send(sender, Command::AdjustVolume(-5));
            }
            _ => {}
        }
    }
    pub fn mouse(&mut self, event: MouseEvent, view: &View, sender: &CommandSender) {
        self.mouse_at(event, view, sender, Instant::now());
    }
    pub(super) fn mouse_at(
        &mut self,
        event: MouseEvent,
        view: &View,
        sender: &CommandSender,
        now: Instant,
    ) {
        if self.too_small
            || !self.mouse_enabled
            || self.mode != Mode::Normal
            || self.confirmation.is_some()
        {
            self.last_click = None;
            return;
        }
        if let Some(menu) = &mut self.podcast_menu {
            let code = match event.kind {
                MouseEventKind::ScrollDown => Some(KeyCode::Down),
                MouseEventKind::ScrollUp => Some(KeyCode::Up),
                MouseEventKind::Down(MouseButton::Left) => menu
                    .rows
                    .iter()
                    .position(|r| {
                        r.contains(ratatui::layout::Position::new(event.column, event.row))
                    })
                    .map(|i| {
                        menu.selected = i;
                        KeyCode::Enter
                    }),
                _ => None,
            };
            if let Some(code) = code {
                self.key(KeyEvent::new(code, KeyModifiers::NONE), view, sender);
            }
            return;
        }
        if self.help || self.filter_edit.is_some() {
            self.last_click = None;
            let code = match event.kind {
                MouseEventKind::ScrollDown => Some(KeyCode::Down),
                MouseEventKind::ScrollUp => Some(KeyCode::Up),
                _ => None,
            };
            if let Some(code) = code {
                self.key(KeyEvent::new(code, KeyModifiers::NONE), view, sender);
            }
            return;
        }
        let previous = match event.kind {
            MouseEventKind::Down(MouseButton::Left) => self.last_click.take(),
            MouseEventKind::Up(MouseButton::Left) => {
                if self
                    .last_click
                    .as_ref()
                    .is_some_and(|(_, x, y, _, _)| (*x, *y) != (event.column, event.row))
                {
                    self.last_click = None;
                }
                None
            }
            _ => {
                self.last_click = None;
                None
            }
        };
        let point = ratatui::layout::Position::new(event.column, event.row);
        if self.filter_summary.contains(point)
            && event.kind == MouseEventKind::Down(MouseButton::Left)
        {
            self.clear_filters(sender);
            return;
        }
        if self.source == Source::Explore && self.map.area.contains(point) && !self.map.chooser {
            let anchor = self.map.point(event.column, event.row);
            match event.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.focus = Focus::Map;
                    self.map.cursor = anchor;
                    self.map.deadline = None;
                    self.apply_map_selection(sender);
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.focus = Focus::Map;
                    self.map
                        .zoom(event.kind == MouseEventKind::ScrollUp, anchor);
                    self.map.deadline = Some(now + Duration::from_millis(100));
                    self.apply_map_selection_deferred();
                }
                _ => {}
            }
            return;
        }
        let Some(focus) = std::iter::once(self.focus)
            .chain(Focus::ALL)
            .find(|f| self.rects[f.index()].contains(point))
        else {
            return;
        };
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.focus = focus;
                if focus == Focus::Sources {
                    if let Some(source) = Source::ALL
                        .into_iter()
                        .find(|s| self.source_rows[s.index()].contains(point))
                    {
                        self.switch_source(source, None, sender);
                    }
                } else if focus == Focus::List {
                    if self.source.is_podcast() && !self.list_ready(view) {
                        return;
                    }
                    let rect = self.rects[focus.index()];
                    if event.row > rect.y && event.row < rect.bottom().saturating_sub(1) {
                        let index = self.list.offset() + usize::from(event.row - rect.y - 1);
                        if index < self.length(view) {
                            self.list.select(Some(index));
                            self.selected_id = self.selection_id(view);
                            self.details_scroll = 0;
                            self.inspect_info = false;
                            if let Some(id) = self.selection_id(view)
                                && event.column > rect.x
                                && event.column < rect.right().saturating_sub(1)
                            {
                                let uuid = format!("{}:{id}", self.source.preference());
                                let revision = if self.source == Source::Recordings {
                                    view.recordings_revision
                                } else if self.source.is_podcast() {
                                    view.podcast_request.unwrap_or(0)
                                } else {
                                    view.rows_revision
                                };
                                if previous.is_some_and(|(at, x, y, id, previous_revision)| {
                                    now.saturating_duration_since(at) <= Duration::from_millis(500)
                                        && (x, y) == (event.column, event.row)
                                        && id == uuid
                                        && previous_revision == revision
                                }) {
                                    if self.source.is_podcast() {
                                        self.activate_podcast(view, sender);
                                    } else {
                                        self.send(
                                            sender,
                                            if self.source == Source::Recordings {
                                                Command::PlayRecording(id)
                                            } else {
                                                Command::Play(id)
                                            },
                                        );
                                    }
                                } else {
                                    self.last_click =
                                        Some((now, event.column, event.row, uuid, revision));
                                }
                            }
                        }
                    }
                }
            }
            MouseEventKind::ScrollDown
                if matches!(focus, Focus::List | Focus::Details | Focus::Activity) =>
            {
                self.focus = focus;
                self.move_selection(3, view);
            }
            MouseEventKind::ScrollUp
                if matches!(focus, Focus::List | Focus::Details | Focus::Activity) =>
            {
                self.focus = focus;
                self.move_selection(-3, view);
            }
            _ => {}
        }
    }
}
/// A label for a copy or favorite target: its cleaned name, or its id when unnamed.
pub(super) fn target_name(name: &str, id: &str) -> String {
    let name = crate::clean_text(name);
    if name.trim().is_empty() {
        crate::clean_text(id)
    } else {
        name
    }
}

// Locating a failed station must not read like a successful playback jump.
fn located_notice(view: &View) -> String {
    if matches!(
        view.status.playback_state,
        crate::engine::PlaybackState::Failed { .. }
    ) {
        crate::t!("jump_failed").into()
    } else {
        String::new()
    }
}

fn nonempty(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.into())
}

fn matching_facets<'a>(
    facets: &'a [crate::model::Facet],
    prefix: &str,
    country: bool,
) -> Vec<&'a crate::model::Facet> {
    let prefix = prefix.trim().to_lowercase();
    let codes = if country {
        crate::territories::matching_prefix_codes(&prefix).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    facets
        .iter()
        .filter(|facet| {
            facet.value.to_lowercase().starts_with(&prefix)
                || codes
                    .iter()
                    .any(|code| facet.value.eq_ignore_ascii_case(code))
        })
        .collect()
}

impl App {
    fn apply_map_selection_deferred(&mut self) {
        self.map.chooser = false;
        if let Some(country) = self.map.country_origin.take() {
            self.filter.country = country;
        }
        self.filter.geo = Some(crate::geo::GeoFilter::Cell(self.map.cell()));
        self.filter.offset = 0;
        self.reset_selection();
        self.search_due = self.map.deadline.or(Some(Instant::now()));
    }
    fn apply_map_selection(&mut self, sender: &CommandSender) {
        self.apply_map_selection_deferred();
        self.flush_search(sender);
    }
    pub fn update_map(&mut self, live: &mut View, view: &View, sender: &CommandSender) -> bool {
        if self.source != Source::Explore {
            self.map.refresh_requested = false;
            if self.map.submitted.take().is_some() {
                live.clear_map();
                return true;
            }
            return false;
        }
        if self.too_small {
            return false;
        }
        // Keep Explore warm while details, tasks or a narrow results layout
        // hides the map. Reuse its last grid size until draw can resize it;
        // the submitted key below prevents repeated reads of unchanged data.
        let mut changed = false;
        if !self.map.initialized {
            if let Some((x, y)) = view
                .status
                .station
                .as_ref()
                .and_then(|s| crate::geo::coordinates(s.geo_lat, s.geo_long))
            {
                self.map.cursor = (x, y);
            }
            self.map.initialized = true;
            changed = true;
        }
        let selection = crate::geo::GeoFilter::Cell(self.map.cell());
        if changed || (self.map.country_origin.is_none() && self.filter.geo != Some(selection)) {
            self.apply_map_selection_deferred();
            changed = true;
        }
        if self.map.deadline.is_some_and(|at| Instant::now() < at) {
            return changed;
        }
        self.map.deadline = None;
        let mut filter = self.filter.clone();
        filter.geo = None;
        filter.offset = 0;
        filter.limit = 0;
        filter.sort = crate::model::Sort::default();
        if let Some(country) = &self.map.country_origin {
            filter.country = country.clone();
        }
        let request = super::map::Request {
            filter,
            bounds: self.map.bounds,
            columns: self.map.size.0,
            rows: self.map.size.1,
            countries: self.map.chooser || self.map.country_origin.is_some(),
        };
        let key = (request.clone(), view.geo_revision);
        if std::mem::take(&mut self.map.refresh_requested)
            || self.map.submitted.as_ref() != Some(&key)
        {
            live.request_map(request);
            self.map.submitted = Some(key);
            changed = true;
        }
        if self.search_due.is_some_and(|at| Instant::now() >= at) {
            self.flush_search(sender);
        }
        changed
    }
    fn map_key(&mut self, key: KeyEvent, view: &View, sender: &CommandSender) -> bool {
        if self.source != Source::Explore {
            return false;
        }
        if self.map.chooser {
            let countries = view
                .map_image
                .as_ref()
                .filter(|i| {
                    i.request.countries
                        && i.revision == view.geo_revision
                        && self
                            .map
                            .submitted
                            .as_ref()
                            .is_some_and(|(r, _)| r == &i.request)
                })
                .map(|i| i.countries.as_slice())
                .unwrap_or_default();
            match key.code {
                KeyCode::Esc | KeyCode::Char('c') => self.map.chooser = false,
                KeyCode::Down | KeyCode::Char('j') => {
                    self.map.country_index =
                        (self.map.country_index + 1).min(countries.len().saturating_sub(1))
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.map.country_index = self.map.country_index.saturating_sub(1)
                }
                KeyCode::Enter => {
                    if let Some(country) = countries.get(self.map.country_index) {
                        if self.map.country_origin.is_none() {
                            self.map.country_origin = Some(self.filter.country.clone());
                        }
                        self.filter.country = Some(country.value.clone());
                        self.filter.geo = Some(crate::geo::GeoFilter::Missing);
                        self.filter.offset = 0;
                        self.map.chooser = false;
                        self.focus = Focus::List;
                        self.reset_selection();
                        self.flush_search(sender);
                    }
                }
                _ => return false,
            }
            return true;
        }
        if key.code == KeyCode::Esc && self.map.country_origin.is_some() {
            self.filter.country = self.map.country_origin.take().unwrap();
            self.focus = Focus::Map;
            self.apply_map_selection(sender);
            return true;
        }
        if key.code == KeyCode::Char('c') {
            self.map.chooser = true;
            self.map.country_index = 0;
            self.focus = Focus::Map;
            return true;
        }
        if self.focus != Focus::Map {
            return false;
        }
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => self.map.step(-1, 0),
            KeyCode::Right | KeyCode::Char('l') => self.map.step(1, 0),
            KeyCode::Up | KeyCode::Char('k') => self.map.step(0, -1),
            KeyCode::Down | KeyCode::Char('j') => self.map.step(0, 1),
            KeyCode::Char('z') => self.map.zoom(true, self.map.cursor),
            KeyCode::Char('Z') => self.map.zoom(false, self.map.cursor),
            KeyCode::Char('0') => {
                self.map.zoom = 0;
                self.map.bounds = crate::geo::GeoBounds::default();
            }
            KeyCode::Enter => {
                self.focus = Focus::List;
                return true;
            }
            _ => return false,
        }
        self.map.deadline = Some(Instant::now() + Duration::from_millis(100));
        self.apply_map_selection_deferred();
        true
    }
}
