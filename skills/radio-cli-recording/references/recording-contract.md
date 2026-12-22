# radio-cli Recording Contract & Scheduler Recipes

## CLI Command & Lock Matrix

All commands support global `--json-v2`, `--lang <en|zh-CN>`, `--config <FILE>`,
`--data-dir <DIR>`, and `--api-url <URL>`.

| Action | Command | `media.lock` | Recording / ASR Locks |
| --- | --- | --- | --- |
| Preflight check | `radio --json-v2 doctor` | No | None |
| Record saved station | `radio --json-v2 record <UUID> [--duration D \| --until RFC3339] [--id UUID] [--output-dir DIR]` | No | Exclusive `RecordingLock` per ID; concurrent with TUI & other recordings |
| List recordings | `radio --json-v2 recordings list [--limit N] [--offset N] [--all]` | No | Read-only SQLite snapshot (`limit` 1–1000, default 100) |
| Inspect recording | `radio --json-v2 recordings info <ID>` | No | Exact ID match (lowercase UUID); works while active |
| Recover pending finals | `radio --json-v2 recordings recover` | No | Exclusive `RecordingLock` per candidate; skips active locked rows. Under `--json-v2`, pending warnings exit `1` with `general_error` (no `data.warnings`); inspect `recordings list`/`info` for `recovery_pending` & `error` |
| Remove recording | `radio --json-v2 recordings remove <ID> [--index-only]` | No | Exclusive `RecordingLock` (fails with `recording_in_use` while active, playing, transcribing, or `recovery_pending`); removes complete & partial transcript caches |
| Play recording (foreground) | `radio --json-v2 recordings play <ID>` | **Yes** | Shared `RecordingLock` (coexists with `recordings transcript --transcribe`; blocks `recordings remove`) |
| Read recording transcript | `radio --json-v2 recordings transcript <ID> [...]` | No | Lock-free snapshot read (no `RecordingLock` or `InferenceLock`) |
| Transcribe recording | `radio --json-v2 recordings transcript <ID> [...] --transcribe` | No | Shared `RecordingLock` (coexists with `recordings play`; fails with `recording_in_use` if active/finalizing/`recovery_pending`/exclusive lock) + nonblocking `.partial.lock` + `InferenceLock` when inference is needed (contention returns `subtitle_busy`) |
| Open recording directory | `radio --json-v2 recordings open` | No | Launches file manager (avoid in headless/agent runs) |

## `Recording` JSON Schema (`recordings info` `data` / `record` `data[0]` / `recordings list` `data.items[]`)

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

- `status`: `"recording" | "finalizing" | "complete" | "interrupted" | "failed"`.
- `codec` / `container`: probed by `ffprobe` (`mp3`, `aac`, `ogg`, `opus`; stream copy only).
- `path` / `final_path`: `path` is the active `.part` or published file; `final_path` is the published target once finalized or planned.
- `reconnects`: FFmpeg HTTP/HLS retry count; `> 0` means live audio may have gaps even when `status == "complete"`.
- `track`, `requested_duration_ms`, `requested_until`: omitted when unset.

## CLI-Visible Error Codes

| `error.code` | Exit | Meaning & Agent Recovery |
| --- | --- | --- |
| `usage_error` | `2` | Invalid CLI flags or malformed `--id`, `--duration`, `--until` (Clap wraps parser errors into `usage_error`) |
| `duration_range` | `2` | Runtime `--until` deadline exceeds 365 days from now |
| `missing_dependency` | `3` | `ffmpeg` or `ffprobe` missing; run `radio --json-v2 doctor` |
| `until_expired` | `1` | `--until` timestamp is already in the past (`params.until`) |
| `station_not_found` | `1` | Station UUID not in local SQLite (search catalog or `radio station add`) |
| `recording_exists` | `1` | Caller `--id` already exists (`INSERT ONLY`); inspect via `recordings info` or use a new UUID |
| `recording_not_found` | `1` | Recording ID not found (note: `recordings info` requires exact lowercase UUID) |
| `recording_in_use` | `1` | Active/finalizing/`recovery_pending` or exclusive `RecordingLock` contention |
| `recording_incomplete` | `1` | Capture ended non-`complete`; read `error.params.recording_id` and run `recordings info <ID>` |
| `recording_not_transcribable` | `1` | Status not `complete`/`interrupted` or audio missing/empty (`params`: `id`, `status`) |
| `unsupported_codec` / `no_audio` | `1` | Stream codec unsupported or no decodable audio track |
| `insufficient_space` | `1` | Filesystem below preflight or runtime reserve threshold |
| `final_path_missing` / `recording_publish` / `recording_size_mismatch` | `1` | Publication check failed; preserve `.part` files and run `recordings recover` |
| `no_recording_stream` / `recording_sources_failed` / `no_stream` | `1` | No reachable stream or all primary/backup URLs failed |
| `general_error` | `1` | Unclassified error, including `recordings recover` when warnings remain under `--json-v2` (inspect `recordings list`/`info` for `recovery_pending` and `error`) |
| `cancelled` | `1` | Stopped by `SIGINT`/`SIGTERM`; inspect `recordings info <ID>` if created |

