use crate::{
    config::Config,
    directory::Directory,
    engine::Engine,
    model::{Filter, Station},
    recorder,
    store::Store,
};
use anyhow::{Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand};
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

#[derive(Parser)]
#[command(
    name = "radio",
    version,
    about = crate::t!("cli_about")
)]
pub struct Cli {
    #[arg(long, global = true)]
    pub lang: Option<String>,
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    #[arg(long, global = true)]
    pub data_dir: Option<PathBuf>,
    #[arg(long, global = true)]
    pub api_url: Option<String>,
    #[arg(long, global = true)]
    pub json: bool,
    /// Emit one versioned success/error envelope (legacy --json is unchanged).
    #[arg(long, global = true, conflicts_with = "json")]
    pub json_v2: bool,
    #[command(subcommand)]
    pub command: Option<Action>,
}

fn playback_url(value: &str) -> Result<String, String> {
    crate::config::validate_url(value)
        .map(|()| value.to_owned())
        .map_err(|error| error.to_string())
}

impl Cli {
    pub fn try_parse_localized() -> Result<Self, clap::Error> {
        let mut args: Vec<_> = std::env::args_os().collect();
        // Global flags also work after "tui". Let Clap find their values
        // (including URL-valued --api-url) before recognizing the shorthand.
        if let Ok(matches) = Self::command()
            .allow_external_subcommands(true)
            .try_get_matches_from(&args)
            && matches
                .subcommand_name()
                .is_some_and(|name| playback_url(name).is_ok())
        {
            args.insert(1, "tui".into());
        }
        let preview = Self::command()
            .disable_help_flag(true)
            .arg(
                clap::Arg::new("help")
                    .long("help")
                    .short('h')
                    .global(true)
                    .action(clap::ArgAction::SetTrue),
            )
            .disable_help_subcommand(true)
            .disable_version_flag(true)
            .ignore_errors(true)
            .try_get_matches_from(&args)?;
        let config = Config::load(
            preview.get_one::<PathBuf>("config").map(PathBuf::as_path),
            preview.get_one::<PathBuf>("data_dir").map(PathBuf::as_path),
            None,
        )
        .ok();
        crate::messages::preview(
            preview.get_one::<String>("lang").map(String::as_str),
            config.as_ref().and_then(|c| c.settings.language.as_deref()),
        );
        Self::try_parse_from(args)
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct Search {
    #[arg(long, value_enum, default_value = "clickcount")]
    pub sort: crate::model::Sort,
    pub query: Option<String>,
    #[arg(long)]
    pub country: Option<String>,
    #[arg(long)]
    pub language: Option<String>,
    #[arg(long)]
    pub tag: Option<String>,
    #[arg(long, default_value_t = 0)]
    pub min_bitrate: u32,
    #[arg(long, default_value_t=100, value_parser=clap::value_parser!(u16).range(1..=1000))]
    pub limit: u16,
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
}
impl Search {
    pub fn filter(&self) -> Filter {
        Filter {
            sort: self.sort,
            query: self.query.clone().unwrap_or_default(),
            country: self.country.clone(),
            language: self.language.clone(),
            tag: self.tag.clone(),
            min_bitrate: self.min_bitrate,
            limit: usize::from(self.limit),
            offset: self.offset,
            ..Filter::default()
        }
    }
}

pub use crate::model::Page;

fn emit_page<T: serde::Serialize>(
    items: &[T],
    total: usize,
    page: &Page,
    json: bool,
) -> Result<()> {
    let has_more = page.offset.saturating_add(items.len()) < total;
    if json {
        emit(
            &serde_json::json!({"items":items,"total":total,"offset":page.offset,"limit": if page.all { None } else { Some(page.limit) },"has_more":has_more}),
        )?;
    } else {
        eprintln!(
            "{} / {total} {} · offset {} · {}",
            items.len(),
            crate::t!("cli_items"),
            page.offset,
            if has_more {
                crate::t!("cli_more")
            } else {
                crate::t!("cli_last")
            }
        );
    }
    Ok(())
}

fn collect_page<T>(
    store: &Store,
    page: &Page,
    count: impl FnOnce(&Store) -> Result<usize>,
    mut fetch: impl FnMut(&Store, usize) -> Result<Vec<T>>,
) -> Result<(Vec<T>, usize)> {
    store.read_snapshot(|store| {
        let total = count(store)?;
        let mut rows = fetch(store, page.offset)?;
        while page.all && page.offset.saturating_add(rows.len()) < total {
            let next = fetch(store, page.offset.saturating_add(rows.len()))?;
            if next.is_empty() {
                break;
            }
            rows.extend(next);
        }
        Ok((rows, total))
    })
}

fn list_stations(store: &Store, filter: Filter, page: &Page, json: bool) -> Result<()> {
    let (rows, total) = collect_page(
        store,
        page,
        |store| store.search_count(&filter),
        |store, offset| {
            store.search(&Filter {
                offset,
                limit: usize::from(page.limit),
                ..filter.clone()
            })
        },
    )?;
    if !json {
        print_stations(&rows, false)?;
    }
    emit_page(&rows, total, page, json)
}

#[derive(Subcommand)]
pub enum Action {
    Podcast {
        #[command(subcommand)]
        action: crate::podcast::Action,
    },
    /// Manage optional local speech recognition (no automatic downloads).
    Subtitles {
        #[command(subcommand)]
        action: crate::speech::Action,
    },
    /// Generate shell completion code without opening the database.
    Completions {
        shell: clap_complete::Shell,
    },
    /// Generate the radio(1) manual page.
    Man,
    Countries(FacetArgs),
    Languages(FacetArgs),
    Tags(FacetArgs),
    Tui {
        /// Start playing this stream, podcast feed, or episode.
        #[arg(value_name = "URL", value_parser = playback_url)]
        url: Option<String>,
        /// Pass the URL directly to mpv, skipping podcast detection.
        #[arg(long, requires = "url")]
        no_probe: bool,
    },
    Sync {
        #[arg(long)]
        accept_shrink: bool,
    },
    Search(Search),
    Info {
        uuid: String,
    },
    Play {
        #[arg(value_name = "UUID|URL", help = crate::t!("cli_play_target"))]
        uuid: String,
        /// Pass the URL directly to mpv, skipping podcast detection.
        #[arg(long)]
        no_probe: bool,
    },
    Random(Search),
    Favorites {
        #[command(subcommand)]
        action: Favorite,
    },
    History(Page),
    Station {
        #[command(subcommand)]
        action: StationAction,
    },
    Record {
        uuid: String,
        #[arg(long, value_parser=recorder::parse_duration, conflicts_with = "until")]
        duration: Option<Duration>,
        /// Stop recording at an RFC 3339 wall-clock timestamp (e.g. 2026-12-18T10:00:00+08:00).
        #[arg(long, value_parser=recorder::parse_until, conflicts_with = "duration")]
        until: Option<jiff::Timestamp>,
        /// Optional caller-supplied UUID for recording correlation.
        #[arg(long, value_parser=recorder::parse_recording_id)]
        id: Option<String>,
        #[arg(long)]
        output_dir: Option<PathBuf>,
    },
    Recordings {
        #[command(subcommand)]
        action: RecordingAction,
    },
    Doctor,
    /// List mpv audio output devices without starting playback.
    Devices,
}

#[derive(Args)]
pub struct FacetArgs {
    #[arg(long, default_value = "")]
    pub prefix: String,
}
#[derive(Subcommand)]
pub enum Favorite {
    List(Page),
    Add { uuid: String },
    Remove { uuid: String },
}
#[derive(Clone, Subcommand)]
pub enum StationAction {
    List(Page),
    #[command(flatten)]
    Change(crate::service::StationCommand),
}

pub(crate) enum StationRequest {
    List(Page),
    Change(crate::service::StationCommand),
}

impl StationAction {
    pub(crate) fn into_request(self) -> StationRequest {
        match self {
            Self::List(page) => StationRequest::List(page),
            Self::Change(command) => StationRequest::Change(command),
        }
    }
}
#[derive(Subcommand)]
pub enum RecordingAction {
    List(Page),
    Info {
        id: String,
    },
    /// Read recording transcript cues in bounded pages or time windows.
    Transcript {
        id: String,
        #[command(flatten)]
        query: crate::transcript::TranscriptQuery,
        /// Generate local offline captions for this stopped recording if missing.
        #[arg(long)]
        transcribe: bool,
    },
    Recover,
    Play {
        id: String,
    },
    Remove {
        id: String,
        /// Remove the index only, retaining the audio and sidecar files.
        #[arg(long)]
        index_only: bool,
    },
    Open,
}

fn emit(value: &impl serde::Serialize) -> Result<()> {
    if JSON_V2.get() {
        JSON_DATA.set(Some(serde_json::to_value(value)?));
        return Ok(());
    }
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
fn print_stations(rows: &[Station], json: bool) -> Result<()> {
    if json {
        return emit(&rows);
    }
    for s in rows {
        println!(
            "{}  {}{} [{}] {} kbps{}",
            s.stationuuid,
            if s.favorite { "★ " } else { "" },
            crate::clean_text(&s.name),
            crate::clean_text(&s.countrycode),
            s.bitrate,
            if s.active {
                ""
            } else {
                crate::t!("cli_inactive")
            }
        );
    }
    Ok(())
}

pub fn run(cli: Cli) -> Result<()> {
    JSON_V2.set(cli.json_v2);
    JSON_DATA.set(None);
    let v2 = cli.json_v2;
    let result = run_inner(cli);
    if v2 && result.is_ok() {
        println!("{}", serde_json::json!({"ok":true,"data":JSON_DATA.take()}));
    }
    JSON_V2.set(false);
    result
}

thread_local! {
    static JSON_V2: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static JSON_DATA: std::cell::Cell<Option<serde_json::Value>> = const { std::cell::Cell::new(None) };
}

fn run_inner(mut cli: Cli) -> Result<()> {
    cli.json |= cli.json_v2;
    let preview_config = Config::load(cli.config.as_deref(), cli.data_dir.as_deref(), None).ok();
    crate::messages::preview(
        cli.lang.as_deref(),
        preview_config
            .as_ref()
            .and_then(|c| c.settings.language.as_deref()),
    );
    if let Some(Action::Completions { shell }) = cli.command.as_ref() {
        crate::messages::preview(Some("en"), None);
        let mut bytes = Vec::new();
        clap_complete::generate(*shell, &mut Cli::command(), "radio", &mut bytes);
        return emit_generated(bytes, cli.json);
    }
    if matches!(cli.command, Some(Action::Man)) {
        let mut bytes = Vec::new();
        clap_mangen::Man::new(Cli::command()).render(&mut bytes)?;
        return emit_generated(bytes, cli.json);
    }
    if cli.json_v2 && matches!(cli.command, None | Some(Action::Tui { .. })) {
        bail!(
            crate::error::DomainError::new(crate::error::ErrorCode::UsageError)
                .with("detail", "--json-v2 requires a noninteractive subcommand")
        );
    }
    let action = match cli.command {
        Some(action) => action,
        None if io::stdin().is_terminal() && io::stdout().is_terminal() => Action::Tui {
            url: None,
            no_probe: false,
        },
        None => {
            Cli::command().print_help()?;
            println!();
            return Ok(());
        }
    };
    let config = Config::load(
        cli.config.as_deref(),
        cli.data_dir.as_deref(),
        cli.api_url.as_deref(),
    )?;
    crate::messages::init(cli.lang.as_deref(), config.settings.language.as_deref());
    config.prepare()?;
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
    let mut store = Store::open(&config.data_dir.join("radio.db"))?;
    match action {
        Action::Podcast { action } => match action {
            action @ (crate::podcast::Action::Queue {
                action: crate::podcast::QueueAction::Start { .. },
            }
            | crate::podcast::Action::Resume) => {
                run_playback(config, stop, |engine| engine.podcast_action(action))?;
            }
            crate::podcast::Action::Play {
                id,
                from_start,
                speed,
            } => {
                run_playback(config, stop, |engine| {
                    engine.play_episode(&id, from_start, speed)
                })?;
            }
            crate::podcast::Action::Queue {
                action: crate::podcast::QueueAction::Play { auto_next },
            } => {
                run_playback(config, stop, |engine| engine.play_podcast_queue(auto_next))?;
            }
            crate::podcast::Action::Transcript {
                id,
                query,
                transcribe,
            } => {
                let page = crate::podcast::transcript::query_or_transcribe(
                    &config, &store, &id, &query, transcribe, &stop,
                )?;
                if cli.json {
                    emit(&page)?;
                } else {
                    let text = crate::transcript::format_page(&page, query.format);
                    if !text.is_empty() {
                        println!("{text}");
                    }
                }
            }
            action => {
                let _lock = if matches!(
                    &action,
                    crate::podcast::Action::Subtitles {
                        transcribe: true,
                        ..
                    } | crate::podcast::Action::Download { .. }
                        | crate::podcast::Action::Downloads {
                            action: crate::podcast::DownloadAction::Resume { .. }
                                | crate::podcast::DownloadAction::Remove { .. }
                        }
                        | crate::podcast::Action::Mark { .. }
                        | crate::podcast::Action::MarkBatch { .. }
                ) {
                    Some(crate::process::MediaLock::acquire(&config.runtime_dir)?)
                } else {
                    None
                };
                crate::podcast::set_cli_progress(
                    !cli.json && std::io::IsTerminal::is_terminal(&std::io::stderr()),
                );
                let mut value = crate::podcast::manage(&config, &store, action, &stop)?;
                if cli.json {
                    emit(&value)?;
                } else {
                    crate::podcast::sanitize_output(&mut value);
                    println!("{}", crate::podcast::text_output(&value));
                }
            }
        },
        Action::Completions { .. } | Action::Man => unreachable!(),
        Action::Countries(ref args) | Action::Languages(ref args) | Action::Tags(ref args) => {
            let kind = match action {
                Action::Countries(_) => crate::model::FacetKind::Country,
                Action::Languages(_) => crate::model::FacetKind::Language,
                _ => crate::model::FacetKind::Tag,
            };
            let facets = store.facets(kind, &args.prefix)?;
            if cli.json {
                emit(&facets)?;
            } else {
                for facet in facets {
                    println!("{}\t{}", crate::clean_text(&facet.value), facet.count);
                }
            }
        }
        Action::Tui { url, no_probe } => {
            drop(store);
            crate::tui::run_with_url(config, stop, url, no_probe)?;
        }
        Action::Doctor => doctor(&config, cli.json, &stop)?,
        Action::Subtitles { action } => emit(&crate::speech::manage(&config, action, &stop)?)?,
        Action::Devices => {
            let devices = crate::player::audio_devices(&config, &stop)?;
            if cli.json {
                emit(&devices)?;
            } else {
                for device in devices {
                    println!(
                        "{}\t{}",
                        crate::clean_text(&device.name),
                        crate::clean_text(&device.description)
                    );
                }
            }
        }
        Action::Sync { accept_shrink } => {
            let mut directory = Directory::new(&config, stop.clone())?;
            let count = directory.sync_with_policy(
                &mut store,
                |n| eprintln!("{}", crate::t!("cli_sync_progress", "count" => n)),
                accept_shrink,
            )?;
            if cli.json {
                emit(&serde_json::json!({"stations":count,"last_sync":store.meta("last_sync")?}))?;
            } else {
                println!("{}", crate::t!("cli_sync_done", "count" => count));
            }
        }
        Action::Search(search) => print_stations(&store.search(&search.filter())?, cli.json)?,
        Action::Info { uuid } => emit(&store.station(&uuid)?)?,
        Action::History(page) => list_stations(
            &store,
            Filter {
                history: true,
                ..Filter::default()
            },
            &page,
            cli.json,
        )?,
        Action::Favorites { action } => match action {
            Favorite::List(page) => list_stations(
                &store,
                Filter {
                    favorites: true,
                    ..Filter::default()
                },
                &page,
                cli.json,
            )?,
            Favorite::Add { ref uuid } | Favorite::Remove { ref uuid } => {
                let added = matches!(action, Favorite::Add { .. });
                let station = store.station(uuid)?;
                store.favorite(uuid, added)?;
                if cli.json {
                    emit(&serde_json::json!({
                        "stationuuid": uuid,
                        "name": station.name,
                        "favorite": added,
                    }))?;
                } else {
                    println!(
                        "{}：{}",
                        if added {
                            crate::t!("cli_favorited")
                        } else {
                            crate::t!("cli_unfavorited")
                        },
                        crate::clean_text(&station.name)
                    );
                }
            }
        },
        Action::Station { action } => match action.into_request() {
            StationRequest::List(page) => list_stations(
                &store,
                Filter {
                    custom: true,
                    ..Filter::default()
                },
                &page,
                cli.json,
            )?,
            StationRequest::Change(command) => {
                use crate::service::StationChange;
                match crate::service::change_station(&mut store, command)? {
                    StationChange::Added(station) => {
                        if cli.json {
                            emit(&station)?;
                        } else {
                            println!("{}", station.stationuuid);
                        }
                    }
                    StationChange::Updated(station) => emit(&station)?,
                    StationChange::Removed {
                        uuid,
                        placeholder_kept,
                    } => emit(
                        &serde_json::json!({"stationuuid":uuid,"removed":true,"placeholder_kept":placeholder_kept}),
                    )?,
                    StationChange::Backups { urls, .. } => emit(&urls)?,
                }
            }
        },
        Action::Recordings {
            action: RecordingAction::Info { id },
        } => emit(&store.recording(&id)?)?,
        Action::Recordings {
            action:
                RecordingAction::Transcript {
                    id,
                    query,
                    transcribe,
                },
        } => {
            query.validate()?;
            let record = if transcribe {
                crate::transcript::transcribe_recording(&config, &store, &id, &stop)?
            } else {
                store.recording(&id)?
            };
            let loaded = crate::transcript::load_recording_cache(&config, &record)?;
            let page = crate::transcript::build_page(record.id, "recording", loaded, &query)?;
            if cli.json {
                emit(&page)?;
            } else {
                let text = crate::transcript::format_page(&page, query.format);
                if !text.is_empty() {
                    println!("{text}");
                }
            }
        }
        Action::Recordings {
            action: RecordingAction::Play { id },
        } => {
            drop(store);
            run_playback(config, stop, |engine| engine.play_recording(&id))?;
        }
        Action::Recordings {
            action: RecordingAction::Remove { id, index_only },
        } => {
            crate::service::delete_recording_with_config(&config, &store, &id, index_only)?;
            emit(&serde_json::json!({"id":id,"removed":true,"index_only":index_only}))?;
        }
        Action::Recordings {
            action: RecordingAction::Open,
        } => {
            crate::service::open_recordings(&config.recording_dir, &stop)?;
        }
        Action::Recordings {
            action: RecordingAction::Recover,
        } => {
            let warnings = recorder::recover_in(&store, Some(&config.runtime_dir))?;
            if cli.json {
                emit(&serde_json::json!({"warnings": warnings}))?;
            } else if warnings.is_empty() {
                println!("{}", crate::t!("cli_recovered"));
            } else {
                for warning in &warnings {
                    eprintln!("{warning}");
                }
            }
            if !warnings.is_empty() {
                bail!("{}", crate::t!("cli_recovery_pending"));
            }
        }
        Action::Recordings {
            action: RecordingAction::List(page),
        } => {
            let (records, total) =
                collect_page(&store, &page, Store::recordings_count, |store, offset| {
                    store.recordings_page(usize::from(page.limit), offset)
                })?;
            emit_page(&records, total, &page, cli.json)?;
            if !cli.json {
                for r in records {
                    println!(
                        "{} {} {} {}",
                        r.id,
                        r.status,
                        crate::clean_text(&r.station_name),
                        crate::clean_text(&r.path)
                    );
                    if r.reconnects > 0 {
                        println!(
                            "  {}",
                            crate::t!("recording_reconnected", "count" => r.reconnects)
                        );
                    }
                    if let Some(error) = r.error {
                        for line in error.lines() {
                            // Keep tabs so diagnostic columns stay aligned, as the
                            // recorder and TUI already do; other control
                            // characters remain filtered out.
                            let line: String = line
                                .chars()
                                .filter(|c| !c.is_control() || *c == '\t')
                                .collect();
                            println!("  {line}");
                        }
                    }
                }
            }
        }
        Action::Play { uuid, no_probe } => {
            drop(store);
            run_playback(config, stop, |engine| {
                if no_probe || uuid::Uuid::parse_str(&uuid).is_ok() {
                    engine.play(&uuid)
                } else {
                    engine.start_url_playback(uuid, false)
                }
            })?;
        }
        Action::Random(search) => {
            drop(store);
            run_playback(config, stop, |engine| {
                if engine.store().count()? == 0 {
                    eprintln!("{}", crate::t!("cli_bootstrap"));
                    engine.bootstrap()?;
                }
                engine.random(search.filter())
            })?;
        }
        Action::Record {
            uuid,
            duration,
            until,
            id,
            output_dir,
        } => {
            let mut directory = Directory::new(&config, stop.clone())?;
            eprintln!("{}", crate::t!("cli_probe"));
            let mut rec = recorder::standalone_start(
                &config,
                &store,
                &mut directory,
                &uuid,
                duration,
                until,
                id.as_deref(),
                output_dir.as_deref(),
                &stop,
            )?;
            let recording_id = rec.record.id.clone();
            let start_msg = if rec.space_estimated {
                crate::t!("recording_started")
            } else {
                crate::t!("recording_space_unestimated")
            };
            eprintln!("{start_msg} · Ctrl-C: {}", rec.record.path);
            let mut poll_error = None;
            while !stop.load(Ordering::Relaxed) {
                match rec.poll() {
                    Ok(true) => break,
                    Ok(false) => {
                        let wait = rec.poll_sleep_budget();
                        if !wait.is_zero() {
                            thread::sleep(wait);
                        }
                    }
                    Err(error) => {
                        poll_error = Some(error);
                        break;
                    }
                }
            }
            let finish_stop = Arc::new(AtomicBool::new(false));
            if let Some(error) = poll_error {
                let _ = rec.finish_cancellable(&config, &store, Some("poll failed"), &finish_stop);
                return Err(recorder::attach_recording_id(error, &recording_id));
            }
            let record = match rec.finish_cancellable(&config, &store, None, &finish_stop) {
                Ok(record) => record,
                Err(error) => {
                    return Err(recorder::attach_recording_id(error, &recording_id));
                }
            };
            if cli.json {
                emit(&vec![record.clone()])?;
            } else {
                let mut summary = crate::t!(
                    "recording_result",
                    "status" => &record.status,
                    "path" => &record.path
                );
                if record.reconnects > 0 {
                    summary.push_str(&format!(
                        " · {}",
                        crate::t!("recording_reconnected", "count" => record.reconnects)
                    ));
                }
                if record.status != "complete"
                    && let Some(err) = &record.error
                {
                    summary.push_str(&format!(" ({err})"));
                }
                println!("{}", crate::clean_text(&summary));
            }
            if record.status != "complete" {
                bail!(
                    crate::error::DomainError::new(crate::error::ErrorCode::RecordingIncomplete)
                        .with("recording_id", &record.id)
                );
            }
        }
    }
    Ok(())
}

fn emit_generated(bytes: Vec<u8>, json: bool) -> Result<()> {
    if json {
        emit(&String::from_utf8(bytes)?)
    } else {
        use std::io::Write;
        io::stdout().write_all(&bytes)?;
        Ok(())
    }
}

fn run_playback(
    config: Config,
    stop: Arc<AtomicBool>,
    start: impl FnOnce(&mut Engine) -> Result<()>,
) -> Result<()> {
    let mut engine = Engine::new(config, stop.clone())?;
    start(&mut engine)?;
    playback_loop(&mut engine, &stop)
}

fn playback_loop(engine: &mut Engine, stop: &AtomicBool) -> Result<()> {
    let mut previous = String::new();
    while !stop.load(Ordering::Relaxed) && !engine.playback_failed() && engine.playback_active() {
        engine.tick()?;
        let line = format!(
            "{} | {} | {}",
            engine
                .status()
                .station
                .as_ref()
                .map(|s| crate::clean_text(&s.name))
                .unwrap_or_default(),
            engine.status().title,
            engine.status().message
        );
        if line != previous {
            eprintln!("{line}");
            previous = line;
        }
        thread::sleep(Duration::from_millis(100));
    }
    engine.shutdown()?;
    if engine.playback_failed() {
        if let Some(error) = engine.playback_error() {
            return Err(error.clone().into());
        }
        bail!("{}", engine.status().message);
    }
    Ok(())
}

fn doctor(config: &Config, json: bool, stop: &Arc<AtomicBool>) -> Result<()> {
    let (report, failed) = crate::service::doctor_report(config, stop)?;
    if json {
        emit(&report)?;
    } else {
        for check in report["checks"].as_array().into_iter().flatten() {
            println!(
                "{} {}: {}",
                if check["ok"] == true { "OK" } else { "FAIL" },
                check["name"].as_str().unwrap_or(""),
                crate::clean_text(check["detail"].as_str().unwrap_or(""))
            );
        }
    }
    if failed {
        if let Some(check) = report["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|check| check["code"] == "missing_dependency")
        {
            bail!(
                crate::error::DomainError::new(crate::error::ErrorCode::MissingDependency)
                    .with("program", check["name"].as_str().unwrap_or(""))
            );
        }
        bail!("{}", crate::t!("cli_doctor_failed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_export_keeps_its_rows_when_favorites_change_between_pages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("radio.db");
        let reader = Store::open(&path)?;
        let writer = Store::open(&path)?;
        for name in ["a", "b"] {
            let id = uuid::Uuid::new_v4().to_string();
            writer.upsert(&Station {
                stationuuid: id.clone(),
                name: name.into(),
                active: true,
                ..Default::default()
            })?;
            writer.favorite(&id, true)?;
        }
        let filter = Filter {
            favorites: true,
            limit: 1,
            ..Default::default()
        };
        let page = Page {
            offset: 0,
            limit: 1,
            all: true,
        };
        let (rows, total) = collect_page(
            &reader,
            &page,
            |s| s.search_count(&filter),
            |s, offset| {
                let rows = s.search(&Filter {
                    offset,
                    ..filter.clone()
                })?;
                if offset == 0 {
                    writer.favorite(&rows[0].stationuuid, false)?;
                }
                Ok(rows)
            },
        )?;
        assert_eq!(total, 2);
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].stationuuid, rows[1].stationuuid);
        assert_eq!(reader.search_count(&filter)?, 1);
        Ok(())
    }
}
