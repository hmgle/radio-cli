use crate::error::{DomainError, ErrorCode};
use crate::{
    USER_AGENT,
    config::{Config, validate_url},
    directory::Directory,
    model::{Recording, Station},
    process,
    store::Store,
};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub struct RecordingLock {
    file: File,
}

impl RecordingLock {
    fn path(runtime_dir: &Path, id: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        let key = format!("{:x}", Sha256::digest(id.as_bytes()));
        runtime_dir.join("recordings").join(format!("{key}.lock"))
    }

    pub fn acquire(runtime_dir: &Path, id: &str) -> Result<Self> {
        Self::try_acquire(runtime_dir, id)?
            .ok_or_else(|| DomainError::new(ErrorCode::RecordingInUse).into())
    }

    pub fn try_acquire(runtime_dir: &Path, id: &str) -> Result<Option<Self>> {
        Self::try_lock(runtime_dir, id, true)
    }

    pub fn try_acquire_shared(runtime_dir: &Path, id: &str) -> Result<Option<Self>> {
        Self::try_lock(runtime_dir, id, false)
    }

    fn try_lock(runtime_dir: &Path, id: &str, exclusive: bool) -> Result<Option<Self>> {
        let path = Self::path(runtime_dir, id);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        let locked = if exclusive {
            FileExt::try_lock_exclusive(&file)
        } else {
            FileExt::try_lock_shared(&file)
        };
        match locked {
            Ok(()) => Ok(Some(Self { file })),
            Err(error) if is_lock_contended(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

fn is_lock_contended(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

impl Drop for RecordingLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

pub struct Recorder {
    pub space_estimated: bool,
    child: Child,
    pub record: Recording,
    partial: PathBuf,
    deadline: Option<Instant>,
    until: Option<jiff::Timestamp>,
    target_duration: Option<Duration>,
    ended_without_stop: bool,
    reached_until: bool,
    timed_out: bool,
    progress: Arc<AtomicU64>,
    duration_ms: u64,
    readers: Vec<thread::JoinHandle<()>>,
    errors: Arc<std::sync::Mutex<String>>,
    reconnects: Arc<AtomicU64>,
    finished: bool,
    stop_requested: bool,
    _lock: RecordingLock,
}

pub struct RecordingMetadata<'a> {
    pub station: &'a Station,
    pub track: Option<&'a str>,
    pub id: Option<&'a str>,
    pub requested_until: Option<jiff::Timestamp>,
}

fn filename_component(text: &str, max_chars: usize, max_bytes: usize) -> String {
    let mut result = String::new();
    for c in text
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .take(max_chars)
    {
        if result.len() + c.len_utf8() > max_bytes {
            break;
        }
        result.push(c);
    }
    result
}

fn track_filename_component(text: &str, max_bytes: usize) -> String {
    let words: Vec<_> = text
        .split_whitespace()
        .map(|word| filename_component(word, 40, max_bytes))
        .filter(|word| !word.is_empty())
        .collect();
    filename_component(&words.join("_"), 40, max_bytes)
}

const ERROR_TAIL_BYTES: usize = 8192;

fn recording_progress(line: &str) -> bool {
    line.split_once('=').is_some_and(|(key, _)| {
        matches!(
            key,
            "frame"
                | "fps"
                | "bitrate"
                | "total_size"
                | "out_time_us"
                | "out_time_ms"
                | "out_time"
                | "dup_frames"
                | "drop_frames"
                | "speed"
                | "progress"
        )
    })
}

fn append_error_tail(text: &mut String, line: &str) {
    // Keep readable diagnostic lines without allowing terminal control codes.
    text.extend(
        line.chars()
            .filter(|c| !c.is_control() || *c == '\n' || *c == '\t'),
    );
    let mut start = text.len().saturating_sub(ERROR_TAIL_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    if start > 0 {
        text.drain(..start);
    }
}

pub fn probe(config: &Config, url: &str, stop: &Arc<AtomicBool>) -> Result<Value> {
    probe_with_timeout(
        config,
        url,
        stop,
        Duration::from_secs(config.settings.probe_timeout_secs),
    )
}

fn probe_with_timeout(
    config: &Config,
    url: &str,
    stop: &Arc<AtomicBool>,
    timeout: Duration,
) -> Result<Value> {
    let data = process::output(
        Command::new(&config.settings.ffprobe).args([
            "-v",
            "error",
            "-rw_timeout",
            "5000000",
            "-analyzeduration",
            "1000000",
            "-probesize",
            "262144",
            "-user_agent",
            USER_AGENT,
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,bit_rate:format=duration,bit_rate",
            "-of",
            "json",
            "-i",
            url,
        ]),
        timeout,
        stop,
    )?;
    Ok(serde_json::from_slice(&data)?)
}

pub fn format_for_codec(codec: &str) -> Result<(&'static str, &'static str)> {
    match codec {
        "mp3" => Ok(("mp3", "mp3")),
        "aac" => Ok(("aac", "adts")),
        "vorbis" => Ok(("ogg", "ogg")),
        "opus" => Ok(("opus", "opus")),
        _ => bail!(DomainError::new(ErrorCode::UnsupportedCodec).with("codec", codec)),
    }
}

pub fn sidecar(record: &Recording) -> Result<()> {
    let path = PathBuf::from(format!("{}.json", record.path));
    crate::files::write_atomic(&path, &serde_json::to_vec_pretty(record)?, None)
}

fn complete_finalization(store: &Store, record: &mut Recording) -> Result<()> {
    let partial = PathBuf::from(&record.path);
    let final_path = PathBuf::from(
        record
            .final_path
            .as_ref()
            .context(DomainError::new(ErrorCode::FinalPathMissing))?,
    );
    if partial.exists() {
        crate::files::publish_noclobber(&partial, &final_path).with_context(|| {
            DomainError::new(ErrorCode::RecordingPublish)
                .with("id", &record.id)
                .with("path", partial.display())
                .with("final_path", final_path.display())
        })?;
    }
    let size = fs::metadata(&final_path)?.len();
    if size != record.size_bytes || size == 0 {
        bail!(DomainError::new(ErrorCode::RecordingSizeMismatch));
    }
    let mut complete = record.clone();
    complete.path = final_path.to_string_lossy().into();
    complete.status = "complete".into();
    complete.error = None;
    complete.recovery_pending = false;
    // The DB remains finalizing until the final sidecar is safely written.
    sidecar(&complete)?;
    store.save_recording(&complete)?;
    let _ = fs::remove_file(format!("{}.json", partial.display()));
    *record = complete;
    Ok(())
}

pub fn recover(store: &Store) -> Result<Vec<String>> {
    recover_in(store, None)
}

pub fn recover_in(store: &Store, runtime_dir: Option<&Path>) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    for mut r in store.unfinished_recordings()? {
        let _lock = if let Some(rt) = runtime_dir {
            let Some(lock) = RecordingLock::try_acquire(rt, &r.id)? else {
                continue;
            };
            let Ok(current) = store.recording(&r.id) else {
                continue;
            };
            if !matches!(current.status.as_str(), "recording" | "finalizing")
                && !current.recovery_pending
            {
                continue;
            }
            r = current;
            Some(lock)
        } else {
            None
        };
        let result = (|| -> Result<()> {
            if r.status == "finalizing" {
                return complete_finalization(store, &mut r);
            }
            if r.status == "recording" {
                r.status = "interrupted".into();
                r.stopped_at = Some(crate::timestamp::now());
                r.error = Some("上一个会话未正常结束；保留临时文件供恢复".into());
                r.size_bytes = fs::metadata(&r.path).map(|m| m.len()).unwrap_or(0);
                r.recovery_pending = true;
                store.save_recording(&r)?;
            }
            let retry = r.recovery_pending;
            if retry {
                r.error = Some(
                    if Path::new(&r.path).exists() {
                        "上一个会话未正常结束；临时文件保留，元数据已恢复"
                    } else {
                        "上一个会话未正常结束；音频文件缺失，元数据已恢复"
                    }
                    .into(),
                );
            }
            r.recovery_pending = false;
            sidecar(&r)?;
            if retry {
                store.save_recording(&r)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let message = format!(
                "恢复失败: 录音 {} ({})：{error:#}；使用 recordings recover 重试",
                r.id, r.path
            );
            r.error = Some(message.clone());
            r.recovery_pending = true;
            if let Err(db_error) = store.save_recording(&r) {
                warnings.push(format!("{message}；数据库: {db_error:#}"));
            } else {
                warnings.push(message);
            }
        }
    }
    Ok(warnings)
}

// An unbounded recording or unknown bitrate has no finite total estimate.
// Preserve the reserve check and make that limitation visible to the caller.
fn required_space(
    reserve_mb: u64,
    station_kbps: u32,
    info: &Value,
    duration: Option<Duration>,
) -> (u64, bool) {
    let positive = |v: &Value| {
        v.as_str()
            .and_then(|v| v.parse::<u64>().ok())
            .or_else(|| v.as_u64())
            .filter(|v| *v > 0)
    };
    let bitrate = positive(&info["streams"][0]["bit_rate"])
        .or_else(|| positive(&info["format"]["bit_rate"]))
        .or_else(|| (station_kbps > 0).then_some(u64::from(station_kbps) * 1000));
    let reserve = reserve_mb.saturating_mul(1024 * 1024);
    match (duration, bitrate) {
        (Some(duration), Some(bitrate)) => {
            let bytes = u128::from(bitrate).saturating_mul(duration.as_nanos());
            let bytes = bytes.div_ceil(8_000_000_000).min(u128::from(u64::MAX)) as u64;
            (reserve.saturating_add(bytes), true)
        }
        (None, _) | (_, None) => (reserve, false),
    }
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use super::*;
    pub(crate) fn filename_component(text: &str, max_chars: usize, max_bytes: usize) -> String {
        super::filename_component(text, max_chars, max_bytes)
    }
    pub(crate) fn track_filename_component(text: &str, max_bytes: usize) -> String {
        super::track_filename_component(text, max_bytes)
    }
    pub(crate) fn required_space(
        reserve_mb: u64,
        station_kbps: u32,
        info: &Value,
        duration: Option<Duration>,
    ) -> (u64, bool) {
        super::required_space(reserve_mb, station_kbps, info, duration)
    }
    pub(crate) fn append_error_tail(text: &mut String, line: &str) {
        super::append_error_tail(text, line);
    }
    pub(crate) fn recording_progress(line: &str) -> bool {
        super::recording_progress(line)
    }
}

impl Recorder {
    pub fn start(
        config: &Config,
        store: &Store,
        station: &Station,
        url: &str,
        dir: &Path,
        duration: Option<Duration>,
        stop: &Arc<AtomicBool>,
    ) -> Result<Self> {
        validate_url(url)?;
        let info = probe(config, url, stop)?;
        Self::start_with_info(config, store, station, url, dir, duration, info)
    }

    pub fn start_with_info(
        config: &Config,
        store: &Store,
        station: &Station,
        url: &str,
        dir: &Path,
        duration: Option<Duration>,
        info: Value,
    ) -> Result<Self> {
        Self::start_with_metadata(
            config,
            store,
            RecordingMetadata {
                station,
                track: None,
                id: None,
                requested_until: None,
            },
            url,
            dir,
            duration,
            info,
        )
    }

    pub fn start_with_metadata(
        config: &Config,
        store: &Store,
        metadata: RecordingMetadata<'_>,
        url: &str,
        dir: &Path,
        duration: Option<Duration>,
        info: Value,
    ) -> Result<Self> {
        let station = metadata.station;
        let track = metadata
            .track
            .map(crate::clean_text)
            .map(|title| title.trim().to_owned())
            .filter(|title| !title.is_empty());
        let id = match metadata.id {
            Some(custom) => parse_recording_id(custom)?,
            None => uuid::Uuid::new_v4().to_string(),
        };
        let lock = RecordingLock::acquire(&config.runtime_dir, &id)?;
        if store.recording_exists(&id)? {
            bail!(DomainError::new(ErrorCode::RecordingExists).with("id", &id));
        }
        let (space_duration, ffmpeg_duration, until_ts, requested_duration_ms, requested_until) =
            if let Some(until) = metadata.requested_until {
                let remaining = remaining_until(until)?;
                (
                    Some(remaining),
                    None,
                    Some(until),
                    None,
                    Some(crate::timestamp::format(until)),
                )
            } else {
                (
                    duration,
                    duration,
                    None,
                    duration.map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64),
                    None,
                )
            };
        validate_url(url)?;
        let codec = info["streams"][0]["codec_name"]
            .as_str()
            .context(DomainError::new(ErrorCode::NoAudio))?
            .to_owned();
        let (extension, muxer) = format_for_codec(&codec)?;
        let dir = std::path::absolute(dir)?;
        let (required, space_estimated) = required_space(
            config.settings.recording_min_free_mb,
            station.bitrate,
            &info,
            space_duration,
        );
        // A missing destination uses its nearest existing ancestor's filesystem.
        // Check before creating it so a rejected recording leaves no directories.
        let mut ancestor = dir.as_path();
        loop {
            match fs::metadata(ancestor) {
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    ancestor = ancestor
                        .parent()
                        .context(DomainError::new(ErrorCode::FinalPathMissing))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let available = fs2::available_space(ancestor)?;
        if available < required {
            bail!(
                DomainError::new(ErrorCode::InsufficientSpace)
                    .with("available", available)
                    .with("required", required)
            );
        }
        fs::create_dir_all(&dir)?;
        let dir = fs::canonicalize(dir)?;
        // Leave byte room for timestamps, suffixes, .part and .json.tmp even
        // when station and track names contain multibyte Unicode characters.
        let name = filename_component(&station.name, 60, 180);
        let track_name = track_filename_component(track.as_deref().unwrap_or(""), 200 - name.len());
        let label = if track_name.is_empty() {
            name
        } else {
            format!("{name}-{track_name}")
        };
        let base = format!(
            "{}-{}-{}",
            jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S"),
            label,
            &id[..8]
        );
        let final_path = dir.join(format!("{base}.{extension}"));
        let partial = dir.join(format!("{base}.{extension}.part"));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)?;
        let mut command = Command::new(&config.settings.ffmpeg);
        command.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-nostats",
            "-rw_timeout",
            "12000000",
            // Retry truncated HTTP/ICY streams, including non-seekable ones.
            // Exponential backoff stops when the next delay exceeds 2s;
            // these options also work with older FFmpeg versions. Do not use
            // reconnect_at_eof: a finite resource must not loop to fill -t.
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_delay_max",
            "2",
            "-analyzeduration",
            "1000000",
            "-probesize",
            "262144",
            "-user_agent",
            USER_AGENT,
            "-i",
            url,
            "-map",
            "0:a:0",
            "-c:a",
            "copy",
        ]);
        if let Some(duration) = ffmpeg_duration {
            command.arg("-t").arg(duration.as_secs_f64().to_string());
        }
        command.args(["-progress", "pipe:2", "-f", muxer, "pipe:1"]);
        // An exclusively created file is passed as stdout; no shell or unsafe FD setup.
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::from(file))
            .stderr(Stdio::piped());
        let child_result = process::spawn_owned(command);
        let mut child = match child_result {
            Ok(child) => child,
            Err(e) => {
                let _ = fs::remove_file(&partial);
                return Err(e).context(
                    DomainError::new(ErrorCode::MissingDependency).with("program", "ffmpeg"),
                );
            }
        };
        let progress = Arc::new(AtomicU64::new(0));
        let latest = progress.clone();
        let errors = Arc::new(std::sync::Mutex::new(String::new()));
        let target = errors.clone();
        let reconnects = Arc::new(AtomicU64::new(0));
        let retry_count = reconnects.clone();
        let stderr = child.stderr.take().unwrap();
        let reader = thread::spawn(move || {
            let mut input = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match input.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    _ => {}
                }
                if let Some(value) = line.trim().strip_prefix("out_time_us=") {
                    if let Ok(value) = value.parse::<u64>() {
                        latest.fetch_max(value / 1000, Ordering::Relaxed);
                    }
                } else if !recording_progress(line.trim()) {
                    // Count before trimming the tail so later diagnostics cannot
                    // erase evidence of an interrupted stream. HTTP/ICY inputs
                    // report "Will reconnect at"; the HLS demuxer reports
                    // "Failed to open segment" when a segment cannot be
                    // re-fetched and is skipped.
                    if line.contains("Will reconnect at") || line.contains("Failed to open segment")
                    {
                        retry_count.fetch_add(1, Ordering::Relaxed);
                    }
                    let mut text = target.lock().unwrap();
                    append_error_tail(&mut text, &line);
                }
            }
        });
        let record = Recording {
            id,
            stationuuid: station.stationuuid.clone(),
            station_name: station.name.clone(),
            track,
            source_url_resolved: url.into(),
            started_at: crate::timestamp::now(),
            stopped_at: None,
            media_duration_ms: None,
            codec,
            container: muxer.into(),
            path: partial.to_string_lossy().into(),
            final_path: Some(final_path.to_string_lossy().into()),
            size_bytes: 0,
            status: "recording".into(),
            error: None,
            reconnects: 0,
            recovery_pending: false,
            requested_duration_ms,
            requested_until,
        };
        let mut recorder = Self {
            space_estimated,
            child,
            record,
            partial,
            deadline: ffmpeg_duration.map(|d| {
                Instant::now() + d + Duration::from_secs(config.settings.playback_timeout_secs)
            }),
            until: until_ts,
            target_duration: ffmpeg_duration,
            ended_without_stop: false,
            reached_until: false,
            timed_out: false,
            progress,
            duration_ms: 0,
            readers: vec![reader],
            errors,
            reconnects,
            finished: false,
            stop_requested: false,
            _lock: lock,
        };
        store.insert_recording(&recorder.record)?;
        if let Err(error) = sidecar(&recorder.record) {
            let recording_id = recorder.record.id.clone();
            recorder.record.recovery_pending = true;
            recorder.record.error = Some(format!("侧车文件写入失败: {error:#}"));
            let _ = store.save_recording(&recorder.record);
            return Err(attach_recording_id(error, &recording_id));
        }
        Ok(recorder)
    }

    pub fn poll(&mut self) -> Result<bool> {
        self.duration_ms = self.progress.load(Ordering::Relaxed);
        self.ended_without_stop = self.child.try_wait()?.is_some();
        self.reached_until =
            !self.ended_without_stop && self.until.is_some_and(|u| jiff::Timestamp::now() >= u);
        self.timed_out = !self.ended_without_stop
            && !self.reached_until
            && self.deadline.is_some_and(|d| Instant::now() >= d);
        Ok(self.ended_without_stop || self.reached_until || self.timed_out)
    }

    pub fn poll_sleep_budget(&self) -> Duration {
        let cap = Duration::from_millis(100);
        match self.until {
            Some(until) => remaining_until(until).unwrap_or(Duration::ZERO).min(cap),
            None => cap,
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.duration_ms
    }

    fn stop_child(&mut self) -> Result<std::process::ExitStatus> {
        if let Some(status) = self.child.try_wait()? {
            return Ok(status);
        }
        // FFmpeg only reads "q" from a terminal, never from a piped stdin;
        // SIGINT is its supported graceful stop and still finalizes the file.
        self.stop_requested = true;
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGINT) };
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                self.child.kill()?;
                return Ok(self.child.wait()?);
            }
            thread::sleep(Duration::from_millis(30));
        }
    }

    pub fn finish(self, config: &Config, store: &Store, reason: Option<&str>) -> Result<Recording> {
        self.finish_cancellable(config, store, reason, &Arc::new(AtomicBool::new(false)))
    }

    pub fn finish_cancellable(
        mut self,
        config: &Config,
        store: &Store,
        reason: Option<&str>,
        stop: &Arc<AtomicBool>,
    ) -> Result<Recording> {
        let status = self.stop_child()?;
        for handle in self.readers.drain(..) {
            let _ = handle.join();
        }
        self.duration_ms = self.progress.load(Ordering::Relaxed);
        self.record.stopped_at = Some(crate::timestamp::now());
        self.record.reconnects = self.reconnects.load(Ordering::Relaxed);
        self.record.size_bytes = fs::metadata(&self.partial)?.len();
        let verification = probe_with_timeout(
            config,
            &self.partial.to_string_lossy(),
            stop,
            Duration::from_secs(2),
        );
        if let Ok(info) = &verification {
            self.record.media_duration_ms = info["format"]["duration"]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|d| d.is_finite() && *d >= 0.)
                .map(|d| (d * 1000.) as u64);
        }
        let premature = self.ended_without_stop
            && self.until.is_none_or(|u| jiff::Timestamp::now() < u)
            && self.target_duration.is_none_or(|d| {
                self.record
                    .media_duration_ms
                    .unwrap_or(self.duration_ms)
                    .saturating_add(100)
                    < d.as_millis() as u64
            });
        let reason = reason.or(if self.timed_out {
            Some("录音未在时限内完成")
        } else if premature && status.success() {
            Some("直播源提前结束")
        } else {
            None
        });
        // FFmpeg exits 255 after finalizing on our SIGINT; a stop we asked for
        // is not a failure as long as the output verifies below.
        let graceful = status.success() || self.stop_requested;
        self.record.status = if graceful && reason.is_none() && self.record.size_bytes > 0 {
            "complete"
        } else if reason.is_some() {
            "interrupted"
        } else {
            "failed"
        }
        .into();
        if self.record.status == "complete"
            && verification
                .as_ref()
                .ok()
                .and_then(|info| info["streams"][0]["codec_name"].as_str())
                != Some(self.record.codec.as_str())
        {
            self.record.status = "failed".into();
            self.record.error = Some("录音文件未通过音频轨道验证；保留临时文件".into());
        }
        // Progress remains useful when a native live container has no duration field.
        if self.record.media_duration_ms.is_none() && self.duration_ms > 0 {
            self.record.media_duration_ms = Some(self.duration_ms);
        }
        if self.record.status == "complete" {
            // Persist intent before moving the only audio file. A failed DB
            // write leaves the original recording and its .part file intact.
            self.record.status = "finalizing".into();
            store.save_recording(&self.record)?;
            sidecar(&self.record)?;
            if let Err(error) = complete_finalization(store, &mut self.record) {
                self.record.recovery_pending = true;
                self.record.error = Some(format!(
                    "录音 {} ({}) 收尾待重试: {error:#}",
                    self.record.id, self.record.path
                ));
                let _ = store.save_recording(&self.record);
                let _ = sidecar(&self.record);
                return Err(error).context(self.record.error.clone().unwrap());
            }
        } else {
            let errors = self.errors.lock().unwrap();
            let summary = self
                .record
                .error
                .as_deref()
                .or(reason)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("FFmpeg: {status}"));
            self.record.error = Some(if errors.trim().is_empty() {
                summary
            } else {
                format!("{summary}\n{}", errors.trim())
            });
        }
        if self.record.status != "complete" {
            store.save_recording(&self.record)?;
            sidecar(&self.record)?;
        }
        self.finished = true;
        Ok(self.record.clone())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.stop_child();
        }
        for handle in self.readers.drain(..) {
            let _ = handle.join();
        }
    }
}

