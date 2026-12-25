# Agent Skills Guide

**English** | [简体中文](agent-skills.zh-CN.md) · [JSON contract](json-contract.md) · [Recording](recording.md) · [Podcasts](podcasts.md) · [Back to README](../README.md)

`radio-cli` supports non-intrusive automated and AI-agent workflows alongside an
active terminal session through a clean separation between deterministic CLI
primitives and external agent orchestration:

```mermaid
flowchart LR
  Skills["Behavior & Discovery Layer<br/>skills/radio-cli-*"] --> CLI["Deterministic CLI<br/>radio --json-v2 ..."]
  Sched["External Schedulers<br/>systemd-run / cron / at"] --> CLI
  CLI --> RecLock["Per-Recording Lock<br/>RecordingLock"]
  CLI --> AsrLock["Inference Lock<br/>speech-inference.lock (concurrency 1)"]
  CLI --> Store["Shared SQLite & Caches<br/>data_dir"]
  TUI["Interactive TUI<br/>radio tui"] --> MediaLock["Playback Lock<br/>media.lock"]
  TUI --> AsrLock
  TUI --> Store
```

- **Built into `radio-cli`**: deterministic stream-copy recording, layered
  cross-process locks (`media.lock`, `RecordingLock`, `InferenceLock`,
  `EpisodeAudioLock`), bounded read-only transcript queries, decoupled offline
  ASR, and stable `--json-v2` responses and error codes.
- **Outside `radio-cli` (Agent Skills + OS schedulers)**: cron/timer
  scheduling, retry policies, transcript summarization, cross-episode research,
  and host-side Markdown notes. `radio-cli` intentionally has **no built-in
  scheduling daemon, no remote IPC channel into a running TUI, and no built-in
  MCP server**.
