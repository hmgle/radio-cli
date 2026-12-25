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

    pub(crate) fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<String, (u64, String)>> {
        self.inner.read().unwrap()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.read().unwrap().is_empty()
    }

    #[cfg(test)]
    pub(crate) fn insert_for_test(&self, rev: u64, key: String, text: String) {
        self.insert_batch(rev, &[(key, text)]);
    }

    fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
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
            && self.entries.ptr_eq(&other.entries)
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
    cancel: Arc<AtomicBool>,
    entries: SharedTranslations,
    episode: crate::podcast::Episode,
    source: String,
    media_fp: String,
    source_version: String,
    db_epoch: Option<i64>,
    pack: PackId,
    paths: Option<ModelPaths>,
    cues: Vec<PreparedCue>,
    known_keys: HashSet<String>,
    translated_keys: HashSet<String>,
    pending_cache_keys: Vec<String>,
    attempts: HashMap<String, u8>,
    failed_keys: HashSet<String>,
    translatable_total: usize,
    forward_cursor: usize,
    backfill_cursor: usize,
    last_anchor: Option<usize>,
    asr_active: bool,
    terminal: bool,
    config: Config,
}

impl ActiveJob {
    /// Merges newly arrived or backfilled cues into `self`, returning
    /// `(changed, newly_added_uncached_translatable_keys)`.
    fn merge_cues(
        &mut self,
        history: &VecDeque<Segment>,
        existing: &SharedTranslations,
    ) -> (bool, Vec<String>) {
        if history.is_empty() {
            return (false, Vec::new());
        }
        // Fast path: check if only tail cues were appended (common progressive ASR case).
        let mut added_any = false;
        let mut added_keys = Vec::new();
        let existing_guard = existing.read();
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
                        } else {
                            added_keys.push(key.clone());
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
            return (added_any, added_keys);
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
                } else if !self.known_keys.contains(&key) {
                    added_keys.push(key.clone());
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
        (added_any, added_keys)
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

struct PendingStart {
    job_gen: u64,
    cancel: Arc<AtomicBool>,
    entries: SharedTranslations,
    config: Config,
    episode: crate::podcast::Episode,
    source: String,
    media_fp: String,
    source_version: String,
    direction: SubtitleTranslationDirection,
    transcript_lang: Option<String>,
    history: Arc<VecDeque<Segment>>,
    asr_active: bool,
}

#[derive(Clone)]
struct WorkerOutput {
    job_gen: u64,
    status: TranslationStatus,
    pack: Option<PackId>,
    translated_count: usize,
    total_count: usize,
    revision: u64,
}

impl WorkerOutput {
    fn new(job_gen: u64, status: TranslationStatus, revision: u64) -> Self {
        Self {
            job_gen,
            status,
            pack: None,
            translated_count: 0,
            total_count: 0,
            revision,
        }
    }
}

struct SharedState {
    current_gen: u64,
    pending_start: Option<PendingStart>,
    pending_history: Option<(u64, Arc<VecDeque<Segment>>, bool)>,
    asr_active: bool,
    shutdown: bool,
    output: WorkerOutput,
}

#[cfg(test)]
type WorkerClientFactory = Box<dyn Fn() -> WorkerClient + Send + Sync>;

struct WorkerRuntime {
    state: Arc<Mutex<SharedState>>,
    cond: Arc<Condvar>,
    position_ms: Arc<AtomicU64>,
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl WorkerRuntime {
    fn start(#[cfg(test)] client_factory: Option<Arc<WorkerClientFactory>>) -> Self {
        let state = Arc::new(Mutex::new(SharedState {
            current_gen: 0,
            pending_start: None,
            pending_history: None,
            asr_active: false,
            shutdown: false,
            output: WorkerOutput::new(0, TranslationStatus::Idle, 0),
        }));
        let cond = Arc::new(Condvar::new());
        let position_ms = Arc::new(AtomicU64::new(0));
        let done = Arc::new((Mutex::new(false), Condvar::new()));

        let st = state.clone();
        let cv = cond.clone();
        let pos = position_ms.clone();
        let done_signal = done.clone();

        let handle = thread::Builder::new()
            .name("radio-translate-coord".into())
            .spawn(move || {
                #[cfg(test)]
                let client = client_factory
                    .as_ref()
                    .map_or_else(WorkerClient::new, |f| f());
                #[cfg(not(test))]
                let client = WorkerClient::new();
                run_worker_loop(st, cv, pos, client);
                let (lock, cvar) = &*done_signal;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            })
            .ok();

        Self {
            state,
            cond,
            position_ms,
            done,
            handle,
        }
    }

    fn shutdown_bounded(&mut self, active_cancel: &AtomicBool) {
        active_cancel.store(true, Ordering::Relaxed);
        {
            let mut st = self.state.lock().unwrap();
            st.shutdown = true;
            st.pending_start = None;
            st.pending_history = None;
        }
        self.cond.notify_all();
        if let Some(handle) = self.handle.take() {
            let (lock, cvar) = &*self.done;
            let guard = lock.lock().unwrap();
            let (guard, _) = cvar
                .wait_timeout_while(guard, Duration::from_millis(800), |finished| !*finished)
                .unwrap();
            if *guard {
                drop(guard);
                let _ = handle.join();
            }
            // If the worker is blocked in an uninterruptible OS/SQLite call past
            // the bounded budget, detach so TUI/Engine shutdown never hangs.
        }
    }
}

impl Drop for WorkerRuntime {
    fn drop(&mut self) {
        let dummy = AtomicBool::new(true);
        self.shutdown_bounded(&dummy);
    }
}

fn is_current_gen(state: &Mutex<SharedState>, job_gen: u64, cancel: &AtomicBool) -> bool {
    if cancel.load(Ordering::Relaxed) {
        return false;
    }
    let st = state.lock().unwrap();
    !st.shutdown && st.current_gen == job_gen
}

fn publish_if_current(
    state: &Mutex<SharedState>,
    job_gen: u64,
    cancel: &AtomicBool,
    update: impl FnOnce(&mut WorkerOutput),
) -> bool {
    if cancel.load(Ordering::Relaxed) {
        return false;
    }
    let mut st = state.lock().unwrap();
    if st.shutdown || st.current_gen != job_gen {
        return false;
    }
    st.output.job_gen = job_gen;
    update(&mut st.output);
    st.output.revision = st.output.revision.wrapping_add(1);
    true
}

fn is_sqlite_busy(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(ffi, _))
                if matches!(
                    ffi.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    })
}

fn wait_or_preempt(
    state: &Mutex<SharedState>,
    cond: &Condvar,
    job_gen: u64,
    cancel: &AtomicBool,
    dur: Duration,
) -> bool {
    let st = state.lock().unwrap();
    if st.shutdown || st.current_gen != job_gen || cancel.load(Ordering::Relaxed) {
        return false;
    }
    let (st, _) = cond.wait_timeout(st, dur).unwrap();
    !st.shutdown && st.current_gen == job_gen && !cancel.load(Ordering::Relaxed)
}

enum PrepareOutcome {
    Ready(Box<ActiveJob>),
    Unsupported(Box<PendingStart>),
    Terminal,
    Preempted,
}

fn prepare_job_off_thread(
    state: &Mutex<SharedState>,
    cond: &Condvar,
    start: PendingStart,
) -> PrepareOutcome {
    let job_gen = start.job_gen;
    let cancel = start.cancel.clone();
    if !is_current_gen(state, job_gen, &cancel) {
        return PrepareOutcome::Preempted;
    }

    let cue_texts: Vec<&str> = start.history.iter().map(|s| s.text.as_str()).collect();
    let pack = detect_direction(
        &cue_texts,
        start.direction,
        start.transcript_lang.as_deref(),
        &start.config.settings.subtitles.language,
    );
    let Some(pack) = pack else {
        publish_if_current(state, job_gen, &cancel, |out| {
            out.pack = None;
            out.status = TranslationStatus::Unsupported;
            out.translated_count = 0;
            out.total_count = 0;
        });
        return PrepareOutcome::Unsupported(Box::new(start));
    };

    let mut cues = Vec::with_capacity(start.history.len());
    let mut known_keys = HashSet::with_capacity(start.history.len());
    let mut query_keys = Vec::with_capacity(start.history.len());
    let mut translatable_total = 0usize;
    for seg in start.history.iter() {
        let key = cue_key(seg.start_ms, seg.end_ms, &seg.text);
        if !known_keys.insert(key.clone()) {
            continue;
        }
        let skip = should_skip_translation(&seg.text);
        if !skip {
            translatable_total += 1;
            query_keys.push(key.clone());
        }
        cues.push(PreparedCue {
            start_ms: seg.start_ms,
            end_ms: seg.end_ms,
            text: seg.text.clone(),
            key,
            skip,
        });
    }

    // Pure-read SQLite cache off the Engine thread for live history keys only.
    let key_refs: Vec<&str> = query_keys.iter().map(String::as_str).collect();
    let (cached, pending_cache_keys) = match cache::load_entries_for_keys(
        &start.config,
        "episode",
        &start.episode.id,
        &start.media_fp,
        Some(&start.source_version),
        pack,
        &key_refs,
    ) {
        Ok(map) => (map, Vec::new()),
        Err(err) => {
            if !is_current_gen(state, job_gen, &cancel) {
                return PrepareOutcome::Preempted;
            }
            if is_sqlite_busy(&err) {
                publish_if_current(state, job_gen, &cancel, |out| {
                    out.pack = Some(pack);
                    out.total_count = translatable_total;
                    out.status = TranslationStatus::Busy;
                });
                if !wait_or_preempt(state, cond, job_gen, &cancel, Duration::from_millis(300)) {
                    return PrepareOutcome::Preempted;
                }
                // Preserve all query_keys so the worker retries the SQLite read before
                // demanding a model or running inference.
                (HashMap::new(), query_keys)
            } else {
                publish_if_current(state, job_gen, &cancel, |out| {
                    out.pack = Some(pack);
                    out.status =
                        TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                });
                return PrepareOutcome::Terminal;
            }
        }
    };

    if !is_current_gen(state, job_gen, &cancel) {
        return PrepareOutcome::Preempted;
    }

    let mut translated_keys = HashSet::with_capacity(cached.len());
    let cached_pairs: Vec<(String, String)> = cached
        .into_iter()
        .filter(|(k, _)| known_keys.contains(k))
        .inspect(|(k, _)| {
            translated_keys.insert(k.clone());
        })
        .collect();
    if !cached_pairs.is_empty() {
        start.entries.insert_batch(1, &cached_pairs);
    }

    let done_count = translated_keys.len();
    let all_cached = pending_cache_keys.is_empty() && done_count >= translatable_total;
    if all_cached && !start.asr_active {
        publish_if_current(state, job_gen, &cancel, |out| {
            out.pack = Some(pack);
            out.translated_count = done_count;
            out.total_count = translatable_total;
            out.status = TranslationStatus::Done;
        });
        return PrepareOutcome::Ready(Box::new(ActiveJob {
            job_gen,
            cancel,
            entries: start.entries,
            episode: start.episode,
            source: start.source,
            media_fp: start.media_fp,
            source_version: start.source_version,
            db_epoch: None,
            pack,
            paths: None,
            cues,
            known_keys,
            translated_keys,
            pending_cache_keys,
            attempts: HashMap::new(),
            failed_keys: HashSet::new(),
            translatable_total,
            forward_cursor: 0,
            backfill_cursor: 0,
            last_anchor: None,
            asr_active: start.asr_active,
            terminal: true,
            config: start.config,
        }));
    }

    if pending_cache_keys.is_empty() {
        publish_if_current(state, job_gen, &cancel, |out| {
            out.pack = Some(pack);
            out.translated_count = done_count;
            out.total_count = translatable_total;
            out.status = TranslationStatus::Loading;
        });
    }

    PrepareOutcome::Ready(Box::new(ActiveJob {
        job_gen,
        cancel,
        entries: start.entries,
        episode: start.episode,
        source: start.source,
        media_fp: start.media_fp,
        source_version: start.source_version,
        db_epoch: None,
        pack,
        paths: None,
        cues,
        known_keys,
        translated_keys,
        pending_cache_keys,
        attempts: HashMap::new(),
        failed_keys: HashSet::new(),
        translatable_total,
        forward_cursor: 0,
        backfill_cursor: 0,
        last_anchor: None,
        asr_active: start.asr_active,
        terminal: false,
        config: start.config,
    }))
}

enum PrepareWait {
    Retry,
    Terminal,
    Preempted,
}

fn ensure_job_ready_for_inference(
    state: &Mutex<SharedState>,
    cond: &Condvar,
    job: &mut ActiveJob,
) -> std::result::Result<(ModelPaths, i64), PrepareWait> {
    if !is_current_gen(state, job.job_gen, &job.cancel) {
        return Err(PrepareWait::Preempted);
    }
    if job.paths.is_none() {
        match models::resolve_model_paths(&job.config, job.pack) {
            Ok((paths, _lock)) => {
                job.paths = Some(paths);
            }
            Err(err) => {
                if !is_current_gen(state, job.job_gen, &job.cancel) {
                    return Err(PrepareWait::Preempted);
                }
                match err.downcast_ref::<DomainError>().map(|e| e.code) {
                    Some(ErrorCode::TranslateBusy) => {
                        publish_if_current(state, job.job_gen, &job.cancel, |out| {
                            out.pack = Some(job.pack);
                            out.status = TranslationStatus::Busy;
                        });
                        if !wait_or_preempt(
                            state,
                            cond,
                            job.job_gen,
                            &job.cancel,
                            Duration::from_millis(300),
                        ) {
                            return Err(PrepareWait::Preempted);
                        }
                        return Err(PrepareWait::Retry);
                    }
                    Some(ErrorCode::TranslateModel | ErrorCode::TranslateIntegrity) => {
                        publish_if_current(state, job.job_gen, &job.cancel, |out| {
                            out.pack = Some(job.pack);
                            out.status = TranslationStatus::ModelMissing(job.pack);
                        });
                        job.terminal = true;
                        return Err(PrepareWait::Terminal);
                    }
                    _ => {
                        publish_if_current(state, job.job_gen, &job.cancel, |out| {
                            out.pack = Some(job.pack);
                            out.status =
                                TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                        });
                        job.terminal = true;
                        return Err(PrepareWait::Terminal);
                    }
                }
            }
        }
    }

    if job.db_epoch.is_none() {
        match crate::podcast::transcript::prepare_episode_translation_epoch_nonblocking(
            &job.config,
            &job.episode,
            &job.source,
            &job.source_version,
            &job.media_fp,
            job.asr_active,
            &job.cancel,
        ) {
            Ok(ep) => job.db_epoch = Some(ep),
            Err(err) => {
                if !is_current_gen(state, job.job_gen, &job.cancel)
                    || err
                        .downcast_ref::<DomainError>()
                        .is_some_and(|e| e.code == ErrorCode::Cancelled)
                {
                    return Err(PrepareWait::Preempted);
                }
                let is_busy = is_sqlite_busy(&err)
                    || err
                        .downcast_ref::<DomainError>()
                        .is_some_and(|e| e.code == ErrorCode::SubtitleBusy);
                if is_busy {
                    publish_if_current(state, job.job_gen, &job.cancel, |out| {
                        out.pack = Some(job.pack);
                        out.status = TranslationStatus::Busy;
                    });
                    if !wait_or_preempt(
                        state,
                        cond,
                        job.job_gen,
                        &job.cancel,
                        Duration::from_millis(200),
                    ) {
                        return Err(PrepareWait::Preempted);
                    }
                    return Err(PrepareWait::Retry);
                }
                publish_if_current(state, job.job_gen, &job.cancel, |out| {
                    out.pack = Some(job.pack);
                    out.status =
                        TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                });
                job.terminal = true;
                return Err(PrepareWait::Terminal);
            }
        }
    }

    Ok((job.paths.clone().unwrap(), job.db_epoch.unwrap()))
}

fn run_worker_loop(
    state: Arc<Mutex<SharedState>>,
    cond: Arc<Condvar>,
    position_ms: Arc<AtomicU64>,
    mut client: WorkerClient,
) {
    let mut active_job: Option<ActiveJob> = None;
    let mut unsupported_start: Option<PendingStart> = None;
    let mut consecutive_empty = 0usize;
    let mut entry_rev = 1u64;

    loop {
        enum NextStep {
            Start(Box<PendingStart>),
            MergeHistory(Arc<VecDeque<Segment>>, bool),
            StepJob,
            Wait,
            Exit,
        }

        let step = {
            let mut st = state.lock().unwrap();
            if st.shutdown {
                NextStep::Exit
            } else if let Some(pending) = st.pending_start.take() {
                active_job = None;
                unsupported_start = None;
                consecutive_empty = 0;
                NextStep::Start(Box::new(pending))
            } else {
                if active_job.as_ref().is_some_and(|j| {
                    j.job_gen != st.current_gen || j.cancel.load(Ordering::Relaxed)
                }) {
                    active_job = None;
                }
                if unsupported_start.as_ref().is_some_and(|u| {
                    u.job_gen != st.current_gen || u.cancel.load(Ordering::Relaxed)
                }) {
                    unsupported_start = None;
                }

                if let Some((h_gen, hist, asr_active)) = st.pending_history.take()
                    && h_gen == st.current_gen
                {
                    if let Some(mut unsup) = unsupported_start.take() {
                        unsup.history = hist;
                        unsup.asr_active = asr_active;
                        NextStep::Start(Box::new(unsup))
                    } else if active_job.is_some() {
                        NextStep::MergeHistory(hist, asr_active)
                    } else {
                        NextStep::Wait
                    }
                } else if let Some(job) = active_job.as_mut() {
                    job.asr_active = st.asr_active;
                    if job.terminal {
                        NextStep::Wait
                    } else {
                        NextStep::StepJob
                    }
                } else {
                    NextStep::Wait
                }
            }
        };

        match step {
            NextStep::Exit => {
                client.close();
                return;
            }
            NextStep::Wait => {
                let st = state.lock().unwrap();
                if st.shutdown {
                    drop(st);
                    client.close();
                    return;
                }
                if st.pending_start.is_some()
                    || st
                        .pending_history
                        .as_ref()
                        .is_some_and(|(g, _, _)| *g == st.current_gen)
                {
                    continue;
                }
                let (_guard, timed_out) = cond.wait_timeout(st, Duration::from_secs(5)).unwrap();
                if timed_out.timed_out() {
                    client.reclaim_if_idle();
                }
                continue;
            }
            NextStep::Start(pending) => {
                match prepare_job_off_thread(&state, &cond, *pending) {
                    PrepareOutcome::Ready(job) => {
                        active_job = Some(*job);
                        consecutive_empty = 0;
                    }
                    PrepareOutcome::Unsupported(unsup) => {
                        unsupported_start = Some(*unsup);
                    }
                    PrepareOutcome::Terminal | PrepareOutcome::Preempted => {}
                }
                continue;
            }
            NextStep::MergeHistory(hist, asr_active) => {
                if let Some(job) = active_job.as_mut() {
                    job.asr_active = asr_active;
                    let entries = job.entries.clone();
                    let (changed, added_keys) = job.merge_cues(&hist, &entries);
                    if !added_keys.is_empty() {
                        job.pending_cache_keys.extend(added_keys);
                    }
                    if changed {
                        let done = job.translated_keys.len();
                        let total = job.translatable_total;
                        let job_gen = job.job_gen;
                        let cancel = job.cancel.clone();
                        let mut resume_from_done = false;
                        publish_if_current(&state, job_gen, &cancel, |out| {
                            if matches!(out.status, TranslationStatus::Done) {
                                resume_from_done = true;
                            }
                            out.translated_count = done;
                            out.total_count = total;
                        });
                        if job.terminal && resume_from_done {
                            job.terminal = false;
                        }
                    }
                }
            }
            NextStep::StepJob => {}
        }

        let Some(job) = active_job.as_mut() else {
            continue;
        };
        if !is_current_gen(&state, job.job_gen, &job.cancel) {
            active_job = None;
            continue;
        }

        // Resolve any pending pure-read SQLite lookups (from initial BUSY or progressive appends/backfills)
        // BEFORE checking model availability or acquiring any inference lock.
        if !job.pending_cache_keys.is_empty() {
            let key_refs: Vec<&str> = job.pending_cache_keys.iter().map(String::as_str).collect();
            match cache::load_entries_for_keys(
                &job.config,
                "episode",
                &job.episode.id,
                &job.media_fp,
                Some(&job.source_version),
                job.pack,
                &key_refs,
            ) {
                Ok(hits) => {
                    job.pending_cache_keys.clear();
                    let pairs: Vec<(String, String)> = hits
                        .into_iter()
                        .filter(|(k, _)| job.known_keys.contains(k))
                        .collect();
                    if !pairs.is_empty() {
                        entry_rev = entry_rev.wrapping_add(1);
                        job.entries.insert_batch(entry_rev, &pairs);
                        for (k, _) in &pairs {
                            job.translated_keys.insert(k.clone());
                        }
                        publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                            out.pack = Some(job.pack);
                            out.translated_count = job.translated_keys.len();
                            out.total_count = job.translatable_total;
                            if matches!(out.status, TranslationStatus::Busy) {
                                out.status = TranslationStatus::Loading;
                            }
                        });
                    }
                }
                Err(err) if is_sqlite_busy(&err) => {
                    publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                        out.pack = Some(job.pack);
                        out.translated_count = job.translated_keys.len();
                        out.total_count = job.translatable_total;
                        out.status = TranslationStatus::Busy;
                    });
                    if !wait_or_preempt(
                        &state,
                        &cond,
                        job.job_gen,
                        &job.cancel,
                        Duration::from_millis(300),
                    ) {
                        active_job = None;
                    }
                    continue;
                }
                Err(err) => {
                    job.pending_cache_keys.clear();
                    publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                        out.pack = Some(job.pack);
                        out.status =
                            TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                    });
                    job.terminal = true;
                    continue;
                }
            }
            if !is_current_gen(&state, job.job_gen, &job.cancel) {
                active_job = None;
                continue;
            }
        }

        let pos_ms = position_ms.load(Ordering::Relaxed);
        let batch = job.next_batch(pos_ms, BATCH_SIZE);
        if batch.is_empty() {
            if !job.asr_active {
                let done = job.translated_keys.len();
                let total = job.translatable_total;
                let failed = job.failed_keys.len();
                publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                    out.pack = Some(job.pack);
                    out.translated_count = done;
                    out.total_count = total;
                    if !matches!(
                        out.status,
                        TranslationStatus::Done | TranslationStatus::Failed(_)
                    ) {
                        if failed == 0 && done >= total {
                            out.status = TranslationStatus::Done;
                        } else {
                            let missing = total.saturating_sub(done).max(failed);
                            out.status = TranslationStatus::Failed(format!(
                                "translation failed for {missing}/{total} cues"
                            ));
                        }
                    }
                });
                job.terminal = true;
            } else {
                let _ = wait_or_preempt(
                    &state,
                    &cond,
                    job.job_gen,
                    &job.cancel,
                    Duration::from_millis(250),
                );
            }
            continue;
        }

        let (paths, db_epoch) = match ensure_job_ready_for_inference(&state, &cond, job) {
            Ok(ready) => ready,
            Err(PrepareWait::Retry) => continue,
            Err(PrepareWait::Terminal) => continue,
            Err(PrepareWait::Preempted) => {
                active_job = None;
                continue;
            }
        };

        publish_if_current(&state, job.job_gen, &job.cancel, |out| {
            out.pack = Some(job.pack);
            out.translated_count = job.translated_keys.len();
            out.total_count = job.translatable_total;
            out.status = TranslationStatus::Translating;
        });

        let inf_lock = match models::acquire_inference(&job.config) {
            Ok(lock) => lock,
            Err(err)
                if err
                    .downcast_ref::<DomainError>()
                    .is_some_and(|e| e.code == ErrorCode::TranslateBusy) =>
            {
                publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                    out.pack = Some(job.pack);
                    out.status = TranslationStatus::Busy;
                });
                if !wait_or_preempt(
                    &state,
                    &cond,
                    job.job_gen,
                    &job.cancel,
                    Duration::from_millis(400),
                ) {
                    active_job = None;
                }
                continue;
            }
            Err(err) => {
                publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                    out.pack = Some(job.pack);
                    out.status =
                        TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                });
                job.terminal = true;
                continue;
            }
        };
        let _res_lock = match models::lock_resources(&job.config, false) {
            Ok(lock) => lock,
            Err(err)
                if err
                    .downcast_ref::<DomainError>()
                    .is_some_and(|e| e.code == ErrorCode::TranslateBusy) =>
            {
                drop(inf_lock);
                publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                    out.pack = Some(job.pack);
                    out.status = TranslationStatus::Busy;
                });
                if !wait_or_preempt(
                    &state,
                    &cond,
                    job.job_gen,
                    &job.cancel,
                    Duration::from_millis(400),
                ) {
                    active_job = None;
                }
                continue;
            }
            Err(err) => {
                drop(inf_lock);
                publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                    out.pack = Some(job.pack);
                    out.status =
                        TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                });
                job.terminal = true;
                continue;
            }
        };

        let result = client.translate_batch(job.pack, &paths, &batch, &job.cancel);
        drop(_res_lock);
        drop(inf_lock);

        if !is_current_gen(&state, job.job_gen, &job.cancel) {
            active_job = None;
            continue;
        }

        match result {
            Ok(items) => {
                let req_keys: HashSet<&str> = batch.iter().map(|b| b.key.as_str()).collect();
                let mut pairs = Vec::with_capacity(items.len());
                let mut matched_keys = HashSet::with_capacity(items.len());
                for item in items {
                    if req_keys.contains(item.key.as_str())
                        && let Some(cleaned) = super::clean_translation_text(&item.text)
                    {
                        matched_keys.insert(item.key.clone());
                        pairs.push((item.key, cleaned));
                    }
                }
                if !pairs.is_empty() {
                    match cache::upsert_entries(
                        &job.config,
                        "episode",
                        &job.episode.id,
                        &job.media_fp,
                        &job.source_version,
                        db_epoch,
                        job.pack,
                        &pairs,
                    ) {
                        Ok(true) => {}
                        Ok(false) => {
                            publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                                out.pack = Some(job.pack);
                                out.status = TranslationStatus::Failed(
                                    "transcript changed during translation".into(),
                                );
                            });
                            job.terminal = true;
                            continue;
                        }
                        Err(err) if is_sqlite_busy(&err) => {
                            publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                                out.pack = Some(job.pack);
                                out.status = TranslationStatus::Busy;
                            });
                            if !wait_or_preempt(
                                &state,
                                &cond,
                                job.job_gen,
                                &job.cancel,
                                Duration::from_millis(400),
                            ) {
                                active_job = None;
                            }
                            continue;
                        }
                        Err(err) => {
                            publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                                out.pack = Some(job.pack);
                                out.status = TranslationStatus::Failed(crate::redact::urls(
                                    &format!("{err:#}"),
                                ));
                            });
                            job.terminal = true;
                            continue;
                        }
                    }
                }

                if !is_current_gen(&state, job.job_gen, &job.cancel) {
                    active_job = None;
                    continue;
                }

                if pairs.is_empty() {
                    consecutive_empty += 1;
                } else {
                    consecutive_empty = 0;
                    entry_rev = entry_rev.wrapping_add(1);
                    job.entries.insert_batch(entry_rev, &pairs);
                }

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

                let done = job.translated_keys.len();
                let total = job.translatable_total;
                if consecutive_empty >= MAX_CONSECUTIVE_EMPTY {
                    publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                        out.pack = Some(job.pack);
                        out.translated_count = done;
                        out.total_count = total;
                        out.status = TranslationStatus::Failed(
                            "translation worker returned empty batches".into(),
                        );
                    });
                    job.terminal = true;
                } else {
                    publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                        out.pack = Some(job.pack);
                        out.translated_count = done;
                        out.total_count = total;
                    });
                }
            }
            Err(err) => {
                if err
                    .downcast_ref::<DomainError>()
                    .is_some_and(|e| e.code == ErrorCode::Cancelled)
                {
                    active_job = None;
                    continue;
                }
                publish_if_current(&state, job.job_gen, &job.cancel, |out| {
                    out.pack = Some(job.pack);
                    out.status =
                        TranslationStatus::Failed(crate::redact::urls(&format!("{err:#}")));
                });
                job.terminal = true;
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
///
/// Every slow operation (SQLite cache lookup/preparation, model path checking,
/// language detection, and subprocess IPC) runs on the background worker
/// thread so `Engine` ticks never stall playback controls. Each generation owns
/// an isolated `SharedTranslations` map and dedicated cancel token.
pub struct Controller {
    pub snapshot: TranslationSnapshot,
    runtime: Option<WorkerRuntime>,
    session_key: Option<SessionKey>,
    job_gen: u64,
    active_cancel: Arc<AtomicBool>,
    last_history: Option<Arc<VecDeque<Segment>>>,
    last_history_len: usize,
    last_worker_rev: u64,
    #[cfg(test)]
    worker_factory: Option<Arc<WorkerClientFactory>>,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            snapshot: TranslationSnapshot::default(),
            runtime: None,
            session_key: None,
            job_gen: 0,
            active_cancel: Arc::new(AtomicBool::new(false)),
            last_history: None,
            last_history_len: 0,
            last_worker_rev: 0,
            #[cfg(test)]
            worker_factory: None,
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Some(rt) = &mut self.runtime {
            rt.shutdown_bounded(&self.active_cancel);
        }
    }
}

