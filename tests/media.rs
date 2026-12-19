mod support;
use radio_cli::{
    engine::Engine,
    model::Station,
    player::{Event, Player},
    recorder::{self, Recorder},
    store::Store,
};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::Command,
    sync::{Arc, atomic::AtomicBool},
    thread,
    time::{Duration, Instant},
};
use support::{Server, response};

fn sample(url: &str) -> Station {
    Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Test / 电台".into(),
        url: url.into(),
        url_resolved: url.into(),
        custom: true,
        active: true,
        ..Station::default()
    }
}

#[test]
fn direct_url_reconnects_after_confirmed_playback_without_persisting_history() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    config.settings.mpv = support::fake_mpv(dir.path()).to_string_lossy().into_owned();
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    engine
        .store()
        .set_meta("pref_last_station", "remembered")
        .unwrap();
    engine.play("https://example.test/live-eof").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !matches!(
        engine.status().playback_state,
        radio_cli::engine::PlaybackState::Reconnecting { .. }
    ) {
        engine.tick().unwrap();
        assert!(!engine.playback_failed(), "{:?}", engine.status());
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(engine.store().count().unwrap(), 0);
    assert_eq!(
        engine.store().meta("pref_last_station").unwrap().as_deref(),
        Some("remembered")
    );
    let conn = rusqlite::Connection::open(engine.config().data_dir.join("radio.db")).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM history", [], |r| r.get::<_, usize>(0))
            .unwrap(),
        0
    );
    engine.stop_playback().unwrap();
    engine.tick().unwrap();
    assert!(!engine.playback_active());
}

#[test]
fn direct_url_playback_is_ephemeral_and_failures_leave_no_playing_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    config.settings.mpv = support::fake_mpv(dir.path()).to_string_lossy().into_owned();
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    engine
        .store()
        .set_meta("pref_last_station", "remembered")
        .unwrap();
    engine.play("https://example.com/live").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !engine.status().playing() {
        engine.tick().unwrap();
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        engine.status().station.as_ref().unwrap().name,
        "example.com/live"
    );
    assert_eq!(engine.store().count().unwrap(), 0);
    assert_eq!(
        engine.store().meta("pref_last_station").unwrap().as_deref(),
        Some("remembered")
    );
    let conn = rusqlite::Connection::open(engine.config().data_dir.join("radio.db")).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM history", [], |r| r.get::<_, usize>(0))
            .unwrap(),
        0
    );
    let error = engine.record_current(None, None).unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<radio_cli::error::DomainError>()
            .unwrap()
            .code,
        radio_cli::error::ErrorCode::EphemeralRecording
    );
    engine.stop_playback().unwrap();
    engine
        .play(&format!("https://example.com/{}", "long-path-".repeat(20)))
        .unwrap();
    let label = &engine.status().station.as_ref().unwrap().name;
    assert!(label.starts_with("example.com/"));
    assert_eq!(label.chars().count(), 60);
    engine.play("https://example.com/fail").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !engine.playback_failed() {
        engine.tick().unwrap();
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!engine.status().playing());
    assert_eq!(engine.store().count().unwrap(), 0);
    let error = engine.play("file:///etc/passwd").unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<radio_cli::error::DomainError>()
            .unwrap()
            .code,
        radio_cli::error::ErrorCode::InvalidUrl
    );
}

#[test]
fn native_formats_are_copied_and_finalized_with_sidecars() {
    for (encoder, format, codec, ext) in [
        ("libmp3lame", "mp3", "mp3", "mp3"),
        ("aac", "adts", "aac", "aac"),
        ("libvorbis", "ogg", "vorbis", "ogg"),
        ("libopus", "opus", "opus", "opus"),
    ] {
        let bytes = support::fixture(encoder, format);
        let server = Server::new(move |_, s| response(s, 200, "application/octet-stream", &bytes));
        let dir = tempfile::tempdir().unwrap();
        let mut config = support::config(dir.path());
        config.settings.normalize_loudness = true;
        config.settings.mpv = "/unused/for-recording/mpv".into();
        let store = Store::open(&dir.path().join("radio.db")).unwrap();
        let station = sample(&server.url);
        store.upsert(&station).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut recorder = Recorder::start(
            &config,
            &store,
            &station,
            &server.url,
            &config.recording_dir,
            Some(Duration::from_secs(2)),
            &stop,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !recorder.poll().unwrap() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
        let saved = recorder.finish(&config, &store, None).unwrap();
        assert_eq!(saved.status, "complete", "{:?}", saved);
        assert_eq!(saved.reconnects, 0);
        assert_eq!(saved.codec, codec);
        assert!(saved.path.ends_with(ext));
        assert!(saved.size_bytes > 0);
        assert!(saved.media_duration_ms.unwrap() > 1000);
        assert!(PathBuf::from(format!("{}.json", saved.path)).exists());
        assert!(!saved.path.contains("/电台/"));
        let probe = recorder::probe(&config, &saved.path, &stop).unwrap();
        assert_eq!(probe["streams"][0]["codec_name"], codec);
        assert_eq!(store.recordings(1).unwrap()[0].path, saved.path);
        let listing: Vec<_> = fs::read_dir(&config.recording_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            listing.len(),
            2,
            "temporary files should be removed after success"
        );
    }
}

#[test]
fn failures_preserve_partial_files_and_recovery_never_claims_completion() {
    use std::os::unix::fs::PermissionsExt;
    let bytes = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |_, s| response(s, 200, "audio/mpeg", &bytes));
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = sample(&server.url);
    store.upsert(&station).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let fake = dir.path().join("failing-ffmpeg");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf 'No space left on device\\n' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    config.settings.ffmpeg = fake.to_string_lossy().into();
    let mut r = Recorder::start(
        &config,
        &store,
        &station,
        &server.url,
        &config.recording_dir,
        None,
        &stop,
    )
    .unwrap();
    while !r.poll().unwrap() {
        thread::sleep(Duration::from_millis(10));
    }
    let saved = r.finish(&config, &store, None).unwrap();
    assert_eq!(saved.status, "failed");
    assert!(saved.path.ends_with(".part"));
    assert!(saved.error.unwrap().contains("No space"));
    config.settings.ffmpeg = "ffmpeg".into();
    let recorder = Recorder::start(
        &config,
        &store,
        &station,
        &server.url,
        &config.recording_dir,
        None,
        &stop,
    )
    .unwrap();
    let interrupted = recorder.record.clone();
    drop(recorder);
    recorder::recover(&store).unwrap();
    let recovered = store
        .recordings(100)
        .unwrap()
        .into_iter()
        .find(|r| r.id == interrupted.id)
        .unwrap();
    assert_eq!(recovered.status, "interrupted");
    assert!(recovered.stopped_at.is_some());
    assert!(PathBuf::from(recovered.path).exists());
}

