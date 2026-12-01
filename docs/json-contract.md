# JSON output and process exits

**English** | [简体中文](json-contract.zh-CN.md)

Use global `--json-v2` for a consistent machine-readable response. On success,
stdout contains exactly one JSON value: `{"ok":true,"data":...}`. Commands
without a result use `null`. On failure it contains
`{"ok":false,"error":{"code":"...","message":"...","params":{...}}}`.
Progress goes to stderr. Error codes and parameter names are stable across
English and Chinese; messages follow the selected language. Unclassified I/O
errors use `general_error`. Do not parse the message text.

`--json-v2` requires an explicit noninteractive command. It conflicts with
`--json`. Explicit `--help` and `--version` retain their standard text output.
Usage failures, including unknown commands, return the error envelope when
`--json-v2` is present. Failed commands never emit a success envelope first.

| Exit | Meaning |
| --- | --- |
| 0 | Success, including help and version |
| 1 | Operation, configuration, network, storage or media failure |
| 2 | Invalid command-line usage |
| 3 | Required executable could not be started |
| 4 | Another media session owns the runtime lock |

Legacy `--json` remains available. Its success shapes are:

| Command | Legacy data shape (also the `data` of v2) |
| --- | --- |
| `search` | Station array; preserved for existing scripts |
| `info`, `station edit` | Station object; both always produce JSON |
| `station add --json` | Station object |
| `favorites list`, `history`, `station list`, `recordings list` | Page object: `items`, `total`, `offset`, `limit`, `has_more` |
| `countries`, `languages`, `tags` | Array of `{value,count}` |
| `favorites add/remove` | `{stationuuid,name,favorite}` |
| `station remove` | `{stationuuid,removed,placeholder_kept}` |
| `station backups` | URL array |
| `sync` | `{stations,last_sync}` |
| `record` | Array containing the most recent recording |
| `recordings recover` | `{warnings}` |
| `recordings remove` | `{id,removed,index_only}` |
| `devices` | Array of `{name,description}` from the configured mpv |
| `doctor` | Object with `checks`, `config`, `database` |
| `play`, `random`, `recordings play/open` | No legacy JSON result; v2 `data:null` |

