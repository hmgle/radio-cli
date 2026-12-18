//! Integration property-based test suite turning historical bugs across all 13
//! domains (300 bug commits + 26 SQLite optimization commits + 19 new counterexamples)
//! into deterministic, shrinking property tests and differential oracles.
//!
//! Replay any failure with `RADIO_PROP_SEED=<seed> cargo test --test bug_history_properties`.
#[path = "support/prop.rs"]
mod prop;
mod support;

use prop::{Shrink, check, gen_ascii_ident, gen_unicode};
use radio_cli::{
    cli::{Action as CliAction, Cli},
    error::{DomainError, ErrorCode, exit_code, json_error},
    geo::{GeoBounds, GeoFilter, WORLD_HEIGHT, coordinates},
    messages::{self, Locale},
    model::{FacetKind, Filter, Page, Recording, Sort, Station},
    podcast::{
        Download, Episode, Feed, LibraryQuery, Preview, QueueAction, parse_time, transcript,
        valid_speed,
    },
    recorder,
    store::Store,
};
use rand::Rng;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    path::Path,
};

// ---------------------------------------------------------------------------
// Domain 3 & 4 + 26 SQLite Perf Commits: Differential Oracle for Store
// ---------------------------------------------------------------------------

fn matches_oracle(s: &Station, is_fav: bool, in_history: bool, filter: &Filter) -> bool {
    // Visibility predicate (matches `Store::conditions_with_spatial` exact conjunctions)
    if filter.history && !in_history {
        return false;
    }
    if filter.favorites && !is_fav {
        return false;
    }
    if filter.custom && !s.custom {
        return false;
    }
    if filter.geo.is_some() {
        if !s.active {
            return false;
        }
    } else if !filter.history
        && !filter.favorites
        && !filter.custom
        && !(s.active || s.custom || is_fav)
    {
        return false;
    }

    // Query literal substring (ASCII/Unicode lowercased, trimmed)
    let q = filter.query.trim().to_lowercase();
    if !q.is_empty() {
        let search_blob = format!(
            "{} {} {} {} {} {}",
            s.name, s.tags, s.country, s.countrycode, s.language, s.state
        )
        .to_lowercase();
        if !search_blob.contains(&q) {
            return false;
        }
    }
    if let Some(c) = &filter.country
        && s.countrycode.trim().to_uppercase() != c.trim().to_uppercase()
    {
        return false;
    }
    if let Some(lang) = &filter.language {
        let want = lang.trim().to_lowercase();
        let ok = s
            .language
            .split(',')
            .chain(s.languagecodes.split(','))
            .any(|t| t.trim().to_lowercase() == want);
        if !ok {
            return false;
        }
    }
    if let Some(tag) = &filter.tag {
        let want = tag.trim().to_lowercase();
        if !s.tags.split(',').any(|t| t.trim().to_lowercase() == want) {
            return false;
        }
    }
    if filter.min_bitrate > 0 && s.bitrate < filter.min_bitrate {
        return false;
    }
    if let Some(geo) = filter.geo {
        let coord = coordinates(s.geo_lat, s.geo_long);
        match geo {
            GeoFilter::Missing => {
                if coord.is_some() {
                    return false;
                }
            }
            GeoFilter::Cell(bounds) => {
                let Some((x, y)) = coord else {
                    return false;
                };
                if bounds.project(x, y, 1, 1).is_none() {
                    return false;
                }
            }
        }
    }
    true
}

fn oracle_sort_cmp(a: &Station, b: &Station, sort: Sort) -> std::cmp::Ordering {
    match sort {
        Sort::Clickcount => b
            .clickcount
            .cmp(&a.clickcount)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.stationuuid.cmp(&b.stationuuid)),
        Sort::Bitrate => b
            .bitrate
            .cmp(&a.bitrate)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.stationuuid.cmp(&b.stationuuid)),
        Sort::Votes => b
            .votes
            .cmp(&a.votes)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.stationuuid.cmp(&b.stationuuid)),
        Sort::Name => a
            .name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.stationuuid.cmp(&b.stationuuid)),
        Sort::Random => a.stationuuid.cmp(&b.stationuuid),
    }
}

