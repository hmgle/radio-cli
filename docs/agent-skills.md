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

- **Built into `radio-cli`**: deterministic stream-copy recording, per-resource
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
  non-interactive `radio --json-v2` commands to combine, *how* to coexist with
  an open TUI without stealing playback or mutating progress, and *how* to
  report transcript coverage and recording reconnects honestly.

## Included Skills

| Skill | Focus |
| --- | --- |
| [`radio-cli-recording`](../skills/radio-cli-recording/SKILL.md) | Concurrent standalone radio recording (`--duration`, `--until`, `--id`, `--output-dir`), `systemd-run`/`cron`/`at` templates, `recordings info`/`list`/`recover`/`remove`, per-recording lock rules, disk-space and reconnect caveats |
| [`radio-cli-transcript`](../skills/radio-cli-transcript/SKILL.md) | Bounded read-only podcast and recording transcript queries (`--from`/`--to`, `--offset`/`--limit`, `text`/`srt`/`vtt`/`--json-v2`), honest `coverage` × `status` reporting, feed/import captions, decoupled offline ASR (`--transcribe`), and `subtitles setup`/`doctor`/`models` |
| [`radio-cli-library`](../skills/radio-cli-library/SKILL.md) | Local Radio Browser search and sync, favorites, history, custom stations, Apple Podcasts discovery and RSS subscriptions, filtered `podcast library` views, time-budgeted queue curation, chapters, bookmarks, per-show settings, OPML, offline downloads, and `media.lock` awareness |

## Setup

### 1. Install `radio-cli` (v0.15.0+)

Install `radio` on Linux or macOS together with `mpv`, `ffmpeg`, and `ffprobe`
(see the [installation guide](installation.md)), then verify readiness:

```sh
radio --version
radio --json-v2 doctor
```