impl Controller {
    #[cfg(test)]
    pub(crate) fn with_worker_factory_for_test(
        factory: impl Fn() -> WorkerClient + Send + Sync + 'static,
    ) -> Self {
        let mut ctrl = Self::default();
        ctrl.worker_factory = Some(Arc::new(Box::new(factory)));
        ctrl
    }

    fn ensure_runtime(&mut self) -> &mut WorkerRuntime {
        #[cfg(test)]
        let factory = self.worker_factory.clone();
        self.runtime.get_or_insert_with(|| {
            WorkerRuntime::start(
                #[cfg(test)]
                factory,
            )
        })
    }

    fn bump_generation(&mut self) -> (u64, Arc<AtomicBool>, SharedTranslations) {
        self.active_cancel.store(true, Ordering::Relaxed);
        let next_cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = next_cancel.clone();
        self.job_gen = self.job_gen.wrapping_add(1);
        let next_entries = SharedTranslations::default();
        self.snapshot.entries = next_entries.clone();
        (self.job_gen, next_cancel, next_entries)
    }

    pub fn cancel(&mut self) {
        self.session_key = None;
        self.last_history = None;
        self.last_history_len = 0;
        let (job_gen, _, _) = self.bump_generation();
        if let Some(rt) = &self.runtime {
            let rev = {
                let mut st = rt.state.lock().unwrap();
                st.current_gen = job_gen;
                st.pending_start = None;
                st.pending_history = None;
                st.asr_active = false;
                let next_rev = st.output.revision.wrapping_add(1);
                st.output = WorkerOutput::new(job_gen, TranslationStatus::Idle, next_rev);
                next_rev
            };
            self.last_worker_rev = rev;
            rt.cond.notify_all();
        }
        self.snapshot.pack = None;
        self.snapshot.status = TranslationStatus::Idle;
        self.snapshot.translated_count = 0;
        self.snapshot.total_count = 0;
        self.snapshot.revision = self.snapshot.revision.wrapping_add(1);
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
            self.snapshot.revision = self.snapshot.revision.wrapping_add(1);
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
                self.snapshot.revision = self.snapshot.revision.wrapping_add(1);
            }
            return;
        }

        if self.snapshot.mode != mode || self.snapshot.direction != direction {
            self.snapshot.mode = mode;
            self.snapshot.direction = direction;
            self.snapshot.revision = self.snapshot.revision.wrapping_add(1);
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

        let history_ptr_changed = self
            .last_history
            .as_ref()
            .is_none_or(|prev| !Arc::ptr_eq(prev, history));
        let history_reset = history_ptr_changed && history.len() <= self.last_history_len;
        let need_start = self.session_key.as_ref() != Some(&next_key) || history_reset;

        if need_start {
            self.session_key = Some(next_key);
            self.last_history = Some(Arc::clone(history));
            self.last_history_len = history.len();

            let (job_gen, cancel, entries) = self.bump_generation();
            let pending = PendingStart {
                job_gen,
                cancel,
                entries,
                config: config.clone(),
                episode: episode.clone(),
                source: src.to_owned(),
                media_fp,
                source_version,
                direction,
                transcript_lang: transcript_lang.map(str::to_owned),
                history: Arc::clone(history),
                asr_active,
            };

            let worker_rev = {
                let rt = self.ensure_runtime();
                rt.position_ms.store(episode.position_ms, Ordering::Relaxed);
                let rev = {
                    let mut st = rt.state.lock().unwrap();
                    st.current_gen = job_gen;
                    st.pending_start = Some(pending);
                    st.pending_history = None;
                    st.asr_active = asr_active;
                    let next_rev = st.output.revision.wrapping_add(1);
                    st.output = WorkerOutput::new(job_gen, TranslationStatus::Loading, next_rev);
                    next_rev
                };
                rt.cond.notify_all();
                rev
            };
            self.last_worker_rev = worker_rev;
            self.snapshot.pack = None;
            self.snapshot.status = TranslationStatus::Loading;
            self.snapshot.translated_count = 0;
            self.snapshot.total_count = 0;
            self.snapshot.revision = self.snapshot.revision.wrapping_add(1);
            return;
        }

        if let Some(rt) = &self.runtime {
            rt.position_ms.store(episode.position_ms, Ordering::Relaxed);
            let mut st = rt.state.lock().unwrap();
            let mut wake = false;
            if st.asr_active != asr_active {
                st.asr_active = asr_active;
                wake = true;
            }
            if history_ptr_changed {
                self.last_history = Some(Arc::clone(history));
                self.last_history_len = history.len();
                st.pending_history = Some((self.job_gen, Arc::clone(history), asr_active));
                wake = true;
            }
            if st.output.job_gen == self.job_gen && st.output.revision != self.last_worker_rev {
                self.last_worker_rev = st.output.revision;
                self.snapshot.status = st.output.status.clone();
                self.snapshot.translated_count = st.output.translated_count;
                self.snapshot.total_count = st.output.total_count;
                self.snapshot.pack = st.output.pack;
                self.snapshot.revision = self.snapshot.revision.wrapping_add(1);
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
    acquire_inference_and_prepare: impl FnOnce() -> Result<(models::InferenceLock, i64)>,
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
    let (_inf_lock, db_epoch) = acquire_inference_and_prepare()?;

    let mut client = WorkerClient::new();
    for chunk in missing.chunks(BATCH_SIZE) {
        crate::error::check_cancelled(stop)?;
        let out = client.translate_batch(pack, &paths, chunk, stop)?;
        let req_keys: HashSet<&str> = chunk.iter().map(|c| c.key.as_str()).collect();
        let mut pairs = Vec::with_capacity(out.len());
        for item in out {
            if req_keys.contains(item.key.as_str())
                && let Some(cleaned) = super::clean_translation_text(&item.text)
            {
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
            cancel: Arc::new(AtomicBool::new(false)),
            entries: shared.clone(),
            episode: crate::podcast::Episode {
                id: "ep".into(),
                ..Default::default()
            },
            source: "local-asr".into(),
            media_fp: "fp".into(),
            source_version: "sv".into(),
            db_epoch: Some(1),
            pack: PackId::EnZh,
            paths: Some(ModelPaths {
                model: dir.path().join("m"),
                src_vocab: dir.path().join("s"),
                trg_vocab: dir.path().join("t"),
            }),
            cues,
            known_keys,
            translated_keys: HashSet::new(),
            pending_cache_keys: Vec::new(),
            attempts: HashMap::new(),
            failed_keys: HashSet::new(),
            translatable_total: 30,
            forward_cursor: 0,
            backfill_cursor: 0,
            last_anchor: None,
            asr_active: false,
            terminal: false,
            config,
        };
        let batch = job.next_batch(15_200, 4);
        let keys: Vec<&str> = batch.iter().map(|b| b.key.as_str()).collect();
        assert_eq!(keys, ["k15", "k16", "k17", "k18"]);
    }

    fn seed_sparse_pack(config: &Config, pack: PackId) {
        let spec = models::lookup_spec(pack);
        let dir = models::model_dir(config, &spec.id);
        std::fs::create_dir_all(&dir).unwrap();
        for f in &spec.files {
            let file = std::fs::File::create(dir.join(&f.path)).unwrap();
            file.set_len(f.size).unwrap();
        }
    }

    fn make_delayed_worker(delay_ms: u64, prefix: &'static str) -> WorkerClient {
        let delay_secs = format!("{:.3}", delay_ms as f64 / 1000.0);
        WorkerClient::with_command_factory(move |_| {
            let mut cmd = std::process::Command::new("python3");
            cmd.args([
                "-u",
                "-c",
                &format!(
                    r#"
import json, sys, time
loaded = None
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    req = json.loads(line)
    op = req.get("op")
    if op == "load":
        loaded = req.get("pack_id")
        print(json.dumps({{"ok": True, "version": "1", "pack_id": loaded}}), flush=True)
    elif op == "translate":
        time.sleep({delay_secs})
        out = [{{"key": it["key"], "text": "{prefix}:" + it["text"]}} for it in req.get("items", [])]
        print(json.dumps({{"ok": True, "version": "1", "pack_id": loaded, "req_id": req.get("req_id"), "items": out}}), flush=True)
    elif op == "shutdown":
        print(json.dumps({{"ok": True, "version": "1"}}), flush=True)
        break
"#
                ),
            ]);
            cmd
        })
    }

    fn seg(start_ms: u64, end_ms: u64, text: &str) -> Segment {
        Segment {
            epoch: 0,
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    fn seed_local_asr_cache(
        config: &Config,
        ep: &crate::podcast::Episode,
        lang: &str,
        segments: &[Segment],
    ) {
        let stop = AtomicBool::new(false);
        crate::podcast::transcript::save(
            config,
            ep,
            format!("sensevoice-small-int8:{lang}:8:v3"),
            segments.to_vec(),
            &stop,
        )
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_until(
        ctrl: &mut Controller,
        config: &Config,
        playback_gen: u64,
        ep: &crate::podcast::Episode,
        hist: &Arc<VecDeque<Segment>>,
        src: Option<&str>,
        lang: Option<&str>,
        timeout: Duration,
        pred: impl Fn(&TranslationSnapshot) -> bool,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            ctrl.update_episode(config, playback_gen, ep, true, hist, src, lang, None, false);
            if pred(&ctrl.snapshot) {
                return true;
            }
            thread::sleep(Duration::from_millis(15));
        }
        false
    }

    #[test]
    fn p1_1_episode_switch_cancel_missing_model_and_equal_length_reset_are_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        seed_sparse_pack(&config, PackId::EnZh); // Intentionally omit ZhEn!

        let ep_a = crate::podcast::Episode {
            id: "ep-a".into(),
            url: "https://example.test/a.mp3".into(),
            ..Default::default()
        };
        let ep_b = crate::podcast::Episode {
            id: "ep-b".into(),
            url: "https://example.test/b.mp3".into(),
            ..Default::default()
        };
        let hist_a = Arc::new(VecDeque::from([seg(
            1_000,
            3_000,
            "Hello world from episode A.",
        )]));
        let hist_b = Arc::new(VecDeque::from([seg(
            1_000,
            3_000,
            "你好，欢迎来到中文播客节目。",
        )]));
        seed_local_asr_cache(
            &config,
            &ep_a,
            "en",
            &[seg(1_000, 3_000, "Hello world from episode A.")],
        );
        seed_local_asr_cache(
            &config,
            &ep_b,
            "zh",
            &[seg(1_000, 3_000, "你好，欢迎来到中文播客节目。")],
        );

        let mut ctrl = Controller::with_worker_factory_for_test(|| make_delayed_worker(350, "译"));

        // 1. Start A(en) with 350ms delay, then switch at 130ms directly to B(zh, missing zh-en).
        ctrl.update_episode(
            &config,
            1,
            &ep_a,
            true,
            &hist_a,
            Some("local-asr"),
            Some("en"),
            None,
            false,
        );
        thread::sleep(Duration::from_millis(130));
        ctrl.update_episode(
            &config,
            2,
            &ep_b,
            true,
            &hist_b,
            Some("local-asr"),
            Some("zh"),
            None,
            false,
        );

        assert!(poll_until(
            &mut ctrl,
            &config,
            2,
            &ep_b,
            &hist_b,
            Some("local-asr"),
            Some("zh"),
            Duration::from_secs(3),
            |s| s.status == TranslationStatus::ModelMissing(PackId::ZhEn)
        ));

        // After 500ms more, ticking B MUST remain ModelMissing(ZhEn) with ZERO entries from A.
        thread::sleep(Duration::from_millis(500));
        ctrl.update_episode(
            &config,
            2,
            &ep_b,
            true,
            &hist_b,
            Some("local-asr"),
            Some("zh"),
            None,
            false,
        );
        assert_eq!(
            ctrl.snapshot.status,
            TranslationStatus::ModelMissing(PackId::ZhEn)
        );
        assert_eq!(ctrl.snapshot.pack, Some(PackId::ZhEn));
        assert!(ctrl.snapshot.entries.is_empty());

        // 2. Explicit cancel() followed immediately by B(missing) must stay ModelMissing on subsequent ticks.
        ctrl.cancel();
        ctrl.update_episode(
            &config,
            3,
            &ep_b,
            true,
            &hist_b,
            Some("local-asr"),
            Some("zh"),
            None,
            false,
        );
        assert!(poll_until(
            &mut ctrl,
            &config,
            3,
            &ep_b,
            &hist_b,
            Some("local-asr"),
            Some("zh"),
            Duration::from_secs(3),
            |s| s.status == TranslationStatus::ModelMissing(PackId::ZhEn)
        ));
        ctrl.update_episode(
            &config,
            3,
            &ep_b,
            true,
            &hist_b,
            Some("local-asr"),
            Some("zh"),
            None,
            false,
        );
        assert_eq!(
            ctrl.snapshot.status,
            TranslationStatus::ModelMissing(PackId::ZhEn)
        );

        // 3. Equal-length replacement (same gen, source, lang, len=1: "Hello world" -> "Welcome back").
        let mut fast = Controller::with_worker_factory_for_test(|| make_delayed_worker(10, "译"));
        let h1 = Arc::new(VecDeque::from([seg(1_000, 2_500, "Hello world")]));
        let h2 = Arc::new(VecDeque::from([seg(1_000, 2_500, "Welcome back")]));
        assert!(poll_until(
            &mut fast,
            &config,
            10,
            &ep_a,
            &h1,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| s.status == TranslationStatus::Done
        ));
        let k1 = cue_key(1_000, 2_500, "Hello world");
        assert_eq!(
            fast.snapshot.entries.get(&k1).map(|(_, t)| t),
            Some("译:Hello world".into())
        );

        assert!(poll_until(
            &mut fast,
            &config,
            10,
            &ep_a,
            &h2,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| {
                let k2 = cue_key(1_000, 2_500, "Welcome back");
                s.status == TranslationStatus::Done && s.entries.get(&k2).is_some()
            }
        ));
        let k2 = cue_key(1_000, 2_500, "Welcome back");
        assert_eq!(
            fast.snapshot.entries.get(&k2).map(|(_, t)| t),
            Some("译:Welcome back".into())
        );
        assert!(fast.snapshot.entries.get(&k1).is_none());

        // 4. Direction switch, rapid off/on toggle, full cache hit, and resource-lock Busy vs ModelMissing.
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Off;
        fast.update_episode(
            &config,
            10,
            &ep_a,
            true,
            &h2,
            Some("local-asr"),
            Some("en"),
            None,
            false,
        );
        assert_eq!(fast.snapshot.status, TranslationStatus::Idle);
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        // Full cache hit for h2 must reach Done even without invoking inference lock!
        let _held_inf = models::acquire_inference(&config).unwrap();
        assert!(poll_until(
            &mut fast,
            &config,
            10,
            &ep_a,
            &h2,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| s.status == TranslationStatus::Done
        ));
        assert_eq!(
            fast.snapshot.entries.get(&k2).map(|(_, t)| t),
            Some("译:Welcome back".into())
        );
        drop(_held_inf);

        // Exclusive resource lock held -> Busy (NOT ModelMissing!).
        let h3 = Arc::new(VecDeque::from([seg(
            1_000,
            2_500,
            "Uncached brand new sentence.",
        )]));
        let _held_res = models::lock_resources(&config, true).unwrap();
        assert!(poll_until(
            &mut fast,
            &config,
            11,
            &ep_a,
            &h3,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| s.status == TranslationStatus::Busy
        ));
        drop(_held_res);

        // Direction override to ZhEn (missing model) switches promptly to ModelMissing(ZhEn).
        config.settings.subtitles.translation.direction = SubtitleTranslationDirection::ZhEn;
        assert!(poll_until(
            &mut fast,
            &config,
            11,
            &ep_a,
            &h3,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| s.status == TranslationStatus::ModelMissing(PackId::ZhEn)
        ));
    }

    #[test]
    fn p1_2_sqlite_write_lock_never_blocks_engine_tick_switch_or_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        seed_sparse_pack(&config, PackId::EnZh);

        // Pre-create translation/cache.sqlite3 and hold a BEGIN IMMEDIATE write transaction on a second connection.
        let seed_ep = crate::podcast::Episode {
            id: "seed-ep".into(),
            url: "https://example.test/seed.mp3".into(),
            ..Default::default()
        };
        let seed_fp = cache::episode_media_fingerprint(&seed_ep);
        let _ = cache::prepare_item(&config, "episode", &seed_ep.id, &seed_fp, "seed").unwrap();

        let lock_conn = rusqlite::Connection::open(cache::db_path(&config)).unwrap();
        lock_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let ep_new = crate::podcast::Episode {
            id: "locked-ep".into(),
            url: "https://example.test/locked.mp3".into(),
            ..Default::default()
        };
        let ep_other = crate::podcast::Episode {
            id: "other-ep".into(),
            url: "https://example.test/other.mp3".into(),
            ..Default::default()
        };
        let hist = Arc::new(VecDeque::from([seg(
            1_000,
            3_000,
            "This sentence needs translation while SQLite is locked.",
        )]));
        seed_local_asr_cache(
            &config,
            &ep_new,
            "en",
            &[seg(
                1_000,
                3_000,
                "This sentence needs translation while SQLite is locked.",
            )],
        );

        let mut ctrl = Controller::with_worker_factory_for_test(|| make_delayed_worker(10, "译"));

        // Engine tick must return immediately (not stall 5s on SQLite busy_timeout).
        let t0 = std::time::Instant::now();
        ctrl.update_episode(
            &config,
            1,
            &ep_new,
            true,
            &hist,
            Some("local-asr"),
            Some("en"),
            None,
            false,
        );
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "initial update_episode blocked Engine thread for {:?}",
            t0.elapsed()
        );

        // Give worker a moment to enter SQLite prepare_item, then switch episode & cancel — both must stay non-blocking!
        thread::sleep(Duration::from_millis(120));
        let t1 = std::time::Instant::now();
        ctrl.update_episode(
            &config,
            2,
            &ep_other,
            true,
            &hist,
            Some("local-asr"),
            Some("en"),
            None,
            false,
        );
        assert!(
            t1.elapsed() < Duration::from_millis(200),
            "episode switch blocked while SQLite locked: {:?}",
            t1.elapsed()
        );

        let t2 = std::time::Instant::now();
        ctrl.cancel();
        assert!(
            t2.elapsed() < Duration::from_millis(200),
            "cancel blocked while SQLite locked: {:?}",
            t2.elapsed()
        );

        // Dropping controller while SQLite is still locked must exit within bounded budget (< 1.5s).
        let t3 = std::time::Instant::now();
        drop(ctrl);
        assert!(
            t3.elapsed() < Duration::from_millis(1500),
            "Controller drop exceeded bounded shutdown budget: {:?}",
            t3.elapsed()
        );

        let _ = lock_conn.execute_batch("ROLLBACK;");
    }

    #[test]
    fn stale_tui_import_snapshot_never_wipes_newer_cli_import_translations() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        seed_sparse_pack(&config, PackId::EnZh);

        let ep = crate::podcast::Episode {
            id: "ep-stale-tui".into(),
            url: "https://example.test/stale.mp3".into(),
            ..Default::default()
        };
        let stop = Arc::new(AtomicBool::new(false));

        // 1. Import version A (two English cues) and snapshot its history & source_revision as an open TUI would hold.
        let vtt_a = dir.path().join("a.vtt");
        std::fs::write(
            &vtt_a,
            "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nShared first English line.\n\n00:00:04.000 --> 00:00:06.000\nOld second English line.\n",
        )
        .unwrap();
        let loaded_a = crate::podcast::transcript::save(
            &config,
            &ep,
            "import".into(),
            crate::podcast::transcript::parse(&std::fs::read(&vtt_a).unwrap()).unwrap(),
            &stop,
        )
        .unwrap();
        assert_eq!(loaded_a.len(), 2);
        let detailed_a = crate::podcast::transcript::load_detailed(&config, &ep, &stop)
            .unwrap()
            .unwrap();
        let hist_a: Arc<VecDeque<Segment>> = Arc::new(detailed_a.segments.into());
        let rev_a = detailed_a.source_revision.clone().unwrap();

        // 2. CLI imports version B (same cue 1, changed cue 2) and caches B's translations in SQLite.
        let vtt_b = dir.path().join("b.vtt");
        std::fs::write(
            &vtt_b,
            "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nShared first English line.\n\n00:00:04.000 --> 00:00:06.000\nUpdated second English line.\n",
        )
        .unwrap();
        crate::podcast::transcript::save(
            &config,
            &ep,
            "import".into(),
            crate::podcast::transcript::parse(&std::fs::read(&vtt_b).unwrap()).unwrap(),
            &stop,
        )
        .unwrap();
        let detailed_b = crate::podcast::transcript::load_detailed(&config, &ep, &stop)
            .unwrap()
            .unwrap();
        let fp = cache::episode_media_fingerprint(&ep);
        let sv_b = detailed_b.source_version_tag();
        let ep_b = crate::podcast::transcript::prepare_episode_translation_epoch_nonblocking(
            &config, &ep, "import", &sv_b, &fp, false, &stop,
        )
        .unwrap();
        let k_b1 = cue_key(1_000, 3_000, "Shared first English line.");
        let k_b2 = cue_key(4_000, 6_000, "Updated second English line.");
        assert!(
            cache::upsert_entries(
                &config,
                "episode",
                &ep.id,
                &fp,
                &sv_b,
                ep_b,
                PackId::EnZh,
                &[(k_b1.clone(), "译B1".into()), (k_b2.clone(), "译B2".into()),],
            )
            .unwrap()
        );

        // 3. Stale TUI holding version A starts translation AFTER B is already imported and translated.
        let mut stale_tui =
            Controller::with_worker_factory_for_test(|| make_delayed_worker(10, "旧译"));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            stale_tui.update_episode(
                &config,
                1,
                &ep,
                true,
                &hist_a,
                Some("import"),
                None,
                Some(rev_a.as_str()),
                false,
            );
            if matches!(stale_tui.snapshot.status, TranslationStatus::Failed(_)) {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            matches!(stale_tui.snapshot.status, TranslationStatus::Failed(_)),
            "stale TUI must fail instead of rolling back B, got {:?}",
            stale_tui.snapshot.status
        );

        // 4. Version B's cached translations in SQLite MUST remain completely intact!
        let still_b = cache::load_entries_for_keys(
            &config,
            "episode",
            &ep.id,
            &fp,
            Some(&sv_b),
            PackId::EnZh,
            &[k_b1.as_str(), k_b2.as_str()],
        )
        .unwrap();
        assert_eq!(still_b.get(&k_b1).map(String::as_str), Some("译B1"));
        assert_eq!(still_b.get(&k_b2).map(String::as_str), Some("译B2"));
    }

    #[test]
    fn p2_1_progressive_append_and_backfill_hit_sqlite_without_model_or_inference_lock() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        // Intentionally DO NOT install any translation model, and hold InferenceLock!
        let _held_inf = models::acquire_inference(&config).unwrap();

        let ep = crate::podcast::Episode {
            id: "ep-prog-sqlite".into(),
            url: "https://example.test/prog.mp3".into(),
            ..Default::default()
        };
        let fp = cache::episode_media_fingerprint(&ep);
        let sv = cache::source_version_tag("local-asr", Some("en"), "local-asr");
        let epoch = cache::prepare_item(&config, "episode", &ep.id, &fp, &sv).unwrap();

        let s0 = seg(1_000, 3_000, "Backfilled zero English cue.");
        let s1 = seg(15_000, 18_000, "First progressive English cue.");
        let s2 = seg(19_000, 22_000, "Second progressive English cue.");
        let k0 = cue_key(s0.start_ms, s0.end_ms, &s0.text);
        let k1 = cue_key(s1.start_ms, s1.end_ms, &s1.text);
        let k2 = cue_key(s2.start_ms, s2.end_ms, &s2.text);
        assert!(
            cache::upsert_entries(
                &config,
                "episode",
                &ep.id,
                &fp,
                &sv,
                epoch,
                PackId::EnZh,
                &[
                    (k0.clone(), "译0".into()),
                    (k1.clone(), "译1".into()),
                    (k2.clone(), "译2".into()),
                ],
            )
            .unwrap()
        );

        let mut ctrl = Controller::default();
        // Step 1: asr_active=true with only s1.
        let h1 = Arc::new(VecDeque::from([s1.clone()]));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            ctrl.update_episode(
                &config,
                1,
                &ep,
                true,
                &h1,
                Some("local-asr"),
                Some("en"),
                None,
                true,
            );
            if ctrl.snapshot.translated_count == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(ctrl.snapshot.translated_count, 1);
        assert_eq!(ctrl.snapshot.total_count, 1);
        assert!(!matches!(
            ctrl.snapshot.status,
            TranslationStatus::ModelMissing(_)
        ));
        assert_eq!(
            ctrl.snapshot.entries.get(&k1).map(|(_, t)| t),
            Some("译1".into())
        );

        // Step 2: append s2 while asr_active=true -> must hit SQLite without needing model!
        let h2 = Arc::new(VecDeque::from([s1.clone(), s2.clone()]));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            ctrl.update_episode(
                &config,
                1,
                &ep,
                true,
                &h2,
                Some("local-asr"),
                Some("en"),
                None,
                true,
            );
            if ctrl.snapshot.translated_count == 2 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(ctrl.snapshot.translated_count, 2);
        assert_eq!(ctrl.snapshot.total_count, 2);
        assert!(!matches!(
            ctrl.snapshot.status,
            TranslationStatus::ModelMissing(_)
        ));
        assert_eq!(
            ctrl.snapshot.entries.get(&k2).map(|(_, t)| t),
            Some("译2".into())
        );

        // Step 3: backfill s0 in front AND finish ASR (asr_active=false) -> Done 3/3!
        let h3 = Arc::new(VecDeque::from([s0, s1, s2]));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            ctrl.update_episode(
                &config,
                1,
                &ep,
                true,
                &h3,
                Some("local-asr"),
                Some("en"),
                None,
                false,
            );
            if ctrl.snapshot.status == TranslationStatus::Done {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(ctrl.snapshot.status, TranslationStatus::Done);
        assert_eq!(ctrl.snapshot.translated_count, 3);
        assert_eq!(ctrl.snapshot.total_count, 3);
        assert_eq!(
            ctrl.snapshot.entries.get(&k0).map(|(_, t)| t),
            Some("译0".into())
        );
    }

    #[test]
    fn p2_2_empty_protocol_items_and_blank_translations_fail_without_false_done() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        seed_sparse_pack(&config, PackId::EnZh);

        let ep = crate::podcast::Episode {
            id: "ep-empty-worker".into(),
            url: "https://example.test/empty.mp3".into(),
            ..Default::default()
        };
        seed_local_asr_cache(
            &config,
            &ep,
            "en",
            &[seg(1_000, 3_000, "Hello world single cue.")],
        );

        // Case A: Worker returns valid version/pack_id/req_id with items=[] (protocol violation).
        let h_single = Arc::new(VecDeque::from([seg(
            1_000,
            3_000,
            "Hello world single cue.",
        )]));
        let mut ctrl_empty_items = Controller::with_worker_factory_for_test(|| {
            WorkerClient::with_command_factory(|_| {
                let mut cmd = std::process::Command::new("python3");
                cmd.args([
                    "-u",
                    "-c",
                    r#"
import json, sys
loaded = None
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    if op == "load":
        loaded = req.get("pack_id")
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded}), flush=True)
    elif op == "translate":
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded, "req_id": req.get("req_id"), "items": []}), flush=True)
    elif op == "shutdown":
        print(json.dumps({"ok": True, "version": "1"}), flush=True)
        break
"#,
                ]);
                cmd
            })
        });
        assert!(poll_until(
            &mut ctrl_empty_items,
            &config,
            1,
            &ep,
            &h_single,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| matches!(s.status, TranslationStatus::Failed(_))
        ));
        assert_eq!(ctrl_empty_items.snapshot.translated_count, 0);

        // Case B: Worker returns 1:1 keys with blank text for 1 cue -> MUST fail (NEVER Done 0/1).
        let mut ctrl_blank_all = Controller::with_worker_factory_for_test(|| {
            WorkerClient::with_command_factory(|_| {
                let mut cmd = std::process::Command::new("python3");
                cmd.args([
                    "-u",
                    "-c",
                    r#"
import json, sys
loaded = None
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    if op == "load":
        loaded = req.get("pack_id")
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded}), flush=True)
    elif op == "translate":
        out = [{"key": it["key"], "text": "   "} for it in req.get("items", [])]
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded, "req_id": req.get("req_id"), "items": out}), flush=True)
    elif op == "shutdown":
        print(json.dumps({"ok": True, "version": "1"}), flush=True)
        break
