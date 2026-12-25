//! Single-connection FFmpeg PCM ingest and bounded ring buffer for delayed
//! synchronized live radio playback and ASR.
use crate::{USER_AGENT, config::Config};
use anyhow::Result;
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) const PLAYBACK_RATE: u32 = 48_000;
pub(crate) const DECIMATION: u64 = 3;
pub(crate) const PLAYBACK_CHANNELS: &str = "stereo";
pub(crate) const PLAYBACK_FORMAT: &str = "s16le";
pub(crate) const BYTES_PER_FRAME: usize = 4; // 2 channels * i16
pub(crate) const DEFAULT_PAUSE_BUFFER_SECS: u64 = 60;
const RING_EXTRA_SECS: u64 = 2;
const PLAYBACK_CHUNK_FRAMES: usize = 960; // 20ms at 48kHz
const MAX_TITLE_HISTORY: usize = 256;
const MAX_STDERR_DIAGNOSTICS: usize = 16 * 1024;
const STREAM_TITLE_MARKER: &[u8] = b"] Metadata update for StreamTitle: ";

/// 15-tap Hamming-windowed sinc low-pass FIR filter (fc = 7.2 kHz at fs = 48 kHz),
/// normalized to unity DC gain for anti-aliased 3:1 decimation to 16 kHz.
const FIR_TAPS: [f32; 15] = [
    0.001_118_3,
    -0.003_894_8,
    -0.016_034_9,
    -0.020_363_8,
    0.020_951_8,
    0.124_497_8,
    0.244_506_8,
    0.298_437_4,
    0.244_506_8,
    0.124_497_8,
    0.020_951_8,
    -0.020_363_8,
    -0.016_034_9,
    -0.003_894_8,
    0.001_118_3,
];

pub(crate) fn frames_to_ms(frames_48k: u64) -> u64 {
    frames_48k.saturating_mul(1000) / u64::from(PLAYBACK_RATE)
}

pub(crate) fn secs_to_frames(secs: u64) -> u64 {
    secs.saturating_mul(u64::from(PLAYBACK_RATE))
}

pub(crate) fn align_down_decimation(frames_48k: u64) -> u64 {
    frames_48k - (frames_48k % DECIMATION)
}