pub fn parse_duration(value: &str) -> Result<Duration> {
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let n = value[..split]
        .parse::<u64>()
        .context(DomainError::new(ErrorCode::InvalidDuration))?;
    let factor = match &value[split..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => bail!(DomainError::new(ErrorCode::DurationUnit)),
    };
    let secs = n
        .checked_mul(factor)
        .context(DomainError::new(ErrorCode::DurationOverflow))?;
    if secs == 0 || secs > 365 * 24 * 3600 {
        bail!(DomainError::new(ErrorCode::DurationRange));
    }
    Ok(Duration::from_secs(secs))
}

pub fn parse_until(value: &str) -> Result<jiff::Timestamp> {
    value
        .trim()
        .parse::<jiff::Timestamp>()
        .context(DomainError::new(ErrorCode::InvalidUntil))
}

pub fn parse_recording_id(value: &str) -> Result<String> {
    let parsed =
        uuid::Uuid::parse_str(value.trim()).context(DomainError::new(ErrorCode::InvalidUuid))?;
    Ok(parsed.to_string())
}

pub fn remaining_until(until: jiff::Timestamp) -> Result<Duration> {
    let now = jiff::Timestamp::now();
    if until <= now {
        bail!(
            DomainError::new(ErrorCode::UntilExpired)
                .with("until", crate::timestamp::format(until))
        );
    }
    let span = until.duration_since(now);
    let secs = span.as_secs();
    let nanos = span.subsec_nanos();
    if secs < 0 || (secs == 0 && nanos <= 0) {
        bail!(
            DomainError::new(ErrorCode::UntilExpired)
                .with("until", crate::timestamp::format(until))
        );
    }
    let duration = Duration::new(secs as u64, nanos as u32);
    if duration > Duration::from_secs(365 * 24 * 3600) {
        bail!(DomainError::new(ErrorCode::DurationRange));
    }
    Ok(duration)
}

