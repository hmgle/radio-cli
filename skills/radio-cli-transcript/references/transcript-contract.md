# radio-cli Transcript Contract & Output Templates

## Transcript Query Flags (`podcast transcript` & `recordings transcript`)

| Flag | Default | Constraints & Notes |
| --- | --- | --- |
| `--from <TIME>` | omitted (`0`) | Seconds, `MM:SS`, or `HH:MM:SS[.ms]`; must satisfy `from < to` (else `invalid_time_range`, exit `2`) |
| `--to <TIME>` | omitted (EOF) | Exclusive upper bound (`cue.end_ms > from && cue.start_ms < to`). With `--transcribe`, omitting `--to` runs to EOF |
| `--offset <N>` | `0` | Zero-based pagination offset |
| `--limit <N>` | `100` | `1..=1000` cues per page — applies to `--format text\|srt\|vtt` as well as JSON! |
| `--format <FMT>` | `text` | `text`, `srt`, or `vtt` (ignored with `--json`/`--json-v2`). Each page restarts SRT numbering at `1` and emits a `WEBVTT` header |
| `--transcribe` | `false` | Opt into decoupled offline ASR (never acquires `media.lock`). Aligns `[from, to)` outward to 15-second windows plus 1s leading/trailing decode context (so `covered_ranges_ms` can extend past exact `--from`/`--to` while `items` stay filtered to `[from, to)`). Check `radio --lang en recordings transcript --help` (`"for the requested window"` vs `"for this stopped recording"`) rather than `--version` alone to confirm windowed recording ASR |
| `--translation <MODE>` | `off` (omitted) | `off`, `bilingual`, or `translated`. Omitting both `--translation` and `--translate` keeps `off` and omits all optional translation JSON fields. Without `--translate`, reads `<data-dir>/translation/cache.sqlite3` read-only (never creating it) and falls back to original text on misses |
| `--translation-direction <DIR>` | config (`auto`) | `auto`, `en-zh`, or `zh-en` |
| `--translate` | `false` | Opt into offline page-only translation for missing cues on `items`. Bare `--translate` uses the configured non-off mode or defaults to `bilingual`; `--translation off --translate` fails with `usage_error` (exit `2`). Cache hits skip the model and `translation-inference.lock` |

## `TranscriptPage` Schema (`data` under `--json-v2`)

```json
{
  "id": "ep-123",
  "kind": "episode",
  "source": "local-asr",
  "language": null,
  "coverage": "partial",
  "status": "ok",
  "requested_from_ms": 0,
  "requested_to_ms": 300000,
  "covered_ranges_ms": [[0, 180000], [600000, 900000]],
  "items": [
    { "start_ms": 12400, "end_ms": 16800, "text": "..." }
  ],
  "total": 1,
  "offset": 0,
  "limit": 100,
  "has_more": false
}
```

- `kind`: `"episode"` (`podcast transcript`) or `"recording"` (`recordings transcript`).
- `source`: `"feed" | "import" | "local-asr" | null` (`"local-asr"` for partial checkpoints; `null` when `coverage == "none"`).
- `language`: normalized nullable string (`""` and `"auto"` normalize to `null`).
- Optional translation fields (present only when translation mode is not `"off"`): `translation_mode` (`"bilingual" | "translated"`), optional `translation_pack` (`"en-zh" | "zh-en"`), optional `translation_status` (`"complete" | "partial" | "untranslated" | "unsupported"`), and optional per-cue `items[].translation`.

## `coverage` × `status` Decision Matrix

`status` depends on `total` (all cues matching `[from, to)`), not `len(items)`.
If `status == "ok"` with `items: []` and `total > 0`, `offset >= total`.
`coverage: "complete"` means the cache is complete, **not** that a single page
returned all `total` cues — always check `has_more`!

| `coverage` | `status` | Meaning | Required Agent Behavior |
| --- | --- | --- | --- |
| `complete` | `ok` (`total > 0`) | Full captions cached with matching cues | Paginate by `has_more`, verify `collected == total`, cite `[MM:SS]` |
| `complete` | `ok` (`total == 0`) | `"feed"`/`"import"` window with 0 cues | Report no caption lines in that interval (neither silence nor missing cache) |
| `complete` | `no_speech` | `"local-asr"` covered window with 0 cues | Report silence / music / no speech detected |
| `complete` | `uncovered` | `requested_from_ms >= end_ms` (past EOF) | Report past-EOF; do not suggest re-transcribing |
| `partial` | `ok` (`total > 0`) | At least one cue matched, even if part of window is uncovered | Answer from cues and compare `[requested_from_ms, requested_to_ms]` against `covered_ranges_ms` to disclose gaps |
| `partial` | `no_speech` | Requested window fully covered by partial `"local-asr"` with 0 cues | Report silence in that covered interval and note overall `coverage` is `partial` |
| `partial` | `uncovered` | `total == 0` and past EOF or not fully covered by `covered_ranges_ms` | Separate past-EOF from uncovered gaps using `covered_ranges_ms` and duration |
| `none` | `uncovered` | `--transcribe` confirmed requested range is past EOF with no prior cache | Report past-EOF; do not suggest re-transcribing |
| `none` | `missing` | No cached (or feed-supplied) captions | Report missing captions; offer `--transcribe` or `--file` import when appropriate |

## Paginated Export Rules (`text` / `srt` / `vtt`)

1. Do **not** assume `radio podcast transcript <ID> --format srt` exports the
   whole episode: default `--limit` is `100` (e.g., 101 cues outputs only 100).