pub(crate) fn align_up_decimation(frames_48k: u64) -> u64 {
    let rem = frames_48k % DECIMATION;
    if rem == 0 {
        frames_48k
    } else {
        frames_48k.saturating_add(DECIMATION - rem)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TimeshiftTuning {
    pub delay_frames: u64,
    pub pause_buffer_frames: u64,
    pub pace_readrate: bool,
}

impl TimeshiftTuning {
    pub(crate) fn from_delay_secs(delay_secs: u8) -> Self {
        Self {
            delay_frames: secs_to_frames(u64::from(delay_secs)),
            pause_buffer_frames: secs_to_frames(DEFAULT_PAUSE_BUFFER_SECS),
            pace_readrate: true,
        }
    }

    pub(crate) fn ring_capacity_frames(&self) -> u64 {
        self.pause_buffer_frames
            .saturating_add(self.delay_frames)
            .saturating_add(secs_to_frames(RING_EXTRA_SECS))
            .max(PLAYBACK_CHUNK_FRAMES as u64 * 4)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RingSnapshot {
    pub written_frames: u64,
    pub oldest_frame: u64,
    pub first_audio_at: Option<Instant>,
    pub last_audio_at: Option<Instant>,
    pub eof: bool,
    pub error: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReadResult {
    Data(usize),
    Overflow {
        oldest_frame: u64,
        written_frames: u64,
    },
    Eof,
    Cancelled,
    Timeout,
}

struct RingState {
    buf: Vec<u8>,
    capacity_frames: u64,
    written_frames: u64,
    first_audio_at: Option<Instant>,
    last_audio_at: Option<Instant>,
    eof: bool,
    error: Option<String>,
    cancelled: bool,
    titles: VecDeque<(u64, String)>,
    base_title: Option<(u64, String)>,
    probe_titles_ambiguous: bool,
}

pub(crate) struct SharedRing {
    state: Mutex<RingState>,
    changed: Condvar,
}

impl SharedRing {
    pub(crate) fn new(capacity_frames: u64) -> Arc<Self> {
        let capacity_frames = capacity_frames.max(1);
        let byte_len = (capacity_frames as usize).saturating_mul(BYTES_PER_FRAME);
        Arc::new(Self {
            state: Mutex::new(RingState {
                buf: vec![0u8; byte_len],
                capacity_frames,
                written_frames: 0,
                first_audio_at: None,
                last_audio_at: None,
                eof: false,
                error: None,
                cancelled: false,
                titles: VecDeque::new(),
                base_title: None,
                probe_titles_ambiguous: false,
            }),
            changed: Condvar::new(),
        })
    }

    /// Non-blocking write of complete 48kHz stereo `s16le` frames.
    /// Readers never backpressure the ingest writer.
    pub(crate) fn push_pcm(&self, data: &[u8]) {
        let frames = (data.len() / BYTES_PER_FRAME) as u64;
        if frames == 0 {
            return;
        }
        let byte_count = (frames as usize) * BYTES_PER_FRAME;
        let mut state = self.state.lock().unwrap();
        let cap_bytes = state.buf.len();
        let start_bytes =
            ((state.written_frames % state.capacity_frames) as usize) * BYTES_PER_FRAME;
        if byte_count >= cap_bytes {
            // Keep only the final capacity window if a single write exceeds capacity.
            let tail = &data[byte_count - cap_bytes..byte_count];
            let new_written = state.written_frames.saturating_add(frames);
            let new_end_bytes = ((new_written % state.capacity_frames) as usize) * BYTES_PER_FRAME;
            let tail_first = cap_bytes - new_end_bytes;
            state.buf[new_end_bytes..].copy_from_slice(&tail[..tail_first]);
            state.buf[..new_end_bytes].copy_from_slice(&tail[tail_first..]);
            state.written_frames = new_written;
        } else {
            let first = (cap_bytes - start_bytes).min(byte_count);
            state.buf[start_bytes..start_bytes + first].copy_from_slice(&data[..first]);
            let rest = byte_count - first;
            if rest > 0 {
                state.buf[..rest].copy_from_slice(&data[first..byte_count]);
            }
            state.written_frames = state.written_frames.saturating_add(frames);
        }
        let now = Instant::now();
        state.first_audio_at.get_or_insert(now);
        state.last_audio_at = Some(now);
        self.changed.notify_all();
    }

    pub(crate) fn push_title(&self, title: String) {
        let mut state = self.state.lock().unwrap();
        let frame = state.written_frames;
        if frame == 0 {
            if state.probe_titles_ambiguous {
                return;
            }
            if let Some((0, existing)) = state.titles.back_mut() {
                if *existing != title {
                    // Multiple distinct StreamTitle blocks arrived during FFmpeg
                    // probing before the first PCM frame: timestamps cannot be
                    // attributed reliably, so degrade frame 0 to station name
                    // instead of showing a later title prematurely.
                    existing.clear();
                    state.probe_titles_ambiguous = true;
                }
                return;
            }
            state.titles.push_back((0, title));
            return;
        }
        if state.titles.back().is_some_and(|(_, last)| *last == title) {
            return;
        }
        if state
            .titles
            .back()
            .is_some_and(|(last_frame, _)| *last_frame == frame)
        {
            state.titles.back_mut().unwrap().1 = title;
        } else {
            state.titles.push_back((frame, title));
            while state.titles.len() > MAX_TITLE_HISTORY {
                if let Some(evicted) = state.titles.pop_front() {
                    state.base_title = Some(evicted);
                }
            }
        }
    }

    pub(crate) fn title_at_frame(&self, frame: u64) -> Option<String> {
        let state = self.state.lock().unwrap();
        let mut resolved = state
            .base_title
            .as_ref()
            .filter(|(t_frame, _)| *t_frame <= frame)
            .map(|(_, title)| title.as_str());
        for (t_frame, title) in &state.titles {
            if *t_frame <= frame {
                resolved = Some(title.as_str());
            } else {
                break;
            }
        }
        resolved.map(str::to_owned)
    }

    pub(crate) fn finish(&self, error: Option<String>) {
        let mut state = self.state.lock().unwrap();
        state.eof = true;
        if error.is_some() && state.error.is_none() {
            state.error = error;
        }
        self.changed.notify_all();
    }

    pub(crate) fn cancel(&self) {
        let mut state = self.state.lock().unwrap();
        state.cancelled = true;
        self.changed.notify_all();
    }

    pub(crate) fn notify(&self) {
        self.changed.notify_all();
    }

    pub(crate) fn oldest_frame(&self) -> u64 {
        let state = self.state.lock().unwrap();
        state.written_frames.saturating_sub(state.capacity_frames)
    }

    pub(crate) fn written_frames(&self) -> u64 {
        self.state.lock().unwrap().written_frames
    }

    pub(crate) fn snapshot(&self) -> RingSnapshot {
        let state = self.state.lock().unwrap();
        RingSnapshot {
            written_frames: state.written_frames,
            oldest_frame: state.written_frames.saturating_sub(state.capacity_frames),
            first_audio_at: state.first_audio_at,
            last_audio_at: state.last_audio_at,
            eof: state.eof,
            error: state.error.clone(),
        }
    }

    /// Read up to `max_frames` starting at absolute frame `cursor` into `dst`.
    /// Waits up to `wait` when caught up to `written_frames`.
    pub(crate) fn read_frames(
        &self,
        cursor: u64,
        dst: &mut [u8],
        max_frames: usize,
        wait: Duration,
        stop: &AtomicBool,
    ) -> ReadResult {
        let max_frames = max_frames.min(dst.len() / BYTES_PER_FRAME);
        if max_frames == 0 {
            return ReadResult::Data(0);
        }
        let deadline = Instant::now() + wait;
        let mut state = self.state.lock().unwrap();
        loop {
            if state.cancelled || stop.load(Ordering::Relaxed) {
                return ReadResult::Cancelled;
            }
            let oldest = state.written_frames.saturating_sub(state.capacity_frames);
            if cursor < oldest {
                return ReadResult::Overflow {
                    oldest_frame: oldest,
                    written_frames: state.written_frames,
                };
            }
            if cursor < state.written_frames {
                let avail = (state.written_frames - cursor).min(max_frames as u64) as usize;
                let byte_count = avail * BYTES_PER_FRAME;
                let cap_bytes = state.buf.len();
                let start_bytes = ((cursor % state.capacity_frames) as usize) * BYTES_PER_FRAME;
                let first = (cap_bytes - start_bytes).min(byte_count);
                dst[..first].copy_from_slice(&state.buf[start_bytes..start_bytes + first]);
                let rest = byte_count - first;
                if rest > 0 {
                    dst[first..byte_count].copy_from_slice(&state.buf[..rest]);
                }
                return ReadResult::Data(avail);
            }
            if state.eof {
                return ReadResult::Eof;
            }
            let now = Instant::now();
            if now >= deadline {
                return ReadResult::Timeout;
            }
            let (guard, timeout) = self
                .changed
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap();
            state = guard;
            if timeout.timed_out() && cursor >= state.written_frames && !state.eof {
                if state.cancelled || stop.load(Ordering::Relaxed) {
                    return ReadResult::Cancelled;
                }
                let oldest = state.written_frames.saturating_sub(state.capacity_frames);
                if cursor < oldest {
                    return ReadResult::Overflow {
                        oldest_frame: oldest,
                        written_frames: state.written_frames,
                    };
                }
                return ReadResult::Timeout;
            }
        }
    }
}

/// Anti-aliased 3:1 decimator from 48 kHz stereo `s16le` to 16 kHz mono `f32`.
pub(crate) struct Downsampler {
    history: [f32; FIR_TAPS.len()],
    phase: usize,
}

impl Default for Downsampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Downsampler {
    pub(crate) fn new() -> Self {
        Self {
            history: [0.0; FIR_TAPS.len()],
            phase: 0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.history = [0.0; FIR_TAPS.len()];
        self.phase = 0;
    }

    /// Process a slice of 48 kHz stereo `s16le` bytes whose frame count is a
    /// multiple of 3. Appends exactly `frames / 3` mono 16 kHz `f32` samples.
    pub(crate) fn process_stereo_s16le(&mut self, bytes: &[u8], out: &mut Vec<f32>) {
        out.clear();
        let frames = bytes.len() / BYTES_PER_FRAME;
        out.reserve(frames / (DECIMATION as usize) + 1);
        for chunk in bytes.as_chunks::<BYTES_PER_FRAME>().0 {
            let left = i16::from_le_bytes([chunk[0], chunk[1]]) as f32;
            let right = i16::from_le_bytes([chunk[2], chunk[3]]) as f32;
            let mono = ((left + right) * 0.5) / 32768.0;
            self.history.rotate_left(1);
            self.history[FIR_TAPS.len() - 1] = mono;
            self.phase += 1;
            if self.phase == DECIMATION as usize {
                self.phase = 0;
                let mut acc = 0.0_f32;
                for (sample, tap) in self.history.iter().zip(FIR_TAPS.iter()) {
                    acc += sample * tap;
                }
                out.push(acc.clamp(-1.0, 1.0));
            }
        }
    }
}

/// Encode a framed 16 kHz PCM chunk (`<QI` header + little-endian `f32` samples)
/// for `worker.py` in `framed: true` mode.
pub(crate) fn encode_framed_chunk(start_sample_16k: u64, samples: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(12 + samples.len() * 4);
    out.extend_from_slice(&start_sample_16k.to_le_bytes());
    out.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    for &sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
}

pub(crate) fn parse_ffmpeg_icy_title(line: &[u8], asiafm_patch: bool) -> Option<String> {
    let pos = line
        .windows(STREAM_TITLE_MARKER.len())
        .position(|window| window == STREAM_TITLE_MARKER)?;
    let mut raw = &line[pos + STREAM_TITLE_MARKER.len()..];
    while let Some(&last) = raw.last() {
        if last == b'\r' || last == b'\n' {
            raw = &raw[..raw.len() - 1];
        } else {
            break;
        }
    }
    let cleaned = crate::player::icy_title_bytes(raw);
    Some(if asiafm_patch {
        crate::player::asiafm::title(&cleaned)
    } else {
        cleaned
    })
}

/// Cloneable read-only handle handed to `speech::Controller` so ASR can attach,
/// restart, or fail independently of playback and FFmpeg.
#[derive(Clone)]
pub(crate) struct SyncedAudioFeed {
    pub generation: u64,
    pub ingest_id: u64,
    pub timeline_epoch: u64,
    pub ring: Arc<SharedRing>,
    pub playback_frame: Arc<AtomicU64>,
    pub origin_frame: u64,
    pub delay_secs: u8,
}

impl SyncedAudioFeed {
    pub(crate) fn playback_ms(&self) -> u64 {
        frames_to_ms(self.playback_frame.load(Ordering::Acquire))
    }

    pub(crate) fn origin_ms(&self) -> u64 {
        frames_to_ms(self.origin_frame)
    }

    pub(crate) fn oldest_ms(&self) -> u64 {
        frames_to_ms(self.ring.oldest_frame())
    }
}

/// Owns the single FFmpeg ingest process and its stdout/stderr threads.
pub(crate) struct TimeshiftIngest {
    ring: Arc<SharedRing>,
    stop: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<String>>,
    started_at: Instant,
}

impl TimeshiftIngest {
    pub(crate) fn start(
        config: &Config,
        url: &str,
        stationuuid: &str,
        tuning: TimeshiftTuning,
    ) -> Result<Self> {
        let asiafm_patch = crate::player::asiafm::enabled(&config.settings, stationuuid, url);
        let ring = SharedRing::new(tuning.ring_capacity_frames());
        let stop = Arc::new(AtomicBool::new(false));
        let mut command = Command::new(&config.settings.ffmpeg);
        command.args([
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "verbose",
            "-rw_timeout",
            &(config.settings.request_timeout_secs * 1_000_000).to_string(),
            "-user_agent",
            USER_AGENT,
        ]);
        if tuning.pace_readrate {
            command.args(["-readrate", "1"]);
        }
        command
            .args([
                "-i",
                url,
                "-map",
                "0:a:0",
                "-vn",
                "-ac",
                "2",
                "-ar",
                &PLAYBACK_RATE.to_string(),
                "-f",
                PLAYBACK_FORMAT,
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::process::spawn_owned(command)?;
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        let stderr_ring = ring.clone();
        let stderr_stop = stop.clone();
        let stderr_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut diag = Vec::new();
            let mut line = Vec::new();
            while !stderr_stop.load(Ordering::Relaxed) {
                line.clear();
                match reader.by_ref().take(16384).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Some(title) = parse_ffmpeg_icy_title(&line, asiafm_patch) {
                            stderr_ring.push_title(title);
                        } else if !line.starts_with(b"[") || line.windows(6).any(|w| w == b"Error ")
                        {
                            diag.extend_from_slice(&line);
                            if diag.len() > MAX_STDERR_DIAGNOSTICS {
                                let excess = diag.len() - MAX_STDERR_DIAGNOSTICS;
                                diag.drain(..excess);
                            }
                        }
                    }
                }
            }
            crate::clean_text(&crate::redact::urls(&String::from_utf8_lossy(&diag)))
        });

        let stdout_ring = ring.clone();
        let stdout_stop = stop.clone();
        let stdout_thread = thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let mut carry = [0u8; BYTES_PER_FRAME];
            let mut carry_len = 0usize;
            while !stdout_stop.load(Ordering::Relaxed) {
                match stdout.read(&mut buf) {
                    Ok(0) => {
                        stdout_ring.finish(None);
                        break;
                    }
                    Ok(n) => {
                        if carry_len == 0 {
                            let aligned = n - (n % BYTES_PER_FRAME);
                            if aligned > 0 {
                                stdout_ring.push_pcm(&buf[..aligned]);
                            }
                            carry_len = n - aligned;
                            if carry_len > 0 {
                                carry[..carry_len].copy_from_slice(&buf[aligned..n]);
                            }
                        } else {
                            let mut combined = Vec::with_capacity(carry_len + n);
                            combined.extend_from_slice(&carry[..carry_len]);
                            combined.extend_from_slice(&buf[..n]);
                            let aligned = combined.len() - (combined.len() % BYTES_PER_FRAME);
                            if aligned > 0 {
                                stdout_ring.push_pcm(&combined[..aligned]);
                            }
                            carry_len = combined.len() - aligned;
                            if carry_len > 0 {
                                carry[..carry_len].copy_from_slice(&combined[aligned..]);
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        stdout_ring.finish(Some(err.to_string()));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            ring,
            stop,
            child: Mutex::new(Some(child)),
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            started_at: Instant::now(),
        })
    }

    pub(crate) fn ring(&self) -> Arc<SharedRing> {
        self.ring.clone()
    }

    pub(crate) fn started_at(&self) -> Instant {
        self.started_at
    }

    pub(crate) fn snapshot(&self) -> RingSnapshot {
        self.ring.snapshot()
    }

    pub(crate) fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.ring.cancel();
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }
}

impl Drop for TimeshiftIngest {
    fn drop(&mut self) {
        self.cancel();
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Feeds 48 kHz stereo `s16le` PCM from `SharedRing` into `mpv`'s stdin.
pub(crate) struct PlaybackFeeder {
    ring: Arc<SharedRing>,
    paused: Arc<AtomicBool>,
    cursor: Arc<AtomicU64>,
    overflowed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PlaybackFeeder {
    pub(crate) fn start(
        ring: Arc<SharedRing>,
        origin_frame: u64,
        mut stdin: ChildStdin,
        initial_paused: bool,
    ) -> Self {
        let paused = Arc::new(AtomicBool::new(initial_paused));
        let cursor = Arc::new(AtomicU64::new(origin_frame));
        let overflowed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let ring_t = ring.clone();
        let paused_t = paused.clone();
        let cursor_t = cursor.clone();
        let overflowed_t = overflowed.clone();
        let stop_t = stop.clone();

        let thread = thread::spawn(move || {
            let mut buf = vec![0u8; PLAYBACK_CHUNK_FRAMES * BYTES_PER_FRAME];
            while !stop_t.load(Ordering::Relaxed) {
                if paused_t.load(Ordering::Acquire) {
                    if ring_t.oldest_frame() > cursor_t.load(Ordering::Acquire) {
                        overflowed_t.store(true, Ordering::Release);
                    }
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                let pos = cursor_t.load(Ordering::Acquire);
                match ring_t.read_frames(
                    pos,
                    &mut buf,
                    PLAYBACK_CHUNK_FRAMES,
                    Duration::from_millis(40),
                    &stop_t,
                ) {
                    ReadResult::Data(0) | ReadResult::Timeout => {}
                    ReadResult::Data(frames) => {
                        let bytes = frames * BYTES_PER_FRAME;
                        if stdin.write_all(&buf[..bytes]).is_err() {
                            break;
                        }
                        cursor_t.store(pos.saturating_add(frames as u64), Ordering::Release);
                    }
                    ReadResult::Overflow { .. } => {
                        overflowed_t.store(true, Ordering::Release);
                        break;
                    }
                    ReadResult::Eof | ReadResult::Cancelled => break,
                }
            }
            drop(stdin);
        });

        Self {
            ring,
            paused,
            cursor,
            overflowed,
            stop,
            thread: Some(thread),
        }
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        self.ring.notify();
    }

    pub(crate) fn is_overflowed(&self) -> bool {
        self.overflowed.load(Ordering::Acquire)
            || self.ring.oldest_frame() > self.cursor.load(Ordering::Acquire)
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.ring.notify();
    }
}

impl Drop for PlaybackFeeder {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Server;

    #[test]
    fn ring_buffer_wraps_and_detects_overflow_without_blocking_writer() {
        let ring = SharedRing::new(10);
        let stop = AtomicBool::new(false);
        // Write 8 frames with distinct stereo values.
        let mut first = Vec::new();
        for i in 0_i16..8 {
            first.extend_from_slice(&i.to_le_bytes());
            first.extend_from_slice(&(-i).to_le_bytes());
        }
        ring.push_pcm(&first);
        assert_eq!(ring.written_frames(), 8);
        assert_eq!(ring.oldest_frame(), 0);

        // Reader A reads 4 frames; Reader B does not read at all (simulating stalled ASR).
        let mut out = vec![0u8; 4 * BYTES_PER_FRAME];
        assert_eq!(
            ring.read_frames(0, &mut out, 4, Duration::from_millis(10), &stop),
            ReadResult::Data(4)
        );
        for i in 0_i16..4 {
            let l = i16::from_le_bytes([out[i as usize * 4], out[i as usize * 4 + 1]]);
            let r = i16::from_le_bytes([out[i as usize * 4 + 2], out[i as usize * 4 + 3]]);
            assert_eq!((l, r), (i, -i));
        }

        // Write 6 more frames -> total 14, oldest = 4 (wraps around capacity 10).
        let mut second = Vec::new();
        for i in 8_i16..14 {
            second.extend_from_slice(&i.to_le_bytes());
            second.extend_from_slice(&(-i).to_le_bytes());
        }
        ring.push_pcm(&second);
        assert_eq!(ring.written_frames(), 14);
        assert_eq!(ring.oldest_frame(), 4);

        // Stalled Reader B at cursor 0 sees Overflow without ever blocking writer.
        assert_eq!(
            ring.read_frames(0, &mut out, 4, Duration::from_millis(10), &stop),
            ReadResult::Overflow {
                oldest_frame: 4,
                written_frames: 14,
            }
        );

        // Active Reader A at cursor 4 reads seamlessly across the circular wrap boundary.
        let mut wrap_out = vec![0u8; 10 * BYTES_PER_FRAME];
        assert_eq!(
            ring.read_frames(4, &mut wrap_out, 10, Duration::from_millis(10), &stop),
            ReadResult::Data(10)
        );
        for (idx, expected) in (4_i16..14).enumerate() {
            let l = i16::from_le_bytes([wrap_out[idx * 4], wrap_out[idx * 4 + 1]]);
            let r = i16::from_le_bytes([wrap_out[idx * 4 + 2], wrap_out[idx * 4 + 3]]);
            assert_eq!((l, r), (expected, -expected));
        }
    }

    #[test]
    fn downsampler_preserves_exact_3_to_1_alignment_dc_gain_and_stopband() {
        let mut ds = Downsampler::new();
        // 300 stereo frames at constant 0.5 amplitude -> 100 mono 16kHz samples.
        let val = 16384_i16;
        let mut pcm = Vec::with_capacity(300 * BYTES_PER_FRAME);
        for _ in 0..300 {
            pcm.extend_from_slice(&val.to_le_bytes());
            pcm.extend_from_slice(&val.to_le_bytes());
        }
        let mut out = Vec::new();
        ds.process_stereo_s16le(&pcm, &mut out);
        assert_eq!(out.len(), 100);
        // After FIR settle (first ~5 output samples), DC value is ~0.5.
        for &s in &out[10..] {
            assert!((s - 0.5).abs() < 0.01, "unexpected DC sample {s}");
        }

        // Nyquist alternating tone at 24 kHz (+1, -1, +1, -1) is strongly attenuated.
        ds.reset();
        let mut nyq = Vec::with_capacity(300 * BYTES_PER_FRAME);
        for i in 0..300 {
            let v: i16 = if i % 2 == 0 { 20000 } else { -20000 };
            nyq.extend_from_slice(&v.to_le_bytes());
            nyq.extend_from_slice(&v.to_le_bytes());
        }
        ds.process_stereo_s16le(&nyq, &mut out);
        assert_eq!(out.len(), 100);
        for &s in &out[10..] {
            assert!(s.abs() < 0.05, "Nyquist tone leaked: {s}");
        }
    }

    #[test]
    fn ffmpeg_icy_parser_cleans_gbk_and_asiafm_and_delays_titles_by_frame() {
        let gbk = encoding_rs::GB18030
            .encode("张国荣 (AsiaFM亚洲粤语台)")
            .0
            .into_owned();
        let mut line = b"[http @ 0x1234] Metadata update for StreamTitle: ".to_vec();
        line.extend_from_slice(&gbk);
        line.extend_from_slice(b"\r\n");

        assert_eq!(
            parse_ffmpeg_icy_title(&line, false).as_deref(),
            Some("张国荣 (AsiaFM亚洲粤语台)")
        );
        assert_eq!(
            parse_ffmpeg_icy_title(&line, true).as_deref(),
            Some("张国荣")
        );
        assert_eq!(
            parse_ffmpeg_icy_title(b"[http @ 0x1] Metadata update for StreamTitle: \n", false)
                .as_deref(),
            Some("")
        );
        assert_eq!(
            parse_ffmpeg_icy_title(b"[mp3 @ 0x1] Skipping junk\n", false),
            None
        );

        let ring = SharedRing::new(1000);
        assert_eq!(ring.title_at_frame(0), None);
        ring.push_pcm(&vec![0u8; 100 * BYTES_PER_FRAME]);
        ring.push_title("Song A".into());
        ring.push_pcm(&vec![0u8; 200 * BYTES_PER_FRAME]);
        ring.push_title("Song B".into());

        // Never show a title before its ingest frame.
        assert_eq!(ring.title_at_frame(99), None);
        assert_eq!(ring.title_at_frame(100).as_deref(), Some("Song A"));
        assert_eq!(ring.title_at_frame(299).as_deref(), Some("Song A"));
        assert_eq!(ring.title_at_frame(300).as_deref(), Some("Song B"));
    }

    #[test]
    fn single_ffmpeg_icy_ingest_captures_delayed_titles_and_ignores_stalled_asr() {
        let mp3 = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "64k",
                "-f",
                "mp3",
                "pipe:1",
            ])
            .output()
            .expect("ffmpeg must be available for offline fixture");
        assert!(mp3.status.success());
        let mp3 = Arc::new(mp3.stdout);
        let hits = Arc::new(AtomicU64::new(0));
        let hits_s = hits.clone();
        let mp3_s = mp3.clone();
        let server = Server::new(move |_req, stream| {
            hits_s.fetch_add(1, Ordering::Relaxed);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nicy-metaint: 1024\r\nConnection: close\r\n\r\n",
            );
            for (idx, chunk) in mp3_s.chunks(1024).enumerate() {
                if chunk.len() < 1024 {
                    break;
                }
                if stream.write_all(chunk).is_err() {
                    break;
                }
                let meta: &[u8] = match idx {
                    0 => b"StreamTitle='Track One';",
                    12 => b"StreamTitle='Track Two';",
                    _ => b"",
                };
                if meta.is_empty() {
                    if stream.write_all(&[0]).is_err() {
                        break;
                    }
                } else {
                    let blocks = meta.len().div_ceil(16);
                    let mut packet = vec![0u8; 1 + blocks * 16];
                    packet[0] = blocks as u8;
                    packet[1..1 + meta.len()].copy_from_slice(meta);
                    if stream.write_all(&packet).is_err() {
                        break;
                    }
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let tuning = TimeshiftTuning {
            delay_frames: secs_to_frames(1),
            pause_buffer_frames: secs_to_frames(5),
            pace_readrate: false,
        };
        let ingest = TimeshiftIngest::start(&config, &server.url, "", tuning).unwrap();
        let ring = ingest.ring();

        // Wait for ingest to finish decoding all ~3s of audio while NO ASR reader touches the ring.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if ring.snapshot().eof {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let snap = ring.snapshot();
        assert!(snap.eof, "ingest should reach EOF even with zero ASR reads");
        assert!(
            snap.written_frames >= secs_to_frames(2),
            "expected >= 2s of 48kHz PCM, got {}",
            snap.written_frames
        );
        assert_eq!(
            hits.load(Ordering::Relaxed),
            1,
            "must open single remote connection"
        );
        assert_eq!(ring.title_at_frame(0).as_deref(), Some("Track One"));
        assert_eq!(
            ring.title_at_frame(snap.written_frames).as_deref(),
            Some("Track Two")
        );
    }

    #[test]
    fn icy_probe_multi_title_collapse_at_frame_zero_degrades_instead_of_premature_title() {
        let ring = SharedRing::new(1000);
        // Simulate 5 distinct ICY titles arriving during FFmpeg probe before any PCM.
        for i in 1..=5 {
            ring.push_title(format!("Probe Title {i}"));
        }
        // Frame 0 degrades to empty (station name) rather than prematurely showing Title 5.
        assert_eq!(ring.title_at_frame(0).as_deref(), Some(""));
        // Once PCM flows, later real-time title updates work normally at their ingest frame.
        ring.push_pcm(&vec![0u8; 500 * BYTES_PER_FRAME]);
        ring.push_title("Live Track 6".into());
        assert_eq!(ring.title_at_frame(499).as_deref(), Some(""));
        assert_eq!(ring.title_at_frame(500).as_deref(), Some("Live Track 6"));
    }
}
