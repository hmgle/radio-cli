# Recording guide

**English** | [简体中文](recording.zh-CN.md) · [Agent Skills guide](agent-skills.md)

radio-cli records the selected audio stream with FFmpeg using stream copy. It does
not re-encode, transcode, or intentionally alter audio quality. Recording works
from the TUI or as a standalone CLI command.

## Starting and stopping

```sh
radio record <UUID>
radio record <UUID> --duration 30m --output-dir ./recordings
radio record <UUID> --until 2026-12-18T10:00:00+08:00 --id <RECORDING_UUID>
```

The standalone command runs until `Ctrl-C`, the requested duration, or the
`--until` RFC 3339 stop deadline (`--until` conflicts with `--duration`). It does
not acquire the playback `media.lock`, so multiple standalone recordings can run
concurrently alongside an open TUI in the same `data_dir`. Optional `--id <UUID>`
lets external schedulers correlate a recording with `recordings info <ID>` even
if the recording process is killed abruptly; duplicate IDs are rejected. Progress
and the output path are written to stderr. In the TUI, press `r` to start or stop
recording the currently playing station. Playback must have reached the playing
or paused state first; wait for a connecting stream to start. Direct temporary
URLs cannot be recorded until saved as a custom station.

`--duration` accepts plain seconds and values with `s`, `m`, or `h`, from 1
second to 365 days, and stops FFmpeg after that much media duration. `--until`
stops recording proactively at the specified absolute RFC 3339 wall-clock
deadline even if the stream buffers or delivers audio slowly. Neither option
guarantees that a source will stay online until the deadline, and cut points
follow audio packet boundaries rather than exact song or program boundaries.

Pausing playback does not pause recording. Switching stations in the TUI ends the
current recording; press `r` again to record the new station.

## Formats

radio-cli probes the actual audio track with ffprobe before starting FFmpeg. It
does not blindly trust the catalog's codec field.

| Probed codec | Container / extension |
| --- | --- |
| MP3 | MP3 / `.mp3` |
| AAC, including common HLS AAC | ADTS AAC / `.aac` |
| Vorbis | Ogg Vorbis / `.ogg` |
| Opus | Ogg Opus / `.opus` |

An unsupported codec fails before a recording is started. Recording remains a
stream copy even when `normalize_loudness` is enabled; that setting affects
playback only.

## Files and naming

Every recording is written first to a unique `.part` file in the target
directory. When the recording ends normally, radio-cli verifies the audio track,
publishes the final file, and writes a JSON sidecar. Final files never overwrite
an existing file.

The default directory is `recordings/` under the data directory. Override it with
`recording_dir` or `--output-dir`. Relative paths are resolved from the working
directory at startup.

The filename includes the station name and, when recording started from an active
playback session, the track title known at that moment. Later track changes never
rename the file. Unknown titles use the station-only naming form. Unsafe filename
characters are removed, whitespace between track words becomes underscores, and
components are bounded by both character and byte length.

Each completed or failed recording has a sidecar next to its media file. It
contains the station, the address that radio-cli requested, timestamps, codec,
media duration, completion state, reconnect count, and error diagnostics when
available. A source-side redirect may hide the final CDN address.

## Status and recovery

The recording database tracks states such as `recording`, `complete`,
`interrupted`, `failed`, and `finalizing`. Use the following commands to inspect
and manage them:

```sh
radio recordings list
radio recordings info <ID>
radio recordings transcript <ID> --from 00:00 --to 05:00 --transcribe
radio recordings transcript <ID> --translation bilingual --translate --format srt
radio recordings play <ID>
radio recordings remove <ID>
radio recordings remove <ID> --index-only
radio recordings open
```