#[test]
fn hls_aac_is_saved_as_native_aac() {
    let source = tempfile::tempdir().unwrap();
    let playlist = source.path().join("index.m3u8");
    let result = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=4",
            "-c:a",
            "aac",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_list_size",
            "0",
        ])
        .arg(&playlist)
        .status()
        .unwrap();
    assert!(result.success());
    let root = source.path().to_path_buf();
    let server = Server::new(move |request, stream| {
        let path = request
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .trim_start_matches('/');
        if path.contains("..") {
            response(stream, 404, "text/plain", b"");
            return;
        }
        match fs::read(root.join(path)) {
            Ok(bytes) => response(
                stream,
                200,
                if path.ends_with("m3u8") {
                    "application/vnd.apple.mpegurl"
                } else {
                    "video/mp2t"
                },
                &bytes,
            ),
            Err(_) => response(stream, 404, "text/plain", b""),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let url = format!("{}/index.m3u8", server.url);
    let station = sample(&url);
    store.upsert(&station).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let mut recorder = Recorder::start(
        &config,
        &store,
        &station,
        &url,
        &config.recording_dir,
        Some(Duration::from_secs(2)),
        &stop,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !recorder.poll().unwrap() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    let record = recorder.finish(&config, &store, None).unwrap();
    assert_eq!(record.status, "complete", "{record:?}");
    assert_eq!(record.codec, "aac");
}

#[test]
fn hls_segment_failures_count_as_potential_audio_gaps() {
    let source = tempfile::tempdir().unwrap();
    let playlist = source.path().join("index.m3u8");
    let result = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=4",
            "-c:a",
            "aac",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_list_size",
            "0",
        ])
        .arg(&playlist)
        .status()
        .unwrap();
    assert!(result.success());
    // Point the second segment at a missing file: the HLS demuxer reports a
    // failed segment open, skips it, and keeps recording the remaining audio.
    let mut lines: Vec<String> = fs::read_to_string(&playlist)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let segments: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.ends_with(".ts"))
        .map(|(index, _)| index)
        .collect();
    assert!(segments.len() >= 2, "{lines:?}");
    lines[segments[1]] = "missing.ts".to_owned();
    fs::write(&playlist, lines.join("\n") + "\n").unwrap();
    let root = source.path().to_path_buf();
    let server = Server::new(move |request, stream| {
        let path = request
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .trim_start_matches('/');
        if path.contains("..") {
            response(stream, 404, "text/plain", b"");
            return;
        }
        match fs::read(root.join(path)) {
            Ok(bytes) => response(
                stream,
                200,
                if path.ends_with("m3u8") {
                    "application/vnd.apple.mpegurl"
                } else {
                    "video/mp2t"
                },
                &bytes,
            ),
            Err(_) => response(stream, 404, "text/plain", b""),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let url = format!("{}/index.m3u8", server.url);
    let station = sample(&url);
    store.upsert(&station).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let mut recorder = Recorder::start(
        &config,
        &store,
        &station,
        &url,
        &config.recording_dir,
        Some(Duration::from_secs(2)),
        &stop,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !recorder.poll().unwrap() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    let record = recorder.finish(&config, &store, None).unwrap();
    // The skipped segment leaves a gap in the audio timeline, so the requested
    // duration is not fully captured; the file is retained as interrupted with
    // diagnostics, and the segment failures are counted as reconnects.
    assert_eq!(record.status, "interrupted", "{record:?}");
    assert!(record.reconnects >= 1, "{record:?}");
    assert!(
        record
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Failed to open segment")),
        "{record:?}"
    );
}

#[test]
fn recording_reconnects_after_truncated_live_aac_responses() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let bytes = support::fixture("aac", "adts");
    // Cover both missing startup parameters and a drop after recording began.
    for (first_bytes, seconds) in [(32, 2), (bytes.len(), 6)] {
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let audio = bytes.clone();
        let server = Server::new(move |_, stream| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                // Icecast-style live response: no length and a premature close.
                stream
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Type: audio/aac\r\n\r\n")
                    .unwrap();
                let _ = stream.write_all(&audio[..first_bytes]);
            } else {
                response(stream, 200, "audio/aac", &audio);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let config = support::config(dir.path());
        let store = Store::open(&dir.path().join("radio.db")).unwrap();
        let station = sample(&server.url);
        store.upsert(&station).unwrap();
        // The real startup probe uses a separate connection, so a successful
        // probe cannot guarantee that the recording connection stays healthy.
        let mut recorder = Recorder::start_with_info(
            &config,
            &store,
            &station,
            &server.url,
            &config.recording_dir,
            Some(Duration::from_secs(seconds)),
            serde_json::json!({"streams":[{"codec_name":"aac"}]}),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !recorder.poll().unwrap() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
        let record = recorder.finish(&config, &store, None).unwrap();
        assert_eq!(record.status, "complete", "{record:?}");
        assert!(record.media_duration_ms.unwrap() >= seconds * 1000 - 100);
        assert_eq!(record.reconnects, 1);
        assert_eq!(store.recordings(1).unwrap()[0].reconnects, 1);
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(format!("{}.json", record.path)).unwrap()).unwrap();
        assert_eq!(metadata["reconnects"], 1);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }
}

#[test]
fn recording_reconnects_are_bounded_and_keep_failure_diagnostics() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let bytes = support::fixture("aac", "adts");
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let server = Server::new(move |_, stream| {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            stream
                .write_all(b"HTTP/1.0 200 OK\r\nContent-Type: audio/aac\r\n\r\n")
                .unwrap();
            let _ = stream.write_all(&bytes);
        } else {
            response(stream, 503, "text/plain", b"unavailable");
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = sample(&server.url);
    store.upsert(&station).unwrap();
    let mut recorder = Recorder::start_with_info(
        &config,
        &store,
        &station,
        &server.url,
        &config.recording_dir,
        Some(Duration::from_secs(30)),
        serde_json::json!({"streams":[{"codec_name":"aac"}]}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !recorder.poll().unwrap() {
        assert!(Instant::now() < deadline, "reconnects must be bounded");
        thread::sleep(Duration::from_millis(20));
    }
    let record = recorder.finish(&config, &store, None).unwrap();
    assert_ne!(record.status, "complete", "{record:?}");
    assert!(record.path.ends_with(".part"));
    assert!(record.size_bytes > 0);
    let error = record.error.unwrap();
    assert!(error.contains("Stream ends prematurely"), "{error}");
    assert!(error.contains("503"), "{error}");
    assert!((2..=4).contains(&requests.load(Ordering::SeqCst)));
}

#[test]
fn recording_failure_keeps_recent_multiline_diagnostics_with_equals_signs() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = sample("https://example.com/live");
    store.upsert(&station).unwrap();
    let backend = dir.path().join("noisy-ffmpeg");
    fs::write(
        &backend,
        format!(
            "#!/bin/sh\ncat <<'RADIO_TEST_STDERR' >&2\nobsolete warning\n{}\nout_time_us=0\nprogress=end\n\u{1b}sample_rate=0: 最后的错误\nCould not write header\nRADIO_TEST_STDERR\nexit 1\n",
            "重复诊断\n".repeat(2000)
        ),
    )
    .unwrap();
    fs::set_permissions(&backend, fs::Permissions::from_mode(0o700)).unwrap();
    config.settings.ffmpeg = backend.to_string_lossy().into();
    let mut recorder = Recorder::start_with_info(
        &config,
        &store,
        &station,
        station.primary_url(),
        &config.recording_dir,
        None,
        serde_json::json!({"streams":[{"codec_name":"aac"}]}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !recorder.poll().unwrap() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let record = recorder.finish(&config, &store, None).unwrap();
    assert_eq!(record.status, "failed");
    let error = record.error.as_deref().unwrap();
    assert!(error.len() <= 8192 + 128);
    assert!(!error.contains("obsolete warning"));
    assert!(!error.contains("out_time_us="));
    assert!(!error.contains("progress="));
    assert!(!error.contains('\u{1b}'));
    assert!(error.contains("sample_rate=0: 最后的错误\nCould not write header"));
    let sidecar: serde_json::Value =
        serde_json::from_slice(&fs::read(format!("{}.json", record.path)).unwrap()).unwrap();
    assert_eq!(sidecar["error"], error);
    assert_eq!(store.recording(&record.id).unwrap().error, record.error);
}

#[test]
fn early_stream_eof_is_not_reported_as_complete() {
    let bytes = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |_, s| response(s, 200, "audio/mpeg", &bytes));
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = sample(&server.url);
    store.upsert(&station).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let mut recorder = Recorder::start(
        &config,
        &store,
        &station,
        &server.url,
        &config.recording_dir,
        Some(Duration::from_secs(30)),
        &stop,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !recorder.poll().unwrap() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    let record = recorder.finish(&config, &store, None).unwrap();
    assert_eq!(record.status, "interrupted");
    assert!(record.path.ends_with(".part"));
}

fn mpv_config(dir: &std::path::Path) -> Option<radio_cli::config::Config> {
    use std::os::unix::fs::PermissionsExt;
    let mpv = std::env::var("RADIO_TEST_MPV").unwrap_or_else(|_| "mpv".into());
    if !Command::new(&mpv)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("mpv unavailable; set RADIO_TEST_MPV to run real IPC tests");
        return None;
    }
    let wrapper = dir.join("mpv-null");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec '{}' --ao=null \"$@\"\n",
            mpv.replace('\'', "'\\''")
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let mut config = support::config(dir);
    config.settings.mpv = wrapper.to_string_lossy().into();
    Some(config)
}

#[test]
fn single_use_audio_leaves_the_first_get_for_mpv() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let Some(config) = mpv_config(dir.path()) else {
        return;
    };
    let path = dir.path().join("radio.toml");
    fs::write(
        &path,
        toml::to_string(&serde_json::json!({"mpv":config.settings.mpv})).unwrap(),
    )
    .unwrap();
    let wav = support::fixture("pcm_s16le", "wav");
    for no_probe in [false, true] {
        let gets = Arc::new(AtomicUsize::new(0));
        let heads = Arc::new(AtomicUsize::new(0));
        let (requests, probes, audio) = (gets.clone(), heads.clone(), wav.clone());
        let server = Server::new(move |req, stream| {
            if req.starts_with("HEAD ") {
                probes.fetch_add(1, Ordering::Relaxed);
                response(stream, 200, "audio/wav", b"");
            } else if requests.fetch_add(1, Ordering::Relaxed) == 0 {
                response(stream, 200, "audio/wav", &audio);
            } else {
                response(stream, 410, "text/plain", b"");
            }
        });
        let log = dir.path().join("stderr");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_radio"));
        cmd.arg("--config")
            .arg(&path)
            .arg("--data-dir")
            .arg(dir.path())
            .args(["--lang", "en", "play"]);
        if no_probe {
            cmd.arg("--no-probe");
        }
        let mut child = cmd
            .arg(&server.url)
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let played = loop {
            if fs::read_to_string(&log).unwrap().contains("| Playing") {
                break true;
            }
            if child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(20));
        };
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
        child.wait().unwrap();
        assert!(played, "{}", fs::read_to_string(&log).unwrap());
        assert_eq!(gets.load(Ordering::Relaxed), 1);
        assert_eq!(heads.load(Ordering::Relaxed), usize::from(!no_probe));
    }
}

#[test]
fn mpv_ipc_reads_icy_titles_and_reaps_child() {
    exercise_icy_player(false, b"Local test", "Local test");
}

#[test]
fn mpv_ipc_extracts_radioinfo_titles_from_icy() {
    exercise_icy_player(
        false,
        include_str!("fixtures/radioinfo-cidade.xml")
            .trim()
            .as_bytes(),
        "Taylor Swift - The Fate of Ophelia",
    );
}

#[test]
fn mpv_ipc_extracts_radioinfo_titles_from_hls_id3() {
    let dir = tempfile::tempdir().unwrap();
    let Some(config) = mpv_config(dir.path()) else {
        return;
    };
    let title = include_str!("fixtures/radioinfo-cidade.xml").trim();
    // Reproduce the observed ID3v2.4 TIT2 tag with synthetic AAC audio, so
    // this regression exercises the real HLS demuxer without public servers.
    let synchsafe = |size: usize| [21, 14, 7, 0].map(|shift| ((size >> shift) & 0x7f) as u8);
    let mut frame = b"TIT2".to_vec();
    frame.extend_from_slice(&synchsafe(title.len() + 2));
    frame.extend_from_slice(&[0, 0, 3]); // flags, UTF-8 text encoding
    frame.extend_from_slice(title.as_bytes());
    frame.push(0);
    let mut segment = b"ID3\x04\0\0".to_vec();
    segment.extend_from_slice(&synchsafe(frame.len()));
    segment.extend_from_slice(&frame);
    segment.extend_from_slice(&support::fixture("aac", "adts"));
    let playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:4,{title}\nsegment.aac\n#EXT-X-ENDLIST\n"
    );
    let server = Server::new(move |request, stream| {
        if request.starts_with("GET /index.m3u8 ") {
            response(
                stream,
                200,
                "application/vnd.apple.mpegurl",
                playlist.as_bytes(),
            );
        } else if request.starts_with("GET /segment.aac ") {
            response(stream, 200, "audio/aac", &segment);
        } else {
            response(stream, 404, "text/plain", b"");
        }
    });
    let mut player = Player::start(
        &config,
        &format!("{}/index.m3u8", server.url),
        &Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut playing = false;
    let mut song = false;
    while !(playing && song) {
        for event in player.poll().unwrap() {
            match event {
                Event::Playing => playing = true,
                Event::Title(title) => {
                    assert!(
                        title.is_empty() || title == "Taylor Swift - The Fate of Ophelia",
                        "{title}"
                    );
                    song |= title == "Taylor Swift - The Fate of Ophelia";
                }
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "HLS playback/title missing");
        thread::sleep(Duration::from_millis(10));
    }
    drop(player);
}

#[test]
fn normalization_preserves_real_mpv_metadata_volume_and_mute() {
    exercise_icy_player(true, b"Local test", "Local test");
}

#[test]
fn mpv_ipc_preserves_accents_and_repairs_wrapped_and_mixed_titles() {
    for (title, expected) in [
        ("Björk - Jóga".as_bytes(), "Björk - Jóga"),
        (
            "Lääke - Jää（中文电台）".as_bytes(),
            "Lääke - Jää（中文电台）",
        ),
        ("ºÓÍ¼ - ×Ï´¨Â¼".as_bytes(), "河图 - 紫川录"),
        (
            "Íõ·Æ - Café（中文电台）".as_bytes(),
            "王菲 - Café（中文电台）",
        ),
        (
            "é\u{82}\u{9d}ç¾\u{8e}äº\u{91} - 中文电台".as_bytes(),
            "邝美云 - 中文电台",
        ),
    ] {
        exercise_icy_player(false, title, expected);
    }
    let mut raw = b"\xcd\xf5\xb7\xc6 - ".to_vec();
    raw.extend_from_slice("中文电台".as_bytes());
    exercise_icy_player(false, &raw, "王菲 - 中文电台");

    for (raw, expected) in [
        (b"\xd5\xc5\xb9\xfa\xc8\xd9".as_slice(), "张国荣"),
        (b"\xba\xd3\xcd\xbc".as_slice(), "河图"),
    ] {
        let mut title = raw.to_vec();
        title.extend_from_slice(" - 中文电台".as_bytes());
        exercise_icy_player(false, &title, &format!("{expected} - 中文电台"));
    }
}

#[test]
fn mpv_ipc_delivers_titles_with_truncated_utf8() {
    // A live AsiaFM title mixes readable UTF-8 with truncated byte sequences.
    // mpv forwards those invalid bytes in JSON instead of escaping them.
    let mut raw = "蒋丽".as_bytes().to_vec();
    raw.extend_from_slice(b"\xe8\x90?- \xe6\x83 (AsiaFM");
    raw.extend_from_slice("亚洲粤语".as_bytes());
    raw.extend_from_slice(b"\xe5\x8f?)");
    exercise_icy_player(false, &raw, "蒋丽�?- � (AsiaFM亚洲粤语�?)");

    let mut raw = "李克".as_bytes().to_vec();
    raw.extend_from_slice(b"\xe5\x8b?- ");
    raw.extend_from_slice("飞".as_bytes());
    raw.extend_from_slice(b"\xe8? (AsiaFM");
    raw.extend_from_slice("亚洲粤语".as_bytes());
    raw.extend_from_slice(b"\xe5\x8f?)");
    exercise_icy_player(false, &raw, "李克�?- 飞�? (AsiaFM亚洲粤语�?)");
}

fn icy_stream_server(title_bytes: &[u8]) -> Server {
    let bytes = support::fixture("libmp3lame", "mp3");
    let mut metadata = b"StreamTitle='".to_vec();
    metadata.extend_from_slice(title_bytes);
    metadata.extend_from_slice(b"';");
    metadata.resize(metadata.len().div_ceil(16) * 16, 0);
    Server::new(move |request, stream| {
        let icy = request.to_lowercase().contains("icy-metadata: 1");
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n{}\r\n",
            if icy { "icy-metaint: 1024\r\n" } else { "" }
        );
        if stream.write_all(header.as_bytes()).is_err() {
            return;
        }
        for _ in 0..4 {
            for chunk in bytes.chunks(1024) {
                if stream.write_all(chunk).is_err() {
                    return;
                }
                if icy
                    && chunk.len() == 1024
                    && (stream.write_all(&[(metadata.len() / 16) as u8]).is_err()
                        || stream.write_all(&metadata).is_err())
                {
                    return;
                }
                // Keep ICY alignment across repeats by ending at a complete block.
                if chunk.len() != 1024 {
                    return;
                }
            }
        }
    })
}

fn exercise_icy_player(normalize: bool, title_bytes: &[u8], expected_title: &str) {
    let dir = tempfile::tempdir().unwrap();
    let Some(mut config) = mpv_config(dir.path()) else {
        return;
    };
    config.settings.normalize_loudness = normalize;
    let server = icy_stream_server(title_bytes);
    let stop = Arc::new(AtomicBool::new(false));
    let mut player = Player::start(&config, &server.url, &stop).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut title = false;
    let mut playing = false;
    let mut observed_titles = Vec::new();
    while Instant::now() < deadline && !(title && playing) {
        for event in player.poll().unwrap() {
            match event {
                Event::Playing => playing = true,
                Event::Title(s) => {
                    title |= s == expected_title;
                    observed_titles.push(s);
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        title && playing,
        "must receive playback and title {expected_title:?}, got {observed_titles:?}"
    );
    for muted in [true, false] {
        player.toggle_mute().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if player
                .poll()
                .unwrap()
                .iter()
                .any(|event| matches!(event, Event::Muted(value) if *value == muted))
            {
                break;
            }
            assert!(Instant::now() < deadline, "mute observation missing");
            thread::sleep(Duration::from_millis(10));
        }
    }
    player.toggle_pause().unwrap();
    player.volume(-10).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !player
        .poll()
        .unwrap()
        .iter()
        .any(|event| matches!(event, Event::Volume(70)))
    {
        assert!(Instant::now() < deadline, "volume observation missing");
        thread::sleep(Duration::from_millis(10));
    }
    drop(player);
    assert_eq!(fs::read_dir(&config.runtime_dir).unwrap().count(), 0);
}

#[test]
fn asiafm_metadata_patch_scopes_real_playback_and_recording_titles() {
    let mut raw = b"\xd5\xc5\xb9\xfa\xc8\xd9 - \xe7 (AsiaFM".to_vec();
    raw.extend_from_slice("亚洲粤语".as_bytes());
    raw.extend_from_slice(b"\xe5\x8f?)");
    let server = icy_stream_server(&raw);
    let uuid = "fb1a81c7-cdf2-4ed8-912c-796918d0fa08";
    for (enabled, stationuuid, expected) in [
        (false, uuid, "张国荣 - ç (AsiaFM亚洲粤语�?)"),
        (
            true,
            "11111111-1111-4111-8111-111111111111",
            "张国荣 - ç (AsiaFM亚洲粤语�?)",
        ),
        (true, uuid, "张国荣 - �"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let Some(mut config) = mpv_config(dir.path()) else {
            return;
        };
        config.settings.asiafm_metadata_patch = enabled;
        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        let station = Station {
            stationuuid: stationuuid.into(),
            ..sample(&server.url)
        };
        engine.store().upsert(&station).unwrap();
        engine.play(stationuuid).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        while engine.status().title != expected || !engine.status().playing() {
            engine.tick().unwrap();
            assert!(
                Instant::now() < deadline,
                "expected {expected:?}, got {:?}: {}",
                engine.status().title,
                engine.status().message
            );
            thread::sleep(Duration::from_millis(10));
        }
        if enabled && stationuuid == uuid {
            engine
                .record_current(Some(Duration::from_secs(1)), None)
                .unwrap();
            while engine.status().recording_path.is_empty()
                || engine.status().recording()
                || engine.status().recording_state == radio_cli::engine::RecordingState::Finalizing
            {
                engine.tick().unwrap();
                assert!(Instant::now() < deadline, "{}", engine.status().message);
                thread::sleep(Duration::from_millis(10));
            }
            let saved = engine.store().recordings(1).unwrap().remove(0);
            assert_eq!(saved.status, "complete", "{:?}", saved.error);
            assert_eq!(saved.track.as_deref(), Some(expected));
            assert!(saved.path.contains("张国荣"));
            let sidecar: radio_cli::model::Recording =
                serde_json::from_slice(&fs::read(format!("{}.json", saved.path)).unwrap()).unwrap();
            assert_eq!(sidecar.track, saved.track);
        }
        engine.stop_playback().unwrap();
    }
}

#[test]
fn normalization_probes_once_per_executable_even_with_concurrent_starts() {
    let dir = tempfile::tempdir().unwrap();
    let mpv = support::fake_mpv(dir.path());
    let mut config = support::config(dir.path());
    config.settings.mpv = mpv.to_string_lossy().into_owned();
    config.settings.normalize_loudness = true;
    let stop = Arc::new(AtomicBool::new(false));
    thread::scope(|scope| {
        let starts: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| Player::start(&config, "https://example.com/live", &stop).unwrap())
            })
            .collect();
        for start in starts {
            drop(start.join().unwrap());
        }
    });
    assert_eq!(
        fs::read_to_string(mpv.with_extension("probes")).unwrap(),
        "filters\n"
    );
    let other_mpv = dir.path().join("other-mpv");
    fs::copy(&mpv, &other_mpv).unwrap();
    fs::write(other_mpv.with_extension("no-normalization"), "").unwrap();
    config.settings.mpv = other_mpv.to_string_lossy().into_owned();
    for _ in 0..2 {
        let error = Player::start(&config, "https://example.com/live", &stop)
            .err()
            .unwrap();
        assert_eq!(
            error
                .downcast_ref::<radio_cli::error::DomainError>()
                .unwrap()
                .code,
            radio_cli::error::ErrorCode::NormalizationUnavailable
        );
    }
    assert_eq!(
        fs::read_to_string(other_mpv.with_extension("probes")).unwrap(),
        "filters\n"
    );
}

#[test]
fn normalization_reports_a_missing_filter_before_starting_playback() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    let mpv = dir.path().join("mpv-no-filter");
    fs::write(
        &mpv,
        "#!/bin/sh\nprintf 'Available audio filters:\\n  lavfi bridge\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&mpv, fs::Permissions::from_mode(0o700)).unwrap();
    config.settings.mpv = mpv.to_string_lossy().into_owned();
    config.settings.normalize_loudness = true;
    let error = Player::start(
        &config,
        "https://example.com/live",
        &Arc::new(AtomicBool::new(false)),
    )
    .err()
    .unwrap();
    assert_eq!(
        error
            .downcast_ref::<radio_cli::error::DomainError>()
            .unwrap()
            .code,
        radio_cli::error::ErrorCode::NormalizationUnavailable
    );
    assert!(error.to_string().contains("normalize_loudness = false"));
    assert_eq!(fs::read_dir(&config.runtime_dir).unwrap().count(), 0);
}

#[test]
fn invalid_audio_device_names_the_device_and_device_listing_command() {
    let dir = tempfile::tempdir().unwrap();
    let Some(mut config) = mpv_config(dir.path()) else {
        return;
    };
    // Use a nonexistent backend so no hardware output can be opened.
    config.settings.mpv = std::env::var("RADIO_TEST_MPV").unwrap_or_else(|_| "mpv".into());
    config.settings.audio_device = Some("radio-test-missing/device".into());
    let bytes = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |_, stream| response(stream, 200, "audio/mpeg", &bytes));
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    engine.play(&server.url).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !engine.playback_failed() {
        engine.tick().unwrap();
        assert!(Instant::now() < deadline, "{}", engine.status().message);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        engine
            .status()
            .message
            .contains("radio-test-missing/device"),
        "{}",
        engine.status().message
    );
    assert!(engine.status().message.contains("radio devices"));
}

#[test]
fn selected_audio_device_plays_through_real_mpv() {
    let dir = tempfile::tempdir().unwrap();
    let Some(mut config) = mpv_config(dir.path()) else {
        return;
    };
    config.settings.mpv = std::env::var("RADIO_TEST_MPV").unwrap_or_else(|_| "mpv".into());
    config.settings.audio_device = Some("null".into());
    let bytes = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |_, stream| response(stream, 200, "audio/mpeg", &bytes));
    let mut player =
        Player::start(&config, &server.url, &Arc::new(AtomicBool::new(false))).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !player
        .poll()
        .unwrap()
        .iter()
        .any(|event| matches!(event, Event::Playing))
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn mpv_ipc_delivers_one_shot_icy_titles_during_playback() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let Some(config) = mpv_config(dir.path()) else {
        return;
    };
    let bytes = support::fixture("aac", "adts").repeat(16);
    let stage = Arc::new(AtomicUsize::new(0));
    let server_stage = stage.clone();
    let titles = ["First song", "第二首歌"];
    let server = Server::new(move |_, stream| {
        if stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/aacp\r\nicy-metaint: 1024\r\nicy-name: Local test\r\nConnection: close\r\n\r\n")
            .is_err()
        {
            return;
        }
        let mut sent_stage = 0;
        for chunk in bytes.as_chunks::<1024>().0 {
            let current = server_stage.load(Ordering::Relaxed);
            if current == 3 || stream.write_all(chunk).is_err() {
                return;
            }
            let mut metadata = Vec::new();
            if current > sent_stage {
                metadata = format!("StreamTitle='{}';", titles[current - 1]).into_bytes();
                sent_stage = current;
            }
            let blocks = metadata.len().div_ceil(16);
            metadata.resize(blocks * 16, 0);
            if stream.write_all(&[blocks as u8]).is_err() || stream.write_all(&metadata).is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(40));
        }
    });
    let stop = Arc::new(AtomicBool::new(false));
    let mut player = Player::start(&config, &server.url, &stop).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if player
            .poll()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::Playing))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "playback must start before titles"
        );
        thread::sleep(Duration::from_millis(20));
    }
    for (index, title) in titles.iter().enumerate() {
        // Each title is sent exactly once, after playback (or the previous
        // title) is observed. Zero-length ICY blocks must retain that title.
        stage.store(index + 1, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut received = false;
        let mut retain_until = None;
        loop {
            for event in player.poll().unwrap() {
                if let Event::Title(actual) = event {
                    if received {
                        assert_eq!(actual, *title, "empty ICY blocks must keep the title");
                    } else if actual == *title {
                        received = true;
                        retain_until = Some(Instant::now() + Duration::from_millis(500));
                    }
                }
            }
            if retain_until.is_some_and(|until| Instant::now() >= until) {
                break;
            }
            assert!(Instant::now() < deadline, "missing one-shot title: {title}");
            thread::sleep(Duration::from_millis(20));
        }
    }
    stage.store(3, Ordering::Relaxed);
}