Page `limit` is `null` with `--all`; otherwise it is the requested page size.
`offset` is zero-based. JSON preserves user strings, including Unicode;
terminal control characters are sanitized only for human-facing output.
Stream metadata is decoded rather than preserved as raw input. With
[`asiafm_metadata_patch`](configuration.md#asiafm-titles) enabled, titles for the
matching station are cleaned before use; JSON recording `track` and `path`
fields for recordings started during playback reflect the cleaned title.
Legacy failures print a diagnostic on stderr and use the same exit codes.
Legacy doctor/recovery/recording may print their diagnostic data before a
nonzero exit. Prefer v2 when an atomic success/error response is required.

Examples:

```sh
radio --json search jazz                  # legacy array
radio --json-v2 search jazz               # {"ok":true,"data":[...]}
radio --lang en --json-v2 info missing    # station_not_found; exit 1
```

`completions <shell>` and `man` return generated text by default. With
`--json` the result is a JSON string, and with `--json-v2` it is the envelope's
`data` string. Shell completions are always generated in English. `man` uses
the selected language for localized text. Neither command creates data
directories or opens SQLite.

Recording objects include `reconnects`, the number of HTTP retry attempts
reported by FFmpeg. A positive count means live audio may have gaps even when
`status` is `complete`; old metadata without this field reads as zero.

Station objects include `favicon`, the catalog's optional station-logo URL.
It defaults to an empty string for older stored rows and custom stations.
Refresh the catalog with `sync` to populate existing catalog stations.

`info`, `station edit/remove/backups`, and `recordings remove` always produce
JSON, even without a JSON flag. For station removal, `removed:true` means the
custom station was removed; `placeholder_kept:true` explicitly indicates that
an inactive name-only row remains for references or `--keep-references`.
Malformed equals forms such as `--json-v2=true` are usage errors and also
receive the v2 error envelope (the option itself is a valueless flag).

Recording objects may include `track`, the title captured when recording was
requested during playback. It is omitted when unknown, including old records
and standalone CLI recordings. It remains unchanged when the track changes.

Configured audio-output failures return `audio_device_failed` with a `device`
parameter (exit 1). Local player startup errors retain their original codes,
such as `missing_dependency` (exit 3), `player_startup` (exit 1), or
`normalization_unavailable` (exit 1). These failures end the play request without
stream fallback or directory refresh; the error code survives normal shutdown.


Subtitle management always emits JSON. `subtitles setup` returns
`{runtime,ready}`; `subtitles doctor` returns `{runtime,model,ready}` only after
all checks pass; `subtitles models list` returns an array of
`{id,bytes,license,license_url,present}`. `bytes` and `present` cover all files
needed to run that model, including the shared Silero VAD. `present` checks
file types and sizes only, under a shared resource lock;
`models verify ID` performs SHA-256 verification. Install/verify/remove return
`{id,removed}`. V2 wraps these values in its normal envelope; progress uses
stderr. Subtitle codes are `subtitle_settings`, `subtitle_model` (parameter
`id`), `subtitle_integrity` (`id`, `path`), `subtitle_runtime`,
`subtitle_platform` (`platform`), `subtitle_space` (`available`, `required`,
in bytes including reserve), `subtitle_busy`, and `subtitle_failed` (`detail`),
all exit 1. There is no CLI transcription
stream in this version.

Station objects include nullable `geo_lat` and `geo_long` coordinates. Older records default to `null`; run `sync` to populate coordinates provided by the directory. The map uses complete, valid coordinate pairs without inferring locations.


## Podcast results

`podcast browse` and `podcast categories` return `{items,total,feed_title}`.
Category rows include stable `id`/`slug`, localized `title`, `kind` and `command`.
`podcast charts` returns `{items,total,country,category,random,source,feed_title}`;
`category` is a category ID or `null`. Rows include string `collectionId`,
`collectionName`, `artistName`, `collectionViewUrl`, `primaryGenreName`,
`description` and `chartRank`. Ranks retain the original order before sampling.
`total` is the returned candidate count; these directories have no further pages.
Search/chart rows may include `local_feed_id` when a subscription is matched by
its address. Titles alone never establish identity. Previews also return
`subscription_url`, retaining the selected address for subscription confirmation.

`podcast list` and `podcast episodes` return the existing page object. IDs are
local UUID strings. Feed fields include `id`, `url`, `title`, `author`,
`description`, `image`, `website`, `subscribed`, nullable `etag`, `modified`,
`refreshed_at`, `error`, and refresh bookkeeping `revision`/`failures`.
Episode fields include `id`, `feed_id`, nullable `guid`/`published`, `title`,
`description`, `website`, enclosure `url`/`mime`, nullable `bytes`/`duration_ms`,
`position_ms`, nullable `observed_duration_ms`, and `completed`.
All positions and durations are milliseconds; `bytes` is a feed hint.

`podcast preview` returns `{feed,episodes}` without saved IDs; `add` returns a
feed. `discover` returns a URL array; `search` returns Apple directory objects
(including results without `feedUrl`). `refresh` returns an array of
`{id,ok,error?}` outcomes; partial failures remain visible in that array.
`unsubscribe` returns `{id,subscribed:false}`; `mark` returns an episode.

`download` and mutating `downloads` commands return a download object;
`downloads list` returns an array. Fields are `episode_id`, `state`, `bytes`,
nullable `etag`/`modified`/`error`, local `path`, resource `url`, and task
`generation`. Nullable `media` contains the original enclosure snapshot
`{url,bytes,duration_ms}`; its size and duration may be `null`. Local playback
and resume validate that snapshot against the current episode. States are
`queued`, `downloading`, `paused`, `complete`,
`cancelled`, `failed`, and `removed`. Queue list and mutation commands return
an ordered episode array. `play` and `queue play` return v2 `data:null` after
playback exits.

OPML `import --dry-run` returns `{urls:[...]}`; import returns per-source
`{id?,ok,error?}` results; export returns `{exported:N}`. `speed` returns
`{speed:N}` and `auto-next` returns `{auto_next:BOOL}`. Seeking requires a TUI
session. Podcast operation failures use `podcast_failed` with a `detail`
parameter (exit 1); cancellation retains `cancelled`. Do not parse error text.

Episode objects also include `transcripts`, an array of `{url,mime,language}`
links declared in the feed; `language` is nullable, and older episodes default
to an empty array. `podcast subtitles ID [--file FILE | --transcribe]` returns
`{id,segments}`, where `segments` counts cached timed captions. Progress goes to
stderr. Invalid captions use `podcast_failed`; local
runtime/model errors retain the subtitle codes. Cancellation retains
`cancelled`. Caption commands do not emit a transcription stream.

Download-list objects additionally include nullable `title` for display; the
`episode_id` remains their identity.
`--transcribe` checks the local speech runtime/model, downloads missing audio,
and then generates captions. TUI generation publishes partial captions while
reading bounded audio windows; CLI output remains a single final result.
CLI caption commands take an episode ID or the exact `Show::Episode` title.
TUI commands with an omitted target inherit the playing episode.

`podcast library` returns the same page shape as `episodes`, with decorated
rows containing `author`, `feed_title`, `queued`, `saved` and optional
`download_state`. `queue list` includes the same episode display fields.
In those fields, `download_state: "complete"` indicates that a local file
exists and matches the current enclosure. `"stale"` means a completed
download needs to be downloaded again. The download object's `state` still
records the transfer outcome.
`list` adds `unplayed_count` and the configured `sort`.
Feed objects add nullable `new_feed_url`. Episodes add nullable `source_order`,
nullable `chapters_url`, and `chapters:[{title,position_ms}]`. Old records use
empty chapter arrays and null optional fields. Refresh outcomes may add `title`.
Download objects add nullable `total_bytes`, `retry_at`, `enqueued_at`, integer
`bytes_per_second` and `retries` (additional attempts already scheduled, 0–3).
Download-list rows also carry episode display fields. Unknown totals remain null.
`downloads stats` returns `{downloads,bytes,completed,available_bytes}`; free
space is nullable when the directory is unavailable.

`save` returns `{id,saved}`, `dismiss` returns `{id,dismissed}`, and `mark-batch`
returns `{marked}`. `settings` returns the complete per-show settings object
listed in [Podcasts](podcasts.md#per-podcast-settings-and-download-policies).
`chapters` returns `{items,total,episode_id}`; each item has
`{id,title,kind:"chapter",position_ms}`. `bookmarks` returns `{items,total}`;
items have `{id,bookmark_id,title,position_ms,kind:"bookmark"}`, where `id` is
the episode and `title` is the note. `bookmark` returns
`{id,episode_id,position_ms,note}` with the bookmark UUID as `id`;
`bookmark-edit` returns `{id,removed}`. `resume` and `queue start` share the
playback result contract. `current`, `sleep`, and relative seek controls are
interactive TUI operations; the CLI has no remote control channel into a TUI.
IDs remain the stable script interface; exact show titles and qualified
`Show::Episode` titles are accepted for interactive convenience. Ambiguous
titles fail with candidate IDs rather than choosing a match.