`recordings info` prints the recording's full JSON metadata (`started_at`,
`stopped_at`, `media_duration_ms`, `reconnects`, `status`, and requested
duration/deadline when set). `recordings transcript` reads cached captions
(lock-free snapshots of complete or partial checkpoints) or, with
`--transcribe`, runs windowed decoupled offline ASR on a stopped, decodable
recording (`complete` or recovered `interrupted`) without blocking TUI
playback. `--from`/`--to` bound the `[from, to)` media time window aligned outward to
15-second windows (with 1-second leading/trailing decode context; omitting
`--to` runs to EOF, omitting `--from` starts at `0`, omitting both transcribes
the full recording); completed windows are cached incrementally under `data_dir`
(bound to the on-disk audio file stamp so replacing the file invalidates stale
caches), confirmed past-EOF requests return `status: "uncovered"` without
launching ASR or creating fake coverage, and complete coverage promotes to a
full cache once every window up to EOF is covered, while active or
recovery-pending recordings are rejected with `recording_in_use`.
Pass `--translation off|bilingual|translated` and optional
`--translation-direction auto|en-zh|zh-en` to read cached translations (default
`off`); add `--translate` to translate missing cues on the requested page only
(taking a shared `RecordingLock`, validating the on-disk audio stamp, and
rejecting active, `finalizing`, or `recovery_pending` recordings with
`recording_in_use`).
`recordings remove` deletes the indexed media file and sidecar unless
`--index-only` is used, and clears any derived recording transcript cache
(complete, partial, and cached translation rows in `translation/cache.sqlite3`)
under `data_dir` in both modes (returning `recording_in_use` if the recording
is active, playing, transcribing, translating, or awaiting recovery). `recordings open` opens the configured recording directory
in the platform file manager.

An interrupted or failed recording keeps its `.part` file and diagnostic state.
`radio recordings recover` (and TUI startup recovery) skips recordings whose
per-recording active lock is held, and retries publication of orphaned
recordings left in a pending finalization state. It does not turn an interrupted
live capture into a complete recording.

On macOS, publication requires a filesystem that supports hard links. If
publication is interrupted, keep the files in place and run
`radio recordings recover` before trying manual cleanup.

To recover a `.part` file manually, copy it to a new filename first, then remux
or stream-copy it with FFmpeg according to the original codec. Do not overwrite
the only copy of the partial file.

## Reconnects and incomplete captures

Truncated HTTP/ICY connections use FFmpeg's reconnect support with an exponential
delay capped at 2 seconds, and HLS segment re-fetch failures count as reconnects.
A reconnect can leave a gap in live audio.
A completed recording retains the reconnect count and displays a warning because
the media may contain gaps.

If retries are exhausted, radio-cli retains the partial file and failure
diagnostics. A live source that ends early is not treated as a complete
recording, and a finite source is never replayed in a loop to fill the requested
duration.

Listening and recording use at most two concurrent upstream audio connections.
The codec-probing connection is closed before the recording connection starts.
One HLS media task may request multiple segments. Track-artwork ICY probes share
this audio-connection budget and yield before recording starts. Artwork image
downloads and catalog HTTP requests are outside the budget.

## Disk space

Before recording, radio-cli checks the destination filesystem (including any
custom `--output-dir`). It prefers the probed audio bitrate, then the container
bitrate, then the catalog bitrate to estimate the required size, adds the
configured `recording_min_free_mb` reserve, and enforces at least the runtime
stop threshold (`recording_min_free_mb` plus the bounded check/finalization
headroom). This covers the initial 2-second window before the first periodic
check and prevents indefinite, unknown-bitrate, or very short recordings from
starting already below the runtime threshold. If duration or bitrate is
unknown, the total recording size is still reported as unknown.

While FFmpeg is running, radio-cli continues to monitor free space on the actual
recording destination filesystem every 2 seconds. `recording_min_free_mb` serves
as the runtime reserve floor, plus a small bounded headroom buffer covering
audio written between checks, graceful FFmpeg shutdown, and metadata/sidecar
writes. If free space drops below that threshold—or if free-space checks fail
three times in a row—radio-cli stops FFmpeg through its normal bounded graceful
finalization path, marks the recording `interrupted`, preserves the `.part`
audio file and recovery metadata, and reports the stop reason consistently in
both CLI and TUI. If finalization cannot write the sidecar (for example on
`ENOSPC`), the recording stays marked `recovery_pending` so `radio recordings
recover` can finish recovery after space is freed.

Runtime overhead is limited to one filesystem free-space query every 2 seconds
per active recording. Runtime monitoring reduces the risk of exhausting the
filesystem, but it is still a guard rather than a reservation: another process
or concurrent recording can consume the remaining space between checks or during
finalization. See the [configuration reference](configuration.md#recording-settings)
for the related settings.

## Privacy and compliance

Recordings stay on the local machine. Check the station's terms and the rules
that apply to recording broadcasts in your jurisdiction before redistributing a
recording.
