//! Seekable, incremental episode recognition. Partial coverage is never a full cache.
use super::{Episode, EpisodeMedia, error, transcript};
use crate::{
    config::Config,
    speech::{ChunkRecognizer, Segment, decode_chunk},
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

const WINDOW: u64 = 15_000;
const CONTEXT: u64 = 1_000;
const MAX_WINDOW_INDEX: u64 = (u64::MAX - WINDOW - CONTEXT) / WINDOW;
const CACHE_LIMIT: usize = 10 * 1024 * 1024;

pub(crate) struct Captions {
    pub episode: Episode,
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
    pub segments: Vec<Segment>,
}
impl Captions {
    pub fn new(episode: Episode) -> Self {
        Self {
            position: AtomicU64::new(episode.position_ms),
            episode,
            pending: Mutex::new(PendingCaptions {
                history: vec![],
                update: Some(CaptionUpdate {
                    reset: true,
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
    fn next(&self, position: u64) -> Option<u64> {
        let from = (position / WINDOW).min(MAX_WINDOW_INDEX);
        let limit = self
            .end_ms
            .map(|end| end.div_ceil(WINDOW).min(MAX_WINDOW_INDEX + 1));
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
        let limit = self
            .end_ms
            .map(|end| end.div_ceil(WINDOW).min(MAX_WINDOW_INDEX + 1));
        let effective_end = match (end_win, limit) {
            (Some(e), Some(l)) => Some(e.min(l)),
            (Some(e), None) => Some(e),
            (None, Some(l)) => Some(l),
            (None, None) => None,
        };
        let mut index = start_win.min(MAX_WINDOW_INDEX);
        while index <= MAX_WINDOW_INDEX && effective_end.is_none_or(|end| index < end) {
            if !self.windows.contains(&index) {
                return Some(index);
            }
            index += 1;
        }
        None
    }

    fn is_complete(&self) -> bool {
        let Some(end_ms) = self.end_ms else {
            return false;
        };
        let total_windows = end_ms.div_ceil(WINDOW).min(MAX_WINDOW_INDEX + 1);
        (0..total_windows).all(|i| self.windows.contains(&i))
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
    let s = &config.settings.subtitles;
    format!("{}:{}:{}", s.model, s.language, s.max_segment_secs)
}
fn read(config: &Config, episode: &Episode) -> Result<Option<Partial>> {
    // Lock-free atomic snapshot read: writers only replace via atomic rename or
    // append newline-terminated records, and torn trailing lines are ignored.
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
    if !matches!(partial.version, 1 | 2) || partial.media != episode.media() {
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
    Ok(Some(partial))
}
#[cfg(test)]
pub(super) fn load_partial(config: &Config, episode: &Episode) -> Result<Option<Vec<Segment>>> {
    Ok(read(config, episode)?.map(|p| p.segments))
}

pub(crate) fn window_ranges_ms(windows: &BTreeSet<u64>, end_ms: Option<u64>) -> Vec<[u64; 2]> {
    let mut ranges: Vec<[u64; 2]> = Vec::new();
    for &index in windows {
        let start = index.saturating_mul(WINDOW);
        let mut end = index.saturating_add(1).saturating_mul(WINDOW);
        if let Some(limit) = end_ms {
            if start >= limit {
                continue;
            }
            end = end.min(limit);
        }
        if let Some(last) = ranges.last_mut()
            && last[1] >= start
        {
            last[1] = last[1].max(end);
        } else {
            ranges.push([start, end]);
        }
    }
    ranges
}

pub(crate) fn parse_asr_language(source: &str) -> Option<String> {
    let lang = source.split(':').nth(1)?.trim();
    (!lang.is_empty() && !lang.eq_ignore_ascii_case("auto")).then(|| lang.to_owned())
}

pub(super) fn load_partial_detailed(
    config: &Config,
    episode: &Episode,
) -> Result<Option<crate::transcript::TranscriptInput>> {
    let Some(partial) = read(config, episode)? else {
        return Ok(None);
    };
    let end_ms = partial
        .end_ms
        .or(episode.observed_duration_ms)
        .or(episode.duration_ms);
    let covered_ranges_ms = window_ranges_ms(&partial.windows, end_ms);
    Ok(Some(crate::transcript::TranscriptInput {
        source: "local-asr",
        language: parse_asr_language(&partial.source),
        coverage: "partial",
        covered_ranges_ms,
        end_ms,
        segments: partial.segments,
    }))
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
) -> Result<()> {
    generate_range_with(
        config,
        store,
        episode,
        from_ms,
        to_ms,
        stop,
        ChunkRecognizer::start_with_inference,
    )
}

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
) -> Result<()> {
    transcript::check(stop)?;
    // Never overwrite existing complete or user-imported captions.
    if transcript::has_complete_or_imported(config, episode)? {
        return Ok(());
    }
    let _partial_lock = try_lock_partial(config, episode)?;
    let mut partial = read(config, episode)?
        .filter(|p| p.source == source(config))
        .unwrap_or_else(|| Partial {
            version: 1,
            media: episode.media(),
            source: source(config),
            ..Default::default()
        });
    let start_win = (from_ms.unwrap_or(0) / WINDOW).min(MAX_WINDOW_INDEX);
    let end_win = to_ms.map(|t| t.div_ceil(WINDOW).min(MAX_WINDOW_INDEX + 1));
    if partial.next_in_range(start_win, end_win).is_none() {
        return Ok(());
    }
    // Acquire global inference concurrency lock BEFORE any remote network probe
    // so competing ASR jobs fail fast with subtitle_busy without extra traffic.
    let inference = crate::speech::acquire_inference(config)?;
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
    let mut recognizer = start_recognizer(config, inference, stop)?;
    partial.version = 2;
    save(config, episode, &partial)?;
    while let Some(index) = partial.next_in_range(start_win, end_win) {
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
        let audio = decode_chunk(config, &input, start, length, stop).map_err(|e| {
            if stop.load(Ordering::Relaxed) {
                return e;
            }
            if is_local && !std::path::Path::new(&input).is_file() {
                return error(crate::t!("podcast_subtitle_changed"));
            }
            e.context(crate::t!("podcast_subtitle_window_failed"))
        })?;
        if audio.duration_ms.saturating_add(2) < length {
            let end = start + audio.duration_ms;
            partial.end_ms = Some(partial.end_ms.map_or(end, |previous| previous.min(end)));
        }
        let mut received = vec![];
        recognizer.recognize(&audio, stop, |mut segment| {
            let midpoint = segment.start_ms + (segment.end_ms - segment.start_ms) / 2;
            if (origin..origin + WINDOW).contains(&midpoint) {
                segment.start_ms = segment.start_ms.max(origin);
                segment.end_ms = segment.end_ms.min(origin + WINDOW);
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
    }
    if partial.is_complete() {
        transcript::save_detailed(
            config,
            episode,
            "local-asr".into(),
            Some(config.settings.subtitles.language.clone()),
            partial.segments.clone(),
            transcript::OverwritePolicy::PreserveAny,
            stop,
        )?;
        let _ = fs::remove_file(path(config, episode));
    }
    Ok(())
}

pub(crate) fn generate(
    config: &Config,
    store: &Store,
    captions: &Captions,
    stop: &Arc<AtomicBool>,
    progress: &AtomicU64,
) -> Result<serde_json::Value> {
    let episode = &captions.episode;
    let _partial_lock = try_lock_partial(config, episode)?;
    let mut partial = read(config, episode)?
        .filter(|p| p.source == source(config))
        .unwrap_or_else(|| Partial {
            version: 1,
            media: episode.media(),
            source: source(config),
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
    let mut recognizer = ChunkRecognizer::start(config, stop)?;
    partial.version = 2;
    save(config, episode, &partial)?;
    while let Some(index) = partial.next(captions.position.load(Ordering::Relaxed)) {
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
        let audio = decode_chunk(config, &input, start, length, stop).map_err(|e| {
            if stop.load(Ordering::Relaxed) {
                return e;
            }
            e.context(crate::t!("podcast_subtitle_window_failed"))
        })?;
        if audio.duration_ms.saturating_add(2) < length {
            let end = start + audio.duration_ms;
            partial.end_ms = Some(partial.end_ms.map_or(end, |previous| previous.min(end)));
        }
        // Retain only the centre window's cues; overlap supplies speech context.
        let mut received = vec![];
        recognizer.recognize(&audio, stop, |mut segment| {
            let midpoint = segment.start_ms + (segment.end_ms - segment.start_ms) / 2;
            if (origin..origin + WINDOW).contains(&midpoint) {
                segment.start_ms = segment.start_ms.max(origin);
                segment.end_ms = segment.end_ms.min(origin + WINDOW);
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
        progress.store(origin + WINDOW, Ordering::Relaxed);
    }
    let saved = transcript::save_detailed(
        config,
        episode,
        "local-asr".into(),
        Some(config.settings.subtitles.language.clone()),
        partial.segments.clone(),
        transcript::OverwritePolicy::PreserveImport,
        stop,
    )?;
    let _ = fs::remove_file(path(config, episode));
    Ok(serde_json::json!({"id":episode.id,"segments":saved.segments.len(),"title":episode.title}))
}

fn merge(history: &mut Vec<Segment>, mut received: Vec<Segment>) {
    received.sort_by_key(|s| (s.start_ms, s.end_ms));
    if received.first().is_none_or(|first| {
        history
            .last()
            .is_none_or(|last| (last.start_ms, last.end_ms) <= (first.start_ms, first.end_ms))
    }) {
        history.extend(received);
    } else {
        for cue in received {
            let at =
                history.partition_point(|s| (s.start_ms, s.end_ms) <= (cue.start_ms, cue.end_ms));
            history.insert(at, cue);
        }
    }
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
}
