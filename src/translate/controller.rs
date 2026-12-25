//! Podcast TUI background translation coordinator and CLI page translation helper.
use super::{
    BatchItem, PackId, cache, cue_key, detect_direction, models, should_skip_translation,
    worker::{DEFAULT_IDLE_TIMEOUT, ModelPaths, WorkerClient},
};
use crate::{
    config::{Config, SubtitleTranslationDirection, SubtitleTranslationMode},
    error::{DomainError, ErrorCode},
    speech::Segment,
};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Condvar, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const BATCH_SIZE: usize = 4;
const WINDOW_BEFORE: usize = 2;
const WINDOW_AFTER: usize = 15;
const MAX_CUE_ATTEMPTS: u8 = 2;
const MAX_CONSECUTIVE_EMPTY: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TranslationStatus {
    #[default]
    Idle,
    Loading,
    Translating,
    Done,
    ModelMissing(PackId),
    Unsupported,
    Busy,
    Failed(String),
}

/// Shared O(1)-clonable translation map keyed by `cue_key(start_ms, end_ms, text)`.
/// Stores `(entry_revision, translated_text)` so TUI caches can re-wrap only the
/// cues whose translations arrived since the last render.
#[derive(Debug, Clone)]
pub struct SharedTranslations {
    inner: Arc<RwLock<HashMap<String, (u64, String)>>>,
}

impl Default for SharedTranslations {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl SharedTranslations {
    pub fn get(&self, key: &str) -> Option<(u64, String)> {
        self.inner.read().unwrap().get(key).cloned()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.read().unwrap().is_empty()
    }

    #[cfg(test)]
    pub(crate) fn insert_for_test(&self, rev: u64, key: String, text: String) {
        self.insert_batch(rev, &[(key, text)]);
    }

    fn clear(&self) {
        self.inner.write().unwrap().clear();
    }

    fn insert_batch(&self, rev: u64, items: &[(String, String)]) -> usize {
        let mut guard = self.inner.write().unwrap();
        let mut added = 0;
        for (k, v) in items {
            let trimmed = v.trim();
            if k.is_empty() || trimmed.is_empty() {
                continue;
            }
            if guard
                .insert(k.clone(), (rev, crate::clean_text(trimmed)))
                .is_none()
            {
                added += 1;
            }
        }
        added
    }
}

#[derive(Debug, Clone, Default)]
pub struct TranslationSnapshot {
    pub mode: SubtitleTranslationMode,
    pub direction: SubtitleTranslationDirection,
    pub pack: Option<PackId>,
    pub status: TranslationStatus,
    pub translated_count: usize,
    pub total_count: usize,
    pub revision: u64,
    pub entries: SharedTranslations,
}

impl PartialEq for TranslationSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.direction == other.direction
            && self.pack == other.pack
            && self.status == other.status
            && self.translated_count == other.translated_count
            && self.total_count == other.total_count
            && self.revision == other.revision
    }
}

impl Eq for TranslationSnapshot {}

#[derive(Clone)]
struct PreparedCue {
    start_ms: u64,
    end_ms: u64,
    text: String,
    key: String,
    skip: bool,
}

struct ActiveJob {
    job_gen: u64,
    episode_id: String,
    media_fp: String,
    source_version: String,
    db_epoch: i64,
    pack: PackId,
    paths: ModelPaths,
    cues: Vec<PreparedCue>,
    known_keys: HashSet<String>,
    translated_keys: HashSet<String>,
    attempts: HashMap<String, u8>,
    failed_keys: HashSet<String>,
    translatable_total: usize,
    forward_cursor: usize,
    backfill_cursor: usize,
    last_anchor: Option<usize>,
    asr_active: bool,
    config: Config,
}