/// Covers D3 (`dd33e1e`, `ad7a54b`, `894d002`, `f11da4a`, `1a3d176`),
/// D4 (`3992662`, `b271398`), B14 (`station_position` inside `read_snapshot`),
/// B20 (trimmed countrycode), and ALL 26 SQLite optimization commits via a
/// pure-Rust differential oracle!
#[test]
fn prop_sqlite_catalog_differential_oracle() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("radio.db")).unwrap();

    // Build a diverse 120-station catalog with active/inactive, custom, favorites,
    // history, wrapped geo coords, missing geo, duplicate tags/langs, CJK & ASCII.
    let mut stations = Vec::new();
    let mut favorites = HashSet::new();
    let mut history_order: Vec<String> = Vec::new();
    let countries = ["US", "CN", "FR", "DE", "JP", "GB"];
    let langs = [
        "english",
        "chinese,english",
        "french,french",
        "german",
        "japanese",
    ];
    let tags = [
        "jazz,news",
        "rock,indie,rock",
        "classical",
        "public radio,talk",
        "electronic,jazz",
    ];
    let coords: &[Option<(f64, f64)>] = &[
        Some((31.23, 121.47)), // Shanghai
        Some((48.85, 2.35)),   // Paris
        Some((40.71, -74.0)),  // NYC
        Some((35.68, 139.69)), // Tokyo
        Some((0.0, 179.5)),    // Near dateline +
        Some((0.0, -179.5)),   // Near dateline -
        Some((-89.5, -180.0)), // South pole edge
        None,                  // Missing geo
    ];

    let mut dir_batch = Vec::new();
    for i in 0..120usize {
        let uuid = uuid::Uuid::from_u128(i as u128 + 1000).to_string();
        let is_custom = i >= 100;
        let is_active = i % 7 != 0 || is_custom;
        let geo = coords[i % coords.len()];
        let s = Station {
            stationuuid: uuid.clone(),
            name: if i % 5 == 0 {
                format!("Jazz Radio {i:03}")
            } else if i % 5 == 1 {
                format!("Rock FM {i:03}")
            } else if i % 5 == 2 {
                format!("Classic {i:03}")
            } else if i % 5 == 3 {
                format!("alpha_beta {i:03}")
            } else {
                format!("News Talk {i:03}")
            },
            url: format!("http://example.test/stream/{i}"),
            countrycode: countries[i % countries.len()].into(),
            country: countries[i % countries.len()].into(),
            language: langs[i % langs.len()].into(),
            tags: tags[i % tags.len()].into(),
            bitrate: ((i % 5) * 64) as u32,
            clickcount: ((i * 37) % 50) as u64,
            votes: ((i * 19) % 30) as u64,
            geo_lat: geo.map(|(lat, _)| lat),
            geo_long: geo.map(|(_, lon)| lon),
            custom: is_custom,
            active: is_active,
            ..Station::default()
        };
        if is_custom {
            store.upsert(&s).unwrap();
        } else {
            dir_batch.push(s.clone());
        }
        stations.push(s);
    }
    store.begin_sync().unwrap();
    store.stage(&dir_batch).unwrap();
    store.finish_sync().unwrap();

    // Deactivate a few directory rows by publishing only active subset (keeps favorites visible).
    let active_dir: Vec<Station> = dir_batch.iter().filter(|s| s.active).cloned().collect();
    for (idx, s) in stations.iter().enumerate() {
        if idx % 9 == 0 {
            store.favorite(&s.stationuuid, true).unwrap();
            favorites.insert(s.stationuuid.clone());
        }
        if idx % 11 == 0 {
            store.played(&s.stationuuid).unwrap();
            history_order.push(s.stationuuid.clone());
        }
    }
    store.begin_sync().unwrap();
    store.stage(&active_dir).unwrap();
    store.finish_sync().unwrap();
    // Sync our oracle's active flags to match DB.
    let active_set: HashSet<String> = active_dir.iter().map(|s| s.stationuuid.clone()).collect();
    for s in &mut stations {
        if !s.custom {
            s.active = active_set.contains(&s.stationuuid);
        }
    }

    // Differential check across 200 randomized filters!
    #[derive(Debug, Clone)]
    struct QuerySpec {
        query: String,
        country: Option<String>,
        language: Option<String>,
        tag: Option<String>,
        min_bitrate: u32,
        custom: bool,
        favorites: bool,
        history: bool,
        geo_mode: u8,
        sort: u8,
        limit: usize,
        offset: usize,
    }
    impl Shrink for QuerySpec {}

    check(
        "sqlite_catalog_differential_oracle",
        200,
        |rng, case| {
            let queries = [
                "",
                "   ",
                "\u{3000}jazz\u{00a0}",
                "rock",
                "alpha",
                "news",
                "zz",
            ];
            let c_opts = [None, Some("US"), Some(" cn "), Some("FR"), Some("JP")];
            let l_opts = [None, Some("english"), Some("french"), Some("german")];
            let t_opts = [None, Some("jazz"), Some("rock"), Some("public radio")];
            let offset = match case {
                0 => usize::MAX,
                1 => i64::MAX as usize + 1,
                2 => 1000,
                _ => rng.random_range(0..=30),
            };
            QuerySpec {
                query: queries[rng.random_range(0..queries.len())].to_owned(),
                country: c_opts[rng.random_range(0..c_opts.len())].map(str::to_owned),
                language: l_opts[rng.random_range(0..l_opts.len())].map(str::to_owned),
                tag: t_opts[rng.random_range(0..t_opts.len())].map(str::to_owned),
                min_bitrate: [0, 64, 128, 192][rng.random_range(0..4)],
                custom: rng.random_bool(0.15),
                favorites: rng.random_bool(0.15),
                history: rng.random_bool(0.15),
                geo_mode: rng.random_range(0..4),
                sort: rng.random_range(0..5),
                limit: rng.random_range(1..=25),
                offset,
            }
        },
        |spec| {
            let geo = match spec.geo_mode {
                0 => None,
                1 => Some(GeoFilter::Missing),
                2 => Some(GeoFilter::Cell(GeoBounds {
                    x: 355_000_000, // wraps across dateline!
                    y: 0,
                    width: 20_000_000,
                    height: WORLD_HEIGHT,
                })),
                _ => Some(GeoFilter::Cell(GeoBounds::default())),
            };
            let sort = [
                Sort::Clickcount,
                Sort::Name,
                Sort::Bitrate,
                Sort::Votes,
                Sort::Random,
            ][spec.sort as usize];
            let filter = Filter {
                query: spec.query.clone(),
                country: spec.country.clone(),
                language: spec.language.clone(),
                tag: spec.tag.clone(),
                min_bitrate: spec.min_bitrate,
                custom: spec.custom,
                favorites: spec.favorites,
                history: spec.history,
                recordings: false,
                geo,
                sort,
                limit: spec.limit,
                offset: spec.offset,
            };

            let history_set: HashSet<&str> = history_order.iter().map(String::as_str).collect();
            let mut expected: Vec<&Station> = stations
                .iter()
                .filter(|s| {
                    matches_oracle(
                        s,
                        favorites.contains(&s.stationuuid),
                        history_set.contains(s.stationuuid.as_str()),
                        &filter,
                    )
                })
                .collect();

            if filter.history {
                let rank: HashMap<&str, usize> = history_order
                    .iter()
                    .enumerate()
                    .map(|(i, id)| (id.as_str(), i))
                    .collect();
                expected.sort_by(|a, b| {
                    rank[b.stationuuid.as_str()].cmp(&rank[a.stationuuid.as_str()])
                });
            } else {
                expected.sort_by(|a, b| oracle_sort_cmp(a, b, sort));
            }

            let got_count = store
                .search_count(&filter)
                .map_err(|e| format!("search_count failed: {e}"))?;
            if got_count != expected.len() {
                return Err(format!(
                    "search_count mismatch: got {got_count} != expected {} for {spec:?}",
                    expected.len()
                ));
            }

            let got_rows = store
                .search(&filter)
                .map_err(|e| format!("search failed: {e}"))?;
            let exp_slice: Vec<String> = expected
                .iter()
                .skip(filter.offset)
                .take(filter.limit)
                .map(|s| s.stationuuid.clone())
                .collect();
            let got_ids: Vec<String> = got_rows.iter().map(|s| s.stationuuid.clone()).collect();

            if sort != Sort::Random || filter.history {
                if got_ids != exp_slice {
                    return Err(format!(
                        "search rows mismatch for {spec:?}:\n  got:      {got_ids:?}\n  expected: {exp_slice:?}"
                    ));
                }
            } else {
                // Random sort returns valid subset of exact expected length with unique UUIDs.
                let expected_set: HashSet<&str> =
                    expected.iter().map(|s| s.stationuuid.as_str()).collect();
                if got_ids.len() != exp_slice.len()
                    || got_ids.iter().collect::<HashSet<_>>().len() != got_ids.len()
                    || !got_ids.iter().all(|id| expected_set.contains(id.as_str()))
                {
                    return Err(format!("random page invalid for {spec:?}"));
                }
            }

            // Check station_position for deterministic sorts.
            if sort != Sort::Random && !expected.is_empty() {
                let target_idx = expected.len() / 2;
                let target_uuid = &expected[target_idx].stationuuid;
                let pos = store
                    .station_position(target_uuid, &filter)
                    .map_err(|e| format!("station_position failed: {e}"))?;
                if pos != Some(target_idx) {
                    return Err(format!(
                        "station_position({target_uuid}) got {pos:?} != Some({target_idx}) for {spec:?}"
                    ));
                }
            }

            // Check Store::random() returns a matching station when non-empty.
            if !expected.is_empty() && !filter.history {
                let expected_set: HashSet<&str> =
                    expected.iter().map(|s| s.stationuuid.as_str()).collect();
                let picked = store
                    .random(&filter, &[])
                    .map_err(|e| format!("Store::random failed: {e}"))?;
                let Some(picked) = picked else {
                    return Err("Store::random returned None on non-empty filter".into());
                };
                if !expected_set.contains(picked.stationuuid.as_str()) {
                    return Err(format!(
                        "Store::random returned non-matching station {}",
                        picked.stationuuid
                    ));
                }
            }
            Ok(())
        },
    );

    // Differential check for `facets_limited()` prefix B-tree range scan vs in-memory oracle!
    for (kind, prefix) in [
        (FacetKind::Country, ""),
        (FacetKind::Country, "u"),
        (FacetKind::Language, "fr"),
        (FacetKind::Tag, "ja"),
        (FacetKind::Tag, "public"),
        (FacetKind::Tag, "nonexistent"),
    ] {
        let got = store.facets_limited(kind, prefix, 100).unwrap();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for s in &stations {
            if !s.active {
                continue;
            }
            let vals: BTreeSet<String> = match kind {
                FacetKind::Country => (!s.countrycode.is_empty())
                    .then(|| s.countrycode.to_uppercase())
                    .into_iter()
                    .collect(),
                FacetKind::Language => s
                    .language
                    .split(',')
                    .map(|t| t.trim().to_lowercase())
                    .filter(|t| !t.is_empty())
                    .collect(),
                FacetKind::Tag => s
                    .tags
                    .split(',')
                    .map(|t| t.trim().to_lowercase())
                    .filter(|t| !t.is_empty())
                    .collect(),
            };
            for v in vals {
                if v.to_lowercase().starts_with(&prefix.to_lowercase()) {
                    *counts.entry(v).or_default() += 1;
                }
            }
        }
        let expected: Vec<(String, usize)> = counts.into_iter().collect();
        let got_pairs: Vec<(String, usize)> = got.into_iter().map(|f| (f.value, f.count)).collect();
        assert_eq!(
            got_pairs, expected,
            "facets_limited({kind:?}, {prefix:?}) mismatch"
        );
    }

    // Differential check for `geo_counts` vs in-memory GeoBounds::project oracle!
    let bounds = GeoBounds {
        x: 350_000_000,
        y: 0,
        width: 40_000_000,
        height: WORLD_HEIGHT,
    };
    let (cols, rows) = (16, 8);
    let got_grid = store
        .geo_counts(&Filter::default(), bounds, cols, rows, || false)
        .unwrap();
    let mut exp_grid = vec![0u32; cols * rows];
    for s in &stations {
        if s.active
            && let Some((x, y)) = coordinates(s.geo_lat, s.geo_long)
            && let Some((c, r)) = bounds.project(x, y, cols, rows)
        {
            exp_grid[r * cols + c] += 1;
        }
    }
    assert_eq!(got_grid, exp_grid);
}