#[test]
fn edited_custom_station_plays_the_new_url() {
    let dir = tempfile::tempdir().unwrap();
    let Some(config) = mpv_config(dir.path()) else {
        return;
    };
    let bytes = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |_, stream| response(stream, 200, "audio/mpeg", &bytes));
    let mut store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = radio_cli::service::add_station(
        &mut store,
        "Editable".into(),
        "http://127.0.0.1:1/old".into(),
        &[],
    )
    .unwrap();
    radio_cli::service::edit_station(
        &mut store,
        &station.stationuuid,
        None,
        Some(server.url.clone()),
        &[],
    )
    .unwrap();
    drop(store);
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    engine.play(&station.stationuuid).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !engine.status().playing() {
        engine.tick().unwrap();
        assert!(Instant::now() < deadline, "{}", engine.status().message);
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(engine.status().source_url, server.url);
    engine.shutdown().unwrap();
}

#[test]
fn live_stream_reconnects_across_outages_without_duplicate_history() {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let dir = tempfile::tempdir().unwrap();
    let Some(config) = mpv_config(dir.path()) else {
        return;
    };
    let bytes = support::fixture("libmp3lame", "mp3");
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let outage = Arc::new(Mutex::new(None::<Instant>));
    let server = Server::new(move |_, stream| {
        let n = seen.fetch_add(1, Ordering::Relaxed);
        let mut until = outage.lock().unwrap();
        if n == 0 {
            // First fixture plays for four seconds; refuse connections for
            // ten more seconds after its expected EOF.
            *until = Some(Instant::now() + Duration::from_secs(14));
            response(stream, 200, "audio/mpeg", &bytes);
        } else if until.is_some_and(|t| Instant::now() < t) {
            response(stream, 503, "text/plain", b"offline");
        } else {
            response(stream, 200, "audio/mpeg", &bytes);
        }
    });
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let station = sample(&server.url);
    engine.store().upsert(&station).unwrap();
    engine.play(&station.stationuuid).unwrap();
    // Two recoveries span the four-second fixture, the ten-second refusal
    // window and the 1/3/7-second reconnect backoff, so the fast-machine
    // timeline already approaches thirty seconds; the slowest CI runner
    // shares the suite's parallelism and needs the extra headroom.
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut first_played = false;
    let mut reconnecting = false;
    let mut recoveries = 0;
    loop {
        engine.tick().unwrap();
        first_played |= engine.status().playing();
        reconnecting |= matches!(
            engine.status().playback_state,
            radio_cli::engine::PlaybackState::Reconnecting { .. }
        );
        if first_played && reconnecting && engine.status().playing() {
            recoveries += 1;
            reconnecting = false;
            if recoveries == 2 {
                break;
            }
        }
        if recoveries == 1 {
            assert!(!matches!(engine.status().playback_state,
                radio_cli::engine::PlaybackState::Reconnecting { attempt } if attempt != 1));
        }
        assert!(!engine.playback_failed(), "{}", engine.status().message);
        assert!(Instant::now() < deadline, "{}", engine.status().message);
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        engine.status().station.as_ref().unwrap().stationuuid,
        station.stationuuid
    );
    let conn = rusqlite::Connection::open(engine.config().data_dir.join("radio.db")).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM history", [], |r| r.get::<_, usize>(0))
            .unwrap(),
        1
    );
    engine.stop_playback().unwrap();
    let before = requests.load(Ordering::Relaxed);
    for _ in 0..70 {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(requests.load(Ordering::Relaxed), before);
}

