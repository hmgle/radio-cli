# Changelog

## 0.18.0 — 2026-12-25

- Add optional offline English ↔ Chinese translation for podcast subtitles in the TUI and for `podcast transcript` and `recordings transcript` queries and exports. Choose bilingual or translated text and switch back to the original at any time.
- Install a translation pack explicitly with `radio subtitles translate models install en-zh` or `zh-en`. Translation runs locally in an isolated worker. It needs no Python runtime and never downloads models automatically.
- Reuse translated cues across CLI and TUI sessions, including during progressive transcription. Keep the original text available when a translation is missing, and reject outdated results when the audio or subtitles change.
- Improve offline SenseVoice sentence breaks and preserve speech across overlapping transcription windows. Add an optional `high-recall` voice activity profile for short utterances with `sensevoice-small-int8`.

### Compatibility

- Translation is off by default. Existing transcript queries retain their JSON format unless translation is requested. Live radio translation is not included.
- The main database stays at schema v11. Translations use a separate cache. Source builds still require Rust 1.89 or newer.

## 0.17.0 — 2026-12-25

- Add optional delayed live radio subtitle synchronization (`subtitles.sync = "off" | "delayed"`,
  default `"off"`, with `subtitles.sync_delay_secs` configurable from `4` to `20` seconds,
  default `8`) and TUI session controls (`:subtitles sync [delayed|off|toggle]`,
  `:set subtitles.sync off|delayed`, and `:set subtitles.sync_delay_secs 4-20`).
- Isolate playback and speech recognition over a single FFmpeg 48 kHz stereo PCM
  decode feeding a bounded non-blocking ring buffer: `mpv` plays from a delayed
  read cursor while local ASR independently downsamples to 16 kHz mono and runs
  ahead in absolute-frame timestamps, so model loading, inference contention,
  restarts, or worker failures never stall audio or recordings.
- Support bounded timeshift pause (~60 s pause headroom above the configured
  delay): resuming within the window continues cleanly from the paused position;
  buffer overflow explicitly notifies the user, resets playback to the configured
  delay behind live, and prunes stale captions while keeping the warmed speech
  worker active.
- Preserve delayed ICY `StreamTitle` updates on the single FFmpeg connection
  (aligned to playback progress when reliable, with automatic fallback to the
  station name when a stream emits burst probe titles at frame 0 or omits ICY
  titles), and preserve pause/mute intent without audio leakage across mode
  switches and overflow player swaps.
- Fix VAD short-chunk timeline drift in the speech worker by accumulating exact
  512-sample windows across arbitrary chunk boundaries with gap-safe resets and
  single EOF tail padding, scale synchronized VAD segmentation caps to leave
  margin within shorter delays, bound pending synced caption queues, preserve
  real worker failure diagnostics during pre-buffering/pause/overflow, and show
  model loading status when playback starts before a cold speech model is ready.
- Update English and Chinese documentation (`README.md`, `README.zh-CN.md`,
  `docs/configuration.md`, `docs/configuration.zh-CN.md`, `config.example.toml`)
  for delayed live subtitle synchronization.

### Compatibility

- The database schema remains v11 and source builds require Rust 1.89 or newer.
- Existing configurations keep direct live radio playback by default
  (`subtitles.sync = "off"`).

## 0.16.1 — 2026-12-22

- Fix premature EOF truncation in windowed offline ASR (`podcast transcript
  --transcribe`, TUI progressive podcast captions, and `recordings transcript
  --transcribe`), notably affecting HE-AACv2 and AAC M4A audio under FFmpeg 9:
  add a 2-second input-seek preroll backoff while keeping output `-ss` exact,
  and verify any short read with a bounded EOF probe before accepting
  `end_ms` (retrying once with a 10-second preroll when audio continues or
  contradicts known coverage).
- Prevent partial cache poisoning and out-of-order coverage loss: reject
  contradictory short/empty reads against committed windows, segments,
  confirmed `end_ms`, and in-flight probe observations without overwriting
  completed windows; tighten `confirm_eof_at` tail tolerance to 2 ms; require
  exact window count in `windows_complete`; replay journal `end_ms` entries
  directly (including `None`); persist confirmed `end_ms` in complete podcast
  caches; and promote TUI progressive captions only once all windows are
  covered.
- Tag new windowed ASR partial caches with `:v2` so legacy pre-`0.16.1`
  partials remain readable for pure queries while `--transcribe` cleanly
  rebuilds them without failing on previously poisoned `end_ms` bounds; keep
  existing complete, feed, and user-imported caches untouched. Document
  explicit full-episode cache rebuild with `radio podcast subtitles EPISODE_ID
  --transcribe` in the English and Chinese podcast guides.
- Fix `subtitles setup` compatibility with older `uv` releases (such as `uv
  0.6.6`) by falling back to `--python-preference only-managed` when
  `--managed-python` is rejected as an unexpected argument.

### Compatibility

- The database schema remains v11 and source builds require Rust 1.89 or newer.
- Existing complete `local-asr`, feed, and imported caption caches remain
  directly readable without migration; polluted `local-asr` podcast caches
  created by `0.16.0` can be rebuilt explicitly with `radio podcast subtitles
  EPISODE_ID --transcribe`.

## 0.16.0 — 2026-12-22

- Add windowed offline ASR and incremental `.partial.json` caching for stopped
  recordings (`recordings transcript <ID> --transcribe`): align `[from, to)`
  outward to 15-second windows with 1-second decode context, decode and
  transcribe only uncovered windows, promote to the complete v1 cache once all
  windows are covered, and clean up all derived cache/lock files on
  `recordings remove`.
