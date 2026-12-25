//! A warm recognizer for bounded windows, with timestamps supplied by the caller.
use super::{
    Segment,
    live::{Event, prepare_runtime, spawn_event_reader, worker_command_mode},
    models,
};
use crate::{
    config::Config,
    error::{DomainError, ErrorCode},
};
use anyhow::{Result, bail, ensure};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub(crate) struct ChunkRecognizer {
    child: Child,
    events: Option<Receiver<std::result::Result<Event, String>>>,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<Vec<u8>>>,
    supports_clip: bool,
    _lock: models::ResourceLock,
    _inference: Option<models::InferenceLock>,
}

impl Drop for ChunkRecognizer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.events.take();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
    }
}

impl ChunkRecognizer {
    pub fn start(config: &Config, stop: &Arc<AtomicBool>) -> Result<Self> {
        let inference = models::acquire_inference(config)?;
        Self::start_with_inference(config, inference, stop)
    }

    pub fn start_with_inference(
        config: &Config,
        inference: models::InferenceLock,
        stop: &Arc<AtomicBool>,
    ) -> Result<Self> {
        let lock = prepare_runtime(config, stop, None)?;
        let supports_clip = super::supports_token_timestamp_split(&config.settings.subtitles.model);
        Self::spawn_with_inference(
            worker_command_mode(config, 0, true, true),
            lock,
            Some(inference),
            supports_clip,
            stop,
        )
    }

    #[cfg(test)]
    fn spawn(command: Command, lock: models::ResourceLock, stop: &AtomicBool) -> Result<Self> {
        Self::spawn_with_inference(command, lock, None, false, stop)
    }

    #[cfg(test)]
    pub(crate) fn spawn_for_test(
        config: &Config,
        command: Command,
        inference: Option<models::InferenceLock>,
        stop: &AtomicBool,
    ) -> Result<Self> {
        let lock = models::lock(config, false)?;
        let supports_clip = super::supports_token_timestamp_split(&config.settings.subtitles.model);
        Self::spawn_with_inference(command, lock, inference, supports_clip, stop)
    }

    fn spawn_with_inference(
        command: Command,
        lock: models::ResourceLock,
        inference: Option<models::InferenceLock>,
        supports_clip: bool,
        stop: &AtomicBool,
    ) -> Result<Self> {
        let mut child = crate::process::spawn_owned(command)?;
        let stderr = crate::process::drain(child.stderr.take().unwrap(), 16384);
        let (events, reader) = spawn_event_reader(child.stdout.take().unwrap());
        let mut session = Self {
            child,
            events: Some(events),
            reader: Some(reader),
            stderr: Some(stderr),
            supports_clip,
            _lock: lock,
            _inference: inference,
        };
        let event = session.event(stop, Instant::now() + Duration::from_secs(90))?;
        ensure!(event.kind == "ready", "speech worker is not ready");
        Ok(session)
    }

    fn event(&mut self, stop: &AtomicBool, deadline: Instant) -> Result<Event> {
        loop {
            ensure!(
                !stop.load(Ordering::Relaxed),
                DomainError::new(ErrorCode::Cancelled)
            );
            ensure!(Instant::now() < deadline, "speech inference timed out");
            match self
                .events
                .as_ref()
                .unwrap()
                .recv_timeout(Duration::from_millis(25))
            {
                Ok(event) => {
                    let event = event.map_err(anyhow::Error::msg)?;
                    ensure!(event.v == 1 && event.epoch == 0, "invalid speech protocol");
                    return Ok(event);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    let diagnostics = self.stderr.take().unwrap().join().unwrap_or_default();
                    bail!(
                        "speech worker closed its output: {}",
                        crate::clean_text(&crate::redact::urls(&String::from_utf8_lossy(
                            &diagnostics
                        )))
                    );
                }
            }
        }
    }

    pub fn recognize(
        &mut self,
        audio: &DecodedChunk,
        stop: &AtomicBool,
        mut emit: impl FnMut(Segment) -> Result<()>,
    ) -> Result<()> {
        let request = match audio.clip_ms.filter(|_| self.supports_clip) {
            Some((clip_start_ms, clip_end_ms)) => serde_json::json!({
                "path": audio.path,
                "clip_start_ms": clip_start_ms,
                "clip_end_ms": clip_end_ms,
            }),
            None => serde_json::json!({"path": audio.path}),
        };
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}")?;
        let mut deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let event = self.event(stop, deadline)?;
            deadline = Instant::now() + Duration::from_secs(60);
            match event.kind.as_str() {
                "decoding" | "listening" => (),
                "segment" => {
                    ensure!(
                        event.end_ms > event.start_ms && event.end_ms <= audio.duration_ms + 32,
                        "invalid speech segment time range"
                    );
                    let text = crate::clean_text(&event.text);
                    if super::has_speech_content(&text) && event.start_ms < audio.duration_ms {
                        emit(Segment {
                            epoch: 0,
                            start_ms: audio.start_ms + event.start_ms,
                            end_ms: audio.start_ms + event.end_ms.min(audio.duration_ms),
                            text,
                        })?;
                    }
                }
                "done" => return Ok(()),
                _ => bail!("unexpected speech protocol event"),
            }
        }
    }
}

