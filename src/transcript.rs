//! Shared bounded transcript querying, formatting, and recording transcript caching.
use crate::{
    config::Config,
    error::{DomainError, ErrorCode},
    model::Recording,
    speech::Segment,
};
use anyhow::{Result, bail, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const CACHE_LIMIT: u64 = 10 * 1024 * 1024;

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
}

impl Default for TranscriptQuery {
    fn default() -> Self {
        Self {
            from: None,
            to: None,
            offset: 0,
            limit: 100,
            format: TranscriptFormat::Text,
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
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranscriptCue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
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
}

#[derive(Debug)]
pub(crate) struct TranscriptInput {
    pub source: &'static str,
    pub language: Option<String>,
    pub coverage: &'static str,
    pub covered_ranges_ms: Vec<[u64; 2]>,
    pub end_ms: Option<u64>,
    pub segments: Vec<Segment>,
}

pub(crate) fn build_page(
    id: String,
    kind: &'static str,
    input: Option<TranscriptInput>,
    query: &TranscriptQuery,
) -> Result<TranscriptPage> {
    query.validate()?;
    let Some(input) = input else {
        return Ok(TranscriptPage {
            id,
            kind,
            source: None,
            language: None,
            coverage: "none",
            status: "missing",
            requested_from_ms: query.from,
            requested_to_ms: query.to,
            covered_ranges_ms: vec![],
            items: vec![],
            total: 0,
            offset: query.offset,
            limit: query.limit,
            has_more: false,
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
    })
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

pub fn format_page(page: &TranscriptPage, format: TranscriptFormat) -> String {
    match format {
        TranscriptFormat::Text => page
            .items
            .iter()
            .map(|cue| {
                format!(
                    "[{}] {}",
                    format_clock(cue.start_ms),
                    crate::clean_text(&cue.text)
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        TranscriptFormat::Srt => page
            .items
            .iter()
            .enumerate()
            .map(|(idx, cue)| {
                format!(
                    "{}\n{} --> {}\n{}",
                    idx + 1,
                    format_timestamp(cue.start_ms, ','),
                    format_timestamp(cue.end_ms, ','),
                    crate::clean_text(&cue.text)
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
                        format!(
                            "{} --> {}\n{}",
                            format_timestamp(cue.start_ms, '.'),
                            format_timestamp(cue.end_ms, '.'),
                            crate::clean_text(&cue.text)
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

#[derive(Debug, Serialize, Deserialize)]
struct RecordingTranscriptCache {
    version: u8,
    path: String,
    size_bytes: u64,
    source: String,
    #[serde(default)]
    language: Option<String>,
    segments: Vec<Segment>,
}

pub(crate) fn recording_cache_path(config: &Config, id: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let key = format!("{:x}", Sha256::digest(id.as_bytes()));
    config
        .data_dir
        .join("recordings/transcripts")
        .join(format!("{key}.json"))
}

pub(crate) fn remove_recording_cache(config: &Config, id: &str) {
    let path = recording_cache_path(config, id);
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(path.with_extension("lock"));
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(CACHE_LIMIT + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= CACHE_LIMIT,
        "transcript cache too large"
    );
    Ok(data)
}

pub(crate) fn load_recording_cache(
    config: &Config,
    record: &Recording,
) -> Result<Option<TranscriptInput>> {
    let path = recording_cache_path(config, &record.id);
    if !path.exists() {
        return Ok(None);
    }
    let cache: RecordingTranscriptCache =
        serde_json::from_slice(&read_bounded(&path)?).map_err(|err| {
            DomainError::new(ErrorCode::SubtitleFailed).with(
                "detail",
                format!("corrupt recording transcript cache: {err}"),
            )
        })?;
    if cache.version != 1 {
        bail!(DomainError::new(ErrorCode::SubtitleFailed).with(
            "detail",
            format!(
                "unsupported recording transcript cache version {}",
                cache.version
            )
        ));
    }
    if cache.path != record.path || cache.size_bytes != record.size_bytes {
        return Ok(None);
    }
    let end_ms = record
        .media_duration_ms
        .or_else(|| cache.segments.last().map(|s| s.end_ms));
    let covered_ranges_ms = end_ms.map(|end| vec![[0, end]]).unwrap_or_default();
    let source = match cache.source.as_str() {
        "import" => "import",
        "local-asr" => "local-asr",
        _ => "local-asr",
    };
    let language = cache
        .language
        .filter(|l| !l.trim().is_empty() && !l.eq_ignore_ascii_case("auto"));
    Ok(Some(TranscriptInput {
        source,
        language,
        coverage: "complete",
        covered_ranges_ms,
        end_ms,
        segments: cache.segments,
    }))
}

pub(crate) fn save_recording_cache(
    config: &Config,
    record: &Recording,
    source: &str,
    language: Option<String>,
    mut segments: Vec<Segment>,
) -> Result<()> {
    segments.sort_by_key(|s| (s.start_ms, s.end_ms));
    for s in &mut segments {
        s.epoch = 0;
        s.text = crate::clean_text(&s.text);
    }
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
        source: source.into(),
        language: language.filter(|l| !l.trim().is_empty() && !l.eq_ignore_ascii_case("auto")),
        segments,
    })?;
    ensure!(
        data.len() as u64 <= CACHE_LIMIT,
        "transcript cache too large"
    );
    crate::files::write_atomic(&path, &data, None)
}

pub(crate) fn transcribe_recording(
    config: &Config,
    store: &crate::store::Store,
    id: &str,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<Recording> {
    transcribe_recording_with(config, store, id, stop, |cfg, path, s| {
        crate::speech::transcribe(cfg, path, s, None)
    })
}

fn transcribe_recording_with(
    config: &Config,
    store: &crate::store::Store,
    id: &str,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    run_asr: impl FnOnce(
        &Config,
        &Path,
        &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Vec<Segment>>,
) -> Result<Recording> {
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
    if !audio_path.is_file() || record.size_bytes == 0 {
        bail!(
            DomainError::new(ErrorCode::RecordingNotTranscribable)
                .with("id", &record.id)
                .with("status", "missing_audio")
        );
    }
    if load_recording_cache(config, &record)?.is_some() {
        return Ok(record);
    }
    let probe = crate::recorder::probe(config, &record.path, stop)?;
    if probe["streams"][0]["codec_name"].as_str().is_none() {
        bail!(DomainError::new(ErrorCode::NoAudio));
    }
    let segments = run_asr(config, audio_path, stop)?;
    save_recording_cache(
        config,
        &record,
        "local-asr",
        Some(config.settings.subtitles.language.clone()),
        segments,
    )?;
    Ok(record)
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

    #[test]
    fn offline_recording_transcription_probes_caches_and_reuses_result() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = crate::store::Store::open(&config.data_dir.join("radio.db")).unwrap();
        let audio = dir.path().join("valid.mp3");
        let bytes = crate::test_support::fixture("libmp3lame", "mp3");
        fs::write(&audio, &bytes).unwrap();
        let rec = Recording {
            id: "rec-asr-ok".into(),
            stationuuid: "st-1".into(),
            station_name: "News".into(),
            track: None,
            source_url_resolved: "https://example.test/live".into(),
            started_at: "2026-12-18T09:00:00+00:00".into(),
            stopped_at: Some("2026-12-18T09:01:00+00:00".into()),
            media_duration_ms: Some(1_000),
            codec: "mp3".into(),
            container: "mp3".into(),
            path: audio.to_string_lossy().into(),
            final_path: None,
            size_bytes: bytes.len() as u64,
            status: "complete".into(),
            error: None,
            reconnects: 0,
            recovery_pending: false,
            requested_duration_ms: None,
            requested_until: None,
        };
        store.save_recording(&rec).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut calls = 0usize;
        transcribe_recording_with(&config, &store, &rec.id, &stop, |_, _, _| {
            calls += 1;
            Ok(vec![seg(100, 900, "Headline news")])
        })
        .unwrap();
        assert_eq!(calls, 1);

        // Second call reuses cache without invoking ASR again.
        transcribe_recording_with(&config, &store, &rec.id, &stop, |_, _, _| {
            calls += 1;
            Ok(vec![])
        })
        .unwrap();
        assert_eq!(calls, 1);

        let loaded = load_recording_cache(&config, &rec).unwrap();
        let page = build_page(
            rec.id.clone(),
            "recording",
            loaded,
            &TranscriptQuery::default(),
        )
        .unwrap();
        assert_eq!(page.source, Some("local-asr"));
        assert_eq!(page.status, "ok");
        assert_eq!(page.items[0].text, "Headline news");
    }
}