- Harden recording windowed ASR semantics and locking: keep shared
  `RecordingLock` coexistence with `recordings play`, acquire `InferenceLock`
  only when uncovered windows need inference, avoid `media.lock`, detect
  past-EOF requests (including Ogg Vorbis/Opus/MP3/ADTS intra-window EOF via
  hybrid `-copyts -start_at_zero` seeking) as `coverage: "none"` /
  `status: "uncovered"` without starting a speech worker, validate on-disk
  audio file stamps across runs and during inference while keeping read-only
  cached queries working if the audio file was moved, handle complete/partial
  promotion races safely, and reject corrupt partial caches explicitly.
- Add the official Agent Skills suite (`skills/radio-cli-recording`,
  `skills/radio-cli-transcript`, `skills/radio-cli-library`, and
  `skills/README.md`) plus bilingual guides (`docs/agent-skills.md`,
  `docs/agent-skills.zh-CN.md`), bundled in release archives and verified by
  offline CLI contract, scheduler-template, and link/anchor tests.
- Update English and Chinese user guides (`README*.md`, `docs/recording*.md`,
  `docs/podcasts*.md`, `docs/configuration*.md`, `docs/troubleshooting*.md`,
  `docs/json-contract*.md`) for concurrent workflows and windowed recording
  transcription, and fix requirements badge anchors in both READMEs.

### Compatibility

- The database schema remains v11 and source builds require Rust 1.89 or newer.
- Existing complete v1 recording transcript caches remain directly readable
  without migration.

## 0.15.0 — 2026-12-19

- Add non-intrusive concurrent recording and per-recording locking: standalone
  `record`, `recordings info/recover/remove/transcript`, and `podcast transcript`
  no longer acquire `media.lock` and can run alongside an open TUI. Active
  recordings, local recording playback, and recording transcription coordinate
  via `RecordingLock` so concurrent removal reports `recording_in_use` while
  unrelated recordings remain accessible. Support wall-clock `--until`
  deadlines, insert-only recording creation, and `recording_id` propagation in
  results and error payloads.
- Add bounded read-only transcript queries and decoupled offline ASR: query
  podcast and recording transcripts with pagination and coverage metadata,
  validate remote HTTP `206` / `Content-Range` responses before ranged ASR,
  surface corrupt caches explicitly, and isolate speech inference and audio
  access with `InferenceLock`, `EpisodeAudioLock`, nonblocking `.partial.lock`,
  and overwrite-safe concurrent import policies.