2. For reliable full export:
   - Query `radio --json-v2 <podcast|recordings> transcript <ID> --limit 1000 --offset 0`,
     looping `--offset += len(data.items)` while `data.has_more == true`.
   - Confirm `collected.len() == data.total` (and disclose `coverage`/`covered_ranges_ms`
     if `partial`).
   - Format the merged cue list with continuous SRT indices (`1..=N`) or a
     single `WEBVTT` header at the top of the file.

## Caption & Speech CLI Matrix

| Action | Command (`radio --json-v2 ...`) | Output `data` | Locks |
| --- | --- | --- | --- |
| Read podcast transcript | `podcast transcript <ID> [QUERY]` | `TranscriptPage` | None (lock-free `.partial.json` snapshot; fetches declared feed VTT/SRT if uncached) |
| Windowed podcast ASR | `podcast transcript <ID> --from T --to T --transcribe` | `TranscriptPage` | `.partial.lock` (nonblocking) + `InferenceLock` (when uncovered windows exist) + shared `EpisodeAudioLock` (if downloaded). No `media.lock`. |
| Fetch/count captions | `podcast subtitles <ID>` | `{id, segments}` | None |
| Import VTT/SRT | `podcast subtitles <ID> --file <PATH>` | `{id, segments}` | Full cache `.lock` (`Replace`) |
| Whole-episode podcast ASR | `podcast subtitles <ID> --transcribe` | `{id, segments}` | `InferenceLock` + shared `EpisodeAudioLock`; acquires `media.lock` **only** if missing audio must be downloaded |
| Read recording transcript | `recordings transcript <ID> [QUERY]` | `TranscriptPage` | None (lock-free snapshot of complete or `.partial.json` cache) |
| Offline recording ASR | `recordings transcript <ID> [QUERY] --transcribe` | `TranscriptPage` | Shared `RecordingLock` (coexists with `recordings play`) + nonblocking `.partial.lock` + `InferenceLock` (only when inference is needed). No `media.lock`. Windowed on v0.16.0+; whole-recording on v0.15.0. |
| Speech doctor / setup / models | `subtitles doctor\|setup\|models list\|install\|verify\|remove` | JSON object/array | `resources.lock` (shared for read/verify, exclusive for setup/install/remove) |
| Translation doctor / models | `subtitles translate doctor\|models list\|install\|verify\|remove` | JSON object/array | `translation/resources.lock` (pure-read `doctor`/`models list` never create `translation/`) |

## Speech Model Presets

| Model ID | Approx. Size (incl. VAD) | Notes |
| --- | --- | --- |
| `sensevoice-small-int8` | ~240 MB | Default; zh/yue/en/ja/ko with punctuation + ITN |
| `sensevoice-small-yue-int8` | ~242 MB | Cantonese-only legacy preset (no punctuation/ITN) |
| `qwen3-asr-0.6b-int8` | ~988 MB + VAD | Broader multilingual recognition; higher RAM/disk |

Supported local ASR platforms: Linux glibc `x86_64`, macOS `x86_64`, macOS `arm64`.

## Subtitle & Transcript Error Codes

| `error.code` | Exit | Params | Meaning & Action |
| --- | --- | --- | --- |
| `invalid_time_range` | `2` | — | `--from >= --to`; fix bounds |
| `subtitle_busy` | `1` | — | `InferenceLock` or `.partial.lock` held by TUI speech or another CLI ASR job; wait instead of killing TUI |
| `remote_seek_unsupported` | `1` | — | Remote podcast enclosure lacks HTTP `206` + valid `Content-Range`; offer `podcast download <ID>` first |
| `recording_in_use` | `1` | — | Recording is active, `finalizing`, `recovery_pending`, or holds exclusive `RecordingLock` |
| `recording_not_transcribable` | `1` | `id`, `status` | Recording not `complete`/`interrupted` or audio file missing/empty |
| `subtitle_runtime` / `subtitle_model` / `subtitle_integrity` / `subtitle_platform` / `subtitle_space` / `subtitle_settings` | `1` | `id`/`path`/`platform`/`available`/`required` | Speech setup, model, SHA-256, platform, disk space, or `[subtitles]` config failure |
| `translate_settings` / `translate_model` / `translate_integrity` / `translate_space` / `translate_busy` / `translate_failed` | `1` | `id`/`path`/`available`/`required`/`detail` | Offline translation settings, missing/corrupt pack, disk space, inference contention, or worker failure |
| `usage_error` | `2` | `detail` | Conflicting flags such as `--translation off --translate` |
| `subtitle_failed` | `1` | `detail` | Corrupt complete/partial cache or worker error (never treat as `missing`) |
| `podcast_failed` | `1` | `detail` | Missing episode, ambiguous title, invalid VTT/SRT, changed enclosure, or download busy |
| `media_busy` | `4` | — | Only possible on `podcast subtitles --transcribe` when missing audio must be downloaded while TUI holds `media.lock` |

## Output Templates

- **Excerpt Recap:** Source + window `[from–to]`, Coverage (`<coverage>` / `<source>` / `<status>` + gaps if partial), 2–4 sentence summary, `[MM:SS]` quotes.
- **Full Notes:** Metadata (title, show/station, duration, `source`, `coverage`), 3–5 bullet TL;DR, `[MM:SS]` timeline sections, entities/references, and explicit gaps or recording `reconnects > 0` caveats.