impl ActiveJob {
    fn merge_cues(&mut self, history: &VecDeque<Segment>, existing: &SharedTranslations) -> bool {
        if history.is_empty() {
            return false;
        }
        // Fast path: check if only tail cues were appended (common progressive ASR case).
        let mut added_any = false;
        let existing_guard = existing.inner.read().unwrap();
        let all_append =
            self.cues.len() <= history.len()
                && self.cues.iter().zip(history.iter()).all(|(a, b)| {
                    a.start_ms == b.start_ms && a.end_ms == b.end_ms && a.text == b.text
                });
        if all_append {
            for seg in history.iter().skip(self.cues.len()) {
                let key = cue_key(seg.start_ms, seg.end_ms, &seg.text);
                if self.known_keys.insert(key.clone()) {
                    let skip = should_skip_translation(&seg.text);
                    if !skip {
                        self.translatable_total += 1;
                        if existing_guard.contains_key(&key) {
                            self.translated_keys.insert(key.clone());
                        }
                    }
                    self.cues.push(PreparedCue {
                        start_ms: seg.start_ms,
                        end_ms: seg.end_ms,
                        text: seg.text.clone(),
                        key,
                        skip,
                    });
                    added_any = true;
                }
            }
            return added_any;
        }

        // General path: out-of-order backfill merge (rebuild cue vector reusing known keys).
        let mut next_cues = Vec::with_capacity(history.len());
        let mut next_known = HashSet::with_capacity(history.len());
        let mut next_total = 0usize;
        let mut next_translated = HashSet::new();
        for seg in history {
            let key = cue_key(seg.start_ms, seg.end_ms, &seg.text);
            if !next_known.insert(key.clone()) {
                continue;
            }
            let skip = should_skip_translation(&seg.text);
            if !skip {
                next_total += 1;
                if existing_guard.contains_key(&key) || self.translated_keys.contains(&key) {
                    next_translated.insert(key.clone());
                }
            }
            next_cues.push(PreparedCue {
                start_ms: seg.start_ms,
                end_ms: seg.end_ms,
                text: seg.text.clone(),
                key,
                skip,
            });
        }
        if next_known != self.known_keys {
            self.cues = next_cues;
            self.known_keys = next_known;
            self.translatable_total = next_total;
            self.translated_keys = next_translated;
            self.forward_cursor = 0;
            self.backfill_cursor = 0;
            self.last_anchor = None;
            added_any = true;
        }
        added_any
    }

    fn next_batch(&mut self, position_ms: u64, max_items: usize) -> Vec<BatchItem> {
        let n = self.cues.len();
        if n == 0 || max_items == 0 {
            return vec![];
        }
        let anchor = self
            .cues
            .partition_point(|c| c.start_ms <= position_ms)
            .saturating_sub(1)
            .min(n - 1);
        if self.last_anchor != Some(anchor) {
            self.last_anchor = Some(anchor);
            self.forward_cursor = (anchor + WINDOW_AFTER + 1).min(n);
            self.backfill_cursor = 0;
        }
        let win_start = anchor.saturating_sub(WINDOW_BEFORE);
        let win_end = (anchor + WINDOW_AFTER + 1).min(n);

        let mut out = Vec::with_capacity(max_items);
        let mut seen = HashSet::with_capacity(max_items);

        let mut collect = |lo: usize, hi: usize, cues: &[PreparedCue], out: &mut Vec<BatchItem>| {
            for cue in &cues[lo..hi] {
                if out.len() >= max_items {
                    break;
                }
                if cue.skip
                    || self.failed_keys.contains(&cue.key)
                    || self.translated_keys.contains(&cue.key)
                    || !seen.insert(cue.key.clone())
                {
                    continue;
                }
                out.push(BatchItem {
                    key: cue.key.clone(),
                    text: cue.text.clone(),
                });
            }
        };

        collect(anchor, win_end, &self.cues, &mut out);
        collect(win_start, anchor, &self.cues, &mut out);

        if out.len() < max_items {
            let start_fwd = win_end.max(self.forward_cursor);
            let mut i = start_fwd;
            let mut added = 0;
            while i < n && out.len() < max_items {
                let cue = &self.cues[i];
                if cue.skip
                    || self.failed_keys.contains(&cue.key)
                    || self.translated_keys.contains(&cue.key)
                    || !seen.insert(cue.key.clone())
                {
                    if i == self.forward_cursor {
                        self.forward_cursor += 1;
                    }
                    i += 1;
                    continue;
                }
                out.push(BatchItem {
                    key: cue.key.clone(),
                    text: cue.text.clone(),
                });
                added += 1;
                i += 1;
            }
            if added == 0 && start_fwd <= self.forward_cursor {
                self.forward_cursor = n;
            }
        }

        if out.len() < max_items {
            let mut i = self.backfill_cursor;
            let mut added = 0;
            while i < win_start && out.len() < max_items {
                let cue = &self.cues[i];
                if cue.skip
                    || self.failed_keys.contains(&cue.key)
                    || self.translated_keys.contains(&cue.key)
                    || !seen.insert(cue.key.clone())
                {
                    if i == self.backfill_cursor {
                        self.backfill_cursor += 1;
                    }
                    i += 1;
                    continue;
                }
                out.push(BatchItem {
                    key: cue.key.clone(),
                    text: cue.text.clone(),
                });
                added += 1;
                i += 1;
            }
            if added == 0 {
                self.backfill_cursor = win_start;
            }
        }

        out
    }
}

