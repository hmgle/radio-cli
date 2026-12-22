# radio-cli Library & JSON-v2 Contract Reference

## `--json-v2` Envelope & Exit Codes

Success: `{"ok": true, "data": ...}`
Failure: `{"ok": false, "error": {"code": "...", "message": "...", "params": {...}}}`

| Exit Code | Meaning | Typical CLI-Visible Error Codes |
| --- | --- | --- |
| `0` | Success (including `--help`, `--version`, empty `search` `data: []`) | — |
| `1` | Operation, config, network, storage, or media failure | `station_not_found`, `empty_catalog` (`sync`), `catalog_shrink`, `directory_request`, `podcast_failed`, `subtitle_busy`, `recording_in_use`, `general_error` |
| `2` | Invalid CLI usage or runtime range violation | `usage_error`, `invalid_time_range`, `duration_range` (`--until` > 365d), `empty_station_name` |
| `3` | Required executable missing/unstartable | `missing_dependency` (`mpv`, `ffmpeg`, `ffprobe`) |
| `4` | Another media session owns `media.lock` | `media_busy` |

`--json-v2` conflicts with `--json` and requires a non-interactive subcommand.
Progress goes to stderr; stdout emits exactly one JSON value. `completions` and
`man` never open SQLite or create data directories.

## Command & `media.lock` Matrix

### Radio Catalog, Favorites, History, Custom Stations & Diagnostics (lock-free)

| Command (`radio --json-v2 ...`) | `data` Shape |
| --- | --- |
| `sync [--accept-shrink]` | `{stations, last_sync}` |
| `search [QUERY] [--sort ...] [--country CODE] [--language LANG] [--tag TAG] [--min-bitrate KBPS] [--limit 1..1000] [--offset N]` | `Station[]` (empty DB returns `[]`, exit `0`) |
| `info <UUID>` | `Station` (always emits JSON; missing returns `station_not_found`) |
| `countries\|languages\|tags [--prefix TEXT]` | `[{value, count}]` |
| `favorites list [--limit N] [--offset N] [--all]` | Page `{items, total, offset, limit, has_more}` |
| `favorites add\|remove <UUID>` | `{stationuuid, name, favorite}` |
| `history [--limit N] [--offset N] [--all]` | Page of `Station` |
| `station list [--limit N] [--offset N] [--all]` | Page of custom `Station` |
| `station add <NAME> <URL> [--backup-url URL]...` | `Station` |
| `station edit <UUID> [--name N] [--url U] [--backup-url URL]...` | `Station` |
| `station remove <UUID> [--keep-references]` | `{stationuuid, removed, placeholder_kept}` |
| `station backups <UUID> [--add URL]... [--remove URL]...` | `string[]` |
| `doctor` | `{checks, config, database}` |
| `devices` | `[{name, description}]` |

### Podcast Discovery, Library, Queue, Bookmarks, Settings & Downloads

| Command (`radio --json-v2 ...`) | `media.lock` | `data` Shape |
| --- | --- | --- |
| `podcast browse\|categories [--country CC]` | No | `{items, total, feed_title}` |
| `podcast charts [--country CC] [--category ID\|SLUG] [--limit 1..100] [--random]` | No | `{items, total, country, category, random, source, feed_title}` |
| `podcast search <QUERY> [--country CC] [--limit 1..200]` | No | Apple directory array (`local_feed_id` if matched; items without `feedUrl` unsubscribable) |
| `podcast discover <URL>` / `podcast preview <URL>` | No | `string[]` / `{feed, episodes, subscription_url}` |
| `podcast add <URL>` / `unsubscribe <FEED_ID>` / `refresh [FEED_ID]` | No | `Feed` / `{id, subscribed: false}` / `[{id, title?, ok, error?}]` |
| `podcast list [--query TEXT] [PAGE]` | No | Page of `Feed` (`unplayed_count`, `sort`) |
| `podcast episodes <FEED_ID> [--query TEXT] [PAGE]` | No | Page of `Episode` (`feed_title`) |
| `podcast library [all\|inbox\|continue\|history\|saved] [--feed ID] [--query TEXT] [--status all\|unplayed\|progress\|played] [--sort newest\|oldest\|title] [--downloaded] [PAGE]` | No | Page of decorated `Episode` (`author`, `feed_title`, `queued`, `saved`, optional `download_state`) |
| `podcast save <ID> [--remove]` / `dismiss <ID>` | No | `{id, saved}` / `{id, dismissed: true}` |
| `podcast mark <ID> played\|unplayed` / `mark-batch <ID...> [--unplayed]` | **Yes** | `Episode` / `{marked: N}` |
| `podcast chapters <ID>` / `bookmarks <ID>` | No | `{items, total, ...}` |
| `podcast bookmark <ID> --time <T> [--note TEXT]` / `bookmark-edit <BID> [--note TEXT]` | No | `{id, episode_id, position_ms, note}` / `{id, removed}` |
| `podcast settings <FEED_ID> [KEY VALUE]` | No | `ShowSettings` (`speed`, `sort`, `skip_back`, `skip_forward`, `skip_intro`, `skip_outro`, `completion_seconds`, `auto_download`, `auto_cleanup`) |
| `podcast queue list\|add\|next\|remove\|clear` / `queue move <ID> <1_BASED_POS>` | No | Decorated `Episode[]` |
| `podcast speed <0.5..3.0>` / `auto-next on\|off` | No | `{speed}` / `{auto_next}` |
| `podcast download <ID>` / `downloads resume\|remove <ID>` | **Yes** | `Download` (`remove` also takes exclusive `EpisodeAudioLock`) |
| `podcast downloads list\|stats\|pause\|cancel` | No | `Download[]` / `{downloads, bytes, completed, available_bytes}` / `Download` |
| `podcast import <OPML> [--dry-run]` / `export <OPML> [--overwrite]` | No | `{urls}` or `[{id?, ok, error?}]` / `{exported: N}` |

