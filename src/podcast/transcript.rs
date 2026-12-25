//! Finite episode captions use media time, never the live capture clock.
pub use super::Transcript;
use super::{Episode, EpisodeMedia, error};
use crate::{
    config::Config,
    error::{DomainError, ErrorCode},
    speech::Segment,
    store::Store,
};
use anyhow::{Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) const DOWNLOADING: u64 = u64::MAX;

const LIMIT: u64 = 10 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct Cache {
    version: u8,
    media: EpisodeMedia,
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_ms: Option<u64>,
    segments: Vec<Segment>,
}

fn invalid() -> anyhow::Error {
    error(crate::t!("podcast_subtitle_invalid"))
}
pub(super) fn check(stop: &AtomicBool) -> Result<()> {
    ensure!(
        !stop.load(Ordering::Relaxed),
        DomainError::new(ErrorCode::Cancelled)
    );
    Ok(())
}
pub(crate) fn path(config: &Config, episode: &Episode) -> PathBuf {
    // IDs normally are UUIDs; hash anyway so imported or corrupt IDs cannot escape.
    use sha2::{Digest, Sha256};
    let key = format!("{:x}", Sha256::digest(episode.id.as_bytes()));
    config
        .data_dir
        .join("podcasts/transcripts")
        .join(format!("{key}.json"))
}
pub(super) fn read(path: &Path) -> Result<Vec<u8>> {
    let mut data = vec![];
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= LIMIT, invalid());
    Ok(data)
}
pub(super) fn validate(segments: &mut [Segment]) -> Result<()> {
    ensure!(segments.len() <= 100_000, invalid());
    for s in segments.iter_mut() {
        ensure!(s.end_ms > s.start_ms, invalid());
        s.epoch = 0;
        s.text = crate::clean_text(&s.text);
        ensure!(!s.text.trim().is_empty(), invalid());
    }
    segments.sort_by_key(|s| (s.start_ms, s.end_ms));
    Ok(())
}
#[cfg(test)]
fn cached(config: &Config, episode: &Episode) -> Result<Option<Vec<Segment>>> {
    Ok(cached_detailed(config, episode)?.map(|c| c.segments))
}

fn normalize_language(lang: Option<String>) -> Option<String> {
    lang.map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
}

pub(super) enum DiskCacheState {
    Absent,
    Matched(crate::transcript::TranscriptInput),
    MediaMismatch,
}

