mod support;
use radio_cli::{directory::Directory, model::Station, store::Store};
use std::sync::{Arc, atomic::AtomicBool};
use support::{Server, response};

#[test]
fn engine_exposes_directory_operations_without_mutable_session_access() {
    use radio_cli::engine::Engine;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let station = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Directory station".into(),
        ..Station::default()
    };
    let rows = serde_json::to_vec(std::slice::from_ref(&station)).unwrap();
    let clicks = Arc::new(AtomicUsize::new(0));
    let observed = clicks.clone();
    let server = Server::new(move |request, stream| {
        if request.starts_with("POST /json/url/") {
            observed.fetch_add(1, Ordering::Relaxed);
            response(stream, 200, "application/json", b"{}");
        } else {
            response(stream, 200, "application/json", &rows);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let config = support::config_with_api(dir.path(), &server.url);
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(engine.bootstrap().unwrap(), 1);
    assert_eq!(engine.sync(|_| {}).unwrap(), 1);
    assert_eq!(engine.sync_with_policy(|_| {}, true).unwrap(), 1);
    assert_eq!(
        engine
            .refresh_station(&station.stationuuid)
            .unwrap()
            .unwrap()
            .name,
        station.name,
    );
    engine.report_click(&station.stationuuid).unwrap();
    assert_eq!(clicks.load(Ordering::Relaxed), 1);
}

#[test]
fn engine_exposes_custom_station_mutations_without_mutable_session_access() {
    use radio_cli::{
        engine::Engine,
        service::{StationChange, StationCommand},
    };

    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let StationChange::Added(station) = engine
        .change_station(StationCommand::Add {
            name: "Custom".into(),
            url: "https://example.test/live".into(),
            backups: vec![],
        })
        .unwrap()
    else {
        panic!("expected the added station")
    };
    let uuid = station.stationuuid;
    assert!(engine.toggle_favorite(&uuid).unwrap());
    let StationChange::Backups { urls, .. } = engine
        .change_station(StationCommand::Backups {
            uuid: uuid.clone(),
            add: vec!["https://example.test/backup".into()],
            remove: vec![],
        })
        .unwrap()
    else {
        panic!("expected backup URLs")
    };
    assert_eq!(urls, ["https://example.test/backup"]);
    engine
        .change_station(StationCommand::Edit {
            uuid: uuid.clone(),
            name: Some("Renamed".into()),
            url: None,
            backups: vec![],
        })
        .unwrap();
    assert_eq!(engine.store().station(&uuid).unwrap().name, "Renamed");
    let StationChange::Removed {
        placeholder_kept, ..
    } = engine
        .change_station(StationCommand::Remove {
            uuid: uuid.clone(),
            keep_references: true,
        })
        .unwrap()
    else {
        panic!("expected removal details")
    };
    assert!(placeholder_kept);
    assert!(!engine.store().station(&uuid).unwrap().active);
}

#[test]
fn server_pagination_failure_preserves_previous_snapshot() {
    let station = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Test".into(),
        active: true,
        ..Station::default()
    };
    let rows = serde_json::to_vec(&vec![station.clone(); 1000]).unwrap();
    let server = Server::new(move |request, stream| {
        assert!(request.to_lowercase().contains("user-agent: radio-cli/"));
        if request.contains("offset=1000") {
            response(stream, 500, "application/json", b"{}");
        } else {
            response(stream, 200, "application/json", &rows);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    config.settings.api_url = Some(server.url.clone());
    let mut store = Store::open(&dir.path().join("radio.db")).unwrap();
    store.upsert(&station).unwrap();
    let mut client = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
    assert!(client.sync(&mut store, |_| {}).is_err());
    assert_eq!(store.count().unwrap(), 1);
    assert!(store.meta("last_sync").unwrap().is_none());
}

#[test]
fn sync_fetches_pages_and_deduplicates_uuid() {
    let first = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "First".into(),
        favicon: "https://example.test/logo.png".into(),
        ..Station::default()
    };
    let last = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Last".into(),
        ..Station::default()
    };
    let page = serde_json::to_vec(&vec![first.clone(); 1000]).unwrap();
    let tail = serde_json::to_vec(&vec![last]).unwrap();
    let server = Server::new(move |request, stream| {
        response(
            stream,
            200,
            "application/json",
            if request.contains("offset=1000") {
                &tail
            } else {
                &page
            },
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    config.settings.api_url = Some(server.url.clone());
    let mut store = Store::open(&dir.path().join("radio.db")).unwrap();
    let mut client = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
    let mut progress = vec![];
    assert_eq!(client.sync(&mut store, |n| progress.push(n)).unwrap(), 2);
    assert_eq!(progress, vec![0, 1000, 1001]);
    assert_eq!(
        store.station(&first.stationuuid).unwrap().favicon,
        first.favicon
    );
}

#[test]
fn invalid_upstream_identity_does_not_truncate_pagination() {
    let invalid = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: " \t\n".into(),
        ..Station::default()
    };
    let valid = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Valid tail".into(),
        ..Station::default()
    };
    let page = serde_json::to_vec(&vec![invalid; 1000]).unwrap();
    let tail = serde_json::to_vec(&vec![valid]).unwrap();
    let server = Server::new(move |request, stream| {
        response(
            stream,
            200,
            "application/json",
            if request.contains("offset=1000") {
                &tail
            } else {
                &page
            },
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    config.settings.api_url = Some(server.url.clone());
    let mut store = Store::open(&dir.path().join("radio.db")).unwrap();
    let mut client = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(client.sync(&mut store, |_| {}).unwrap(), 1);
    assert_eq!(store.count().unwrap(), 1);
}

#[test]
fn shrink_requires_diagnosable_explicit_acceptance() {
    let row = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "new".into(),
        ..Station::default()
    };
    let body = serde_json::to_vec(&vec![row]).unwrap();
    let server = Server::new(move |_, s| response(s, 200, "application/json", &body));
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    config.settings.api_url = Some(server.url.clone());
    let mut store = Store::open(&dir.path().join("radio.db")).unwrap();
    for i in 0..8 {
        store
            .upsert(&Station {
                stationuuid: uuid::Uuid::new_v4().to_string(),
                name: format!("old {i}"),
                active: true,
                ..Station::default()
            })
            .unwrap();
    }
    let mut directory = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
    assert!(
        directory
            .sync(&mut store, |_| {})
            .unwrap_err()
            .to_string()
            .contains("accept-shrink")
    );
    assert_eq!(store.count().unwrap(), 8);
    let report: serde_json::Value =
        serde_json::from_str(&store.meta("last_sync_attempt").unwrap().unwrap()).unwrap();
    assert_eq!(report["raw"], 1);
    assert_eq!(report["previous"], 8);
    assert_eq!(report["server"], server.url);
    assert_eq!(
        directory
            .sync_with_policy(&mut store, |_| {}, true)
            .unwrap(),
        1
    );
    assert_eq!(store.count().unwrap(), 1);
}

#[test]
fn publication_failure_preserves_the_catalog_and_records_the_failed_attempt() {
    let new = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "new".into(),
        ..Default::default()
    };
    let body = serde_json::to_vec(&[new]).unwrap();
    let server = Server::new(move |_, s| response(s, 200, "application/json", &body));
    for (trigger, message) in [
        ("SELECT RAISE(ABORT, 'injected abort')", "injected abort"),
        (
            "SELECT RAISE(ROLLBACK, 'injected rollback')",
            "injected rollback",
        ),
        (
            "INSERT INTO deferred_check VALUES ('missing')",
            "FOREIGN KEY constraint failed",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = support::config_with_api(dir.path(), &server.url);
        let db = dir.path().join("radio.db");
        let mut store = Store::open(&db).unwrap();
        let old = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: "old".into(),
            active: true,
            ..Default::default()
        };
        store.upsert(&old).unwrap();
        store.set_meta("last_sync", "prior success").unwrap();
        store.set_meta("last_sync_attempt", "{}").unwrap();
        rusqlite::Connection::open(db)
            .unwrap()
            .execute_batch(&format!(
                "CREATE TABLE deferred_check (id TEXT REFERENCES stations(uuid) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER fail_publication BEFORE INSERT ON stations BEGIN {trigger}; END;"
            ))
            .unwrap();
        let mut directory = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
        let error = directory.sync(&mut store, |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains(message));
        assert!(store.station(&old.stationuuid).unwrap().active);
        assert_eq!(store.directory_count().unwrap(), 1);
        assert_eq!(
            store.meta("last_sync").unwrap().as_deref(),
            Some("prior success")
        );
        let report: serde_json::Value =
            serde_json::from_str(&store.meta("last_sync_attempt").unwrap().unwrap()).unwrap();
        assert_eq!(report["server"], server.url);
        assert_eq!(report["previous"], 1);
        assert_eq!(report["unique"], 1);
        assert!(report["error"].as_str().unwrap().contains(message));
        assert_eq!(report["attempts"][0]["error"], report["error"]);
    }
}

#[test]
fn shrink_policy_uses_the_catalog_active_at_publication() {
    let stations: Vec<_> = (0..10)
        .map(|i| Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: format!("station {i}"),
            ..Station::default()
        })
        .collect();
    let body = serde_json::to_vec(&stations[..2]).unwrap();
    let server = Server::new(move |_, s| response(s, 200, "application/json", &body));
    let dir = tempfile::tempdir().unwrap();
    let config = support::config_with_api(dir.path(), &server.url);
    let db = dir.path().join("radio.db");
    let mut store = Store::open(&db).unwrap();
    let mut other = Store::open(&db).unwrap();
    let mut directory = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(directory.sync(&mut store, |_| {}).unwrap(), 2);
    for accept in [false, true] {
        let result = directory.sync_with_policy(
            &mut store,
            |received| {
                if received > 0 {
                    other.begin_sync().unwrap();
                    other.stage(&stations).unwrap();
                    assert_eq!(other.finish_sync().unwrap(), 10);
                }
            },
            accept,
        );
        if accept {
            assert_eq!(result.unwrap(), 2);
        } else {
            assert!(result.unwrap_err().to_string().contains("accept-shrink"));
        }
        assert_eq!(
            store.directory_count().unwrap(),
            if accept { 2 } else { 10 }
        );
        let report: serde_json::Value =
            serde_json::from_str(&store.meta("last_sync_attempt").unwrap().unwrap()).unwrap();
        assert_eq!(report["previous"], 10);
        assert_eq!(report["attempts"][0]["previous"], 10);
        assert_eq!(report["unique"], 2);
        assert_eq!(report["shrink_requires_acceptance"], true);
        assert_eq!(report["accepted"], accept);
    }
}

#[test]
fn refresh_rejects_a_different_station_identity() {
    let wrong = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "wrong".into(),
        ..Station::default()
    };
    let body = serde_json::to_vec(&vec![wrong]).unwrap();
    let server = Server::new(move |_, s| response(s, 200, "application/json", &body));
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    config.settings.api_url = Some(server.url.clone());
    let mut directory = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
    assert!(
        directory
            .refresh(&uuid::Uuid::new_v4().to_string())
            .unwrap()
            .is_none()
    );
}

#[test]
fn bootstrap_counts_valid_rows_and_keeps_custom_stations() {
    let valid = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Valid".into(),
        ..Station::default()
    };
    let mut invalid = valid.clone();
    invalid.stationuuid = "invalid".into();
    let body = serde_json::to_vec(&vec![invalid, valid.clone(), valid.clone()]).unwrap();
    let server = Server::new(move |_, s| response(s, 200, "application/json", &body));
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    config.settings.api_url = Some(server.url.clone());
    let mut store = Store::open(&dir.path().join("radio.db")).unwrap();
    let mut custom = valid.clone();
    custom.name = "Custom".into();
    custom.custom = true;
    custom.active = true;
    store.upsert(&custom).unwrap();
    let mut directory = Directory::new(&config, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(directory.bootstrap(&mut store).unwrap(), 2);
    assert_eq!(store.count().unwrap(), 1);
    assert_eq!(store.station(&valid.stationuuid).unwrap().name, "Custom");
}