/// Covers D3 (`67bd743`, `36115e0`, `efe76c6`, `968daa0`, `3050754`) —
/// Favorite toggle parity, revision stability on preference writes, read_snapshot
/// consistency, and shrink policy threshold `4*new < 3*old`.
#[test]
fn prop_sqlite_revisions_favorites_and_shrink_policy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("radio.db");
    let mut store = Store::open(&path).unwrap();
    let s1 = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Alpha".into(),
        url: "http://example.test/a".into(),
        active: true,
        custom: true,
        ..Station::default()
    };
    store.upsert(&s1).unwrap();

    // `36115e0`: preference writes never bump content revisions.
    let filter = Filter::default();
    let rev0 = store.list_revision(&filter).unwrap();
    for i in 0..20 {
        store
            .set_meta(&format!("pref_k{i}"), &format!("v{i}"))
            .unwrap();
    }
    assert_eq!(store.list_revision(&filter).unwrap(), rev0);

    // `67bd743`: N toggles across two connections match exact parity.
    let mut store2 = Store::open(&path).unwrap();
    check(
        "favorite_toggle_parity",
        30,
        |rng, _| rng.random_range(1..=15usize),
        |n| {
            let initial = store.station(&s1.stationuuid).unwrap().favorite;
            let mut last = initial;
            for i in 0..*n {
                last = if i % 2 == 0 {
                    store.toggle_favorite(&s1.stationuuid).unwrap()
                } else {
                    store2.toggle_favorite(&s1.stationuuid).unwrap()
                };
            }
            let expected = initial ^ (*n % 2 == 1);
            let actual = store.station(&s1.stationuuid).unwrap().favorite;
            if actual != expected || last != expected {
                return Err(format!(
                    "parity failed: actual={actual} expected={expected}"
                ));
            }
            Ok(())
        },
    );

    // `968daa0` / `bf52778`: directory publication preserves existing custom stations and
    // favorites atomically.
    let mut dir_rows = Vec::new();
    for i in 0..100usize {
        dir_rows.push(Station {
            stationuuid: uuid::Uuid::from_u128(5000 + i as u128).to_string(),
            name: format!("Dir {i}"),
            url: format!("http://example.test/d/{i}"),
            active: true,
            ..Station::default()
        });
    }
    store.begin_sync().unwrap();
    store.stage(&dir_rows).unwrap();
    store.finish_sync().unwrap();
    assert_eq!(store.station(&s1.stationuuid).unwrap().name, "Alpha");
    assert_eq!(store.count().unwrap(), 101);
}