### Foreground / Interactive Commands (do not run unprompted)

- `radio` / `radio tui [URL] [--no-probe]`, `play`, `random`,
  `recordings play`, `podcast play|resume|queue play|queue start`: block until
  exit and hold `media.lock`.
- `podcast seek|relative|jump|sleep`: TUI-only (standalone CLI returns
  `podcast_failed`).

## Key Schemas

- **`Station`**: `stationuuid`, `name`, `url`, `url_resolved`, `homepage`,
  `favicon`, `country`, `countrycode`, `language`, `tags`, `codec`, `bitrate`,
  `votes`, `clickcount`, `geo_lat`, `geo_long`, `favorite`, `custom`, `active`.
- **`Feed`**: `id`, `url`, `title`, `author`, `description`, `image`, `website`,
  `subscribed`, `etag`, `modified`, `refreshed_at`, `error`, `revision`,
  `failures`, `new_feed_url`.
- **`Episode`**: `id`, `feed_id`, `guid`, `title`, `published`, `description`,
  `website`, `url`, `mime`, `bytes`, `duration_ms`, `position_ms`,
  `observed_duration_ms`, `completed`, `transcripts`, `source_order`,
  `chapters_url`, `chapters` (plus `author`, `feed_title`, `queued`, `saved`,
  `download_state` in `library`/`queue list`, where `"stale"` means re-download
  needed).
- **`Download`**: `episode_id`, `state`, `bytes`, `total_bytes`,
  `bytes_per_second`, `retries` (0–3), `retry_at`, `enqueued_at`, `generation`,
  `url`, `path`, `etag`, `modified`, `error`, `media`.

## Library & Runtime Error Codes

| `error.code` | Exit | Meaning |
| --- | --- | --- |
| `media_busy` | `4` | Another TUI/playback/download/mark session holds `media.lock` |
| `missing_dependency` | `3` | `mpv`, `ffmpeg`, or `ffprobe` missing |
| `empty_catalog` | `1` | Upstream `sync`/bootstrap returned 0 stations (note: `search` on empty DB returns `data: []`, exit `0`) |
| `catalog_shrink` | `1` | Sync shrank catalog >25%; requires explicit `--accept-shrink` |
| `no_directory_servers` / `directory_request` / `directory_response_too_large` / `directory_sync` / `catalog_too_large` | `1` | Directory/sync network or size limit error |
| `station_not_found` / `invalid_station` / `duplicate_station` / `not_custom` / `no_matching_station` / `random_disabled` | `1` | Station lookup, custom-station, or random playback error |
| `empty_station_name` | `2` | Empty custom station name on `station add`/`edit` |
| `invalid_url` / `invalid_config` / `read_config` / `invalid_settings` / `data_directory` / `database_too_new` / `invalid_pagination` | `1` | Config, URL, DB, or pagination error |
| `audio_device_failed` / `audio_devices_unavailable` / `normalization_unavailable` / `player_startup` / `player_closed` / `player_exited` / `player_message_too_large` / `process_timeout` / `process_failed` / `background_failed` / `artwork_handoff_timeout` / `runtime_path_too_long` | `1` | Player/runtime process or device diagnostics |
| `podcast_failed` / `cancelled` | `1` | Podcast error (`params.detail`) or signal cancellation |