#[test]
fn runtime_preferences_survive_sessions_without_rewriting_config() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let original = "# handwritten\nvolume = 80\nresume = true\n";
    fs::write(&config_path, original).unwrap();
    let mut config = radio_cli::config::Config::load(
        Some(&config_path),
        Some(dir.path()),
        Some("http://127.0.0.1:1"),
    )
    .unwrap();
    config.prepare().unwrap();
    config.settings.mpv = support::fake_mpv(dir.path()).to_string_lossy().into();
    let stop = Arc::new(AtomicBool::new(false));
    let id;
    {
        let mut engine = Engine::new(config.clone(), stop.clone()).unwrap();
        let station = radio_cli::service::add_station(
            &mut radio_cli::store::Store::open(&dir.path().join("radio.db")).unwrap(),
            "Remembered".into(),
            "https://example.com/live".into(),
            &[],
        )
        .unwrap();
        id = station.stationuuid;
        engine.play(&id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !engine.status().playing() {
            engine.tick().unwrap();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        engine.volume(-15).unwrap();
        engine.shutdown().unwrap();
    }
    let mut resumed = Engine::new(config.clone(), stop.clone()).unwrap();
    assert_eq!(resumed.status().volume, 65);
    assert_eq!(resumed.config().settings.volume, 65);
    resumed.resume_last_station().unwrap();
    assert_eq!(resumed.status().station.as_ref().unwrap().stationuuid, id);
    resumed.shutdown().unwrap();
    resumed.store().set_meta("pref_volume", "999").unwrap();
    drop(resumed);
    let fresh = Engine::new(config, stop).unwrap();
    assert_eq!(fresh.status().volume, 80);
    assert_eq!(fs::read_to_string(config_path).unwrap(), original);
}

#[test]
fn engine_uses_explicit_backup_without_merging_names() {
    let dir = tempfile::tempdir().unwrap();
    let Some(config) = mpv_config(dir.path()) else {
        return;
    };
    let bytes = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |_, s| response(s, 200, "audio/mpeg", &bytes));
    let stop = Arc::new(AtomicBool::new(false));
    let mut engine = Engine::new(config, stop).unwrap();
    let station = sample("http://127.0.0.1:1/unreachable");
    engine.store().upsert(&station).unwrap();
    engine
        .store()
        .add_backup(&station.stationuuid, &server.url)
        .unwrap();
    engine.play(&station.stationuuid).unwrap();
    // Allow startup of both the failing primary and the backup player. Two
    // real mpv startups share the media suite's parallelism, and the slowest
    // CI runner needs far more than the fast-machine baseline of two seconds.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !engine.status().playing() && Instant::now() < deadline {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(20));
    }
    assert!(engine.status().playing(), "{}", engine.status().message);
    assert!(!engine.playback_failed());
    engine.toggle_recording().unwrap();
    assert!(engine.status().recording());
    // Finalizing before FFmpeg captured any audio would correctly be
    // reported as a failed recording; wait until the partial file holds a
    // real audio track so the stop always finalizes a verifiable file. The
    // capture shares the suite's parallelism on the slowest CI runner.
    let partial = PathBuf::from(&engine.status().recording_path);
    let wait_stop = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let captured = recorder::probe(engine.config(), &partial.to_string_lossy(), &wait_stop)
            .ok()
            .and_then(|info| info["streams"].as_array().map(|s| !s.is_empty()))
            .unwrap_or(false);
        if captured {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "recording captured no audio track before finalizing"
        );
        thread::sleep(Duration::from_millis(50));
    }
    engine.pause().unwrap();
    assert!(
        engine.status().recording(),
        "pause should not end recording"
    );
    engine.shutdown().unwrap();
    assert!(!engine.status().recording());
    let record = engine.store().recordings(1).unwrap().remove(0);
    assert_eq!(record.status, "complete", "{record:?}");
}