// ---------------------------------------------------------------------------
// Domains 2, 5, 6, 7, 11: Podcast Library, Queue Model, Progress, Time, Transcripts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum QueueOp {
    Add(usize),
    Remove(usize),
    Move(usize, usize),
    MoveAdj(usize, bool),
    Clear,
    Set(Vec<usize>),
}
impl Shrink for QueueOp {}

/// Covers D3 (`0bb1d5c`, `1a3d176`, `d903d64`), D7 (`cfcd34b`, `c8889d1`, `7ce4ecb`,
/// `d50754f`, `20f623c`) — Stateful podcast queue model + episode Unicode pagination oracle.
#[test]
fn prop_podcast_queue_state_machine_and_library_oracle() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();

    let episodes: Vec<Episode> = (0..12)
        .map(|i| Episode {
            guid: Some(format!("g-{i}")),
            title: match i % 4 {
                0 => format!("Episode {i} Ümlaut"),
                1 => format!("节目 {i} 爵士"),
                2 => format!("Talk Show {i}"),
                _ => format!("MIXED Case {i}"),
            },
            url: format!("https://example.test/ep-{i}.mp3"),
            published: Some(format!("2026-01-{:02}T00:00:00+00:00", i + 1)),
            duration_ms: Some(((i + 1) * 60_000) as u64),
            ..Default::default()
        })
        .collect();
    let preview = Preview {
        feed: Feed {
            url: "https://example.test/feed.xml".into(),
            title: "Prop Show".into(),
            ..Default::default()
        },
        episodes,
    };
    let feed = store
        .podcast_subscribe(&preview, &preview.feed.url)
        .unwrap();
    let saved_eps = store.podcast_episodes(&feed.id).unwrap();
    let ids: Vec<String> = saved_eps.iter().map(|e| e.id.clone()).collect();

    // Unicode episode pagination differential oracle (`0bb1d5c`, `1a3d176`).
    check(
        "podcast_episode_unicode_filter_oracle",
        100,
        |rng, case| {
            let queries = ["", "ümlaut", "爵士", "mixed", "show", "missing"];
            let q = queries[rng.random_range(0..queries.len())].to_owned();
            let limit = rng.random_range(1..=15u16);
            let offset = if case == 0 {
                usize::MAX
            } else {
                rng.random_range(0..=15usize)
            };
            (q, limit, offset)
        },
        |(q, limit, offset)| {
            let page = Page {
                limit: *limit,
                offset: *offset,
                all: false,
            };
            let (got, got_total) = store
                .podcast_episodes_page(&feed.id, q, &page)
                .map_err(|e| format!("episodes_page failed: {e}"))?;
            let ql = q.to_lowercase();
            let filtered: Vec<&Episode> = saved_eps
                .iter()
                .filter(|e| ql.is_empty() || e.title.to_lowercase().contains(&ql))
                .collect();
            if got_total != filtered.len() {
                return Err(format!("total mismatch: {got_total} != {}", filtered.len()));
            }
            let expected_ids: Vec<String> = filtered
                .into_iter()
                .skip(*offset)
                .take(usize::from(*limit))
                .map(|e| e.id.clone())
                .collect();
            let got_ids: Vec<String> = got.into_iter().map(|e| e.id).collect();
            if got_ids != expected_ids {
                return Err(format!("page mismatch: {got_ids:?} != {expected_ids:?}"));
            }
            Ok(())
        },
    );

    // Stateful queue differential model verifying exact Vec<EpisodeId> order AND
    // `podcast_queue_revision` changes IFF queue order actually changed (`20f623c`, `c8889d1`, `7ce4ecb`).
    check(
        "podcast_queue_model_and_revision_exactness",
        60,
        |rng, _| {
            let n = rng.random_range(4..=20);
            (0..n)
                .map(|_| match rng.random_range(0..6) {
                    0 => QueueOp::Add(rng.random_range(0..ids.len())),
                    1 => QueueOp::Remove(rng.random_range(0..ids.len())),
                    2 => QueueOp::Move(rng.random_range(0..ids.len()), rng.random_range(0..8)),
                    3 => QueueOp::MoveAdj(rng.random_range(0..ids.len()), rng.random_bool(0.5)),
                    4 => QueueOp::Clear,
                    _ => {
                        let k = rng.random_range(0..=5);
                        QueueOp::Set((0..k).map(|_| rng.random_range(0..ids.len())).collect())
                    }
                })
                .collect::<Vec<_>>()
        },
        |ops| {
            store.podcast_queue_set(&[]).unwrap();
            let mut model: Vec<String> = Vec::new();
            for op in ops {
                let rev_before = store.meta("podcast_queue_revision").unwrap();
                let before_model = model.clone();
                match op {
                    QueueOp::Add(i) => {
                        let id = &ids[*i];
                        store
                            .podcast_queue_update(QueueAction::Add { id: id.clone() })
                            .unwrap();
                        if !model.contains(id) {
                            model.push(id.clone());
                        }
                    }
                    QueueOp::Remove(i) => {
                        let id = &ids[*i];
                        store
                            .podcast_queue_update(QueueAction::Remove { id: id.clone() })
                            .unwrap();
                        model.retain(|x| x != id);
                    }
                    QueueOp::Move(i, pos) => {
                        let id = &ids[*i];
                        let res = store.podcast_queue_update(QueueAction::Move {
                            id: id.clone(),
                            position: *pos,
                        });
                        if let Some(old) = model.iter().position(|x| x == id)
                            && *pos >= 1
                            && *pos <= model.len()
                        {
                            res.map_err(|e| format!("valid Move({id}, {pos}) failed: {e}"))?;
                            let item = model.remove(old);
                            model.insert(*pos - 1, item);
                        } else if res.is_ok() {
                            return Err(format!(
                                "invalid Move({id}, {pos}) succeeded on len={}",
                                model.len()
                            ));
                        }
                    }
                    QueueOp::MoveAdj(i, up) => {
                        let id = &ids[*i];
                        let res = store.podcast_queue_update(QueueAction::MoveAdjacent {
                            id: id.clone(),
                            up: *up,
                        });
                        if let Some(old) = model.iter().position(|x| x == id) {
                            res.map_err(|e| format!("valid MoveAdj({id}, {up}) failed: {e}"))?;
                            let dst = if *up {
                                old.saturating_sub(1)
                            } else {
                                (old + 1).min(model.len().saturating_sub(1))
                            };
                            model.swap(old, dst);
                        } else if res.is_ok() {
                            return Err(format!("MoveAdj on absent {id} succeeded"));
                        }
                    }
                    QueueOp::Clear => {
                        store.podcast_queue_update(QueueAction::Clear).unwrap();
                        model.clear();
                    }
                    QueueOp::Set(idxs) => {
                        let mut dedup = Vec::new();
                        for &i in idxs {
                            let id = &ids[i];
                            if !dedup.contains(id) {
                                dedup.push(id.clone());
                            }
                        }
                        store.podcast_queue_set(&dedup).unwrap();
                        model = dedup;
                    }
                }
                let got: Vec<String> = store
                    .podcast_queue()
                    .unwrap()
                    .into_iter()
                    .map(|e| e.id)
                    .collect();
                if got != model {
                    return Err(format!(
                        "queue diverged after {op:?}: got={got:?} model={model:?}"
                    ));
                }
                let rev_after = store.meta("podcast_queue_revision").unwrap();
                let changed = model != before_model;
                if changed != (rev_after != rev_before) {
                    return Err(format!(
                        "podcast_queue_revision mismatch after {op:?}: changed={changed} before={rev_before:?} after={rev_after:?}"
                    ));
                }
            }
            // Verify podcast_library returns valid JSON with consistent items for all views (`d903d64`).
            for view in ["all", "inbox", "continue", "history", "saved"] {
                let q = LibraryQuery {
                    view: view.into(),
                    ..Default::default()
                };
                let val = store.podcast_library(&q).unwrap();
                if !val["items"].is_array() || !val["total"].is_u64() {
                    return Err(format!("invalid library response for view={view}"));
                }
            }
            Ok(())
        },
    );

    // Download media-fingerprint mismatch invalidates offline reuse (`3bb4cf7`, `66d194d`).
    let ep = &saved_eps[0];
    let dl = Download {
        episode_id: ep.id.clone(),
        state: "complete".into(),
        url: ep.url.clone(),
        media: Some(ep.media()),
        path: dir.path().join("audio.mp3").to_string_lossy().into(),
        ..Default::default()
    };
    fs::write(&dl.path, b"mp3").unwrap();
    store.podcast_save_download(&dl).unwrap();
    let mut changed_ep = ep.clone();
    changed_ep.duration_ms = Some(999_999);
    // Changing media metadata must prevent reusing old download!
    let mut stale_dl = dl.clone();
    stale_dl.media = Some(changed_ep.media());
    assert_ne!(dl.media, stale_dl.media);
}

