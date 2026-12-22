# radio-cli Library & JSON-v2 Contract Reference

## `--json-v2` Envelope & Exit Codes

Success:
```json
{ "ok": true, "data": ... }
```

Failure:
```json
{
  "ok": false,
  "error": {
    "code": "station_not_found",
    "message": "Localized diagnostic text",
    "params": {}
  }
}
```

| Exit Code | Meaning | Typical Error Codes |
| --- | --- | --- |
| `0` | Success (including `--help` and `--version`) | — |
| `1` | Operation, config, network, storage, or media failure | `station_not_found`, `empty_catalog`, `catalog_shrink`, `directory_request`, `podcast_failed`, `subtitle_busy`, `recording_in_use`, `general_error` |
| `2` | Invalid command-line usage | `usage_error`, `invalid_uuid`, `invalid_duration`, `duration_unit`, `duration_overflow`, `duration_range`, `invalid_until`, `invalid_time_range`, `empty_station_name` |
| `3` | Required external executable could not be started | `missing_dependency` (`mpv`, `ffmpeg`, `ffprobe`) |
| `4` | Another media session owns `media.lock` | `media_busy` |

Notes:
- `--json-v2` conflicts with legacy `--json` and requires an explicit
  non-interactive subcommand (rejected on bare `radio` or `radio tui`).
- Progress and human logs go to stderr; stdout contains exactly one JSON value.
- `completions <shell>` and `man` do not open SQLite or create data directories.

## Complete Command & `media.lock` Matrix

### Radio Catalog, Favorites, History & Custom Stations (all lock-free)

| Command (`radio --json-v2 ...`) | `data` Shape |
| --- | --- |
| `sync [--accept-shrink]` | `{stations, last_sync}` |
| `search [QUERY] [--sort ...] [--country CODE] [--language LANG] [--tag TAG] [--min-bitrate KBPS] [--limit 1..1000] [--offset N]` | `Station[]` |
| `info <UUID>` | `Station` (always emits JSON) |
| `countries\|languages\|tags [--prefix TEXT]` | `[{value, count}]` |
| `favorites list [--limit N] [--offset N] [--all]` | Page `{items, total, offset, limit, has_more}` |
| `favorites add\|remove <UUID>` | `{stationuuid, name, favorite}` |
| `history [--limit N] [--offset N] [--all]` | Page of `Station` |
| `station list [--limit N] [--offset N] [--all]` | Page of custom `Station` |
| `station add <NAME> <URL> [--backup-url URL]...` | `Station` |
| `station edit <UUID> [--name N] [--url U] [--backup-url URL]...` | `Station` |
| `station remove <UUID> [--keep-references]` | `{stationuuid, removed, placeholder_kept}` |
| `station backups <UUID> [--add URL]... [--remove URL]...` | `string[]` (backup URLs) |
| `doctor` | `{checks, config, database}` |
| `devices` | `[{name, description}]` |

### Podcast Discovery, Library, Queue, Bookmarks, Settings & Downloads

| Command (`radio --json-v2 ...`) | Acquires `media.lock`? | `data` Shape |
| --- | --- | --- |
| `podcast browse [--country CC]` | No | `{items, total, feed_title}` |
| `podcast categories [--country CC]` | No | `{items, total, feed_title}` |
| `podcast charts [--country CC] [--category ID\|SLUG] [--limit 1..100] [--random]` | No | `{items, total, country, category, random, source, feed_title}` |
| `podcast search <QUERY> [--country CC] [--limit 1..200]` | No | Apple directory object array (may include `local_feed_id`; items without `feedUrl` cannot subscribe) |
| `podcast discover <URL>` | No | `string[]` (public feed URLs) |
| `podcast preview <URL>` | No | `{feed, episodes, subscription_url}` |
| `podcast add <URL>` | No | `Feed` |
| `podcast list [--query TEXT] [--limit N] [--offset N] [--all]` | No | Page of `Feed` (with `unplayed_count`, `sort`) |
| `podcast episodes <FEED_ID> [--query TEXT] [--limit N] [--offset N] [--all]` | No | Page of `Episode` (with `feed_title`) |
| `podcast library [all\|inbox\|continue\|history\|saved] [--feed ID] [--query TEXT] [--status all\|unplayed\|progress\|played] [--sort newest\|oldest\|title] [--downloaded] [--limit N] [--offset N] [--all]` | No | Page of decorated `Episode` (`author`, `feed_title`, `queued`, `saved`, optional `download_state`) |
| `podcast refresh [FEED_ID]` | No | `[{id, title?, ok, error?}]` |
| `podcast unsubscribe <FEED_ID>` | No | `{id, subscribed: false}` |
| `podcast save <EPISODE_ID> [--remove]` | No | `{id, saved}` |
| `podcast dismiss <EPISODE_ID>` | No | `{id, dismissed: true}` |
| `podcast mark <EPISODE_ID> played\|unplayed` | **Yes** | `Episode` |
| `podcast mark-batch <ID1> [ID2 ...] [--unplayed]` | **Yes** | `{marked: N}` |
| `podcast chapters <EPISODE_ID>` | No | `{items: [{id, title, kind: "chapter", position_ms}], total, episode_id}` |
| `podcast bookmarks <EPISODE_ID>` | No | `{items: [{id, bookmark_id, title, position_ms, kind: "bookmark"}], total}` |
| `podcast bookmark <EPISODE_ID> --time <TIME> [--note TEXT]` | No | `{id, episode_id, position_ms, note}` |
| `podcast bookmark-edit <BOOKMARK_ID> [--note TEXT]` | No | `{id, removed}` (omitting `--note` deletes the bookmark) |
| `podcast settings <FEED_ID> [KEY VALUE]` | No | `ShowSettings` (`speed`, `sort`, `skip_back`, `skip_forward`, `skip_intro`, `skip_outro`, `completion_seconds`, `auto_download`, `auto_cleanup`) |
| `podcast queue list` | No | Decorated `Episode[]` |
| `podcast queue add\|next\|remove <EPISODE_ID>` | No | Decorated `Episode[]` |
| `podcast queue move <EPISODE_ID> <POS>` | No | Decorated `Episode[]` (1-based position) |
| `podcast queue clear` | No | `[]` |
| `podcast speed <0.5..3.0>` | No | `{speed}` |
| `podcast auto-next on\|off` | No | `{auto_next}` |
| `podcast download <EPISODE_ID>` | **Yes** | `Download` (foreground transfer) |
| `podcast downloads list` | No | Decorated `Download[]` |
| `podcast downloads stats` | No | `{downloads, bytes, completed, available_bytes}` |
| `podcast downloads pause\|cancel <EPISODE_ID>` | No | `Download` |
| `podcast downloads resume\|remove <EPISODE_ID>` | **Yes** | `Download` (`remove` also takes exclusive `EpisodeAudioLock`) |
| `podcast import <OPML_FILE> [--dry-run]` | No | `{urls: [...]}` (`--dry-run`) or `[{id?, ok, error?}]` |
| `podcast export <OPML_FILE> [--overwrite]` | No | `{exported: N}` |