#[test]
fn stalled_explicit_station_times_out_without_selecting_another() {
    let dir = tempfile::tempdir().unwrap();
    let Some(mut config) = mpv_config(dir.path()) else {
        return;
    };
    config.settings.playback_timeout_secs = 1;
    let server = Server::new(move |_, _| thread::sleep(Duration::from_secs(2)));
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let selected = sample(&server.url);
    engine.store().upsert(&selected).unwrap();
    engine
        .store()
        .upsert(&sample("http://127.0.0.1:1/other"))
        .unwrap();
    engine.play(&selected.stationuuid).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !engine.playback_failed() && Instant::now() < deadline {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(20));
    }
    assert!(engine.playback_failed(), "stalled input must time out");
    assert_eq!(
        engine.status().station.as_ref().unwrap().stationuuid,
        selected.stationuuid
    );
}

#[test]
fn progress_flood_does_not_lose_final_duration() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    let backend = dir.path().join("progress-backend");
    let probe = dir.path().join("probe-backend");
    fs::write(&backend, "#!/bin/sh\nprintf audio\ni=1\nwhile [ $i -le 40 ]; do printf 'out_time_us=%s\\n' $((i * 50000)) >&2; i=$((i + 1)); done\n").unwrap();
    fs::write(&probe, "#!/bin/sh\nprintf '%s' '{\"streams\":[{\"codec_name\":\"mp3\"}],\"format\":{\"duration\":\"2.0\"}}'\n").unwrap();
    for path in [&backend, &probe] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    config.settings.ffmpeg = backend.to_string_lossy().into();
    config.settings.ffprobe = probe.to_string_lossy().into();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = sample("https://example.com/audio");
    let mut recorder = Recorder::start(
        &config,
        &store,
        &station,
        station.primary_url(),
        &config.recording_dir,
        Some(Duration::from_secs(2)),
        &Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    // Process exit and the progress reader can become observable separately;
    // wait for both instead of assuming the producer finishes within 200 ms.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !recorder.poll().unwrap() || recorder.elapsed_ms() != 2000 {
        assert!(Instant::now() < deadline, "final progress was not observed");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(recorder.elapsed_ms(), 2000);
    let record = recorder.finish(&config, &store, None).unwrap();
    assert_eq!(record.status, "complete", "{record:?}");
    assert_eq!(record.media_duration_ms, Some(2000));
}