pub(crate) struct DecodedChunk {
    path: PathBuf,
    pub start_ms: u64,
    pub duration_ms: u64,
    pub clip_ms: Option<(u64, u64)>,
}
#[cfg(test)]
impl DecodedChunk {
    pub(crate) fn for_test(path: PathBuf, start_ms: u64, duration_ms: u64) -> Self {
        Self {
            path,
            start_ms,
            duration_ms,
            clip_ms: None,
        }
    }
}
impl Drop for DecodedChunk {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) const DEFAULT_SEEK_PREROLL_MS: u64 = 2_000;
pub(crate) const RETRY_SEEK_PREROLL_MS: u64 = 10_000;

#[cfg(test)]
pub(crate) fn decode_chunk(
    config: &Config,
    input: &str,
    start_ms: u64,
    duration_ms: u64,
    stop: &Arc<AtomicBool>,
) -> Result<DecodedChunk> {
    decode_chunk_optional(config, input, start_ms, duration_ms, stop)?
        .ok_or_else(|| anyhow::anyhow!("invalid decoded audio window"))
}

/// Decodes a bounded audio window, returning `Ok(None)` when a nonzero seek
/// lands at or past EOF and FFmpeg cleanly outputs zero PCM bytes.
#[cfg(test)]
pub(crate) fn decode_chunk_optional(
    config: &Config,
    input: &str,
    start_ms: u64,
    duration_ms: u64,
    stop: &Arc<AtomicBool>,
) -> Result<Option<DecodedChunk>> {
    decode_chunk_with_preroll(
        config,
        input,
        start_ms,
        duration_ms,
        DEFAULT_SEEK_PREROLL_MS,
        stop,
    )
}