**Internal / Clap-wrapped / TUI-only enum codes** (defined in `src/error.rs` but not emitted directly by standalone CLI `record`):
- Clap-wrapped parser codes (surfaced on CLI as `usage_error`, exit `2`): `invalid_uuid`, `invalid_duration`, `duration_unit`, `duration_overflow`, `invalid_until`.
- TUI-only recording guards: `recording_busy`, `not_playing`, `wait_for_playback`, `local_recording`, `ephemeral_recording`.

## External Scheduler Templates

Always use the absolute `radio` path, ensure log directories exist, generate a
verified non-empty lowercase UUID, and retain the ID for `recordings info`.
- **Cross-platform UUID note:** Linux provides lowercase UUIDv4 natively at
  `/proc/sys/kernel/random/uuid` (no `uuidgen` / `uuid-runtime` package
  required). macOS provides `uuidgen` (uppercase by default, normalized via
  `tr`). Never pipe `uuidgen | tr` directly in POSIX `/bin/sh` without checking
  the generator first: `tr` exits `0` even when `uuidgen` is missing, which
  would log an empty ID and invoke `radio --id ""`. Always check
  `test -n "$REC_ID"` before logging, scheduling, or executing `radio`.

### 1. Immediate detached capture (Linux `systemd-run --user`)

Starts **immediately** in the background and stops at a future wall-clock
deadline (e.g., 1 hour from now on GNU `date`):

```sh
mkdir -p "$HOME/.local/state/radio-cli" \
  && REC_ID=$(cat /proc/sys/kernel/random/uuid) && test -n "$REC_ID" \
  && UNTIL=$(date -Iseconds -d '+1 hour') && test -n "$UNTIL" \
  && printf 'recording_id=%s until=%s\n' "$REC_ID" "$UNTIL" \
  && systemd-run --user --unit="radio-rec-${REC_ID}" \
    /usr/local/bin/radio --json-v2 record "<STATION_UUID>" \
    --until "$UNTIL" \
    --id "$REC_ID" \
    --output-dir "/path/to/recordings"
```

### 2. Delayed one-shot capture (Linux `systemd-run --user`)

Starts **once** at a later time (`--on-active=15m` for a relative delay, or a
one-shot future timestamp `--on-calendar="<YYYY-MM-DD HH:MM:SS>"`). Do **not**
reuse a pre-generated fixed `--id` on a recurring `--on-calendar` timer (the
second run will fail with `recording_exists`):

```sh
REC_ID=$(cat /proc/sys/kernel/random/uuid) && test -n "$REC_ID" \
  && printf 'recording_id=%s\n' "$REC_ID" \
  && systemd-run --user --unit="radio-rec-${REC_ID}" \
    --on-active=15m \
    /usr/local/bin/radio --json-v2 record "<STATION_UUID>" \
    --duration 1h \
    --id "$REC_ID"
```

For **recurring** `systemd` timers (e.g., daily at 20:00), generate a fresh
non-empty UUID inside each trigger via a wrapper command or script:

```sh
systemd-run --user --unit="radio-rec-daily" \
  --on-calendar="*-*-* 20:00:00" \
  /bin/sh -c 'mkdir -p "$HOME/.local/state/radio-cli" && REC_ID=$(cat /proc/sys/kernel/random/uuid) && test -n "$REC_ID" && echo "$REC_ID" >> "$HOME/.local/state/radio-cli/daily-ids.log" && exec /usr/local/bin/radio --json-v2 record "<STATION_UUID>" --duration 1h --id "$REC_ID"'
```

### 3. Recurring capture (`cron`)

Avoid unescaped `%` in `crontab(5)` entries (`crontab` turns `%` into a newline
and passes the rest on stdin). The line below uses Linux's
`/proc/sys/kernel/random/uuid` with a macOS `uuidgen` fallback, aborts before
logging or running `radio` if no UUID is produced, and uses `echo` + `tr`:

```cron
0 8 * * 1-5 mkdir -p "$HOME/.local/state/radio-cli" && REC_ID=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || uuidgen) && test -n "$REC_ID" && REC_ID=$(echo "$REC_ID" | tr '[:upper:]' '[:lower:]') && echo "$REC_ID" >> "$HOME/.local/state/radio-cli/cron-ids.log" && /usr/local/bin/radio --json-v2 record "<STATION_UUID>" --duration 1h --id "$REC_ID" >> "$HOME/.local/state/radio-cli/cron.jsonl" 2>> "$HOME/.local/state/radio-cli/cron.log"
```

### 4. Delayed one-shot capture (`at`)

```sh
mkdir -p "$HOME/.local/state/radio-cli" \
  && REC_ID=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || uuidgen) \
  && test -n "$REC_ID" \
  && REC_ID=$(printf '%s' "$REC_ID" | tr '[:upper:]' '[:lower:]') \
  && printf 'recording_id=%s\n' "$REC_ID" \
  && printf '/usr/local/bin/radio --json-v2 record "%s" --duration 45m --id "%s" >> "%s/at.jsonl" 2>> "%s/at.log"\n' \
    "<STATION_UUID>" "$REC_ID" "$HOME/.local/state/radio-cli" "$HOME/.local/state/radio-cli" | at 20:00
```
