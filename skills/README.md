# radio-cli Agent Skills

Official [Agent Skills](https://agentskills.io/) for **radio-cli**, providing
behavioral rules, concurrency/non-interference guards, and contract references
on top of `radio`'s non-interactive `--json-v2` CLI.

## Included Skills

| Skill | Purpose |
| --- | --- |
| [`radio-cli-recording`](./radio-cli-recording/SKILL.md) | Run concurrent standalone radio recordings (`--duration`, `--until`, `--id`), wire external schedulers (`systemd-run`, `cron`, `at`), inspect metadata, recover interrupted captures, and remove recordings safely alongside an open TUI. |
| [`radio-cli-transcript`](./radio-cli-transcript/SKILL.md) | Read bounded podcast and recording transcripts (`--from`/`--to`, `--offset`/`--limit`), report coverage/status honestly, fetch or import captions, run decoupled offline ASR (`--transcribe`), and manage the local speech runtime and models. |
| [`radio-cli-library`](./radio-cli-library/SKILL.md) | Search and sync the local Radio Browser catalog, manage favorites, history, custom stations, podcast discovery/subscriptions, library views, queues, chapters, bookmarks, per-show settings, OPML, and offline downloads with `media.lock` awareness. |

## Architecture Boundary

`radio-cli` is a local terminal/CLI application with **no built-in scheduling
daemon, no remote IPC channel into a running TUI, and no MCP server**:

- **Deterministic execution (`radio --json-v2 ...`)**: manages SQLite state,
  per-resource locks (`media.lock`, per-recording `RecordingLock`, cross-process
  `InferenceLock`, and per-episode `EpisodeAudioLock`), stream-copy recording,
  bounded transcript extraction, and local offline ASR.
- **External orchestration (Agent Skills + OS schedulers)**: handles cron/timer
  scheduling, multi-step discovery, transcript summarization, cross-episode
  research, and host-side Markdown note taking.

Agent workflows running against the same `--data-dir` must never steal TUI
playback control, mutate user listening progress unexpectedly, overwrite
user-imported captions, or start interactive TUI/foreground playback unless the
user explicitly asks.

## Installation

Install directly from this repository with the Agent Skills CLI, or copy the
folders under `skills/` into your agent's skills directory (for example
`~/.agents/skills/` or `~/.claude/skills/`):

```sh
# Install via the skills CLI
npx skills add hmgle/radio-cli

# Or install manually from a local clone
mkdir -p ~/.agents/skills
cp -r skills/radio-cli-* ~/.agents/skills/
```

Ensure `radio` v0.15.0+ (along with runtime dependencies `mpv`, `ffmpeg`, and
`ffprobe`) is installed on Linux or macOS and verified with `radio --json-v2 doctor`.
See the [installation guide](../docs/installation.md) for npm, release archive,
crates.io, and source install options.

Prefer cached and publisher VTT/SRT captions before running local offline ASR.
Do not run `radio subtitles setup`, install models, or configure an external
ASR environment unless the user explicitly authorizes it.

## Full Documentation & Use-Case Examples

See the bilingual guides for architecture, non-interference invariants, and
real-world workflows:

- English: [Agent Skills Guide](../docs/agent-skills.md)
- 简体中文：[Agent Skills 使用指南](../docs/agent-skills.zh-CN.md)