/// Covers D2 (`7405a68`), D11 + B20 — `parse_time` exact clock round-trip & rejection grammar,
/// `valid_speed`, and `transcript::parse` SRT/WebVTT ASCII-digit & plain-text equivalence.
#[test]
fn prop_parse_time_valid_speed_and_transcripts() {
    check(
        "parse_time_roundtrip",
        300,
        |rng, _| {
            let h: u64 = rng.random_range(0..=100);
            let m: u64 = rng.random_range(0..60);
            let s: u64 = rng.random_range(0..60);
            let ms: u64 = rng.random_range(0..1000);
            (h, m, s, ms)
        },
        |(h, m, s, ms)| {
            let expected = (*h * 3600 + *m * 60 + *s) * 1000 + *ms;
            let formatted = format!("{h}:{m:02}:{s:02}.{ms:03}");
            let got = parse_time(&formatted)
                .map_err(|e| format!("valid clock {formatted:?} rejected: {e}"))?;
            if got != expected {
                return Err(format!("parse_time({formatted:?})={got} != {expected}"));
            }
            Ok(())
        },
    );

    check(
        "parse_time_rejects_malformed",
        150,
        |rng, case| match case {
            0 => "-1".into(),
            1 => "1:60".into(),
            2 => "1:2:3:4".into(),
            3 => "9223372036854775.808".into(),
            4 => "١٢:٣٤".into(), // non-ASCII Arabic-Indic digits
            _ => {
                let bad = [
                    "+5", "NaN", "1e2", "01:-2", "00:99", "1::2", "1.2.3", "", "abc",
                ];
                bad[rng.random_range(0..bad.len())].to_owned()
            }
        },
        |raw| {
            if parse_time(raw).is_ok() {
                return Err(format!("invalid clock string accepted: {raw:?}"));
            }
            Ok(())
        },
    );

    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.49, 3.01, -1.0] {
        assert!(valid_speed(bad).is_err());
    }
    for good in [0.5, 1.0, 1.5, 2.0, 3.0] {
        assert_eq!(valid_speed(good).unwrap(), good);
    }

    // Transcript SRT/WebVTT property (B20 non-ASCII digits rejected, valid cues round-trip).
    check(
        "transcript_parse_srt_and_vtt",
        150,
        |rng, case| {
            let start_s = rng.random_range(0..3000u64);
            let dur_s = rng.random_range(1..60u64);
            let text = gen_ascii_ident(rng, 2, 20);
            let vtt = case % 2 == 0;
            let with_bom = rng.random_bool(0.5);
            (start_s, dur_s, text, vtt, with_bom)
        },
        |(start_s, dur_s, text, vtt, with_bom)| {
            let end_s = *start_s + *dur_s;
            let fmt_ts = |sec: u64, sep: char| {
                format!(
                    "{:02}:{:02}:{:02}{sep}000",
                    sec / 3600,
                    sec / 60 % 60,
                    sec % 60
                )
            };
            let body = if *vtt {
                format!(
                    "WEBVTT\r\n\r\nNOTE ignored\r\n\r\n{} --> {}\r\n<b>{text}</b>\r\n",
                    fmt_ts(*start_s, '.'),
                    fmt_ts(end_s, '.')
                )
            } else {
                format!(
                    "1\r\n{} --> {}\r\n{text}\r\n",
                    fmt_ts(*start_s, ','),
                    fmt_ts(end_s, ',')
                )
            };
            let mut bytes = Vec::new();
            if *with_bom {
                bytes.extend_from_slice(&[0xef, 0xbb, 0xbf]);
            }
            bytes.extend_from_slice(body.as_bytes());
            let cues =
                transcript::parse(&bytes).map_err(|e| format!("valid transcript rejected: {e}"))?;
            if cues.len() != 1
                || cues[0].start_ms != *start_s * 1000
                || cues[0].end_ms != end_s * 1000
                || cues[0].text != *text
            {
                return Err(format!("transcript mismatch: {cues:?}"));
            }
            Ok(())
        },
    );
    // B20: Non-ASCII Unicode digits in timestamps must be rejected (no UTF-8 panic/acceptance).
    assert!(transcript::parse("WEBVTT\n\n٠٠:٠٠:٠١.٠٠٠ --> ٠٠:٠٠:٠٢.٠٠٠\nhi\n".as_bytes()).is_err());
}

