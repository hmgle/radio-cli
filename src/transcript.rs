//! Shared bounded transcript querying, formatting, and recording transcript caching.
use crate::{
    config::Config,
    error::{DomainError, ErrorCode},
    model::Recording,
    speech::{
        ChunkRecognizer, DEFAULT_SEEK_PREROLL_MS, DecodedChunk, InferenceLock,
        RETRY_SEEK_PREROLL_MS, Segment, decode_chunk_with_preroll,
    },
};
use anyhow::{Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

const CACHE_LIMIT: u64 = 10 * 1024 * 1024;
const MAX_SEGMENTS: usize = 100_000;
pub(crate) const WINDOW: u64 = 15_000;
pub(crate) const CONTEXT: u64 = 1_000;
pub(crate) const MAX_WINDOW_INDEX: u64 = (u64::MAX - WINDOW - CONTEXT) / WINDOW;
pub(crate) const SHORT_READ_TOLERANCE_MS: u64 = 2;
const EOF_PROBE_DURATION_MS: u64 = 1_000;

pub(crate) fn asr_source_key(config: &Config) -> String {
    let s = &config.settings.subtitles;
    let ver = if crate::speech::supports_token_timestamp_split(&s.model) {
        "v3"
    } else {
        "v2"
    };
    let mut key = format!("{}:{}:{}:{ver}", s.model, s.language, s.max_segment_secs);
    if s.effective_vad_profile() == crate::config::SubtitleVadProfile::HighRecall {
        key.push_str(":vad-high-recall");
    }
    key
}

pub(crate) struct VerifiedWindow {
    pub audio: DecodedChunk,
    pub confirmed_end_ms: Option<u64>,
}

fn partial_coverage_bounds(
    windows: &BTreeSet<u64>,
    segments: &[Segment],
    end_ms: Option<u64>,
) -> (Option<u64>, u64) {
    let max_win = windows.iter().next_back().copied();
    let win_floor = max_win.map(|w| {
        if end_ms.is_some() {
            w.saturating_mul(WINDOW).saturating_add(1)
        } else {
            w.saturating_add(1).saturating_mul(WINDOW)
        }
    });
    let seg_max = segments.iter().map(|s| s.end_ms).max();
    let floor = [win_floor, seg_max, end_ms].into_iter().flatten().max();
    let min_consistent = seg_max
        .unwrap_or(0)
        .max(max_win.map_or(0, |w| w.saturating_mul(WINDOW).saturating_add(1)));
    (floor, min_consistent)
}

/// Minimum media duration already proven by committed windows, segments, or a
/// previously confirmed `end_ms`.
pub(crate) fn known_media_floor_ms(
    windows: &BTreeSet<u64>,
    segments: &[Segment],
    end_ms: Option<u64>,
) -> Option<u64> {
    partial_coverage_bounds(windows, segments, end_ms).0
}

/// Decodes a window `[start, start + length)` in at most two seek attempts
/// (`DEFAULT_SEEK_PREROLL_MS`, then `RETRY_SEEK_PREROLL_MS` when `start > 0`)
/// and confirms whether any short read is a genuine EOF rather than a
/// seek/priming truncation.
///
/// Full reads return immediately with zero extra probes and never evaluate
/// `known_floor_ms`. Short or empty reads lazily evaluate `known_floor_ms` at
/// most once; if continuing audio or `known_floor_ms` contradicts EOF, the
/// second attempt retries with a wider seek preroll and errors out if the
/// window still fails or truncates so partial caches stay intact.
pub(crate) fn decode_verified_window(
    start: u64,
    length: u64,
    mut known_floor_ms: impl FnMut() -> Option<u64>,
    mut decode: impl FnMut(u64, u64, u64) -> Result<Option<DecodedChunk>>,
) -> Result<Option<VerifiedWindow>> {
    let prerolls: &[u64] = if start > 0 {
        &[DEFAULT_SEEK_PREROLL_MS, RETRY_SEEK_PREROLL_MS]
    } else {
        &[DEFAULT_SEEK_PREROLL_MS]
    };
    let mut floor_cache: Option<Option<u64>> = None;
    let mut observed_floor: Option<u64> = None;
    let mut effective_floor = |observed: Option<u64>| -> Option<u64> {
        let cached = *floor_cache.get_or_insert_with(&mut known_floor_ms);
        match (cached, observed) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    };
    let mut best_duration: Option<u64> = None;

    for &preroll in prerolls {
        let Some(audio) = decode(start, length, preroll)? else {
            if effective_floor(observed_floor)
                .is_some_and(|f| start.saturating_add(SHORT_READ_TOLERANCE_MS) < f)
            {
                continue;
            }
            return Ok(None);
        };
        if audio.duration_ms.saturating_add(SHORT_READ_TOLERANCE_MS) >= length {
            return Ok(Some(VerifiedWindow {
                audio,
                confirmed_end_ms: None,
            }));
        }
        let candidate_end = start.saturating_add(audio.duration_ms);
        observed_floor = Some(observed_floor.map_or(candidate_end, |p| p.max(candidate_end)));
        let improved = best_duration.is_none_or(|prev| audio.duration_ms > prev);
        best_duration = Some(best_duration.map_or(audio.duration_ms, |p| p.max(audio.duration_ms)));
        if !improved {
            continue;
        }
        let known_floor = effective_floor(observed_floor);
        let candidate_consistent = known_floor
            .is_none_or(|f| candidate_end.saturating_add(SHORT_READ_TOLERANCE_MS * 2) >= f);
        if candidate_consistent {
            match confirm_eof_at(candidate_end, &mut decode)? {
                ProbeOutcome::ConfirmedEof(confirmed)
                    if known_floor
                        .is_none_or(|f| confirmed.saturating_add(SHORT_READ_TOLERANCE_MS) >= f) =>
                {
                    return Ok(Some(VerifiedWindow {
                        audio,
                        confirmed_end_ms: Some(confirmed),
                    }));
                }
                ProbeOutcome::ConfirmedEof(_) => {}
                ProbeOutcome::Continuing(probe_end) => {
                    observed_floor = Some(observed_floor.map_or(probe_end, |p| p.max(probe_end)));
                }
            }
        }
    }

    match best_duration {
        Some(got) => bail!(
            "decoded audio window truncated before end of media (start_ms={start}, expected_ms={length}, got_ms={got})"
        ),
        None => bail!(
            "decoded audio window returned empty before known end of media (start_ms={start}, known_floor_ms={})",
            effective_floor(observed_floor).unwrap_or(0)
        ),
    }
}

enum ProbeOutcome {
    ConfirmedEof(u64),
    Continuing(u64),
}

fn confirm_eof_at(
    candidate_end: u64,
    decode: &mut impl FnMut(u64, u64, u64) -> Result<Option<DecodedChunk>>,
) -> Result<ProbeOutcome> {
    let probe_start = candidate_end.max(1);
    let Some(tail) = decode(probe_start, EOF_PROBE_DURATION_MS, RETRY_SEEK_PREROLL_MS)? else {
        return Ok(ProbeOutcome::ConfirmedEof(candidate_end));
    };
    let tail_end = probe_start.saturating_add(tail.duration_ms);
    if tail.duration_ms <= SHORT_READ_TOLERANCE_MS {
        Ok(ProbeOutcome::ConfirmedEof(tail_end))
    } else {
        Ok(ProbeOutcome::Continuing(tail_end))
    }
}

/// Reconciles `end_ms` against a verified window without ever shrinking a
/// confirmed EOF below already-committed windows/segments or retaining a stale
/// bound contradicted by a later full window.
pub(crate) fn reconcile_end_ms(
    end_ms: &mut Option<u64>,
    windows: &BTreeSet<u64>,
    segments: &[Segment],
    chunk_end: u64,
    confirmed_end_ms: Option<u64>,
) -> Result<bool> {
    let next = match (*end_ms, confirmed_end_ms) {
        (prev, Some(confirmed)) => {
            let (floor, min_consistent) = partial_coverage_bounds(windows, segments, prev);
            if let Some(floor) = floor
                && confirmed.saturating_add(SHORT_READ_TOLERANCE_MS) < floor
            {
                bail!("confirmed EOF ({confirmed}ms) contradicts known media coverage ({floor}ms)");
            }
            Some(
                prev.map_or(confirmed, |p| p.max(confirmed))
                    .max(min_consistent),
            )
        }
        (Some(prev), None) if chunk_end > prev.saturating_add(SHORT_READ_TOLERANCE_MS) => None,
        (prev, None) => prev,
    };
    let changed = *end_ms != next;
    *end_ms = next;
    Ok(changed)
}

pub(crate) fn parse_asr_language(source: &str) -> Option<String> {
    let lang = source.split(':').nth(1)?.trim();
    (!lang.is_empty() && !lang.eq_ignore_ascii_case("auto")).then(|| lang.to_owned())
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

pub(crate) fn next_window_in_range(
    windows: &BTreeSet<u64>,
    end_ms: Option<u64>,
    start_win: u64,
    end_win: Option<u64>,
) -> Option<u64> {
    let limit = end_ms.map(|end| end.div_ceil(WINDOW).min(MAX_WINDOW_INDEX + 1));
    let effective_end = match (end_win, limit) {
        (Some(e), Some(l)) => Some(e.min(l)),
        (Some(e), None) => Some(e),
        (None, Some(l)) => Some(l),
        (None, None) => None,
    };
    let mut index = start_win.min(MAX_WINDOW_INDEX);
    while index <= MAX_WINDOW_INDEX && effective_end.is_none_or(|end| index < end) {
        if !windows.contains(&index) {
            return Some(index);
        }
        index += 1;
    }
    None
}

pub(crate) fn windows_complete(windows: &BTreeSet<u64>, end_ms: Option<u64>) -> bool {
    let Some(end_ms) = end_ms else {
        return false;
    };
    let total_windows = end_ms.div_ceil(WINDOW).min(MAX_WINDOW_INDEX + 1);
    total_windows > 0
        && windows.len() as u64 == total_windows
        && (0..total_windows).all(|i| windows.contains(&i))
}

pub(crate) fn merge_segments(history: &mut Vec<Segment>, mut received: Vec<Segment>) {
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum TranscriptFormat {
    #[default]
    Text,
    Srt,
    Vtt,
}

#[derive(clap::Args, Debug, Clone)]
pub struct TranscriptQuery {
    /// Start of the time window (seconds, MM:SS, or HH:MM:SS[.ms]).
    #[arg(long, value_parser = crate::podcast::parse_time)]
    pub from: Option<u64>,
    /// End of the time window (seconds, MM:SS, or HH:MM:SS[.ms]).
    #[arg(long, value_parser = crate::podcast::parse_time)]
    pub to: Option<u64>,
    /// Zero-based item offset for pagination.
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
    /// Maximum number of transcript items to return (1-1000).
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
    pub limit: u16,
    /// Output format when --json/--json-v2 is not used.
    #[arg(long, value_enum, default_value_t = TranscriptFormat::Text)]
    pub format: TranscriptFormat,
    /// Subtitle translation display mode (defaults to off unless --translate is set).
    #[arg(long, value_enum)]
    pub translation: Option<crate::config::SubtitleTranslationMode>,
    /// Subtitle translation direction override (defaults to config subtitles.translation.direction).
    #[arg(long = "translation-direction", value_enum)]
    pub translation_direction: Option<crate::config::SubtitleTranslationDirection>,
    /// Translate missing cues on the requested page offline using the installed translation model.
    #[arg(long)]
    pub translate: bool,
}

impl Default for TranscriptQuery {
    fn default() -> Self {
        Self {
            from: None,
            to: None,
            offset: 0,
            limit: 100,
            format: TranscriptFormat::Text,
            translation: None,
            translation_direction: None,
            translate: false,
        }
    }
}

impl TranscriptQuery {
    pub fn validate(&self) -> Result<()> {
        if let (Some(from), Some(to)) = (self.from, self.to)
            && from >= to
        {
            bail!(DomainError::new(ErrorCode::InvalidTimeRange));
        }
        if self.translate && self.translation == Some(crate::config::SubtitleTranslationMode::Off) {
            bail!(DomainError::new(ErrorCode::UsageError).with(
                "detail",
                "--translate cannot be combined with --translation off"
            ));
        }
        Ok(())
    }

    pub fn effective_translation_mode(
        &self,
        config: &Config,
    ) -> Result<crate::config::SubtitleTranslationMode> {
        self.validate()?;
        use crate::config::SubtitleTranslationMode;
        Ok(match self.translation {
            Some(mode) => mode,
            None if self.translate => match config.settings.subtitles.translation.mode {
                SubtitleTranslationMode::Off => SubtitleTranslationMode::Bilingual,
                configured => configured,
            },
            None => SubtitleTranslationMode::Off,
        })
    }

    pub fn effective_translation_direction(
        &self,
        config: &Config,
    ) -> crate::config::SubtitleTranslationDirection {
        self.translation_direction
            .unwrap_or(config.settings.subtitles.translation.direction)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranscriptCue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translation: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptPage {
    pub id: String,
    pub kind: &'static str,
    pub source: Option<&'static str>,
    pub language: Option<String>,
    pub coverage: &'static str,
    pub status: &'static str,
    pub requested_from_ms: Option<u64>,
    pub requested_to_ms: Option<u64>,
    pub covered_ranges_ms: Vec<[u64; 2]>,
    pub items: Vec<TranscriptCue>,
    pub total: usize,
    pub offset: usize,
    pub limit: u16,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translation_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translation_pack: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translation_status: Option<&'static str>,
}

#[derive(Debug)]
pub(crate) struct TranscriptInput {
    pub source: &'static str,
    pub language: Option<String>,
    pub source_revision: Option<String>,
    pub coverage: &'static str,
    pub covered_ranges_ms: Vec<[u64; 2]>,
    pub end_ms: Option<u64>,
    pub segments: Vec<Segment>,
}

impl TranscriptInput {
    pub(crate) fn source_version_tag(&self) -> String {
        crate::translate::cache::source_version_tag(
            self.source,
            self.language.as_deref(),
            self.source_revision.as_deref().unwrap_or(self.source),
        )
    }
}

#[cfg(test)]
pub(crate) fn build_page(
    id: String,
    kind: &'static str,
    input: Option<TranscriptInput>,
    query: &TranscriptQuery,
) -> Result<TranscriptPage> {
    build_page_with_eof(id, kind, input, query, false)
}

pub(crate) fn build_page_with_eof(
    id: String,
    kind: &'static str,
    input: Option<TranscriptInput>,
    query: &TranscriptQuery,
    confirmed_past_eof: bool,
) -> Result<TranscriptPage> {
    query.validate()?;
    let Some(input) = input else {
        return Ok(TranscriptPage {
            id,
            kind,
            source: None,
            language: None,
            coverage: "none",
            status: if confirmed_past_eof {
                "uncovered"
            } else {
                "missing"
            },
            requested_from_ms: query.from,
            requested_to_ms: query.to,
            covered_ranges_ms: vec![],
            items: vec![],
            total: 0,
            offset: query.offset,
            limit: query.limit,
            has_more: false,
            translation_mode: None,
            translation_pack: None,
            translation_status: None,
        });
    };

    let filtered: Vec<TranscriptCue> = input
        .segments
        .into_iter()
        .filter(|s| {
            query.from.is_none_or(|from| s.end_ms > from)
                && query.to.is_none_or(|to| s.start_ms < to)
        })
        .map(|s| TranscriptCue {
            start_ms: s.start_ms,
            end_ms: s.end_ms,
            text: crate::clean_text(&s.text),
            translation: None,
        })
        .collect();
    let total = filtered.len();
    let limit = usize::from(query.limit);
    let items: Vec<TranscriptCue> = filtered
        .into_iter()
        .skip(query.offset)
        .take(limit)
        .collect();
    let has_more = query.offset.saturating_add(items.len()) < total;

    let past_eof = input
        .end_ms
        .is_some_and(|end| query.from.unwrap_or(0) >= end);
    let covered = !past_eof
        && (input.coverage == "complete"
            || window_is_covered(&input.covered_ranges_ms, input.end_ms, query.from, query.to));
    let status = if total > 0 {
        "ok"
    } else if covered {
        if input.source == "local-asr" {
            "no_speech"
        } else {
            // Gaps in feed or imported captions do not prove silence.
            "ok"
        }
    } else {
        "uncovered"
    };

    Ok(TranscriptPage {
        id,
        kind,
        source: Some(input.source),
        language: input.language,
        coverage: input.coverage,
        status,
        requested_from_ms: query.from,
        requested_to_ms: query.to,
        covered_ranges_ms: input.covered_ranges_ms,
        items,
        total,
        offset: query.offset,
        limit: query.limit,
        has_more,
        translation_mode: None,
        translation_pack: None,
        translation_status: None,
    })
}

/// Applies optional translation lookup (and explicit `--translate` offline
/// inference) strictly to `page.items` (the requested page), preserving exact
/// pagination and falling back to original text whenever a cue is untranslated.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_page_translation(
    config: &Config,
    item_kind: &str,
    item_id: &str,
    media_fingerprint: &str,
    source_version: &str,
    all_sample_texts: &[&str],
    page: &mut TranscriptPage,
    query: &TranscriptQuery,
    stop: &Arc<AtomicBool>,
    acquire_inference_and_prepare: impl FnOnce()
        -> Result<(crate::translate::models::InferenceLock, i64)>,
    verify_before_commit: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mode = query.effective_translation_mode(config)?;
    if mode == crate::config::SubtitleTranslationMode::Off {
        return Ok(());
    }
    page.translation_mode = Some(mode.as_str());
    if page.items.is_empty() {
        return Ok(());
    }
    let direction = query.effective_translation_direction(config);
    let result = crate::translate::controller::translate_page_cues(
        config,
        item_kind,
        item_id,
        media_fingerprint,
        source_version,
        page.language.as_deref(),
        all_sample_texts,
        &page.items,
        direction,
        query.translate,
        stop,
        acquire_inference_and_prepare,
        verify_before_commit,
    )?;
    page.translation_pack = result.pack.map(|p| p.as_str());
    page.translation_status = Some(result.status);
    for cue in &mut page.items {
        let key = crate::translate::cue_key(cue.start_ms, cue.end_ms, &cue.text);
        if let Some(tr) = result.translations.get(&key) {
            cue.translation = Some(tr.clone());
        }
    }
    Ok(())
}

pub(crate) fn query_recording_transcript(
    config: &Config,
    store: &crate::store::Store,
    id: &str,
    query: &TranscriptQuery,
    transcribe: bool,
    stop: &Arc<AtomicBool>,
) -> Result<TranscriptPage> {
    let mode = query.effective_translation_mode(config)?;
    let (record, confirmed_past_eof) = if transcribe {
        transcribe_recording_range(config, store, id, query.from, query.to, stop)?
    } else {
        (store.recording(id)?, false)
    };
    let loaded = load_recording_transcript(config, &record)?;
    let sample_owned: Vec<String> = loaded
        .as_ref()
        .map(|l| l.segments.iter().take(80).map(|s| s.text.clone()).collect())
        .unwrap_or_default();
    let source_version = loaded.as_ref().map(TranscriptInput::source_version_tag);
    let mut page = build_page_with_eof(
        record.id.clone(),
        "recording",
        loaded,
        query,
        confirmed_past_eof,
    )?;
    if mode != crate::config::SubtitleTranslationMode::Off {
        let stamp = stat_audio_file(Path::new(&record.path))?;
        let stamp_token = stamp.as_ref().map(audio_stamp_token);
        let media_fp = crate::translate::cache::recording_media_fingerprint(
            &record.path,
            record.size_bytes,
            stamp_token.as_deref(),
        );
        let sv = source_version.unwrap_or_else(|| "recording:-:-".into());
        let sample_refs: Vec<&str> = sample_owned.iter().map(String::as_str).collect();
        let _rec_lock = if query.translate && !page.items.is_empty() {
            let lock = crate::recorder::RecordingLock::try_acquire_shared(
                &config.runtime_dir,
                &record.id,
            )?
            .ok_or_else(|| DomainError::new(ErrorCode::RecordingInUse))?;
            let fresh = store.recording(&record.id)?;
            if matches!(fresh.status.as_str(), "recording" | "finalizing") || fresh.recovery_pending
            {
                bail!(DomainError::new(ErrorCode::RecordingInUse));
            }
            Some(lock)
        } else {
            None
        };
        let audio_path = Path::new(&record.path);
        let validate_recording = || -> Result<()> {
            let fresh = store.recording(&record.id)?;
            if matches!(fresh.status.as_str(), "recording" | "finalizing") || fresh.recovery_pending
            {
                bail!(DomainError::new(ErrorCode::RecordingInUse));
            }
            if let Some(expected) = &stamp {
                ensure_audio_unchanged(audio_path, expected)?;
            }
            Ok(())
        };
        apply_page_translation(
            config,
            "recording",
            &record.id,
            &media_fp,
            &sv,
            &sample_refs,
            &mut page,
            query,
            stop,
            || {
                crate::translate::cache::retry_write(stop, || {
                    validate_recording()?;
                    let inf_lock = crate::translate::models::acquire_inference(config)?;
                    let epoch = crate::translate::cache::try_prepare_item(
                        config,
                        "recording",
                        &record.id,
                        &media_fp,
                        &sv,
                        stop,
                    )?;
                    Ok((inf_lock, epoch))
                })
            },
            validate_recording,
        )?;
    }
    Ok(page)
}

fn audio_stamp_token(stamp: &AudioFileStamp) -> String {
    #[cfg(unix)]
    {
        format!(
            "{}:{}:{}:{}",
            stamp.size_bytes, stamp.mtime_ns, stamp.dev, stamp.ino
        )
    }
    #[cfg(not(unix))]
    {
        format!("{}:{}", stamp.size_bytes, stamp.mtime_ns)
    }
}

fn window_is_covered(
    ranges: &[[u64; 2]],
    end_ms: Option<u64>,
    from: Option<u64>,
    to: Option<u64>,
) -> bool {
    let req_from = from.unwrap_or(0);
    if let Some(end) = end_ms
        && req_from >= end
    {
        return false;
    }
    let Some(req_to) = to.or(end_ms) else {
        return false;
    };
    let effective_to = end_ms.map_or(req_to, |end| req_to.min(end));
    if req_from >= effective_to {
        return false;
    }
    ranges
        .iter()
        .any(|[start, end]| *start <= req_from && *end >= effective_to)
}

fn cue_display_lines(cue: &TranscriptCue, mode: Option<&str>) -> Vec<String> {
    let orig = crate::clean_text(&cue.text);
    let tr = cue
        .translation
        .as_deref()
        .map(crate::clean_text)
        .filter(|s| !s.trim().is_empty());
    match mode {
        Some("translated") => vec![tr.unwrap_or(orig)],
        Some("bilingual") => match tr {
            Some(t) if t.trim() != orig.trim() => vec![orig, t],
            _ => vec![orig],
        },
        _ => vec![orig],
    }
}

pub fn format_page(page: &TranscriptPage, format: TranscriptFormat) -> String {
    let mode = page.translation_mode;
    match format {
        TranscriptFormat::Text => page
            .items
            .iter()
            .map(|cue| {
                let lines = cue_display_lines(cue, mode);
                let clock = format_clock(cue.start_ms);
                if lines.len() == 2 {
                    format!("[{clock}] {}\n           {}", lines[0], lines[1])
                } else {
                    format!("[{clock}] {}", lines[0])
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        TranscriptFormat::Srt => page
            .items
            .iter()
            .enumerate()
            .map(|(idx, cue)| {
                let body = cue_display_lines(cue, mode).join("\n");
                format!(
                    "{}\n{} --> {}\n{}",
                    idx + 1,
                    format_timestamp(cue.start_ms, ','),
                    format_timestamp(cue.end_ms, ','),
                    body
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        TranscriptFormat::Vtt => {
            if page.items.is_empty() {
                "WEBVTT".into()
            } else {
                let cues = page
                    .items
                    .iter()
                    .map(|cue| {
                        let body = cue_display_lines(cue, mode).join("\n");
                        format!(
                            "{} --> {}\n{}",
                            format_timestamp(cue.start_ms, '.'),
                            format_timestamp(cue.end_ms, '.'),
                            body
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                format!("WEBVTT\n\n{cues}")
            }
        }
    }
}

fn format_clock(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

fn format_timestamp(ms: u64, decimal: char) -> String {
    let millis = ms % 1000;
    format!("{}{decimal}{millis:03}", format_clock(ms))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AudioFileStamp {
    size_bytes: u64,
    mtime_ns: i128,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

pub(crate) fn stat_audio_file(path: &Path) -> Result<Option<AudioFileStamp>> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i128);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Some(AudioFileStamp {
            size_bytes: meta.len(),
            mtime_ns,
            dev: meta.dev(),
            ino: meta.ino(),
        }))
    }
    #[cfg(not(unix))]
    {
        Ok(Some(AudioFileStamp {
            size_bytes: meta.len(),
            mtime_ns,
        }))
    }
}

fn cache_matches_disk(
    record: &Recording,
    cached_size: u64,
    cached_stamp: Option<&AudioFileStamp>,
) -> Result<bool> {
    match stat_audio_file(Path::new(&record.path))? {
        Some(disk) => match cached_stamp {
            Some(stamp) => Ok(*stamp == disk),
            None => Ok(cached_size == disk.size_bytes),
        },
        // Preserve pure-read cache contract when the audio file is absent on disk.
        None => Ok(true),
    }
}

fn ensure_audio_unchanged(path: &Path, expected: &AudioFileStamp) -> Result<()> {
    match stat_audio_file(path)? {
        Some(current) if current == *expected => Ok(()),
        _ => Err(corrupt_recording_cache(
            "recording audio file changed during transcription",
        )),
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct RecordingTranscriptCache {
    version: u8,
    path: String,
    size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_stamp: Option<AudioFileStamp>,
    source: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_ms: Option<u64>,
    segments: Vec<Segment>,
}

#[derive(Default, Debug, Serialize, Deserialize)]
struct RecordingPartial {
    version: u8,
    path: String,
    size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_stamp: Option<AudioFileStamp>,
    source: String,
    windows: BTreeSet<u64>,
    end_ms: Option<u64>,
    segments: Vec<Segment>,
}

struct RecordingPartialLock(fs::File);
impl Drop for RecordingPartialLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

pub(crate) fn recording_cache_path(config: &Config, id: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let key = format!("{:x}", Sha256::digest(id.as_bytes()));
    config
        .data_dir
        .join("recordings/transcripts")
        .join(format!("{key}.json"))
}

pub(crate) fn recording_partial_path(config: &Config, id: &str) -> PathBuf {
    recording_cache_path(config, id).with_extension("partial.json")
}

pub(crate) fn remove_recording_cache_files(config: &Config, id: &str) {
    let path = recording_cache_path(config, id);
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(path.with_extension("lock"));
    let _ = fs::remove_file(path.with_extension("partial.json"));
    let _ = fs::remove_file(path.with_extension("partial.lock"));
}

fn try_lock_recording_partial(config: &Config, id: &str) -> Result<RecordingPartialLock> {
    let lock_path = recording_cache_path(config, id).with_extension("partial.lock");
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
            anyhow::Error::new(DomainError::new(ErrorCode::SubtitleBusy))
        } else {
            anyhow::Error::new(err)
        }
    })?;
    Ok(RecordingPartialLock(file))
}

fn corrupt_recording_cache(detail: impl Into<String>) -> anyhow::Error {
    DomainError::new(ErrorCode::SubtitleFailed)
        .with("detail", detail.into())
        .into()
}

fn validate_recording_segments(segments: &mut [Segment]) -> Result<()> {
    if segments.len() > MAX_SEGMENTS {
        return Err(corrupt_recording_cache(
            "too many recording transcript segments",
        ));
    }
    for s in segments.iter_mut() {
        if s.end_ms <= s.start_ms {
            return Err(corrupt_recording_cache(
                "invalid recording transcript segment timestamps",
            ));
        }
        s.epoch = 0;
        s.text = crate::clean_text(&s.text);
        if s.text.trim().is_empty() {
            return Err(corrupt_recording_cache(
                "empty recording transcript segment text",
            ));
        }
    }
    segments.sort_by_key(|s| (s.start_ms, s.end_ms));
    Ok(())
}

fn validate_partial_segment_windows(
    windows: &BTreeSet<u64>,
    end_ms: Option<u64>,
    segments: &[Segment],
) -> Result<()> {
    if let Some(end) = end_ms {
        for &win in windows {
            if win.saturating_mul(WINDOW) >= end {
                return Err(corrupt_recording_cache(
                    "recording partial window starts at or past confirmed end_ms",
                ));
            }
        }
    }
    for s in segments {
        let win = s.start_ms / WINDOW;
        let win_end = win.saturating_add(1).saturating_mul(WINDOW);
        if !windows.contains(&win) || s.end_ms > win_end {
            return Err(corrupt_recording_cache(
                "recording partial segment lies outside covered windows",
            ));
        }
        if let Some(end) = end_ms
            && s.end_ms > end
        {
            return Err(corrupt_recording_cache(
                "recording partial segment extends past confirmed end_ms",
            ));
        }
    }
    Ok(())
}

fn read_bounded_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let mut data = Vec::new();
    file.take(CACHE_LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > CACHE_LIMIT {
        return Err(corrupt_recording_cache("transcript cache too large"));
    }
    Ok(Some(data))
}

pub(crate) fn load_recording_cache(
    config: &Config,
    record: &Recording,
) -> Result<Option<TranscriptInput>> {
    let path = recording_cache_path(config, &record.id);
    let Some(data) = read_bounded_optional(&path)? else {
        return Ok(None);
    };
    let mut cache: RecordingTranscriptCache = serde_json::from_slice(&data).map_err(|err| {
        corrupt_recording_cache(format!("corrupt recording transcript cache: {err}"))
    })?;
    if cache.version != 1 {
        return Err(corrupt_recording_cache(format!(
            "unsupported recording transcript cache version {}",
            cache.version
        )));
    }
    if cache.path != record.path
        || cache.size_bytes != record.size_bytes
        || !cache_matches_disk(record, cache.size_bytes, cache.file_stamp.as_ref())?
    {
        return Ok(None);
    }
    validate_recording_segments(&mut cache.segments)?;
    let end_ms = cache
        .end_ms
        .or(record.media_duration_ms)
        .or_else(|| cache.segments.last().map(|s| s.end_ms));
    let covered_ranges_ms = end_ms.map(|end| vec![[0, end]]).unwrap_or_default();
    let source = match cache.source.as_str() {
        "import" => "import",
        "local-asr" => "local-asr",
        _ => "local-asr",
    };
    let language = cache
        .language
        .filter(|l| !l.trim().is_empty() && !l.eq_ignore_ascii_case("auto"))
        .or_else(|| parse_asr_language(&cache.source));
    let source_revision = if source == "import" {
        Some(crate::translate::cache::sha256_hex(&data))
    } else {
        None
    };
    Ok(Some(TranscriptInput {
        source,
        language,
        source_revision,
        coverage: "complete",
        covered_ranges_ms,
        end_ms,
        segments: cache.segments,
    }))
}

fn read_recording_partial(
    config: &Config,
    record: &Recording,
    expected_source: Option<&str>,
) -> Result<Option<RecordingPartial>> {
    // Lock-free atomic snapshot read: writers only replace via atomic rename or
    // append newline-terminated records, and torn trailing lines are ignored.
    let path = recording_partial_path(config, &record.id);
    let Some(data) = read_bounded_optional(&path)? else {
        return Ok(None);
    };
    let mut values = serde_json::Deserializer::from_slice(&data).into_iter::<RecordingPartial>();
    let mut partial = values
        .next()
        .transpose()
        .map_err(|err| corrupt_recording_cache(format!("corrupt recording partial cache: {err}")))?
        .ok_or_else(|| corrupt_recording_cache("empty recording partial cache"))?;
    if partial.version != 2 {
        return Err(corrupt_recording_cache(format!(
            "unsupported recording partial cache version {}",
            partial.version
        )));
    }
    if partial.path != record.path
        || partial.size_bytes != record.size_bytes
        || !cache_matches_disk(record, partial.size_bytes, partial.file_stamp.as_ref())?
    {
        return Ok(None);
    }
    // On the write path, discard partials written by an older ASR algorithm or
    // different model/language BEFORE journal validation so `--transcribe` can
    // cleanly replace polluted pre-v2 partials while pure reads and current-version
    // partials keep strict corruption reporting.
    if expected_source.is_some_and(|expected| partial.source != expected) {
        return Ok(None);
    }
    let tail = &data[values.byte_offset()..];
    for line in tail.split_inclusive(|b| *b == b'\n') {
        if !line.ends_with(b"\n") || line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let (index, end, cues): (u64, Option<u64>, Vec<Segment>) = serde_json::from_slice(line)
            .map_err(|err| {
                corrupt_recording_cache(format!("corrupt recording partial journal: {err}"))
            })?;
        if !partial.windows.insert(index) {
            return Err(corrupt_recording_cache(
                "duplicate window index in recording partial journal",
            ));
        }
        let win_start = index.saturating_mul(WINDOW);
        let win_end = index.saturating_add(1).saturating_mul(WINDOW);
        for cue in &cues {
            if cue.start_ms < win_start || cue.end_ms > win_end {
                return Err(corrupt_recording_cache(
                    "recording partial journal segment outside its window",
                ));
            }
        }
        partial.end_ms = end;
        partial.segments.extend(cues);
    }
    if partial.windows.len() > MAX_SEGMENTS || partial.windows.iter().any(|i| *i > MAX_WINDOW_INDEX)
    {
        return Err(corrupt_recording_cache(
            "invalid window set in recording partial cache",
        ));
    }
    validate_recording_segments(&mut partial.segments)?;
    validate_partial_segment_windows(&partial.windows, partial.end_ms, &partial.segments)?;
    Ok(Some(partial))
}

fn load_recording_partial(config: &Config, record: &Recording) -> Result<Option<TranscriptInput>> {
    let Some(partial) = read_recording_partial(config, record, None)? else {
        return Ok(None);
    };
    // Only use confirmed EOF (`partial.end_ms`), never an unverified DB estimate
    // (`record.media_duration_ms`): estimated durations (e.g. ADTS) must neither
    // truncate actually processed windows nor turn uncovered open intervals into
    // false `no_speech`.
    let end_ms = partial.end_ms;
    let covered_ranges_ms = window_ranges_ms(&partial.windows, end_ms);
    Ok(Some(TranscriptInput {
        source: "local-asr",
        language: parse_asr_language(&partial.source),
        source_revision: None,
        coverage: "partial",
        covered_ranges_ms,
        end_ms,
        segments: partial.segments,
    }))
}

pub(crate) fn load_recording_transcript(
    config: &Config,
    record: &Recording,
) -> Result<Option<TranscriptInput>> {
    load_recording_transcript_with(
        || load_recording_cache(config, record),
        || load_recording_partial(config, record),
    )
}

/// Bounded lock-free read across promotion: writers always atomically publish
/// the complete cache BEFORE deleting `.partial.json`, so checking
/// `complete -> partial -> complete` never returns a false `missing` when a
/// concurrent promotion completes between the first two steps, while never
/// masking corrupt-cache or I/O errors.
fn load_recording_transcript_with(
    mut read_complete: impl FnMut() -> Result<Option<TranscriptInput>>,
    mut read_partial: impl FnMut() -> Result<Option<TranscriptInput>>,
) -> Result<Option<TranscriptInput>> {
    if let Some(complete) = read_complete()? {
        return Ok(Some(complete));
    }
    if let Some(partial) = read_partial()? {
        return Ok(Some(partial));
    }
    read_complete()
}

fn save_recording_partial(config: &Config, id: &str, partial: &RecordingPartial) -> Result<()> {
    let path = recording_partial_path(config, id);
    let mut data = serde_json::to_vec(partial)?;
    data.push(b'\n');
    if data.len() as u64 > CACHE_LIMIT {
        return Err(corrupt_recording_cache("recording partial cache too large"));
    }
    fs::create_dir_all(path.parent().unwrap())?;
    crate::files::write_atomic(&path, &data, None)
}

fn save_recording_window(
    config: &Config,
    id: &str,
    partial: &mut RecordingPartial,
    index: u64,
    cues: Vec<Segment>,
) -> Result<()> {
    let mut record = serde_json::to_vec(&(index, partial.end_ms, &cues))?;
    record.push(b'\n');
    merge_segments(&mut partial.segments, cues);
    partial.windows.insert(index);
    let path = recording_partial_path(config, id);
    let mut file = fs::OpenOptions::new().append(true).open(&path)?;
    if file.metadata()?.len() + record.len() as u64 > CACHE_LIMIT {
        return save_recording_partial(config, id, partial);
    }
    file.write_all(&record)?;
    file.sync_data()?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn save_recording_cache(
    config: &Config,
    record: &Recording,
    source: &str,
    language: Option<String>,
    segments: Vec<Segment>,
) -> Result<()> {
    let file_stamp = stat_audio_file(Path::new(&record.path))?;
    save_recording_cache_with_end(config, record, source, language, None, file_stamp, segments)
}

fn save_recording_cache_with_end(
    config: &Config,
    record: &Recording,
    source: &str,
    language: Option<String>,
    end_ms: Option<u64>,
    file_stamp: Option<AudioFileStamp>,
    mut segments: Vec<Segment>,
) -> Result<()> {
    validate_recording_segments(&mut segments)?;
    let path = recording_cache_path(config, &record.id);
    fs::create_dir_all(path.parent().unwrap())?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock_exclusive()?;
    let data = serde_json::to_vec(&RecordingTranscriptCache {
        version: 1,
        path: record.path.clone(),
        size_bytes: record.size_bytes,
        file_stamp,
        source: source.into(),
        language: language.filter(|l| !l.trim().is_empty() && !l.eq_ignore_ascii_case("auto")),
        end_ms: end_ms.or(record.media_duration_ms),
        segments,
    })?;
    if data.len() as u64 > CACHE_LIMIT {
        return Err(corrupt_recording_cache("transcript cache too large"));
    }
    crate::files::write_atomic(&path, &data, None)
}

pub(crate) fn transcribe_recording_range(
    config: &Config,
    store: &crate::store::Store,
    id: &str,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    stop: &Arc<AtomicBool>,
) -> Result<(Recording, bool)> {
    transcribe_recording_range_with(
        config,
        store,
        id,
        from_ms,
        to_ms,
        stop,
        |cfg, rec_path, s| {
            let probe = crate::recorder::probe(cfg, rec_path, s)?;
            if probe["streams"][0]["codec_name"].as_str().is_none() {
                bail!(DomainError::new(ErrorCode::NoAudio));
            }
            Ok(())
        },
        decode_chunk_with_preroll,
        ChunkRecognizer::start_with_inference,
        |recognizer, audio, s, emit| recognizer.recognize(audio, s, emit),
    )
}

#[allow(clippy::too_many_arguments)]
fn transcribe_recording_range_with<R>(
    config: &Config,
    store: &crate::store::Store,
    id: &str,
    from_ms: Option<u64>,
    to_ms: Option<u64>,
    stop: &Arc<AtomicBool>,
    probe_audio: impl FnOnce(&Config, &str, &Arc<AtomicBool>) -> Result<()>,
    mut decode_window: impl FnMut(
        &Config,
        &str,
        u64,
        u64,
        u64,
        &Arc<AtomicBool>,
    ) -> Result<Option<DecodedChunk>>,
    mut start_recognizer: impl FnMut(&Config, InferenceLock, &Arc<AtomicBool>) -> Result<R>,
    mut recognize_window: impl FnMut(
        &mut R,
        &DecodedChunk,
        &AtomicBool,
        &mut dyn FnMut(Segment) -> Result<()>,
    ) -> Result<()>,
) -> Result<(Recording, bool)> {
    crate::error::check_cancelled(stop)?;
    if let (Some(from), Some(to)) = (from_ms, to_ms)
        && from >= to
    {
        bail!(DomainError::new(ErrorCode::InvalidTimeRange));
    }
    let _rec_lock = crate::recorder::RecordingLock::try_acquire_shared(&config.runtime_dir, id)?
        .ok_or_else(|| DomainError::new(ErrorCode::RecordingInUse))?;
    let record = store.recording(id)?;
    if matches!(record.status.as_str(), "recording" | "finalizing") || record.recovery_pending {
        bail!(DomainError::new(ErrorCode::RecordingInUse));
    }
    if !matches!(record.status.as_str(), "complete" | "interrupted") {
        bail!(
            DomainError::new(ErrorCode::RecordingNotTranscribable)
                .with("id", &record.id)
                .with("status", &record.status)
        );
    }
    let audio_path = Path::new(&record.path);
    let Some(initial_stamp) = stat_audio_file(audio_path)?.filter(|s| s.size_bytes > 0) else {
        bail!(
            DomainError::new(ErrorCode::RecordingNotTranscribable)
                .with("id", &record.id)
                .with("status", "missing_audio")
        );
    };
    if record.size_bytes == 0 {
        bail!(
            DomainError::new(ErrorCode::RecordingNotTranscribable)
                .with("id", &record.id)
                .with("status", "missing_audio")
        );
    }
    if load_recording_cache(config, &record)?.is_some() {
        return Ok((record, false));
    }

    let _partial_lock = try_lock_recording_partial(config, &record.id)?;
    // Re-check complete cache under the writer lock in case another job just promoted it.
    if load_recording_cache(config, &record)?.is_some() {
        return Ok((record, false));
    }

    let source_key = asr_source_key(config);
    let mut partial =
        read_recording_partial(config, &record, Some(&source_key))?.unwrap_or_else(|| {
            RecordingPartial {
                version: 2,
                path: record.path.clone(),
                size_bytes: record.size_bytes,
                file_stamp: Some(initial_stamp.clone()),
                source: source_key.clone(),
                ..Default::default()
            }
        });

    let start_win = (from_ms.unwrap_or(0) / WINDOW).min(MAX_WINDOW_INDEX);
    let end_win = to_ms.map(|t| t.div_ceil(WINDOW).min(MAX_WINDOW_INDEX + 1));
    if next_window_in_range(&partial.windows, partial.end_ms, start_win, end_win).is_none() {
        let past_eof = partial
            .end_ms
            .is_some_and(|end| from_ms.unwrap_or(0) >= end);
        if windows_complete(&partial.windows, partial.end_ms) {
            ensure_audio_unchanged(audio_path, &initial_stamp)?;
            save_recording_cache_with_end(
                config,
                &record,
                "local-asr",
                Some(config.settings.subtitles.language.clone()),
                partial.end_ms,
                Some(initial_stamp),
                partial.segments.clone(),
            )?;
            let _ = fs::remove_file(recording_partial_path(config, &record.id));
        }
        return Ok((record, past_eof));
    }

    // Acquire global inference concurrency lock ONLY when real decoding/ASR work is needed.
    let mut inference = Some(crate::speech::acquire_inference(config)?);
    probe_audio(config, &record.path, stop)?;
    ensure_audio_unchanged(audio_path, &initial_stamp)?;

    let mut recognizer: Option<R> = None;
    let mut partial_initialized = false;
    let mut end_updated = false;
    let mut confirmed_past_eof = false;
    let mut cursor = start_win;

    while let Some(index) = next_window_in_range(&partial.windows, partial.end_ms, cursor, end_win)
    {
        crate::error::check_cancelled(stop)?;
        ensure_audio_unchanged(audio_path, &initial_stamp)?;
        if partial.windows.len() >= MAX_SEGMENTS {
            return Err(corrupt_recording_cache(
                "recording exceeds maximum partial window count",
            ));
        }
        let origin = index * WINDOW;
        let start = origin.saturating_sub(CONTEXT);
        let length = origin - start + WINDOW + CONTEXT;

        let Some(verified) = decode_verified_window(
            start,
            length,
            || known_media_floor_ms(&partial.windows, &partial.segments, partial.end_ms),
            |s, len, preroll| decode_window(config, &record.path, s, len, preroll, stop),
        )?
        else {
            // Nonzero seek cleanly reached EOF with zero bytes; remaining windows are past EOF.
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
        )? {
            end_updated = true;
        }
        let req_from = from_ms.unwrap_or(0);
        if chunk_end <= origin
            || (index == start_win && verified.confirmed_end_ms.is_some_and(|end| end <= req_from))
        {
            // Audio ended before this window (or before the user's `--from`
            // within the first window); never start ASR for out-of-range audio.
            if index == start_win {
                confirmed_past_eof = true;
            }
            break;
        }

        if recognizer.is_none() {
            let inf = inference
                .take()
                .expect("inference lock held until recognizer starts");
            recognizer = Some(start_recognizer(config, inf, stop)?);
        }
        if !partial_initialized {
            partial.version = 2;
            partial.file_stamp = Some(initial_stamp.clone());
            // Remove any stale complete cache for an earlier on-disk version under its lock.
            let stale_complete = recording_cache_path(config, &record.id);
            if stale_complete.exists()
                && let Ok(lock) = fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(stale_complete.with_extension("lock"))
                && lock.lock_exclusive().is_ok()
                && load_recording_cache(config, &record)?.is_none()
            {
                let _ = fs::remove_file(&stale_complete);
            }
            save_recording_partial(config, &record.id, &partial)?;
            partial_initialized = true;
        }

        let mut received = Vec::new();
        let confirmed_limit = partial.end_ms;
        let mut collect = |mut segment: Segment| -> Result<()> {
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
                validate_recording_segments(std::slice::from_mut(&mut segment))?;
                if partial.segments.len() + received.len() >= MAX_SEGMENTS {
                    return Err(corrupt_recording_cache(
                        "recording exceeds maximum transcript segment count",
                    ));
                }
                received.push(segment);
            }
            Ok(())
        };
        recognize_window(recognizer.as_mut().unwrap(), &audio, stop, &mut collect)?;
        crate::error::check_cancelled(stop)?;
        ensure_audio_unchanged(audio_path, &initial_stamp)?;
        save_recording_window(config, &record.id, &mut partial, index, received)?;
        end_updated = false;
        cursor = index.saturating_add(1);
    }

    if windows_complete(&partial.windows, partial.end_ms) {
        ensure_audio_unchanged(audio_path, &initial_stamp)?;
        save_recording_cache_with_end(
            config,
            &record,
            "local-asr",
            Some(config.settings.subtitles.language.clone()),
            partial.end_ms,
            Some(initial_stamp),
            partial.segments.clone(),
        )?;
        let _ = fs::remove_file(recording_partial_path(config, &record.id));
    } else if end_updated && !partial.windows.is_empty() {
        ensure_audio_unchanged(audio_path, &initial_stamp)?;
        save_recording_partial(config, &record.id, &partial)?;
    }

    Ok((record, confirmed_past_eof))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start_ms: u64, end_ms: u64, text: &str) -> Segment {
        Segment {
            epoch: 0,
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    #[test]
    fn distinguishes_missing_silence_uncovered_and_feed_gaps() {
        let missing =
            build_page("ep".into(), "episode", None, &TranscriptQuery::default()).unwrap();
        assert_eq!(missing.coverage, "none");
        assert_eq!(missing.status, "missing");
        assert!(missing.source.is_none());

        // Feed transcript with no cue in [5000, 10000) must NOT claim silence.
        let feed = build_page(
            "ep".into(),
            "episode",
            Some(TranscriptInput {
                source: "feed",
                language: Some("en".into()),
                source_revision: None,
                coverage: "complete",
                covered_ranges_ms: vec![[0, 20_000]],
                end_ms: Some(20_000),
                segments: vec![seg(0, 2_000, "Intro")],
            }),
            &TranscriptQuery {
                from: Some(5_000),
                to: Some(10_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(feed.status, "ok");
        assert!(feed.items.is_empty());

        // Local ASR with covered window and 0 segments reports no_speech.
        let silent = build_page(
            "ep".into(),
            "episode",
            Some(TranscriptInput {
                source: "local-asr",
                language: None,
                source_revision: None,
                coverage: "partial",
                covered_ranges_ms: vec![[0, 30_000]],
                end_ms: Some(60_000),
                segments: vec![],
            }),
            &TranscriptQuery {
                from: Some(5_000),
                to: Some(15_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(silent.status, "no_speech");

        // Local ASR with uncovered window reports uncovered.
        let uncovered = build_page(
            "ep".into(),
            "episode",
            Some(TranscriptInput {
                source: "local-asr",
                language: None,
                source_revision: None,
                coverage: "partial",
                covered_ranges_ms: vec![[0, 15_000]],
                end_ms: Some(60_000),
                segments: vec![],
            }),
            &TranscriptQuery {
                from: Some(20_000),
                to: Some(30_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(uncovered.status, "uncovered");
    }

    #[test]
    fn paginates_windows_and_formats_text_srt_and_vtt() {
        let page = build_page(
            "rec".into(),
            "recording",
            Some(TranscriptInput {
                source: "local-asr",
                language: Some("zh".into()),
                source_revision: None,
                coverage: "complete",
                covered_ranges_ms: vec![[0, 10_000]],
                end_ms: Some(10_000),
                segments: vec![
                    seg(0, 1_000, "First"),
                    seg(2_000, 3_500, "Second"),
                    seg(4_000, 5_000, "Third"),
                ],
            }),
            &TranscriptQuery {
                from: Some(1_500),
                to: Some(6_000),
                offset: 0,
                limit: 1,
                format: TranscriptFormat::Text,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.items.len(), 1);
        assert!(page.has_more);
        assert_eq!(page.items[0].text, "Second");
        assert_eq!(
            format_page(&page, TranscriptFormat::Text),
            "[00:00:02] Second"
        );
        assert_eq!(
            format_page(&page, TranscriptFormat::Srt),
            "1\n00:00:02,000 --> 00:00:03,500\nSecond"
        );
        assert_eq!(
            format_page(&page, TranscriptFormat::Vtt),
            "WEBVTT\n\n00:00:02.000 --> 00:00:03.500\nSecond"
        );

        let bad = TranscriptQuery {
            from: Some(5_000),
            to: Some(5_000),
            ..Default::default()
        };
        assert_eq!(
            bad.validate()
                .unwrap_err()
                .downcast_ref::<DomainError>()
                .unwrap()
                .code,
            ErrorCode::InvalidTimeRange
        );
    }

    #[test]
    fn recording_transcript_cache_roundtrips_and_cleans_up_on_delete() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = crate::store::Store::open(&config.data_dir.join("radio.db")).unwrap();
        let audio = dir.path().join("clip.mp3");
        fs::write(&audio, b"fake-audio-bytes").unwrap();
        let rec = Recording {
            id: "rec-cache-1".into(),
            stationuuid: "st-1".into(),
            station_name: "Radio".into(),
            track: None,
            source_url_resolved: "https://example.test/live".into(),
            started_at: "2026-12-18T09:00:00+00:00".into(),
            stopped_at: Some("2026-12-18T09:01:00+00:00".into()),
            media_duration_ms: Some(10_000),
            codec: "mp3".into(),
            container: "mp3".into(),
            path: audio.to_string_lossy().into(),
            final_path: None,
            size_bytes: 16,
            status: "complete".into(),
            error: None,
            reconnects: 0,
            recovery_pending: false,
            requested_duration_ms: None,
            requested_until: None,
        };
        store.save_recording(&rec).unwrap();
        save_recording_cache(
            &config,
            &rec,
            "local-asr",
            Some("zh".into()),
            vec![seg(1_000, 2_500, "新闻播报")],
        )
        .unwrap();
        let cache_file = recording_cache_path(&config, &rec.id);
        assert!(cache_file.exists());
        let loaded = load_recording_cache(&config, &rec).unwrap().unwrap();
        assert_eq!(loaded.source, "local-asr");
        assert_eq!(loaded.language.as_deref(), Some("zh"));
        assert_eq!(loaded.segments[0].text, "新闻播报");

        crate::service::delete_recording_with_config(&config, &store, &rec.id, false).unwrap();
        assert!(!cache_file.exists());
    }

    #[test]
    fn handles_open_intervals_past_eof_bounds_and_corrupt_recording_cache() {
        // Open lower bound: --to 10s on covered [0, 30s] reports no_speech (not uncovered).
        let open_from = build_page(
            "ep".into(),
            "episode",
            Some(TranscriptInput {
                source: "local-asr",
                language: None,
                source_revision: None,
                coverage: "partial",
                covered_ranges_ms: vec![[0, 30_000]],
                end_ms: Some(60_000),
                segments: vec![],
            }),
            &TranscriptQuery {
                from: None,
                to: Some(10_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(open_from.status, "no_speech");

        // Open upper bound: --from 15s on covered [15s, 30s] with end_ms=30s reports no_speech.
        let open_to = build_page(
            "ep".into(),
            "episode",
            Some(TranscriptInput {
                source: "local-asr",
                language: None,
                source_revision: None,
                coverage: "partial",
                covered_ranges_ms: vec![[15_000, 30_000]],
                end_ms: Some(30_000),
                segments: vec![],
            }),
            &TranscriptQuery {
                from: Some(15_000),
                to: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(open_to.status, "no_speech");

        // Past-EOF window must report uncovered (NEVER no_speech), even on complete transcripts.
        for coverage in ["partial", "complete"] {
            let past_eof = build_page(
                "ep".into(),
                "episode",
                Some(TranscriptInput {
                    source: "local-asr",
                    language: None,
                    source_revision: None,
                    coverage,
                    covered_ranges_ms: vec![[0, 30_000]],
                    end_ms: Some(30_000),
                    segments: vec![],
                }),
                &TranscriptQuery {
                    from: Some(35_000),
                    to: Some(45_000),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(past_eof.status, "uncovered", "coverage={coverage}");
        }

        // Corrupt recording transcript cache surfaces an explicit error instead of missing.
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let rec = Recording {
            id: "rec-corrupt".into(),
            stationuuid: "st-1".into(),
            station_name: "Radio".into(),
            track: None,
            source_url_resolved: "https://example.test/live".into(),
            started_at: "2026-12-18T09:00:00+00:00".into(),
            stopped_at: Some("2026-12-18T09:01:00+00:00".into()),
            media_duration_ms: Some(10_000),
            codec: "mp3".into(),
            container: "mp3".into(),
            path: dir.path().join("clip.mp3").to_string_lossy().into(),
            final_path: None,
            size_bytes: 100,
            status: "complete".into(),
            error: None,
            reconnects: 0,
            recovery_pending: false,
            requested_duration_ms: None,
            requested_until: None,
        };
        let cache_path = recording_cache_path(&config, &rec.id);
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(&cache_path, b"{corrupt json").unwrap();
        let err = load_recording_cache(&config, &rec).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );
    }

    fn make_recording(
        id: &str,
        path: &Path,
        size_bytes: u64,
        duration_ms: Option<u64>,
    ) -> Recording {
        Recording {
            id: id.into(),
            stationuuid: "st-1".into(),
            station_name: "News".into(),
            track: None,
            source_url_resolved: "https://example.test/live".into(),
            started_at: "2026-12-18T09:00:00+00:00".into(),
            stopped_at: Some("2026-12-18T09:30:00+00:00".into()),
            media_duration_ms: duration_ms,
            codec: "mp3".into(),
            container: "mp3".into(),
            path: path.to_string_lossy().into(),
            final_path: None,
            size_bytes,
            status: "complete".into(),
            error: None,
            reconnects: 0,
            recovery_pending: false,
            requested_duration_ms: None,
            requested_until: None,
        }
    }

    fn simulate_decode(
        dir: &Path,
        total_ms: u64,
        decoded_windows: &std::cell::RefCell<Vec<(u64, u64)>>,
        start_ms: u64,
        length_ms: u64,
    ) -> Result<Option<DecodedChunk>> {
        decoded_windows.borrow_mut().push((start_ms, length_ms));
        if start_ms >= total_ms {
            return Ok(None);
        }
        let actual = (total_ms - start_ms).min(length_ms);
        Ok(Some(DecodedChunk::for_test(
            dir.join(format!("sim-{start_ms}.pcm")),
            start_ms,
            actual,
        )))
    }

    #[test]
    fn recording_windowed_asr_reuses_overlap_and_skips_covered_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = crate::store::Store::open(&config.data_dir.join("radio.db")).unwrap();
        let audio = dir.path().join("long-show.mp3");
        fs::write(&audio, b"simulated-30m-recording").unwrap();
        // 30-minute recording (1_800_000 ms = 120 windows of 15s).
        let total_ms = 30 * 60 * 1_000;
        let rec = make_recording("rec-30m", &audio, 23, Some(total_ms));
        store.save_recording(&rec).unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        // 1) Transcribe 0–15 min -> windows 0..60 ONLY.
        let decoded = std::cell::RefCell::new(Vec::new());
        let recognized = std::cell::RefCell::new(Vec::new());
        let starts = std::cell::Cell::new(0usize);
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(0),
            Some(15 * 60 * 1_000),
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), total_ms, &decoded, s, len),
            |_, inf, _| {
                starts.set(starts.get() + 1);
                Ok(inf)
            },
            |_, chunk, _, emit| {
                recognized
                    .borrow_mut()
                    .push((chunk.start_ms, chunk.duration_ms));
                let win_idx = if chunk.start_ms == 0 {
                    0
                } else {
                    (chunk.start_ms + CONTEXT) / WINDOW
                };
                let origin = win_idx * WINDOW;
                // Emit both an in-window cue AND a boundary context cue belonging to the previous window.
                emit(seg(origin + 500, origin + 2_000, &format!("win-{win_idx}")))?;
                if win_idx > 0 {
                    emit(seg(origin - 800, origin - 200, "context-prev"))?;
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(starts.get(), 1, "warm recognizer started once");
        assert_eq!(decoded.borrow().len(), 60);
        assert_eq!(recognized.borrow().len(), 60);
        assert!(recording_partial_path(&config, &rec.id).exists());
        assert!(!recording_cache_path(&config, &rec.id).exists());

        // 2) Transcribe 10–20 min -> MUST only process 15–20 min (windows 60..80), zero overlap re-runs!
        decoded.borrow_mut().clear();
        recognized.borrow_mut().clear();
        starts.set(0);
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(10 * 60 * 1_000),
            Some(20 * 60 * 1_000),
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), total_ms, &decoded, s, len),
            |_, inf, _| {
                starts.set(starts.get() + 1);
                Ok(inf)
            },
            |_, chunk, _, emit| {
                recognized
                    .borrow_mut()
                    .push((chunk.start_ms, chunk.duration_ms));
                let win_idx = (chunk.start_ms + CONTEXT) / WINDOW;
                let origin = win_idx * WINDOW;
                emit(seg(origin + 500, origin + 2_000, &format!("win-{win_idx}")))?;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(starts.get(), 1);
        assert_eq!(decoded.borrow().len(), 20, "only 15–20 min (20 windows)");
        assert_eq!(decoded.borrow()[0].0, 15 * 60 * 1_000 - CONTEXT);
        assert_eq!(decoded.borrow()[19].0, (19 * 60 + 45) * 1_000 - CONTEXT);

        // 3) Repeat query on already-covered 10–14 min -> ZERO decode, ZERO inference, works even while InferenceLock is held!
        let _busy_inf = crate::speech::acquire_inference(&config).unwrap();
        decoded.borrow_mut().clear();
        starts.set(0);
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(10 * 60 * 1_000),
            Some(14 * 60 * 1_000),
            &stop,
            |_, _, _| panic!("probe must not run on cache hit"),
            |_, _, _, _, _, _| panic!("decode must not run on cache hit"),
            |_, _, _| -> Result<InferenceLock> { panic!("recognizer must not start on cache hit") },
            |_, _, _, _| panic!("recognize must not run on cache hit"),
        )
        .unwrap();
        assert_eq!(starts.get(), 0);
        drop(_busy_inf);

        // Verify no duplicate cues and exact absolute timestamps in [14:30, 15:30).
        let loaded = load_recording_transcript(&config, &rec).unwrap();
        let page = build_page(
            rec.id.clone(),
            "recording",
            loaded,
            &TranscriptQuery {
                from: Some((14 * 60 + 30) * 1_000),
                to: Some((15 * 60 + 30) * 1_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page.coverage, "partial");
        assert_eq!(page.status, "ok");
        assert_eq!(page.covered_ranges_ms, vec![[0, 20 * 60 * 1_000]]);
        let labels: Vec<&str> = page.items.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(labels, vec!["win-58", "win-59", "win-60", "win-61"]);
        assert_eq!(page.items[0].start_ms, 58 * WINDOW + 500);
        assert_eq!(page.items[2].start_ms, 60 * WINDOW + 500);

        // Removing recording cleans up partial cache & lock files too.
        crate::service::delete_recording_with_config(&config, &store, &rec.id, true).unwrap();
        assert!(!recording_partial_path(&config, &rec.id).exists());
        assert!(
            !recording_cache_path(&config, &rec.id)
                .with_extension("partial.lock")
                .exists()
        );
    }

    #[test]
    fn recording_windowed_asr_handles_single_bounds_disjoint_silence_promotion_and_eof() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = crate::store::Store::open(&config.data_dir.join("radio.db")).unwrap();
        let audio = dir.path().join("60s.mp3");
        fs::write(&audio, b"simulated-60s").unwrap();
        let total_ms = 60_000; // 4 windows: 0, 1, 2, 3
        let rec = make_recording("rec-60s", &audio, 13, Some(total_ms));
        store.save_recording(&rec).unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        // 1) Upper bound only (--to 15s) -> window 0 only (silent!).
        let seen = std::cell::RefCell::new(Vec::new());
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            None,
            Some(15_000),
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), total_ms, &seen, s, len),
            |_, inf, _| Ok(inf),
            |_, _, _, _| Ok(()), // silent window 0
        )
        .unwrap();
        assert_eq!(seen.borrow().len(), 1);
        assert_eq!(seen.borrow()[0], (0, WINDOW + CONTEXT));

        // Silent covered window reports no_speech; uncovered window 1 reports uncovered.
        let p0 = build_page(
            rec.id.clone(),
            "recording",
            load_recording_transcript(&config, &rec).unwrap(),
            &TranscriptQuery {
                from: Some(0),
                to: Some(15_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(p0.coverage, "partial");
        assert_eq!(p0.status, "no_speech");
        let p1 = build_page(
            rec.id.clone(),
            "recording",
            load_recording_transcript(&config, &rec).unwrap(),
            &TranscriptQuery {
                from: Some(15_000),
                to: Some(30_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(p1.coverage, "partial");
        assert_eq!(p1.status, "uncovered");

        // 2) Lower bound only (--from 30s) -> disjoint windows 2 and 3 to EOF!
        seen.borrow_mut().clear();
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(30_000),
            None,
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), total_ms, &seen, s, len),
            |_, inf, _| Ok(inf),
            |_, chunk, _, emit| {
                let idx = (chunk.start_ms + CONTEXT) / WINDOW;
                emit(seg(
                    idx * WINDOW + 1_000,
                    idx * WINDOW + 2_000,
                    &format!("w{idx}"),
                ))
            },
        )
        .unwrap();
        assert_eq!(
            *seen.borrow(),
            vec![(29_000, 17_000), (44_000, 17_000), (60_000, 1_000)],
            "windows 2 and 3 plus one bounded EOF probe"
        );
        let disjoint = build_page(
            rec.id.clone(),
            "recording",
            load_recording_transcript(&config, &rec).unwrap(),
            &TranscriptQuery::default(),
        )
        .unwrap();
        assert_eq!(disjoint.coverage, "partial");
        assert_eq!(
            disjoint.covered_ranges_ms,
            vec![[0, 15_000], [30_000, 60_000]]
        );

        // 3) Past-EOF request (--from 90s --to 105s) does ZERO work and reports uncovered.
        let past_eof_starts = std::cell::Cell::new(0usize);
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(90_000),
            Some(105_000),
            &stop,
            |_, _, _| panic!("known EOF must skip probe"),
            |_, _, _, _, _, _| panic!("known EOF must skip decode"),
            |_, _, _| -> Result<InferenceLock> {
                past_eof_starts.set(past_eof_starts.get() + 1);
                panic!("known EOF must not start recognizer")
            },
            |_, _, _, _| panic!("known EOF must not recognize"),
        )
        .unwrap();
        assert_eq!(past_eof_starts.get(), 0);
        let past = build_page(
            rec.id.clone(),
            "recording",
            load_recording_transcript(&config, &rec).unwrap(),
            &TranscriptQuery {
                from: Some(90_000),
                to: Some(105_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(past.coverage, "partial");
        assert_eq!(past.status, "uncovered");

        // 4) Unbounded call (from=None, to=None) fills ONLY missing window 1 and promotes to complete!
        seen.borrow_mut().clear();
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            None,
            None,
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), total_ms, &seen, s, len),
            |_, inf, _| Ok(inf),
            |_, chunk, _, emit| {
                let idx = (chunk.start_ms + CONTEXT) / WINDOW;
                emit(seg(
                    idx * WINDOW + 1_000,
                    idx * WINDOW + 2_000,
                    &format!("w{idx}"),
                ))
            },
        )
        .unwrap();
        assert_eq!(seen.borrow().len(), 1, "only missing window 1");
        assert_eq!(seen.borrow()[0].0, WINDOW - CONTEXT);
        assert!(recording_cache_path(&config, &rec.id).exists());
        assert!(!recording_partial_path(&config, &rec.id).exists());

        let full = build_page(
            rec.id.clone(),
            "recording",
            load_recording_transcript(&config, &rec).unwrap(),
            &TranscriptQuery::default(),
        )
        .unwrap();
        assert_eq!(full.coverage, "complete");
        assert_eq!(full.status, "ok");
        let labels: Vec<&str> = full.items.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(labels, vec!["w1", "w2", "w3"]);
    }

    #[test]
    fn recording_windowed_asr_resumes_after_cancel_isolates_config_and_handles_locks_and_corruption()
     {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        let store = crate::store::Store::open(&config.data_dir.join("radio.db")).unwrap();
        let audio = dir.path().join("45s.mp3");
        fs::write(&audio, b"simulated-45s").unwrap();
        let total_ms = 45_000; // 3 windows: 0, 1, 2
        let rec = make_recording("rec-45s", &audio, 13, Some(total_ms));
        store.save_recording(&rec).unwrap();

        // 1) Cancel after window 0 commits -> window 0 persisted, resume runs only 1 and 2.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_trigger = stop.clone();
        let decoded = std::cell::RefCell::new(Vec::new());
        let err = transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            None,
            None,
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), total_ms, &decoded, s, len),
            |_, inf, _| Ok(inf),
            |_, chunk, _, emit| {
                let idx = if chunk.start_ms == 0 {
                    0
                } else {
                    (chunk.start_ms + CONTEXT) / WINDOW
                };
                if idx == 1 {
                    stop_trigger.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                emit(seg(
                    idx * WINDOW + 500,
                    idx * WINDOW + 1_500,
                    &format!("c{idx}"),
                ))
            },
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::Cancelled
        );
        assert!(recording_partial_path(&config, &rec.id).exists());
        // Simulate a torn trailing line from a crash right after window 0.
        fs::OpenOptions::new()
            .append(true)
            .open(recording_partial_path(&config, &rec.id))
            .unwrap()
            .write_all(b"[1,null,[")
            .unwrap();

        // 2) Active writer lock returns subtitle_busy to competing writer while snapshot read works.
        let writer_lock = try_lock_recording_partial(&config, &rec.id).unwrap();
        let stop2 = Arc::new(AtomicBool::new(false));
        let busy = transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            None,
            None,
            &stop2,
            |_, _, _| panic!("must fail on partial lock before probe"),
            |_, _, _, _, _, _| panic!("must fail on partial lock before decode"),
            |_, _, _| -> Result<InferenceLock> { panic!("must fail before recognizer") },
            |_, _, _, _| panic!("must fail before recognize"),
        )
        .unwrap_err();
        assert_eq!(
            busy.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleBusy
        );
        let snap = load_recording_transcript(&config, &rec).unwrap().unwrap();
        assert_eq!(snap.coverage, "partial");
        assert_eq!(snap.segments.len(), 1);
        assert_eq!(snap.segments[0].text, "c0");
        drop(writer_lock);

        // 3) Changing language/model prevents merging old partial windows.
        config.settings.subtitles.language = "ja".into();
        decoded.borrow_mut().clear();
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(15_000),
            Some(30_000),
            &stop2,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), total_ms, &decoded, s, len),
            |_, inf, _| Ok(inf),
            |_, _, _, emit| emit(seg(16_000, 17_000, "ja-w1")),
        )
        .unwrap();
        let after_lang = load_recording_transcript(&config, &rec).unwrap().unwrap();
        assert_eq!(after_lang.coverage, "partial");
        assert_eq!(after_lang.language.as_deref(), Some("ja"));
        assert_eq!(after_lang.covered_ranges_ms, vec![[15_000, 30_000]]);
        assert_eq!(after_lang.segments.len(), 1);
        assert_eq!(after_lang.segments[0].text, "ja-w1");

        // 4) Shared RecordingLock (local playback) coexists with windowed ASR, while MediaLock does too!
        let _media_lock = crate::process::MediaLock::acquire(&config.runtime_dir).unwrap();
        let _play_lock =
            crate::recorder::RecordingLock::try_acquire_shared(&config.runtime_dir, &rec.id)
                .unwrap()
                .unwrap();
        decoded.borrow_mut().clear();
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(0),
            Some(15_000),
            &stop2,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), total_ms, &decoded, s, len),
            |_, inf, _| Ok(inf),
            |_, _, _, emit| emit(seg(1_000, 2_000, "ja-w0")),
        )
        .unwrap();
        assert_eq!(decoded.borrow().len(), 1);

        // 5) Changed media size invalidates partial cache without merging.
        let mut changed = rec.clone();
        changed.size_bytes = 999;
        assert!(
            load_recording_transcript(&config, &changed)
                .unwrap()
                .is_none()
        );

        // 6) Corrupt partial cache surfaces SubtitleFailed explicitly.
        fs::write(recording_partial_path(&config, &rec.id), b"{not-json").unwrap();
        let corrupt = load_recording_transcript(&config, &rec).unwrap_err();
        assert_eq!(
            corrupt.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );
    }

    #[test]
    fn recording_windowed_asr_real_ffmpeg_decode_and_legacy_v1_cache_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = crate::store::Store::open(&config.data_dir.join("radio.db")).unwrap();
        // Generate a real 32-second WAV fixture using FFmpeg so decode_chunk_optional runs for real.
        let audio = dir.path().join("real-32s.wav");
        crate::process::output(
            std::process::Command::new(&config.settings.ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=16000",
                    "-t",
                    "32",
                    "-ac",
                    "1",
                    "-c:a",
                    "pcm_s16le",
                    "-f",
                    "wav",
                ])
                .arg(&audio),
            std::time::Duration::from_secs(10),
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let size = fs::metadata(&audio).unwrap().len();
        let rec = make_recording("rec-real-32s", &audio, size, Some(32_000));
        store.save_recording(&rec).unwrap();

        let fake_worker_script = r#"
import json, sys
print(json.dumps({"v": 1, "epoch": 0, "type": "ready"}), flush=True)
for line in sys.stdin:
    req = json.loads(line)
    print(json.dumps({"v": 1, "epoch": 0, "type": "segment", "start_ms": 1200, "end_ms": 2000, "text": "real-chunk"}), flush=True)
    print(json.dumps({"v": 1, "epoch": 0, "type": "done"}), flush=True)
"#;
        let stop = Arc::new(AtomicBool::new(false));

        // Transcribe ONLY [15s, 30s) -> real FFmpeg decodes window 1 only (14s..31s), leaving 0..15s and 30..32s uncovered!
        let decoded_starts = std::cell::RefCell::new(Vec::new());
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(15_000),
            Some(30_000),
            &stop,
            |cfg, p, s| {
                let probe = crate::recorder::probe(cfg, p, s)?;
                assert!(probe["streams"][0]["codec_name"].as_str().is_some());
                Ok(())
            },
            |cfg, input, s, len, preroll, st| {
                decoded_starts.borrow_mut().push((s, len));
                decode_chunk_with_preroll(cfg, input, s, len, preroll, st)
            },
            |cfg, inf, s| {
                let mut cmd = std::process::Command::new("python3");
                cmd.args(["-u", "-c", fake_worker_script])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                ChunkRecognizer::spawn_for_test(cfg, cmd, Some(inf), s)
            },
            |recognizer, chunk, s, emit| recognizer.recognize(chunk, s, emit),
        )
        .unwrap();
        assert_eq!(*decoded_starts.borrow(), vec![(14_000, 17_000)]);
        let partial = load_recording_transcript(&config, &rec).unwrap().unwrap();
        assert_eq!(partial.coverage, "partial");
        assert_eq!(partial.covered_ranges_ms, vec![[15_000, 30_000]]);
        assert_eq!(partial.segments.len(), 1);
        assert_eq!(partial.segments[0].start_ms, 15_200);
        assert_eq!(partial.segments[0].text, "real-chunk");

        // Past-EOF on real 32s audio (--from 60s --to 75s) returns cleanly with 0 worker launches.
        let worker_starts = std::cell::Cell::new(0usize);
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(60_000),
            Some(75_000),
            &stop,
            |_, _, _| Ok(()),
            decode_chunk_with_preroll,
            |_, _, _| -> Result<ChunkRecognizer> {
                worker_starts.set(worker_starts.get() + 1);
                panic!("past-EOF must not start worker")
            },
            |_, _, _, _| panic!("past-EOF must not recognize"),
        )
        .unwrap();
        assert_eq!(worker_starts.get(), 0);

        // Legacy v1 complete cache (no `end_ms` field) is still read and reused with 0 ASR.
        let legacy_path = recording_cache_path(&config, "rec-legacy");
        let legacy_rec = make_recording("rec-legacy", &audio, size, Some(32_000));
        store.save_recording(&legacy_rec).unwrap();
        fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        fs::write(
            &legacy_path,
            serde_json::json!({
                "version": 1,
                "path": legacy_rec.path,
                "size_bytes": legacy_rec.size_bytes,
                "source": "local-asr",
                "language": "en",
                "segments": [{"epoch": 0, "start_ms": 1000, "end_ms": 2000, "text": "Legacy v1"}]
            })
            .to_string(),
        )
        .unwrap();
        transcribe_recording_range_with(
            &config,
            &store,
            &legacy_rec.id,
            Some(0),
            Some(15_000),
            &stop,
            |_, _, _| panic!("legacy complete cache must skip probe"),
            |_, _, _, _, _, _| panic!("legacy complete cache must skip decode"),
            |_, _, _| -> Result<ChunkRecognizer> { panic!("legacy complete cache must skip ASR") },
            |_, _, _, _| panic!("legacy complete cache must skip recognize"),
        )
        .unwrap();
        let loaded_legacy = load_recording_transcript(&config, &legacy_rec)
            .unwrap()
            .unwrap();
        assert_eq!(loaded_legacy.coverage, "complete");
        assert_eq!(loaded_legacy.segments[0].text, "Legacy v1");
    }

    fn encode_sine(config: &Config, path: &Path, secs: u32, codec: &str, format: Option<&str>) {
        if codec == "libvorbis"
            && secs == 32
            && format.is_none()
            && crate::test_support::copy_vorbis_32s_fixture(path)
        {
            return;
        }
        let mut cmd = std::process::Command::new(&config.settings.ffmpeg);
        cmd.args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=16000",
            "-t",
            &secs.to_string(),
            "-c:a",
            codec,
        ]);
        if let Some(fmt) = format {
            cmd.args(["-f", fmt]);
        }
        cmd.arg(path);
        crate::process::output(
            &mut cmd,
            std::time::Duration::from_secs(15),
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
    }

    #[test]
    fn past_eof_real_mp3_ogg_adts_confirm_uncovered_without_hard_truncating_estimates() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = crate::store::Store::open(&config.data_dir.join("radio.db")).unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        for (id, file, codec, fmt) in [
            ("rec-eof-mp3", "clip.mp3", "libmp3lame", None),
            ("rec-eof-ogg", "clip.ogg", "libvorbis", None),
            ("rec-eof-opus", "clip.opus", "libopus", None),
            ("rec-eof-aac", "clip.aac", "aac", Some("adts")),
        ] {
            let path = dir.path().join(file);
            encode_sine(&config, &path, 32, codec, fmt);
            let size = fs::metadata(&path).unwrap().len();
            let rec = make_recording(id, &path, size, Some(32_000));
            store.save_recording(&rec).unwrap();

            // Test BOTH far past-EOF ([60s, 75s)) AND intra-window past-EOF ([33s, 38s),
            // same 15s window [30s, 45s) as the 32s end). Neither may launch ASR or write cache.
            for (from_ms, to_ms) in [(60_000, 75_000), (33_000, 38_000)] {
                let (returned, confirmed_past_eof) = transcribe_recording_range_with(
                    &config,
                    &store,
                    id,
                    Some(from_ms),
                    Some(to_ms),
                    &stop,
                    |cfg, p, s| {
                        let probe = crate::recorder::probe(cfg, p, s)?;
                        assert!(probe["streams"][0]["codec_name"].as_str().is_some());
                        Ok(())
                    },
                    decode_chunk_with_preroll,
                    |_, _, _| -> Result<InferenceLock> {
                        panic!("{id} [{from_ms},{to_ms}): past-EOF must never start recognizer")
                    },
                    |_, _, _, _| panic!("{id} [{from_ms},{to_ms}): past-EOF must never recognize"),
                )
                .unwrap();
                assert!(
                    confirmed_past_eof,
                    "{id} [{from_ms},{to_ms}) must confirm past EOF"
                );
                assert!(!recording_partial_path(&config, id).exists(), "{id}");
                let loaded = load_recording_transcript(&config, &returned).unwrap();
                assert!(loaded.is_none(), "{id}");
                let page = build_page_with_eof(
                    returned.id,
                    "recording",
                    loaded,
                    &TranscriptQuery {
                        from: Some(from_ms),
                        to: Some(to_ms),
                        ..Default::default()
                    },
                    confirmed_past_eof,
                )
                .unwrap();
                assert_eq!(page.coverage, "none", "{id} [{from_ms},{to_ms})");
                assert_eq!(page.status, "uncovered", "{id} [{from_ms},{to_ms})");
                assert!(
                    page.covered_ranges_ms.is_empty(),
                    "{id} [{from_ms},{to_ms})"
                );
            }
        }

        // Valid request starting at 31s (before 32s EOF) within window [30s, 45s) MUST run ASR!
        let valid_mp3 = dir.path().join("clip.mp3");
        let valid_size = fs::metadata(&valid_mp3).unwrap().len();
        let valid_tail = make_recording("rec-valid-31s", &valid_mp3, valid_size, Some(32_000));
        store.save_recording(&valid_tail).unwrap();
        let tail_calls = std::cell::Cell::new(0usize);
        let (_, tail_eof) = transcribe_recording_range_with(
            &config,
            &store,
            &valid_tail.id,
            Some(31_000),
            Some(38_000),
            &stop,
            |_, _, _| Ok(()),
            decode_chunk_with_preroll,
            |_, inf, _| Ok(inf),
            |_, _, _, emit| {
                tail_calls.set(tail_calls.get() + 1);
                emit(seg(31_100, 31_900, "Final second speech"))
            },
        )
        .unwrap();
        assert!(!tail_eof);
        assert_eq!(tail_calls.get(), 1);
        let tail_page = build_page_with_eof(
            valid_tail.id.clone(),
            "recording",
            load_recording_transcript(&config, &valid_tail).unwrap(),
            &TranscriptQuery {
                from: Some(31_000),
                to: Some(38_000),
                ..Default::default()
            },
            tail_eof,
        )
        .unwrap();
        assert_eq!(tail_page.coverage, "partial");
        assert_eq!(tail_page.status, "ok");
        assert_eq!(tail_page.items.len(), 1);
        assert_eq!(tail_page.items[0].text, "Final second speech");

        // Low/estimated DB duration on ADTS (e.g., 10s recorded for a 32s ADTS stream)
        // must NOT hard-truncate legitimate [15s, 30s) transcription OR covered_ranges_ms.
        let adts_path = dir.path().join("clip.aac");
        let adts_size = fs::metadata(&adts_path).unwrap().len();
        let underestimated = make_recording("rec-adts-est", &adts_path, adts_size, Some(10_000));
        store.save_recording(&underestimated).unwrap();
        let recognized = std::cell::Cell::new(0usize);
        let (_, past_eof) = transcribe_recording_range_with(
            &config,
            &store,
            &underestimated.id,
            Some(15_000),
            Some(30_000),
            &stop,
            |cfg, p, s| {
                let probe = crate::recorder::probe(cfg, p, s)?;
                assert!(probe["streams"][0]["codec_name"].as_str().is_some());
                Ok(())
            },
            decode_chunk_with_preroll,
            |_, inf, _| Ok(inf),
            |_, chunk, _, emit| {
                recognized.set(recognized.get() + 1);
                assert!(chunk.duration_ms >= 15_000);
                emit(seg(16_000, 17_500, "ADTS past estimate"))
            },
        )
        .unwrap();
        assert!(!past_eof);
        assert_eq!(recognized.get(), 1);
        let adts_page = build_page(
            underestimated.id.clone(),
            "recording",
            load_recording_transcript(&config, &underestimated).unwrap(),
            &TranscriptQuery {
                from: Some(15_000),
                to: Some(30_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(adts_page.coverage, "partial");
        assert_eq!(adts_page.status, "ok");
        assert_eq!(adts_page.covered_ranges_ms, vec![[15_000, 30_000]]);
        assert_eq!(adts_page.items[0].text, "ADTS past estimate");

        // Silent [15s, 30s) on underestimated ADTS (DB=10s) must report no_speech (not uncovered)
        // AND an open-ended query --from 15s (to=None, EOF unknown) must report uncovered (NOT no_speech).
        let silent_adts = make_recording("rec-adts-silent", &adts_path, adts_size, Some(10_000));
        store.save_recording(&silent_adts).unwrap();
        transcribe_recording_range_with(
            &config,
            &store,
            &silent_adts.id,
            Some(15_000),
            Some(30_000),
            &stop,
            |_, _, _| Ok(()),
            decode_chunk_with_preroll,
            |_, inf, _| Ok(inf),
            |_, _, _, _| Ok(()),
        )
        .unwrap();
        let silent_bounded = build_page(
            silent_adts.id.clone(),
            "recording",
            load_recording_transcript(&config, &silent_adts).unwrap(),
            &TranscriptQuery {
                from: Some(15_000),
                to: Some(30_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(silent_bounded.coverage, "partial");
        assert_eq!(silent_bounded.status, "no_speech");
        assert_eq!(silent_bounded.covered_ranges_ms, vec![[15_000, 30_000]]);

        // Even if DB estimate equals 30_000 (matching the partial upper bound), unknown EOF must
        // NOT mark an open-ended query `--from 15s` as `no_speech`.
        let mut est30 = silent_adts.clone();
        est30.media_duration_ms = Some(30_000);
        let silent_open = build_page(
            est30.id.clone(),
            "recording",
            load_recording_transcript(&config, &est30).unwrap(),
            &TranscriptQuery {
                from: Some(15_000),
                to: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(silent_open.coverage, "partial");
        assert_eq!(silent_open.status, "uncovered");
        assert_eq!(silent_open.covered_ranges_ms, vec![[15_000, 30_000]]);
    }

    #[test]
    fn disk_file_replacement_before_and_during_inference_invalidates_stale_cache_and_guards_pure_read()
     {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = crate::store::Store::open(&config.data_dir.join("radio.db")).unwrap();
        let audio = dir.path().join("replaceable.mp3");
        encode_sine(&config, &audio, 32, "libmp3lame", None);
        let size32 = fs::metadata(&audio).unwrap().len();
        let rec = make_recording("rec-swap", &audio, size32, Some(32_000));
        store.save_recording(&rec).unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        // 1) Transcribe [15s, 30s) of the 32s MP3.
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(15_000),
            Some(30_000),
            &stop,
            |_, _, _| Ok(()),
            decode_chunk_with_preroll,
            |_, inf, _| Ok(inf),
            |_, _, _, emit| emit(seg(16_000, 17_000, "Old 32s speech")),
        )
        .unwrap();
        assert_eq!(
            load_recording_transcript(&config, &rec)
                .unwrap()
                .unwrap()
                .segments[0]
                .text,
            "Old 32s speech"
        );

        // 2) Replace the exact same file on disk with a 4s MP3 (DB row unchanged!).
        encode_sine(&config, &audio, 4, "libmp3lame", None);
        assert!(
            load_recording_transcript(&config, &rec).unwrap().is_none(),
            "stale 32s partial cache must be invalidated when disk file changes"
        );

        // Transcribing [0, 15s) on the replaced 4s file produces fresh complete cache with NO old cues.
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(0),
            Some(15_000),
            &stop,
            |_, _, _| Ok(()),
            decode_chunk_with_preroll,
            |_, inf, _| Ok(inf),
            |_, _, _, emit| emit(seg(500, 1_500, "New 4s speech")),
        )
        .unwrap();
        let fresh = load_recording_transcript(&config, &rec).unwrap().unwrap();
        assert_eq!(fresh.coverage, "complete");
        assert_eq!(fresh.segments.len(), 1);
        assert_eq!(fresh.segments[0].text, "New 4s speech");

        // 3) Pure-read cache contract preserved when audio file is absent on disk.
        let archived = dir.path().join("archived.mp3");
        let rec_arch = make_recording("rec-arch", &archived, 42, Some(10_000));
        save_recording_cache(
            &config,
            &rec_arch,
            "local-asr",
            Some("en".into()),
            vec![seg(1_000, 2_000, "Archived caption")],
        )
        .unwrap();
        let arch_loaded = load_recording_transcript(&config, &rec_arch)
            .unwrap()
            .unwrap();
        assert_eq!(arch_loaded.segments[0].text, "Archived caption");

        // 4) Replacing audio file MID-INFERENCE aborts without mixing old and new windows.
        let mid_audio = dir.path().join("mid-swap.mp3");
        encode_sine(&config, &mid_audio, 32, "libmp3lame", None);
        let mid_size = fs::metadata(&mid_audio).unwrap().len();
        let rec_mid = make_recording("rec-mid-swap", &mid_audio, mid_size, Some(32_000));
        store.save_recording(&rec_mid).unwrap();
        let swapped = std::cell::Cell::new(false);
        let mid_err = transcribe_recording_range_with(
            &config,
            &store,
            &rec_mid.id,
            Some(0),
            Some(30_000),
            &stop,
            |_, _, _| Ok(()),
            decode_chunk_with_preroll,
            |_, inf, _| Ok(inf),
            |_, chunk, _, emit| {
                if !swapped.replace(true) {
                    emit(seg(500, 1_500, "Window 0 before swap"))?;
                    // Swap the file on disk before window 1 runs.
                    encode_sine(&config, &mid_audio, 4, "libmp3lame", None);
                    Ok(())
                } else {
                    panic!(
                        "must abort before recognizing window {} after file swap",
                        chunk.start_ms
                    );
                }
            },
        )
        .unwrap_err();
        assert_eq!(
            mid_err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );
    }

    #[test]
    fn corrupt_partial_segment_outside_windows_and_promotion_race_reads() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let audio = dir.path().join("clip.mp3");
        fs::write(&audio, b"1234567890").unwrap();
        let rec = make_recording("rec-bad-partial", &audio, 10, Some(30_000));

        // 1) Base partial has windows=[0] ([0, 15s)) but a cue at 16–17s -> SubtitleFailed!
        let partial_path = recording_partial_path(&config, &rec.id);
        fs::create_dir_all(partial_path.parent().unwrap()).unwrap();
        fs::write(
            &partial_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "version": 2,
                    "path": rec.path,
                    "size_bytes": rec.size_bytes,
                    "source": asr_source_key(&config),
                    "windows": [0],
                    "end_ms": null,
                    "segments": [{"epoch": 0, "start_ms": 16000, "end_ms": 17000, "text": "Out of window"}]
                })
            ),
        )
        .unwrap();
        let err = load_recording_transcript(&config, &rec).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );

        // 2) Journal append for window 0 containing a 16–17s cue -> SubtitleFailed!
        fs::write(
            &partial_path,
            format!(
                "{}\n{}\n",
                serde_json::json!({
                    "version": 2,
                    "path": rec.path,
                    "size_bytes": rec.size_bytes,
                    "source": asr_source_key(&config),
                    "windows": [],
                    "end_ms": null,
                    "segments": []
                }),
                serde_json::json!([0, null, [{"epoch": 0, "start_ms": 16000, "end_ms": 17000, "text": "Bad journal cue"}]])
            ),
        )
        .unwrap();
        let err2 = load_recording_transcript(&config, &rec).unwrap_err();
        assert_eq!(
            err2.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );

        // 2b) Confirmed partial end_ms contradicting recorded windows/segments -> SubtitleFailed!
        //     Case A: windows=[1] (starts at 15s) + cue 16-17s with end_ms=10_000.
        fs::write(
            &partial_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "version": 2,
                    "path": rec.path,
                    "size_bytes": rec.size_bytes,
                    "source": asr_source_key(&config),
                    "windows": [1],
                    "end_ms": 10000,
                    "segments": [{"epoch": 0, "start_ms": 16000, "end_ms": 17000, "text": "Past end_ms"}]
                })
            ),
        )
        .unwrap();
        let err_end_win = load_recording_transcript(&config, &rec).unwrap_err();
        assert_eq!(
            err_end_win.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );

        //     Case B: windows=[0] + end_ms=5_000 but cue extends to 6_000.
        fs::write(
            &partial_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "version": 2,
                    "path": rec.path,
                    "size_bytes": rec.size_bytes,
                    "source": asr_source_key(&config),
                    "windows": [0],
                    "end_ms": 5000,
                    "segments": [{"epoch": 0, "start_ms": 4000, "end_ms": 6000, "text": "Cue past end_ms"}]
                })
            ),
        )
        .unwrap();
        let err_end_cue = load_recording_transcript(&config, &rec).unwrap_err();
        assert_eq!(
            err_end_cue.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );

        // 3) Bounded re-read across promotion: step 1 sees no complete, writer promotes & removes
        //    partial before step 2, step 3 observes the promoted complete cache instead of missing!
        let mut complete_reads = 0usize;
        let raced = load_recording_transcript_with(
            || {
                complete_reads += 1;
                if complete_reads == 1 {
                    Ok(None)
                } else {
                    Ok(Some(TranscriptInput {
                        source: "local-asr",
                        language: None,
                        source_revision: None,
                        coverage: "complete",
                        covered_ranges_ms: vec![[0, 30_000]],
                        end_ms: Some(30_000),
                        segments: vec![seg(1_000, 2_000, "Promoted")],
                    }))
                }
            },
            || Ok(None),
        )
        .unwrap()
        .unwrap();
        assert_eq!(complete_reads, 2);
        assert_eq!(raced.coverage, "complete");
        assert_eq!(raced.segments[0].text, "Promoted");

        // 4) Corrupt-cache or IO errors are NEVER masked by the bounded re-read.
        let masked_err = load_recording_transcript_with(
            || Ok(None),
            || Err(corrupt_recording_cache("corrupt partial")),
        )
        .unwrap_err();
        assert_eq!(
            masked_err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );
    }

    #[test]
    fn decode_verified_window_confirms_eof_retries_short_reads_and_errors_on_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let make = |start_ms, dur| {
            Ok(Some(DecodedChunk::for_test(
                dir.path().join(format!("v-{start_ms}-{dur}.pcm")),
                start_ms,
                dur,
            )))
        };

        // 1) Full read triggers zero extra probes and never evaluates known_floor_ms.
        let mut calls = vec![];
        let mut floor_evals = 0usize;
        let full = decode_verified_window(
            14_000,
            17_000,
            || {
                floor_evals += 1;
                Some(75_000)
            },
            |s, len, preroll| {
                calls.push((s, len, preroll));
                make(s, len)
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(full.audio.duration_ms, 17_000);
        assert!(full.confirmed_end_ms.is_none());
        assert_eq!(floor_evals, 0);
        assert_eq!(calls, vec![(14_000, 17_000, DEFAULT_SEEK_PREROLL_MS)]);

        // 2) False short read (16_882ms with 2s preroll on 60s media) probes, sees
        //    continuing audio, retries with wider preroll, and recovers full 17s window.
        calls.clear();
        let recovered = decode_verified_window(
            14_000,
            17_000,
            || None,
            |s, len, preroll| {
                calls.push((s, len, preroll));
                if preroll < RETRY_SEEK_PREROLL_MS {
                    make(s, 16_882)
                } else {
                    make(s, len)
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(recovered.audio.duration_ms, 17_000);
        assert!(recovered.confirmed_end_ms.is_none());
        assert_eq!(
            calls,
            vec![
                (14_000, 17_000, DEFAULT_SEEK_PREROLL_MS),
                (30_882, EOF_PROBE_DURATION_MS, RETRY_SEEK_PREROLL_MS),
                (14_000, 17_000, RETRY_SEEK_PREROLL_MS),
            ]
        );

        // 3) False short read near true EOF (30_920ms): retry recovers missing 118ms and
        //    confirms exact EOF at 30_920ms via bounded second probe.
        calls.clear();
        let near_eof = decode_verified_window(
            14_000,
            17_000,
            || None,
            |s, len, preroll| {
                calls.push((s, len, preroll));
                let total = 30_920u64;
                if s >= total {
                    return Ok(None);
                }
                if s == 14_000 && preroll < RETRY_SEEK_PREROLL_MS {
                    make(s, 16_802)
                } else {
                    make(s, (total - s).min(len))
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(near_eof.audio.duration_ms, 16_920);
        assert_eq!(near_eof.confirmed_end_ms, Some(30_920));

        // 4) True EOF with sub-millisecond (0ms) or tiny rounding tail (<= 2ms) confirms EOF.
        let sub_ms = decode_verified_window(
            14_000,
            17_000,
            || None,
            |s, _len, _preroll| {
                if s == 14_000 {
                    make(s, 16_582)
                } else {
                    assert_eq!(s, 30_582);
                    make(s, 0)
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(sub_ms.confirmed_end_ms, Some(30_582));

        let rounded = decode_verified_window(
            14_000,
            17_000,
            || None,
            |s, _len, _preroll| {
                if s == 14_000 {
                    make(s, 16_997)
                } else {
                    assert_eq!(s, 30_997);
                    make(s, 2)
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(rounded.confirmed_end_ms, Some(30_999));

        // 4b) Non-trivial probe tail (e.g. 50ms > 2ms) must NOT be accepted as EOF:
        //     it retries with 10s preroll and errors if retry still truncates.
        calls.clear();
        let tail_50ms_err = decode_verified_window(
            14_000,
            17_000,
            || None,
            |s, _len, preroll| {
                calls.push((s, _len, preroll));
                if s == 14_000 {
                    make(s, 15_000)
                } else {
                    make(s, 50)
                }
            },
        );
        assert!(tail_50ms_err.is_err());
        assert_eq!(
            calls,
            vec![
                (14_000, 17_000, DEFAULT_SEEK_PREROLL_MS),
                (29_000, EOF_PROBE_DURATION_MS, RETRY_SEEK_PREROLL_MS),
                (14_000, 17_000, RETRY_SEEK_PREROLL_MS),
            ]
        );

        // 4c) Candidate EOF contradicting known_floor_ms (even if probe returns None) retries
        //     once and errors; empty first attempt followed by contradictory short 10s retry
        //     makes EXACTLY 2 decode attempts (no duplicate 10s retry) and evaluates floor once.
        calls.clear();
        floor_evals = 0;
        let none_then_short = decode_verified_window(
            14_000,
            17_000,
            || {
                floor_evals += 1;
                Some(75_000)
            },
            |s, len, preroll| {
                calls.push((s, len, preroll));
                if preroll == DEFAULT_SEEK_PREROLL_MS {
                    Ok(None)
                } else {
                    make(s, 15_000)
                }
            },
        );
        assert!(none_then_short.is_err());
        assert_eq!(floor_evals, 1);
        assert_eq!(
            calls,
            vec![
                (14_000, 17_000, DEFAULT_SEEK_PREROLL_MS),
                (14_000, 17_000, RETRY_SEEK_PREROLL_MS),
            ]
        );

        let contra_err = decode_verified_window(
            14_000,
            17_000,
            || Some(75_000),
            |s, _len, _preroll| {
                if s == 14_000 {
                    make(s, 15_000)
                } else {
                    Ok(None)
                }
            },
        );
        assert!(contra_err.is_err());
        let empty_before_floor =
            decode_verified_window(14_000, 17_000, || Some(75_000), |_, _, _| Ok(None));
        assert!(empty_before_floor.is_err());

        // 4d) Observed audio during the current call (including a non-empty EOF probe)
        //     constrains the retry even when prior known_floor_ms is None:
        //     - First decode 15s + probe at 29s returns 1s (proves >= 30s), then retry
        //       returns None -> MUST error (not silently return Ok(None) as past-EOF).
        calls.clear();
        let retry_none_err = decode_verified_window(
            14_000,
            17_000,
            || None,
            |s, len, preroll| {
                calls.push((s, len, preroll));
                if s == 14_000 && preroll == DEFAULT_SEEK_PREROLL_MS {
                    make(s, 15_000)
                } else if s == 29_000 {
                    make(s, 1_000)
                } else {
                    Ok(None)
                }
            },
        );
        assert!(retry_none_err.is_err());
        assert_eq!(
            calls,
            vec![
                (14_000, 17_000, DEFAULT_SEEK_PREROLL_MS),
                (29_000, EOF_PROBE_DURATION_MS, RETRY_SEEK_PREROLL_MS),
                (14_000, 17_000, RETRY_SEEK_PREROLL_MS),
            ]
        );

        //     - First decode 15s + probe at 29s returns 1s (proves >= 30s), then retry
        //       only improves to 15.5s (29.5s) with probe returning None -> MUST error
        //       instead of declaring EOF at 29.5s (and makes at most 2 main attempts).
        calls.clear();
        let retry_regress_err = decode_verified_window(
            14_000,
            17_000,
            || None,
            |s, len, preroll| {
                calls.push((s, len, preroll));
                if s == 14_000 && preroll == DEFAULT_SEEK_PREROLL_MS {
                    make(s, 15_000)
                } else if s == 29_000 {
                    make(s, 1_000)
                } else if s == 14_000 {
                    make(s, 15_500)
                } else {
                    Ok(None)
                }
            },
        );
        assert!(retry_regress_err.is_err());
        assert_eq!(
            calls,
            vec![
                (14_000, 17_000, DEFAULT_SEEK_PREROLL_MS),
                (29_000, EOF_PROBE_DURATION_MS, RETRY_SEEK_PREROLL_MS),
                (14_000, 17_000, RETRY_SEEK_PREROLL_MS),
            ]
        );

        //     - First decode None with no prior evidence still returns clean Ok(None).
        assert!(
            decode_verified_window(60_000, 17_000, || None, |_, _, _| Ok(None))
                .unwrap()
                .is_none()
        );

        // 5) Unrecoverable short read (even 10s preroll truncates while probe finds audio) errors.
        let err = decode_verified_window(
            14_000,
            17_000,
            || None,
            |s, len, _preroll| {
                if s == 14_000 {
                    make(s, 16_882)
                } else {
                    make(s, len)
                }
            },
        );
        assert!(err.is_err());

        // 6) Window 0 truncation while audio continues past candidate_end errors.
        let err0 = decode_verified_window(
            0,
            16_000,
            || None,
            |s, len, _preroll| {
                if s == 0 {
                    make(0, 10_000)
                } else {
                    make(s, len)
                }
            },
        );
        assert!(err0.is_err());

        // 7) windows_complete rejects window sets containing out-of-bounds indices.
        assert!(!windows_complete(&[0, 1, 4].into(), Some(29_050)));
        assert!(windows_complete(&[0, 1].into(), Some(29_050)));
    }

    #[test]
    fn recording_out_of_order_contradictions_polluted_legacy_partial_and_journal_replay() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = crate::store::Store::open(&config.data_dir.join("radio.db")).unwrap();
        let audio = dir.path().join("short-read.mp3");
        fs::write(&audio, b"simulated-120s").unwrap();
        let rec = make_recording("rec-short", &audio, 14, Some(120_000));
        store.save_recording(&rec).unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        // 1) Out-of-order scenario: transcribe window 4 [60s, 75s) cleanly first (end_ms=None),
        //    then transcribe 0..120s where window 0 succeeds and window 1 returns 15s with
        //    probe returning None (or 50ms) -> MUST error, preserve {0, 4}, and never promote!
        let decoded = std::cell::RefCell::new(Vec::new());
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(60_000),
            Some(75_000),
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), 120_000, &decoded, s, len),
            |_, inf, _| Ok(inf),
            |_, _, _, emit| emit(seg(61_000, 62_000, "Window 4 preserved")),
        )
        .unwrap();

        for probe_ms in [None, Some(50u64)] {
            let err = transcribe_recording_range_with(
                &config,
                &store,
                &rec.id,
                Some(0),
                Some(120_000),
                &stop,
                |_, _, _| Ok(()),
                |_, _, s, len, _, _| {
                    if s == 14_000 {
                        Ok(Some(DecodedChunk::for_test(
                            dir.path().join("w1.pcm"),
                            s,
                            15_000,
                        )))
                    } else if s == 29_000 {
                        Ok(probe_ms
                            .map(|d| DecodedChunk::for_test(dir.path().join("probe.pcm"), s, d)))
                    } else if s >= 120_000 {
                        Ok(None)
                    } else {
                        Ok(Some(DecodedChunk::for_test(
                            dir.path().join(format!("w-{s}.pcm")),
                            s,
                            (120_000 - s).min(len),
                        )))
                    }
                },
                |_, inf, _| Ok(inf),
                |_, chunk, _, emit| {
                    if chunk.start_ms == 0 {
                        emit(seg(500, 1_500, "Window 0 preserved"))
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(err.is_err());
            assert!(!recording_cache_path(&config, &rec.id).exists());
            let partial = load_recording_transcript(&config, &rec).unwrap().unwrap();
            assert_eq!(partial.coverage, "partial");
            assert!(partial.end_ms.is_none());
            assert_eq!(
                partial.covered_ranges_ms,
                vec![[0, 15_000], [60_000, 75_000]]
            );
        }

        // 2) Known later confirmed end_ms (120_000): short read on window 1 (15s, probe None)
        //    must error rather than taking max(120_000, 29_000) and marking window 1 covered.
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(105_000),
            Some(120_000),
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), 120_000, &decoded, s, len),
            |_, inf, _| Ok(inf),
            |_, _, _, emit| emit(seg(106_000, 107_000, "Tail 120s")),
        )
        .unwrap();
        let err_known_end = transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(15_000),
            Some(30_000),
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, _, _, _| {
                if s == 14_000 {
                    Ok(Some(DecodedChunk::for_test(
                        dir.path().join("w1-known.pcm"),
                        s,
                        15_000,
                    )))
                } else {
                    Ok(None)
                }
            },
            |_, inf, _| Ok(inf),
            |_, _, _, _| panic!("contradictory short read must fail before recognition"),
        );
        assert!(err_known_end.is_err());
        let after_known = load_recording_transcript(&config, &rec).unwrap().unwrap();
        assert_eq!(after_known.end_ms, Some(120_000));
        assert_eq!(
            after_known.covered_ranges_ms,
            vec![[0, 15_000], [60_000, 75_000], [105_000, 120_000]]
        );

        // 3) Typical 0.16.0-polluted legacy recording partial (without `:v2`, windows=[0,1,2],
        //    end_ms=30_882, cue 31_000..35_000 past end_ms): pure read still surfaces SubtitleFailed,
        //    while `--transcribe` recognizes the obsolete source and cleanly rebuilds from scratch.
        let stamp = stat_audio_file(&audio).unwrap();
        let legacy_partial = RecordingPartial {
            version: 2,
            path: rec.path.clone(),
            size_bytes: rec.size_bytes,
            file_stamp: stamp.clone(),
            source: format!(
                "{}:{}:{}",
                config.settings.subtitles.model,
                config.settings.subtitles.language,
                config.settings.subtitles.max_segment_secs
            ),
            windows: [0, 1, 2].into(),
            end_ms: Some(30_882),
            segments: vec![
                seg(500, 1_500, "Legacy cue"),
                seg(31_000, 35_000, "Cue past poisoned end_ms"),
            ],
        };
        save_recording_partial(&config, &rec.id, &legacy_partial).unwrap();
        let pure_err = load_recording_transcript(&config, &rec).unwrap_err();
        assert_eq!(
            pure_err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );
        transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(105_000),
            Some(120_000),
            &stop,
            |_, _, _| Ok(()),
            |_, _, s, len, _, _| simulate_decode(dir.path(), 120_000, &decoded, s, len),
            |_, inf, _| Ok(inf),
            |_, _, _, emit| emit(seg(106_000, 107_000, "Recovered v2 tail")),
        )
        .unwrap();
        let fresh = load_recording_transcript(&config, &rec).unwrap().unwrap();
        assert_eq!(fresh.coverage, "partial");
        assert_eq!(fresh.end_ms, Some(120_000));
        assert_eq!(fresh.covered_ranges_ms, vec![[105_000, 120_000]]);
        assert_eq!(fresh.segments[0].text, "Recovered v2 tail");

        // Current `:v2` partial with the same window/end_ms corruption MUST still fail `--transcribe`.
        let bad_v2 = RecordingPartial {
            source: asr_source_key(&config),
            ..legacy_partial
        };
        save_recording_partial(&config, &rec.id, &bad_v2).unwrap();
        let v2_err = transcribe_recording_range_with(
            &config,
            &store,
            &rec.id,
            Some(105_000),
            Some(120_000),
            &stop,
            |_, _, _| panic!("corrupt current-version partial must fail before probe"),
            |_, _, _, _, _, _| panic!("corrupt current-version partial must fail before decode"),
            |_, _, _| -> Result<InferenceLock> { panic!("must fail before recognizer") },
            |_, _, _, _| panic!("must fail before recognize"),
        )
        .unwrap_err();
        assert_eq!(
            v2_err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::SubtitleFailed
        );

        // 4) Journal replay applies the latest committed end_ms directly (including None).
        let partial_path = recording_partial_path(&config, &rec.id);
        fs::write(
            &partial_path,
            format!(
                "{}\n{}\n{}\n",
                serde_json::json!({
                    "version": 2,
                    "path": rec.path,
                    "size_bytes": rec.size_bytes,
                    "file_stamp": stamp,
                    "source": asr_source_key(&config),
                    "windows": [],
                    "end_ms": null,
                    "segments": []
                }),
                serde_json::json!([1, 30_005, [{"epoch": 0, "start_ms": 29_000, "end_ms": 30_000, "text": "w1"}]]),
                serde_json::json!([2, 30_020, [{"epoch": 0, "start_ms": 30_000, "end_ms": 30_020, "text": "w2"}]])
            ),
        )
        .unwrap();
        let replayed = load_recording_transcript(&config, &rec).unwrap().unwrap();
        assert_eq!(replayed.end_ms, Some(30_020));
        assert_eq!(replayed.segments.len(), 2);

        fs::write(
            &partial_path,
            format!(
                "{}\n{}\n{}\n",
                serde_json::json!({
                    "version": 2,
                    "path": rec.path,
                    "size_bytes": rec.size_bytes,
                    "file_stamp": stamp,
                    "source": asr_source_key(&config),
                    "windows": [],
                    "end_ms": null,
                    "segments": []
                }),
                serde_json::json!([1, 30_005, [{"epoch": 0, "start_ms": 29_000, "end_ms": 30_000, "text": "w1"}]]),
                serde_json::json!([2, null, [{"epoch": 0, "start_ms": 30_000, "end_ms": 31_000, "text": "w2"}]])
            ),
        )
        .unwrap();
        let replayed_none = load_recording_transcript(&config, &rec).unwrap().unwrap();
        assert!(replayed_none.end_ms.is_none());
        assert_eq!(replayed_none.segments.len(), 2);
    }

    #[test]
    fn asr_source_key_versions_sensevoice_and_vad_profile_while_preserving_qwen3_v2() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        assert_eq!(asr_source_key(&config), "sensevoice-small-int8:auto:8:v3");

        config.settings.subtitles.vad_profile = crate::config::SubtitleVadProfile::HighRecall;
        assert_eq!(
            asr_source_key(&config),
            "sensevoice-small-int8:auto:8:v3:vad-high-recall"
        );

        config.settings.subtitles.model = "sensevoice-small-yue-int8".into();
        assert_eq!(
            asr_source_key(&config),
            "sensevoice-small-yue-int8:auto:8:v3"
        );

        // Qwen3 retains `:v2` and ignores high-recall VAD profile.
        config.settings.subtitles.model = "qwen3-asr-0.6b-int8".into();
        assert_eq!(asr_source_key(&config), "qwen3-asr-0.6b-int8:auto:8:v2");
    }

    #[test]
    fn effective_translation_mode_handles_defaults_bare_translate_and_conflicts() {
        use crate::config::SubtitleTranslationMode;

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Translated;

        // Omitting both --translation and --translate stays Off even if config is non-off.
        let default_q = TranscriptQuery::default();
        assert_eq!(
            default_q.effective_translation_mode(&config).unwrap(),
            SubtitleTranslationMode::Off
        );

        // Bare --translate uses configured non-off mode, or falls back to bilingual when config is off.
        let bare_translate = TranscriptQuery {
            translate: true,
            ..Default::default()
        };
        assert_eq!(
            bare_translate.effective_translation_mode(&config).unwrap(),
            SubtitleTranslationMode::Translated
        );
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Off;
        assert_eq!(
            bare_translate.effective_translation_mode(&config).unwrap(),
            SubtitleTranslationMode::Bilingual
        );

        // Explicit --translation off --translate is a usage_error.
        let conflict = TranscriptQuery {
            translation: Some(SubtitleTranslationMode::Off),
            translate: true,
            ..Default::default()
        };
        assert_eq!(
            conflict
                .effective_translation_mode(&config)
                .unwrap_err()
                .downcast_ref::<DomainError>()
                .unwrap()
                .code,
            ErrorCode::UsageError
        );
    }

    #[test]
    fn format_page_supports_bilingual_and_translated_with_fallback_and_dedup() {
        let base = TranscriptPage {
            id: "ep-1".into(),
            kind: "episode",
            source: Some("import"),
            language: Some("en".into()),
            coverage: "complete",
            status: "ok",
            requested_from_ms: None,
            requested_to_ms: None,
            covered_ranges_ms: vec![[0, 6_000]],
            items: vec![
                TranscriptCue {
                    start_ms: 1_000,
                    end_ms: 2_500,
                    text: "Hello world".into(),
                    translation: Some("你好世界".into()),
                },
                TranscriptCue {
                    start_ms: 3_000,
                    end_ms: 4_000,
                    text: "Same".into(),
                    translation: Some("Same".into()),
                },
                TranscriptCue {
                    start_ms: 4_500,
                    end_ms: 5_500,
                    text: "Untranslated line".into(),
                    translation: None,
                },
            ],
            total: 3,
            offset: 0,
            limit: 100,
            has_more: false,
            translation_mode: Some("bilingual"),
            translation_pack: Some("en-zh"),
            translation_status: Some("partial"),
        };

        assert_eq!(
            format_page(&base, TranscriptFormat::Text),
            "[00:00:01] Hello world\n           你好世界\n[00:00:03] Same\n[00:00:04] Untranslated line"
        );
        assert_eq!(
            format_page(&base, TranscriptFormat::Srt),
            "1\n00:00:01,000 --> 00:00:02,500\nHello world\n你好世界\n\n2\n00:00:03,000 --> 00:00:04,000\nSame\n\n3\n00:00:04,500 --> 00:00:05,500\nUntranslated line"
        );
        assert_eq!(
            format_page(&base, TranscriptFormat::Vtt),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nHello world\n你好世界\n\n00:00:03.000 --> 00:00:04.000\nSame\n\n00:00:04.500 --> 00:00:05.500\nUntranslated line"
        );

        let mut translated = base.clone();
        translated.translation_mode = Some("translated");
        assert_eq!(
            format_page(&translated, TranscriptFormat::Text),
            "[00:00:01] 你好世界\n[00:00:03] Same\n[00:00:04] Untranslated line"
        );
        assert_eq!(
            format_page(&translated, TranscriptFormat::Vtt),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\n你好世界\n\n00:00:03.000 --> 00:00:04.000\nSame\n\n00:00:04.500 --> 00:00:05.500\nUntranslated line"
        );
    }
}
