# radio-cli Agent Skills

Official [Agent Skills](https://agentskills.io/) for **radio-cli**, providing
behavioral rules, concurrency guards, and contract references on top of
`radio`'s non-interactive `--json-v2` CLI.

## Included Skills

| Skill | Purpose |
| --- | --- |
| [`radio-cli-recording`](./radio-cli-recording/SKILL.md) | Concurrent standalone radio recording (`--duration`, `--until`, `--id`), external schedulers (`systemd-run`, `cron`, `at`), metadata/reconnect inspection, crash recovery, and safe deletion alongside an open TUI. |
| [`radio-cli-transcript`](./radio-cli-transcript/SKILL.md) | Bounded podcast and recording transcript reads, paginated multi-page export (`text`/`srt`/`vtt`/`--json-v2`), honest `coverage` × `status` reporting, feed/import captions, decoupled offline ASR (`--transcribe`), and speech model management. |
| [`radio-cli-library`](./radio-cli-library/SKILL.md) | Local Radio Browser search/sync, favorites, history, custom stations, podcast discovery/subscriptions, filtered library views, `skip_intro`/`skip_outro`-aware time-budgeted queues, chapters, bookmarks, settings, OPML, downloads, and `media.lock` awareness. |

## Architecture Boundary

`radio-cli` has **no built-in scheduling daemon, no remote IPC channel into a
running TUI, and no MCP server**:

- **Built into `radio-cli`**: deterministic stream-copy recording, layered
  cross-process locks (`media.lock`, `RecordingLock`, `InferenceLock`,
  `EpisodeAudioLock`), bounded transcript reading, decoupled offline ASR, and
  stable `--json-v2` responses.
- **Outside `radio-cli` (Agent Skills + OS schedulers)**: cron/timer
  scheduling, retry orchestration, summarization, cross-episode research, and
  host-side Markdown note writing.

## Installation

```sh
# Install via the Agent Skills CLI
npx skills add hmgle/radio-cli

# Or install manually from a local clone
mkdir -p ~/.agents/skills
cp -r skills/radio-cli-* ~/.agents/skills/
```

Requires `radio` v0.15.0+ with `mpv`, `ffmpeg`, and `ffprobe` on Linux or macOS
(verify with `radio --json-v2 doctor`). Windowed partial ASR for
`recordings transcript --transcribe` requires `radio` v0.16.0+ (v0.15.0 runs
whole-recording ASR first): verify capability with
`radio --lang en recordings transcript --help` (`"for the requested window"` vs.
`"for this stopped recording"`), or treat unverified v0.15.0 builds
conservatively as whole-recording ASR. See the
[installation guide](../docs/installation.md).

Prefer cached and publisher VTT/SRT captions before running offline ASR. Do not
run `radio subtitles setup`, install models, or build an external ASR stack
unless the user explicitly authorizes it.

## Full Documentation

- English: [Agent Skills Guide](../docs/agent-skills.md)
- 简体中文：[Agent Skills 使用指南](../docs/agent-skills.zh-CN.md)