#[test]
fn inaccessible_old_recordings_do_not_block_media_startup() {
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    for i in 0..2 {
        let r: radio_cli::model::Recording = serde_json::from_value(serde_json::json!({
            "id":format!("old-{i}"), "stationuuid":"old", "station_name":"old", "source_url_resolved":"https://example.com", "started_at":"2026-01-01", "stopped_at":null,
            "media_duration_ms":null, "codec":"mp3", "container":"mp3", "path":dir.path().join(format!("missing-{i}/old.part")), "size_bytes":0,"status":"recording","error":null
        })).unwrap();
        store.save_recording(&r).unwrap();
    }
    drop(store);
    let engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    assert!(engine.status().message.contains("old-0"));
    assert!(engine.status().message.contains("old-1"));
    for r in engine.store().recordings(10).unwrap() {
        assert_eq!(r.status, "interrupted");
        assert!(r.error.unwrap().contains(&r.path));
    }
}

#[test]
fn invalid_resolved_url_uses_original_for_playback_and_recording() {
    let dir = tempfile::tempdir().unwrap();
    let Some(config) = mpv_config(dir.path()) else {
        return;
    };
    let bytes = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |_, s| response(s, 200, "audio/mpeg", &bytes));
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let mut station = sample(&server.url);
    station.url_resolved = "invalid resolved URL".into();
    engine.store().upsert(&station).unwrap();
    engine.play(&station.stationuuid).unwrap();
    assert_eq!(engine.status().source_url, server.url);
    engine
        .standalone_record(&station.stationuuid, Some(Duration::from_secs(1)), None)
        .unwrap();
    assert_eq!(
        engine.store().recordings(1).unwrap()[0].source_url_resolved,
        server.url
    );
    engine.shutdown().unwrap();
}

#[test]
fn recording_resolves_backup_and_missing_backend_fails_fast() {
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let bytes = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |_, s| response(s, 200, "audio/mpeg", &bytes));
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let station = sample("http://127.0.0.1:1/unavailable");
    engine.store().upsert(&station).unwrap();
    engine
        .store()
        .add_backup(&station.stationuuid, &server.url)
        .unwrap();
    engine
        .standalone_record(&station.stationuuid, Some(Duration::from_secs(1)), None)
        .unwrap();
    assert_eq!(
        engine.store().recordings(1).unwrap()[0].source_url_resolved,
        server.url
    );
    engine.stop_recording(None).unwrap();
    let mut config = engine.config().clone();
    engine.shutdown().unwrap();
    drop(engine);
    config.settings.ffprobe = dir.path().join("missing-ffprobe").to_string_lossy().into();
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let error = engine
        .standalone_record(&station.stationuuid, None, None)
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<radio_cli::error::DomainError>()
            .unwrap()
            .code,
        radio_cli::error::ErrorCode::MissingDependency
    );
}