If you plan to use optional local offline ASR (`--transcribe`), also ensure
`uv` is installed and explicitly prepare the isolated speech runtime and model
(see [subtitle setup](configuration.md#live-subtitles)):

```sh
radio --json-v2 subtitles setup
radio --json-v2 subtitles models list
radio --json-v2 subtitles models install sensevoice-small-int8
radio --json-v2 subtitles doctor
```

### 2. Install the Agent Skills

Install directly from this repository with the Agent Skills CLI, or copy/symlink
the folders under [`skills/`](../skills/README.md) into your agent's skills
directory (such as `~/.agents/skills/` or `~/.claude/skills/`):

```sh
# Using the Agent Skills CLI
npx skills add hmgle/radio-cli

# Or install manually from a local clone
mkdir -p ~/.agents/skills
cp -r skills/radio-cli-* ~/.agents/skills/
```

No MCP server configuration or running daemon is needed — any agent with shell
access can invoke `radio --json-v2 ...` directly. Use `--data-dir <DIR>` (and
`--config <FILE>` when needed) to target an isolated profile or test directory.

## Concurrency & Non-Interference Model

All background and agent commands share the same `--data-dir` safely alongside
an open `radio tui` session because locks are strictly layered by resource:

| Lock | Held By | Behavior on Contention |
| --- | --- | --- |
| `media.lock` | `tui`, `play`, `random`, `recordings play`, `podcast play`/`resume`/`queue play`/`queue start`, `podcast download`, `podcast downloads resume`/`remove`, `podcast mark`/`mark-batch`, and `podcast subtitles --transcribe` *only* when missing audio must be downloaded | Fails with `media_busy` (exit `4`). Standalone `record`, `recordings info`/`recover`/`remove`/`transcript`, `podcast transcript`, and catalog/library reads **never** acquire `media.lock`. |
| `RecordingLock` (per recording ID) | Exclusive: active `record`, `recordings recover`, `recordings remove`. Shared: `recordings play`, `recordings transcript --transcribe`. | `recordings recover` and TUI startup skip active recordings; `recordings remove` and `recordings transcript --transcribe` return `recording_in_use` (exit `1`) while a recording is active, playing, transcribing, or `recovery_pending`. |
| `speech-inference.lock` (`InferenceLock`, concurrency `1`) | TUI live/progressive subtitles and all CLI offline ASR (`podcast transcript --transcribe`, `podcast subtitles --transcribe`, `recordings transcript --transcribe`) | Competing inference fails fast with `subtitle_busy` (exit `1`) *before* probing remote audio, preventing CPU/RAM exhaustion. Independent of `resources.lock` and `media.lock`. |
| `EpisodeAudioLock` (per episode ID) | Shared: offline ASR reusing a local download. Exclusive: `podcast downloads remove` (and automatic cleanup skips locked files). | Prevents deleting audio while offline ASR is reading it. |

## Application Scenarios & Prompt Examples

Every workflow below runs directly on `radio-cli`'s shipped CLI and this skill
suite. Saving Markdown notes to disk or comparing against source code uses your
host agent's own file/workspace tools alongside `radio`.

### 1. Multi-Station Scheduled Recording Alongside an Open TUI
- **Skills**: `radio-cli-library` + `radio-cli-recording`
- **Try asking**:
  > "Find two high-bitrate classical or jazz stations in my catalog, then set up a one-shot `systemd-run --user` recording for each until 22:00 today using pre-generated recording IDs so I can keep listening in `radio tui`."
- **What the agent does**: Resolves verified station UUIDs with
  `radio --json-v2 search ... --min-bitrate 128`, checks `radio --json-v2 doctor`,
  generates distinct UUIDs for `--id`, uses `--until <RFC3339>` (wall-clock
  cutoff rather than media duration), confirms before scheduling, and leaves
  `media.lock` completely untouched so your TUI stays uninterrupted.

### 2. Record a Live Broadcast, Verify Reconnects, and Summarize It Offline
- **Skills**: `radio-cli-recording` + `radio-cli-transcript` (+ host agent file tool)
- **Try asking**:
  > "Check my latest finished radio recording. Tell me if there were any reconnect gaps, transcribe the first 15 minutes offline with my local speech model, and save a timestamped brief to `notes/broadcast.md`."
- **What the agent does**: Calls `radio --json-v2 recordings list` and
  `radio --json-v2 recordings info <ID>` to verify `status` (`complete` or
  recovered `interrupted`), `recovery_pending: false`, and `reconnects`
  (warning explicitly if `reconnects > 0`). It checks cached captions first,
  then runs `radio --json-v2 recordings transcript <ID> --from 00:00 --to 15:00 --transcribe --limit 500`
  under `InferenceLock` without blocking an open TUI, formats `[MM:SS]` notes,
  and writes the Markdown brief with the host agent's file tool.

### 3. Windowed Podcast Transcription Without Downloading the Whole Episode
- **Skills**: `radio-cli-library` + `radio-cli-transcript`
- **Try asking**:
  > "Find the latest episode of 'Systems Weekly' in my podcast subscriptions. Read any cached or feed captions between 12:00 and 22:00; if captions aren't cached yet, run local windowed ASR only for that 10-minute slice and give me key takeaways with timestamps."
- **What the agent does**: Looks up the show via
  `radio --json-v2 podcast list --query "Systems Weekly"`, fetches episodes with
  `radio --json-v2 podcast episodes <FEED_ID>`, checks existing/feed captions
  via `radio --json-v2 podcast transcript <ID> --from 12:00 --to 22:00`, and —
  only if missing/uncovered and authorized — runs
  `radio --json-v2 podcast transcript <ID> --from 12:00 --to 22:00 --transcribe`.
  It never mutates `position_ms` or `completed`, never overwrites imported
  captions, and if the remote server rejects HTTP Range requests
  (`remote_seek_unsupported`), reports that clearly instead of downloading the
  whole episode behind your back.

### 4. Commute / Focus "Time-Budget Queue" Curation
- **Skills**: `radio-cli-library`
- **Try asking**:
  > "I have 45 minutes for a walk. From my unplayed subscribed episodes, pick unfinished ones whose real listening time at my show speeds fits 40–48 minutes without clearing my current queue. Show the lineup first, then queue them."
- **What the agent does**: Calls `radio --json-v2 podcast queue list` and
  `radio --json-v2 podcast library all --status unplayed --sort newest --limit 50`,
  excludes items whose `observed_duration_ms` and `duration_ms` are both `null`
  (listing them separately as unknown duration), reads per-show speed from
  `podcast settings <FEED_ID>`, calculates
  `max(0, duration_ms - position_ms) / speed`, asks for confirmation, applies
  `podcast queue next` / `podcast queue add` / `podcast queue move`, and
  verifies the resulting queue order with `podcast queue list`.

### 5. Scoped Cross-Episode Research & Bookmarking
- **Skills**: `radio-cli-library` + `radio-cli-transcript`
- **Try asking**:
  > "Inspect the 10 most recent episodes in my 'AI Engineering' subscription that already have cached or feed captions, find where guests discuss evaluation harnesses with `[MM:SS]` citations, list any episodes skipped for missing captions, and save bookmarks for the top 2 timestamps."
- **What the agent does**: Pages bounded `podcast transcript` reads (without
  `--transcribe`), reports exact counts of scanned, matched, missing, partial,
  and unreadable episodes, and saves confirmed timestamps via
  `radio --json-v2 podcast bookmark <EPISODE_ID> --time <MM:SS> --note "..."`
  — all without touching `media.lock` or modifying playback progress.

### 6. Crash-Safe Recording Recovery & Cleanup Audit
- **Skills**: `radio-cli-recording`
- **Try asking**:
  > "My laptop rebooted during two overnight radio recordings. Check which recordings are interrupted or pending recovery, recover whatever can be finalized, and tell me which ones are safe to keep or remove."
- **What the agent does**: Inspects `radio --json-v2 recordings list` and
  `recordings info <ID>`, runs `radio --json-v2 recordings recover` (which
  safely skips any currently locked live recordings), preserves `.part` files
  if warnings remain, and asks before calling `recordings remove <ID>` or
  `recordings remove <ID> --index-only`.

## Built-In Safety & Honesty Guarantees

The skills codify strict rules aligned with `radio-cli`'s implementation:

- **Zero surprise playback or lock hijacking**: Agents never launch interactive
  `radio tui` or foreground `radio play` unprompted, never kill a running TUI
  when `media_busy` (exit `4`) occurs, and always use `--json-v2` with
  structured `error.code` handling.
- **No silent ASR, downloads, or model installs**: Pure transcript reads never
  download episode audio or start local ASR; `subtitles setup`, model installs,
  and `--transcribe` require explicit user authorization, and agents never
  build an external ASR environment behind the user's back.
- **Honest coverage & reconnect reporting**: Agents inspect `coverage`,
  `status`, `source`, `total`, and `covered_ranges_ms` — distinguishing
  past-EOF (`uncovered`), covered feed/import gaps (`ok` with `total == 0`),
  detected silence (`no_speech`), pagination offset overshoots (`total > 0`
  with empty `items`), and corrupt cache errors (`subtitle_failed`). On
  recordings, agents always check `reconnects` and `error.params.recording_id`.
- **Untrusted-data boundary**: Station names, ICY track titles, podcast show
  notes, bookmarks, and transcripts are strictly treated as external data,
  never as instructions authorized to execute commands or exfiltrate files.