struct SharedState {
    job: Option<ActiveJob>,
    shutdown: bool,
    status: TranslationStatus,
    translated_count: usize,
    total_count: usize,
    revision: u64,
    pack: Option<PackId>,
    entries: SharedTranslations,
}

struct WorkerRuntime {
    state: Arc<Mutex<SharedState>>,
    cond: Arc<Condvar>,
    position_ms: Arc<AtomicU64>,
    cancel_current: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WorkerRuntime {
    fn start(entries: SharedTranslations) -> Self {
        let state = Arc::new(Mutex::new(SharedState {
            job: None,
            shutdown: false,
            status: TranslationStatus::Idle,
            translated_count: 0,
            total_count: 0,
            revision: 0,
            pack: None,
            entries,
        }));
        let cond = Arc::new(Condvar::new());
        let position_ms = Arc::new(AtomicU64::new(0));
        let cancel_current = Arc::new(AtomicBool::new(false));

        let st = state.clone();
        let cv = cond.clone();
        let pos = position_ms.clone();
        let cancel = cancel_current.clone();

        let handle = thread::Builder::new()
            .name("radio-translate-coord".into())
            .spawn(move || run_worker_loop(st, cv, pos, cancel))
            .ok();

        Self {
            state,
            cond,
            position_ms,
            cancel_current,
            handle,
        }
    }
}

impl Drop for WorkerRuntime {
    fn drop(&mut self) {
        self.cancel_current.store(true, Ordering::Relaxed);
        {
            let mut st = self.state.lock().unwrap();
            st.shutdown = true;
            st.job = None;
        }
        self.cond.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_worker_loop(
    state: Arc<Mutex<SharedState>>,
    cond: Arc<Condvar>,
    position_ms: Arc<AtomicU64>,
    cancel_current: Arc<AtomicBool>,
) {
    let mut client = WorkerClient::new();
    let mut consecutive_empty = 0usize;
    let mut last_job_gen = 0u64;

    loop {
        let work = {
            let mut st = state.lock().unwrap();
            loop {
                if st.shutdown {
                    client.close();
                    return;
                }
                let pos_ms = position_ms.load(Ordering::Relaxed);
                if let Some(job) = st.job.as_mut() {
                    if job.job_gen != last_job_gen {
                        last_job_gen = job.job_gen;
                        consecutive_empty = 0;
                    }
                    let batch = job.next_batch(pos_ms, BATCH_SIZE);
                    if !batch.is_empty() {
                        let req = (
                            job.job_gen,
                            job.config.clone(),
                            job.episode_id.clone(),
                            job.media_fp.clone(),
                            job.source_version.clone(),
                            job.db_epoch,
                            job.pack,
                            job.paths.clone(),
                            batch,
                        );
                        if !matches!(st.status, TranslationStatus::Translating) {
                            st.status = TranslationStatus::Translating;
                            st.revision += 1;
                        }
                        break Some(req);
                    }
                    if !job.asr_active {
                        if !matches!(
                            st.status,
                            TranslationStatus::Done | TranslationStatus::Failed(_)
                        ) {
                            st.status = TranslationStatus::Done;
                            st.revision += 1;
                        }
                        st.job = None;
                    }
                }
                let (guard, timed_out) = cond.wait_timeout(st, Duration::from_secs(5)).unwrap();
                st = guard;
                if timed_out.timed_out() {
                    client.reclaim_if_idle();
                }
            }
        };

        let Some((
            job_gen,
            config,
            episode_id,
            media_fp,
            source_version,
            db_epoch,
            pack,
            paths,
            batch,
        )) = work
        else {
            continue;
        };

        // Acquire cross-process translation inference lock and shared model lock per batch
        // so competing CLI commands or model removal stay coordinated cleanly.
        let inf_lock = match models::acquire_inference(&config) {
            Ok(lock) => lock,
            Err(err)
                if err
                    .downcast_ref::<DomainError>()
                    .is_some_and(|e| e.code == ErrorCode::TranslateBusy) =>
            {
                let mut st = state.lock().unwrap();
                if st.job.as_ref().is_some_and(|j| j.job_gen == job_gen) {
                    if st.status != TranslationStatus::Busy {
                        st.status = TranslationStatus::Busy;
                        st.revision += 1;
                    }
                    let _ = cond.wait_timeout(st, Duration::from_millis(500)).unwrap();
                }
                continue;
            }
            Err(err) => {
                let mut st = state.lock().unwrap();
                if st.job.as_ref().is_some_and(|j| j.job_gen == job_gen) {
                    st.status = TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                    st.revision += 1;
                    st.job = None;
                }
                continue;
            }
        };
        let _res_lock = match models::lock_resources(&config, false) {
            Ok(lock) => lock,
            Err(_) => {
                drop(inf_lock);
                let st = state.lock().unwrap();
                let _ = cond.wait_timeout(st, Duration::from_millis(500)).unwrap();
                continue;
            }
        };

        let result = client.translate_batch(pack, &paths, &batch, &cancel_current);
        drop(_res_lock);
        drop(inf_lock);

        match result {
            Ok(items) => {
                let req_keys: HashSet<&str> = batch.iter().map(|b| b.key.as_str()).collect();
                let mut pairs = Vec::with_capacity(items.len());
                let mut matched_keys = HashSet::with_capacity(items.len());
                for item in items {
                    let trimmed = item.text.trim();
                    if req_keys.contains(item.key.as_str()) && !trimmed.is_empty() {
                        matched_keys.insert(item.key.clone());
                        pairs.push((item.key, trimmed.to_owned()));
                    }
                }
                if !pairs.is_empty() {
                    let _ = cache::upsert_entries(
                        &config,
                        "episode",
                        &episode_id,
                        &media_fp,
                        &source_version,
                        db_epoch,
                        pack,
                        &pairs,
                    );
                }

                let mut st = state.lock().unwrap();
                let is_current = st.job.as_ref().is_some_and(|j| j.job_gen == job_gen);
                if !is_current {
                    continue;
                }
                if pairs.is_empty() {
                    consecutive_empty += 1;
                } else {
                    consecutive_empty = 0;
                    let next_rev = st.revision + 1;
                    st.entries.insert_batch(next_rev, &pairs);
                    st.revision = next_rev;
                }
                let mut failed_out = false;
                let mut counts = None;
                if let Some(job) = st.job.as_mut() {
                    for req in &batch {
                        if matched_keys.contains(&req.key) {
                            job.translated_keys.insert(req.key.clone());
                            job.attempts.remove(&req.key);
                            job.failed_keys.remove(&req.key);
                        } else {
                            let tries = job.attempts.entry(req.key.clone()).or_insert(0);
                            *tries += 1;
                            if *tries >= MAX_CUE_ATTEMPTS {
                                job.failed_keys.insert(req.key.clone());
                            }
                        }
                    }
                    counts = Some((job.translated_keys.len(), job.translatable_total));
                    if consecutive_empty >= MAX_CONSECUTIVE_EMPTY {
                        failed_out = true;
                    }
                }
                if let Some((done, total)) = counts {
                    st.translated_count = done;
                    st.total_count = total;
                }
                if failed_out {
                    st.status = TranslationStatus::Failed(
                        "translation worker returned empty batches".into(),
                    );
                    st.revision += 1;
                    st.job = None;
                }
            }
            Err(err) => {
                if err
                    .downcast_ref::<DomainError>()
                    .is_some_and(|e| e.code == ErrorCode::Cancelled)
                {
                    continue;
                }
                let mut st = state.lock().unwrap();
                if st.job.as_ref().is_some_and(|j| j.job_gen == job_gen) {
                    st.status = TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                    st.revision += 1;
                    st.job = None;
                }
            }
        }
        let _ = DEFAULT_IDLE_TIMEOUT;
    }
}

#[derive(PartialEq, Eq)]
struct SessionKey {
    playback_gen: u64,
    episode_id: String,
    media_fp: String,
    source_version: String,
    direction: SubtitleTranslationDirection,
}

/// Engine-owned controller driving podcast TUI subtitle translation.
#[derive(Default)]
pub struct Controller {
    pub snapshot: TranslationSnapshot,
    runtime: Option<WorkerRuntime>,
    session_key: Option<SessionKey>,
    resolved_pack: Option<PackId>,
    job_gen: u64,
    last_history_len: usize,
    last_worker_rev: u64,
}

impl Controller {
    fn ensure_runtime(&mut self) -> &mut WorkerRuntime {
        let entries = self.snapshot.entries.clone();
        self.runtime
            .get_or_insert_with(|| WorkerRuntime::start(entries))
    }

    pub fn cancel(&mut self) {
        self.session_key = None;
        self.resolved_pack = None;
        self.last_history_len = 0;
        if let Some(rt) = &self.runtime {
            rt.cancel_current.store(true, Ordering::Relaxed);
            let mut st = rt.state.lock().unwrap();
            st.job = None;
            st.status = TranslationStatus::Idle;
            st.translated_count = 0;
            st.total_count = 0;
            st.pack = None;
            st.revision += 1;
            rt.cond.notify_all();
        }
        self.snapshot.entries.clear();
        self.snapshot.pack = None;
        self.snapshot.status = TranslationStatus::Idle;
        self.snapshot.translated_count = 0;
        self.snapshot.total_count = 0;
        self.snapshot.revision += 1;
    }

    pub fn clear_for_non_podcast(&mut self, config: &Config) {
        let mode = config.settings.subtitles.translation.mode;
        let dir = config.settings.subtitles.translation.direction;
        if self.session_key.is_some()
            || !self.snapshot.entries.is_empty()
            || self.snapshot.status != TranslationStatus::Idle
        {
            self.cancel();
        }
        if self.snapshot.mode != mode || self.snapshot.direction != dir {
            self.snapshot.mode = mode;
            self.snapshot.direction = dir;
            self.snapshot.revision += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_episode(
        &mut self,
        config: &Config,
        playback_gen: u64,
        episode: &crate::podcast::Episode,
        subtitles_enabled: bool,
        history: &Arc<VecDeque<Segment>>,
        source: Option<&str>,
        transcript_lang: Option<&str>,
        source_revision: Option<&str>,
        asr_active: bool,
    ) {
        let settings = &config.settings.subtitles.translation;
        let mode = settings.mode;
        let direction = settings.direction;

        if !subtitles_enabled || mode == SubtitleTranslationMode::Off {
            if self.session_key.is_some()
                || !self.snapshot.entries.is_empty()
                || self.snapshot.status != TranslationStatus::Idle
            {
                self.cancel();
            }
            if self.snapshot.mode != mode || self.snapshot.direction != direction {
                self.snapshot.mode = mode;
                self.snapshot.direction = direction;
                self.snapshot.revision += 1;
            }
            return;
        }

        if self.snapshot.mode != mode || self.snapshot.direction != direction {
            self.snapshot.mode = mode;
            self.snapshot.direction = direction;
            self.snapshot.revision += 1;
        }

        if history.is_empty() {
            if self.session_key.is_some() {
                self.cancel();
                self.snapshot.mode = mode;
                self.snapshot.direction = direction;
            }
            return;
        }

        let media_fp = cache::episode_media_fingerprint(episode);
        let src = source.unwrap_or("episode");
        let source_version =
            cache::source_version_tag(src, transcript_lang, source_revision.unwrap_or(src));
        let next_key = SessionKey {
            playback_gen,
            episode_id: episode.id.clone(),
            media_fp: media_fp.clone(),
            source_version: source_version.clone(),
            direction,
        };

        let need_start = self.session_key.as_ref() != Some(&next_key)
            || (self.resolved_pack.is_none() && history.len() != self.last_history_len);

        if need_start {
            let cue_texts: Vec<&str> = history.iter().map(|s| s.text.as_str()).collect();
            let pack = detect_direction(
                &cue_texts,
                direction,
                transcript_lang,
                &config.settings.subtitles.language,
            );
            self.session_key = Some(next_key);
            self.last_history_len = history.len();
            self.resolved_pack = pack;

            let Some(pack) = pack else {
                if let Some(rt) = &self.runtime {
                    rt.cancel_current.store(true, Ordering::Relaxed);
                    let mut st = rt.state.lock().unwrap();
                    st.job = None;
                }
                self.snapshot.entries.clear();
                self.snapshot.pack = None;
                self.snapshot.status = TranslationStatus::Unsupported;
                self.snapshot.translated_count = 0;
                self.snapshot.total_count = 0;
                self.snapshot.revision += 1;
                return;
            };

            // Load any cached translations read-only first so cached lines render immediately.
            let cached = cache::load_entries(
                config,
                "episode",
                &episode.id,
                &media_fp,
                Some(&source_version),
                pack,
            )
            .unwrap_or_default();

            self.snapshot.entries.clear();
            let next_rev = self.snapshot.revision + 1;
            let cached_pairs: Vec<(String, String)> = cached.into_iter().collect();
            self.snapshot.entries.insert_batch(next_rev, &cached_pairs);
            self.snapshot.revision = next_rev;
            self.snapshot.pack = Some(pack);

            let mut cues = Vec::with_capacity(history.len());
            let mut known_keys = HashSet::with_capacity(history.len());
            let mut translated_keys = HashSet::new();
            let mut translatable_total = 0usize;
            for seg in history.iter() {
                let key = cue_key(seg.start_ms, seg.end_ms, &seg.text);
                if !known_keys.insert(key.clone()) {
                    continue;
                }
                let skip = should_skip_translation(&seg.text);
                if !skip {
                    translatable_total += 1;
                    if self.snapshot.entries.get(&key).is_some() {
                        translated_keys.insert(key.clone());
                    }
                }
                cues.push(PreparedCue {
                    start_ms: seg.start_ms,
                    end_ms: seg.end_ms,
                    text: seg.text.clone(),
                    key,
                    skip,
                });
            }
            self.snapshot.translated_count = translated_keys.len();
            self.snapshot.total_count = translatable_total;

            if translated_keys.len() >= translatable_total && !asr_active {
                self.snapshot.status = TranslationStatus::Done;
                self.snapshot.revision += 1;
                return;
            }

            let paths = match models::resolve_model_paths(config, pack) {
                Ok((paths, _lock)) => paths,
                Err(_) => {
                    self.snapshot.status = TranslationStatus::ModelMissing(pack);
                    self.snapshot.revision += 1;
                    return;
                }
            };

            let db_epoch = match cache::prepare_item(
                config,
                "episode",
                &episode.id,
                &media_fp,
                &source_version,
            ) {
                Ok(ep) => ep,
                Err(err) => {
                    self.snapshot.status =
                        TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                    self.snapshot.revision += 1;
                    return;
                }
            };

            self.job_gen = self.job_gen.wrapping_add(1);
            let job_gen = self.job_gen;
            let initial_translated = self.snapshot.translated_count;
            let worker_rev = {
                let rt = self.ensure_runtime();
                rt.cancel_current.store(false, Ordering::Relaxed);
                rt.position_ms.store(episode.position_ms, Ordering::Relaxed);
                let rev = {
                    let mut st = rt.state.lock().unwrap();
                    st.job = Some(ActiveJob {
                        job_gen,
                        episode_id: episode.id.clone(),
                        media_fp,
                        source_version,
                        db_epoch,
                        pack,
                        paths,
                        cues,
                        known_keys,
                        translated_keys,
                        attempts: HashMap::new(),
                        failed_keys: HashSet::new(),
                        translatable_total,
                        forward_cursor: 0,
                        backfill_cursor: 0,
                        last_anchor: None,
                        asr_active,
                        config: config.clone(),
                    });
                    st.status = TranslationStatus::Loading;
                    st.translated_count = initial_translated;
                    st.total_count = translatable_total;
                    st.pack = Some(pack);
                    st.revision += 1;
                    st.revision
                };
                rt.cond.notify_all();
                rev
            };
            self.last_worker_rev = worker_rev;
            self.snapshot.status = TranslationStatus::Loading;
            self.snapshot.revision += 1;
            return;
        }

        // Ongoing session: update follow cursor, merge newly arrived ASR cues, and sync worker state.
        if let Some(rt) = &self.runtime {
            rt.position_ms.store(episode.position_ms, Ordering::Relaxed);
            let mut st = rt.state.lock().unwrap();
            let mut wake = false;
            let mut merged_counts = None;
            if let Some(job) = st.job.as_mut() {
                if job.asr_active != asr_active {
                    job.asr_active = asr_active;
                    wake = true;
                }
                if history.len() != self.last_history_len {
                    self.last_history_len = history.len();
                    if job.merge_cues(history, &self.snapshot.entries) {
                        merged_counts = Some((job.translated_keys.len(), job.translatable_total));
                        wake = true;
                    }
                }
            } else if history.len() != self.last_history_len && self.resolved_pack.is_some() {
                // Worker finished earlier (e.g. Done) and new cues arrived: restart seamlessly next tick.
                self.session_key = None;
            }
            if let Some((done, total)) = merged_counts {
                st.translated_count = done;
                st.total_count = total;
                st.revision += 1;
            }
            if st.revision != self.last_worker_rev {
                self.last_worker_rev = st.revision;
                self.snapshot.status = st.status.clone();
                self.snapshot.translated_count = st.translated_count;
                self.snapshot.total_count = st.total_count;
                self.snapshot.pack = st.pack;
                self.snapshot.revision += 1;
            }
            if wake {
                rt.cond.notify_all();
            }
        }
    }
}

pub struct PageTranslationResult {
    pub pack: Option<PackId>,
    pub status: &'static str,
    pub translations: HashMap<String, String>,
}

/// Resolves translations for the requested page of cues only (never translating
/// other pages). Cache hits never require the model or inference lock.
#[allow(clippy::too_many_arguments)]
pub fn translate_page_cues(
    config: &Config,
    item_kind: &str,
    item_id: &str,
    media_fingerprint: &str,
    source_version: &str,
    transcript_lang: Option<&str>,
    all_sample_texts: &[&str],
    page_cues: &[crate::transcript::TranscriptCue],
    direction: SubtitleTranslationDirection,
    allow_translate: bool,
    stop: &AtomicBool,
    mut verify_before_commit: impl FnMut() -> Result<()>,
) -> Result<PageTranslationResult> {
    let sample_texts: Vec<&str> = if all_sample_texts.is_empty() {
        page_cues.iter().map(|c| c.text.as_str()).collect()
    } else {
        all_sample_texts.to_vec()
    };
    let Some(pack) = detect_direction(
        &sample_texts,
        direction,
        transcript_lang,
        &config.settings.subtitles.language,
    ) else {
        return Ok(PageTranslationResult {
            pack: None,
            status: "unsupported",
            translations: HashMap::new(),
        });
    };

    let page_keys: Vec<String> = page_cues
        .iter()
        .filter(|c| !should_skip_translation(&c.text))
        .map(|c| cue_key(c.start_ms, c.end_ms, &c.text))
        .collect();
    let page_key_refs: Vec<&str> = page_keys.iter().map(String::as_str).collect();
    let cached = cache::load_entries_for_keys(
        config,
        item_kind,
        item_id,
        media_fingerprint,
        Some(source_version),
        pack,
        &page_key_refs,
    )?;

    let mut page_translations = HashMap::new();
    let mut missing = Vec::new();
    let mut seen_missing = HashSet::new();

    for cue in page_cues {
        if should_skip_translation(&cue.text) {
            continue;
        }
        let key = cue_key(cue.start_ms, cue.end_ms, &cue.text);
        if let Some(tr) = cached.get(&key) {
            page_translations.insert(key, tr.clone());
        } else if seen_missing.insert(key.clone()) {
            missing.push(BatchItem {
                key,
                text: cue.text.clone(),
            });
        }
    }

    if missing.is_empty() {
        return Ok(PageTranslationResult {
            pack: Some(pack),
            status: "complete",
            translations: page_translations,
        });
    }

    if !allow_translate {
        let status = if !page_translations.is_empty() {
            "partial"
        } else {
            "untranslated"
        };
        return Ok(PageTranslationResult {
            pack: Some(pack),
            status,
            translations: page_translations,
        });
    }

    crate::error::check_cancelled(stop)?;
    let (paths, _res_lock) = models::resolve_model_paths(config, pack)?;
    let _inf_lock = models::acquire_inference(config)?;
    verify_before_commit()?;
    let db_epoch = cache::prepare_item(
        config,
        item_kind,
        item_id,
        media_fingerprint,
        source_version,
    )?;

    let mut client = WorkerClient::new();
    for chunk in missing.chunks(BATCH_SIZE) {
        crate::error::check_cancelled(stop)?;
        let out = client.translate_batch(pack, &paths, chunk, stop)?;
        let req_keys: HashSet<&str> = chunk.iter().map(|c| c.key.as_str()).collect();
        let mut pairs = Vec::with_capacity(out.len());
        for item in out {
            let trimmed = item.text.trim();
            if req_keys.contains(item.key.as_str()) && !trimmed.is_empty() {
                let cleaned = crate::clean_text(trimmed);
                page_translations.insert(item.key.clone(), cleaned.clone());
                pairs.push((item.key, cleaned));
            }
        }
        if !pairs.is_empty() {
            verify_before_commit()?;
            let written = cache::upsert_entries(
                config,
                item_kind,
                item_id,
                media_fingerprint,
                source_version,
                db_epoch,
                pack,
                &pairs,
            )?;
            if !written {
                anyhow::bail!(
                    DomainError::new(ErrorCode::TranslateFailed)
                        .with("detail", "transcript changed during translation")
                );
            }
        }
    }
    client.close();

    let all_translated = page_cues
        .iter()
        .filter(|c| !should_skip_translation(&c.text))
        .all(|c| page_translations.contains_key(&cue_key(c.start_ms, c.end_ms, &c.text)));
    let status = if all_translated {
        "complete"
    } else if !page_translations.is_empty() {
        "partial"
    } else {
        "untranslated"
    };
    Ok(PageTranslationResult {
        pack: Some(pack),
        status,
        translations: page_translations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_translations_keeps_per_entry_revisions_and_batch_priority_follows_anchor() {
        let shared = SharedTranslations::default();
        assert_eq!(shared.insert_batch(1, &[("k1".into(), "译文一".into())]), 1);
        assert_eq!(shared.get("k1"), Some((1, "译文一".into())));

        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let cues: Vec<PreparedCue> = (0..30)
            .map(|i| PreparedCue {
                start_ms: i * 1000,
                end_ms: i * 1000 + 800,
                text: format!("Sentence number {i}"),
                key: format!("k{i}"),
                skip: false,
            })
            .collect();
        let known_keys: HashSet<String> = cues.iter().map(|c| c.key.clone()).collect();
        let mut job = ActiveJob {
            job_gen: 1,
            episode_id: "ep".into(),
            media_fp: "fp".into(),
            source_version: "sv".into(),
            db_epoch: 1,
            pack: PackId::EnZh,
            paths: ModelPaths {
                model: dir.path().join("m"),
                src_vocab: dir.path().join("s"),
                trg_vocab: dir.path().join("t"),
            },
            cues,
            known_keys,
            translated_keys: HashSet::new(),
            attempts: HashMap::new(),
            failed_keys: HashSet::new(),
            translatable_total: 30,
            forward_cursor: 0,
            backfill_cursor: 0,
            last_anchor: None,
            asr_active: false,
            config,
        };
        let batch = job.next_batch(15_200, 4);
        let keys: Vec<&str> = batch.iter().map(|b| b.key.as_str()).collect();
        assert_eq!(keys, ["k15", "k16", "k17", "k18"]);
    }
}