#[test]
fn repeated_adjustments_reach_the_player_ipc() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    let fake = support::fake_mpv(dir.path());
    config.settings.mpv = fake.to_string_lossy().into();
    config.settings.volume = 80;
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let row = sample("https://example.com/live");
    engine.store().upsert(&row).unwrap();
    engine.play(&row.stationuuid).unwrap();
    for _ in 0..3 {
        engine.volume(5).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        engine.tick().unwrap();
        let log = fs::read_to_string(fake.with_extension("commands")).unwrap();
        if log.contains("[\"set_property\",\"volume\",95]") {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(engine.status().volume, 95);
    engine.shutdown().unwrap();
    let log = fs::read_to_string(fake.with_extension("commands")).unwrap();
    assert!(log.contains("[\"set_property\",\"volume\",85]"));
    assert!(log.contains("[\"set_property\",\"volume\",90]"));
    assert!(log.contains("[\"set_property\",\"volume\",95]"));
}

#[test]
fn delayed_volume_observations_do_not_corrupt_absolute_or_relative_requests() {
    for final_relative in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = support::config(dir.path());
        let fake = support::fake_mpv(dir.path());
        // Deterministically pause fake-mpv before processing the 2nd volume command.
        fs::write(fake.with_extension("volume-delay-at"), "2").unwrap();
        config.settings.mpv = fake.to_string_lossy().into();
        config.settings.volume = 80;

        let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
        let row = sample("https://example.com/live");
        engine.store().upsert(&row).unwrap();
        engine.play(&row.stationuuid).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !engine.status().playing() {
            assert!(Instant::now() < deadline);
            engine.tick().unwrap();
            thread::sleep(Duration::from_millis(5));
        }

        // Send targets 50 and 70; fake-mpv processes 50 immediately and blocks on 70.
        engine.set_volume(50).unwrap();
        engine.set_volume(70).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !fake.with_extension("volume-blocked").exists() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        // Drain the observation for 50 while 70 is still blocked in flight.
        for _ in 0..10 {
            engine.tick().unwrap();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(engine.status().volume, 70);
        assert_eq!(
            engine.store().meta("pref_volume").unwrap().as_deref(),
            Some("70")
        );

        // Request final target 90 (either absolute 90 or relative +20 from desired 70).
        if final_relative {
            engine.volume(20).unwrap();
        } else {
            engine.set_volume(90).unwrap();
        }
        assert_eq!(engine.status().volume, 90);

        // Release the blocked 2nd command and drain all backend observations.
        fs::write(fake.with_extension("volume-release"), "1").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while fs::read_to_string(fake.with_extension("volume"))
            .ok()
            .as_deref()
            != Some("90")
        {
            assert!(Instant::now() < deadline);
            engine.tick().unwrap();
            thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..10 {
            engine.tick().unwrap();
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(engine.status().volume, 90);
        assert_eq!(
            fs::read_to_string(fake.with_extension("volume")).unwrap(),
            "90"
        );
        assert_eq!(
            engine.store().meta("pref_volume").unwrap().as_deref(),
            Some("90")
        );
        let log = fs::read_to_string(fake.with_extension("commands")).unwrap();
        assert!(log.contains("[\"set_property\",\"volume\",50]"));
        assert!(log.contains("[\"set_property\",\"volume\",70]"));
        assert!(log.contains("[\"set_property\",\"volume\",90]"));
        assert!(!log.contains("\"add\",\"volume\""));
        engine.shutdown().unwrap();
    }
}

#[test]
fn rapid_relative_volume_adjustments_clamp_within_zero_to_hundred() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    let fake = support::fake_mpv(dir.path());
    config.settings.mpv = fake.to_string_lossy().into();
    config.settings.volume = 92;

    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let row = sample("https://example.com/live");
    engine.store().upsert(&row).unwrap();
    engine.play(&row.stationuuid).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !engine.status().playing() {
        assert!(Instant::now() < deadline);
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }

    // Upper bound: 92 -> 97 -> 100 -> 100 -> 95.
    engine.volume(5).unwrap();
    engine.volume(5).unwrap();
    engine.volume(5).unwrap();
    engine.volume(-5).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fs::read_to_string(fake.with_extension("volume"))
        .ok()
        .as_deref()
        != Some("95")
    {
        assert!(Instant::now() < deadline);
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(engine.status().volume, 95);

    // Lower bound: 8 -> 3 -> 0 -> 0 -> 5.
    engine.set_volume(8).unwrap();
    engine.volume(-5).unwrap();
    engine.volume(-5).unwrap();
    engine.volume(-5).unwrap();
    engine.volume(5).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fs::read_to_string(fake.with_extension("volume"))
        .ok()
        .as_deref()
        != Some("5")
    {
        assert!(Instant::now() < deadline);
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    for _ in 0..10 {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(engine.status().volume, 5);
    assert_eq!(
        engine.store().meta("pref_volume").unwrap().as_deref(),
        Some("5")
    );
    engine.shutdown().unwrap();
}

#[test]
fn returning_to_initial_volume_ignores_late_intermediate_observation_and_converges() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    let fake = support::fake_mpv(dir.path());
    fs::write(fake.with_extension("volume-defer-events"), "1").unwrap();
    config.settings.mpv = fake.to_string_lossy().into();
    config.settings.volume = 80;

    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let row = sample("https://example.com/live");
    engine.store().upsert(&row).unwrap();
    engine.play(&row.stationuuid).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !engine.status().playing() {
        assert!(Instant::now() < deadline);
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    // Consume initial observed volume (80) from observe_property.
    for _ in 0..5 {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }

    // Request 50 then 80; fake-mpv sends both success replies immediately while
    // deferring both property-change observations.
    engine.set_volume(50).unwrap();
    engine.set_volume(80).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fs::read_to_string(fake.with_extension("commands"))
        .unwrap_or_default()
        .contains("[\"set_property\",\"volume\",80]")
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    for _ in 0..5 {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }

    // Deliver ONLY the delayed intermediate observation (50) after both replies.
    fs::write(fake.with_extension("volume-flush-one"), "1").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fake.with_extension("volume-flushed-one").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    for _ in 0..5 {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    // UI and persisted preference must stay at 80, not revert to 50.
    assert_eq!(engine.status().volume, 80);
    assert_eq!(
        engine.store().meta("pref_volume").unwrap().as_deref(),
        Some("80")
    );

    // Relative +5 must advance to 85 (not 55).
    engine.volume(5).unwrap();
    assert_eq!(engine.status().volume, 85);
    fs::write(fake.with_extension("volume-flush-all"), "1").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fake.with_extension("volume-flushed-all").exists()
        || fs::read_to_string(fake.with_extension("volume"))
            .ok()
            .as_deref()
            != Some("85")
    {
        assert!(Instant::now() < deadline);
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    for _ in 0..5 {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(engine.status().volume, 85);
    assert_eq!(
        engine.store().meta("pref_volume").unwrap().as_deref(),
        Some("85")
    );

    // Repeat 85 -> 50 -> 85 with ZERO property-change events delivered (simulating
    // mpv coalescing away a net-zero change), then confirm that after the settle
    // window an external volume change is still adopted.
    engine.set_volume(50).unwrap();
    engine.set_volume(85).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fs::read_to_string(fake.with_extension("volume"))
        .ok()
        .as_deref()
        != Some("85")
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    for _ in 0..5 {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    // Wait past the 250ms settle window without flushing deferred events.
    thread::sleep(Duration::from_millis(300));
    fs::write(fake.with_extension("volume-external"), "62").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while engine.status().volume != 62 {
        assert!(Instant::now() < deadline);
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        engine.store().meta("pref_volume").unwrap().as_deref(),
        Some("62")
    );
    engine.shutdown().unwrap();
}

#[test]
fn recording_skips_a_source_without_an_audio_track() {
    let video = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=16x16:d=1",
            "-an",
            "-c:v",
            "mpeg4",
            "-f",
            "matroska",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(video.status.success());
    let audio = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |request, s| {
        response(
            s,
            200,
            "application/octet-stream",
            if request.contains("/video") {
                &video.stdout
            } else {
                &audio
            },
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let row = sample(&format!("{}/video", server.url));
    engine.store().upsert(&row).unwrap();
    let backup = format!("{}/audio", server.url);
    engine
        .store()
        .add_backup(&row.stationuuid, &backup)
        .unwrap();
    engine
        .standalone_record(&row.stationuuid, Some(Duration::from_secs(1)), None)
        .unwrap();
    assert_eq!(
        engine.store().recordings(1).unwrap()[0].source_url_resolved,
        backup
    );
    engine.shutdown().unwrap();
}

fn library_record(path: &std::path::Path) -> radio_cli::model::Recording {
    serde_json::from_value(serde_json::json!({
        "id":"library", "stationuuid":"s", "station_name":"Local sample",
        "source_url_resolved":"https://example.com", "started_at":"2026-01-01",
        "stopped_at":"2026-01-01", "media_duration_ms":2000, "codec":"mp3",
        "container":"mp3", "path":path, "size_bytes":1,"status":"complete","error":null
    }))
    .unwrap()
}

#[test]
fn recording_library_deletion_is_retryable_and_protects_pending_files() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let path = dir.path().join("sample.mp3");
    fs::write(&path, b"audio").unwrap();
    let mut record = library_record(&path);
    store.save_recording(&record).unwrap();
    radio_cli::service::delete_recording(&store, &record.id, true).unwrap();
    assert!(path.exists());
    record.recovery_pending = true;
    store.save_recording(&record).unwrap();
    assert!(radio_cli::service::delete_recording(&store, &record.id, false).is_err());
    record.recovery_pending = false;
    store.save_recording(&record).unwrap();
    fs::create_dir(format!("{}.json", path.display())).unwrap();
    assert!(radio_cli::service::delete_recording(&store, &record.id, false).is_err());
    assert!(store.recording(&record.id).is_ok());
    fs::remove_dir(format!("{}.json", path.display())).unwrap();
    radio_cli::service::delete_recording(&store, &record.id, false).unwrap();
    assert!(store.recording(&record.id).is_err());
}

#[test]
fn real_probe_bitrate_guards_custom_stations_before_creating_files() {
    let bytes = support::fixture("libmp3lame", "mp3");
    let server = Server::new(move |_, stream| response(stream, 200, "audio/mpeg", &bytes));
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = sample(&server.url);
    assert_eq!(station.bitrate, 0);
    let stop = Arc::new(AtomicBool::new(false));
    let info = recorder::probe(&config, &server.url, &stop).unwrap();
    assert!(
        info["streams"][0]["bit_rate"]
            .as_str()
            .or(info["format"]["bit_rate"].as_str())
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > 0
    );
    let error = Recorder::start_with_info(
        &config,
        &store,
        &station,
        station.primary_url(),
        &config.recording_dir,
        Some(Duration::from_secs(u64::MAX)),
        info,
    )
    .err()
    .unwrap();
    assert_eq!(
        error
            .downcast_ref::<radio_cli::error::DomainError>()
            .unwrap()
            .code,
        radio_cli::error::ErrorCode::InsufficientSpace
    );
    assert_eq!(store.recordings_count().unwrap(), 0);
    assert!(!config.recording_dir.exists());
}

#[test]
fn local_recording_playback_rejects_active_or_pending_entries() {
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let mut record = library_record(&dir.path().join("absent.mp3"));
    for (status, pending) in [
        ("recording", false),
        ("finalizing", false),
        ("interrupted", true),
    ] {
        record.status = status.into();
        record.recovery_pending = pending;
        engine.store().save_recording(&record).unwrap();
        let error = engine.play_recording(&record.id).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<radio_cli::error::DomainError>()
                .unwrap()
                .code,
            radio_cli::error::ErrorCode::RecordingInUse
        );
    }
}

#[test]
fn playing_recording_holds_shared_lock_against_external_delete_until_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    let fake = support::fake_mpv(dir.path());
    config.settings.mpv = fake.to_string_lossy().into();
    let mut engine = Engine::new(config.clone(), Arc::new(AtomicBool::new(false))).unwrap();

    let path1 = dir.path().join("playing.mp3");
    let path2 = dir.path().join("other.mp3");
    let path3 = dir.path().join("self-delete.mp3");
    fs::write(&path1, b"audio-1").unwrap();
    fs::write(&path2, b"audio-2").unwrap();
    fs::write(&path3, b"audio-3").unwrap();

    let mut rec1 = library_record(&path1);
    rec1.id = "rec-playing".into();
    let mut rec2 = library_record(&path2);
    rec2.id = "rec-other".into();
    let mut rec3 = library_record(&path3);
    rec3.id = "rec-self".into();
    for rec in [&rec1, &rec2, &rec3] {
        engine.store().save_recording(rec).unwrap();
    }

    engine.play_recording(&rec1.id).unwrap();

    // External delete of the same playing recording fails with recording_in_use and keeps file.
    let ext_store = Store::open(&config.data_dir.join("radio.db")).unwrap();
    let err =
        radio_cli::service::delete_recording_with_config(&config, &ext_store, &rec1.id, false)
            .unwrap_err();
    assert_eq!(
        err.downcast_ref::<radio_cli::error::DomainError>()
            .unwrap()
            .code,
        radio_cli::error::ErrorCode::RecordingInUse
    );
    assert!(path1.exists());

    // External delete of a different recording still succeeds while rec1 is playing.
    radio_cli::service::delete_recording_with_config(&config, &ext_store, &rec2.id, false).unwrap();
    assert!(!path2.exists());

    // Switching/stopping playback releases the shared lock so external delete now succeeds.
    engine.stop_playback().unwrap();
    radio_cli::service::delete_recording_with_config(&config, &ext_store, &rec1.id, false).unwrap();
    assert!(!path1.exists());

    // TUI's own delete_recording still stops active playback and deletes the recording cleanly.
    engine.play_recording(&rec3.id).unwrap();
    engine.delete_recording(rec3.id.clone(), false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && path3.exists() {
        engine.tick().unwrap();
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!path3.exists());
    assert!(ext_store.recording(&rec3.id).is_err());
    engine.shutdown().unwrap();
}

#[test]
fn insufficient_disk_space_refuses_before_creating_partial_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    config.settings.recording_min_free_mb = u64::MAX;
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = sample("https://example.com/live");
    let info = serde_json::json!({"streams":[{"codec_name":"mp3","codec_type":"audio"}],"format":{"bit_rate":"128000"}});
    let result = Recorder::start_with_info(
        &config,
        &store,
        &station,
        station.primary_url(),
        &config.recording_dir,
        Some(Duration::from_secs(60)),
        info,
    );
    assert!(
        result
            .err()
            .unwrap()
            .downcast_ref::<radio_cli::error::DomainError>()
            .is_some()
    );
    assert_eq!(store.recordings_count().unwrap(), 0);
    assert!(!config.recording_dir.exists());
}

#[test]
fn local_recording_plays_to_eof_without_history_or_reconnect() {
    let dir = tempfile::tempdir().unwrap();
    let Some(config) = mpv_config(dir.path()) else {
        return;
    };
    let path = dir.path().join("local # audio.mp3");
    fs::write(&path, support::fixture("libmp3lame", "mp3")).unwrap();
    let mut engine = Engine::new(config, Arc::new(AtomicBool::new(false))).unwrap();
    let record = library_record(&path);
    engine.store().save_recording(&record).unwrap();
    engine.play_recording(&record.id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut played = false;
    while engine.playback_active() {
        engine.tick().unwrap();
        played |= engine.status().playing();
        assert!(Instant::now() < deadline, "{:?}", engine.status());
        thread::sleep(Duration::from_millis(20));
    }
    assert!(played);
    assert!(!engine.playback_failed());
    assert_eq!(
        engine
            .store()
            .search_count(&radio_cli::model::Filter {
                history: true,
                ..Default::default()
            })
            .unwrap(),
        0
    );
    engine.shutdown().unwrap();
}

#[test]
fn probing_has_a_separate_configurable_timeout() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut config = support::config(dir.path());
    assert_eq!(config.settings.probe_timeout_secs, 5);
    config.settings.probe_timeout_secs = 1;
    config.settings.playback_timeout_secs = 30;
    let executable = dir.path().join("slow-probe");
    fs::write(&executable, "#!/bin/sh\nexec sleep 10\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    config.settings.ffprobe = executable.to_string_lossy().into();
    let started = Instant::now();
    let result = recorder::probe(
        &config,
        "https://example.com/live",
        &Arc::new(AtomicBool::new(false)),
    );
    assert_eq!(
        result
            .err()
            .unwrap()
            .downcast_ref::<radio_cli::error::DomainError>()
            .unwrap()
            .code,
        radio_cli::error::ErrorCode::ProcessTimeout
    );
    assert!(started.elapsed() < Duration::from_secs(3));
}