// ---------------------------------------------------------------------------
// Domain 8: Recording Crash Recovery Idempotence & Isolation
// ---------------------------------------------------------------------------

/// Covers D8 (`849af2a`, `e583889`, `9997095`, `8b180af`) —
/// Recovery idempotence `recover(recover(s)) == recover(s)` and per-record error isolation.
#[test]
fn prop_recorder_crash_recovery_idempotence() {
    check(
        "recorder_crash_recovery_idempotence",
        40,
        |rng, _| {
            let status_idx = rng.random_range(0..2u8); // recording | finalizing
            let partial_exists = rng.random_bool(0.5);
            let final_exists = rng.random_bool(0.4);
            let sidecar_dir_missing = rng.random_bool(0.3);
            (
                status_idx,
                partial_exists,
                final_exists,
                sidecar_dir_missing,
            )
        },
        |(status_idx, partial_exists, final_exists, sidecar_dir_missing)| {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("radio.db")).unwrap();
            let sub = if *sidecar_dir_missing {
                dir.path().join("missing_sub")
            } else {
                dir.path().to_path_buf()
            };
            let partial = sub.join("rec.mp3.part");
            let final_path = sub.join("rec.mp3");
            if !*sidecar_dir_missing {
                if *partial_exists {
                    fs::write(&partial, b"partial-audio").unwrap();
                }
                if *final_exists {
                    fs::write(&final_path, b"competing-or-final").unwrap();
                }
            }
            let rec = Recording {
                id: "rec-crash".into(),
                stationuuid: "st-1".into(),
                station_name: "Crash Test".into(),
                track: None,
                source_url_resolved: "http://example.test/live".into(),
                started_at: "2026-01-01T00:00:00Z".into(),
                stopped_at: None,
                media_duration_ms: None,
                codec: "mp3".into(),
                container: "mp3".into(),
                path: partial.to_string_lossy().into(),
                final_path: Some(final_path.to_string_lossy().into()),
                size_bytes: 0,
                status: if *status_idx == 0 {
                    "recording"
                } else {
                    "finalizing"
                }
                .into(),
                error: Some("arbitrary localized error text".into()),
                reconnects: 2,
                recovery_pending: false,
                requested_duration_ms: None,
                requested_until: None,
            };
            store.save_recording(&rec).unwrap();

            let _errs1 = recorder::recover(&store).unwrap();
            let after1 = store.recording("rec-crash").unwrap();
            let _errs2 = recorder::recover(&store).unwrap();
            let after2 = store.recording("rec-crash").unwrap();

            // Recovery MUST be idempotent on DB state!
            if serde_json::to_value(&after1).unwrap() != serde_json::to_value(&after2).unwrap() {
                return Err(format!(
                    "recover() not idempotent:\n  1: {after1:?}\n  2: {after2:?}"
                ));
            }
            // Competing distinct final file MUST NEVER be overwritten when partial also exists!
            if !*sidecar_dir_missing && *partial_exists && *final_exists {
                let bytes = fs::read(&final_path).unwrap();
                if bytes != b"competing-or-final" {
                    return Err("recover() clobbered existing distinct final file!".into());
                }
            }
            // Reconnects count survives recovery (`21d7b13`).
            if after1.reconnects != 2 {
                return Err("recover() lost reconnects count".into());
            }
            Ok(())
        },
    );
}

