# radio-cli Recording Contract & Scheduler Recipes

## CLI Command Matrix

All commands support global `--json-v2`, `--lang <en|zh-CN>`, `--config <FILE>`,
`--data-dir <DIR>`, and `--api-url <URL>`.

| Action | Command | Acquires `media.lock`? | Lock / Concurrency Behavior |
| --- | --- | --- | --- |
| Preflight check | `radio --json-v2 doctor` | No | Checks `mpv`, `ffmpeg`, `ffprobe`, recording dir writability, free space |
| Record saved station | `radio --json-v2 record <UUID> [--duration D \| --until RFC3339] [--id UUID] [--output-dir DIR]` | **No** | Exclusive `RecordingLock` per recording ID; concurrent with TUI and other recordings |
| List recordings | `radio --json-v2 recordings list [--limit N] [--offset N] [--all]` | **No** | Read-only SQLite snapshot (`limit` 1–1000, default 100) |
| Inspect one recording | `radio --json-v2 recordings info <ID>` | **No** | Always emits JSON; works while recording is active |
| Recover pending finals | `radio --json-v2 recordings recover` | **No** | Exclusive `RecordingLock` per candidate; skips active locked recordings |
| Remove recording | `radio --json-v2 recordings remove <ID> [--index-only]` | **No** | Exclusive `RecordingLock`; fails with `recording_in_use` if active/playing/transcribing/pending; always removes derived transcript cache under `data_dir` |
| Play recording (foreground) | `radio --json-v2 recordings play <ID>` | **Yes** | Shared `RecordingLock` + `MediaLock`; blocks until playback exits |
| Open recording directory | `radio --json-v2 recordings open` | **No** | Launches platform file manager (avoid in headless/agent runs) |
| Read/transcribe recording | `radio --json-v2 recordings transcript <ID> [...]` | **No** | See `radio-cli-transcript` (`--transcribe` takes shared `RecordingLock` + `InferenceLock`) |

## `Recording` JSON Schema (`data` of `recordings info` / `data[0]` of `record` / `data.items[]` of `recordings list`)

```json
{
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "stationuuid": "960e57c5-0601-11e8-ae97-52543be04c81",
  "station_name": "SomaFM Groove Salad",
  "source_url_resolved": "https://ice1.somafm.com/groovesalad-128-mp3",
  "started_at": "2026-12-22T00:00:00Z",
  "stopped_at": "2026-12-22T00:30:00Z",
  "media_duration_ms": 1800000,
  "codec": "mp3",
  "container": "mp3",
  "path": "/home/user/.local/share/radio-cli/recordings/20261222-080000-SomaFM_Groove_Salad-550e8400.mp3",
  "final_path": "/home/user/.local/share/radio-cli/recordings/20261222-080000-SomaFM_Groove_Salad-550e8400.mp3",
  "size_bytes": 28800000,
  "status": "complete",
  "error": null,
  "reconnects": 0,
  "recovery_pending": false,
  "requested_duration_ms": 1800000
}
```

Key field notes:
- `status`: `"recording" | "finalizing" | "complete" | "interrupted" | "failed"`.
- `codec` / `container`: probed via `ffprobe` before starting (`mp3`, `aac`,
  `ogg` for Vorbis, `opus` for Opus). Stream copy only — never re-encoded.
- `path` / `final_path`: `path` points to the current file (`.part` while
  recording or interrupted, published file on completion); `final_path` records
  the published target path once finalized or planned for recovery.
- `reconnects`: FFmpeg HTTP retry / HLS segment re-fetch count. If `> 0`, the
  recording may contain broadcast gaps even when `status == "complete"`.
- `track` (optional): omitted when unknown (including standalone CLI
  recordings); present when captured from an active TUI playback session.
- `requested_duration_ms` / `requested_until` (optional): omitted when unset;
  recorded when `--duration` or `--until` was supplied.
- `error` (nullable): diagnostic stop/failure text when incomplete or failed.

## Error Codes & Recovery Matrix

