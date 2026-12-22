# radio-cli Transcript Contract & Output Templates

## Transcript Query Parameters

Both `radio podcast transcript <ID>` and `radio recordings transcript <ID>`
accept the same query flags:

| Flag | Default | Constraints & Notes |
| --- | --- | --- |
| `--from <TIME>` | omitted (start) | Seconds, `MM:SS`, or `HH:MM:SS[.ms]`; must satisfy `from < to` (else `invalid_time_range`, exit `2`) |
| `--to <TIME>` | omitted (end) | Exclusive upper bound for window overlap (`cue.end_ms > from && cue.start_ms < to`). With `podcast transcript --transcribe`, omitting `--to` transcribes to EOF |
| `--offset <N>` | `0` | Zero-based item offset for pagination |
| `--limit <N>` | `100` | `1..=1000` cues per page |
| `--format <FMT>` | `text` | `text`, `srt`, or `vtt` (used only when `--json` / `--json-v2` is not passed) |
| `--transcribe` | `false` | Explicitly opt into decoupled offline ASR (never acquires `media.lock`) |

## `TranscriptPage` JSON Schema (`data` under `--json-v2`)

```json
{
  "id": "ep-123",
  "kind": "episode",
  "source": "local-asr",
  "language": "auto",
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

Field notes:
- `kind`: `"episode"` for `podcast transcript`, `"recording"` for
  `recordings transcript`.
- `source`:
  - Complete cache (`coverage == "complete"`): `"feed"` (RSS
    `<podcast:transcript>` VTT/SRT), `"import"` (user-imported VTT/SRT), or
    `"local-asr"` (finished offline/progressive ASR).
  - Partial checkpoint (`coverage == "partial"`): `"local-asr"`.
  - Missing (`coverage == "none"`): `null`.
- `language`: normalized nullable string (empty and `"auto"` normalize to
  `null` in `TranscriptPage`).

## `coverage` × `status` Decision Matrix

`status` is computed from `total` (matching cues in `[from, to)`), **not**
`len(items)`. If `status == "ok"` with `items: []` and `total > 0`, your
`offset >= total` — fix pagination rather than claiming an empty window.

| `coverage` | `status` | Meaning | Required Agent Behavior |
| --- | --- | --- | --- |
| `complete` | `ok` (`total > 0`) | Full captions cached with matching cues | Answer/summarize normally with `[MM:SS]` citations (re-check `offset < total` if `items` is empty). |
| `complete` | `ok` (`total == 0`) | Covered window for `source: "feed"` or `"import"` containing 0 cues | Report that full captions exist and contain no caption lines in that interval (do **not** claim silence or missing cache). |
| `complete` | `no_speech` | `source: "local-asr"` covered the window and detected no speech | Report silence / music / no speech detected. |
| `complete` | `uncovered` | `requested_from_ms >= end_ms` (past EOF) | Report that the requested start time is past the end of the episode/recording; do **not** suggest re-transcribing. |
| `partial` | `ok` (`total > 0`) | At least one cue matched, **even if only part of the requested window is covered** | Answer from returned cues **and** compare `[requested_from_ms, requested_to_ms]` against `covered_ranges_ms` to disclose any uncovered gaps. |
| `partial` | `no_speech` | Requested window is fully covered by a partial `local-asr` checkpoint with 0 cues | Report silence / no speech detected in that covered interval, and note overall `coverage` is `partial`. |
| `partial` | `uncovered` | `total == 0` and requested window is past EOF or not fully covered by `covered_ranges_ms` | Check `covered_ranges_ms` and duration first: if past EOF, report past-EOF; otherwise report the uncovered gap alongside cached ranges and offer `--transcribe` (if authorized) or VTT/SRT import. |
| `none` | `missing` | No cached transcript exists (and for podcasts, no supported feed transcript was available) | Report clearly that no captions are cached; offer `--transcribe` or `--file` import when appropriate. |

## Caption & Speech CLI Command Matrix

| Action | Command (`radio --json-v2 ...`) | Output `data` | Locks Acquired |
| --- | --- | --- | --- |
| Read podcast transcript | `podcast transcript <ID> [--from T] [--to T] [--offset N] [--limit N]` | `TranscriptPage` | None (lock-free snapshot read on `.partial.json`; fetches feed VTT/SRT if declared & uncached) |
| Windowed offline podcast ASR | `podcast transcript <ID> --from T --to T --transcribe` | `TranscriptPage` | `InferenceLock` (concurrency 1) + nonblocking `.partial.lock` + shared `EpisodeAudioLock` (if local download exists). Never acquires `media.lock`. |
| Fetch/count podcast captions | `podcast subtitles <ID>` | `{id, segments}` | None |
| Import podcast VTT/SRT | `podcast subtitles <ID> --file <PATH>` | `{id, segments}` | Full cache `.lock` (`OverwritePolicy::Replace`) |
| Whole-episode podcast ASR | `podcast subtitles <ID> --transcribe` | `{id, segments}` | `InferenceLock` + shared `EpisodeAudioLock`; acquires `media.lock` **only** if missing local audio must be downloaded first |
| Read recording transcript | `recordings transcript <ID> [--from T] [--to T] [--offset N] [--limit N]` | `TranscriptPage` | None |
| Offline recording ASR | `recordings transcript <ID> --transcribe [...]` | `TranscriptPage` | Shared `RecordingLock` + `InferenceLock` (never acquires `media.lock`) |
| Check speech readiness | `subtitles doctor` | `{runtime, model, ready}` | Shared `resources.lock` |
| Setup Python 3.12 runtime | `subtitles setup` | `{runtime, ready}` | Exclusive `resources.lock` |
| List speech models | `subtitles models list` | `[{id, bytes, license, license_url, present}]` | Shared `resources.lock` (size/type check only) |
| Install/repair model + VAD | `subtitles models install <ID>` | `{id, removed: false}` | Exclusive `resources.lock` (resumable `.part` + SHA-256) |
| Verify model + VAD SHA-256 | `subtitles models verify <ID>` | `{id, removed: false}` | Shared `resources.lock` |
| Remove model (keeps VAD) | `subtitles models remove <ID>` | `{id, removed: true}` | Exclusive `resources.lock` |

## Speech Model Presets

| Model ID | Approx. Size (incl. VAD) | Languages / Notes |
| --- | --- | --- |
| `sensevoice-small-int8` | ~240 MB | Default; Mandarin, Cantonese, English, Japanese, Korean; emits punctuation + ITN |
| `sensevoice-small-yue-int8` | ~242 MB | Cantonese-only WenetSpeech-Yue fine-tune (legacy compatibility; no punctuation/ITN) |
| `qwen3-asr-0.6b-int8` | ~988 MB + VAD | Broader multilingual recognition; higher disk and RAM footprint |

Supported local ASR runtime platforms: Linux glibc `x86_64`, macOS `x86_64`,
and macOS `arm64` (pure musl Linux is unsupported).

## Subtitle & Transcript Error Codes

| `error.code` | Exit | Params | Meaning & Agent Action |
| --- | --- | --- | --- |
| `invalid_time_range` | `2` | — | `--from >= --to` | Fix time bounds so `from < to` |
| `subtitle_busy` | `1` | — | Cross-process `InferenceLock` (or `.partial.lock`) is held by TUI speech or another CLI ASR job | Report that speech recognition is busy; wait or retry later without killing the user's TUI |
| `remote_seek_unsupported` | `1` | — | Remote enclosure did not return HTTP `206` with valid `Content-Range` for windowed ASR | Offer to download the episode first (`radio podcast download <ID>`), then run offline ASR |
| `recording_in_use` | `1` | — | Recording is active, `finalizing`, or `recovery_pending` | Wait for recording to stop or run `recordings recover` first |
| `recording_not_transcribable` | `1` | `id`, `status` | Recording is not `complete`/`interrupted` or audio file is missing/empty | Inspect `recordings info <ID>` |
| `subtitle_runtime` | `1` | — | Isolated speech runtime missing or broken | Offer to run `radio subtitles setup` (with user consent) |
| `subtitle_model` | `1` | `id` | Unknown or uninstalled model preset | Check `subtitles models list`; offer `subtitles models install <ID>` |
| `subtitle_integrity` | `1` | `id`, `path` | SHA-256 verification failed or file corrupted | Offer `subtitles models verify <ID>` / reinstall |
| `subtitle_platform` | `1` | `platform` | Host OS/arch/libc unsupported for local speech runtime | Explain platform limitation; rely on feed/imported VTT/SRT |
| `subtitle_space` | `1` | `available`, `required` | Insufficient free disk space (bytes, incl. 64 MiB reserve) | Report required vs. available bytes |
| `subtitle_settings` | `1` | — | Invalid `[subtitles]` config | Check `config.toml` `[subtitles]` section |
| `subtitle_failed` | `1` | `detail` | Corrupt transcript cache or worker failure | Report detail honestly; never treat corrupt cache as `missing` |
| `podcast_failed` | `1` | `detail` | Episode not found, ambiguous title, invalid VTT/SRT, enclosure changed, or download busy | Inspect `detail`; resolve exact episode UUID |
| `media_busy` | `4` | — | Only possible on `podcast subtitles --transcribe` when missing audio must be downloaded while TUI holds `media.lock` | Use windowed `podcast transcript --from ... --to ... --transcribe` instead, or wait for TUI to close |

## Structured Output Templates

### A. Time-Window Excerpt / Recap
- **Source**: `<Show> — <Episode>` (or `<Station> · <Recording ID>`) · window `[from–to]`
- **Coverage**: `<coverage>` (`<source>`, `status: <status>`) — list uncovered sub-ranges if `partial`
- **Summary**: 2–4 concise sentences answering the question
- **Key Quotes**: `[MM:SS]` verbatim or lightly cleaned excerpts

### B. Full-Episode / Recording Notes
- **Metadata**: Title, Show/Station, Duration, Transcript `source` & `coverage`
- **TL;DR**: 3–5 crisp bullets
- **Timeline Breakdown**: `[MM:SS]` topic heading + key takeaways
- **Entities & References**: People, papers, repositories, books, or tools mentioned with `[MM:SS]`
- **Gaps / Caveats**: Disclose uncovered ranges (`partial`) or recording `reconnects > 0`
