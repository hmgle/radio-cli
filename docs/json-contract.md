# JSON output and process exits

**English** | [简体中文](json-contract.zh-CN.md) · [Agent Skills guide](agent-skills.md)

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
| `record` | Array containing the created recording |
| `recordings info` | Recording object; always produces JSON |
| `recordings recover` | `{warnings}` |
| `recordings remove` | `{id,removed,index_only}` |
| `recordings transcript`, `podcast transcript` | Bounded transcript page object (`id`, `kind`, `source`, `language`, `coverage`, `status`, `requested_from_ms`, `requested_to_ms`, `covered_ranges_ms`, `items`, `total`, `offset`, `limit`, `has_more`) |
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
`status: "complete"` confirms clean file finalization, not gap-free broadcast
coverage. When `--duration` or `--until` is supplied, recording objects also
record `requested_duration_ms` or `requested_until` respectively.

Standalone `record`, `recordings info`, `recordings recover`, `recordings remove`,
`recordings transcript`, and `podcast transcript` do not acquire the playback
`media.lock` and can run concurrently alongside an open TUI. Active recordings
(and local recording playback or recording transcription) hold per-recording
locks so `Engine` startup and `recordings recover` skip live recordings, and
`recordings remove` returns `recording_in_use` while a recording is active,
playing, transcribing, or awaiting recovery. `record` determines its output and
exit code strictly from its own `recording_id`; if a recording fails after
creation, `--json-v2` returns the recording ID in `error.params.recording_id`
(for example with `recording_incomplete`). Malformed `--until` timestamps fail
CLI argument parsing with `usage_error` (exit 2); additional recording codes are
`until_expired` (exit 1), `recording_exists` (exit 1), `recording_incomplete`
(exit 1), and `recording_not_transcribable` (exit 1).

Station objects include `favicon`, the catalog's optional station-logo URL.
It defaults to an empty string for older stored rows and custom stations.
Refresh the catalog with `sync` to populate existing catalog stations.

`info`, `station edit/remove/backups`, `recordings info`, and `recordings remove` always produce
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
in bytes including reserve), `subtitle_busy`, `subtitle_failed` (`detail`),
`invalid_time_range` (exit 2), and `remote_seek_unsupported` (exit 1).
All other subtitle codes exit 1. Speech inference across CLI offline ASR and
TUI speech uses a dedicated concurrency lock (concurrency 1) independent of the
model `resources.lock` and playback `media.lock`; competing inference returns
`subtitle_busy`. There is no CLI transcription stream in this version.

Subtitle translation management (`subtitles translate doctor|models list|install|verify|remove`)
also emits JSON. `subtitles translate doctor` probes the isolated internal
translation worker (`current_exe()`) without creating `translation/` and returns
`{ready,worker_ok,backend,simd_compiled,vocab_mode,models}` (where `models` is
`{"en-zh":bool,"zh-en":bool}`, `ready` is true when the worker passes and at
least one model pack is present, and the built-in portable engine reports
`backend: "scalar"`, `simd_compiled: false`, `vocab_mode: "full"`).
`subtitles translate models list` returns an array of
`{id,version,architecture,source_language,target_language,vocab_mode,download_bytes,installed_bytes,license,license_url,provenance,present}`
(`en-zh` and `zh-en`) without creating directories; `install` and `verify`
return `{id,version,vocab_mode,removed}` (`removed: false`), and `remove`
returns `{id,removed}`.
Translation error codes are `translate_settings`, `translate_model` (`id`),
`translate_integrity` (`id`, `path`), `translate_space` (`available`,
`required`), `translate_busy`, and `translate_failed` (`detail`), all exiting 1.
Translation inference uses its own concurrency lock
(`run/translation-inference.lock`), independent of speech inference,
`resources.lock`, and `media.lock`.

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
`--transcribe` checks the local speech runtime/model, reuses an existing
matching local download without acquiring `media.lock` (coordinating with
download removal and cleanup through a per-episode audio lock), acquires
`media.lock` only while downloading missing audio, and then generates captions
under the speech inference lock. TUI generation publishes partial captions while
reading bounded audio windows; CLI output remains a single final result.
CLI caption commands take an episode ID or the exact `Show::Episode` title.
TUI commands with an omitted target inherit the playing episode.

`podcast transcript ID [--from TIME] [--to TIME] [--offset N] [--limit N] [--format text|srt|vtt] [--transcribe] [--translation off|bilingual|translated] [--translation-direction auto|en-zh|zh-en] [--translate]`
and `recordings transcript ID [...]` read bounded caption slices without
modifying playback progress (`position_ms` or `completed`) or acquiring
`media.lock`. Pure reads never download episode audio or start ASR (`podcast transcript`
still fetches declared RSS VTT/SRT captions when uncached locally); missing transcripts
return `coverage: "none"` and `status: "missing"`, while corrupt cached files
return explicit errors. Covered ASR windows with no detected speech return
`status: "no_speech"`, uncovered partial or past-EOF windows return
`status: "uncovered"`, and gaps in feed or imported captions return
`status: "ok"` with empty `items` without claiming silence.
When `--translation` is omitted and `--translate` is not set, translation mode
is `"off"` and `TranscriptPage` omits all optional translation fields
(`translation_mode`, `translation_pack`, `translation_status`, and per-cue
`translation`) to keep the legacy JSON contract unchanged. When translation is
enabled (`--translation bilingual|translated` or bare `--translate`, which uses
the configured non-off mode or defaults to `"bilingual"`), `TranscriptPage` adds
optional `translation_mode` (`"bilingual"|"translated"`), nullable/optional
`translation_pack` (`"en-zh"|"zh-en"`), optional `translation_status`
(`"complete"|"partial"|"untranslated"|"unsupported"`), and optional per-cue
`translation` strings (omitted on untranslated cues, which fall back to original
text in formatted output). Passing `--translation off --translate` fails with
`usage_error` (exit 2). Translation operates strictly on `items` (the requested
page only); cache hits read `<data-dir>/translation/cache.sqlite3` without
requiring an installed model or inference lock, pure reads never create
`translation/cache.sqlite3`, and `--translate` on recordings holds a shared
`RecordingLock` and validates the on-disk audio stamp. With `--transcribe`,
podcast windowed ASR acquires the inference lock before probing remote range
support (`206` with valid `Content-Range`), reuses progressive checkpoints with
nonblocking writer locks (allowing lock-free snapshot reads), never overwrites
existing complete or imported captions, and rejects non-seekable remote URLs
with `remote_seek_unsupported` instead of downloading the whole episode. Recording
transcription accepts only stopped, decodable recordings (`complete` or
recovered `interrupted`), rejects active or recovery-pending rows with
`recording_in_use`, aligns `[from, to)` outward to uncovered 15-second windows
(with 1-second decode context; defaulting to start/EOF when a bound is omitted),
confirms past-EOF ranges as `status: "uncovered"` without starting ASR or
writing fake partial coverage, validates on-disk audio file stamps before and
during transcription, reuses incremental `.partial.json` checkpoints with
nonblocking writer locks and lock-free snapshot reads (acquiring the inference
lock only when new windows must be transcribed), promotes completed coverage to
the full cache under `data_dir`, and cleans up all complete and partial cache
files on `recordings remove`.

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