| `error.code` | Exit | Meaning | Agent Recovery |
| --- | --- | --- | --- |
| `missing_dependency` | `3` | `ffmpeg` or `ffprobe` executable cannot start | Run `radio --json-v2 doctor` and report missing tool / config path |
| `usage_error` | `2` | Invalid flags, e.g. both `--duration` and `--until`, or malformed `--until` | Fix CLI arguments; ensure RFC 3339 timestamp with offset (`Z` or `+08:00`) |
| `invalid_uuid` | `2` | Malformed station or `--id` UUID | Validate UUID format before retrying |
| `invalid_duration` / `duration_unit` / `duration_overflow` / `duration_range` | `2` | Bad `--duration` syntax or outside `1s..365d` | Use integer seconds or `<N>s`/`<N>m`/`<N>h` within 1s–365d |
| `invalid_until` | `2` | Malformed `--until` value | Use strict RFC 3339 (e.g., `2026-12-22T10:00:00+08:00`) |
| `until_expired` | `1` | `--until` timestamp is already in the past | Recompute future deadline and retry |
| `station_not_found` | `1` | Target station UUID is not in local SQLite | Search catalog or save custom station via `radio station add` |
| `recording_exists` | `1` | Caller-supplied `--id` already exists in DB (`INSERT ONLY`) | Inspect existing row with `recordings info <ID>` or generate a fresh UUID |
| `recording_not_found` | `1` | Recording ID does not exist | List recordings via `recordings list` to get valid IDs |
| `recording_in_use` | `1` | Per-recording lock held or `recording`/`finalizing`/`recovery_pending` | Report active use; do not delete or transcribe until finished/recovered |
| `recording_incomplete` | `1` | Capture ended non-`complete` (early EOF, low disk, reconnect exhaustion, interrupted) | Read `error.params.recording_id`, run `recordings info <ID>`, report diagnostics, and run `recordings recover` if `recovery_pending` |
| `recording_not_transcribable` | `1` | Recording status is not `complete`/`interrupted` or audio file is missing/empty | Check `recordings info <ID>` and recover if pending |
| `unsupported_codec` / `no_audio` | `1` | Stream codec is not MP3/AAC/Vorbis/Opus or has no decodable audio | Report unsupported stream; cannot stream-copy record |
| `insufficient_space` | `1` | Destination filesystem below preflight (`max(estimate + reserve, stop_threshold)`) or runtime guard | Free space or choose another `--output-dir`; run `recordings recover` if sidecar write was deferred |
| `final_path_missing` / `recording_publish` / `recording_size_mismatch` | `1` | Publication verification or rename/link failed | Keep `.part` files intact and run `recordings recover` |
| `no_recording_stream` / `recording_sources_failed` / `no_stream` | `1` | Station has no reachable stream or all primary/backup URLs failed | Verify station URLs or refresh catalog (`radio sync`) |
| `recording_busy` / `not_playing` / `wait_for_playback` / `local_recording` / `ephemeral_recording` | `1` | TUI-side or non-recordable target guards (e.g., direct temporary URL) | Save stream with `radio station add` before recording |
| `cancelled` | `1` | Stopped via `SIGINT`/`SIGTERM` | Inspect `recordings info <ID>` if a recording ID was created |

## External Scheduler Templates

### One-shot Linux capture via `systemd-run --user`

```sh
REC_ID="$(uuidgen)"
systemd-run --user --unit="radio-rec-${REC_ID}" \
  /usr/local/bin/radio --json-v2 record "<STATION_UUID>" \
  --until "2026-12-22T09:00:00+08:00" \
  --id "${REC_ID}" \
  --output-dir "/path/to/recordings"
```

### Recurring capture via `cron` (fixed duration, isolated log)

```cron
0 8 * * 1-5 REC_ID=$(uuidgen); /usr/local/bin/radio --json-v2 record "<STATION_UUID>" --duration 1h --id "$REC_ID" >> "$HOME/.local/state/radio-cron.jsonl" 2>> "$HOME/.local/state/radio-cron.log"
```

### One-shot capture via `at`

```sh
echo 'REC_ID=$(uuidgen); /usr/local/bin/radio --json-v2 record "<STATION_UUID>" --duration 45m --id "$REC_ID"' | at 20:00
```

Notes for schedulers:
- Always use the absolute path to `radio` (and ensure `ffmpeg`/`ffprobe` are
  configured in `config.toml` or on the scheduler's `PATH`).
- Because standalone `record` does not acquire `media.lock`, multiple scheduled
  jobs for different stations run concurrently alongside an interactive TUI.
- Disk-space monitoring checks the actual destination filesystem every 2 seconds
  per active recording, but it is a guard rather than a reservation: budget
  headroom when scheduling overlapping high-bitrate recordings.