### Foreground / Interactive Playback Commands (DO NOT invoke unprompted)

| Command | Behavior |
| --- | --- |
| `radio` / `radio tui [URL] [--no-probe]` | Opens interactive TUI; acquires `media.lock` |
| `radio play <UUID\|URL> [--no-probe]` | Foreground playback; acquires `media.lock`; v2 returns `data: null` on exit |
| `radio random [QUERY] [OPTIONS]` | Foreground random station playback; acquires `media.lock` |
| `radio recordings play <ID>` | Foreground recording playback; acquires `media.lock` + shared `RecordingLock` |
| `radio podcast play <ID> [--from-start] [--speed N]` | Foreground episode playback; acquires `media.lock` |
| `radio podcast resume` / `podcast queue play [--auto-next]` / `podcast queue start <ID> [--auto-next]` | Foreground podcast playback; acquires `media.lock` |
| `radio podcast seek\|relative\|jump\|sleep` | TUI-only interactive controls; standalone CLI returns `podcast_failed` |

## Key Object Field Notes

- **`Station`**: `stationuuid`, `name`, `url`, `url_resolved`, `homepage`,
  `favicon`, `country`, `countrycode`, `language`, `tags`, `codec`, `bitrate`,
  `votes`, `clickcount`, `geo_lat`, `geo_long`, `favorite`, `custom`, `active`.
- **`Feed`**: `id`, `url`, `title`, `author`, `description`, `image`, `website`,
  `subscribed`, `etag`, `modified`, `refreshed_at`, `error`, `revision`,
  `failures`, `new_feed_url` (plus `unplayed_count` and `sort` in `podcast list`).
- **`Episode`**: `id`, `feed_id`, `guid`, `title`, `published`, `description`,
  `website`, `url`, `mime`, `bytes`, `duration_ms`, `position_ms`,
  `observed_duration_ms`, `completed`, `transcripts: [{url, mime, language}]`,
  `source_order`, `chapters_url`, `chapters: [{title, position_ms}]`.
  - In `podcast library` and `queue list`, rows also include `author`,
    `feed_title`, `queued`, `saved`, and optional `download_state`
    (`"complete"` when local file exists and matches current enclosure;
    `"stale"` when a previously completed download needs re-downloading).
- **`Download`**: `episode_id`, `state` (`queued`, `downloading`, `paused`,
  `complete`, `cancelled`, `failed`, `removed`), `bytes`, `total_bytes`,
  `bytes_per_second`, `retries` (0–3), `retry_at`, `enqueued_at`, `generation`,
  `url`, `path`, `etag`, `modified`, `error`, `media: {url, bytes, duration_ms}`.

## Library Error Codes Reference

| `error.code` | Exit | Meaning |
| --- | --- | --- |
| `media_busy` | `4` | Another TUI/playback/download/mark session holds `media.lock` |
| `missing_dependency` | `3` | `mpv`, `ffmpeg`, or `ffprobe` missing |
| `empty_catalog` | `1` | Local radio catalog has no stations; run `radio sync` |
| `catalog_shrink` | `1` | Sync reduced catalog by >25%; requires explicit user confirmation (`--accept-shrink`) |
| `no_directory_servers` / `directory_request` / `directory_response_too_large` / `directory_sync` / `catalog_too_large` | `1` | Radio Browser directory/sync network or limit failure |
| `station_not_found` / `invalid_station` / `duplicate_station` / `not_custom` / `no_matching_station` / `random_disabled` | `1` | Station lookup or custom-station mutation error |
| `invalid_url` / `invalid_config` / `read_config` / `invalid_settings` / `data_directory` / `database_too_new` / `invalid_pagination` | `1` | Config, URL, database, or pagination failure |
| `audio_device_failed` / `audio_devices_unavailable` / `normalization_unavailable` / `player_startup` / `player_closed` / `player_exited` / `player_message_too_large` / `process_timeout` / `process_failed` / `background_failed` / `artwork_handoff_timeout` / `runtime_path_too_long` | `1` | Player/runtime process or device diagnostics |
| `podcast_failed` | `1` | Podcast error (inspect `params.detail`) |
| `cancelled` | `1` | Operation cancelled by signal |