- Fix queued stop commands being overtaken by earlier queued starts (#97):
  replace dual-channel polling with a condvar-backed command queue that
  invalidates and evicts older playback/recording starts on `Stop` and
  `RecordStop` while preserving newly submitted starts and unrelated order.
- Fix delayed mpv volume observations corrupting absolute volume requests (#98):
  send absolute `set_property volume` commands, separate requested volume from
  asynchronous backend observations, avoid mutating state/preferences on failed
  IPC writes, and apply volume changes requested during player startup.
- Monitor free disk space while recording (#101): check the actual destination
  filesystem every 2 seconds against `recording_min_free_mb` plus bounded
  headroom, enforce at least the runtime stop threshold during preflight, stop
  FFmpeg gracefully on low space or repeated check failures, persist
  `recovery_pending` before writing the sidecar while preserving the original
  stop reason, and align English and Chinese messages and guides.
- Update `serde_json` from 1.0.154 to 1.0.157 (`RUSTSEC-2026-0649`,
  `RUSTSEC-2026-0650`, `RUSTSEC-2026-0659`) and `serde`, `serde_core`, and
  `serde_derive` from yanked 1.0.229 to 1.0.230.

### Compatibility

- The database schema remains v11 and source builds require Rust 1.89 or newer.
- New recording metadata fields (`requested_duration_ms`, `requested_until`)
  and `recording_min_free_mb` runtime enforcement remain compatible with
  existing v11 databases and configurations.

## 0.14.1 — 2026-12-06

- Accelerate large-catalog queries and TUI rendering: add idempotent SQLite
  indexes for votes sorting, custom stations, country-sorted browsing,
  unfinished recordings and continue-listening episodes; use O(1) rowid
  rejection sampling for `random`, bounded top-K index probes for broad early
  pages, SARGable UTF-8 range scans for facet prefix completions, single-JOIN
  podcast library queries, skip-unchanged feed refreshes, and ASCII/scanline
  fast paths for text cleaning, URL wrapping and map rasterization.
- Fix edge-case panics and overflow bugs: multibyte UTF-8 whitespace before
  `Tab` completion, narrow-terminal grapheme merging in details rendering,
  `usize` page-number overflow on large offsets, `u64` progressive subtitle
  window overflow, and `wrap_words` gap width overflow.
- Tighten input validation, sanitization and redaction: reject control
  characters in URLs, anchor directory host checks to exact or dot-delimited
  suffixes, scope nested-URL credential redaction accurately, sanitize TUI
  source labels, strip XML 1.0 control characters on OPML export, and require
  ASCII digits in transcript timestamps.
- Fix TUI and playback edge cases: support `Ctrl-f`/`Ctrl-y` scrolling and
  reconcile filtered selection in podcast views, restore previous state when
  `:search`, station creation or podcast loads fail, guard `Jump` when idle,
  accept `+` duration prefixes in sleep timers, stop repeated SQLite writes
  for already-completed episodes, block subtitle toggles while downloading,
  ensure strictly increasing sub-millisecond speech timestamps, and match
  multi-epoch subtitle history accurately.
- Deduplicate shared file, storage, engine, podcast, speech and TUI helpers
  and reduce cross-module dependency cycles.
- Add deterministic property-based test suites covering historical bug domains,
  Z3 invariant proofs, finite-state protocol models and opt-in release
  benchmarks.
- Update `pin-project-lite` from the yanked 0.2.17 release to 0.2.19.

### Compatibility

- The database schema remains v11 and source builds require Rust 1.89 or newer.
- Opening an existing v11 database adds the new lookup and sorting indexes
  automatically without changing the schema version; 0.14.0 remains able to
  open the database.

## 0.14.0 — 2026-12-02

- Open a podcast feed or Xiaoyuzhou episode link with `radio URL` in the TUI,
  or use `radio play URL` for foreground playback. Feeds play in feed order
  without a subscription. Use `--no-probe` with single-use audio links.
- Protect unrelated files when resuming, replacing or removing podcast audio.
  Interrupted downloads use private staging directories. New audio respects
  the process umask. A retry can recover a verified publication after a
  database write fails, including on filesystems without extended attributes.
- Deliver mpv’s final audio-device error when its IPC connection closes,
  so a device failure does not trigger a stream retry.
- Honor pause and cancel during foreground download retries. Preserve queue
  edits during playback and apply the same progress rules to single and
  batch episode updates. Save incremental caption progress after each window.
- Read paginated exports from one SQLite snapshot. OPML overwrites are atomic
  and preserve access permissions. Large podcast libraries load subscription
  details by page and batch download scheduling queries.
- Check catalog shrinkage against the snapshot being replaced, keep diagnostics
  when publication fails, and accept complete catalogs at the configured limit.
  Enforce media probe timeouts even when child processes keep output pipes open.
- Update `rustix` for RUSTSEC-2026-0486 and replace unmaintained dependencies.

### Compatibility

- The database schema remains v11 and source builds require Rust 1.89 or newer.
- Public `<episode>.part` files from earlier versions are left in place.
  Resume starts a fresh transfer. When an outdated audio file's ownership
  cannot be verified, the new download uses a separate path.
- Existing partial caption checkpoints can be resumed. Once updated by
  0.14.0, those checkpoints require the new reader to resume generation.

## 0.13.1 — 2026-11-23

- Show queue membership, author and download status in podcast queue rows.
  Moving an episode from a filtered view now moves it one place in the full queue.
- Use the same offline availability check for playback, episode lists and the
  downloaded filter. Missing or outdated files can be downloaded again.
- Refresh podcast file status in the background. Online-only pages stay
  responsive when a download disk stalls, and refreshing or leaving a page
  cancels its SQLite scan. Filtered collections check only matching files.
- Show the underlying cause of podcast connection errors while protecting
  credentials. Use the episode date index for paginated listings.
- Update `url` to 2.5.9 for RUSTSEC-2026-0592.

### Compatibility

- Opening a database migrates it to schema v11 to index podcast episode order.
  Version 0.13.0 and earlier cannot reopen the upgraded database. To retain the
  option of downgrading, close radio-cli and back up the entire data directory
  before upgrading.

## 0.13.0 — 2026-11-19

- Fix Enter doing nothing on Apple podcast search results. Convert the
  directory's media type into an actionable TUI row so results open their RSS
  preview and can be confirmed or revisited with Esc.

- Add podcast discovery with regional charts, 19 categories and random chart
  candidates in the CLI and TUI. Press D to discover and R to shuffle a chart.
  Resolve public feeds on selection, show known subscriptions, and keep directory
  refreshes in their current context with caching and rate-limit feedback.
- Restore podcast search, chart and preview results with their cursor and scroll
  on Esc, including after jumping to playback. Show playback state on the parent
  podcast independently of the user's selection.

- Add saved episodes, inbox and history views, bookmarks, chapters and
  per-show listening preferences. Restore the current episode across browsing
  views and keep failed browse requests from leaving the list loading.

- Generate TUI podcast captions incrementally from seekable audio windows.
  Publish each segment immediately, prioritize the playing position after seeks,
  keep the model warm, and resume saved partial coverage after cancellation.
  Full episode downloads are no longer required for TUI generation.

- Add podcast action menus for the playing or selected episode. Default common
  TUI commands to the player, show titles instead of IDs in download lists,
  and offer explicit local caption generation.
  Keep caption tasks running while browsing and bind imports to their named
  episode even when playback advances.

- Synchronize podcast VTT/SRT captions to playback, including resume, seeking,
  pause and speed changes. Fetch feed captions, import local files, or generate
  and cache speech segments from downloaded episodes using local models.
- Display wrapped subtitles with context in Details, highlight the active
  segment, and support manual scrolling, follow mode and an information toggle.
  Reduce the bottom subtitle strip to one status row.
- Restore the previous panel focus on Esc after locating the playing episode.
  Preserve the chosen view and caption reading mode across podcast navigation
  and Alt+Left/Right seeks. New playback sessions restore following.
- Label manual caption reading in Details and the bottom strip. Keep the
  shortcut to resume following visible on narrow terminals and show failures
  first when captions fail.

- Extract artist and track names from RadioInfo XML carried by HLS/ID3 or
  ICY streams, including Cidade. Use readable titles in playback and recording
  metadata while retaining station announcements and partial track names.
- Update bundled SQLite to 3.54.1 for RUSTSEC-2026-0459.

### Compatibility

- Building from source now requires Rust 1.89 or newer.
- Opening a database migrates it to schema v10, adding listening-library tables
  and revision tracking while preserving existing subscriptions, progress,
  downloads and queues. Version 0.12.0 and earlier cannot reopen the upgraded
  database. To retain the option of downgrading, close radio-cli and back up
  the entire data directory before upgrading.

## 0.12.0 — 2026-11-08

- Add public RSS/Atom podcast subscriptions, Apple directory search and feed
  discovery, episode progress and seeking, offline downloads with validated
  resume, an explicit listening queue, OPML exchange, and playback speed.
  Expose podcast commands in the CLI and TUI with English and Chinese messages.
  Keep finite episode completion separate from live radio reconnection.
- Restore the last episode and its page without autoplay in selection mode,
  or resume playback with the existing playback resume setting. Keep podcast
  subscriptions, progress, history, speed and queue independent of live radio.
- Validate partial response ranges and download media fingerprints, retain
  incomplete transfers for explicit resume, and replace outdated downloads
  only when downloading again. Keep queue changes and completion atomic while
  saving session progress and advancing playback away from media controls.
- Include English and Chinese podcast guides in release archives.

### Compatibility

- Existing databases migrate atomically to schema v9 on first open, adding
  podcast subscriptions, episodes, progress, history, downloads and queue
  tables. Earlier binaries, including 0.11.1, cannot open an upgraded database.
  Close radio-cli and back up the data directory before upgrading if you need
  to retain the option of downgrading.
- Public RSS 2.0 and Atom HTTP(S) audio feeds are supported. Private accounts,
  paid-content access and platform account synchronization are not supported.
  Playback and downloads still require external mpv, FFmpeg and ffprobe.

## 0.11.1 — 2026-11-06

- Accept Hong Kong and Macao short-name prefixes (`香港`, `澳门`, `香`, `澳`)
  in country filter candidates and `countries --prefix`, keeping full Chinese
  display names, country codes, and station counts.
- Match country filter candidates by code or Chinese-name prefix, including
  single characters, in the TUI and `countries --prefix`. Keep country codes
  and station counts in the results and apply limits after matching.

## 0.11.0 — 2026-11-01

- Keep TUI volume preferences and playback history off the media thread,
  coalescing preference updates for up to 250 ms and flushing queued changes
  during normal shutdown. Report terminal writer failures and finish cleanup
  even when persistence fails; report continuous database lock contention after
  thirty seconds and reject further queued updates. During shutdown, use the
  separate cleanup deadline for flush retries. Report writer thread panics as
  terminal failures without waiting for the cleanup deadline.
- Preserve the normal five-second lock wait for favorites, custom stations,
  refreshed stream metadata, and recording index writes. These operations may
  still wait briefly during catalog publication; background session writes
  use a separate connection with a 100 ms lock wait and retries.
- Interrupt superseded list, position, and facet queries while they run.
  Invalidate list caches only for relevant content changes, keeping random
  pages stable when preferences or unrelated library data change.
- Publish catalog snapshots by updating changed stations and facet counts,
  retaining indexes for unchanged data. Drive history queries from the bounded
  playback log and use an index for recording-library date ordering.
- Share typed station commands and diagnostics between CLI and TUI.

### Compatibility

- Existing databases migrate atomically to schema v8 on first open. Upgrading
  from v6 adds `content_revisions`, twelve revision triggers across stations,
  favorites, history, and recordings, and the `recording_started` expression
  index. Binaries supporting schema v6 or earlier cannot open an upgraded
  database; keep a pre-upgrade copy if downgrade support is needed.
- Rust library API: `Engine` no longer dereferences to `Session`, and `Session`
  is private. Replace field reads with `status()`, `config()`, `store()`,
  `subtitles()`, and `playback_failed()`. These return read access; mutate
  playback through `Engine` methods instead of changing session fields.
- Replace mutable store access through `Engine` with `toggle_favorite()` and
  `change_station(StationCommand::{Add, Edit, Remove, Backups})`. Directory
  operations are available through `bootstrap()`, `sync()`,
  `sync_with_policy()`, `refresh_station()`, and `report_click()`; directory
  calls perform blocking I/O. `refresh_station()` fetches metadata without
  persisting it. `Store::list_revision()` exposes an opaque list cache key;
  `Store::revision()` remains connection activity for diagnostics only.
- Abrupt termination can lose queued TUI preferences or recent playback-history
  entries. Sustained database lock contention also leaves queued changes unsaved
  and reports a terminal writer failure after thirty seconds; session persistence
  stays unavailable until the TUI is restarted. Normal shutdown attempts to flush
  pending changes within its cleanup budget and reports failure if they cannot
  be saved.

## 0.10.0 — 2026-10-31

- Add offline world-map exploration to the TUI. Open **Explore** in Sources or
  run `:explore`; wide terminals show the map beside the station list, and
  narrow ones focus it with `6`. Click a map cell to list its stations, move the
  cursor with arrows or `hjkl`, zoom with `z` / `Z` up to 8×, zoom the wheel
  around the pointer, return to the world with `0`, and press `Enter` to focus
  the results. `:focus` accepts `map` beside the existing panels.
- Render the map from the bundled public-domain Natural Earth 110m land outline
  without online tiles. Keep the fine Braille dots — up to eight subpixels per
  terminal cell — and color them by station density: blue, teal, amber, and red
  mark 1–9, 10–49, 50–199, and 200+ stations per cell, with a legend under the
  map. Stations in empty sea cells use a single dot, the selected cell uses a
  large circle that keeps its density color, and monochrome mode underlines
  station cells without colors.
- Browse stations without coordinates by country/region with `c` in Explore,
  returning to the map with `Esc`. Clearing search and filters keeps the
  selected map cell.
- Store station coordinates and expose them as nullable `geo_lat` and
  `geo_long` in JSON station objects; existing fields are unchanged.
- Keep the map responsive: interactive queries preempt in-progress map reads,
  filtered geographic queries use the new spatial index, and coordinates are
  computed once per write.

### Compatibility

- Existing databases migrate atomically to schema v6 on first open, adding the
  coordinate columns, a partial spatial index, and a geographic revision
  counter, and backfilling coordinates from stored station JSON. Older binaries
  cannot open the upgraded database; keep a pre-upgrade copy if downgrade
  support is needed.
- Existing catalogs carry no coordinates until `radio sync` runs, so the map
  starts empty. The map uses only complete, valid coordinate pairs and never
  infers locations; stations without coordinates stay reachable through the
  country chooser, Favorites, and the list.
- Geographic metadata comes from station submissions and may be inaccurate.
  Small islands and enlarged coastlines are simplified in the bundled outline.

## 0.9.2 — 2026-10-29

- Render TUI artwork with native Sixel in compatible tmux sessions, using the
  attached client's features and pixel cell size without enabling passthrough.
  Require the server's Sixel build flag (tmux 3.6+) and retry failed queries once.
  Keep Unicode half blocks on older tmux versions, when detection fails, or
  when Sixel is unavailable.

## 0.9.1 — 2026-10-28

- Add the upstream SenseVoice Small preset `sensevoice-small-int8` and make it
  the default subtitle model, with punctuation, inverse text normalization,
  and Cantonese, Mandarin, English, Japanese, and Korean recognition. Its
  weights use the FunASR Model Open Source License Agreement. The Cantonese-only
  `sensevoice-small-yue-int8` preset stays available for existing configurations.
  When upgrading from 0.9.0 without an explicit `subtitles.model`, install
  `sensevoice-small-int8` before enabling subtitles, or explicitly select the
  previous preset; see [subtitle setup](docs/configuration.md#live-subtitles).
- Allow slow systems up to ten seconds to start mpv IPC, reducing playback
  startup failures on loaded machines.

## 0.9.0 — 2026-10-28

- Add optional local live subtitles in the TUI, with SenseVoice Cantonese and
  Qwen3 model presets, explicit verified downloads, and scrollable session
  history. Speech uses an isolated runtime and a separate stream connection;
  subtitles may lag behind or differ in timing from playback. Model downloads
  support a configurable mirror, disk space checks, and official fallback
  while retaining fixed SHA-256 verification.
- Bound subtitle reconnects until speech production stays stable for a minute,
  preserve Chinese captions in short terminals, and make persistent speech
  failures available through `?` and the activity log. Keep subtitle popups
  and panel layouts consistent across terminal resizes; suppress track artwork
  probes throughout enabled subtitle sessions. Support Unicode transcripts
  under legacy locales, improve model diagnostics, and avoid repeated work
  while subtitles are disabled or waiting for playback.
- Reuse model verification for unchanged files within a TUI session to avoid
  hashing large models on every subtitle reconnect. Explicit verification,
  diagnostics, and installation retain full SHA-256 checks.
- Keep receiving track updates when mpv sends invalid UTF-8 in metadata,
  preserving readable Unicode and recoverable legacy title bytes.
- Show a replacement character for truncated UTF-8 in Chinese ICY titles
  instead of displaying the incomplete bytes as Latin-1 characters.
- Recover GBK ICY titles containing valid UTF-8 subsequences through mpv IPC,
  including names such as 张国荣 and 河图.
- Add an opt-in `asiafm_metadata_patch` setting to remove the fixed Cantonese
  station watermark and clarify damaged track fields without guessing songs.

## 0.8.3 — 2026-10-23

- Keep TUI shortcut key highlighting consistent in filter and confirmation
  dialogs and command/search hints, and clarify the English panel and search
  labels. Show the alternative detail-scrolling keys with a slash separator.
- Handle both string and array registry responses when skipping an already
  published npm version, and report unexpected lookup responses explicitly.
- Require matching version tags for manual crates.io and npm publishing;
  allow npm release jobs to skip versions uploaded before a partial failure.
- Anchor crate package inputs to the repository root so npm templates and
  generated packages stay out of the crates.io archive.
- Check the resolved crate package list in CI and before crates.io upload, and
  document how to interpret a duplicate-version result when rerunning.

## 0.8.2 — 2026-10-23

- Highlight literal keys in the TUI's bottom shortcut hints and make the
  separate `[` and `]` source-switching keys visually distinct from the slash
  separator.
- Move detailed installation instructions into paired English and Chinese
  guides and keep the README quick start short.

## 0.8.1 — 2026-10-23

- Distribute the binary through npm as `@hmgle/radio-cli`, with per-platform
  packages that carry the prebuilt binary, published from GitHub Actions with
  trusted publishing and provenance. Install with `npm install -g
  @hmgle/radio-cli`.
- Publish the crate to crates.io from a GitHub Actions workflow through trusted
  publishing, so no long-lived API token is stored, and install the binary with
  `cargo install radio-cli --locked`.
- Show the `F` filters shortcut in the bottom shortcut row beside the station
  panels.
- Package only build inputs and user-facing files, keeping internal design
  notes, packaging scripts, and test fixtures out of the published crate.

## 0.8.0 — 2026-10-22

- Reorganize the public documentation into synchronized English and Chinese
  entry points, add detailed configuration, recording, troubleshooting, and JSON
  references, and remove version-pinned release download examples.
- Keep list rows and the current selection visible during background refreshes
  triggered by playback confirmation, including while navigating with j/k.
- Make Ctrl-e/Ctrl-y scroll the list viewport by one line, preserving selection
  unless the selected row would leave the screen, as in Vim.
- Keep small terminals usable, isolate deletion confirmations, and make list
  query failures visible with bounded retries and stale-result protection.
- Edit and measure complete Unicode grapheme clusters, handle bracketed paste,
  and ignore repeat events for one-shot actions when the terminal identifies them.
- Unify playback markers and recording timers, and allow locating the last
  requested station after playback fails without replaying it.
- Build localized keyboard help from structured sections, give diagnostic
  popups specific titles, and scroll long content through its measured extent.
- Expire ordinary notices, name copy and favorite targets, restore cancelled
  search positions, and remember each source's page and row for the session.
- Group and align station details, identify their source, show backup lookup
  states, and reuse wrapped content when calculating artwork space.
- Exclude commands containing URL credentials from command history with a
  notice. Redact credentials in TUI diagnostics and explain OSC 52 truncation.
- Anchor scrolled task logs, count new messages, and add H/M/L and zt/zz/zb
  viewport navigation with a one-second sequence timeout.
- Resolve interface theme styles before painting widgets, preserve artwork
  colors in light mode, and keep monochrome terminal output free of SGR.
- Build release binaries for size with opt-level s and fat LTO. The static
  Linux executable is about a third smaller, while a full catalog sync runs
  about ten percent slower.

## 0.7.0 — 2026-10-21

- Cache distinct station facets and index normalized stream URLs, removing
  catalog-wide token splitting and JSON decoding from interactive queries.
- Use FTS5 trigram candidates for selective substring searches, with exact
  literal checks and scan paths for short, special, or broad queries. Keep
  Chinese territory matching and existing sorting and pagination behavior.
- Run TUI catalog queries on a persistent reader thread so slow searches do
  not delay media controls. Coalesce requests, discard stale results, cache
  exact totals across pages, and interrupt queries during shutdown.
- Locate stations through indexed sort ranges and reduce text copying when
  publishing TUI logs and rendering station rows.
- Collect search-planning statistics after catalog publication without holding
  the main database write lock, then replace the hints in a short transaction.

### Compatibility

- Existing databases migrate atomically to schema v5 on first open. This
  builds search indexes and facet caches without requiring a catalog sync;
  first open takes longer and the database uses additional disk space.
  Older binaries cannot open the upgraded database; keep a pre-upgrade copy
  if downgrade support is needed. CLI options and JSON output are unchanged.
- For scale, the deterministic 200,000-station fixture occupies about 243 MiB
  with schema v5 (about 144 MiB for the equivalent v2 fixture). Its first-open
  v2-to-v5 migration took about 5.3 seconds on the development machine. The name
  and bitrate indexes together occupy about 32 MiB; they speed up those optional
  sorting modes.
  These are fixture measurements, not a fixed overhead: station text, catalog
  contents, SQLite free pages, and hardware affect disk use and migration time.

## 0.6.1 — 2026-10-20

- Display country/region names in Chinese in the TUI using a pinned Unicode
  CLDR 48 name table keyed by the upstream `countrycode`. Details, the filter
  popup and its candidates show localized names while storage, JSON output and
  `--country` keep the upstream codes, so existing catalogs need no resync.
- Match Chinese country/region names in search without a database migration.
  Queries of two or more characters resolve to territory codes at query time;
  single-character queries keep matching station text only, because one
  character is shared by too many territories.
- Fall back to the upstream catalog name, then the code, then unknown when a
  country code is missing or absent from the CLDR table, so details no longer
  discard usable catalog metadata.
- Render the catalog source notice in the active interface language instead of
  always in Chinese, and include the Unicode data license in release archives.
- Label the `state` field as state/province/area and clarify third-party
  catalog provenance and local caching in the guides.

### Compatibility

- Existing configuration and schema-v2 databases remain supported. Upstream
  `country` and `countrycode` values are preserved in local storage and JSON
  output; `--country` and `countries` keep using upstream codes. Geographic
  names and codes serve station search and display only. The CLDR name table is
  covered by the Unicode License V3 and is regenerable with
  `uv run scripts/update_territories.py`.

## 0.6.0 — 2026-10-20

- Add optional station logos and current-track covers in the TUI details panel
  through `artwork = "logo"` or `artwork = "track"`; the default remains `"off"`.
  Use Kitty, Sixel or iTerm2 graphics when detected and Unicode half blocks as
  fallback. tmux uses half blocks; monochrome and small layouts remain text-only.
- Center artwork in the space below station details without moving the text.
  Fix clipped graphics in Kitty/Ghostty and use a larger half-block area in tmux.
  Encode outside the render loop and preserve startup keys during capability
  detection, including keys arriving before terminal replies.
- Fetch station logos from catalog `favicon` URLs independently of audio.
  Bound JPEG/PNG downloads and decoding, reuse a bounded disk cache, and prune
  stale temporary files. Sync existing catalogs to populate favicon fields.
- Read track covers from validated ICY `StreamUrl` metadata with track/station
  association checks and logo fallback. Keep the two-upstream-audio-connection
  budget during playback and recording, cancel probes promptly, and bound
  connection handoffs before starting playback or recording. HLS and stations
  without usable image metadata retain the logo or text details.
- Add experimental native macOS Apple Silicon and Intel release archives,
  alongside the primary static Linux x86_64 musl build. Validate both macOS
  architectures in CI, smoke-test extracted packages, include `BUILDINFO`, shell
  completions and the manual, and provide a combined `SHA256SUMS`.
- Isolate pseudo-terminal tests from user configuration.

### Compatibility

- Existing configuration and schema-v2 databases remain supported. Artwork is
  opt-in and existing station rows need `radio sync` to obtain catalog logos.
  Track probing only runs for the visible, playing station when recording does
  not use the second audio connection; it may count as a listener upstream.
- External mpv and FFmpeg/ffprobe remain required on every platform. macOS
  downloads are not Developer ID-signed or notarized; see the READMEs for
  checksum verification and quarantine handling. Linux remains the primary
  platform; abrupt media-child cleanup is still not guaranteed on macOS.

## 0.5.0 — 2026-10-20

- Play HTTP(S) stream URLs directly from the CLI or TUI without saving stations,
  history, or resume preferences. Temporary streams support inspection; save
  them as custom stations before recording. Bound display names to 60 characters.
- Play a station by double-clicking its list row within 500 ms. Preserve
  single-click selection, including border clicks, and cancel gestures after
  movement, keyboard input, popups, or row changes.
- Select an mpv output with `audio_device` and enumerate current devices with
  `radio devices`, including legacy JSON and versioned JSON responses.
  Preserve `audio_device_failed` and its device parameter through CLI shutdown.
- Add opt-in `normalize_loudness` using a short-window mpv dynaudnorm filter.
  Probe support once per configured executable per process, sharing concurrent
  probes; keep recordings as unmodified stream copies.
- Accept `resume = "selection"` to restore the source and last station page
  without starting audio. Share the startup query with the TUI worker and consume
  the restore target after the first matching page, even when it is absent.
- Freeze the known track title when recording is requested and include it in
  the filename and optional `track` metadata. Collapse track-word whitespace to
  underscores and bound UTF-8 filename bytes; keep old names when titles are unknown.
- End local player startup and configured-device failures without retrying
  stream URLs, random stations, or directory refreshes. This includes transient
  IPC/socket startup timeouts: retrying playback requires a new play request.
  Stream connection failures retain candidate fallback and bounded reconnection.
- Support basic CLI/TUI operation on macOS, with a macOS CI job and source
  installation instructions. Use the native directory opener and make terminal
  tests portable. Linux remains the primary platform and release target;
  macOS does not guarantee media-child cleanup after abrupt frontend death.
- Recover recording publication interrupted between creating a hard link and
  removing the temporary name. Verify file identity before removing the partial
  name; unrelated files and symlink destinations remain protected.
- Stop playback from failing when the mpv IPC socket path exceeds the
  100-byte Unix socket limit: use a shorter socket name under the runtime
  directory and fall back to the system temp directory with the full UUID
  for deep paths. The default macOS per-user application-support directory
  came close enough that ordinary user names could trip this on every start;
  rejections now include the offending path.
- Preserve one-shot ICY song-title updates with a bounded 512 KiB back buffer;
  keep its memory budget separate from the forward cache.
- Repair ICY titles whose UTF-8 bytes were re-encoded as Latin-1, when the
  entire conversion produces valid UTF-8. Apply this before filtering control
  characters; leave ordinary file-title tags unchanged.

### Compatibility

- Existing schema-v2 databases and boolean `resume` settings remain supported;
  `false` remains the default. `normalize_loudness` defaults to false, and absent
  or empty `audio_device` preserves mpv automatic output selection.
- Recording metadata adds an optional `track`; old records remain readable.
  JSON device listing adds a new command without changing existing success shapes.
- Prebuilt downloads remain Linux x86_64 musl; macOS is supported from source.
  External mpv and FFmpeg/ffprobe remain required on both platforms.

## 0.4.0 — 2026-10-19

- Retry truncated HTTP/ICY recording connections with bounded backoff, including
  disconnects before AAC startup parameters are available. Preserve finite-source
  EOF behavior and partial files when retries fail.
- Retain the latest 8 KiB of recording diagnostics with line breaks, including
  messages containing equals signs and errors accompanying premature stream EOF.
- Preserve recording reconnect counts through finalization and recovery; warn
  that audio may have gaps even when the recording completes successfully.
  Print full diagnostic tails in the CLI text list as well as JSON and sidecars.
- Check recording space before creating destination directories; clear inactive
  playback state after stop or failure and cancel stale candidate retry timers.
- Localize top-level CLI help descriptions and playback progress; validate
  message keys in direct and explicit-locale lookups and integration tests.
- Retry failed TUI backup queries with backoff, suppress repeated errors and
  retain station details; invalidate cached results when station rows refresh.
- Share case-insensitive facet matching between navigation and rendering;
  debounce queries for the active field and prefix, with at most 100 candidates.
- Add a configurable normal-mode shortcut to locate the playing station without
  restarting playback. Accept an empty binding to disable it, reject incomplete
  named keys and normalize shifted control keys consistently.
- Generate release manuals in English regardless of packaging host language.
- Count HLS segment re-fetch failures as reconnects so HLS recordings also warn
  about possible audio gaps.
- Keep tab characters in CLI recording diagnostic lines so column alignment
  survives; other control characters remain filtered.
- Ignore commented-out message lookups when validating catalog keys, covering
  nested block comments and comment-like text inside strings and raw strings.
- Generate release shell completions in English as well as the manual, with
  tests guarding the packaging script and locale-invariant completions.
- Mark reconnected recordings in the TUI recording list so potential audio
  gaps are visible without opening the details panel.

### Compatibility

- Existing configuration and schema-v2 databases continue to work. The new
  `keybindings.jump_to_playing` setting defaults to `''` and can be set to an
  empty string to disable the shortcut.
- The supported release target remains Linux x86_64. External mpv and
  FFmpeg/ffprobe remain required.

## 0.3.1 — 2026-10-19

Post-release review fixes tracked in #83.

- Renew reconnect budgets after confirmed playback; cap flapping streams at six
  retries per minute and clear completed recording status when switching stations.
- Request audio/format bitrate from ffprobe for recording preflight. Prefer audio
  bitrate and explicitly report reserve-only checks for unknown duration/bitrate.
  `recording_min_free_mb` must be positive and convertible to bytes.
- Coalesce TUI list refreshes, avoid unchanged preference writes, and load backup
  URLs only for selected or explicitly inspected stations.
- Filter facet choices by the typed prefix and display up to eight candidates.
- Show observed mute state, restore narrow list/details focus navigation, retain
  titles in short wide windows, and keep recording-source actions consistent.
- Return JSON usage envelopes for malformed v2 flags, declare domain exit codes
  explicitly, and report `placeholder_kept` when station removal retains a row.
  Legacy always-JSON commands and the existing `removed` field remain compatible.
- Localize CLI operation progress and validate message keys across all modules.
- Package only user-facing guides from fresh staging, check nonempty files, and
  run the packager in CI. Internal review notes are excluded from new archives.
- Repeat paired catalog benchmarks to record comparative evidence and limits;
  retain the 100 ms absolute search budget.

## 0.3.0 — 2026-10-19

Complete roadmap stages S1–S3 (#36–#57); S4 (#58–#64) remains backlog.

- Fix whitespace search, favorite confirmations, full-catalog SQL random selection,
  atomic bootstrap, wide-character input cursors and source-specific hints.
- Introduce stable localized domain error codes and language selection. TUI static
  text and Clap help remain Chinese pending their separately scoped migration.
- Add transactional custom station editing, duplicate URL detection, backup URL
  management, remembered volume, opt-in resume, local filter facets, sorting,
  automatic stale-catalog refresh and one-action filter reset.
- Reconnect established streams with bounded retries while preserving history.
- Play and manage local recordings, confirm TUI deletion, open the recording
  directory, inspect full FFmpeg errors and refuse insufficient disk space.
- Add atomic `--json-v2` responses and exit codes; preserve legacy JSON shapes.
  Document the contract in `docs/json-contract.md`.
- Generate shell completions and `radio(1)`; include both in release archives.
- Improve 80×24 layouts; add default/mono/light themes and strict `NO_COLOR`.
  Show independent playback/recording stages and retain a visible exit hint.
- Share view snapshots, refresh the active source lazily, throttle progress,
  index history pruning and separate playback/recording resource ownership.
- Reuse Unicode editing in filters; add context completion, private persistent
  command history, command-specific help, runtime settings, mute and copying.
- Upgrade audited dependencies and check stable/all-features, Rust 1.88 and
  static x86_64 musl in CI. No advisory exceptions are configured.

### Compatibility

- Existing configuration and schema-v2 databases continue to work. New settings:
  `auto_sync_days = 7` (0 disables), `resume = false`, `probe_timeout_secs = 5`,
  `recording_min_free_mb = 16`, `theme = "default"`, `mouse = true`, and optional
  `language`. Volume is always remembered; resume is opt-in.
- `--json-v2` is opt-in; `search --json` remains an array throughout 0.3.x.
- Exit codes: 0 success, 1 operation failure, 2 usage, 3 missing executable,
  4 competing media session. Scripts that previously assumed every error was
  exit 1 should handle these specific codes.
- The supported release target is Linux x86_64. External mpv and FFmpeg/ffprobe
  remain required. NO_COLOR forces monochrome; clipboard copying uses OSC 52.

## 0.2.0 — 2026-10-18

### Fixes and improvements

- Keep Ctrl-W deletion on UTF-8 boundaries; honor Ctrl-C in every TUI mode and refresh terminal dimensions before interpreting keys.
- Apply rapid volume and favorite shortcuts to current state. Serialize favorite toggles across database connections.
- Retry queries after queue backpressure; refresh history, external database changes, and station details consistently.
- Add pagination and complete exports for favorites, history, and recordings. Keep recording order stable and prevent paging beyond known results.
- Preserve the latest recording progress and recover interrupted finalization without overwriting existing files.
- Isolate stale-recording recovery failures and add `recordings recover` for explicit retries.
- Keep playback controls responsive during network requests, probes, diagnostics, and recording finalization; bound shutdown waits and reclaim media subprocesses.
- Record the current TUI playback station with explicit behavior for pause, station changes, and shutdown.
- Share validated stream candidates between playback and standalone recording; fall back from invalid resolved URLs.
- Fetch each full directory from one server, restart failed snapshots on failover, and reject unexpected catalog shrinkage without repeatedly fetching replicas. Preserve diagnostics for all attempts.

### Compatibility

- `favorites list`, `history`, and `recordings list` JSON now returns `{items,total,limit,offset,has_more}`. With `--all`, `limit` is `null`. `search --json` keeps its array format.
- SQLite databases automatically migrate to schema v2. Explicit `recovery_pending` state replaces diagnostic-based retry selection; legacy pending recoveries are preserved. Recording JSON and sidecars include the new boolean field. Older binaries cannot open the migrated database.
- Catalog shrinkage greater than 25% requires `sync --accept-shrink`. A rejected snapshot preserves the existing catalog and stops the sync attempt.
- TUI recording belongs to the current playback session. Use `radio record UUID` for independent recording.
- Local finalization probing remains limited to 2 seconds, FFmpeg graceful stop to 3 seconds, and TUI finalization waiting to 6 seconds. Slow-disk failures preserve files and diagnostics.

### Distribution

The Linux x86_64 release archive contains a statically linked musl executable, documentation, and the MIT license. Playback and recording still require external `mpv` and `ffmpeg` / `ffprobe` executables. Checksums accompany the archive.

All issues #1–#13 are addressed.