pub fn attach_recording_id(error: anyhow::Error, recording_id: &str) -> anyhow::Error {
    let mut domain = error
        .downcast_ref::<DomainError>()
        .cloned()
        .unwrap_or_else(|| DomainError::new(ErrorCode::RecordingIncomplete));
    domain
        .params
        .entry("recording_id".into())
        .or_insert_with(|| recording_id.to_owned());
    error.context(domain)
}

#[allow(clippy::too_many_arguments)]
pub fn standalone_start(
    config: &Config,
    store: &Store,
    directory: &mut Directory,
    uuid: &str,
    duration: Option<Duration>,
    until: Option<jiff::Timestamp>,
    id: Option<&str>,
    dir: Option<&Path>,
    stop: &Arc<AtomicBool>,
) -> Result<Recorder> {
    if let Some(until) = until {
        remaining_until(until)?;
    }
    let validated_id = id.map(parse_recording_id).transpose()?;
    if let Some(ref custom_id) = validated_id {
        let _probe_lock = RecordingLock::acquire(&config.runtime_dir, custom_id)?;
        if store.recording_exists(custom_id)? {
            bail!(DomainError::new(ErrorCode::RecordingExists).with("id", custom_id));
        }
    }
    let mut station = store.station(uuid)?;
    let mut tried = Vec::new();
    let mut last = None;
    let output_dir = dir.unwrap_or(&config.recording_dir);
    for refresh in [false, true] {
        if refresh {
            if station.custom {
                break;
            }
            if let Ok(Some(updated)) = directory.refresh(uuid) {
                store.upsert(&updated)?;
                station = updated;
            }
        }
        for url in station.stream_candidates(&store.backups(uuid)?) {
            if tried.contains(&url) {
                continue;
            }
            tried.push(url.clone());
            let probe_timeout = match until {
                Some(ts) => {
                    let remaining = remaining_until(ts)?;
                    Duration::from_secs(config.settings.probe_timeout_secs).min(remaining)
                }
                None => Duration::from_secs(config.settings.probe_timeout_secs),
            };
            let result = probe_with_timeout(config, &url, stop, probe_timeout).and_then(|info| {
                let codec = info["streams"][0]["codec_name"]
                    .as_str()
                    .context(DomainError::new(ErrorCode::NoAudio))?;
                format_for_codec(codec)?;
                Recorder::start_with_metadata(
                    config,
                    store,
                    RecordingMetadata {
                        station: &station,
                        track: None,
                        id: validated_id.as_deref(),
                        requested_until: until,
                    },
                    &url,
                    output_dir,
                    duration,
                    info,
                )
            });
            match result {
                Ok(recorder) => return Ok(recorder),
                Err(error) => {
                    let terminal_domain = error.downcast_ref::<DomainError>().is_some_and(|d| {
                        d.params.contains_key("recording_id")
                            || matches!(
                                d.code,
                                ErrorCode::UntilExpired
                                    | ErrorCode::RecordingExists
                                    | ErrorCode::RecordingInUse
                                    | ErrorCode::InsufficientSpace
                                    | ErrorCode::MissingDependency
                                    | ErrorCode::Cancelled
                            )
                    });
                    if terminal_domain
                        || stop.load(Ordering::Relaxed)
                        || error.chain().any(|cause| {
                            cause.downcast_ref::<std::io::Error>().is_some_and(|e| {
                                matches!(
                                    e.kind(),
                                    std::io::ErrorKind::NotFound
                                        | std::io::ErrorKind::PermissionDenied
                                )
                            })
                        })
                    {
                        return Err(error);
                    }
                    if let Some(ts) = until {
                        remaining_until(ts)?;
                    }
                    last = Some(error);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!(DomainError::new(ErrorCode::NoRecordingStream))))
        .context(DomainError::new(ErrorCode::RecordingSourcesFailed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_track_is_optional_for_older_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let old = pending(dir.path());
        let value = serde_json::to_value(&old).unwrap();
        assert!(value.get("track").is_none());
        let decoded: Recording = serde_json::from_value(value).unwrap();
        assert!(decoded.track.is_none());
    }

    fn pending(dir: &Path) -> Recording {
        let partial = dir.join("test.mp3.part");
        fs::write(&partial, b"verified audio").unwrap();
        Recording {
            id: uuid::Uuid::new_v4().to_string(),
            stationuuid: uuid::Uuid::new_v4().to_string(),
            station_name: "test".into(),
            track: None,
            source_url_resolved: "https://example.com/audio".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
            stopped_at: Some("2026-01-01T00:00:01Z".into()),
            media_duration_ms: Some(1000),
            codec: "mp3".into(),
            container: "mp3".into(),
            path: partial.to_string_lossy().into(),
            final_path: Some(dir.join("test.mp3").to_string_lossy().into()),
            size_bytes: 14,
            status: "finalizing".into(),
            error: None,
            reconnects: 0,
            recovery_pending: false,
            requested_duration_ms: None,
            requested_until: None,
        }
    }

    #[test]
    fn space_estimate_prefers_audio_bitrate_and_reports_unknown_totals() {
        let reserve = 16 * 1024 * 1024;
        let mut info =
            serde_json::json!({"streams":[{"bit_rate":"128000"}], "format":{"bit_rate":"256000"}});
        assert_eq!(
            required_space(16, 320, &info, Some(Duration::from_millis(1500))),
            (reserve + 24000, true)
        );
        assert_eq!(required_space(16, 320, &info, None), (reserve, false));
        info["streams"][0]["bit_rate"] = "0".into();
        assert_eq!(
            required_space(16, 320, &info, Some(Duration::from_secs(1))),
            (reserve + 32000, true)
        );
        assert_eq!(
            required_space(16, 0, &Value::Null, Some(Duration::from_secs(1))),
            (reserve, false)
        );
        assert_eq!(
            required_space(16, 128, &Value::Null, Some(Duration::from_secs(1))),
            (reserve + 16000, true)
        );
        let extreme = serde_json::json!({"streams":[{"bit_rate":u64::MAX.to_string()}]});
        assert_eq!(
            required_space(16, 0, &extreme, Some(Duration::from_secs(u64::MAX))),
            (u64::MAX, true)
        );
    }

    #[test]
    fn recovery_repairs_each_publication_boundary_idempotently() {
        for phase in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("radio.db")).unwrap();
            let mut r = pending(dir.path());
            r.reconnects = 2;
            store.save_recording(&r).unwrap();
            sidecar(&r).unwrap();
            if phase >= 1 {
                fs::hard_link(&r.path, r.final_path.as_ref().unwrap()).unwrap();
            }
            if phase >= 2 {
                crate::files::publish_noclobber(
                    Path::new(&r.path),
                    Path::new(r.final_path.as_ref().unwrap()),
                )
                .unwrap();
            }
            if phase >= 3 {
                let mut complete = r.clone();
                complete.path = complete.final_path.clone().unwrap();
                complete.status = "complete".into();
                sidecar(&complete).unwrap();
            }
            if phase == 4 {
                // A blocked DB write after publication must leave recoverable intent.
                let lock = rusqlite::Connection::open(dir.path().join("radio.db")).unwrap();
                lock.execute_batch("BEGIN IMMEDIATE").unwrap();
                assert!(complete_finalization(&store, &mut r).is_err());
                lock.execute_batch("ROLLBACK").unwrap();
            }
            recover(&store).unwrap();
            recover(&store).unwrap();
            let saved = store.recordings(1).unwrap().remove(0);
            assert_eq!(saved.status, "complete");
            assert_eq!(saved.reconnects, 2);
            assert_eq!(fs::read(&saved.path).unwrap(), b"verified audio");
            assert_eq!(
                serde_json::from_slice::<Recording>(
                    &fs::read(format!("{}.json", saved.path)).unwrap()
                )
                .unwrap()
                .id,
                saved.id
            );
            assert!(!Path::new(&r.path).exists());
        }
    }

    #[test]
    fn successful_sidecar_retry_clears_recovery_pending_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("radio.db")).unwrap();
        let mut r = pending(dir.path());
        r.status = "recording".into();
        r.path = dir.path().join("missing/old.part").to_string_lossy().into();
        store.save_recording(&r).unwrap();
        assert_eq!(recover(&store).unwrap().len(), 1);
        assert_eq!(store.unfinished_recordings().unwrap().len(), 1);
        let mut retry = store.recordings(1).unwrap().remove(0);
        assert!(retry.recovery_pending);
        retry.error = Some("diagnostic wording has changed".into());
        store.save_recording(&retry).unwrap();
        assert_eq!(store.unfinished_recordings().unwrap().len(), 1);
        fs::create_dir(dir.path().join("missing")).unwrap();
        assert!(recover(&store).unwrap().is_empty());
        assert!(store.unfinished_recordings().unwrap().is_empty());
        let saved = store.recordings(1).unwrap().remove(0);
        assert_eq!(saved.status, "interrupted");
        assert!(!saved.recovery_pending);
        assert!(saved.error.as_deref().unwrap().contains("音频文件缺失"));
        assert!(Path::new(&format!("{}.json", saved.path)).exists());
        assert!(recover(&store).unwrap().is_empty());
    }

    #[test]
    fn recovery_selection_uses_the_flag_instead_of_error_text() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("radio.db")).unwrap();
        let mut record = pending(dir.path());
        record.status = "interrupted".into();
        record.error = Some("恢复失败: diagnostic text alone".into());
        store.save_recording(&record).unwrap();
        assert!(store.unfinished_recordings().unwrap().is_empty());
        record.recovery_pending = true;
        record.error = None;
        store.save_recording(&record).unwrap();
        assert_eq!(store.unfinished_recordings().unwrap().len(), 1);
        assert!(recover(&store).unwrap().is_empty());
        assert!(store.unfinished_recordings().unwrap().is_empty());
    }

    #[test]
    fn version_one_database_migrates_legacy_recovery_state_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let mut record = pending(dir.path());
        record.status = "interrupted".into();
        record.error = Some("恢复失败: old-format sidecar failure".into());
        let mut json = serde_json::to_value(&record).unwrap();
        json.as_object_mut().unwrap().remove("recovery_pending");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE recordings (id TEXT PRIMARY KEY,status TEXT NOT NULL,json TEXT NOT NULL);
            CREATE TABLE stations (uuid TEXT PRIMARY KEY,name TEXT NOT NULL,search TEXT NOT NULL,
                country TEXT NOT NULL,languages TEXT NOT NULL,tags TEXT NOT NULL,bitrate INTEGER NOT NULL,
                popularity INTEGER NOT NULL,custom INTEGER NOT NULL,active INTEGER NOT NULL,json TEXT NOT NULL);
            CREATE TABLE meta (key TEXT PRIMARY KEY,value TEXT NOT NULL);
            CREATE TABLE favorites (uuid TEXT PRIMARY KEY REFERENCES stations(uuid),created_at TEXT NOT NULL);
            CREATE TABLE history (id INTEGER PRIMARY KEY,uuid TEXT NOT NULL REFERENCES stations(uuid),played_at TEXT NOT NULL);
            CREATE INDEX history_station ON history(uuid);
            PRAGMA user_version=1;").unwrap();
        conn.execute(
            "INSERT INTO recordings VALUES (?1,?2,?3)",
            rusqlite::params![record.id, record.status, json.to_string()],
        )
        .unwrap();
        drop(conn);
        let store = Store::open(&path).unwrap();
        assert!(store.unfinished_recordings().unwrap()[0].recovery_pending);
        assert!(recover(&store).unwrap().is_empty());
        assert!(!store.recordings(1).unwrap()[0].recovery_pending);
        drop(store);
        let store = Store::open(&path).unwrap();
        assert!(store.unfinished_recordings().unwrap().is_empty());
        let conn = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
                .unwrap(),
            11
        );
    }

    #[test]
    fn publication_never_overwrites_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("radio.db")).unwrap();
        let mut r = pending(dir.path());
        store.save_recording(&r).unwrap();
        fs::write(r.final_path.as_ref().unwrap(), b"other recording").unwrap();
        assert!(complete_finalization(&store, &mut r).is_err());
        assert_eq!(
            fs::read(r.final_path.as_ref().unwrap()).unwrap(),
            b"other recording"
        );
        assert_eq!(fs::read(&r.path).unwrap(), b"verified audio");
        fs::remove_file(r.final_path.as_ref().unwrap()).unwrap();
        recover(&store).unwrap();
        assert_eq!(store.recordings(1).unwrap()[0].status, "complete");
    }

    #[test]
    fn publication_rejects_matching_contents_and_symlink_destinations() {
        use std::os::unix::fs::symlink;
        for symlink_target in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("radio.db")).unwrap();
            let mut r = pending(dir.path());
            let final_path = PathBuf::from(r.final_path.as_ref().unwrap());
            if symlink_target {
                symlink(&r.path, &final_path).unwrap();
            } else {
                fs::copy(&r.path, &final_path).unwrap();
            }
            assert!(complete_finalization(&store, &mut r).is_err());
            assert_eq!(fs::read(&r.path).unwrap(), b"verified audio");
            assert_eq!(fs::read(final_path).unwrap(), b"verified audio");
            assert_eq!(r.status, "finalizing");
        }
    }

    #[test]
    fn until_and_recording_id_parsing_validate_bounds_and_formats() {
        assert!(parse_until("2026-12-18T10:00:00Z").is_ok());
        assert!(parse_until("2026-12-18T10:00:00+08:00").is_ok());
        assert!(parse_until("not-a-timestamp").is_err());

        let past = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(5);
        assert_eq!(
            remaining_until(past)
                .unwrap_err()
                .downcast_ref::<DomainError>()
                .unwrap()
                .code,
            ErrorCode::UntilExpired
        );
        let future = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(10);
        assert!(remaining_until(future).unwrap() > Duration::ZERO);
        let too_far = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(400 * 24 * 3600);
        assert_eq!(
            remaining_until(too_far)
                .unwrap_err()
                .downcast_ref::<DomainError>()
                .unwrap()
                .code,
            ErrorCode::DurationRange
        );

        let raw = "550E8400-E29B-41D4-A716-446655440000";
        assert_eq!(
            parse_recording_id(raw).unwrap(),
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert!(parse_recording_id("not-a-uuid").is_err());
    }

    #[test]
    fn recovery_skips_actively_locked_recordings_and_recovers_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let store = Store::open(&dir.path().join("radio.db")).unwrap();

        let mut active = pending(dir.path());
        active.id = uuid::Uuid::new_v4().to_string();
        active.status = "recording".into();
        let active_partial = dir.path().join("active.mp3.part");
        fs::write(&active_partial, b"live bytes").unwrap();
        active.path = active_partial.to_string_lossy().into();
        active.final_path = Some(dir.path().join("active.mp3").to_string_lossy().into());
        store.save_recording(&active).unwrap();

        let mut orphan = pending(dir.path());
        orphan.id = uuid::Uuid::new_v4().to_string();
        orphan.status = "recording".into();
        let orphan_partial = dir.path().join("orphan.mp3.part");
        fs::write(&orphan_partial, b"crashed bytes").unwrap();
        orphan.path = orphan_partial.to_string_lossy().into();
        orphan.final_path = Some(dir.path().join("orphan.mp3").to_string_lossy().into());
        store.save_recording(&orphan).unwrap();

        let lock = RecordingLock::acquire(&runtime, &active.id).unwrap();
        assert!(
            RecordingLock::try_acquire(&runtime, &active.id)
                .unwrap()
                .is_none()
        );
        assert!(
            RecordingLock::try_acquire_shared(&runtime, &active.id)
                .unwrap()
                .is_none()
        );

        assert!(recover_in(&store, Some(&runtime)).unwrap().is_empty());
        assert_eq!(store.recording(&active.id).unwrap().status, "recording");
        assert_eq!(store.recording(&orphan.id).unwrap().status, "interrupted");

        drop(lock);
        assert!(recover_in(&store, Some(&runtime)).unwrap().is_empty());
        assert_eq!(store.recording(&active.id).unwrap().status, "interrupted");
    }

    #[test]
    fn insert_recording_rejects_corrupted_existing_row_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("radio.db")).unwrap();
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        store
            .conn
            .execute(
                "INSERT INTO recordings (id,status,json,recovery_pending) VALUES (?1,'complete','{broken',0)",
                [id],
            )
            .unwrap();
        assert!(store.recording(id).is_err());
        assert!(store.recording_exists(id).unwrap());

        let mut rec = pending(dir.path());
        rec.id = id.into();
        let err = store.insert_recording(&rec).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::RecordingExists
        );
        let raw: String = store
            .conn
            .query_row("SELECT json FROM recordings WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(raw, "{broken");
    }

    #[test]
    fn post_insert_recording_id_error_is_preserved_and_stops_retries() {
        let err = attach_recording_id(anyhow::anyhow!("sidecar I/O failed"), "rec-123");
        let domain = err.downcast_ref::<DomainError>().unwrap();
        assert_eq!(domain.code, ErrorCode::RecordingIncomplete);
        assert_eq!(
            domain.params.get("recording_id").map(String::as_str),
            Some("rec-123")
        );
    }
}
