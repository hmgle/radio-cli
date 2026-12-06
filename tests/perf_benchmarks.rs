//! Opt-in release benchmarks measuring Tier 1 & Tier 2 optimizations on local
//! deterministic datasets (200k stations, 30k tags, 10k podcast episodes).
//!
//! Run with:
//!   cargo test --release --test perf_benchmarks --locked -- --ignored --nocapture --test-threads=1
use radio_cli::{
    clean_text,
    model::{FacetKind, Filter, Page, Sort, Station},
    podcast::{self, Action, Episode, Feed, LibraryQuery, Preview, transcript},
    store::Store,
};
use std::{
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

fn measure(mut work: impl FnMut(), reps: usize) -> f64 {
    // Warmup once, then return median in milliseconds.
    work();
    let mut samples = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t0 = Instant::now();
        work();
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

#[test]
#[ignore]
fn catalog_200k_hot_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("radio.db");
    let mut store = Store::open(&path).unwrap();

    // Stage 200,000 stations with 30,000 distinct tags, 50 favorites, 50 custom rows.
    store.begin_sync().unwrap();
    for page in 0..200usize {
        let rows: Vec<Station> = (0..1000usize)
            .map(|i| {
                let id = page * 1000 + i;
                Station {
                    stationuuid: uuid::Uuid::from_u128(id as u128 + 1).to_string(),
                    name: format!("Station {id:06} Jazz"),
                    url: format!("http://example.test/{id}"),
                    countrycode: if id % 4 == 0 { "US" } else { "DE" }.into(),
                    language: "english".into(),
                    tags: format!("tag_{:05},jazz", id % 30_000),
                    clickcount: (id % 5000) as u64,
                    votes: (id % 5000) as u64,
                    bitrate: ((id % 4) * 64) as u32,
                    active: true,
                    ..Station::default()
                }
            })
            .collect();
        store.stage(&rows).unwrap();
    }
    store.finish_sync().unwrap();

    for i in 0..50usize {
        let uuid = uuid::Uuid::from_u128((i * 1000) as u128 + 1).to_string();
        store.favorite(&uuid, true).unwrap();
        let custom = Station {
            stationuuid: uuid::Uuid::from_u128(900_000 + i as u128).to_string(),
            name: format!("Custom Station {i}"),
            url: format!("http://custom.test/{i}"),
            countrycode: "US".into(),
            tags: "jazz".into(),
            bitrate: 128,
            custom: true,
            active: true,
            ..Station::default()
        };
        store.upsert(&custom).unwrap();
    }

    let conn = rusqlite::Connection::open(&path).unwrap();

    // 1. Favorites query (baseline full scan + EXISTS vs optimized favorites CROSS JOIN)
    let fav_filter = Filter {
        favorites: true,
        limit: 100,
        ..Filter::default()
    };
    let fav_base = measure(
        || {
            let mut s = conn.prepare("SELECT s.json FROM stations s NOT INDEXED WHERE EXISTS(SELECT 1 FROM favorites f WHERE f.uuid=s.uuid) ORDER BY s.popularity DESC,s.name,s.uuid LIMIT 100").unwrap();
            let n = s.query_map([], |r| r.get::<_, String>(0)).unwrap().count();
            std::hint::black_box(n);
        },
        7,
    );
    let fav_opt = measure(
        || {
            std::hint::black_box(store.search(&fav_filter).unwrap());
        },
        15,
    );
    println!(
        "200k favorites search:       baseline {:7.2} ms | opt {:6.3} ms | speedup {:6.1}x",
        fav_base,
        fav_opt,
        fav_base / fav_opt.max(1e-6)
    );

    // 2. Custom stations query (baseline full scan vs partial station_custom index)
    let custom_filter = Filter {
        custom: true,
        limit: 100,
        ..Filter::default()
    };
    let custom_base = measure(
        || {
            let mut s = conn.prepare("SELECT s.json FROM stations s NOT INDEXED WHERE s.custom=1 ORDER BY s.popularity DESC,s.name,s.uuid LIMIT 100").unwrap();
            let n = s.query_map([], |r| r.get::<_, String>(0)).unwrap().count();
            std::hint::black_box(n);
        },
        7,
    );
    let custom_opt = measure(
        || {
            std::hint::black_box(store.search(&custom_filter).unwrap());
        },
        15,
    );
    println!(
        "200k custom search:          baseline {:7.2} ms | opt {:6.3} ms | speedup {:6.1}x",
        custom_base,
        custom_opt,
        custom_base / custom_opt.max(1e-6)
    );

    // 3. Sort::Votes page 0 (baseline full JSON scan + temp sort vs station_votes index)
    let votes_filter = Filter {
        sort: Sort::Votes,
        limit: 100,
        ..Filter::default()
    };
    let votes_base = measure(
        || {
            let mut s = conn.prepare("SELECT s.json FROM stations s NOT INDEXED WHERE s.active=1 ORDER BY json_extract(s.json,'$.votes') DESC,s.name,s.uuid LIMIT 100").unwrap();
            let n = s.query_map([], |r| r.get::<_, String>(0)).unwrap().count();
            std::hint::black_box(n);
        },
        5,
    );
    let votes_opt = measure(
        || {
            std::hint::black_box(store.search(&votes_filter).unwrap());
        },
        15,
    );
    println!(
        "200k Sort::Votes page 0:     baseline {:7.2} ms | opt {:6.3} ms | speedup {:6.1}x",
        votes_base,
        votes_opt,
        votes_base / votes_opt.max(1e-6)
    );

    // 4. Store::random() (baseline ORDER BY random() full sort vs rowid rejection sampling)
    let rand_filter = Filter::default();
    let rand_base = measure(
        || {
            let mut s = conn
                .prepare("SELECT s.json FROM stations s WHERE s.active=1 ORDER BY random() LIMIT 1")
                .unwrap();
            let row: String = s.query_row([], |r| r.get(0)).unwrap();
            std::hint::black_box(row);
        },
        5,
    );
    let rand_opt = measure(
        || {
            std::hint::black_box(store.random(&rand_filter, &[]).unwrap());
        },
        31,
    );
    println!(
        "200k Store::random():        baseline {:7.2} ms | opt {:6.3} ms | speedup {:6.1}x",
        rand_base,
        rand_opt,
        rand_base / rand_opt.max(1e-6)
    );

    // 5. facets_limited() prefix on 30,000 tags (baseline LIKE scan vs SARGable B-tree range seek)
    let facet_base = measure(
        || {
            let mut s = conn.prepare("SELECT value,n FROM facets_cache WHERE kind=2 AND n>0 AND lower(value) LIKE 'tag_123%' ORDER BY value LIMIT 100").unwrap();
            let n = s
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .unwrap()
                .count();
            std::hint::black_box(n);
        },
        15,
    );
    let facet_opt = measure(
        || {
            std::hint::black_box(
                store
                    .facets_limited(FacetKind::Tag, "tag_123", 100)
                    .unwrap(),
            );
        },
        31,
    );
    println!(
        "30k facets_limited prefix:   baseline {:7.2} ms | opt {:6.3} ms | speedup {:6.1}x",
        facet_base,
        facet_opt,
        facet_base / facet_opt.max(1e-6)
    );

    // 6. Broad tag+country filter page 0 (baseline full scan+temp sort vs bounded top-K sort probe)
    let broad_filter = Filter {
        country: Some("US".into()),
        tag: Some("jazz".into()),
        limit: 100,
        ..Filter::default()
    };
    let broad_base = measure(
        || {
            let mut s = conn.prepare("SELECT s.json FROM stations s NOT INDEXED WHERE s.active=1 AND s.country='US' AND instr(s.tags,',jazz,')>0 ORDER BY s.popularity DESC,s.name,s.uuid LIMIT 100").unwrap();
            let n = s.query_map([], |r| r.get::<_, String>(0)).unwrap().count();
            std::hint::black_box(n);
        },
        5,
    );
    let broad_opt = measure(
        || {
            std::hint::black_box(store.search(&broad_filter).unwrap());
        },
        15,
    );
    println!(
        "200k country+tag page 0:     baseline {:7.2} ms | opt {:6.3} ms | speedup {:6.1}x",
        broad_base,
        broad_opt,
        broad_base / broad_opt.max(1e-6)
    );
}

#[test]
#[ignore]
fn podcast_10k_and_cpu_hot_paths() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = radio_cli::config::Config::load(None, Some(dir.path()), Some("http://127.0.0.1:1"))
        .unwrap();
    cfg.prepare().unwrap();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();

    // Populate 20 shows x 500 episodes = 10,000 podcast episodes
    let mut feed_ids = Vec::new();
    let mut first_preview = None;
    let mut first_feed = None;
    for f in 0..20usize {
        let eps: Vec<Episode> = (0..500usize)
            .map(|e| Episode {
                guid: Some(format!("f{f}-e{e}")),
                title: format!("Show {f:02} Episode {e:04}"),
                description: format!("Plain description for episode {e} of show {f}."),
                url: format!("https://example.test/f{f}/e{e}.mp3"),
                published: Some(format!(
                    "2026-{:02}-{:02}T{:02}:00:00+00:00",
                    1 + (e % 12),
                    1 + (e % 28),
                    e % 24
                )),
                duration_ms: Some(1_800_000),
                ..Default::default()
            })
            .collect();
        let preview = Preview {
            feed: Feed {
                url: format!("https://example.test/feed-{f}.xml"),
                title: format!("Podcast Show {f:02}"),
                author: format!("Author {f}"),
                ..Default::default()
            },
            episodes: eps,
        };
        let feed = store
            .podcast_subscribe(&preview, &preview.feed.url)
            .unwrap();
        if f == 0 {
            first_preview = Some(preview);
            first_feed = Some(feed.clone());
        }
        feed_ids.push(feed.id);
    }

    // Mark 100 episodes as in-progress (continue view) and 100 as saved
    let first_eps = store.podcast_episodes(&feed_ids[0]).unwrap();
    for ep in first_eps.iter().take(100) {
        store
            .podcast_progress(ep, 120_000, Some(1_800_000), false)
            .unwrap();
        store.podcast_save_episode(&ep.id, false).unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));

    // 1. Podcast Continue view on 10,000 episodes (concrete SQL + podcast_continue partial index)
    let continue_ms = measure(
        || {
            let q = LibraryQuery {
                view: "continue".into(),
                ..Default::default()
            };
            std::hint::black_box(store.podcast_library(&q).unwrap());
        },
        15,
    );
    println!("10k podcast continue view:   opt {:6.3} ms", continue_ms);

    // 2. Podcast Action::Episodes page 0 (single JOIN eliminating 100x5 N+1 queries)
    let ep_page_ms = measure(
        || {
            let action = Action::Episodes {
                id: feed_ids[0].clone(),
                query: String::new(),
                page: Page {
                    limit: 100,
                    offset: 0,
                    all: false,
                },
            };
            std::hint::black_box(podcast::manage(&cfg, &store, action, &stop).unwrap());
        },
        15,
    );
    println!("10k podcast episodes page:   opt {:6.3} ms", ep_page_ms);

    // 3. Podcast Action::List (20 feeds across 10,000 episodes in single grouped JOIN)
    let list_ms = measure(
        || {
            let action = Action::List {
                page: Page {
                    limit: 100,
                    offset: 0,
                    all: false,
                },
                query: String::new(),
            };
            std::hint::black_box(podcast::manage(&cfg, &store, action, &stop).unwrap());
        },
        15,
    );
    println!("10k podcast list (20 shows): opt {:6.3} ms", list_ms);

    // 4. Unchanged 500-episode refresh merge (bulk HashMap skip vs per-episode DB writes)
    let preview = first_preview.unwrap();
    let merge_ms = measure(
        || {
            let latest = store
                .podcast_feed(&first_feed.as_ref().unwrap().id)
                .unwrap();
            store
                .podcast_refresh_merge(&latest, Some(preview.clone()))
                .unwrap();
        },
        9,
    );
    println!("500-ep unchanged refresh:    opt {:6.3} ms", merge_ms);

    // 5. Transcript SRT parsing (1,000 plain-text cues, plain-text fast path vs HTML scraper)
    let mut srt = String::new();
    for i in 0..1000u64 {
        srt.push_str(&format!(
            "{}\n{:02}:{:02}:{:02},000 --> {:02}:{:02}:{:02},500\nThis is a plain spoken subtitle cue number {i}.\n\n",
            i + 1,
            i / 3600,
            i / 60 % 60,
            i % 60,
            i / 3600,
            i / 60 % 60,
            i % 60
        ));
    }
    let srt_bytes = srt.as_bytes();
    let srt_ms = measure(
        || {
            std::hint::black_box(transcript::parse(srt_bytes).unwrap());
        },
        15,
    );
    println!("1,000-cue plain SRT parse:   opt {:6.3} ms", srt_ms);

    // 6. clean_text ASCII fast-path throughput (10,000 calls)
    let sample = "NPR Jazz 24/7 - Live from Seattle (128 kbps MP3)";
    let clean_ms = measure(
        || {
            for _ in 0..10_000 {
                std::hint::black_box(clean_text(sample));
            }
        },
        15,
    );
    println!("10k clean_text ASCII calls:  opt {:6.3} ms", clean_ms);
}