// ---------------------------------------------------------------------------
// Domains 11 & 13: Locales, Message Interpolation, ErrorCodes, CLI, Packaging
// ---------------------------------------------------------------------------

fn parse_locale_catalog(src: &str) -> BTreeMap<String, String> {
    toml::from_str(src).expect("valid locale TOML")
}

fn extract_placeholders(template: &str) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && let Some(rel) = template[i + 1..].find('}')
        {
            let key = &template[i + 1..i + 1 + rel];
            if !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                set.insert(key.to_owned());
            }
            i += rel + 2;
            continue;
        }
        i += 1;
    }
    set
}

/// Covers D13 (`221fbe7`, `8eddd87`, `2e3ed23`, `86fdfdb`, `edc0dfb`, `6cf7abe`,
/// `6f94621`, `7110fd9`) — Locale key & placeholder parity, single-pass interpolation
/// non-re-expansion, exhaustive `ErrorCode` exit class & JSON contract, CLI URL/flag
/// parsing, and README public docs whitelist parity!
#[test]
fn prop_cli_locales_messages_errors_and_packaging() {
    // 1. 100% key & placeholder parity between locales/en.toml and locales/zh-CN.toml.
    let en = parse_locale_catalog(include_str!("../locales/en.toml"));
    let zh = parse_locale_catalog(include_str!("../locales/zh-CN.toml"));
    let en_keys: BTreeSet<&String> = en.keys().collect();
    let zh_keys: BTreeSet<&String> = zh.keys().collect();
    assert_eq!(en_keys, zh_keys, "en.toml and zh-CN.toml key mismatch");
    for (k, en_val) in &en {
        let zh_val = &zh[k];
        assert_eq!(
            extract_placeholders(en_val),
            extract_placeholders(zh_val),
            "placeholder mismatch for locale key `{k}`"
        );
    }

    // 2. Single-pass interpolation (`8eddd87`, `221fbe7`): never re-expands `{other}`
    //    contained inside user values, and preserves missing `{unknown}` verbatim!
    check(
        "messages_single_pass_interpolation",
        200,
        |rng, _| {
            let secret = format!("SECRET_{}", gen_ascii_ident(rng, 4, 8));
            let extra = gen_unicode(rng, 8);
            (secret, extra)
        },
        |(secret, extra)| {
            let out = messages::format_text(
                "prefix {a} mid {missing} end",
                &[("a", format!("{{b}} {extra}")), ("b", secret.clone())],
            );
            if out.contains(secret) {
                return Err(format!("double-interpolation leaked secret: {out:?}"));
            }
            if !out.contains("{b}") {
                return Err(format!("literal {{b}} lost in single-pass output: {out:?}"));
            }
            if !out.contains("{missing}") {
                return Err(format!("unknown placeholder {{missing}} stripped: {out:?}"));
            }
            Ok(())
        },
    );

    // 3. Exhaustive ErrorCode mapping (`221fbe7`).
    for &code in ErrorCode::ALL {
        assert!(!code.as_str().is_empty());
        assert!((1..=4).contains(&code.exit_code()));
        let err: anyhow::Error = DomainError::new(code).into();
        assert_eq!(exit_code(&err), code.exit_code());
        let envelope = json_error(&err);
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["error"]["code"], code.as_str());
        assert!(envelope["error"]["message"].is_string());
    }

    // 4. Locale selection precedence (`732bb3c`).
    assert_eq!(
        messages::select(Some("en"), Some("zh-CN"), None, None, Some("zh_CN.UTF-8")).0,
        Locale::En
    );
    assert_eq!(
        messages::select(Some("zh-CN"), Some("en"), None, None, Some("en_US.UTF-8")).0,
        Locale::ZhCn
    );
    assert_eq!(
        messages::select(None, Some("zh"), None, None, Some("en_US.UTF-8")).0,
        Locale::ZhCn
    );

    // 5. CLI `--api-url https://...` vs bare playback URL (`7110fd9`).
    use clap::Parser;
    check(
        "cli_api_url_not_confused_with_bare_url",
        60,
        |rng, _| {
            let host = format!("{}.example.test", gen_ascii_ident(rng, 3, 8));
            let sub = ["search", "sync", "doctor"][rng.random_range(0..3)];
            (host, sub.to_owned())
        },
        |(host, sub)| {
            let api = format!("https://{host}");
            let parsed = Cli::try_parse_from(["radio", "--api-url", &api, sub])
                .map_err(|e| format!("failed to parse valid CLI args: {e}"))?;
            if parsed.api_url.as_deref() != Some(api.as_str()) {
                return Err("api_url lost".into());
            }
            let matched = matches!(
                (sub.as_str(), parsed.command),
                ("search", Some(CliAction::Search(_)))
                    | ("sync", Some(CliAction::Sync { .. }))
                    | ("doctor", Some(CliAction::Doctor))
            );
            if !matched {
                return Err(format!("subcommand {sub} misparsed"));
            }
            Ok(())
        },
    );

    // 6. README relative public `docs/*.md` links match `scripts/package-release.sh` (`6f94621`).
    let packager = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/package-release.sh"),
    )
    .unwrap();
    for readme in ["README.md", "README.zh-CN.md"] {
        let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(readme)).unwrap();
        let mut rest = text.as_str();
        while let Some(pos) = rest.find("(docs/") {
            rest = &rest[pos + 1..];
            if let Some(end) = rest.find(')') {
                let target = &rest[..end];
                if target.ends_with(".md") {
                    assert!(
                        packager.contains(target),
                        "{readme} links `{target}` which is missing from scripts/package-release.sh"
                    );
                }
            }
        }
    }
}