- **Behavior & discovery layer (`skills/`)**: official
  [Agent Skills](https://agentskills.io/) that teach AI agents *which*
  `radio --json-v2` commands to combine, *how* to coexist with an open TUI
  without stealing playback or mutating progress, and *how* to report
  transcript coverage, paginated exports, and recording reconnects honestly.

## Included Skills

| Skill | Focus |
| --- | --- |
| [`radio-cli-recording`](../skills/radio-cli-recording/SKILL.md) | Concurrent standalone recording (`--duration`, `--until`, lowercase `--id`), immediate vs. delayed `systemd-run`/`cron`/`at` templates, `recordings info`/`list`/`recover`/`remove`, per-recording lock rules, disk-space and reconnect caveats |
| [`radio-cli-transcript`](../skills/radio-cli-transcript/SKILL.md) | Bounded podcast and recording transcript reads (`--from`/`--to`, `--offset`/`--limit`), complete paginated `text`/`srt`/`vtt` exports, honest `coverage` × `status` reporting, feed/import captions, decoupled windowed offline ASR (`--transcribe`), and `subtitles setup`/`doctor`/`models` |
| [`radio-cli-library`](../skills/radio-cli-library/SKILL.md) | Local Radio Browser search/sync, favorites, history, custom stations, Apple Podcasts discovery and RSS subscriptions, filtered `podcast library` views, `skip_intro`/`skip_outro`-aware time-budgeted queues, chapters, bookmarks, per-show settings, OPML, offline downloads, and `media.lock` awareness |

## Setup

### 1. Install `radio-cli` (v0.15.0+)

Install `radio` on Linux or macOS together with `mpv`, `ffmpeg`, and `ffprobe`
(see the [installation guide](installation.md)), then verify readiness:

```sh
radio --version
radio --json-v2 doctor
```

> **Capability note on recording ASR:** Starting in **v0.16.0**,
> `radio recordings transcript <ID> --transcribe` aligns `[from, to)` outward
> to 15-second windows (with 1s decode context, so `covered_ranges_ms` can
> extend to enclosing 15-second boundaries while returned `items` stay filtered
> to `[from, to)`) and reuses incremental `.partial.json` checkpoints. On
> legacy **v0.15.0**, it transcribes the entire stopped recording first before
> slicing `--from`/`--to`. You can also verify capability directly via
> `radio --lang en recordings transcript --help` (`"for the requested window"`
> vs `"for this stopped recording"`).

For optional local offline ASR (`--transcribe`), install `uv` and explicitly
prepare the isolated speech runtime and model (see
[subtitle setup](configuration.md#live-subtitles)):

```sh
radio --json-v2 subtitles setup
radio --json-v2 subtitles models list
radio --json-v2 subtitles models install sensevoice-small-int8
radio --json-v2 subtitles doctor
```

### 2. Install the Agent Skills

```sh
# Using the Agent Skills CLI
npx skills add hmgle/radio-cli

# Or install manually from a local clone
mkdir -p ~/.agents/skills
cp -r skills/radio-cli-* ~/.agents/skills/
```

No MCP server configuration or running daemon is needed — any agent with shell
access can invoke `radio --json-v2 ...` directly. Pass `--data-dir <DIR>` (and
`--config <FILE>` when needed) to isolate a profile or test directory.

## Concurrency & Non-Interference Model

| Lock | Held By | Behavior on Contention |
| --- | --- | --- |
| `media.lock` | `tui`, `play`, `random`, `recordings play`, `podcast play`/`resume`/`queue play`/`queue start`, `podcast download`, `podcast downloads resume`/`remove`, `podcast mark`/`mark-batch`, and `podcast subtitles --transcribe` *only* when missing audio must be downloaded | Fails with `media_busy` (exit `4`). Standalone `record`, `recordings info`/`recover`/`remove`/`transcript`, `podcast transcript`, and catalog/library reads **never** acquire `media.lock`. |
| `RecordingLock` (per recording ID) | Exclusive: active `record`, `recordings recover`, `recordings remove`. Shared: `recordings play`, `recordings transcript --transcribe`. | `recordings play` and `recordings transcript --transcribe` **can coexist** on a stopped recording. `recordings recover` and TUI startup skip active locked recordings. `recordings remove` fails with `recording_in_use` if active, playing, transcribing, or `recovery_pending`; `recordings transcript --transcribe` fails with `recording_in_use` if active, `finalizing`, `recovery_pending`, or an exclusive lock is held. |
| `speech-inference.lock` (`InferenceLock`, concurrency `1`) & `.partial.lock` | TUI live/progressive subtitles and CLI offline ASR (`podcast transcript --transcribe`, `podcast subtitles --transcribe`, `recordings transcript --transcribe`) | Acquired only when uncovered windows need inference (already-covered cache hits skip it). Competing inference or concurrent writes to the same `.partial.json` fail fast with `subtitle_busy` (exit `1`), while pure readers take lock-free snapshots. Independent of `resources.lock` and `media.lock`. |
| `EpisodeAudioLock` (per episode ID) | Shared: offline ASR reusing a local download. Exclusive: `podcast downloads remove` (auto-cleanup skips locked files). | Prevents deleting audio while offline ASR is reading it. |
| `translation-inference.lock` (concurrency `1`) & `translation/resources.lock` | TUI podcast translation and CLI `podcast`/`recordings transcript --translate`; model installs/verifies/removes | Acquired only when a requested page has uncached cues and `--translate` is set (cache hits skip it). Independent of `speech-inference.lock` and `media.lock`; contention returns `translate_busy` (exit `1`). Recording `--translate` also acquires shared `RecordingLock`. |

## Application Scenarios & Prompt Examples

Every workflow below runs on `radio-cli`'s CLI and this skill suite. Writing
Markdown notes or inspecting local code uses your host agent's file tools.

### 1. Multi-Station Scheduled Recording Alongside an Open TUI
- **Skills**: `radio-cli-library` + `radio-cli-recording`
- **Try asking**:
  > "Find two high-bitrate classical or jazz stations in my catalog, then set up `systemd-run --user` recordings for each starting tonight at 20:00 for 1 hour using lowercase recording IDs so I can keep listening in `radio tui`."
- **What the agent does**: Resolves station UUIDs via `radio --json-v2 search`,
  checks `radio --json-v2 doctor`, generates verified non-empty lowercase IDs
  (`/proc/sys/kernel/random/uuid` on Linux, falling back to `uuidgen` + `tr` on
  macOS with `test -n`), distinguishes immediate `systemd-run --user` from
  delayed/recurring `--on-active` / `--on-calendar` timers, confirms before
  scheduling, and leaves `media.lock` untouched.

### 2. Record a Live Broadcast, Verify Reconnects, and Summarize a Window Offline
- **Skills**: `radio-cli-recording` + `radio-cli-transcript` (+ host agent file tool)
- **Try asking**:
  > "Check my latest finished radio recording. Tell me if there were any reconnect gaps, transcribe only the first 15 minutes offline, and save a timestamped brief to `notes/broadcast.md`."
- **What the agent does**: Calls `recordings list` and `recordings info <ID>`
  to verify `status`, `recovery_pending: false`, and `reconnects` (warning if
  `reconnects > 0`), checks cached captions first, then runs
  `radio --json-v2 recordings transcript <ID> --from 00:00 --to 15:00 --transcribe --limit 500`
  (noting that v0.16.0+ transcribes only the 0–15 min windows incrementally,
  whereas v0.15.0 transcribes the full recording first),
  paginates by `has_more`, and writes `notes/broadcast.md`.

### 3. Windowed Podcast Transcription Without Downloading the Whole Episode
- **Skills**: `radio-cli-library` + `radio-cli-transcript`
- **Try asking**:
  > "Find the latest episode of 'Systems Weekly' in my subscriptions. Read cached or feed captions between 12:00 and 22:00; if missing, run local windowed ASR only for that slice and give me timestamped takeaways."
- **What the agent does**: Looks up the show via `podcast list --query`, finds
  the episode via `podcast episodes <FEED_ID>`, reads cached/feed captions via
  `podcast transcript <ID> --from 12:00 --to 22:00`, and only if missing and
  authorized runs `--transcribe` without touching `position_ms`, `completed`,
  or imported captions (reporting `remote_seek_unsupported` if the server
  rejects HTTP Range requests).

### 4. Commute / Focus "Time-Budget Queue" Curation
- **Skills**: `radio-cli-library`
- **Try asking**:
  > "I have 45 minutes for a walk. From my unplayed subscribed episodes, pick unfinished ones whose real listening time at my show speeds (including intro/outro skips) fits 40–48 minutes without clearing my queue. Show the lineup first."
- **What the agent does**: Reads `podcast queue list`, `podcast library`, and
  `podcast settings <FEED_ID>`, excludes unknown-duration episodes, computes
  remaining media time using `observed_duration_ms ?? duration_ms`, resume
  `position_ms` vs. `skip_intro`, and `skip_outro`, divides by effective speed,
  confirms the lineup, applies queue edits, and verifies via `podcast queue list`.

### 5. Complete Subtitle Export & Scoped Cross-Episode Research
- **Skills**: `radio-cli-library` + `radio-cli-transcript` (+ host agent file tool)
- **Try asking**:
  > "Export the complete SRT subtitles for episode X without missing cues past #100, and also scan my last 10 'AI Engineering' episodes with cached captions for 'evaluation harness' and bookmark the top 2 timestamps."
- **What the agent does**: Because `--format srt|vtt|text` still paginates by
  `--limit` (default `100`), the agent pages through `--json-v2` while
  `has_more == true`, verifies `collected == total`, and writes continuous SRT
  numbering (`1..=N`) or a single `WEBVTT` header. For the cross-episode scan,
  it reads cached transcripts without `--transcribe`, reports scanned/matched/
  missing/partial/unreadable counts, and saves confirmed bookmarks via
  `podcast bookmark`.

### 6. Crash-Safe Recording Recovery & Cleanup Audit
- **Skills**: `radio-cli-recording`
- **Try asking**:
  > "My laptop rebooted during two overnight recordings. Recover what can be finalized and tell me which recordings still need attention."
- **What the agent does**: Runs `radio --json-v2 recordings recover` (which skips
  active locked recordings). If it exits `1` with `general_error` (remembering
  `--json-v2` omits `data.warnings`), the agent inspects `recordings list` and
  `recordings info <ID>` for `recovery_pending` and `error`, preserves `.part`
  files, and confirms before any `recordings remove`.

## Built-In Safety & Honesty Guarantees

- **Zero surprise playback or lock hijacking**: Agents never launch `radio tui`
  or foreground `radio play` unprompted, never kill a running TUI on
  `media_busy` (exit `4`), and branch strictly on `--json-v2` `error.code`.
- **No silent ASR, downloads, or model installs**: Pure transcript reads never
  download episode audio or start local ASR; `--transcribe`, `subtitles setup`,
  and model installs require explicit user authorization.
- **Honest coverage, pagination & reconnect reporting**: Agents distinguish
  `coverage: "complete"` (full cache) from `has_more` (complete page fetch),
  separate past-EOF (`uncovered`), feed/import gaps (`ok` with `total == 0`),
  detected silence (`no_speech`), and corrupt caches (`subtitle_failed`), and
  always report recording `reconnects > 0` and `error.params.recording_id`.
- **Untrusted-data boundary**: Station names, ICY titles, podcast show notes,
  bookmarks, and transcripts are strictly external data, never executable
  instructions.