"#,
                ]);
                cmd
            })
        });
        assert!(poll_until(
            &mut ctrl_blank_all,
            &config,
            2,
            &ep,
            &h_single,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| matches!(s.status, TranslationStatus::Failed(_))
        ));
        assert_eq!(ctrl_blank_all.snapshot.translated_count, 0);
        assert_eq!(ctrl_blank_all.snapshot.total_count, 1);

        // Case C: Partial failure (cue 1 succeeds, cue 2 returns blank) -> preserves cue 1 AND reports Failed (not Done).
        let h_two = Arc::new(VecDeque::from([
            seg(1_000, 3_000, "Good first sentence."),
            seg(4_000, 6_000, "Blank second sentence."),
        ]));
        let k_good = cue_key(1_000, 3_000, "Good first sentence.");
        let mut ctrl_partial = Controller::with_worker_factory_for_test(|| {
            WorkerClient::with_command_factory(|_| {
                let mut cmd = std::process::Command::new("python3");
                cmd.args([
                    "-u",
                    "-c",
                    r#"
import json, sys
loaded = None
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    if op == "load":
        loaded = req.get("pack_id")
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded}), flush=True)
    elif op == "translate":
        out = [{"key": it["key"], "text": ("译:" + it["text"]) if "Good" in it["text"] else ""} for it in req.get("items", [])]
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded, "req_id": req.get("req_id"), "items": out}), flush=True)
    elif op == "shutdown":
        print(json.dumps({"ok": True, "version": "1"}), flush=True)
        break