fn inspect_cached_detailed(config: &Config, episode: &Episode) -> Result<DiskCacheState> {
    let p = path(config, episode);
    if !p.exists() {
        return Ok(DiskCacheState::Absent);
    }
    let raw = read(&p)?;
    let mut c: Cache = serde_json::from_slice(&raw)?;
    if c.version != 1 {
        return Ok(DiskCacheState::Absent);
    }
    if c.media != episode.media() {
        return Ok(DiskCacheState::MediaMismatch);
    }
    // Explicit imports and generated captions stay usable offline. Feed captions
    // are invalidated when their source disappears or changes.
    if c.source.starts_with("http") && !episode.transcripts.iter().any(|t| t.url == c.source) {
        return Ok(DiskCacheState::Absent);
    }
    validate(&mut c.segments)?;
    let (source, fallback_lang, source_revision): (&'static str, Option<String>, Option<String>) =
        if c.source.starts_with("http") {
            let lang = episode
                .transcripts
                .iter()
                .find(|t| t.url == c.source)
                .and_then(|t| t.language.clone());
            ("feed", lang, Some(c.source.clone()))
        } else if c.source == "import" {
            (
                "import",
                None,
                Some(crate::translate::cache::sha256_hex(&raw)),
            )
        } else {
            (
                "local-asr",
                crate::transcript::parse_asr_language(&c.source),
                None,
            )
        };
    let end_ms = c
        .end_ms
        .or(episode.observed_duration_ms)
        .or(episode.duration_ms)
        .or_else(|| c.segments.last().map(|s| s.end_ms));
    let covered_ranges_ms = end_ms.map(|end| vec![[0, end]]).unwrap_or_default();
    Ok(DiskCacheState::Matched(
        crate::transcript::TranscriptInput {
            source,
            language: normalize_language(c.language.or(fallback_lang)),
            source_revision,
            coverage: "complete",
            covered_ranges_ms,
            end_ms,
            segments: c.segments,
        },
    ))
}

fn cached_detailed(
    config: &Config,
    episode: &Episode,
) -> Result<Option<crate::transcript::TranscriptInput>> {
    Ok(match inspect_cached_detailed(config, episode)? {
        DiskCacheState::Matched(input) => Some(input),
        _ => None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OverwritePolicy {
    /// Always replace existing complete cache (explicit user import).
    Replace,
    /// Never overwrite an explicit user import that exists or arrived concurrently.
    PreserveImport,
    /// Never overwrite any existing complete cache (feed fetch / windowed ASR).
    PreserveAny,
}

pub(crate) fn save(
    config: &Config,
    episode: &Episode,
    source: String,
    segments: Vec<Segment>,
    stop: &AtomicBool,
) -> Result<Vec<Segment>> {
    let policy = if source.starts_with("http") {
        OverwritePolicy::PreserveAny
    } else if source == "import" {
        OverwritePolicy::Replace
    } else {
        OverwritePolicy::PreserveImport
    };
    Ok(save_detailed(config, episode, source, None, segments, policy, stop)?.segments)
}

pub(super) fn save_detailed(
    config: &Config,
    episode: &Episode,
    source: String,
    language: Option<String>,
    segments: Vec<Segment>,
    policy: OverwritePolicy,
    stop: &AtomicBool,
) -> Result<crate::transcript::TranscriptInput> {
    save_detailed_with_end(
        config, episode, source, language, None, segments, policy, stop,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn save_detailed_with_end(
    config: &Config,
    episode: &Episode,
    source: String,
    language: Option<String>,
    confirmed_end_ms: Option<u64>,
    mut segments: Vec<Segment>,
    policy: OverwritePolicy,
    stop: &AtomicBool,
) -> Result<crate::transcript::TranscriptInput> {
    check(stop)?;
    validate(&mut segments)?;
    let p = path(config, episode);
    fs::create_dir_all(p.parent().unwrap())?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(p.with_extension("lock"))?;
    lock.lock_exclusive()?;
    check(stop)?;
    // Protect existing complete/imported captions under the exclusive cache lock
    // so slow fetches or ASR runs never silently clobber concurrent imports.
    if policy != OverwritePolicy::Replace
        && let Ok(Some(existing)) = cached_detailed(config, episode)
        && (policy == OverwritePolicy::PreserveAny || existing.source == "import")
    {
        return Ok(existing);
    }
    let normalized_source: &'static str = if source.starts_with("http") {
        "feed"
    } else if source == "import" {
        "import"
    } else {
        "local-asr"
    };
    let normalized_lang = normalize_language(language);
    let source_revision = match normalized_source {
        "feed" => Some(source.clone()),
        _ => None,
    };
    let data = serde_json::to_vec(&Cache {
        version: 1,
        media: episode.media(),
        source,
        language: normalized_lang.clone(),
        end_ms: confirmed_end_ms,
        segments: segments.clone(),
    })?;
    let source_revision = if normalized_source == "import" {
        Some(crate::translate::cache::sha256_hex(&data))
    } else {
        source_revision
    };
    ensure!(data.len() as u64 <= LIMIT, invalid());
    check(stop)?;
    if policy == OverwritePolicy::Replace {
        crate::translate::cache::invalidate_item(config, "episode", &episode.id)?;
    }
    crate::files::write_atomic(&p, &data, None)?;
    let end_ms = confirmed_end_ms
        .or(episode.observed_duration_ms)
        .or(episode.duration_ms)
        .or_else(|| segments.last().map(|s| s.end_ms));
    let covered_ranges_ms = end_ms.map(|end| vec![[0, end]]).unwrap_or_default();
    Ok(crate::transcript::TranscriptInput {
        source: normalized_source,
        language: normalized_lang,
        source_revision,
        coverage: "complete",
        covered_ranges_ms,
        end_ms,
        segments,
    })
}

/// SRT and WebVTT cues. Layout/style metadata is ignored; text is always plain.
pub fn parse(data: &[u8]) -> Result<Vec<Segment>> {
    let text = std::str::from_utf8(data)
        .map_err(|_| invalid())?
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n");
    ensure!(data.len() as u64 <= LIMIT, invalid());
    let mut segments = vec![];
    for block in text.split("\n\n") {
        let lines: Vec<_> = block.lines().collect();
        if lines.first().is_none_or(|l| {
            l.starts_with("NOTE") || l.starts_with("STYLE") || l.starts_with("REGION")
        }) {
            continue;
        }
        let Some(index) = lines.iter().position(|l| l.contains("-->")) else {
            continue;
        };
        let (start, end) = lines[index].split_once("-->").ok_or_else(invalid)?;
        let start_ms = timestamp(start.trim())?;
        let end_ms = timestamp(end.split_whitespace().next().ok_or_else(invalid)?)?;
        let body = lines[index + 1..].join("\n");
        let body = if super::feed::is_plain_text(&body) {
            super::feed::collapse_whitespace(&body)
        } else {
            let stripped = scraper::Html::parse_fragment(&body)
                .root_element()
                .text()
                .collect::<Vec<_>>()
                .join("");
            super::feed::collapse_whitespace(&stripped)
        };
        segments.push(Segment {
            epoch: 0,
            start_ms,
            end_ms,
            text: body,
        });
    }
    ensure!(!segments.is_empty(), invalid());
    validate(&mut segments)?;
    Ok(segments)
}
fn timestamp(s: &str) -> Result<u64> {
    let normalized = s.replace(',', ".");
    let fields: Vec<_> = normalized.split(':').collect();
    ensure!((2..=3).contains(&fields.len()), invalid());
    let mut total = 0u64;
    for (i, part) in fields.iter().enumerate() {
        let value = if i + 1 == fields.len() {
            let (whole, fraction) = part.split_once('.').ok_or_else(invalid)?;
            ensure!(
                !whole.is_empty()
                    && whole.bytes().all(|c| c.is_ascii_digit())
                    && fraction.len() == 3
                    && fraction.bytes().all(|c| c.is_ascii_digit()),
                invalid()
            );
            let seconds = whole.parse::<u64>().map_err(|_| invalid())?;
            ensure!(seconds < 60, invalid());
            seconds * 1000 + fraction.parse::<u64>().map_err(|_| invalid())?
        } else {
            ensure!(
                !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()),
                invalid()
            );
            let n = part.parse::<u64>().map_err(|_| invalid())?;
            ensure!(i == 0 && fields.len() == 3 || n < 60, invalid());
            n.checked_mul(1000).ok_or_else(invalid)?
        };
        total = total
            .checked_mul(60)
            .and_then(|t| t.checked_add(value))
            .ok_or_else(invalid)?;
    }
    Ok(total)
}

pub(crate) fn load(
    config: &Config,
    episode: &Episode,
    stop: &Arc<AtomicBool>,
) -> Result<Option<Vec<Segment>>> {
    Ok(load_detailed(config, episode, stop)?.map(|loaded| loaded.segments))
}

pub(crate) fn load_detailed(
    config: &Config,
    episode: &Episode,
    stop: &Arc<AtomicBool>,
) -> Result<Option<crate::transcript::TranscriptInput>> {
    check(stop)?;
    if let Some(loaded) = cached_detailed(config, episode)? {
        return Ok(Some(loaded));
    }
    if let Some(loaded) = super::progressive::load_partial_detailed(config, episode)? {
        return Ok(Some(loaded));
    }
    let mut last_error = None;
    for t in &episode.transcripts {
        if !matches!(
            t.mime.as_str(),
            "text/vtt" | "application/x-subrip" | "text/srt"
        ) {
            continue;
        }
        let result = (|| {
            check(stop)?;
            let url = super::feed::url(&t.url, None)?;
            let response = super::feed::client(config)?
                .get(url)
                .send()
                .map_err(super::feed::network_error)?;
            let (_, data) = super::feed::body(response, stop)?;
            save_detailed(
                config,
                episode,
                t.url.clone(),
                t.language.clone(),
                parse(&data)?,
                OverwritePolicy::PreserveAny,
                stop,
            )
        })();
        match result {
            Ok(loaded) => return Ok(Some(loaded)),
            Err(e) => {
                check(stop)?;
                last_error = Some(e);
            }
        }
    }
    if let Some(e) = last_error {
        return Err(e);
    }
    Ok(None)
}

pub(super) fn has_complete_or_imported(config: &Config, episode: &Episode) -> Result<bool> {
    Ok(cached_detailed(config, episode)?.is_some())
}

fn current_episode(store: &Store, episode: &Episode) -> Result<Episode> {
    let fresh = store.podcast_episode(&episode.id).map_err(|err| {
        if Store::is_busy(&err) {
            err
        } else {
            error(crate::t!("translate_source_changed"))
        }
    })?;
    ensure!(
        fresh.media() == episode.media(),
        error(crate::t!("translate_source_changed"))
    );
    Ok(fresh)
}

fn translation_input(
    config: &Config,
    episode: &Episode,
    confirmed_media: bool,
    source: &str,
    version: &str,
    allow_unflushed_asr: bool,
) -> Result<Option<crate::transcript::TranscriptInput>> {
    let changed = || error(crate::t!("translate_source_changed"));
    let input = match inspect_cached_detailed(config, episode)? {
        DiskCacheState::Matched(input) => input,
        state => {
            // A previous enclosure can leave its files behind. Only the store
            // can confirm which media is current in that case.
            ensure!(source == "local-asr", changed());
            ensure!(
                confirmed_media || matches!(state, DiskCacheState::Absent),
                changed()
            );
            match super::progressive::inspect_partial_detailed(config, episode)? {
                DiskCacheState::Matched(input) => input,
                state => {
                    ensure!(
                        confirmed_media || matches!(state, DiskCacheState::Absent),
                        changed()
                    );
                    ensure!(allow_unflushed_asr, changed());
                    return Ok(None);
                }
            }
        }
    };
    ensure!(input.source_version_tag() == version, changed());
    Ok(Some(input))
}

// CLI callers already have a store. The TUI opens its reader on the worker thread.
fn translation_episode(
    config: &Config,
    store: Option<&Store>,
    episode: &Episode,
) -> Result<Option<Episode>> {
    if let Some(store) = store {
        return current_episode(store, episode).map(Some);
    }
    let db = config.data_dir.join("radio.db");
    if !db.try_exists()? {
        return Ok(None);
    }
    current_episode(&Store::open_reader(&db)?, episode).map(Some)
}

#[derive(PartialEq, Eq)]
pub(crate) struct CaptionFiles {
    complete: Option<crate::transcript::AudioFileStamp>,
    partial: Option<crate::transcript::AudioFileStamp>,
}

impl CaptionFiles {
    pub(crate) fn read(config: &Config, episode: &Episode) -> Result<Self> {
        let file = path(config, episode);
        Ok(Self {
            complete: crate::transcript::stat_audio_file(&file)?,
            partial: crate::transcript::stat_audio_file(&file.with_extension("partial.json"))?,
        })
    }

    /// Appending another window or promoting a checkpoint is safe if the
    /// original cues are still present. Never advance the stamp after verifying
    /// only the first batch of a multi-batch page.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify<'a>(
        &mut self,
        config: &Config,
        store: Option<&Store>,
        episode: &Episode,
        source: &str,
        version: &str,
        active: bool,
        keys: impl Iterator<Item = (u64, &'a str)>,
    ) -> Result<()> {
        let fresh = translation_episode(config, store, episode)?;
        let current = fresh.as_ref().unwrap_or(episode);
        let files = Self::read(config, current)?;
        if *self == files && current.transcripts == episode.transcripts {
            return Ok(());
        }
        if let Some(input) =
            translation_input(config, current, fresh.is_some(), source, version, active)?
        {
            // A running TUI can publish cues before the current window is
            // committed. Only exempt those outside the checkpoint's coverage.
            let ranges = &input.covered_ranges_ms;
            let mut missing: std::collections::HashSet<_> = keys
                .filter(|(ms, _)| {
                    if !active || input.coverage == "complete" {
                        return true;
                    }
                    let i = ranges.partition_point(|range| range[1] <= *ms);
                    ranges.get(i).is_some_and(|range| range[0] <= *ms)
                })
                .map(|(_, key)| key)
                .collect();
            for cue in input.segments {
                if missing.is_empty() {
                    break;
                }
                missing.remove(
                    crate::translate::cue_key(cue.start_ms, cue.end_ms, &cue.text).as_str(),
                );
            }
            ensure!(
                missing.is_empty(),
                error(crate::t!("translate_source_changed"))
            );
        }
        *self = files;
        Ok(())
    }
}

fn try_acquire_shared_lock(lock_file: &fs::File) -> Result<bool> {
    match fs2::FileExt::try_lock_shared(lock_file) {
        Ok(()) => Ok(true),
        Err(err)
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
        {
            Ok(false)
        }
        Err(err) => Err(err.into()),
    }
}

/// Verify under the shared transcript lock and acquire inference before
/// changing the epoch. All guards drop on contention before either caller waits.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_start_episode_translation(
    config: &Config,
    store: Option<&Store>,
    episode: &Episode,
    expected_source: &str,
    expected_source_version: &str,
    media_fp: &str,
    allow_unflushed_asr: bool,
    cancel: &AtomicBool,
) -> Result<(crate::translate::models::InferenceLock, i64)> {
    crate::error::check_cancelled(cancel)?;
    let p = path(config, episode);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(p.with_extension("lock"))?;
    if !try_acquire_shared_lock(&lock_file)? {
        anyhow::bail!(DomainError::new(ErrorCode::SubtitleBusy));
    }
    // A feed refresh can remove a transcript URL without changing the audio.
    let fresh = translation_episode(config, store, episode)?;
    translation_input(
        config,
        fresh.as_ref().unwrap_or(episode),
        fresh.is_some(),
        expected_source,
        expected_source_version,
        allow_unflushed_asr,
    )?;
    crate::error::check_cancelled(cancel)?;
    let inference = crate::translate::models::acquire_inference(config)?;
    let epoch = crate::translate::cache::try_prepare_item(
        config,
        "episode",
        &episode.id,
        media_fp,
        expected_source_version,
        cancel,
    )?;
    Ok((inference, epoch))
}

#[cfg(test)]
pub(crate) fn prepare_episode_translation_epoch_nonblocking(
    config: &Config,
    episode: &Episode,
    source: &str,
    version: &str,
    media_fp: &str,
    active: bool,
    cancel: &AtomicBool,
) -> Result<i64> {
    try_start_episode_translation(
        config, None, episode, source, version, media_fp, active, cancel,
    )
    .map(|(_, epoch)| epoch)
}

pub(crate) fn query_or_transcribe(
    config: &Config,
    store: &Store,
    id: &str,
    query: &crate::transcript::TranscriptQuery,
    transcribe: bool,
    stop: &Arc<AtomicBool>,
) -> Result<crate::transcript::TranscriptPage> {
    let mode = query.effective_translation_mode(config)?;
    let resolved_id = store.podcast_episode_id(id)?;
    let episode = store.podcast_episode(&resolved_id)?;
    let confirmed_past_eof = if transcribe {
        super::progressive::generate_range(config, store, &episode, query.from, query.to, stop)?
    } else {
        false
    };
    // Capture before loading so a replacement between read and stat is visible.
    let mut files = query
        .translate
        .then(|| CaptionFiles::read(config, &episode))
        .transpose()?;
    let loaded = load_detailed(config, &episode, stop)?;
    let loaded_source = loaded.as_ref().map_or("episode", |l| l.source);
    let sample_owned: Vec<String> = loaded
        .as_ref()
        .map(|l| l.segments.iter().take(80).map(|s| s.text.clone()).collect())
        .unwrap_or_default();
    let source_version = loaded
        .as_ref()
        .map(crate::transcript::TranscriptInput::source_version_tag);
    let mut page = crate::transcript::build_page_with_eof(
        episode.id.clone(),
        "episode",
        loaded,
        query,
        confirmed_past_eof,
    )?;
    if mode != crate::config::SubtitleTranslationMode::Off {
        let media_fp = crate::translate::cache::episode_media_fingerprint(&episode);
        let sv = source_version.unwrap_or_else(|| "episode:-:-".into());
        let page_cue_keys: Vec<_> = page
            .items
            .iter()
            .filter(|c| !crate::translate::should_skip_translation(&c.text))
            .map(|c| {
                (
                    c.start_ms,
                    crate::translate::cue_key(c.start_ms, c.end_ms, &c.text),
                )
            })
            .collect();
        let sample_refs: Vec<&str> = sample_owned.iter().map(String::as_str).collect();
        crate::transcript::apply_page_translation(
            config,
            "episode",
            &episode.id,
            &media_fp,
            &sv,
            &sample_refs,
            &mut page,
            query,
            stop,
            || {
                crate::translate::cache::retry_write(stop, || {
                    loop {
                        match try_start_episode_translation(
                            config,
                            Some(store),
                            &episode,
                            loaded_source,
                            &sv,
                            &media_fp,
                            false,
                            stop,
                        ) {
                            Err(err)
                                if err
                                    .downcast_ref::<DomainError>()
                                    .is_some_and(|e| e.code == ErrorCode::SubtitleBusy) =>
                            {
                                std::thread::sleep(std::time::Duration::from_millis(25));
                            }
                            result => break result,
                        }
                    }
                })
            },
            || {
                if let Some(files) = &mut files {
                    files.verify(
                        config,
                        Some(store),
                        &episode,
                        loaded_source,
                        &sv,
                        false,
                        page_cue_keys.iter().map(|(ms, k)| (*ms, k.as_str())),
                    )?;
                }
                Ok(())
            },
        )?;
    }
    Ok(page)
}

fn prepare_audio(
    config: &Config,
    store: &Store,
    episode: &Episode,
    stop: &Arc<AtomicBool>,
    progress: Option<&std::sync::atomic::AtomicU64>,
) -> Result<(super::Download, super::download::EpisodeAudioLock)> {
    if let Some(audio_lock) =
        super::download::EpisodeAudioLock::try_acquire_shared(config, &episode.id)?
        && let Some(download) = store
            .podcast_download(&episode.id)?
            .filter(|d| d.offline_path(episode).is_some())
    {
        ensure!(
            download.matches_media(episode),
            error(crate::t!("podcast_subtitle_changed"))
        );
        if let Some(progress) = progress {
            progress.store(0, Ordering::Relaxed);
        }
        return Ok((download, audio_lock));
    }
    // Downloading missing audio coordinates with TUI download sessions via MediaLock,
    // which is released before local ASR inference starts.
    let download = {
        let _media_lock = crate::process::MediaLock::acquire(&config.runtime_dir)?;
        if let Some(download) = store
            .podcast_download(&episode.id)?
            .filter(|d| d.offline_path(episode).is_some())
        {
            download
        } else {
            if let Some(progress) = progress {
                progress.store(DOWNLOADING, Ordering::Relaxed);
            } else {
                eprintln!("{}", crate::t!("podcast_subtitle_downloading"));
            }
            super::download(config, &episode.id, stop)?
        }
    };
    let audio_lock = super::download::EpisodeAudioLock::try_acquire_shared(config, &episode.id)?
        .ok_or_else(|| error(crate::t!("podcast_download_busy")))?;
    let download = store
        .podcast_download(&episode.id)?
        .filter(|d| d.offline_path(episode).is_some())
        .unwrap_or(download);
    ensure!(
        download.offline_path(episode).is_some() && download.matches_media(episode),
        error(crate::t!("podcast_subtitle_changed"))
    );
    if let Some(progress) = progress {
        progress.store(0, Ordering::Relaxed);
    }
    Ok((download, audio_lock))
}

pub(crate) fn manage(
    config: &Config,
    store: &Store,
    id: &str,
    file: Option<&Path>,
    transcribe: bool,
    stop: &Arc<AtomicBool>,
    progress: Option<&std::sync::atomic::AtomicU64>,
) -> Result<serde_json::Value> {
    let episode = store.podcast_episode(id)?;
    let segments = if let Some(file) = file {
        save(
            config,
            &episode,
            "import".into(),
            parse(&read(file)?)?,
            stop,
        )?
    } else if transcribe {
        crate::speech::check_transcription(config, stop)?;
        let (download, _audio_lock) = prepare_audio(config, store, &episode, stop, progress)?;
        let segments =
            crate::speech::transcribe(config, Path::new(&download.path), stop, progress)?;
        // A refresh may have replaced the enclosure while inference was running.
        ensure!(
            store.podcast_episode(id)?.media() == episode.media(),
            error(crate::t!("podcast_subtitle_changed"))
        );
        save_detailed(
            config,
            &episode,
            "local-asr".into(),
            Some(config.settings.subtitles.language.clone()),
            segments,
            OverwritePolicy::PreserveImport,
            stop,
        )?
        .segments
    } else {
        load(config, &episode, stop)?.ok_or_else(|| error(crate::t!("podcast_subtitle_missing")))?
    };
    Ok(serde_json::json!({"id":id,"segments":segments.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transcription_prepares_audio_once_without_requiring_a_separate_download() {
        use super::super::{Feed, Preview};
        use crate::test_support::{Server, response};
        let audio = crate::test_support::fixture("libmp3lame", "mp3");
        let server = Server::new(move |_, s| response(s, 200, "audio/mpeg", &audio));
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let p = Preview {
            feed: Feed {
                url: format!("{}/rss", server.url),
                ..Default::default()
            },
            episodes: vec![Episode {
                title: "Local episode".into(),
                url: format!("{}/audio", server.url),
                ..Default::default()
            }],
        };
        let f = store.podcast_subscribe(&p, &p.feed.url).unwrap();
        let episode = store.podcast_episodes(&f.id).unwrap().remove(0);
        let stop = Arc::new(AtomicBool::new(false));
        let progress = std::sync::atomic::AtomicU64::new(99);
        let (d, lock1) = prepare_audio(&config, &store, &episode, &stop, Some(&progress)).unwrap();
        assert_eq!(d.state, "complete");
        assert!(d.matches_media(&episode));
        assert_eq!(progress.load(Ordering::Relaxed), 0);
        drop(server);
        let (cached, lock2) = prepare_audio(&config, &store, &episode, &stop, None).unwrap();
        assert_eq!(d.path, cached.path, "reuse current downloads offline");

        // With MediaLock held (TUI open), reusing an already-downloaded episode still succeeds
        // without MediaLock, while blocking concurrent download removal via EpisodeAudioLock.
        let _media_lock = crate::process::MediaLock::acquire(&config.runtime_dir).unwrap();
        let (reused, audio_lock) = prepare_audio(&config, &store, &episode, &stop, None).unwrap();
        assert_eq!(reused.path, d.path);
        let mut dl_copy = reused.clone();
        assert!(super::super::download::remove(&config, &store, &mut dl_copy).is_err());
        drop((lock1, lock2, audio_lock));
        assert!(super::super::download::remove(&config, &store, &mut dl_copy).is_ok());
    }

    #[test]
    fn save_detailed_preserves_existing_import_and_returns_real_source() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let episode = Episode {
            id: "race-ep".into(),
            url: "https://example.test/audio.mp3".into(),
            ..Default::default()
        };
        let stop = AtomicBool::new(false);
        let imported = parse(b"00:00.000 --> 00:01.000\nImported line").unwrap();
        save(&config, &episode, "import".into(), imported, &stop).unwrap();

        let feed_cues = parse(b"00:00.000 --> 00:02.000\nSlow feed line").unwrap();
        let res = save_detailed(
            &config,
            &episode,
            "https://example.test/captions.vtt".into(),
            Some("en".into()),
            feed_cues,
            OverwritePolicy::PreserveAny,
            &stop,
        )
        .unwrap();
        assert_eq!(res.source, "import");
        assert_eq!(res.segments[0].text, "Imported line");
    }

    #[test]
    fn imports_are_atomic_offline_and_bound_to_media() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut episode = Episode {
            id: "../unsafe-id".into(),
            url: "https://example.test/audio".into(),
            ..Default::default()
        };
        let stop = AtomicBool::new(false);
        let captions = parse(b"00:00.000 --> 00:01.000\nHello").unwrap();
        save(&config, &episode, "import".into(), captions.clone(), &stop).unwrap();
        assert_eq!(cached(&config, &episode).unwrap(), Some(captions.clone()));
        assert!(path(&config, &episode).starts_with(config.data_dir.join("podcasts/transcripts")));
        stop.store(true, Ordering::Relaxed);
        assert!(save(&config, &episode, "import".into(), captions, &stop).is_err());
        assert_eq!(cached(&config, &episode).unwrap().unwrap()[0].text, "Hello");
        episode.bytes = Some(123);
        assert!(cached(&config, &episode).unwrap().is_none());
    }

    #[test]
    fn feed_subtitles_fall_back_then_cache_without_another_request() {
        use crate::test_support::{Server, response};
        let server = Server::new(|request, stream| {
            if request.contains("/bad") {
                response(stream, 200, "text/vtt", b"broken");
            } else {
                response(
                    stream,
                    200,
                    "text/vtt",
                    b"WEBVTT\n\n00:00.000 --> 00:02.000\nHello",
                );
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut episode = Episode {
            id: "one".into(),
            url: "https://example.test/audio".into(),
            transcripts: ["bad", "good"]
                .iter()
                .map(|p| Transcript {
                    url: format!("{}/{p}", server.url),
                    mime: "text/vtt".into(),
                    language: None,
                })
                .collect(),
            ..Default::default()
        };
        let stop = Arc::new(AtomicBool::new(false));
        assert_eq!(
            load(&config, &episode, &stop).unwrap().unwrap()[0].text,
            "Hello"
        );
        drop(server);
        assert_eq!(load(&config, &episode, &stop).unwrap().unwrap().len(), 1);
        episode.transcripts.clear();
        assert!(cached(&config, &episode).unwrap().is_none());
    }

    #[test]
    fn refreshed_feed_rejects_old_transcript_even_with_unchanged_audio() {
        use crate::podcast::{Feed, Preview};
        use crate::translate::{PackId, cache};
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.language = "en".into();
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let url = "https://example.test/feed.xml";
        let captions = "https://example.test/a.vtt";
        let mut preview = Preview {
            feed: Feed {
                url: url.into(),
                title: "Show".into(),
                ..Default::default()
            },
            episodes: vec![Episode {
                guid: Some("unchanged".into()),
                title: "Episode".into(),
                url: "https://example.test/audio".into(),
                transcripts: vec![Transcript {
                    url: captions.into(),
                    mime: "text/vtt".into(),
                    language: Some("en".into()),
                }],
                ..Default::default()
            }],
        };
        let feed = store.podcast_subscribe(&preview, url).unwrap();
        let old = store.podcast_episodes(&feed.id).unwrap().remove(0);
        let stop = AtomicBool::new(false);
        let segs = parse(b"00:01.000 --> 00:02.000\nHello").unwrap();
        save(&config, &old, captions.into(), segs.clone(), &stop).unwrap();
        let feed_sv = cached_detailed(&config, &old)
            .unwrap()
            .unwrap()
            .source_version_tag();
        let fp = cache::episode_media_fingerprint(&old);
        let prepare = |ep: &Episode, source, sv| {
            prepare_episode_translation_epoch_nonblocking(
                &config, ep, source, sv, &fp, false, &stop,
            )
        };
        prepare(&old, "feed", &feed_sv).unwrap();
        preview.episodes[0].transcripts.clear();
        store
            .podcast_refresh_merge(&feed, Some(preview.clone()))
            .unwrap();
        let fresh = current_episode(&store, &old).unwrap();
        super::super::progressive::test_hooks::write_and_append_checkpoint(
            &config,
            &fresh,
            &[(0, None, segs)],
        )
        .unwrap();
        let sv = cache::source_version_tag("local-asr", Some("en"), "local-asr");
        let epoch = prepare(&fresh, "local-asr", &sv).unwrap();
        assert!(
            cache::upsert_entries(
                &config,
                "episode",
                &old.id,
                &fp,
                &sv,
                epoch,
                PackId::EnZh,
                &[("key".into(), "你好".into())]
            )
            .unwrap()
        );
        for replacement in [None, Some("https://example.test/b.vtt")] {
            if let Some(url) = replacement {
                preview.episodes[0].transcripts.push(Transcript {
                    url: url.into(),
                    ..old.transcripts[0].clone()
                });
                store
                    .podcast_refresh_merge(&feed, Some(preview.clone()))
                    .unwrap();
            }
            assert!(prepare(&old, "feed", &feed_sv).is_err());
            assert_eq!(prepare(&fresh, "local-asr", &sv).unwrap(), epoch);
            let kept =
                cache::load_entries(&config, "episode", &old.id, &fp, Some(&sv), PackId::EnZh)
                    .unwrap();
            assert_eq!(kept["key"], "你好");
        }
    }

    #[test]
    fn parses_vtt_and_srt_with_identifiers_settings_markup_and_unicode() {
        let s = parse(b"\xef\xbb\xbfWEBVTT\r\n\r\ncue\r\n00:01.000 --> 00:03.500 align:start\r\n<v Alice>Hello &amp; welcome</v>\r\nagain\r\n\r\nNOTE ignored\r\n00:00.000 --> 00:01.000\r\nignore").unwrap();
        assert_eq!((s[0].start_ms, s[0].end_ms), (1000, 3500));
        assert_eq!(s[0].text, "Hello & welcome again");
        let s = parse("1\n01:02:03,004 --> 01:02:04,005\n中文字幕".as_bytes()).unwrap();
        assert_eq!(s[0].start_ms, 3723004);
        assert_eq!(s[0].text, "中文字幕");
        for bad in [
            "text only",
            "00:61.000 --> 00:62.000\nx",
            "00:02.000 --> 00:01.000\nx",
            "00:01.000 --> 00:02.000\n",
        ] {
            assert!(parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn load_detailed_surfaces_corrupt_complete_and_partial_caches() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let episode = Episode {
            id: "corrupt-ep".into(),
            url: "https://example.test/audio.mp3".into(),
            ..Default::default()
        };
        let stop = Arc::new(AtomicBool::new(false));

        let full = path(&config, &episode);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, b"{broken-full").unwrap();
        assert!(load_detailed(&config, &episode, &stop).is_err());
        fs::remove_file(&full).unwrap();

        let partial = full.with_extension("partial.json");
        fs::write(&partial, b"{broken-partial").unwrap();
        assert!(load_detailed(&config, &episode, &stop).is_err());
    }

    #[test]
    fn live_translation_checks_flushed_windows_and_allows_pending_cues() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.language = "en".into();
        let episode = Episode {
            id: "live".into(),
            ..Default::default()
        };
        let mut files = CaptionFiles::read(&config, &episode).unwrap();
        let sv = crate::translate::cache::source_version_tag("local-asr", Some("en"), "local-asr");
        let first = crate::translate::cue_key(1000, 2000, "Hello");
        let next = crate::translate::cue_key(16000, 17000, "Next");
        let mut validate = || {
            files.verify(
                &config,
                None,
                &episode,
                "local-asr",
                &sv,
                true,
                [(1000, first.as_str()), (16000, next.as_str())].into_iter(),
            )
        };
        let segments = parse(b"00:01.000 --> 00:02.000\nHello").unwrap();
        let path = super::super::progressive::test_hooks::write_and_append_checkpoint(
            &config,
            &episode,
            &[(0, None, segments)],
        )
        .unwrap();
        validate().unwrap();
        // The next cue is now covered but the recognizer changed its text.
        use std::io::Write;
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        let updated = parse(b"00:16.000 --> 00:17.000\nChanged").unwrap();
        writeln!(file, "{}", serde_json::json!([1, null, updated])).unwrap();
        assert!(validate().is_err());
    }

    #[test]
    fn progressive_and_complete_asr_share_language_and_translation_source_version() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.language = "en".into();
        let episode = Episode {
            id: "prog-sync-ep".into(),
            url: "https://example.test/ep.mp3".into(),
            ..Default::default()
        };
        let stop = Arc::new(AtomicBool::new(false));
        let seg = Segment {
            epoch: 0,
            start_ms: 1_000,
            end_ms: 3_000,
            text: "Hello from progressive captions.".into(),
        };

        // 1. Progressive TUI update carries the normalized ASR language.
        let asr_lang =
            crate::transcript::parse_asr_language(&crate::transcript::asr_source_key(&config));
        assert_eq!(asr_lang.as_deref(), Some("en"));
        let captions = super::super::progressive::Captions::new_with_language(
            episode.clone(),
            asr_lang.clone(),
        );
        let update = captions.take(true).unwrap();
        let mut speech_ctrl = crate::speech::Controller::default();
        speech_ctrl.enabled(true);
        speech_ctrl.publish_episode(
            1,
            &episode,
            super::super::progressive::CaptionUpdate {
                reset: true,
                language: update.language,
                segments: vec![seg.clone()],
            },
        );
        let (prog_src, prog_lang, prog_rev) = speech_ctrl.episode_metadata();
        assert_eq!(prog_src, Some("local-asr"));
        assert_eq!(prog_lang, Some("en"));
        assert_eq!(prog_rev, None);
        let prog_sv = crate::translate::cache::source_version_tag(
            prog_src.unwrap(),
            prog_lang,
            prog_rev.unwrap_or(prog_src.unwrap()),
        );

        // 2. Store a translation cached under the progressive source_version.
        let fp = crate::translate::cache::episode_media_fingerprint(&episode);
        let epoch =
            crate::translate::cache::prepare_item(&config, "episode", &episode.id, &fp, &prog_sv)
                .unwrap();
        let key = crate::translate::cue_key(seg.start_ms, seg.end_ms, &seg.text);
        assert!(
            crate::translate::cache::upsert_entries(
                &config,
                "episode",
                &episode.id,
                &fp,
                &prog_sv,
                epoch,
                crate::translate::PackId::EnZh,
                &[(key.clone(), "渐进字幕译文".into())],
            )
            .unwrap()
        );

        // 3. Complete ASR promotion & reload must produce the exact same source_version and hit SQLite cache.
        save_detailed_with_end(
            &config,
            &episode,
            "local-asr".into(),
            Some(config.settings.subtitles.language.clone()),
            Some(5_000),
            vec![seg],
            OverwritePolicy::PreserveAny,
            &stop,
        )
        .unwrap();
        let complete = load_detailed(&config, &episode, &stop).unwrap().unwrap();
        assert_eq!(complete.source, "local-asr");
        assert_eq!(complete.language.as_deref(), Some("en"));
        assert_eq!(complete.source_version_tag(), prog_sv);

        let hit = crate::translate::cache::load_entries_for_keys(
            &config,
            "episode",
            &episode.id,
            &fp,
            Some(&complete.source_version_tag()),
            crate::translate::PackId::EnZh,
            &[key.as_str()],
        )
        .unwrap();
        assert_eq!(hit.get(&key).map(String::as_str), Some("渐进字幕译文"));
    }
}
