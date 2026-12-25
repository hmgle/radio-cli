//! Seekable, incremental episode recognition. Partial coverage is never a full cache.
use super::{Episode, EpisodeMedia, error, transcript};
use crate::{
    config::Config,
    speech::{ChunkRecognizer, DecodedChunk, Segment, decode_chunk_with_preroll},
    store::Store,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use crate::transcript::{
    CONTEXT, MAX_WINDOW_INDEX, WINDOW, asr_source_key, decode_verified_window,
    known_media_floor_ms, merge_segments as merge, next_window_in_range, parse_asr_language,
    reconcile_end_ms, window_ranges_ms, windows_complete,
};
const CACHE_LIMIT: usize = 10 * 1024 * 1024;

pub(crate) struct Captions {
    pub episode: Episode,
    language: Option<String>,
    position: AtomicU64,
    pending: Mutex<PendingCaptions>,
}
struct PendingCaptions {
    // Retain a sorted baseline for a player returning after subtitles were off
    // or another episode was selected. Normal updates carry only new cues.
    history: Vec<Segment>,
    update: Option<CaptionUpdate>,
}
pub(crate) struct CaptionUpdate {
    pub reset: bool,
    pub language: Option<String>,
    pub segments: Vec<Segment>,
}
impl Captions {
    #[cfg(test)]
    pub fn new(episode: Episode) -> Self {
        Self::new_with_language(episode, None)
    }
    pub fn new_with_language(episode: Episode, language: Option<String>) -> Self {
        Self {
            position: AtomicU64::new(episode.position_ms),
            episode,
            language: language.clone(),
            pending: Mutex::new(PendingCaptions {
                history: vec![],
                update: Some(CaptionUpdate {
                    reset: true,
                    language,
                    segments: vec![],
                }),
            }),
        }
    }
    pub fn follow(&self, episode: &Episode) {
        if self.episode.id == episode.id && self.episode.media() == episode.media() {
            self.position.store(episode.position_ms, Ordering::Relaxed);
        }
    }
    pub fn take(&self, reset: bool) -> Option<CaptionUpdate> {
        let mut pending = self.pending.lock().unwrap();
        if reset {
            pending.update = None;
            Some(CaptionUpdate {
                reset: true,
                language: self.language.clone(),
                segments: pending.history.clone(),
            })
        } else {
            pending.update.take()
        }
    }
    fn reset(&self, segments: &[Segment]) {
        let mut pending = self.pending.lock().unwrap();
        pending.history = segments.to_vec();
        pending.update = Some(CaptionUpdate {
            reset: true,
            language: self.language.clone(),
            segments: segments.to_vec(),
        });
    }
    fn append(&self, segment: Segment) {
        let mut pending = self.pending.lock().unwrap();
        let key = (segment.start_ms, segment.end_ms);
        let at = pending
            .history
            .partition_point(|s| (s.start_ms, s.end_ms) <= key);
        pending.history.insert(at, segment.clone());
        pending
            .update
            .get_or_insert_with(|| CaptionUpdate {
                reset: false,
                language: self.language.clone(),
                segments: vec![],
            })
            .segments
            .push(segment);
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Partial {
    version: u8,
    media: EpisodeMedia,
    source: String,
    windows: BTreeSet<u64>,
    end_ms: Option<u64>,
    segments: Vec<Segment>,
}
impl Partial {
    #[cfg(test)]
    fn next(&self, position: u64) -> Option<u64> {
        self.next_bounded(position, None)
    }

    fn next_bounded(&self, position: u64, upper_window: Option<u64>) -> Option<u64> {
        let from = (position / WINDOW).min(MAX_WINDOW_INDEX);
        let eof_limit = self
            .end_ms
            .map(|end| end.div_ceil(WINDOW).min(MAX_WINDOW_INDEX + 1));
        let limit = match (eof_limit, upper_window) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if limit.is_none_or(|end| from < end) {
            let mut index = from;
            while index <= MAX_WINDOW_INDEX && self.windows.contains(&index) {
                index += 1;
            }
            if index <= MAX_WINDOW_INDEX && limit.is_none_or(|end| index < end) {
                return Some(index);
            }
        }
        // Once the end is reached, fill earlier gaps, including before resume.
        (0..limit.unwrap_or(from)).find(|i| !self.windows.contains(i))
    }

    fn next_in_range(&self, start_win: u64, end_win: Option<u64>) -> Option<u64> {
        next_window_in_range(&self.windows, self.end_ms, start_win, end_win)
    }

    fn is_complete(&self) -> bool {
        windows_complete(&self.windows, self.end_ms)
    }
}

struct PartialLock(fs::File);
impl Drop for PartialLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn try_lock_partial(config: &Config, episode: &Episode) -> Result<PartialLock> {
    let lock_path = transcript::path(config, episode).with_extension("partial.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(|err| {
        if err.kind() == std::io::ErrorKind::WouldBlock
            || err.raw_os_error() == fs2::lock_contended_error().raw_os_error()
        {
            anyhow::Error::new(crate::error::DomainError::new(
                crate::error::ErrorCode::SubtitleBusy,
            ))
        } else {
            anyhow::Error::new(err)
        }
    })?;
    Ok(PartialLock(file))
}
fn path(config: &Config, episode: &Episode) -> PathBuf {
    transcript::path(config, episode).with_extension("partial.json")
}
fn source(config: &Config) -> String {
    asr_source_key(config)
}
#[cfg(test)]
fn read(config: &Config, episode: &Episode) -> Result<Option<Partial>> {
    read_for_source(config, episode, None)
}

fn inspect_partial(
    config: &Config,
    episode: &Episode,
    expected_source: Option<&str>,
) -> Result<Option<Result<Partial, ()>>> {
    // Lock-free atomic snapshot read: writers only replace via atomic rename or
    // append newline-terminated records, and torn trailing lines are ignored.
    // Returns:
    // - Ok(None): absent, unsupported version, or non-matching expected_source
    // - Ok(Some(Err(()))): file exists with a different `episode.media()`
    // - Ok(Some(Ok(partial))): validated partial matching `episode.media()`
    let path = path(config, episode);
    if !path.exists() {
        return Ok(None);
    }
    let data = transcript::read(&path)?;
    let mut values = serde_json::Deserializer::from_slice(&data).into_iter::<Partial>();
    let mut partial = values
        .next()
        .transpose()?
        .ok_or_else(|| error(crate::t!("podcast_subtitle_invalid")))?;
    if !matches!(partial.version, 1 | 2) {
        return Ok(None);
    }
    if partial.media != episode.media() {
        return Ok(Some(Err(())));
    }
    if expected_source.is_some_and(|expected| partial.source != expected) {
        return Ok(None);
    }
    let tail = &data[values.byte_offset()..];
    if partial.version == 1 {
        ensure!(
            tail.iter().all(u8::is_ascii_whitespace),
            error(crate::t!("podcast_subtitle_invalid"))
        );
    } else {
        // Only newline-terminated records have committed. A crash can tear the
        // final append; the next recognition session compacts this prefix.
        for line in tail.split_inclusive(|b| *b == b'\n') {
            if !line.ends_with(b"\n") || line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let (index, end, cues): (u64, Option<u64>, Vec<Segment>) =
                serde_json::from_slice(line)?;
            ensure!(
                partial.windows.insert(index),
                error(crate::t!("podcast_subtitle_invalid"))
            );
            partial.end_ms = end;
            partial.segments.extend(cues);
        }
    }
    ensure!(
        partial.windows.len() <= 100_000 && partial.windows.iter().all(|i| *i <= MAX_WINDOW_INDEX),
        error(crate::t!("podcast_subtitle_invalid"))
    );
    transcript::validate(&mut partial.segments)?;
    Ok(Some(Ok(partial)))
}

fn read_for_source(
    config: &Config,
    episode: &Episode,
    expected_source: Option<&str>,
) -> Result<Option<Partial>> {
    Ok(match inspect_partial(config, episode, expected_source)? {
        Some(Ok(partial)) => Some(partial),
        _ => None,
    })
}
#[cfg(test)]
pub(super) fn load_partial(config: &Config, episode: &Episode) -> Result<Option<Vec<Segment>>> {
    Ok(read(config, episode)?.map(|p| p.segments))
}

pub(super) fn inspect_partial_detailed(
    config: &Config,
    episode: &Episode,
) -> Result<transcript::DiskCacheState> {
    let partial = match inspect_partial(config, episode, None)? {
        None => return Ok(transcript::DiskCacheState::Absent),
        Some(Err(())) => return Ok(transcript::DiskCacheState::MediaMismatch),
        Some(Ok(partial)) => partial,
    };
    // Only use confirmed EOF (`partial.end_ms`), never an unverified RSS
    // duration hint, so partial coverage is neither truncated nor falsely
    // promoted to `no_speech` on open-ended queries.
    let end_ms = partial.end_ms;
    let covered_ranges_ms = window_ranges_ms(&partial.windows, end_ms);
    Ok(transcript::DiskCacheState::Matched(
        crate::transcript::TranscriptInput {
            source: "local-asr",
            language: parse_asr_language(&partial.source),
            source_revision: None,
            coverage: "partial",
            covered_ranges_ms,
            end_ms,
            segments: partial.segments,
        },
    ))
}

pub(super) fn load_partial_detailed(
    config: &Config,
    episode: &Episode,
) -> Result<Option<crate::transcript::TranscriptInput>> {
    Ok(match inspect_partial_detailed(config, episode)? {
        transcript::DiskCacheState::Matched(input) => Some(input),
        _ => None,
    })
}
fn save(config: &Config, episode: &Episode, partial: &Partial) -> Result<()> {
    let path = path(config, episode);
    let mut data = serde_json::to_vec(partial)?;
    data.push(b'\n');
    ensure!(
        data.len() <= CACHE_LIMIT,
        error(crate::t!("podcast_subtitle_invalid"))
    );
    fs::create_dir_all(path.parent().unwrap())?;
    crate::files::write_atomic(&path, &data, None)
}

fn save_window(
    config: &Config,
    episode: &Episode,
    partial: &mut Partial,
    index: u64,
    cues: Vec<Segment>,
) -> Result<()> {
    let mut record = serde_json::to_vec(&(index, partial.end_ms, &cues))?;
    record.push(b'\n');
    merge(&mut partial.segments, cues);
    partial.windows.insert(index);
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(path(config, episode))?;
    if file.metadata()?.len() + record.len() as u64 > CACHE_LIMIT as u64 {
        return save(config, episode, partial);
    }
    file.write_all(&record)?;
    file.sync_data()?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use super::*;
    pub(crate) fn max_window_index() -> u64 {
        MAX_WINDOW_INDEX
    }
    pub(crate) fn next_window(
        windows: BTreeSet<u64>,
        end_ms: Option<u64>,
        pos: u64,
    ) -> Option<u64> {
        Partial {
            windows,
            end_ms,
            ..Default::default()
        }
        .next(pos)
    }
    pub(crate) fn write_and_append_checkpoint(
        config: &Config,
        episode: &Episode,
        windows: &[(u64, Option<u64>, Vec<Segment>)],
    ) -> Result<PathBuf> {
        let mut partial = Partial {
            version: 2,
            media: episode.media(),
            source: source(config),
            ..Default::default()
        };
        save(config, episode, &partial)?;
        for (idx, end_ms, cues) in windows {
            partial.end_ms = *end_ms;
            save_window(config, episode, &mut partial, *idx, cues.clone())?;
        }
        Ok(path(config, episode))
    }
    pub(crate) fn read_checkpoint(
        config: &Config,
        episode: &Episode,
    ) -> Result<Option<(BTreeSet<u64>, Vec<Segment>)>> {
        Ok(read(config, episode)?.map(|p| (p.windows, p.segments)))
    }
}

fn valid_probe_content_range(value: &str) -> bool {
    let Some(rest) = value.trim().strip_prefix("bytes ") else {
        return false;
    };
    let Some((range, total)) = rest.split_once('/') else {
        return false;
    };
    if range != "0-0" {
        return false;
    }
    total == "*" || total.parse::<u64>().is_ok_and(|n| n > 0)
}

pub(crate) fn verify_remote_seekable(
    config: &Config,
    url: &str,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    transcript::check(stop)?;
    let parsed = super::feed::url(url, None)?;
    let response = super::feed::client(config)?
        .get(parsed)
        .header(reqwest::header::RANGE, "bytes=0-0")
        .send()
        .map_err(super::feed::network_error)?;
    transcript::check(stop)?;
    let valid_range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(valid_probe_content_range);
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT || !valid_range {
        anyhow::bail!(crate::error::DomainError::new(
            crate::error::ErrorCode::RemoteSeekUnsupported
        ));
    }
    Ok(())
}

pub(crate) fn generate_range(
    config: &Config,
    store: &Store,
    episode: &Episode,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    stop: &Arc<AtomicBool>,
) -> Result<bool> {
    generate_range_with_decoder(
        config,
        store,
        episode,
        from_ms,
        to_ms,
        stop,
        decode_chunk_with_preroll,
        ChunkRecognizer::start_with_inference,
    )
}

#[cfg(test)]
fn generate_range_with(
    config: &Config,
    store: &Store,
    episode: &Episode,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    stop: &Arc<AtomicBool>,
    start_recognizer: impl FnOnce(
        &Config,
        crate::speech::InferenceLock,
        &Arc<AtomicBool>,
    ) -> Result<ChunkRecognizer>,
) -> Result<bool> {
    generate_range_with_decoder(
        config,
        store,
        episode,
        from_ms,
        to_ms,
        stop,
        decode_chunk_with_preroll,
        start_recognizer,
    )
}

#[allow(clippy::too_many_arguments)]
fn generate_range_with_decoder(
    config: &Config,
    store: &Store,
    episode: &Episode,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    stop: &Arc<AtomicBool>,
    mut decode_window: impl FnMut(
        &Config,
        &str,
        u64,
        u64,
        u64,
        &Arc<AtomicBool>,
    ) -> Result<Option<DecodedChunk>>,
    start_recognizer: impl FnOnce(
        &Config,
        crate::speech::InferenceLock,
        &Arc<AtomicBool>,
    ) -> Result<ChunkRecognizer>,
) -> Result<bool> {
    transcript::check(stop)?;
    // Never overwrite existing complete or user-imported captions.
    if transcript::has_complete_or_imported(config, episode)? {
        return Ok(false);
    }
    let _partial_lock = try_lock_partial(config, episode)?;
    if transcript::has_complete_or_imported(config, episode)? {
        return Ok(false);
    }
    let expected_source = source(config);
    let mut partial =
        read_for_source(config, episode, Some(&expected_source))?.unwrap_or_else(|| Partial {
            version: 2,
            media: episode.media(),
            source: expected_source,
            ..Default::default()
        });
    let start_win = (from_ms.unwrap_or(0) / WINDOW).min(MAX_WINDOW_INDEX);
    let end_win = to_ms.map(|t| t.div_ceil(WINDOW).min(MAX_WINDOW_INDEX + 1));
    if partial.next_in_range(start_win, end_win).is_none() {
        let past_eof = partial
            .end_ms
            .is_some_and(|end| from_ms.unwrap_or(0) >= end);
        if partial.is_complete() {
            transcript::save_detailed_with_end(
                config,
                episode,
                "local-asr".into(),
                Some(config.settings.subtitles.language.clone()),
                partial.end_ms,
                partial.segments.clone(),
                transcript::OverwritePolicy::PreserveAny,
                stop,
            )?;
            let _ = fs::remove_file(path(config, episode));
        }
        return Ok(past_eof);
    }
    // Acquire global inference concurrency lock BEFORE any remote network probe
    // so competing ASR jobs fail fast with subtitle_busy without extra traffic.
    let mut inference = Some(crate::speech::acquire_inference(config)?);
    let (input, is_local, _audio_lock) = if let Some(audio_lock) =
        super::download::EpisodeAudioLock::try_acquire_shared(config, &episode.id)?
        && let Some(d) = store
            .podcast_download(&episode.id)?
            .filter(|d| d.offline_path(episode).is_some())
    {
        (d.path, true, Some(audio_lock))
    } else {
        let url = super::feed::url(&episode.url, None)?.to_string();
        verify_remote_seekable(config, &url, stop)?;
        (url, false, None)
    };
    let mut start_recognizer = Some(start_recognizer);
    let mut recognizer: Option<ChunkRecognizer> = None;
    let mut partial_initialized = false;
    let mut end_updated = false;
    let mut confirmed_past_eof = false;
    let mut cursor = start_win;

    while let Some(index) = partial.next_in_range(cursor, end_win) {
        transcript::check(stop)?;
        ensure!(
            partial.windows.len() < 100_000,
            error(crate::t!("podcast_subtitle_invalid"))
        );
        ensure!(
            store.podcast_episode(&episode.id)?.media() == episode.media(),
            error(crate::t!("podcast_subtitle_changed"))
        );
        if is_local && !std::path::Path::new(&input).is_file() {
            anyhow::bail!(error(crate::t!("podcast_subtitle_changed")));
        }
        let origin = index * WINDOW;
        let start = origin.saturating_sub(CONTEXT);
        let length = origin - start + WINDOW + CONTEXT;
        let verified = decode_verified_window(
            start,
            length,
            || known_media_floor_ms(&partial.windows, &partial.segments, partial.end_ms),
            |s, len, preroll| decode_window(config, &input, s, len, preroll, stop),
        )
        .map_err(|e| {
            if stop.load(Ordering::Relaxed) {
                return e;
            }
            if is_local && !std::path::Path::new(&input).is_file() {
                return error(crate::t!("podcast_subtitle_changed"));
            }
            e.context(crate::t!("podcast_subtitle_window_failed"))
        })?;
        let Some(verified) = verified else {
            if index == start_win {
                confirmed_past_eof = true;
            }
            break;
        };
        let mut audio = verified.audio;
        audio.clip_ms = Some((
            origin.saturating_sub(audio.start_ms),
            (origin + WINDOW).saturating_sub(audio.start_ms),
        ));
        let chunk_end = start.saturating_add(audio.duration_ms);
        if reconcile_end_ms(
            &mut partial.end_ms,
            &partial.windows,
            &partial.segments,
            chunk_end,
            verified.confirmed_end_ms,
        )
        .map_err(|e| e.context(crate::t!("podcast_subtitle_window_failed")))?
        {
            end_updated = true;
        }
        let req_from = from_ms.unwrap_or(0);
        if chunk_end <= origin
            || (index == start_win && verified.confirmed_end_ms.is_some_and(|end| end <= req_from))
        {
            if index == start_win {
                confirmed_past_eof = true;
            }
            break;
        }
        if recognizer.is_none() {
            let inf = inference
                .take()
                .expect("inference lock held until recognizer starts");
            let starter = start_recognizer
                .take()
                .expect("recognizer starter invoked at most once");
            recognizer = Some(starter(config, inf, stop)?);
        }
        if !partial_initialized {
            partial.version = 2;
            save(config, episode, &partial)?;
            partial_initialized = true;
        }
        let mut received = vec![];
        let confirmed_limit = partial.end_ms;
        recognizer
            .as_mut()
            .unwrap()
            .recognize(&audio, stop, |mut segment| {
                let midpoint = segment.start_ms + (segment.end_ms - segment.start_ms) / 2;
                if (origin..origin + WINDOW).contains(&midpoint) {
                    segment.start_ms = segment.start_ms.max(origin);
                    segment.end_ms = segment.end_ms.min(origin + WINDOW).min(chunk_end);
                    if let Some(end) = confirmed_limit {
                        segment.end_ms = segment.end_ms.min(end);
                    }
                    if segment.end_ms <= segment.start_ms {
                        return Ok(());
                    }
                    transcript::validate(std::slice::from_mut(&mut segment))?;
                    ensure!(
                        partial.segments.len() + received.len() < 100_000,
                        error(crate::t!("podcast_subtitle_invalid"))
                    );
                    received.push(segment);
                }
                Ok(())
            })?;
        transcript::check(stop)?;
        ensure!(
            store.podcast_episode(&episode.id)?.media() == episode.media(),
            error(crate::t!("podcast_subtitle_changed"))
        );
        save_window(config, episode, &mut partial, index, received)?;
        end_updated = false;
        cursor = index.saturating_add(1);
    }
    if partial.is_complete() {
        transcript::save_detailed_with_end(
            config,
            episode,
            "local-asr".into(),
            Some(config.settings.subtitles.language.clone()),
            partial.end_ms,
            partial.segments.clone(),
            transcript::OverwritePolicy::PreserveAny,
            stop,
        )?;
        let _ = fs::remove_file(path(config, episode));
    } else if end_updated && !partial.windows.is_empty() {
        save(config, episode, &partial)?;
    }
    Ok(confirmed_past_eof)
}

pub(crate) fn generate(
    config: &Config,
    store: &Store,
    captions: &Captions,
    stop: &Arc<AtomicBool>,
    progress: &AtomicU64,
) -> Result<serde_json::Value> {
    generate_with_decoder(
        config,
        store,
        captions,
        stop,
        progress,
        decode_chunk_with_preroll,
        ChunkRecognizer::start,
    )
}

#[allow(clippy::too_many_arguments)]
fn generate_with_decoder(
    config: &Config,
    store: &Store,
    captions: &Captions,
    stop: &Arc<AtomicBool>,
    progress: &AtomicU64,
    mut decode_window: impl FnMut(
        &Config,
        &str,
        u64,
        u64,
        u64,
        &Arc<AtomicBool>,
    ) -> Result<Option<DecodedChunk>>,
    start_recognizer: impl FnOnce(&Config, &Arc<AtomicBool>) -> Result<ChunkRecognizer>,
) -> Result<serde_json::Value> {
    let episode = &captions.episode;
    let _partial_lock = try_lock_partial(config, episode)?;
    let expected_source = source(config);
    let mut partial =
        read_for_source(config, episode, Some(&expected_source))?.unwrap_or_else(|| Partial {
            version: 2,
            media: episode.media(),
            source: expected_source,
            ..Default::default()
        });
    if !partial.segments.is_empty() {
        captions.reset(&partial.segments);
    }
    let (input, _audio_lock) = if let Some(audio_lock) =
        super::download::EpisodeAudioLock::try_acquire_shared(config, &episode.id)?
        && let Some(d) = store
            .podcast_download(&episode.id)?
            .filter(|d| d.offline_path(episode).is_some())
    {
        (d.path, Some(audio_lock))
    } else {
        (super::feed::url(&episode.url, None)?.to_string(), None)
    };
    let mut recognizer = start_recognizer(config, stop)?;
    partial.version = 2;
    save(config, episode, &partial)?;
    let mut past_eof_window: Option<u64> = None;
    let mut end_updated = false;
    while let Some(index) =
        partial.next_bounded(captions.position.load(Ordering::Relaxed), past_eof_window)
    {
        transcript::check(stop)?;
        ensure!(
            partial.windows.len() < 100_000,
            error(crate::t!("podcast_subtitle_invalid"))
        );
        ensure!(
            store.podcast_episode(&episode.id)?.media() == episode.media(),
            error(crate::t!("podcast_subtitle_changed"))
        );
        let origin = index * WINDOW;
        let start = origin.saturating_sub(CONTEXT);
        let length = origin - start + WINDOW + CONTEXT;
        progress.store(origin, Ordering::Relaxed);
        let verified = decode_verified_window(
            start,
            length,
            || known_media_floor_ms(&partial.windows, &partial.segments, partial.end_ms),
            |s, len, preroll| decode_window(config, &input, s, len, preroll, stop),
        )
        .map_err(|e| {
            if stop.load(Ordering::Relaxed) {
                return e;
            }
            e.context(crate::t!("podcast_subtitle_window_failed"))
        })?;
        let Some(verified) = verified else {
            past_eof_window = Some(past_eof_window.map_or(index, |prev| prev.min(index)));
            continue;
        };
        let mut audio = verified.audio;
        audio.clip_ms = Some((
            origin.saturating_sub(audio.start_ms),
            (origin + WINDOW).saturating_sub(audio.start_ms),
        ));
        let chunk_end = start.saturating_add(audio.duration_ms);
        if reconcile_end_ms(
            &mut partial.end_ms,
            &partial.windows,
            &partial.segments,
            chunk_end,
            verified.confirmed_end_ms,
        )
        .map_err(|e| e.context(crate::t!("podcast_subtitle_window_failed")))?
        {
            end_updated = true;
        }
        if chunk_end <= origin {
            past_eof_window = Some(past_eof_window.map_or(index, |prev| prev.min(index)));
            continue;
        }
        // Retain only the centre window's cues; overlap supplies speech context.
        let mut received = vec![];
        let confirmed_limit = partial.end_ms;
        recognizer.recognize(&audio, stop, |mut segment| {
            let midpoint = segment.start_ms + (segment.end_ms - segment.start_ms) / 2;
            if (origin..origin + WINDOW).contains(&midpoint) {
                segment.start_ms = segment.start_ms.max(origin);
                segment.end_ms = segment.end_ms.min(origin + WINDOW).min(chunk_end);
                if let Some(end) = confirmed_limit {
                    segment.end_ms = segment.end_ms.min(end);
                }
                if segment.end_ms <= segment.start_ms {
                    return Ok(());
                }
                transcript::validate(std::slice::from_mut(&mut segment))?;
                ensure!(
                    partial.segments.len() + received.len() < 100_000,
                    error(crate::t!("podcast_subtitle_invalid"))
                );
                captions.append(segment.clone());
                received.push(segment);
            }
            Ok(())
        })?;
        transcript::check(stop)?;
        ensure!(
            store.podcast_episode(&episode.id)?.media() == episode.media(),
            error(crate::t!("podcast_subtitle_changed"))
        );
        save_window(config, episode, &mut partial, index, received)?;
        end_updated = false;
        progress.store(origin + WINDOW, Ordering::Relaxed);
    }
    let count = if partial.is_complete() {
        let saved = transcript::save_detailed_with_end(
            config,
            episode,
            "local-asr".into(),
            Some(config.settings.subtitles.language.clone()),
            partial.end_ms,
            partial.segments.clone(),
            transcript::OverwritePolicy::PreserveImport,
            stop,
        )?;
        let _ = fs::remove_file(path(config, episode));
        saved.segments.len()
    } else {
        if end_updated && !partial.windows.is_empty() {
            save(config, episode, &partial)?;
        }
        partial.segments.len()
    };
    Ok(serde_json::json!({"id":episode.id,"segments":count,"title":episode.title}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cue(start: u64, text: &str) -> Segment {
        Segment {
            epoch: 0,
            start_ms: start,
            end_ms: start + 500,
            text: text.into(),
        }
    }

    #[test]
    fn caption_updates_coalesce_only_new_cues_and_merge_backwards_seek_results() {
        let captions = Captions::new(Episode::default());
        captions.reset(&[cue(60_000, "cached")]);
        captions.append(cue(61_000, "new"));
        let first = captions.take(false).unwrap();
        assert!(first.reset);
        assert_eq!(first.segments.len(), 2);
        captions.append(cue(15_000, "seek"));
        captions.append(cue(16_000, "next"));
        let next = captions.take(false).unwrap();
        assert!(!next.reset);
        assert_eq!(next.segments.len(), 2, "do not resend the previous history");
        let mut history = first.segments;
        merge(&mut history, next.segments);
        assert_eq!(
            history.iter().map(|s| s.start_ms).collect::<Vec<_>>(),
            [15_000, 16_000, 60_000, 61_000]
        );
        merge(
            &mut history,
            vec![cue(63_000, "later"), cue(62_000, "earlier")],
        );
        assert_eq!(
            history.iter().map(|s| s.start_ms).collect::<Vec<_>>(),
            [15_000, 16_000, 60_000, 61_000, 62_000, 63_000]
        );
        assert!(captions.take(false).is_none());
        let restored = captions.take(true).unwrap();
        assert!(restored.reset);
        assert_eq!(
            restored
                .segments
                .iter()
                .map(|s| s.start_ms)
                .collect::<Vec<_>>(),
            [15_000, 16_000, 60_000, 61_000],
            "restore a complete baseline when the player rejoins"
        );
    }

    #[test]
    fn seeks_for_other_episodes_or_changed_media_do_not_redirect_the_job() {
        let episode = Episode {
            id: "target".into(),
            url: "https://example.test/audio".into(),
            position_ms: 60_000,
            ..Default::default()
        };
        let captions = Captions::new(episode.clone());
        let mut other = episode.clone();
        other.id = "next episode".into();
        other.position_ms = 120_000;
        captions.follow(&other);
        assert_eq!(captions.position.load(Ordering::Relaxed), 60_000);
        other.id = episode.id;
        other.url.push_str("?changed");
        captions.follow(&other);
        assert_eq!(captions.position.load(Ordering::Relaxed), 60_000);
        other.url = episode.url;
        captions.follow(&other);
        assert_eq!(captions.position.load(Ordering::Relaxed), 120_000);
    }
    #[test]
    fn planning_prioritizes_seeks_and_fills_resume_gaps_before_completing() {
        let mut partial = Partial::default();
        assert_eq!(partial.next(3_601_000), Some(240));
        partial.windows.insert(240);
        assert_eq!(partial.next(3_601_000), Some(241));
        assert_eq!(partial.next(450_000), Some(30));
        partial.end_ms = Some(3_615_000);
        assert_eq!(partial.next(3_601_000), Some(0));
        partial.windows.extend(0..240);
        assert_eq!(partial.next(3_601_000), None);
    }
    #[test]
    fn window_journal_recovers_completed_records_after_a_torn_append() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = crate::test_support::config(dir.path());
        let episode = Episode {
            id: "journal".into(),
            ..Default::default()
        };
        let mut partial = Partial {
            version: 2,
            media: episode.media(),
            ..Default::default()
        };
        save(&config, &episode, &partial)?;
        let file = path(&config, &episode);
        let base = fs::read(&file)?;
        save_window(
            &config,
            &episode,
            &mut partial,
            2,
            vec![cue(30_000, "later")],
        )?;
        save_window(&config, &episode, &mut partial, 0, vec![cue(0, "first")])?;
        assert!(fs::read(&file)?.starts_with(&base));
        fs::OpenOptions::new()
            .append(true)
            .open(&file)?
            .write_all(b"[1,null,[")?;
        let mut recovered = read(&config, &episode)?.unwrap();
        assert_eq!(recovered.next(0), Some(1));
        assert_eq!(recovered.segments[0].text, "first");
        save(&config, &episode, &recovered)?;
        save_window(&config, &episode, &mut recovered, 1, vec![])?;
        assert_eq!(read(&config, &episode)?.unwrap().windows.len(), 3);
        Ok(())
    }

    #[test]
    fn partial_cache_preserves_silent_coverage_and_rejects_changed_media() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let mut episode = Episode {
            id: "test".into(),
            url: "https://example.test/audio".into(),
            ..Default::default()
        };
        let partial = Partial {
            version: 1,
            media: episode.media(),
            windows: [0, 1].into(),
            ..Default::default()
        };
        save(&config, &episode, &partial).unwrap();
        assert_eq!(read(&config, &episode).unwrap().unwrap().next(0), Some(2));
        assert_eq!(load_partial(&config, &episode).unwrap(), Some(vec![]));
        assert!(!transcript::path(&config, &episode).exists());
        episode.url.push_str("?changed");
        assert!(load_partial(&config, &episode).unwrap().is_none());
    }

    #[test]
    fn range_planner_and_remote_seek_guard_enforce_bounded_windows() {
        let mut partial = Partial::default();
        assert_eq!(partial.next_in_range(2, Some(4)), Some(2));
        partial.windows.insert(2);
        assert_eq!(partial.next_in_range(2, Some(4)), Some(3));
        partial.windows.insert(3);
        assert_eq!(partial.next_in_range(2, Some(4)), None);
        assert!(!partial.is_complete());
        partial.end_ms = Some(60_000);
        partial.windows.extend([0, 1]);
        assert!(partial.is_complete());

        use crate::test_support::{Server, response};
        use std::io::Write;
        let server = Server::new(|req, stream| {
            if req.contains("/range-total") {
                let _ = stream.write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/10\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
                );
            } else if req.contains("/range-star") {
                let _ = stream.write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/*\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
                );
            } else if req.contains("/range-missing-header") {
                let _ = stream.write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
                );
            } else if req.contains("/range-bad-header") {
                let _ = stream.write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-5/10\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
                );
            } else {
                response(stream, 200, "audio/mpeg", b"full-body");
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let stop = Arc::new(AtomicBool::new(false));
        verify_remote_seekable(&config, &format!("{}/range-total", server.url), &stop).unwrap();
        verify_remote_seekable(&config, &format!("{}/range-star", server.url), &stop).unwrap();
        for bad in ["/no-range", "/range-missing-header", "/range-bad-header"] {
            let err = verify_remote_seekable(&config, &format!("{}{bad}", server.url), &stop)
                .unwrap_err();
            assert_eq!(
                err.downcast_ref::<crate::error::DomainError>()
                    .unwrap()
                    .code,
                crate::error::ErrorCode::RemoteSeekUnsupported,
                "{bad}"
            );
        }
    }

    #[test]
    fn windowed_generation_never_overwrites_imported_captions() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let episode = Episode {
            id: "ep-imported".into(),
            url: "http://127.0.0.1:1/unreachable.mp3".into(),
            ..Default::default()
        };
        let stop = Arc::new(AtomicBool::new(false));
        transcript::save(
            &config,
            &episode,
            "import".into(),
            vec![cue(1_000, "User imported")],
            &stop,
        )
        .unwrap();
        // Succeeds immediately without touching the unreachable audio or ASR runtime.
        generate_range(&config, &store, &episode, Some(0), Some(15_000), &stop).unwrap();
        let loaded = transcript::load_detailed(&config, &episode, &stop)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.source, "import");
        assert_eq!(loaded.segments[0].text, "User imported");
    }

    #[test]
    fn nonblocking_partial_lock_allows_snapshot_reads_and_blocks_inference_before_network() {
        use std::sync::atomic::AtomicUsize;
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let server = crate::test_support::Server::new(move |_, stream| {
            seen.fetch_add(1, Ordering::Relaxed);
            crate::test_support::response(stream, 200, "audio/mpeg", b"body");
        });
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let p = super::super::Preview {
            feed: super::super::Feed {
                url: format!("{}/rss", server.url),
                ..Default::default()
            },
            episodes: vec![Episode {
                title: "Ep".into(),
                url: format!("{}/audio.mp3", server.url),
                ..Default::default()
            }],
        };
        let feed = store.podcast_subscribe(&p, &p.feed.url).unwrap();
        let episode = store.podcast_episodes(&feed.id).unwrap().remove(0);
        let stop = Arc::new(AtomicBool::new(false));

        // 1. Holding InferenceLock fails fast with subtitle_busy BEFORE any remote HTTP probe.
        let inf = crate::speech::acquire_inference(&config).unwrap();
        let err =
            generate_range(&config, &store, &episode, Some(0), Some(15_000), &stop).unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::error::DomainError>()
                .unwrap()
                .code,
            crate::error::ErrorCode::SubtitleBusy
        );
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        drop(inf);

        // 2. Active partial writer returns subtitle_busy immediately to competing writer,
        //    while readers still read committed snapshot windows without blocking.
        let writer_lock = try_lock_partial(&config, &episode).unwrap();
        let mut partial = Partial {
            version: 2,
            media: episode.media(),
            source: source(&config),
            ..Default::default()
        };
        save(&config, &episode, &partial).unwrap();
        save_window(
            &config,
            &episode,
            &mut partial,
            0,
            vec![cue(1_000, "Committed window 0")],
        )
        .unwrap();

        let err2 = generate_range(&config, &store, &episode, Some(15_000), Some(30_000), &stop)
            .unwrap_err();
        assert_eq!(
            err2.downcast_ref::<crate::error::DomainError>()
                .unwrap()
                .code,
            crate::error::ErrorCode::SubtitleBusy
        );
        let snap = load_partial_detailed(&config, &episode).unwrap().unwrap();
        assert_eq!(snap.segments.len(), 1);
        assert_eq!(snap.segments[0].text, "Committed window 0");
        drop(writer_lock);
    }

    #[test]
    fn offline_windowed_asr_succeeds_and_preserves_concurrent_import() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let mp3 = crate::test_support::fixture("libmp3lame", "mp3");
        let audio_file = dir.path().join("ep.mp3");
        fs::write(&audio_file, &mp3).unwrap();
        let server = crate::test_support::Server::new(move |_, stream| {
            let _ = std::io::Write::write_all(
                stream,
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
                    mp3.len()
                )
                .as_bytes(),
            );
            let _ = std::io::Write::write_all(stream, &mp3[..1]);
        });
        let p = super::super::Preview {
            feed: super::super::Feed {
                url: format!("{}/rss", server.url),
                ..Default::default()
            },
            episodes: vec![Episode {
                title: "ASR Test".into(),
                url: format!("{}/audio.mp3", server.url),
                ..Default::default()
            }],
        };
        let feed = store.podcast_subscribe(&p, &p.feed.url).unwrap();
        let episode = store.podcast_episodes(&feed.id).unwrap().remove(0);

        // Seed completed local download so decode_chunk reads local fixture reliably.
        let dl_path = super::super::download_path(&config, &episode.id);
        fs::create_dir_all(dl_path.parent().unwrap()).unwrap();
        fs::copy(&audio_file, &dl_path).unwrap();
        store
            .podcast_save_download(&super::super::Download {
                episode_id: episode.id.clone(),
                state: "complete".into(),
                url: episode.url.clone(),
                media: Some(episode.media()),
                path: dl_path.to_string_lossy().into(),
                bytes: fs::metadata(&dl_path).unwrap().len(),
                ..Default::default()
            })
            .unwrap();

        let fake_worker_script = r#"
import json, sys
print(json.dumps({"v": 1, "epoch": 0, "type": "ready"}), flush=True)
for line in sys.stdin:
    req = json.loads(line)
    print(json.dumps({"v": 1, "epoch": 0, "type": "segment", "start_ms": 100, "end_ms": 900, "text": "Recognized offline speech"}), flush=True)
    print(json.dumps({"v": 1, "epoch": 0, "type": "done"}), flush=True)
"#;
        let stop = Arc::new(AtomicBool::new(false));
        generate_range_with(
            &config,
            &store,
            &episode,
            Some(0),
            Some(15_000),
            &stop,
            |cfg, inf, s| {
                let mut cmd = std::process::Command::new("python3");
                cmd.args(["-u", "-c", fake_worker_script])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                ChunkRecognizer::spawn_for_test(cfg, cmd, Some(inf), s)
            },
        )
        .unwrap();

        let loaded = transcript::load_detailed(&config, &episode, &stop)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.source, "local-asr");
        assert_eq!(loaded.coverage, "complete");
        assert_eq!(loaded.segments[0].text, "Recognized offline speech");

        // Now test concurrent user import arriving DURING ASR run:
        // Remove full cache, start ASR worker that sleeps briefly while main thread imports captions.
        fs::remove_file(transcript::path(&config, &episode)).unwrap();
        let cfg2 = config.clone();
        let ep2 = episode.clone();
        let stop2 = stop.clone();
        let concurrent_script = r#"
import json, sys, time
print(json.dumps({"v": 1, "epoch": 0, "type": "ready"}), flush=True)
for line in sys.stdin:
    time.sleep(0.25)
    print(json.dumps({"v": 1, "epoch": 0, "type": "segment", "start_ms": 100, "end_ms": 900, "text": "ASR should not clobber import"}), flush=True)
    print(json.dumps({"v": 1, "epoch": 0, "type": "done"}), flush=True)
"#;
        let importer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            transcript::save(
                &cfg2,
                &ep2,
                "import".into(),
                vec![cue(200, "Concurrent user import")],
                &stop2,
            )
            .unwrap();
        });
        generate_range_with(
            &config,
            &store,
            &episode,
            Some(0),
            Some(15_000),
            &stop,
            |cfg, inf, s| {
                let mut cmd = std::process::Command::new("python3");
                cmd.args(["-u", "-c", concurrent_script])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                ChunkRecognizer::spawn_for_test(cfg, cmd, Some(inf), s)
            },
        )
        .unwrap();
        importer.join().unwrap();

        let final_loaded = transcript::load_detailed(&config, &episode, &stop)
            .unwrap()
            .unwrap();
        assert_eq!(final_loaded.source, "import");
        assert_eq!(final_loaded.segments[0].text, "Concurrent user import");
    }

    #[test]
    fn podcast_short_read_recovery_persisted_end_ms_past_eof_and_tui_promotion_guard() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let p = super::super::Preview {
            feed: super::super::Feed {
                url: "https://example.test/rss".into(),
                ..Default::default()
            },
            episodes: vec![Episode {
                title: "HE-AACv2 Ep".into(),
                url: "https://example.test/ep.m4a".into(),
                duration_ms: Some(45_000), // RSS hint shorter than true 45_582ms audio
                ..Default::default()
            }],
        };
        let feed = store.podcast_subscribe(&p, &p.feed.url).unwrap();
        let episode = store.podcast_episodes(&feed.id).unwrap().remove(0);
        let dl_path = super::super::download_path(&config, &episode.id);
        fs::create_dir_all(dl_path.parent().unwrap()).unwrap();
        fs::write(&dl_path, b"dummy-local-episode").unwrap();
        store
            .podcast_save_download(&super::super::Download {
                episode_id: episode.id.clone(),
                state: "complete".into(),
                url: episode.url.clone(),
                media: Some(episode.media()),
                path: dl_path.to_string_lossy().into(),
                bytes: fs::metadata(&dl_path).unwrap().len(),
                ..Default::default()
            })
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let true_end_ms = 45_582u64;

        let worker_script = r#"
import json, sys
print(json.dumps({"v": 1, "epoch": 0, "type": "ready"}), flush=True)
for line in sys.stdin:
    req = json.loads(line)
    print(json.dumps({"v": 1, "epoch": 0, "type": "segment", "start_ms": 1100, "end_ms": 1500, "text": "cue"}), flush=True)
    print(json.dumps({"v": 1, "epoch": 0, "type": "done"}), flush=True)
"#;
        let spawn_worker =
            |cfg: &Config, inf: Option<crate::speech::InferenceLock>, s: &Arc<AtomicBool>| {
                let mut cmd = std::process::Command::new("python3");
                cmd.args(["-u", "-c", worker_script])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                ChunkRecognizer::spawn_for_test(cfg, cmd, inf, s)
            };

        // 1) Past-EOF request (--from 60s --to 75s) returns Ok(true), starts 0 workers,
        //    and leaves no partial/complete cache behind.
        let past_eof = generate_range_with_decoder(
            &config,
            &store,
            &episode,
            Some(60_000),
            Some(75_000),
            &stop,
            |_, _, s, len, _, _| {
                if s >= true_end_ms {
                    Ok(None)
                } else {
                    Ok(Some(DecodedChunk::for_test(
                        dir.path().join(format!("p-{s}.pcm")),
                        s,
                        (true_end_ms - s).min(len),
                    )))
                }
            },
            |_, _, _| panic!("past-EOF must not start recognizer"),
        )
        .unwrap();
        assert!(past_eof);
        assert!(
            transcript::load_detailed(&config, &episode, &stop)
                .unwrap()
                .is_none()
        );

        // 2) Unrecoverable short read on Window 1 errors, preserves Window 0 in partial,
        //    does NOT set end_ms, and does NOT promote to complete.
        let trunc_err = generate_range_with_decoder(
            &config,
            &store,
            &episode,
            Some(0),
            Some(46_000),
            &stop,
            |_, _, s, len, _, _| {
                if s == 14_000 {
                    Ok(Some(DecodedChunk::for_test(
                        dir.path().join("bad-w1.pcm"),
                        s,
                        16_882,
                    )))
                } else if s >= true_end_ms {
                    Ok(None)
                } else {
                    Ok(Some(DecodedChunk::for_test(
                        dir.path().join(format!("ok-{s}.pcm")),
                        s,
                        (true_end_ms - s).min(len),
                    )))
                }
            },
            |cfg, inf, s| spawn_worker(cfg, Some(inf), s),
        );
        assert!(trunc_err.is_err());
        assert!(!transcript::path(&config, &episode).exists());
        let saved_partial = load_partial_detailed(&config, &episode).unwrap().unwrap();
        assert!(saved_partial.end_ms.is_none());
        assert_eq!(saved_partial.covered_ranges_ms, vec![[0, 15_000]]);

        // 3) False short read on Window 1 recovered by wider preroll completes all 4 windows
        //    (0, 1, 2, 3) up to true_end_ms=45_582 and persists confirmed end_ms (not RSS 45_000).
        let saw_retry = std::cell::Cell::new(false);
        let past_eof2 = generate_range_with_decoder(
            &config,
            &store,
            &episode,
            Some(0),
            Some(60_000),
            &stop,
            |_, _, s, len, preroll, _| {
                if s >= true_end_ms {
                    return Ok(None);
                }
                if s == 14_000 && preroll < crate::speech::RETRY_SEEK_PREROLL_MS {
                    return Ok(Some(DecodedChunk::for_test(
                        dir.path().join("short-w1.pcm"),
                        s,
                        16_882,
                    )));
                }
                if s == 14_000 && preroll >= crate::speech::RETRY_SEEK_PREROLL_MS {
                    saw_retry.set(true);
                }
                Ok(Some(DecodedChunk::for_test(
                    dir.path().join(format!("full-{s}.pcm")),
                    s,
                    (true_end_ms - s).min(len),
                )))
            },
            |cfg, inf, s| spawn_worker(cfg, Some(inf), s),
        )
        .unwrap();
        assert!(!past_eof2);
        assert!(saw_retry.get());
        let complete = transcript::load_detailed(&config, &episode, &stop)
            .unwrap()
            .unwrap();
        assert_eq!(complete.coverage, "complete");
        assert_eq!(complete.end_ms, Some(true_end_ms));
        assert_eq!(complete.covered_ranges_ms, vec![[0, true_end_ms]]);
        assert!(!path(&config, &episode).exists());

        // 4) TUI progressive `generate_with_decoder` starting past EOF still fills windows 0..3
        //    and promotes only once complete; if audio never confirms EOF (e.g. empty/past-EOF
        //    only), it must NOT promote an incomplete partial to complete.
        fs::remove_file(transcript::path(&config, &episode)).unwrap();
        let mut past_ep = episode.clone();
        past_ep.position_ms = 90_000;
        let captions = Captions::new(past_ep);
        let progress = AtomicU64::new(0);
        generate_with_decoder(
            &config,
            &store,
            &captions,
            &stop,
            &progress,
            |_, _, _, _, _, _| Ok(None),
            |cfg, s| spawn_worker(cfg, None, s),
        )
        .unwrap();
        assert!(
            !transcript::path(&config, &episode).exists(),
            "TUI must never promote when no confirmed EOF / windows are complete"
        );
        let _ = fs::remove_file(path(&config, &episode));

        // Now with real 45_582ms audio starting from seek position 90_000ms: TUI falls back
        // to windows 0..3, confirms true EOF, and promotes with persisted end_ms.
        generate_with_decoder(
            &config,
            &store,
            &captions,
            &stop,
            &progress,
            |_, _, s, len, _, _| {
                if s >= true_end_ms {
                    Ok(None)
                } else {
                    Ok(Some(DecodedChunk::for_test(
                        dir.path().join(format!("tui-{s}.pcm")),
                        s,
                        (true_end_ms - s).min(len),
                    )))
                }
            },
            |cfg, s| spawn_worker(cfg, None, s),
        )
        .unwrap();
        let tui_complete = transcript::load_detailed(&config, &episode, &stop)
            .unwrap()
            .unwrap();
        assert_eq!(tui_complete.coverage, "complete");
        assert_eq!(tui_complete.end_ms, Some(true_end_ms));
        assert_eq!(tui_complete.covered_ranges_ms, vec![[0, true_end_ms]]);

        // 5) Out-of-order podcast windows (tail first, then head) + legacy pre-v2 partial
        //    carrying a poisoned end_ms=30_882 is discarded on `--transcribe`.
        fs::remove_file(transcript::path(&config, &episode)).unwrap();
        let legacy_partial = Partial {
            version: 2,
            media: episode.media(),
            source: format!(
                "{}:{}:{}",
                config.settings.subtitles.model,
                config.settings.subtitles.language,
                config.settings.subtitles.max_segment_secs
            ),
            windows: [0, 1, 2].into(),
            end_ms: Some(30_882),
            segments: vec![cue(500, "Legacy poisoned partial")],
        };
        save(&config, &episode, &legacy_partial).unwrap();
        assert_eq!(
            load_partial_detailed(&config, &episode)
                .unwrap()
                .unwrap()
                .end_ms,
            Some(30_882)
        );
        // Transcribe tail [30s, 60s) first -> discards legacy partial, covers windows 2 and 3.
        generate_range_with_decoder(
            &config,
            &store,
            &episode,
            Some(30_000),
            Some(60_000),
            &stop,
            |_, _, s, len, _, _| {
                if s >= true_end_ms {
                    Ok(None)
                } else {
                    Ok(Some(DecodedChunk::for_test(
                        dir.path().join(format!("ooo-{s}.pcm")),
                        s,
                        (true_end_ms - s).min(len),
                    )))
                }
            },
            |cfg, inf, s| spawn_worker(cfg, Some(inf), s),
        )
        .unwrap();
        let after_tail = load_partial_detailed(&config, &episode).unwrap().unwrap();
        assert_eq!(after_tail.end_ms, Some(true_end_ms));
        assert_eq!(after_tail.covered_ranges_ms, vec![[30_000, true_end_ms]]);
        // Now transcribe head [0, 30s) -> completes and promotes with persisted end_ms=45_582.
        generate_range_with_decoder(
            &config,
            &store,
            &episode,
            Some(0),
            Some(30_000),
            &stop,
            |_, _, s, len, _, _| {
                if s >= true_end_ms {
                    Ok(None)
                } else {
                    Ok(Some(DecodedChunk::for_test(
                        dir.path().join(format!("ooo-h-{s}.pcm")),
                        s,
                        (true_end_ms - s).min(len),
                    )))
                }
            },
            |cfg, inf, s| spawn_worker(cfg, Some(inf), s),
        )
        .unwrap();
        let ooo_complete = transcript::load_detailed(&config, &episode, &stop)
            .unwrap()
            .unwrap();
        assert_eq!(ooo_complete.coverage, "complete");
        assert_eq!(ooo_complete.end_ms, Some(true_end_ms));
        assert_eq!(ooo_complete.covered_ranges_ms, vec![[0, true_end_ms]]);

        // 6) Out-of-order contradiction on 120s podcast: window 4 [60s, 75s) succeeds first,
        //    then 0..120s has window 1 return 15s with probe returning 50ms or None -> MUST error,
        //    keep {0, 4} in partial (60..75s stays covered), and never promote to complete [0, 29050].
        fs::remove_file(transcript::path(&config, &episode)).unwrap();
        let long_end = 120_000u64;
        generate_range_with_decoder(
            &config,
            &store,
            &episode,
            Some(60_000),
            Some(75_000),
            &stop,
            |_, _, s, len, _, _| {
                if s >= long_end {
                    Ok(None)
                } else {
                    Ok(Some(DecodedChunk::for_test(
                        dir.path().join(format!("l-{s}.pcm")),
                        s,
                        (long_end - s).min(len),
                    )))
                }
            },
            |cfg, inf, s| spawn_worker(cfg, Some(inf), s),
        )
        .unwrap();

        for probe_ms in [Some(50u64), None] {
            let err = generate_range_with_decoder(
                &config,
                &store,
                &episode,
                Some(0),
                Some(120_000),
                &stop,
                |_, _, s, len, _, _| {
                    if s == 14_000 {
                        Ok(Some(DecodedChunk::for_test(
                            dir.path().join("short-w1-ooo.pcm"),
                            s,
                            15_000,
                        )))
                    } else if s == 29_000 {
                        Ok(probe_ms.map(|d| {
                            DecodedChunk::for_test(dir.path().join("probe-ooo.pcm"), s, d)
                        }))
                    } else if s >= long_end {
                        Ok(None)
                    } else {
                        Ok(Some(DecodedChunk::for_test(
                            dir.path().join(format!("l2-{s}.pcm")),
                            s,
                            (long_end - s).min(len),
                        )))
                    }
                },
                |cfg, inf, s| spawn_worker(cfg, Some(inf), s),
            );
            assert!(err.is_err());
            assert!(!transcript::path(&config, &episode).exists());
            let kept = load_partial_detailed(&config, &episode).unwrap().unwrap();
            assert!(kept.end_ms.is_none());
            assert_eq!(kept.covered_ranges_ms, vec![[0, 15_000], [60_000, 75_000]]);
        }
    }
}