/// Decodes a bounded audio window using an input-seek preroll backoff so
/// codecs with priming/SBR preroll (e.g. AAC/HE-AACv2 under FFmpeg 9) start
/// cleanly at `start_ms` before output `-ss` trims to the exact boundary.
pub(crate) fn decode_chunk_with_preroll(
    config: &Config,
    input: &str,
    start_ms: u64,
    duration_ms: u64,
    preroll_ms: u64,
    stop: &Arc<AtomicBool>,
) -> Result<Option<DecodedChunk>> {
    ensure!(
        duration_ms > 0 && duration_ms <= 32_000,
        "invalid audio window"
    );
    let path = config
        .runtime_dir
        .join(format!("captions-{}.pcm", uuid::Uuid::new_v4()));
    // Reserve the name; FFmpeg may only overwrite this task's own temporary file.
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let mut audio = DecodedChunk {
        path,
        start_ms,
        duration_ms: 0,
        clip_ms: None,
    };
    let mut command = Command::new(&config.settings.ffmpeg);
    command.args([
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-xerror",
        "-y",
    ]);
    if input.starts_with("http://") || input.starts_with("https://") {
        command.args([
            "-rw_timeout",
            &(config.settings.request_timeout_secs * 1_000_000).to_string(),
            "-user_agent",
            crate::USER_AGENT,
        ]);
    }
    if start_ms > 0 {
        let output_seek = format!("{:.3}", start_ms as f64 / 1000.);
        let input_seek_ms = start_ms.saturating_sub(preroll_ms);
        // Hybrid input+output seek with preserved timestamps and preroll backoff:
        // fast seek for large files while preventing both Ogg/Vorbis input-seek
        // clamping past EOF and AAC/HE-AAC priming skips past `start_ms`.
        if input_seek_ms > 0 {
            let input_seek = format!("{:.3}", input_seek_ms as f64 / 1000.);
            command.args(["-ss", &input_seek]);
        }
        command.args([
            "-i",
            input,
            "-copyts",
            "-start_at_zero",
            "-ss",
            &output_seek,
        ]);
    } else {
        command.args(["-i", input]);
    }
    command
        .args([
            "-t",
            &format!("{:.3}", duration_ms as f64 / 1000.),
            "-map",
            "0:a:0",
            "-vn",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-f",
            "f32le",
        ])
        .arg(&audio.path)
        .stdin(Stdio::null());
    let decoded = crate::process::output(
        &mut command,
        Duration::from_secs(config.settings.request_timeout_secs.max(30)),
        stop,
    );
    ensure!(
        !stop.load(Ordering::Relaxed),
        DomainError::new(ErrorCode::Cancelled)
    );
    decoded?;
    let size = fs::metadata(&audio.path)?.len();
    if size == 0 && start_ms > 0 {
        return Ok(None);
    }
    ensure!(
        size > 0 && size % 4 == 0 && size <= duration_ms * 64 + 2048,
        "invalid decoded audio window"
    );
    audio.duration_ms = size / 64;
    Ok(Some(audio))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    #[test]
    fn remote_window_finishes_while_the_rest_of_the_episode_is_unavailable() {
        use crate::test_support::Server;
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let fixture = dir.path().join("long.wav");
        crate::process::output(
            Command::new(&config.settings.ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=16000",
                    "-t",
                    "30",
                    "-ac",
                    "1",
                    "-c:a",
                    "pcm_s16le",
                    "-f",
                    "wav",
                ])
                .arg(&fixture),
            Duration::from_secs(5),
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let wav = fs::read(fixture).unwrap();
        // The fixture exposes a long body but withholds its tail until decoding
        // has returned. Reading the complete episode would deadlock this test.
        let released = Arc::new(AtomicBool::new(false));
        let release = released.clone();
        let server = Server::new(move |_, stream| {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                wav.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&wav[..128_000.min(wav.len())]);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !release.load(Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if Instant::now() >= deadline {
                release.store(true, Ordering::Relaxed);
            }
        });
        let result = decode_chunk(
            &config,
            &server.url,
            0,
            500,
            &Arc::new(AtomicBool::new(false)),
        );
        let returned_before_tail = !released.swap(true, Ordering::Relaxed);
        let audio = result.unwrap();
        assert_eq!(audio.duration_ms, 500);
        assert!(returned_before_tail);
    }
    fn fake_worker(config: &Config, script: &str, stop: &AtomicBool) -> ChunkRecognizer {
        let mut command = Command::new("sh");
        command
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        ChunkRecognizer::spawn(command, models::lock(config, false).unwrap(), stop).unwrap()
    }
    #[test]
    fn warm_worker_publishes_before_window_completion_and_keeps_media_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let stop = AtomicBool::new(false);
        let mut worker = fake_worker(
            &config,
            "printf '%s\\n' '{\"v\":1,\"epoch\":0,\"type\":\"ready\"}'; while read -r request; do printf '%s\\n' '{\"v\":1,\"epoch\":0,\"type\":\"segment\",\"start_ms\":10,\"end_ms\":100,\"text\":\"caption\"}'; read -r ack; printf '%s\\n' '{\"v\":1,\"epoch\":0,\"type\":\"done\"}'; done",
            &stop,
        );
        // The worker cannot finish a window until the caption callback runs.
        let mut seen = vec![];
        // Use a second input descriptor to acknowledge publication in the callback.
        use std::os::fd::AsFd;
        let mut ack = fs::File::from(
            worker
                .child
                .stdin
                .as_ref()
                .unwrap()
                .as_fd()
                .try_clone_to_owned()
                .unwrap(),
        );
        for start in [60_000, 15_000] {
            let audio = DecodedChunk {
                path: dir.path().join("unused"),
                start_ms: start,
                duration_ms: 100,
                clip_ms: None,
            };
            worker
                .recognize(&audio, &stop, |segment| {
                    seen.push(segment.start_ms);
                    ack.write_all(b"published\n")?;
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(seen, [60_010, 15_010]);
        drop(ack);
        drop(worker);
        assert!(models::lock(&config, true).is_ok());
    }

    #[test]
    fn cancelled_chunk_stops_a_waiting_worker_and_releases_resources() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let stop = AtomicBool::new(false);
        let mut worker = fake_worker(
            &config,
            "printf '%s\\n' '{\"v\":1,\"epoch\":0,\"type\":\"ready\"}'; read -r request; printf '%s\\n' '{\"v\":1,\"epoch\":0,\"type\":\"segment\",\"start_ms\":0,\"end_ms\":100,\"text\":\"caption\"}'; read -r hold",
            &stop,
        );
        let audio = DecodedChunk {
            path: dir.path().join("unused"),
            start_ms: 0,
            duration_ms: 100,
            clip_ms: None,
        };
        assert!(
            worker
                .recognize(&audio, &stop, |_| {
                    stop.store(true, Ordering::Relaxed);
                    Ok(())
                })
                .is_err()
        );
        drop(worker);
        assert!(models::lock(&config, true).is_ok());
    }
    #[test]
    fn windows_decode_only_the_requested_media_time_and_remove_temporary_pcm() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let path = dir.path().join("source.wav");
        fs::write(&path, crate::test_support::fixture("pcm_s16le", "wav")).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let audio = decode_chunk(&config, path.to_str().unwrap(), 50, 100, &stop).unwrap();
        assert_eq!(audio.start_ms, 50);
        assert_eq!(audio.duration_ms, 100);
        let temp = audio.path.clone();
        drop(audio);
        assert!(!temp.exists());
        assert!(decode_chunk(&config, "/does/not/exist", 0, 100, &stop).is_err());
        assert!(
            !fs::read_dir(&config.runtime_dir).unwrap().any(|p| p
                .unwrap()
                .path()
                .extension()
                .is_some_and(|s| s == "pcm"))
        );
    }

    #[test]
    fn aac_m4a_window_seeks_with_preroll_return_full_windows_and_clean_eof() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let path = dir.path().join("sine-62s.m4a");
        let stop = Arc::new(AtomicBool::new(false));
        crate::process::output(
            Command::new(&config.settings.ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000",
                    "-t",
                    "62",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                ])
                .arg(&path),
            Duration::from_secs(15),
            &stop,
        )
        .unwrap();
        let input = path.to_str().unwrap();

        for start_ms in [14_000, 29_000, 44_000] {
            let chunk = decode_chunk_optional(&config, input, start_ms, 17_000, &stop)
                .unwrap()
                .unwrap();
            assert_eq!(chunk.start_ms, start_ms);
            assert!(
                chunk.duration_ms.saturating_add(2) >= 17_000,
                "start={start_ms} short-read: {}ms",
                chunk.duration_ms
            );
        }
        let tail = decode_chunk_optional(&config, input, 59_000, 17_000, &stop)
            .unwrap()
            .unwrap();
        assert!(
            (2_500..=3_500).contains(&tail.duration_ms),
            "unexpected tail duration: {}ms",
            tail.duration_ms
        );
        assert!(
            decode_chunk_optional(&config, input, 65_000, 17_000, &stop)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn chunk_recognizer_filters_punctuation_only_and_sends_clip_only_for_sensevoice() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        let stop = AtomicBool::new(false);
        let req_log = dir.path().join("req.log");
        let script = format!(
            "printf '%s\\n' '{{\"v\":1,\"epoch\":0,\"type\":\"ready\"}}'; \
             while IFS= read -r request; do \
               printf '%s\\n' \"$request\" >> '{}'; \
               printf '%s\\n' '{{\"v\":1,\"epoch\":0,\"type\":\"segment\",\"start_ms\":10,\"end_ms\":20,\"text\":\"...，。！\"}}'; \
               printf '%s\\n' '{{\"v\":1,\"epoch\":0,\"type\":\"segment\",\"start_ms\":20,\"end_ms\":40,\"text\":\"嗯\"}}'; \
               printf '%s\\n' '{{\"v\":1,\"epoch\":0,\"type\":\"segment\",\"start_ms\":40,\"end_ms\":60,\"text\":\"OK\"}}'; \
               printf '%s\\n' '{{\"v\":1,\"epoch\":0,\"type\":\"done\"}}'; \
             done",
            req_log.display()
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut sv = ChunkRecognizer::spawn_for_test(&config, cmd, None, &stop).unwrap();
        let audio = DecodedChunk {
            path: dir.path().join("unused"),
            start_ms: 14_000,
            duration_ms: 100,
            clip_ms: Some((1_000, 16_000)),
        };
        let mut texts = vec![];
        sv.recognize(&audio, &stop, |s| {
            texts.push(s.text);
            Ok(())
        })
        .unwrap();
        assert_eq!(texts, ["嗯", "OK"]);
        drop(sv);

        config.settings.subtitles.model = "qwen3-asr-0.6b-int8".into();
        let mut cmd2 = Command::new("sh");
        cmd2.args(["-c", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut qwen = ChunkRecognizer::spawn_for_test(&config, cmd2, None, &stop).unwrap();
        qwen.recognize(&audio, &stop, |_| Ok(())).unwrap();
        drop(qwen);

        let lines: Vec<serde_json::Value> = fs::read_to_string(&req_log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["clip_start_ms"], 1_000);
        assert_eq!(lines[0]["clip_end_ms"], 16_000);
        assert!(lines[1].get("clip_start_ms").is_none());
        assert!(lines[1].get("clip_end_ms").is_none());
    }
}