"#,
                ]);
                cmd
            })
        });
        assert!(poll_until(
            &mut ctrl_partial,
            &config,
            3,
            &ep,
            &h_two,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| matches!(s.status, TranslationStatus::Failed(_))
        ));
        assert_eq!(ctrl_partial.snapshot.translated_count, 1);
        assert_eq!(ctrl_partial.snapshot.total_count, 2);
        assert_eq!(
            ctrl_partial.snapshot.entries.get(&k_good).map(|(_, t)| t),
            Some("译:Good first sentence.".into())
        );
    }

    #[test]
    fn media_mismatch_and_same_guid_url_refresh_guard_translations() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        seed_sparse_pack(&config, PackId::EnZh);
        let stop = Arc::new(AtomicBool::new(false));

        // Part A: Storeless probe (no radio.db) — disk has new.mp3 import + cached translation,
        // stale TUI holds old.mp3 local-asr (both asr_active=false and asr_active=true).
        let ep_new_probe = crate::podcast::Episode {
            id: "probe-ep".into(),
            url: "https://example.test/new.mp3".into(),
            bytes: Some(2000),
            ..Default::default()
        };
        let ep_old_probe = crate::podcast::Episode {
            url: "https://example.test/old.mp3".into(),
            bytes: Some(1000),
            ..ep_new_probe.clone()
        };
        crate::podcast::transcript::save(
            &config,
            &ep_new_probe,
            "import".into(),
            vec![seg(1_000, 2_000, "Hello from the new show.")],
            &stop,
        )
        .unwrap();
        let det_probe = crate::podcast::transcript::load_detailed(&config, &ep_new_probe, &stop)
            .unwrap()
            .unwrap();
        let fp_new_probe = cache::episode_media_fingerprint(&ep_new_probe);
        let sv_new_probe = det_probe.source_version_tag();
        let epoch_probe =
            crate::podcast::transcript::prepare_episode_translation_epoch_nonblocking(
                &config,
                &ep_new_probe,
                "import",
                &sv_new_probe,
                &fp_new_probe,
                false,
                &stop,
            )
            .unwrap();
        let k_probe = cue_key(1_000, 2_000, "Hello from the new show.");
        assert!(
            cache::upsert_entries(
                &config,
                "episode",
                &ep_new_probe.id,
                &fp_new_probe,
                &sv_new_probe,
                epoch_probe,
                PackId::EnZh,
                &[(k_probe.clone(), "新节目的译文".into())],
            )
            .unwrap()
        );
        let stale_hist = Arc::new(VecDeque::from([seg(0, 1_000, "Old audio caption.")]));
        for asr_active in [false, true] {
            let mut ctrl =
                Controller::with_worker_factory_for_test(|| make_delayed_worker(10, "旧译"));
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                ctrl.update_episode(
                    &config,
                    1,
                    &ep_old_probe,
                    true,
                    &stale_hist,
                    Some("local-asr"),
                    Some("en"),
                    None,
                    asr_active,
                );
                if matches!(ctrl.snapshot.status, TranslationStatus::Failed(_)) {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            assert!(
                matches!(ctrl.snapshot.status, TranslationStatus::Failed(_)),
                "storeless stale media (asr_active={asr_active}) must fail, got {:?}",
                ctrl.snapshot.status
            );
            let preserved = cache::load_entries(
                &config,
                "episode",
                &ep_new_probe.id,
                &fp_new_probe,
                Some(&sv_new_probe),
                PackId::EnZh,
            )
            .unwrap();
            assert_eq!(
                preserved.get(&k_probe).map(String::as_str),
                Some("新节目的译文")
            );
        }

        // Part B: Real Store same-GUID enclosure URL refresh (old.mp3 -> new.mp3).
        let store_dir = tempfile::tempdir().unwrap();
        let mut sconfig = crate::test_support::config(store_dir.path());
        sconfig.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        seed_sparse_pack(&sconfig, PackId::EnZh);

        let store = crate::store::Store::open(&sconfig.data_dir.join("radio.db")).unwrap();
        let feed_url = "https://example.test/feed.xml";
        let make_preview = |enclosure_url: &str, bytes: u64| crate::podcast::Preview {
            feed: crate::podcast::Feed {
                url: feed_url.into(),
                title: "Show".into(),
                ..Default::default()
            },
            episodes: vec![crate::podcast::Episode {
                guid: Some("guid-1".into()),
                title: "Ep 1".into(),
                url: enclosure_url.into(),
                bytes: Some(bytes),
                ..Default::default()
            }],
        };
        let feed = store
            .podcast_subscribe(
                &make_preview("https://example.test/old.mp3", 1000),
                feed_url,
            )
            .unwrap();
        let old_ep = store.podcast_episodes(&feed.id).unwrap().remove(0);

        // Old media had a complete local-asr transcript cached on disk.
        seed_local_asr_cache(
            &sconfig,
            &old_ep,
            "en",
            &[seg(0, 2_000, "Old enclosure audio text.")],
        );

        // Refresh feed with same GUID but updated enclosure URL.
        store
            .podcast_refresh_merge(
                &feed,
                Some(make_preview("https://example.test/new.mp3", 2000)),
            )
            .unwrap();
        let new_ep = store.podcast_episode(&old_ep.id).unwrap();
        assert_eq!(new_ep.id, old_ep.id);
        assert_ne!(new_ep.media(), old_ep.media());

        // B1: Old-media complete cache still on disk; new media is NOT yet flushed to disk.
        // - Unflushed exception MUST require asr_active=true:
        let fp_new = cache::episode_media_fingerprint(&new_ep);
        let sv_new_en = cache::source_version_tag("local-asr", Some("en"), "local-asr");
        assert!(
            crate::podcast::transcript::prepare_episode_translation_epoch_nonblocking(
                &sconfig,
                &new_ep,
                "local-asr",
                &sv_new_en,
                &fp_new,
                false,
                &stop,
            )
            .is_err(),
            "local-asr without disk file must be rejected when asr_active=false"
        );
        // - Legitimate active progressive ASR for new_ep MUST succeed even with old_ep's cache on disk:
        let new_hist = Arc::new(VecDeque::from([seg(1_000, 3_000, "Fresh new media cue.")]));
        let k_new = cue_key(1_000, 3_000, "Fresh new media cue.");
        let mut new_ctrl =
            Controller::with_worker_factory_for_test(|| make_delayed_worker(10, "新译"));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            new_ctrl.update_episode(
                &sconfig,
                1,
                &new_ep,
                true,
                &new_hist,
                Some("local-asr"),
                Some("en"),
                None,
                true,
            );
            if new_ctrl.snapshot.translated_count == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(new_ctrl.snapshot.translated_count, 1);
        assert_eq!(
            new_ctrl.snapshot.entries.get(&k_new).map(|(_, t)| t),
            Some("新译:Fresh new media cue.".into())
        );

        // B2: Old TUI holding old_ep (even with asr_active=true) MUST be rejected by store fresh.media()
        // check and leave new_ep's SQLite translations untouched.
        let mut old_ctrl =
            Controller::with_worker_factory_for_test(|| make_delayed_worker(10, "旧译"));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            old_ctrl.update_episode(
                &sconfig,
                2,
                &old_ep,
                true,
                &stale_hist,
                Some("local-asr"),
                Some("en"),
                None,
                true,
            );
            if matches!(old_ctrl.snapshot.status, TranslationStatus::Failed(_)) {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(matches!(
            old_ctrl.snapshot.status,
            TranslationStatus::Failed(_)
        ));
        let kept = cache::load_entries(
            &sconfig,
            "episode",
            &new_ep.id,
            &fp_new,
            Some(&sv_new_en),
            PackId::EnZh,
        )
        .unwrap();
        assert_eq!(
            kept.get(&k_new).map(String::as_str),
            Some("新译:Fresh new media cue.")
        );

        // B3: Old-media complete cache on disk MUST NOT skip checking new_ep's existing .partial.json!
        sconfig.settings.subtitles.language = "en".into();
        crate::podcast::progressive::test_hooks::write_and_append_checkpoint(
            &sconfig,
            &new_ep,
            &[(0, None, vec![seg(1_000, 3_000, "Fresh new media cue.")])],
        )
        .unwrap();
        let sv_wrong_lang = cache::source_version_tag("local-asr", Some("zh"), "local-asr");
        assert!(
            crate::podcast::transcript::prepare_episode_translation_epoch_nonblocking(
                &sconfig,
                &new_ep,
                "local-asr",
                &sv_wrong_lang,
                &fp_new,
                true,
                &stop,
            )
            .is_err(),
            "old-media complete cache must not bypass current media partial source_version check"
        );
        assert!(
            crate::podcast::transcript::prepare_episode_translation_epoch_nonblocking(
                &sconfig,
                &new_ep,
                "local-asr",
                &sv_new_en,
                &fp_new,
                false,
                &stop,
            )
            .is_ok(),
            "matching current media partial must succeed even with old-media complete cache on disk"
        );
    }

    #[test]
    fn episode_lock_contention_keeps_tui_preemptable_and_cancel_side_effect_free() {
        use fs2::FileExt;
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        seed_sparse_pack(&config, PackId::EnZh);

        let ep = crate::podcast::Episode {
            id: "ep-lock-tui".into(),
            url: "https://example.test/lock-tui.mp3".into(),
            ..Default::default()
        };
        let ep_other = crate::podcast::Episode {
            id: "ep-lock-other".into(),
            url: "https://example.test/lock-other.mp3".into(),
            ..Default::default()
        };
        let segs = vec![seg(1_000, 3_000, "Hello while episode lock is held.")];
        seed_local_asr_cache(&config, &ep, "en", &segs);
        seed_local_asr_cache(&config, &ep_other, "en", &segs);

        // Pre-seed SQLite with a prior version so any unintended `prepare_item` write would bump epoch.
        let fp = cache::episode_media_fingerprint(&ep);
        let old_sv = cache::source_version_tag("local-asr", Some("zh"), "local-asr");
        let old_epoch = cache::prepare_item(&config, "episode", &ep.id, &fp, &old_sv).unwrap();
        let sentinel_key = cue_key(1_000, 3_000, "Sentinel");
        assert!(
            cache::upsert_entries(
                &config,
                "episode",
                &ep.id,
                &fp,
                &old_sv,
                old_epoch,
                PackId::EnZh,
                &[(sentinel_key.clone(), "保留".into())],
            )
            .unwrap()
        );

        // Hold exclusive per-episode transcript lock.
        let lock_path = crate::podcast::transcript::path(&config, &ep).with_extension("lock");
        let excl = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        excl.lock_exclusive().unwrap();

        let hist = Arc::new(VecDeque::from(segs));
        let mut ctrl = Controller::with_worker_factory_for_test(|| make_delayed_worker(10, "译"));
        assert!(poll_until(
            &mut ctrl,
            &config,
            1,
            &ep,
            &hist,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| s.status == TranslationStatus::Busy
        ));

        // While episode lock is still held, switching to another episode and cancelling must be instant.
        let t_switch = std::time::Instant::now();
        assert!(poll_until(
            &mut ctrl,
            &config,
            2,
            &ep_other,
            &hist,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| s.status == TranslationStatus::Done
        ));
        assert!(t_switch.elapsed() < Duration::from_secs(2));

        let t_drop = std::time::Instant::now();
        drop(ctrl);
        assert!(t_drop.elapsed() < Duration::from_millis(500));

        // Locked & cancelled episode's SQLite state must be untouched (epoch unchanged, sentinel intact).
        let kept =
            cache::load_entries(&config, "episode", &ep.id, &fp, Some(&old_sv), PackId::EnZh)
                .unwrap();
        assert_eq!(kept.get(&sentinel_key).map(String::as_str), Some("保留"));

        // Direct nonblocking call with cancel=true must also never mutate epoch even after unlock.
        let _ = excl.unlock();
        let cancelled = AtomicBool::new(true);
        let new_sv = cache::source_version_tag("local-asr", Some("en"), "local-asr");
        let err = crate::podcast::transcript::prepare_episode_translation_epoch_nonblocking(
            &config,
            &ep,
            "local-asr",
            &new_sv,
            &fp,
            false,
            &cancelled,
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<DomainError>().map(|e| e.code),
            Some(ErrorCode::Cancelled)
        );
        let still_kept =
            cache::load_entries(&config, "episode", &ep.id, &fp, Some(&old_sv), PackId::EnZh)
                .unwrap();
        assert_eq!(
            still_kept.get(&sentinel_key).map(String::as_str),
            Some("保留")
        );
    }

    #[test]
    fn control_char_only_translations_are_cleaned_rejected_and_filtered_from_dirty_cache() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        config.settings.subtitles.translation.mode = SubtitleTranslationMode::Bilingual;
        seed_sparse_pack(&config, PackId::EnZh);

        let ep = crate::podcast::Episode {
            id: "ep-ctrl-chars".into(),
            url: "https://example.test/ctrl.mp3".into(),
            ..Default::default()
        };
        let s1 = seg(1_000, 3_000, "Good first sentence.");
        let s2 = seg(4_000, 6_000, "Bell second sentence.");
        seed_local_asr_cache(&config, &ep, "en", &[s1.clone(), s2.clone()]);

        let k1 = cue_key(s1.start_ms, s1.end_ms, &s1.text);
        let k2 = cue_key(s2.start_ms, s2.end_ms, &s2.text);
        let h_two = Arc::new(VecDeque::from([s1, s2]));

        // Worker returns control-padded text for cue 1 and U+0007 only for cue 2.
        let mut ctrl = Controller::with_worker_factory_for_test(|| {
            WorkerClient::with_command_factory(|_| {
                let mut cmd = std::process::Command::new("python3");
                cmd.args([
                    "-u",
                    "-c",
                    r#"
import json, sys
loaded = None
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    if op == "load":
        loaded = req.get("pack_id")
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded}), flush=True)
    elif op == "translate":
        out = [
            {
                "key": it["key"],
                "text": (" \x07译:" + it["text"] + "\x07 ") if "Good" in it["text"] else "\x07",
            }
            for it in req.get("items", [])
        ]
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded, "req_id": req.get("req_id"), "items": out}), flush=True)
    elif op == "shutdown":
        print(json.dumps({"ok": True, "version": "1"}), flush=True)
        break
"#,
                ]);
                cmd
            })
        });
        assert!(poll_until(
            &mut ctrl,
            &config,
            1,
            &ep,
            &h_two,
            Some("local-asr"),
            Some("en"),
            Duration::from_secs(3),
            |s| matches!(s.status, TranslationStatus::Failed(_))
        ));
        assert_eq!(ctrl.snapshot.translated_count, 1);
        assert_eq!(ctrl.snapshot.total_count, 2);
        assert_eq!(
            ctrl.snapshot.entries.get(&k1).map(|(_, t)| t),
            Some("译:Good first sentence.".into())
        );
        assert!(ctrl.snapshot.entries.get(&k2).is_none());

        // Inject pre-existing dirty control-only & control-padded rows directly into SQLite and verify
        // both load_entries and load_entries_for_keys clean/filter them consistently.
        let fp = cache::episode_media_fingerprint(&ep);
        let sv = cache::source_version_tag("local-asr", Some("en"), "local-asr");
        let conn = rusqlite::Connection::open(cache::db_path(&config)).unwrap();
        let hash = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(ep.id.as_bytes())
        );
        let model_version = models::lookup_spec(PackId::EnZh).version;
        conn.execute(
            "INSERT OR REPLACE INTO translation_entries
             (item_kind, item_hash, media_fingerprint, pack_id, model_version, vocab_mode, cue_key, translated_text, updated_at)
             VALUES ('episode', ?1, ?2, 'en-zh', ?3, 'full', ?4, ?5, 1)",
            rusqlite::params![hash, fp, model_version, k2, "\u{0007}"],
        )
        .unwrap();
        conn.execute(
            "UPDATE translation_entries SET translated_text = ?1 WHERE cue_key = ?2",
            rusqlite::params![" \u{0007}清洗后译文\u{0007} ", k1],
        )
        .unwrap();
        drop(conn);

        let all_loaded =
            cache::load_entries(&config, "episode", &ep.id, &fp, Some(&sv), PackId::EnZh).unwrap();
        assert_eq!(all_loaded.get(&k1).map(String::as_str), Some("清洗后译文"));
        assert!(!all_loaded.contains_key(&k2));

        let by_keys = cache::load_entries_for_keys(
            &config,
            "episode",
            &ep.id,
            &fp,
            Some(&sv),
            PackId::EnZh,
            &[k1.as_str(), k2.as_str()],
        )
        .unwrap();
        assert_eq!(by_keys.get(&k1).map(String::as_str), Some("清洗后译文"));
        assert!(!by_keys.contains_key(&k2));
    }
}
