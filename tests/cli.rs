mod support;
use radio_cli::{model::Station, store::Store};
use std::{
    fs,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn radio(dir: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_radio"));
    c.arg("--data-dir").arg(dir);
    // Isolate from the developer's real config file. Without an explicit
    // --config the binary reads the platform default location, so a personal
    // language or playback setting would leak into every test. Config::load
    // rejects a --config path that does not exist, and /dev/null is an
    // always-present empty file on every supported platform.
    c.arg("--config").arg("/dev/null");
    c
}

fn radio_with(dir: &std::path::Path, config: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_radio"));
    c.arg("--data-dir").arg(dir).arg("--config").arg(config);
    c
}

#[test]
fn subtitles_json_management_is_explicit_and_failures_are_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let output = radio(dir.path())
        .args(["--json-v2", "subtitles", "models", "list"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"].as_array().unwrap().len(), 3);
    assert_eq!(value["data"][0]["present"], false);
    assert!(!dir.path().join("speech/runtime-2.0.1-v1").exists());
    for (args, code) in [
        (vec!["subtitles", "doctor"], "subtitle_runtime"),
        (
            vec!["subtitles", "models", "verify", "sensevoice-small-yue-int8"],
            "subtitle_integrity",
        ),
        (
            vec!["subtitles", "models", "remove", "../outside"],
            "subtitle_model",
        ),
    ] {
        let output = radio(dir.path())
            .arg("--json-v2")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], code);
    }
}

#[test]
fn cli_tests_ignore_the_developer_configuration() {
    let dir = tempfile::tempdir().unwrap();
    // Plant a configuration where each supported platform looks for the
    // default config.toml. Reading it switches the CLI to Chinese, which is
    // what a developer machine with a personal config would otherwise do.
    for relative in [
        std::path::Path::new("radio-cli"),
        std::path::Path::new("Library/Application Support/radio-cli"),
    ] {
        let path = dir.path().join(relative);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("config.toml"), "language = \"zh-CN\"\n").unwrap();
    }
    fn duplicate_error(url: &str, build: impl Fn() -> Command) -> String {
        let added = build()
            .args(["station", "add", "Planted", url])
            .output()
            .unwrap();
        assert!(
            added.status.success(),
            "{}",
            String::from_utf8_lossy(&added.stderr)
        );
        let duplicate = build()
            .args(["station", "add", "Planted", url])
            .output()
            .unwrap();
        assert!(!duplicate.status.success());
        String::from_utf8_lossy(&duplicate.stderr).into_owned()
    }
    // Without an explicit --config the planted configuration is read, so the
    // duplicate-station error arrives in Chinese.
    let leaked = duplicate_error("https://example.com/leaked", || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_radio"));
        command.arg("--data-dir").arg(dir.path());
        command
            .env_remove("RADIO_LANG")
            .env("XDG_CONFIG_HOME", dir.path())
            .env("HOME", dir.path());
        command
    });
    assert!(leaked.contains("疑似已存在"), "{leaked}");
    // The helper pins an explicit --config, so the same error stays in English
    // even with the planted configuration present.
    let isolated = duplicate_error("https://example.com/isolated", || {
        let mut command = radio(dir.path());
        command
            .env_remove("RADIO_LANG")
            .env("LC_ALL", "C")
            .env("XDG_CONFIG_HOME", dir.path())
            .env("HOME", dir.path());
        command
    });
    assert!(isolated.contains("already exists"), "{isolated}");
}

#[test]
fn localized_territory_search_keeps_original_json_in_both_languages() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Catalog station".into(),
        country: "Taiwan, Republic Of China".into(),
        countrycode: "TW".into(),
        active: true,
        ..Station::default()
    };
    store.upsert(&station).unwrap();
    for language in ["en", "zh-CN"] {
        for json in ["--json", "--json-v2"] {
            let output = radio(dir.path())
                .args([
                    "--lang",
                    language,
                    json,
                    "search",
                    "台湾",
                    "--country",
                    "TW",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let rows = if json == "--json-v2" {
                &value["data"]
            } else {
                &value
            };
            assert_eq!(rows.as_array().unwrap().len(), 1);
            assert_eq!(rows[0]["country"], station.country);
            assert_eq!(rows[0]["countrycode"], station.countrycode);
        }
    }
}

#[test]
fn recordings_open_creates_the_directory_and_passes_it_to_the_platform_opener() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let recordings = dir.path().join("recordings with spaces");
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        toml::to_string(&serde_json::json!({"recording_dir": recordings})).unwrap(),
    )
    .unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let opener = bin.join(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    fs::write(
        &opener,
        "#!/bin/sh\n[ -d \"$1\" ] || exit 1\nprintf '%s\\n' \"$#\" \"$1\" > \"$RADIO_TEST_OPEN_LOG\"\n",
    )
    .unwrap();
    fs::set_permissions(&opener, fs::Permissions::from_mode(0o700)).unwrap();
    let log = dir.path().join("open.log");
    let output = radio_with(&dir.path().join("data"), &config)
        .args(["recordings", "open"])
        .env("PATH", &bin)
        .env("RADIO_TEST_OPEN_LOG", &log)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        format!("1\n{}\n", recordings.display())
    );
}

#[test]
fn cli_roundtrip_and_invalid_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let add = radio(dir.path())
        .args([
            "--json",
            "station",
            "add",
            "上海电台",
            "https://example.invalid/live",
            "--backup-url",
            "http://example.invalid/backup",
        ])
        .output()
        .unwrap();
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let station: Station = serde_json::from_slice(&add.stdout).unwrap();
    assert!(
        radio(dir.path())
            .args(["favorites", "add", &station.stationuuid])
            .status()
            .unwrap()
            .success()
    );
    let search = radio(dir.path())
        .args(["--json", "search", "上海"])
        .output()
        .unwrap();
    let rows: Vec<Station> = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].favorite);
    let invalid = radio(dir.path())
        .args(["station", "add", "Bad", "file:///etc/passwd"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(
        !radio(dir.path())
            .args(["record", &station.stationuuid, "--duration", "0"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !radio(dir.path())
            .args(["tui"])
            .stdin(Stdio::null())
            .output()
            .unwrap()
            .status
            .success()
    );
    let help = radio(dir.path()).stdin(Stdio::null()).output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage"));
}

#[test]
fn direct_play_streams_large_extensionless_feeds_in_source_order() {
    let mut feed = "<rss><channel><title>Show</title><!--".to_owned();
    feed.push_str(&" ".repeat(10 * 1024 * 1024));
    feed.push_str(
        "--><item><title>No enclosure</title></item>\
        <item><title>First</title><enclosure url='episode-eof-a'/></item>\
        <item><title>Second</title><enclosure url='episode-eof-b'/></item></channel></rss>",
    );
    let server = support::Server::new(move |request, stream| {
        if request.starts_with("GET /feed ") {
            support::response(stream, 200, "application/octet-stream", feed.as_bytes());
        } else if request.starts_with("GET /fail.wav.xml ") {
            support::response(stream, 200, "audio/wav", b"RIFF");
        } else {
            support::response(stream, 405, "text/plain", b"");
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let mpv = support::fake_mpv(dir.path());
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        toml::to_string(&serde_json::json!({"mpv": mpv})).unwrap(),
    )
    .unwrap();
    let output = radio_with(dir.path(), &config)
        .args(["play", &format!("{}/feed", server.url)])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let commands = fs::read_to_string(mpv.with_extension("commands")).unwrap();
    let loads: Vec<_> = commands
        .lines()
        .filter(|l| l.contains("loadfile"))
        .collect();
    assert_eq!(loads.len(), 2);
    assert!(loads[0].contains("/episode-eof-a"));
    assert!(loads[1].contains("/episode-eof-b"));

    let output = radio_with(dir.path(), &config)
        .args(["play", &format!("{}/fail.wav.xml", server.url)])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        fs::read_to_string(mpv.with_extension("commands"))
            .unwrap()
            .lines()
            .any(|line| line.contains("loadfile") && line.contains("/fail.wav.xml"))
    );
}

#[test]
fn direct_play_uses_the_configured_timeout_after_recognizing_a_feed() {
    let served = std::sync::Mutex::new(std::collections::HashSet::new());
    let server = support::Server::new(move |request, stream| {
        if request.starts_with("HEAD ") {
            support::response(stream, 405, "text/plain", b"");
            return;
        }
        let path = request.split_whitespace().nth(1).unwrap();
        if !served.lock().unwrap().insert(path.to_owned()) {
            support::response(stream, 410, "text/plain", b"");
            return;
        }
        let (root, body) = if path == "/slow.xml" {
            (
                "<feed xmlns='http://www.w3.org/2005/Atom'>",
                "<title>Atom</title><entry><link rel='enclosure' href='/episode-eof-atom'/></entry></feed>",
            )
        } else {
            (
                "<rss>",
                "<channel><title>Slow feed</title><item><enclosure url='/episode-eof'/></item></channel></rss>",
            )
        };
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n{root}").unwrap();
        stream.flush().unwrap();
        thread::sleep(Duration::from_millis(5500));
        let _ = stream.write_all(body.as_bytes());
    });
    let dir = tempfile::tempdir().unwrap();
    let mpv = support::fake_mpv(dir.path());
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        toml::to_string(&serde_json::json!({"mpv":mpv,"request_timeout_secs":12})).unwrap(),
    )
    .unwrap();
    for (path, episode) in [("slow", "/episode-eof"), ("slow.xml", "/episode-eof-atom")] {
        let output = radio_with(dir.path(), &config)
            .args(["play", &format!("{}/{path}", server.url)])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            fs::read_to_string(mpv.with_extension("commands"))
                .unwrap()
                .contains(episode)
        );
    }
}

#[test]
fn declared_feeds_accept_long_xml_prologs() {
    let comment = format!("<!--{}-->", " ".repeat(19 * 1024));
    let server = support::Server::new(move |request, stream| {
        if request.starts_with("HEAD ") {
            support::response(stream, 405, "text/plain", b"");
        } else if request.starts_with("GET /rss ") {
            let feed = format!(
                "{comment}<rss><channel><title>RSS</title><item><enclosure url='/episode-eof-rss'/></item></channel></rss>"
            );
            support::response(
                stream,
                200,
                "Application/RSS+XML; charset=utf-8",
                feed.as_bytes(),
            );
        } else {
            let feed = format!(
                "{comment}<feed xmlns='http://www.w3.org/2005/Atom'><title>Atom</title><entry><link rel='enclosure' href='/episode-eof-atom'/></entry></feed>"
            );
            support::response(stream, 200, "application/atom+xml", feed.as_bytes());
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let mpv = support::fake_mpv(dir.path());
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        toml::to_string(&serde_json::json!({"mpv":mpv})).unwrap(),
    )
    .unwrap();
    for kind in ["rss", "atom"] {
        let output = radio_with(dir.path(), &config)
            .args(["play", &format!("{}/{kind}", server.url)])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            fs::read_to_string(mpv.with_extension("commands"))
                .unwrap()
                .contains(&format!("/episode-eof-{kind}"))
        );
    }
}

#[test]
fn direct_play_rejects_invalid_urls_with_the_domain_error() {
    let dir = tempfile::tempdir().unwrap();
    let output = radio(dir.path())
        .args(["--json-v2", "play", "file:///etc/passwd"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["error"]["code"], "invalid_url");
}

#[test]
fn playback_device_failure_preserves_the_json_error_code() {
    let dir = tempfile::tempdir().unwrap();
    let mpv = support::fake_mpv(dir.path());
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        toml::to_string(&serde_json::json!({
            "mpv": mpv, "audio_device": "test/fail"
        }))
        .unwrap(),
    )
    .unwrap();
    let output = radio_with(dir.path(), &config)
        .args(["--json-v2", "play", "https://example.com/live"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["error"]["code"], "audio_device_failed");
    assert_eq!(value["error"]["params"]["device"], "test/fail");
}

#[test]
fn devices_lists_the_configured_mpv_outputs_in_text_and_json() {
    let dir = tempfile::tempdir().unwrap();
    let mpv = support::fake_mpv(dir.path());
    let config = dir.path().join("config.toml");
    fs::write(
        &config,
        toml::to_string(&serde_json::json!({"mpv": mpv})).unwrap(),
    )
    .unwrap();
    for flag in ["--json", "--json-v2"] {
        let output = radio_with(dir.path(), &config)
            .args([flag, "devices"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let devices = if flag == "--json-v2" {
            assert_eq!(value["ok"], true);
            &value["data"]
        } else {
            &value
        };
        assert_eq!(devices[0]["name"], "auto");
        assert_eq!(devices[1]["description"], "Test headphones");
    }
    let output = radio_with(dir.path(), &config)
        .arg("devices")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("test/headphones\tTest headphones"));
    assert!(!mpv.with_extension("commands").exists());
}

#[test]
fn bad_config_is_reported_without_panicking() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("bad.toml");
    fs::write(&config, "volume = 200\n").unwrap();
    let output = radio_with(dir.path(), &config)
        .arg("doctor")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("0–100"));
}

#[test]
fn favorite_mutations_confirm_names_and_reject_missing_stations() {
    let dir = tempfile::tempdir().unwrap();
    let _config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Jazz 上海\x1b\n".into(),
        active: true,
        ..Station::default()
    };
    store.upsert(&station).unwrap();
    for action in ["add", "remove"] {
        let output = radio(dir.path())
            .args(["favorites", action, &station.stationuuid])
            .output()
            .unwrap();
        assert!(output.status.success());
        let confirmation = String::from_utf8(output.stdout).unwrap();
        assert!(confirmation.contains("Jazz 上海"));
        assert!(!confirmation.contains('\x1b'));
        let json = radio(dir.path())
            .args(["--json", "favorites", action, &station.stationuuid])
            .output()
            .unwrap();
        assert!(json.status.success());
        let result: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        assert_eq!(result["stationuuid"], station.stationuuid);
        assert_eq!(result["favorite"], action == "add");
        assert_eq!(
            store.station(&station.stationuuid).unwrap().favorite,
            action == "add"
        );
        let missing = radio(dir.path())
            .args(["favorites", action, &uuid::Uuid::new_v4().to_string()])
            .output()
            .unwrap();
        assert!(!missing.status.success());
        assert!(missing.stdout.is_empty());
        assert!(!missing.stderr.is_empty());
    }
}

#[test]
fn cli_language_precedence_and_unknown_locale_notice() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    fs::write(&config, "language = 'zh-CN'\n").unwrap();
    for (args, radio_lang, lc_all, expected) in [
        (
            vec!["--lang", "en"],
            "zh-CN",
            "zh_CN.UTF-8",
            "Station not found",
        ),
        (vec![], "en", "zh_CN.UTF-8", "Station not found"),
        (vec![], "", "en_US.UTF-8", "本地未找到电台"),
        (vec!["--lang", "zh-CN"], "en", "C", "本地未找到电台"),
        (
            vec!["--lang", "unknown"],
            "zh-CN",
            "zh_CN.UTF-8",
            "Station not found",
        ),
    ] {
        let result = radio_with(dir.path(), &config)
            .args(args)
            .args(["info", &uuid::Uuid::new_v4().to_string()])
            .env("RADIO_LANG", radio_lang)
            .env("LC_ALL", lc_all)
            .output()
            .unwrap();
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(error.contains(expected), "{error}");
        assert!(error.matches("unsupported language").count() <= 1);
    }
    let result = radio(dir.path())
        .args(["info", &uuid::Uuid::new_v4().to_string()])
        .env_remove("RADIO_LANG")
        .env("LC_ALL", "zh_CN.UTF-8")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&result.stderr).contains("本地未找到电台"));
}

#[test]
fn station_cli_supports_edit_backups_list_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    let output = radio(dir.path())
        .args([
            "--json",
            "station",
            "add",
            "Before",
            "https://example.com/live",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let station: Station = serde_json::from_slice(&output.stdout).unwrap();
    let id = station.stationuuid.as_str();
    for args in [
        vec![
            "station",
            "edit",
            id,
            "--name",
            "After",
            "--url",
            "https://example.com/changed",
        ],
        vec![
            "station",
            "backups",
            id,
            "--add",
            "https://example.com/backup",
        ],
    ] {
        let output = radio(dir.path()).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = radio(dir.path())
        .args(["--json", "station", "list", "--all"])
        .output()
        .unwrap();
    let page: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["name"], "After");
    let duplicate = radio(dir.path())
        .args([
            "station",
            "add",
            "Again",
            "https://EXAMPLE.com:443/changed#ignored",
        ])
        .output()
        .unwrap();
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already exists"));
    let output = radio(dir.path())
        .args(["station", "remove", id, "--keep-references"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let removed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(removed["placeholder_kept"], true);
    let output = radio(dir.path()).args(["info", id]).output().unwrap();
    let row: Station = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(row.name, "After");
    assert!(!row.active);
}

#[test]
fn facet_cli_reports_real_local_values() {
    let dir = tempfile::tempdir().unwrap();
    let _config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    store
        .upsert(&Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: "Fixture".into(),
            active: true,
            countrycode: "CN".into(),
            languagecodes: "zh,en".into(),
            tags: "jazz".into(),
            ..Station::default()
        })
        .unwrap();
    for (command, prefix, expected) in [
        ("countries", "c", "CN"),
        ("countries", "中", "CN"),
        ("countries", "中国", "CN"),
        ("languages", "zh", "zh"),
        ("tags", "ja", "jazz"),
    ] {
        let output = radio(dir.path())
            .args(["--json", command, "--prefix", prefix])
            .output()
            .unwrap();
        assert!(output.status.success());
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result.as_array().unwrap().len(), 1);
        assert_eq!(result[0]["value"], expected);
        assert_eq!(result[0]["count"], 1);
    }
}

#[test]
fn country_facet_cli_accepts_chinese_alias_prefixes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    for code in ["AU", "HK", "HK", "MO"] {
        store
            .upsert(&Station {
                stationuuid: uuid::Uuid::new_v4().to_string(),
                name: "Country fixture".into(),
                countrycode: code.into(),
                active: true,
                ..Station::default()
            })
            .unwrap();
    }
    for language in ["en", "zh-CN"] {
        for json in ["--json", "--json-v2"] {
            for (prefix, codes) in [
                ("香", vec!["HK"]),
                (" 香港　", vec!["HK"]),
                ("澳", vec!["AU", "MO"]),
                ("澳门", vec!["MO"]),
            ] {
                let output = radio(dir.path())
                    .args(["--lang", language, json, "countries", "--prefix", prefix])
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                let rows = if json == "--json" {
                    &result
                } else {
                    &result["data"]
                };
                let expected: Vec<_> = codes
                    .iter()
                    .map(|code| {
                        serde_json::json!({
                            "value": code,
                            "count": if *code == "HK" { 2 } else { 1 },
                        })
                    })
                    .collect();
                assert_eq!(
                    rows.as_array().unwrap(),
                    &expected,
                    "{language} {json} {prefix}"
                );
            }
        }
    }
}

#[test]
fn media_lock_blocks_only_competing_media_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let _lock = radio_cli::process::MediaLock::acquire(&config.runtime_dir).unwrap();
    assert!(
        radio(dir.path())
            .args(["--json", "search"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let result = radio(dir.path())
        .args(["play", &uuid::Uuid::new_v4().to_string()])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Another radio"));
}

#[cfg(target_os = "linux")]
#[test]
fn finished_session_releases_lock_even_while_a_fork_inherits_its_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let config = support::config(dir.path());
    let lock = radio_cli::process::MediaLock::acquire(&config.runtime_dir).unwrap();
    unsafe {
        let mut pipe = [0; 2];
        assert_eq!(libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC), 0);
        let pid = libc::fork();
        assert!(pid >= 0);
        if pid == 0 {
            // Only async-signal-safe calls after forking the test process.
            libc::close(pipe[1]);
            let mut byte = 0u8;
            libc::read(pipe[0], (&mut byte as *mut u8).cast(), 1);
            libc::_exit(0);
        }
        libc::close(pipe[0]);
        drop(lock);
        let next = radio_cli::process::MediaLock::acquire(&config.runtime_dir);
        let byte = 1u8;
        libc::write(pipe[1], (&byte as *const u8).cast(), 1);
        libc::close(pipe[1]);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
        assert!(
            next.is_ok(),
            "inherited descriptor prolonged the finished session"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn owned_children_exit_after_frontend_sigkill() {
    if let Some(path) = std::env::var_os("RADIO_TEST_CHILD_PID") {
        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        let mut child = radio_cli::process::spawn_owned(command).unwrap();
        fs::write(path, child.id().to_string()).unwrap();
        let _ = child.wait();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("child.pid");
    let mut parent = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "owned_children_exit_after_frontend_sigkill"])
        .env("RADIO_TEST_CHILD_PID", &path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        if Instant::now() > deadline {
            parent.kill().unwrap();
            parent.wait().unwrap();
            panic!("child never started");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let pid = fs::read_to_string(path).unwrap().parse::<i32>().unwrap();
    parent.kill().unwrap();
    parent.wait().unwrap();
    let state_path = format!("/proc/{pid}/stat");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let state = fs::read_to_string(&state_path);
        if state.is_err()
            || state
                .unwrap()
                .rsplit(')')
                .next()
                .unwrap()
                .trim_start()
                .starts_with('Z')
        {
            break;
        }
        if Instant::now() > deadline {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            panic!("owned child survived frontend SIGKILL");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn tui_restores_terminal_on_quit_ctrl_c_and_sigterm() {
    fn drain(master: &mut fs::File, output: &mut String) {
        let mut buffer = [0; 8192];
        while let Ok(n) = master.read(&mut buffer) {
            if n == 0 {
                break;
            }
            output.push_str(&String::from_utf8_lossy(&buffer[..n]));
        }
    }
    for mode in ["q", "ctrl-c", "sigterm"] {
        let dir = tempfile::tempdir().unwrap();
        let config = support::config(dir.path());
        let store = Store::open(&dir.path().join("radio.db")).unwrap();
        store
            .upsert(&Station {
                stationuuid: uuid::Uuid::new_v4().to_string(),
                name: "本地测试".into(),
                active: true,
                custom: true,
                ..Station::default()
            })
            .unwrap();
        let (mut master, slave, before) = unsafe {
            let mut master = 0;
            let mut slave = 0;
            let mut size = libc::winsize {
                ws_row: 24,
                ws_col: 100,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size
                ),
                0
            );
            let mut termios = std::mem::zeroed::<libc::termios>();
            assert_eq!(libc::tcgetattr(slave, &mut termios), 0);
            let flags = libc::fcntl(master, libc::F_GETFL);
            assert_ne!(
                libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK),
                -1
            );
            (
                fs::File::from_raw_fd(master),
                fs::File::from_raw_fd(slave),
                termios,
            )
        };
        let feed = support::Server::new(|_, stream| {
            support::response(stream, 200, "application/rss+xml",
                b"<rss><channel><title>Test Show</title><item><title>Test Episode</title><enclosure url='/audio.mp3'/></item><item><title>SecondEpisode</title><enclosure url='/second.mp3'/></item></channel></rss>");
        });
        store.set_meta("pref_source", "favorites").unwrap();
        let mpv = support::fake_mpv(dir.path());
        let config_path = dir.path().join("tui.toml");
        fs::write(
            &config_path,
            toml::to_string(&serde_json::json!({"mpv":mpv, "resume":"selection"})).unwrap(),
        )
        .unwrap();
        let mut cmd = radio_with(dir.path(), &config_path);
        if mode != "q" {
            cmd.arg("tui");
        }
        if mode != "sigterm" {
            cmd.arg(format!("{}/feed.rss", feed.url));
        }
        let mut child = cmd
            .env("TERM", "xterm-256color")
            .env("NO_COLOR", if mode == "q" { "1" } else { "" })
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut output = String::new();
        let rendered = if mode == "sigterm" {
            "radio"
        } else {
            "SecondEpisode"
        };
        while !output.contains(rendered) && Instant::now() < deadline {
            drain(&mut master, &mut output);
            thread::sleep(Duration::from_millis(20));
        }
        assert!(output.contains(rendered), "TUI did not render: {output}");
        if mode != "sigterm" {
            while !fs::read_to_string(mpv.with_extension("commands"))
                .unwrap_or_default()
                .contains("/audio.mp3")
            {
                assert!(Instant::now() < deadline, "TUI did not start episode audio");
                drain(&mut master, &mut output);
                thread::sleep(Duration::from_millis(20));
            }
        }
        if mode == "q" {
            master.write_all(b"\x1b[B\r").unwrap();
            while !fs::read_to_string(mpv.with_extension("commands"))
                .unwrap_or_default()
                .contains("/second.mp3")
            {
                assert!(
                    Instant::now() < deadline,
                    "Enter did not play the selected feed episode"
                );
                drain(&mut master, &mut output);
                thread::sleep(Duration::from_millis(20));
            }
            for sequence in output.split("\x1b[").skip(1) {
                let end = sequence.bytes().find(|b| (0x40..=0x7e).contains(b));
                assert_ne!(end, Some(b'm'), "NO_COLOR emitted SGR: {output}");
            }
            // Wait for mpv's file-loaded event before submitting a seek.
            while fs::read_to_string(mpv.with_extension("commands"))
                .unwrap_or_default()
                .split("/second.mp3")
                .nth(1)
                .is_none_or(|log| !log.contains("\"pause\",false"))
            {
                assert!(Instant::now() < deadline, "second episode did not start");
                drain(&mut master, &mut output);
                thread::sleep(Duration::from_millis(20));
            }
            master.write_all(b":podcast seek 0:07\r\x1b[1;3C").unwrap();
            loop {
                let log = fs::read_to_string(mpv.with_extension("commands")).unwrap();
                if log.contains("\"seek\",7.0,\"absolute+exact\"")
                    && log.contains("\"seek\",15.0,\"relative+exact\"")
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "missing direct episode seek: {log}"
                );
                drain(&mut master, &mut output);
                thread::sleep(Duration::from_millis(20));
            }
        }
        // Exercise resize handling before leaving.
        unsafe {
            let size = libc::winsize {
                ws_row: 12,
                ws_col: 50,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size);
        }
        match mode {
            "q" => master.write_all(b"q").unwrap(),
            "ctrl-c" => master.write_all(&[3]).unwrap(),
            _ => unsafe {
                assert_eq!(libc::kill(child.id() as i32, libc::SIGTERM), 0);
            },
        }
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "{mode}: {output}");
                break;
            }
            if Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("TUI did not exit: {mode}");
            }
            drain(&mut master, &mut output);
            thread::sleep(Duration::from_millis(20));
        }
        unsafe {
            let mut after = std::mem::zeroed::<libc::termios>();
            assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut after), 0);
            assert_eq!(
                support::terminal_local_flags(&before),
                support::terminal_local_flags(&after),
                "terminal flags not restored on {mode}"
            );
        }
        assert_eq!(
            fs::read_dir(&config.runtime_dir).unwrap().count(),
            1,
            "only media.lock should remain"
        );
    }
}

#[test]
fn recordings_list_keeps_tabs_in_diagnostic_lines() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let record: radio_cli::model::Recording = serde_json::from_value(serde_json::json!({
        "id":"tabs", "stationuuid":"s", "station_name":"Recorded stream",
        "source_url_resolved":"https://example.com", "started_at":"2026-01-01",
        "stopped_at":null, "media_duration_ms":null, "codec":"mp3", "container":"mp3",
        "path":"/tmp/sample", "size_bytes":1, "status":"complete", "reconnects":0,
        "error":"frame\tpts\tsize\n1\t0\t64"
    }))
    .unwrap();
    store.save_recording(&record).unwrap();
    let output = radio(dir.path())
        .args(["recordings", "list"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("frame\tpts\tsize"), "{text}");
    assert!(text.contains("1\t0\t64"), "{text}");
}

#[test]
fn recordings_list_preserves_diagnostic_tails_without_terminal_controls() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let body = "x".repeat(7000);
    let record: radio_cli::model::Recording = serde_json::from_value(serde_json::json!({
        "id":"diagnostics", "stationuuid":"s", "station_name":"Recorded stream",
        "source_url_resolved":"https://example.com", "started_at":"2026-01-01",
        "stopped_at":null, "media_duration_ms":null, "codec":"mp3", "container":"mp3",
        "path":"/tmp/sample", "size_bytes":1, "status":"complete", "reconnects":2,
        "error":format!("first line\n{body}\n\u{1b}[31mFINAL_DIAGNOSTIC\u{1b}[0m")
    }))
    .unwrap();
    store.save_recording(&record).unwrap();
    for (lang, warning) in [("en", "audio may have gaps"), ("zh-CN", "音频可能有缺口")] {
        let output = radio(dir.path())
            .args(["--lang", lang, "recordings", "list"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(&body));
        assert!(text.contains("\n  first line\n"));
        assert!(text.contains("FINAL_DIAGNOSTIC"));
        assert!(text.contains(warning));
        assert!(!text.contains('\u{1b}'));
    }
}

#[test]
fn large_lists_expose_pages_totals_and_full_exports() {
    let dir = tempfile::tempdir().unwrap();
    let _config = support::config(dir.path());
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    for i in 0..105 {
        let station = Station {
            stationuuid: uuid::Uuid::new_v4().to_string(),
            name: format!("station {i:03}"),
            active: true,
            ..Station::default()
        };
        store.upsert(&station).unwrap();
        store.favorite(&station.stationuuid, true).unwrap();
        store.played(&station.stationuuid).unwrap();
        let r: radio_cli::model::Recording = serde_json::from_value(serde_json::json!({
            "id":format!("r-{i:03}"),"stationuuid":station.stationuuid,"station_name":station.name,"source_url_resolved":"https://example.com","started_at":format!("2026-01-01T00:{:02}:{:02}Z", i/60,i%60),"stopped_at":null,"media_duration_ms":null,"codec":"mp3","container":"mp3","path":"/tmp/test","size_bytes":1,"status":"complete","error":null
        })).unwrap();
        store.save_recording(&r).unwrap();
    }
    // Updating an old recording must not move it ahead of newer starts.
    let first = store.recordings_page(1, 104).unwrap().remove(0);
    store.save_recording(&first).unwrap();
    assert_eq!(store.recordings_page(1, 104).unwrap()[0].id, first.id);
    for command in [
        vec!["favorites", "list"],
        vec!["history"],
        vec!["recordings", "list"],
    ] {
        for (options, len, more) in [
            (vec![], 100, true),
            (vec!["--offset", "100"], 5, false),
            (vec!["--offset", "105"], 0, false),
            (vec!["--all"], 105, false),
            (vec!["--all", "--limit", "10", "--offset", "7"], 98, false),
        ] {
            let output = radio(dir.path())
                .arg("--json")
                .args(&command)
                .args(options)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let page: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(page["items"].as_array().unwrap().len(), len);
            assert_eq!(page["total"], 105);
            assert_eq!(page["has_more"], more);
            let ids: std::collections::HashSet<_> = page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_str().or_else(|| item["stationuuid"].as_str()))
                .collect();
            assert_eq!(ids.len(), len, "pages repeated entries");
        }
    }
}

#[test]
fn json_v2_is_atomic_preserves_legacy_and_has_stable_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let _config = support::config(dir.path());
    let read_json = |output: std::process::Output, code: i32| {
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let station = read_json(
        radio(dir.path())
            .args([
                "--json-v2",
                "station",
                "add",
                "JSON station",
                "https://example.com/live",
            ])
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(station["ok"], true);
    let legacy = read_json(
        radio(dir.path())
            .args(["--json", "search", "JSON"])
            .output()
            .unwrap(),
        0,
    );
    assert!(legacy.is_array());
    let modern = read_json(
        radio(dir.path())
            .args(["--json-v2", "search", "JSON"])
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(modern["data"], legacy);
    for lang in ["en", "zh-CN"] {
        let failure = read_json(
            radio(dir.path())
                .args(["--lang", lang, "--json-v2", "info", "missing"])
                .output()
                .unwrap(),
            1,
        );
        assert_eq!(failure["ok"], false);
        assert_eq!(failure["error"]["code"], "station_not_found");
        assert!(failure["error"]["params"].is_object());
    }
    let usage = read_json(
        radio(dir.path())
            .args(["--json-v2", "no-such-command"])
            .output()
            .unwrap(),
        2,
    );
    assert_eq!(usage["error"]["code"], "usage_error");
    let no_command = read_json(radio(dir.path()).arg("--json-v2").output().unwrap(), 2);
    assert_eq!(no_command["error"]["code"], "usage_error");
    let config = support::config(dir.path());
    let lock = radio_cli::process::MediaLock::acquire(&config.runtime_dir).unwrap();
    let busy = read_json(
        radio(dir.path())
            .args([
                "--json-v2",
                "play",
                station["data"]["stationuuid"].as_str().unwrap(),
            ])
            .output()
            .unwrap(),
        4,
    );
    assert_eq!(busy["error"]["code"], "media_busy");
    drop(lock);
    let missing_config = dir.path().join("missing-player.toml");
    fs::write(&missing_config, "mpv = '/does/not/exist'\n").unwrap();
    let dependency = read_json(
        radio_with(dir.path(), &missing_config)
            .args([
                "--json-v2",
                "play",
                station["data"]["stationuuid"].as_str().unwrap(),
            ])
            .output()
            .unwrap(),
        3,
    );
    assert_eq!(dependency["error"]["code"], "missing_dependency");
}

#[test]
fn completions_and_manual_are_generated_without_preparing_data() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("uncreated");
    for (args, expected) in [
        (vec!["completions", "zsh"], "#compdef radio"),
        (vec!["completions", "bash"], "_radio()"),
        (vec!["completions", "fish"], "complete -c radio"),
        (vec!["man"], ".TH radio 1"),
    ] {
        let output = radio(&data).args(&args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let content = String::from_utf8(output.stdout).unwrap();
        assert!(
            content.contains(expected),
            "{}",
            &content[..content.len().min(300)]
        );
        assert!(content.contains("recordings"));
        assert!(!data.exists());
    }
    let v2 = radio(&data)
        .args(["--json-v2", "completions", "zsh"])
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&v2.stdout).unwrap();
    assert!(value["data"].as_str().unwrap().contains("#compdef radio"));
    let english = radio(&data).args(["--lang", "en", "man"]).output().unwrap();
    let chinese_host = radio(&data)
        .env("LANG", "zh_CN.UTF-8")
        .env("LC_ALL", "zh_CN.UTF-8")
        .env("RADIO_LANG", "zh-CN")
        .args(["--lang", "en", "man"])
        .output()
        .unwrap();
    assert!(english.status.success());
    assert!(chinese_host.status.success());
    assert_eq!(english.stdout, chinese_host.stdout);
}

#[test]
fn zsh_completes_root_and_nested_subcommands_on_tab() {
    if Command::new("zsh").arg("--version").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let generated = radio(dir.path())
        .args(["completions", "zsh"])
        .output()
        .unwrap();
    assert!(generated.status.success());
    fs::write(dir.path().join("_radio"), generated.stdout).unwrap();
    fs::write(
        dir.path().join(".zshrc"),
        r#"
        fpath=("$ZDOTDIR" $fpath)
        autoload -Uz compinit
        compinit -D -u || exit 1
        bindkey -e
        bindkey "^I" expand-or-complete
        radio() { print -r -- "$*" >> "$ZDOTDIR/results" }
        touch "$ZDOTDIR/ready"
    "#,
    )
    .unwrap();
    let script = r#"
        zmodload zsh/zpty || exit 1
        zpty -b shell zsh -d -i || exit 1
        trap 'zpty -d shell' EXIT
        for i in {1..1500}; do
            [[ -e ready ]] && break
            zpty -r shell text && print -rn -- "$text"
            sleep 0.02
        done
        [[ -e ready ]] || exit 2
        zpty -w shell $'radio pl\t'
        zpty -w shell $'radio podcast ep\t'
        for i in {1..1500}; do
            [[ -f results && $(wc -l <results) -eq 2 ]] && exit 0
            zpty -r shell text && print -rn -- "$text"
            sleep 0.02
        done
        exit 3
    "#;
    let result = Command::new("zsh")
        .args(["-fc", script])
        .env("ZDOTDIR", dir.path())
        .env("TERM", "xterm-256color")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}: {} {}",
        result.status,
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let lines = fs::read_to_string(dir.path().join("results")).unwrap();
    assert_eq!(
        lines.lines().map(str::trim_end).collect::<Vec<_>>(),
        ["play", "podcast episodes"]
    );
}

#[test]
fn completions_are_generated_in_english() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("uncreated");
    for shell in ["bash", "zsh", "fish"] {
        let english = radio(&data)
            .args(["--lang", "en", "completions", shell])
            .output()
            .unwrap();
        let chinese_host = radio(&data)
            .env("LANG", "zh_CN.UTF-8")
            .env("LC_ALL", "zh_CN.UTF-8")
            .env("RADIO_LANG", "zh-CN")
            .args(["completions", shell])
            .output()
            .unwrap();
        let explicit_chinese = radio(&data)
            .args(["--lang", "zh-CN", "completions", shell])
            .output()
            .unwrap();
        assert!(english.status.success());
        assert!(chinese_host.status.success());
        assert!(explicit_chinese.status.success());
        assert_eq!(english.stdout, chinese_host.stdout, "{shell}");
        assert_eq!(english.stdout, explicit_chinese.stdout, "{shell}");
    }
}

#[test]
fn release_script_pins_english_generated_files() {
    let script = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/package-release.sh"),
    )
    .unwrap();
    // Generated release files must not follow the packaging host language.
    assert!(
        script.contains(r#""$release_binary" --lang en man"#),
        "{script}"
    );
    assert!(
        script.contains(r#""$release_binary" --lang en completions "$release_shell""#),
        "{script}"
    );
}

#[test]
fn doctor_missing_dependencies_return_one_error_envelope_with_exit_three() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("doctor.toml");
    fs::write(
        &config,
        "mpv='/missing/mpv'\nffmpeg='/missing/ffmpeg'\nffprobe='/missing/ffprobe'\n",
    )
    .unwrap();
    let output = radio_with(dir.path(), &config)
        .args(["--json-v2", "doctor"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["code"], "missing_dependency");
    assert!(result.get("data").is_none());
}

#[test]
fn malformed_json_v2_flags_still_receive_usage_envelopes() {
    let dir = tempfile::tempdir().unwrap();
    for flag in ["--json-v2=true", "--json-v2=false", "--json-v2=invalid"] {
        let output = radio(dir.path()).args([flag, "search"]).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["code"], "usage_error");
    }
}

#[test]
fn operation_messages_follow_the_selected_cli_language() {
    let dir = tempfile::tempdir().unwrap();
    for (lang, expected) in [("en", "Recovery complete"), ("zh-CN", "恢复完成")] {
        let output = radio(dir.path())
            .args(["--lang", lang, "recordings", "recover"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains(expected));
    }
}

#[test]
fn completed_recording_summaries_follow_cli_language() {
    let bytes = support::fixture("libmp3lame", "mp3");
    let server =
        support::Server::new(move |_, stream| support::response(stream, 200, "audio/mpeg", &bytes));
    for (language, expected) in [("en", "Recording complete:"), ("zh-CN", "录音 complete:")] {
        let dir = tempfile::tempdir().unwrap();
        let add = radio(dir.path())
            .args(["--json", "station", "add", "Summary", &server.url])
            .output()
            .unwrap();
        assert!(add.status.success());
        let station: Station = serde_json::from_slice(&add.stdout).unwrap();
        let output = radio(dir.path())
            .args([
                "--lang",
                language,
                "record",
                &station.stationuuid,
                "--duration",
                "1s",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(expected));
    }
}

#[test]
fn help_about_uses_the_language_before_clap_exits() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("help.toml");
    fs::write(&config, "language = 'zh-CN'\n").unwrap();
    for (args, expected) in [
        (vec!["--lang", "en", "--help"], "Lightweight terminal radio"),
        (vec!["--lang=zh-CN", "--help"], "轻量终端收音机"),
        (vec!["--help", "--lang", "zh-CN"], "轻量终端收音机"),
        (vec!["--help", "--lang", "en"], "Lightweight terminal radio"),
        (vec!["--help"], "轻量终端收音机"),
    ] {
        let output = radio_with(dir.path(), &config)
            .env("RADIO_LANG", "")
            .env("LC_ALL", "C")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(expected),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    assert!(!dir.path().join("radio.db").exists());
}

#[test]
fn doctor_space_detail_follows_the_cli_language() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("doctor.toml");
    fs::write(
        &config,
        "mpv='/missing/mpv'\nffmpeg='/missing/ffmpeg'\nffprobe='/missing/ffprobe'\n",
    )
    .unwrap();
    for (language, expected) in [("en", "bytes available"), ("zh-CN", "可用")] {
        let output = radio_with(dir.path(), &config)
            .args(["--lang", language, "--json", "doctor"])
            .output()
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let space = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "recording_space")
            .unwrap();
        assert!(space["detail"].as_str().unwrap().contains(expected));
        assert!(space["available_bytes"].is_u64() && space["minimum_bytes"].is_u64());
    }
}

#[test]
fn play_and_random_progress_follow_the_cli_language() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("play.toml");
    let mpv = support::fake_mpv(dir.path());
    fs::write(&config, format!("mpv = {:?}\n", mpv.to_str().unwrap())).unwrap();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let station = Station {
        stationuuid: uuid::Uuid::new_v4().to_string(),
        name: "Progress".into(),
        url: "https://example.com/fail".into(),
        custom: true,
        active: true,
        ..Station::default()
    };
    store.upsert(&station).unwrap();
    for (language, expected, unexpected) in [
        ("en", "Playback failed:", "播放失败"),
        ("zh-CN", "播放失败:", "Playback failed:"),
    ] {
        for command in [vec!["play", station.stationuuid.as_str()], vec!["random"]] {
            let output = radio_with(dir.path(), &config)
                .args(["--lang", language])
                .args(command)
                .output()
                .unwrap();
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(expected), "{stderr}");
            assert!(!stderr.contains(unexpected), "{stderr}");
        }
    }
}

#[test]
fn podcast_discovery_lists_choices_offline_and_validates_chart_options() {
    let dir = tempfile::tempdir().unwrap();
    for command in ["browse", "categories"] {
        let output = radio(dir.path())
            .args(["--json-v2", "podcast", command, "--country", "CN"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let rows = value["data"]["items"].as_array().unwrap();
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|row| row["command"].is_string()));
        if command == "categories" {
            assert!(rows.iter().any(|row| row["slug"] == "technology"));
        }
    }
    let output = radio(dir.path())
        .args(["podcast", "categories", "--country", "CN"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("podcast charts --country CN --category technology")
    );
    for args in [
        vec!["charts", "--category", "invalid"],
        vec!["charts", "--limit", "0"],
        vec!["charts", "--limit", "101"],
        vec!["charts", "--country", "../CN"],
    ] {
        assert!(
            !radio(dir.path())
                .arg("podcast")
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[test]
fn podcast_json_pages_errors_and_help_keep_the_existing_contract() {
    let dir = tempfile::tempdir().unwrap();
    let output = radio(dir.path())
        .args(["--json-v2", "podcast", "list"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["data"]["items"], serde_json::json!([]));
    assert_eq!(value["data"]["limit"], 100);
    let output = radio(dir.path())
        .args(["--json-v2", "podcast", "episodes", "missing"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["error"]["code"], "podcast_failed");
    let output = radio(dir.path())
        .args(["podcast", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    for command in ["download", "queue", "import", "export", "refresh"] {
        assert!(help.contains(command));
    }
}

#[test]
fn concurrent_standalone_recordings_coexist_with_media_lock_and_protect_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = radio_cli::config::Config::load(None, Some(dir.path()), None).unwrap();
    cfg.prepare().unwrap();

    // Hold playback MediaLock (simulating an open TUI session).
    let _media_lock = radio_cli::process::MediaLock::acquire(&cfg.runtime_dir).unwrap();

    // Streaming audio fixture that stays open for ~3 seconds.
    let chunk = support::fixture("libmp3lame", "mp3");
    let stream_chunk = chunk.clone();
    let live_server = support::Server::new(move |_, stream| {
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n");
        for _ in 0..12 {
            if stream.write_all(&stream_chunk).is_err() {
                break;
            }
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(250));
        }
    });
    // Prematurely ending stream: short valid MP3 (< 1s) with 30s target duration.
    let short_chunk = chunk;
    let short_server = support::Server::new(move |_, stream| {
        support::response(stream, 200, "audio/mpeg", &short_chunk)
    });

    let add_station = |name: &str, url: &str| -> Station {
        let out = radio(dir.path())
            .args(["--json", "station", "add", name, url])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let s1 = add_station("Alpha", &format!("{}/alpha", live_server.url));
    let s2 = add_station("Beta", &format!("{}/beta", live_server.url));
    let s3 = add_station("GammaShort", &format!("{}/gamma", short_server.url));

    // Expired --until fails cleanly before creating a recording row.
    let past = (jiff::Timestamp::now() - jiff::SignedDuration::from_secs(10)).to_string();
    let expired = radio(dir.path())
        .args(["--json-v2", "record", &s1.stationuuid, "--until", &past])
        .output()
        .unwrap();
    assert_eq!(expired.status.code(), Some(1));
    let expired_json: serde_json::Value = serde_json::from_slice(&expired.stdout).unwrap();
    assert_eq!(expired_json["ok"], false);
    assert_eq!(expired_json["error"]["code"], "until_expired");
    assert!(
        expired_json["error"]["params"]
            .get("recording_id")
            .is_none()
    );

    // Launch 3 concurrent recordings while MediaLock is held.
    let id1 = "11111111-1111-4111-8111-111111111111";
    let id2 = "22222222-2222-4222-8222-222222222222";
    let id3 = "33333333-3333-4333-8333-333333333333";
    let until = (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(2)).to_string();

    let c1 = radio(dir.path())
        .args([
            "--json-v2",
            "record",
            &s1.stationuuid,
            "--until",
            &until,
            "--id",
            id1,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let c2 = radio(dir.path())
        .args([
            "--json",
            "record",
            &s2.stationuuid,
            "--duration",
            "1s",
            "--id",
            id2,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let c3 = radio(dir.path())
        .args([
            "--json-v2",
            "record",
            &s3.stationuuid,
            "--duration",
            "30s",
            "--id",
            id3,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Wait briefly for id1 to become active, then test active lifecycle protection.
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let active_wait = Instant::now() + Duration::from_secs(2);
    while Instant::now() < active_wait {
        if store.recording(id1).is_ok_and(|r| r.status == "recording") {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    if store.recording(id1).is_ok_and(|r| r.status == "recording") {
        // Active recording must reject remove with recording_in_use.
        let rm_active = radio(dir.path())
            .args(["--json-v2", "recordings", "remove", id1])
            .output()
            .unwrap();
        assert_eq!(rm_active.status.code(), Some(1));
        let rm_json: serde_json::Value = serde_json::from_slice(&rm_active.stdout).unwrap();
        assert_eq!(rm_json["error"]["code"], "recording_in_use");

        // recordings recover must skip active recording and leave it recording.
        let rec_out = radio(dir.path())
            .args(["--json-v2", "recordings", "recover"])
            .output()
            .unwrap();
        assert!(rec_out.status.success());
        assert!(matches!(
            store.recording(id1).unwrap().status.as_str(),
            "recording" | "finalizing" | "complete"
        ));
    }

    let o1 = c1.wait_with_output().unwrap();
    let o2 = c2.wait_with_output().unwrap();
    let o3 = c3.wait_with_output().unwrap();

    assert!(
        o1.status.success(),
        "{}",
        String::from_utf8_lossy(&o1.stderr)
    );
    let j1: serde_json::Value = serde_json::from_slice(&o1.stdout).unwrap();
    assert_eq!(j1["ok"], true);
    assert_eq!(j1["data"].as_array().unwrap().len(), 1);
    assert_eq!(j1["data"][0]["id"], id1);
    assert_eq!(j1["data"][0]["status"], "complete");
    assert!(j1["data"][0]["requested_until"].is_string());

    // Legacy --json keeps array shape and returns its own recording_id.
    assert!(
        o2.status.success(),
        "{}",
        String::from_utf8_lossy(&o2.stderr)
    );
    let j2: serde_json::Value = serde_json::from_slice(&o2.stdout).unwrap();
    assert_eq!(j2.as_array().unwrap().len(), 1);
    assert_eq!(j2[0]["id"], id2);
    assert_eq!(j2[0]["status"], "complete");
    assert_eq!(j2[0]["requested_duration_ms"], 1000);

    // Premature stream failure emits single v2 error envelope with error.params.recording_id.
    assert_eq!(o3.status.code(), Some(1));
    let j3: serde_json::Value = serde_json::from_slice(&o3.stdout).unwrap();
    assert_eq!(j3["ok"], false);
    assert_eq!(j3["error"]["code"], "recording_incomplete");
    assert_eq!(j3["error"]["params"]["recording_id"], id3);

    // recordings info returns exact factual metadata for each recording.
    let info1 = radio(dir.path())
        .args(["--json-v2", "recordings", "info", id1])
        .output()
        .unwrap();
    assert!(info1.status.success());
    let info1_json: serde_json::Value = serde_json::from_slice(&info1.stdout).unwrap();
    assert_eq!(info1_json["data"]["id"], id1);
    assert_eq!(info1_json["data"]["status"], "complete");
    assert!(info1_json["data"]["media_duration_ms"].is_u64());

    // Duplicate --id is rejected before touching existing recording.
    let dup = radio(dir.path())
        .args([
            "--json-v2",
            "record",
            &s1.stationuuid,
            "--duration",
            "1s",
            "--id",
            id1,
        ])
        .output()
        .unwrap();
    assert_eq!(dup.status.code(), Some(1));
    let dup_json: serde_json::Value = serde_json::from_slice(&dup.stdout).unwrap();
    assert_eq!(dup_json["error"]["code"], "recording_exists");

    // recordings remove succeeds on finished recordings even while MediaLock is held.
    let rm_done = radio(dir.path())
        .args(["--json-v2", "recordings", "remove", id2])
        .output()
        .unwrap();
    assert!(
        rm_done.status.success(),
        "{}",
        String::from_utf8_lossy(&rm_done.stderr)
    );
    let rm_done_json: serde_json::Value = serde_json::from_slice(&rm_done.stdout).unwrap();
    assert_eq!(rm_done_json["data"]["removed"], true);
}

#[test]
fn bounded_readonly_transcript_reads_coexist_with_media_lock_and_preserve_progress() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = radio_cli::config::Config::load(None, Some(dir.path()), None).unwrap();
    cfg.prepare().unwrap();
    let _media_lock = radio_cli::process::MediaLock::acquire(&cfg.runtime_dir).unwrap();

    let vtt = b"WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nFirst cue\n\n00:00:10.000 --> 00:00:12.500\nSecond cue\n\n00:00:25.000 --> 00:00:28.000\nThird cue\n";
    let server = support::Server::new(move |req, stream| {
        if req.contains("/captions.vtt") {
            support::response(stream, 200, "text/vtt", vtt);
        } else {
            support::response(stream, 404, "text/plain", b"not found");
        }
    });

    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let preview = radio_cli::podcast::Preview {
        feed: radio_cli::podcast::Feed {
            url: format!("{}/feed.xml", server.url),
            title: "Research Show".into(),
            ..Default::default()
        },
        episodes: vec![
            radio_cli::podcast::Episode {
                title: "With Feed Captions".into(),
                url: format!("{}/ep1.mp3", server.url),
                duration_ms: Some(60_000),
                position_ms: 42_000,
                completed: false,
                transcripts: vec![radio_cli::podcast::Transcript {
                    url: format!("{}/captions.vtt", server.url),
                    mime: "text/vtt".into(),
                    language: Some("en".into()),
                }],
                ..Default::default()
            },
            radio_cli::podcast::Episode {
                title: "No Captions".into(),
                url: format!("{}/ep2.mp3", server.url),
                duration_ms: Some(30_000),
                position_ms: 7_000,
                completed: true,
                ..Default::default()
            },
        ],
    };
    let feed = store
        .podcast_subscribe(&preview, &preview.feed.url)
        .unwrap();
    let episodes = store.podcast_episodes(&feed.id).unwrap();
    let ep_with = episodes
        .iter()
        .find(|e| e.title == "With Feed Captions")
        .unwrap();
    let ep_without = episodes.iter().find(|e| e.title == "No Captions").unwrap();

    // Verify initial user progress stays untouched across transcript reads.
    let before = store.podcast_episode(&ep_with.id).unwrap();

    // Bounded pagination + time window on feed captions.
    let out = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_with.id,
            "--from",
            "00:05",
            "--to",
            "00:30",
            "--limit",
            "1",
            "--offset",
            "0",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["ok"], true);
    assert_eq!(j["data"]["kind"], "episode");
    assert_eq!(j["data"]["source"], "feed");
    assert_eq!(j["data"]["language"], "en");
    assert_eq!(j["data"]["coverage"], "complete");
    assert_eq!(j["data"]["status"], "ok");
    assert_eq!(j["data"]["total"], 2);
    assert_eq!(j["data"]["has_more"], true);
    assert_eq!(j["data"]["items"][0]["text"], "Second cue");

    // Feed caption gap does NOT falsely claim silence (status stays "ok", not "no_speech").
    let gap = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_with.id,
            "--from",
            "00:04",
            "--to",
            "00:09",
        ])
        .output()
        .unwrap();
    assert!(gap.status.success());
    let gap_j: serde_json::Value = serde_json::from_slice(&gap.stdout).unwrap();
    assert_eq!(gap_j["data"]["status"], "ok");
    assert_eq!(gap_j["data"]["items"], serde_json::json!([]));

    // Plain text, SRT, and VTT formats.
    let srt = radio(dir.path())
        .args([
            "podcast",
            "transcript",
            &ep_with.id,
            "--format",
            "srt",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(srt.status.success());
    assert!(String::from_utf8_lossy(&srt.stdout).contains("00:00:01,000 --> 00:00:03,000"));

    // Legacy podcast subtitles count contract remains intact.
    let count = radio(dir.path())
        .args(["--json-v2", "podcast", "subtitles", &ep_with.id])
        .output()
        .unwrap();
    assert!(count.status.success());
    let count_j: serde_json::Value = serde_json::from_slice(&count.stdout).unwrap();
    assert_eq!(count_j["data"]["segments"], 3);

    // Episode without captions reports coverage=none, status=missing without audio download/ASR.
    let missing = radio(dir.path())
        .args(["--json-v2", "podcast", "transcript", &ep_without.id])
        .output()
        .unwrap();
    assert!(missing.status.success());
    let miss_j: serde_json::Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(miss_j["data"]["coverage"], "none");
    assert_eq!(miss_j["data"]["status"], "missing");
    assert!(miss_j["data"]["source"].is_null());

    // User playback progress must be completely untouched.
    let after = store.podcast_episode(&ep_with.id).unwrap();
    assert_eq!(after.position_ms, before.position_ms);
    assert_eq!(after.completed, before.completed);

    // Invalid time range returns exit code 2 (invalid_time_range).
    let bad = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_with.id,
            "--from",
            "00:20",
            "--to",
            "00:10",
        ])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    let bad_j: serde_json::Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert_eq!(bad_j["error"]["code"], "invalid_time_range");

    // Recordings transcript pure read returns missing when uncached and recording_not_found for unknown ID.
    let rec: radio_cli::model::Recording = serde_json::from_value(serde_json::json!({
        "id": "rec-ro",
        "stationuuid": "st-1",
        "station_name": "News",
        "source_url_resolved": "https://example.test/live",
        "started_at": "2026-12-18T09:00:00+00:00",
        "stopped_at": "2026-12-18T10:00:00+00:00",
        "media_duration_ms": 60000,
        "codec": "mp3",
        "container": "mp3",
        "path": dir.path().join("news.mp3"),
        "size_bytes": 1234,
        "status": "complete",
        "error": null
    }))
    .unwrap();
    store.save_recording(&rec).unwrap();
    let rec_miss = radio(dir.path())
        .args(["--json-v2", "recordings", "transcript", "rec-ro"])
        .output()
        .unwrap();
    assert!(rec_miss.status.success());
    let rec_j: serde_json::Value = serde_json::from_slice(&rec_miss.stdout).unwrap();
    assert_eq!(rec_j["data"]["kind"], "recording");
    assert_eq!(rec_j["data"]["coverage"], "none");
    assert_eq!(rec_j["data"]["status"], "missing");

    let rec_404 = radio(dir.path())
        .args(["--json-v2", "recordings", "transcript", "absent"])
        .output()
        .unwrap();
    assert_eq!(rec_404.status.code(), Some(1));
    let rec_404_j: serde_json::Value = serde_json::from_slice(&rec_404.stdout).unwrap();
    assert_eq!(rec_404_j["error"]["code"], "recording_not_found");
}

#[test]
fn decoupled_offline_asr_guards_concurrency_remote_seeking_and_recording_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = radio_cli::config::Config::load(None, Some(dir.path()), None).unwrap();
    cfg.prepare().unwrap();
    // Hold playback MediaLock (TUI open) — offline ASR must NOT fail with media_busy.
    let _media_lock = radio_cli::process::MediaLock::acquire(&cfg.runtime_dir).unwrap();

    let server = support::Server::new(|req, stream| {
        if req.contains("/seekable.mp3") {
            let _ = stream.write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/100\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
            );
        } else {
            support::response(stream, 200, "audio/mpeg", b"no-range-full-audio");
        }
    });

    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let preview = radio_cli::podcast::Preview {
        feed: radio_cli::podcast::Feed {
            url: format!("{}/rss.xml", server.url),
            title: "ASR Show".into(),
            ..Default::default()
        },
        episodes: vec![
            radio_cli::podcast::Episode {
                title: "No Range Episode".into(),
                url: format!("{}/no-range.mp3", server.url),
                duration_ms: Some(120_000),
                ..Default::default()
            },
            radio_cli::podcast::Episode {
                title: "Seekable Episode".into(),
                url: format!("{}/seekable.mp3", server.url),
                duration_ms: Some(120_000),
                ..Default::default()
            },
        ],
    };
    let feed = store
        .podcast_subscribe(&preview, &preview.feed.url)
        .unwrap();
    let eps = store.podcast_episodes(&feed.id).unwrap();
    let ep_no_range = eps.iter().find(|e| e.title == "No Range Episode").unwrap();
    let ep_seekable = eps.iter().find(|e| e.title == "Seekable Episode").unwrap();

    // Non-seekable remote URL fails explicitly with remote_seek_unsupported instead of downloading whole file.
    let no_range = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_no_range.id,
            "--from",
            "00:15",
            "--to",
            "00:30",
            "--transcribe",
        ])
        .output()
        .unwrap();
    assert_eq!(no_range.status.code(), Some(1));
    let no_range_j: serde_json::Value = serde_json::from_slice(&no_range.stdout).unwrap();
    assert_eq!(no_range_j["error"]["code"], "remote_seek_unsupported");

    // Hold ASR InferenceLock -> both podcast & recording offline ASR return subtitle_busy (never media_busy).
    let inference_lock = radio_cli::speech::acquire_inference(&cfg).unwrap();
    let busy_pod = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_seekable.id,
            "--from",
            "00:00",
            "--to",
            "00:15",
            "--transcribe",
        ])
        .output()
        .unwrap();
    assert_eq!(busy_pod.status.code(), Some(1));
    let busy_pod_j: serde_json::Value = serde_json::from_slice(&busy_pod.stdout).unwrap();
    assert_eq!(busy_pod_j["error"]["code"], "subtitle_busy");

    // Imported captions are never overwritten even when --transcribe is requested while ASR is busy.
    let vtt_path = dir.path().join("imported.vtt");
    fs::write(
        &vtt_path,
        "WEBVTT\n\n00:00:02.000 --> 00:00:04.000\nManual import\n",
    )
    .unwrap();
    let imp = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "subtitles",
            &ep_no_range.id,
            "--file",
            vtt_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(imp.status.success());
    let preserved = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_no_range.id,
            "--from",
            "00:00",
            "--to",
            "00:15",
            "--transcribe",
        ])
        .output()
        .unwrap();
    assert!(preserved.status.success());
    let preserved_j: serde_json::Value = serde_json::from_slice(&preserved.stdout).unwrap();
    assert_eq!(preserved_j["data"]["source"], "import");
    assert_eq!(preserved_j["data"]["items"][0]["text"], "Manual import");

    // Prepare valid, active, recovery_pending, and failed recordings to verify lifecycle guards.
    let sample_mp3 = dir.path().join("valid.mp3");
    fs::write(&sample_mp3, support::fixture("libmp3lame", "mp3")).unwrap();
    let mp3_size = fs::metadata(&sample_mp3).unwrap().len();
    let save_rec = |id: &str, status: &str, path: &std::path::Path, size: u64, pending: bool| {
        let rec: radio_cli::model::Recording = serde_json::from_value(serde_json::json!({
            "id": id,
            "stationuuid": "st-1",
            "station_name": "Radio",
            "source_url_resolved": "https://example.test/live",
            "started_at": "2026-12-18T09:00:00+00:00",
            "stopped_at": "2026-12-18T09:05:00+00:00",
            "media_duration_ms": 1000,
            "codec": "mp3",
            "container": "mp3",
            "path": path,
            "size_bytes": size,
            "status": status,
            "error": null,
            "recovery_pending": pending
        }))
        .unwrap();
        store.save_recording(&rec).unwrap();
    };
    save_rec("rec-complete", "complete", &sample_mp3, mp3_size, false);
    save_rec("rec-active", "recording", &sample_mp3, mp3_size, false);
    save_rec("rec-pending", "interrupted", &sample_mp3, mp3_size, true);
    save_rec("rec-failed", "failed", &sample_mp3, mp3_size, false);

    // Valid stopped recording sees subtitle_busy when inference lock is held (and never media_busy),
    // including for windowed --from/--to --transcribe requests.
    let busy_rec = radio(dir.path())
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            "rec-complete",
            "--from",
            "00:00",
            "--to",
            "00:15",
            "--transcribe",
        ])
        .output()
        .unwrap();
    assert_eq!(busy_rec.status.code(), Some(1));
    let busy_rec_j: serde_json::Value = serde_json::from_slice(&busy_rec.stdout).unwrap();
    assert_eq!(busy_rec_j["error"]["code"], "subtitle_busy");
    drop(inference_lock);

    // Pre-seeded partial recording transcript cache supports lock-free read-only queries
    // and skips InferenceLock when --transcribe targets an already-covered range.
    let partial_key = format!(
        "{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(b"rec-complete")
    );
    let partial_dir = dir.path().join("recordings/transcripts");
    fs::create_dir_all(&partial_dir).unwrap();
    let partial_file = partial_dir.join(format!("{partial_key}.partial.json"));
    let source_key = format!(
        "{}:{}:{}:v3",
        cfg.settings.subtitles.model,
        cfg.settings.subtitles.language,
        cfg.settings.subtitles.max_segment_secs
    );
    fs::write(
        &partial_file,
        format!(
            "{}\n",
            serde_json::json!({
                "version": 2,
                "path": sample_mp3,
                "size_bytes": mp3_size,
                "source": source_key,
                "windows": [0],
                "end_ms": null,
                "segments": [{"epoch": 0, "start_ms": 100, "end_ms": 900, "text": "Partial window 0"}]
            })
        ),
    )
    .unwrap();
    let _busy_inf2 = radio_cli::speech::acquire_inference(&cfg).unwrap();
    let cached_hit = radio(dir.path())
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            "rec-complete",
            "--from",
            "00:00",
            "--to",
            "00:15",
            "--transcribe",
        ])
        .output()
        .unwrap();
    assert!(cached_hit.status.success());
    let hit_j: serde_json::Value = serde_json::from_slice(&cached_hit.stdout).unwrap();
    assert_eq!(hit_j["data"]["coverage"], "partial");
    assert_eq!(hit_j["data"]["status"], "ok");
    assert_eq!(hit_j["data"]["items"][0]["text"], "Partial window 0");
    // Uncovered window 1 still fails fast with subtitle_busy while InferenceLock is held.
    let miss_busy = radio(dir.path())
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            "rec-complete",
            "--from",
            "00:15",
            "--to",
            "00:30",
            "--transcribe",
        ])
        .output()
        .unwrap();
    assert_eq!(miss_busy.status.code(), Some(1));
    let miss_j: serde_json::Value = serde_json::from_slice(&miss_busy.stdout).unwrap();
    assert_eq!(miss_j["error"]["code"], "subtitle_busy");
    drop(_busy_inf2);
    let _ = fs::remove_file(&partial_file);

    // Active and recovery_pending recordings are rejected with recording_in_use.
    for id in ["rec-active", "rec-pending"] {
        let out = radio(dir.path())
            .args(["--json-v2", "recordings", "transcript", id, "--transcribe"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["error"]["code"], "recording_in_use", "{id}");
    }

    // Active lock on even a "complete" row rejects transcription with recording_in_use.
    let rec_lock =
        radio_cli::recorder::RecordingLock::acquire(&cfg.runtime_dir, "rec-complete").unwrap();
    let locked_rec = radio(dir.path())
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            "rec-complete",
            "--transcribe",
        ])
        .output()
        .unwrap();
    assert_eq!(locked_rec.status.code(), Some(1));
    let locked_j: serde_json::Value = serde_json::from_slice(&locked_rec.stdout).unwrap();
    assert_eq!(locked_j["error"]["code"], "recording_in_use");
    drop(rec_lock);

    // Failed recording is rejected with recording_not_transcribable.
    let failed_rec = radio(dir.path())
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            "rec-failed",
            "--transcribe",
        ])
        .output()
        .unwrap();
    assert_eq!(failed_rec.status.code(), Some(1));
    let failed_j: serde_json::Value = serde_json::from_slice(&failed_rec.stdout).unwrap();
    assert_eq!(failed_j["error"]["code"], "recording_not_transcribable");

    // First-time past-EOF --transcribe on real 32s MP3, Ogg Vorbis, Opus, and ADTS AAC recordings
    // (both far past-EOF [60,75) and intra-window past-EOF [33,38)) confirms EOF ->
    // status=uncovered, coverage=none, zero fake partial cache, and no subtitle_runtime error.
    for (id, file, codec, fmt, rec_codec, container) in [
        (
            "rec-eof-cli-mp3",
            "eof32.mp3",
            "libmp3lame",
            None,
            "mp3",
            "mp3",
        ),
        (
            "rec-eof-cli-ogg",
            "eof32.ogg",
            "libvorbis",
            None,
            "vorbis",
            "ogg",
        ),
        (
            "rec-eof-cli-opus",
            "eof32.opus",
            "libopus",
            None,
            "opus",
            "opus",
        ),
        (
            "rec-eof-cli-aac",
            "eof32.aac",
            "aac",
            Some("adts"),
            "aac",
            "aac",
        ),
    ] {
        let clip = dir.path().join(file);
        if !(codec == "libvorbis" && fmt.is_none() && support::copy_vorbis_32s_fixture(&clip)) {
            let mut ff = std::process::Command::new("ffmpeg");
            ff.args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=16000",
                "-t",
                "32",
                "-c:a",
                codec,
            ]);
            if let Some(f) = fmt {
                ff.args(["-f", f]);
            }
            let status = ff.arg(&clip).status().unwrap();
            assert!(status.success(), "ffmpeg {codec}");
        }
        let clip_size = fs::metadata(&clip).unwrap().len();
        let rec: radio_cli::model::Recording = serde_json::from_value(serde_json::json!({
            "id": id,
            "stationuuid": "st-1",
            "station_name": "Radio",
            "source_url_resolved": "https://example.test/live",
            "started_at": "2026-12-18T09:00:00+00:00",
            "stopped_at": "2026-12-18T09:05:00+00:00",
            "media_duration_ms": 32000,
            "codec": rec_codec,
            "container": container,
            "path": clip,
            "size_bytes": clip_size,
            "status": "complete",
            "error": null,
            "recovery_pending": false
        }))
        .unwrap();
        store.save_recording(&rec).unwrap();

        for (from, to) in [("60", "75"), ("33", "38")] {
            let out = radio(dir.path())
                .args([
                    "--json-v2",
                    "recordings",
                    "transcript",
                    id,
                    "--from",
                    from,
                    "--to",
                    to,
                    "--transcribe",
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{id} [{from},{to}) failed: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(j["ok"], true, "{id} [{from},{to})");
            assert_eq!(j["data"]["coverage"], "none", "{id} [{from},{to})");
            assert_eq!(j["data"]["status"], "uncovered", "{id} [{from},{to})");
            assert_eq!(
                j["data"]["covered_ranges_ms"],
                serde_json::json!([]),
                "{id} [{from},{to})"
            );
            assert_eq!(
                j["data"]["items"],
                serde_json::json!([]),
                "{id} [{from},{to})"
            );
            let key = format!(
                "{:x}",
                <sha2::Sha256 as sha2::Digest>::digest(id.as_bytes())
            );
            assert!(
                !dir.path()
                    .join("recordings/transcripts")
                    .join(format!("{key}.partial.json"))
                    .exists(),
                "{id} [{from},{to}) must not create a fake partial cache"
            );
        }
    }
}

#[test]
fn until_stops_slow_buffering_stream_at_wall_clock_deadline_as_complete() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("slow.toml");
    // Large playback_timeout_secs ensures wall-clock --until does NOT rely on
    // duration + playback_timeout_secs stall timeout.
    fs::write(&cfg_path, "playback_timeout_secs = 20\n").unwrap();

    let chunk = support::fixture("libmp3lame", "mp3");
    let slow_server = support::Server::new(move |req, stream| {
        if req.contains("/probe-fast") {
            support::response(stream, 200, "audio/mpeg", &chunk);
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nConnection: close\r\n\r\n");
        // Send an initial valid MP3 burst, then stall/trickle slowly across the --until wall clock.
        let _ = stream.write_all(&chunk);
        let _ = stream.flush();
        for _ in 0..8 {
            thread::sleep(Duration::from_millis(600));
            if stream.write_all(&chunk).is_err() {
                break;
            }
            let _ = stream.flush();
        }
    });

    let add = radio_with(dir.path(), &cfg_path)
        .args([
            "--json",
            "station",
            "add",
            "SlowStream",
            &format!("{}/slow", slow_server.url),
        ])
        .output()
        .unwrap();
    assert!(add.status.success());
    let station: Station = serde_json::from_slice(&add.stdout).unwrap();

    let until = (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(2)).to_string();
    let started = Instant::now();
    let out = radio_with(dir.path(), &cfg_path)
        .args([
            "--json-v2",
            "record",
            &station.stationuuid,
            "--until",
            &until,
        ])
        .output()
        .unwrap();
    let elapsed = started.elapsed();

    assert!(
        out.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "slow stream should stop near wall-clock --until, took {elapsed:?}"
    );
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["ok"], true);
    assert_eq!(j["data"][0]["status"], "complete");
    assert!(j["data"][0]["requested_until"].is_string());
    assert!(j["data"][0]["requested_duration_ms"].is_null());
}

fn write_mock_translate_worker(dir: &std::path::Path) -> std::path::PathBuf {
    let script = dir.join("mock-translate-worker.sh");
    fs::write(
        &script,
        r#"#!/bin/sh
if [ "$1" = "--probe" ]; then
  printf '{"ok":true,"version":"1","backend":"mock","simd_compiled":false,"vocab_mode":"full"}\n'
  exit 0
fi
exec python3 -u -c '
import json, sys
loaded_pack = None
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    op = req.get("op")
    if op == "probe":
        print(json.dumps({"ok": True, "version": "1", "backend": "mock", "simd_compiled": False, "vocab_mode": "full"}), flush=True)
    elif op == "load":
        loaded_pack = req.get("pack_id")
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded_pack}), flush=True)
    elif op == "translate":
        out = [{"key": it["key"], "text": "译:" + it["text"]} for it in req.get("items", [])]
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded_pack, "req_id": req.get("req_id"), "items": out}), flush=True)
    elif op == "unload":
        loaded_pack = None
        print(json.dumps({"ok": True, "version": "1"}), flush=True)
    elif op == "shutdown":
        print(json.dumps({"ok": True, "version": "1"}), flush=True)
        break
    else:
        print(json.dumps({"ok": False, "error": f"unknown op {op}"}), flush=True)
'
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

fn seed_sparse_translation_pack(data_dir: &std::path::Path, pack: &str) {
    let spec = radio_cli::translate::models::lookup_spec_str(pack).unwrap();
    let pack_dir = data_dir.join("translation/models").join(&spec.id);
    fs::create_dir_all(&pack_dir).unwrap();
    for f in &spec.files {
        let p = pack_dir.join(&f.path);
        let file = fs::File::create(&p).unwrap();
        file.set_len(f.size).unwrap();
    }
}

#[test]
fn subtitles_translate_management_doctor_and_hidden_worker() {
    let dir = tempfile::tempdir().unwrap();

    // Built-in hidden current_exe() worker must probe cleanly without creating translation/.
    let doc_out = radio(dir.path())
        .args(["--json-v2", "subtitles", "translate", "doctor"])
        .output()
        .unwrap();
    assert!(
        doc_out.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&doc_out.stderr),
        String::from_utf8_lossy(&doc_out.stdout)
    );
    let doc: serde_json::Value = serde_json::from_slice(&doc_out.stdout).unwrap();
    assert_eq!(doc["ok"], true);
    let doc_obj = doc["data"].as_object().unwrap();
    let doc_keys: std::collections::BTreeSet<&str> = doc_obj.keys().map(String::as_str).collect();
    assert_eq!(
        doc_keys,
        std::collections::BTreeSet::from([
            "backend",
            "models",
            "ready",
            "simd_compiled",
            "vocab_mode",
            "worker_ok",
        ])
    );
    assert_eq!(doc_obj["ready"], false);
    assert_eq!(doc_obj["worker_ok"], true);
    assert_eq!(doc_obj["backend"], "scalar");
    assert_eq!(doc_obj["simd_compiled"], false);
    assert_eq!(doc_obj["vocab_mode"], "full");
    let models_map = doc_obj["models"].as_object().unwrap();
    assert_eq!(models_map.len(), 2);
    assert_eq!(models_map["en-zh"], false);
    assert_eq!(models_map["zh-en"], false);
    assert!(!dir.path().join("translation").exists());

    // Listing models is pure-read and exposes exact documented schema for en-zh and zh-en.
    let list_out = radio(dir.path())
        .args(["--json-v2", "subtitles", "translate", "models", "list"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list: serde_json::Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let packs = list["data"].as_array().unwrap();
    assert_eq!(packs.len(), 2);
    let expected_list_keys = std::collections::BTreeSet::from([
        "architecture",
        "download_bytes",
        "id",
        "installed_bytes",
        "license",
        "license_url",
        "present",
        "provenance",
        "source_language",
        "target_language",
        "version",
        "vocab_mode",
    ]);
    for (idx, (id, src, trg)) in [("en-zh", "en", "zh-Hans"), ("zh-en", "zh-Hans", "en")]
        .into_iter()
        .enumerate()
    {
        let obj = packs[idx].as_object().unwrap();
        let keys: std::collections::BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(keys, expected_list_keys);
        assert_eq!(obj["id"], id);
        assert_eq!(obj["source_language"], src);
        assert_eq!(obj["target_language"], trg);
        assert_eq!(obj["vocab_mode"], "full");
        assert!(obj["version"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(obj["architecture"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(obj["download_bytes"].as_u64().is_some_and(|n| n > 0));
        assert!(obj["installed_bytes"].as_u64().is_some_and(|n| n > 0));
        assert!(obj["license"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(
            obj["license_url"]
                .as_str()
                .is_some_and(|s| s.starts_with("http"))
        );
        assert!(obj["provenance"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(obj["present"], false);
    }
    assert!(!dir.path().join("translation").exists());

    // Remove contract returns exact {id, removed}.
    let rm_absent = radio(dir.path())
        .args([
            "--json-v2",
            "subtitles",
            "translate",
            "models",
            "remove",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(rm_absent.status.success());
    let rm_j: serde_json::Value = serde_json::from_slice(&rm_absent.stdout).unwrap();
    let rm_obj = rm_j["data"].as_object().unwrap();
    assert_eq!(
        rm_obj
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(["id", "removed"])
    );
    assert_eq!(rm_obj["id"], "en-zh");
    assert_eq!(rm_obj["removed"], false);

    // Seed sparse pack and confirm doctor reports ready=true & remove reports removed=true.
    seed_sparse_translation_pack(dir.path(), "en-zh");
    let doc_ready = radio(dir.path())
        .args(["--json-v2", "subtitles", "translate", "doctor"])
        .output()
        .unwrap();
    assert!(doc_ready.status.success());
    let doc_ready_j: serde_json::Value = serde_json::from_slice(&doc_ready.stdout).unwrap();
    assert_eq!(doc_ready_j["data"]["ready"], true);
    assert_eq!(doc_ready_j["data"]["models"]["en-zh"], true);
    assert_eq!(doc_ready_j["data"]["models"]["zh-en"], false);
    let rm_present = radio(dir.path())
        .args([
            "--json-v2",
            "subtitles",
            "translate",
            "models",
            "remove",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(rm_present.status.success());
    let rm_present_j: serde_json::Value = serde_json::from_slice(&rm_present.stdout).unwrap();
    assert_eq!(rm_present_j["data"]["id"], "en-zh");
    assert_eq!(rm_present_j["data"]["removed"], true);

    // Error codes for verify missing & remove invalid pack.
    for (args, code) in [
        (
            vec!["subtitles", "translate", "models", "verify", "en-zh"],
            "translate_integrity",
        ),
        (
            vec!["subtitles", "translate", "models", "remove", "../outside"],
            "translate_model",
        ),
    ] {
        let out = radio(dir.path())
            .arg("--json-v2")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["ok"], false);
        assert_eq!(j["error"]["code"], code);
    }

    // Hidden internal worker flag must never leak into --help output.
    for args in [vec!["--help"], vec!["subtitles", "--help"]] {
        let out = radio(dir.path()).args(args).output().unwrap();
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            !text.contains("__radio-internal-translate-worker"),
            "hidden flag leaked in help: {text}"
        );
    }
}

#[test]
fn podcast_and_recording_transcript_bilingual_page_only_cache_locks_and_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let worker = write_mock_translate_worker(dir.path());

    // Serve a minimal RSS feed with one episode so podcast subscribe + import work offline.
    let feed = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Bilingual Test Show</title>
<item>
  <title>Episode One</title>
  <guid>ep-bilingual-1</guid>
  <enclosure url="http://127.0.0.1/ep1.mp3" length="1234" type="audio/mpeg"/>
</item>
</channel></rss>"#;
    let server = support::Server::new(move |_req, stream| {
        support::response(stream, 200, "application/rss+xml", feed.as_bytes());
    });

    let sub = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "add",
            &format!("{}/feed.xml", server.url),
        ])
        .output()
        .unwrap();
    assert!(
        sub.status.success(),
        "{}",
        String::from_utf8_lossy(&sub.stderr)
    );
    let sub_json: serde_json::Value = serde_json::from_slice(&sub.stdout).unwrap();
    let feed_id = sub_json["data"]["id"].as_str().unwrap().to_owned();
    let eps = radio(dir.path())
        .args(["--json-v2", "podcast", "episodes", &feed_id])
        .output()
        .unwrap();
    assert!(
        eps.status.success(),
        "{}",
        String::from_utf8_lossy(&eps.stdout)
    );
    let eps_json: serde_json::Value = serde_json::from_slice(&eps.stdout).unwrap();
    let first_item = &eps_json["data"]["items"][0];
    let ep_id = first_item["id"]
        .as_str()
        .or_else(|| first_item["episode"]["id"].as_str())
        .unwrap()
        .to_owned();

    let vtt1 = dir.path().join("ep1.vtt");
    fs::write(
        &vtt1,
        "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nHello from the first English sentence.\n\n00:00:04.000 --> 00:00:06.000\nThis is the second English sentence.\n\n00:00:07.000 --> 00:00:09.000\nAnd here is the third English sentence.\n",
    )
    .unwrap();
    let imp = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "subtitles",
            &ep_id,
            "--file",
            vtt1.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        imp.status.success(),
        "{}",
        String::from_utf8_lossy(&imp.stderr)
    );

    // 1. Default query (--translation omitted) preserves exact legacy JSON schema.
    let legacy = radio(dir.path())
        .args(["--json-v2", "podcast", "transcript", &ep_id, "--limit", "1"])
        .output()
        .unwrap();
    assert!(legacy.status.success());
    let legacy_j: serde_json::Value = serde_json::from_slice(&legacy.stdout).unwrap();
    let legacy_data = legacy_j["data"].as_object().unwrap();
    assert!(!legacy_data.contains_key("translation_mode"));
    assert!(!legacy_data.contains_key("translation_pack"));
    assert!(!legacy_data.contains_key("translation_status"));
    assert!(
        !legacy_data["items"][0]
            .as_object()
            .unwrap()
            .contains_key("translation")
    );

    // 2. --translation off --translate returns usage_error (exit 2).
    let conflict = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_id,
            "--translation",
            "off",
            "--translate",
        ])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(2));
    let conflict_j: serde_json::Value = serde_json::from_slice(&conflict.stdout).unwrap();
    assert_eq!(conflict_j["error"]["code"], "usage_error");

    // 3. Read-only bilingual query without --translate and without model succeeds, falls back to original, and does not create DB.
    let ro = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_id,
            "--translation",
            "bilingual",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(ro.status.success());
    let ro_j: serde_json::Value = serde_json::from_slice(&ro.stdout).unwrap();
    assert_eq!(ro_j["data"]["translation_mode"], "bilingual");
    assert_eq!(ro_j["data"]["translation_pack"], "en-zh");
    assert_eq!(ro_j["data"]["translation_status"], "untranslated");
    assert!(!dir.path().join("translation/cache.sqlite3").exists());

    // 4. Bare --translate translates ONLY page 1 (limit=1), defaults to bilingual, and persists to SQLite.
    seed_sparse_translation_pack(dir.path(), "en-zh");
    let tr_p1 = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &worker)
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_id,
            "--limit",
            "1",
            "--translate",
        ])
        .output()
        .unwrap();
    assert!(
        tr_p1.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&tr_p1.stderr),
        String::from_utf8_lossy(&tr_p1.stdout)
    );
    let tr_p1_j: serde_json::Value = serde_json::from_slice(&tr_p1.stdout).unwrap();
    assert_eq!(tr_p1_j["data"]["translation_mode"], "bilingual");
    assert_eq!(tr_p1_j["data"]["translation_pack"], "en-zh");
    assert_eq!(tr_p1_j["data"]["translation_status"], "complete");
    assert_eq!(tr_p1_j["data"]["total"], 3);
    assert_eq!(tr_p1_j["data"]["has_more"], true);
    assert_eq!(
        tr_p1_j["data"]["items"][0]["translation"],
        "译:Hello from the first English sentence."
    );
    assert!(dir.path().join("translation/cache.sqlite3").exists());

    // Page 2 must NOT have been translated by the page-1 request.
    let p2_ro = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_id,
            "--offset",
            "1",
            "--limit",
            "1",
            "--translation",
            "bilingual",
        ])
        .output()
        .unwrap();
    assert!(p2_ro.status.success());
    let p2_j: serde_json::Value = serde_json::from_slice(&p2_ro.stdout).unwrap();
    assert_eq!(p2_j["data"]["translation_status"], "untranslated");
    assert!(p2_j["data"]["items"][0].get("translation").is_none());

    // 5. Cache hit for page 1 works even after removing the model files and holding the inference lock!
    fs::remove_dir_all(dir.path().join("translation/models")).unwrap();
    let cfg = radio_cli::config::Config::load(
        Some(std::path::Path::new("/dev/null")),
        Some(dir.path()),
        None,
    )
    .unwrap();
    let _held_inf = radio_cli::translate::models::acquire_inference(&cfg).unwrap();
    let hit_text = radio(dir.path())
        .args([
            "podcast",
            "transcript",
            &ep_id,
            "--limit",
            "1",
            "--translation",
            "bilingual",
            "--format",
            "srt",
        ])
        .output()
        .unwrap();
    assert!(
        hit_text.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&hit_text.stderr)
    );
    let srt = String::from_utf8_lossy(&hit_text.stdout);
    assert!(
        srt.contains(
            "Hello from the first English sentence.\n译:Hello from the first English sentence."
        ),
        "unexpected bilingual SRT:\n{srt}"
    );
    drop(_held_inf);

    // 6. Re-importing subtitles invalidates the episode's cached translations.
    let vtt2 = dir.path().join("ep1-new.vtt");
    fs::write(
        &vtt2,
        "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nHello from the first English sentence.\n",
    )
    .unwrap();
    let reimp = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "subtitles",
            &ep_id,
            "--file",
            vtt2.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(reimp.status.success());
    let after_reimp = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_id,
            "--translation",
            "bilingual",
        ])
        .output()
        .unwrap();
    assert!(after_reimp.status.success());
    let after_reimp_j: serde_json::Value = serde_json::from_slice(&after_reimp.stdout).unwrap();
    assert_eq!(after_reimp_j["data"]["translation_status"], "untranslated");

    // 7. Recording transcript: RecordingLock blocks --translate, normal --translate caches, and recordings remove invalidates cache.
    seed_sparse_translation_pack(dir.path(), "en-zh");
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let audio = dir.path().join("rec-bi.mp3");
    fs::write(&audio, b"fake-mp3-bytes").unwrap();
    let rec_id = "rec-bilingual-1";
    let rec = radio_cli::model::Recording {
        id: rec_id.into(),
        stationuuid: "st-bi".into(),
        station_name: "BiRadio".into(),
        track: None,
        source_url_resolved: "https://example.test/live".into(),
        started_at: "2026-12-25T00:00:00+00:00".into(),
        stopped_at: Some("2026-12-25T00:01:00+00:00".into()),
        media_duration_ms: Some(10_000),
        codec: "mp3".into(),
        container: "mp3".into(),
        path: audio.to_string_lossy().into(),
        size_bytes: 14,
        status: "complete".into(),
        requested_duration_ms: None,
        requested_until: None,
        final_path: None,
        reconnects: 0,
        recovery_pending: false,
        error: None,
    };
    store.save_recording(&rec).unwrap();
    let key = format!(
        "{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(rec_id.as_bytes())
    );
    let tr_dir = dir.path().join("recordings/transcripts");
    fs::create_dir_all(&tr_dir).unwrap();
    fs::write(
        tr_dir.join(format!("{key}.json")),
        serde_json::json!({
            "version": 1,
            "path": rec.path,
            "size_bytes": rec.size_bytes,
            "source": "sensevoice-small-int8:auto:8:v3",
            "segments": [
                {"epoch": 0, "start_ms": 1000, "end_ms": 3000, "text": "Good morning everyone today."}
            ]
        })
        .to_string(),
    )
    .unwrap();

    // Exclusive RecordingLock prevents --translate with recording_in_use.
    let excl = radio_cli::recorder::RecordingLock::try_acquire(&cfg.runtime_dir, rec_id)
        .unwrap()
        .unwrap();
    let locked = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &worker)
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            rec_id,
            "--translate",
        ])
        .output()
        .unwrap();
    assert_eq!(locked.status.code(), Some(1));
    let locked_j: serde_json::Value = serde_json::from_slice(&locked.stdout).unwrap();
    assert_eq!(locked_j["error"]["code"], "recording_in_use");
    drop(excl);

    // Unlocking allows --translate and caches the translated cue.
    let rec_tr = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &worker)
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            rec_id,
            "--translation",
            "translated",
            "--translate",
        ])
        .output()
        .unwrap();
    assert!(
        rec_tr.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&rec_tr.stderr),
        String::from_utf8_lossy(&rec_tr.stdout)
    );
    let rec_tr_j: serde_json::Value = serde_json::from_slice(&rec_tr.stdout).unwrap();
    assert_eq!(rec_tr_j["data"]["translation_mode"], "translated");
    assert_eq!(rec_tr_j["data"]["translation_status"], "complete");
    assert_eq!(
        rec_tr_j["data"]["items"][0]["translation"],
        "译:Good morning everyone today."
    );

    // Deleting the recording invalidates its cached translations in SQLite.
    let del = radio(dir.path())
        .args(["--json-v2", "recordings", "remove", rec_id])
        .output()
        .unwrap();
    assert!(del.status.success());
    let conn = rusqlite::Connection::open(dir.path().join("translation/cache.sqlite3")).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM translation_entries WHERE item_kind = 'recording'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 0,
        "recordings remove must purge recording translation rows"
    );
}

#[test]
fn recording_backfill_preserves_cached_translations_and_reimport_rejects_stale_translate() {
    let dir = tempfile::tempdir().unwrap();
    let worker = write_mock_translate_worker(dir.path());
    seed_sparse_translation_pack(dir.path(), "en-zh");

    // --- P2-1: Recording window backfill [0,15s) must NOT invalidate [15,30s) translations ---
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let audio = dir.path().join("rec-backfill.mp3");
    fs::write(&audio, b"stable-audio-bytes-for-backfill").unwrap();
    let rec_id = "rec-backfill-1";
    let rec = radio_cli::model::Recording {
        id: rec_id.into(),
        stationuuid: "st-bf".into(),
        station_name: "BackfillRadio".into(),
        track: None,
        source_url_resolved: "https://example.test/live".into(),
        started_at: "2026-12-25T00:00:00+00:00".into(),
        stopped_at: Some("2026-12-25T00:00:38+00:00".into()),
        media_duration_ms: Some(38_000),
        codec: "mp3".into(),
        container: "mp3".into(),
        path: audio.to_string_lossy().into(),
        size_bytes: 31,
        status: "complete".into(),
        requested_duration_ms: None,
        requested_until: None,
        final_path: None,
        reconnects: 0,
        recovery_pending: false,
        error: None,
    };
    store.save_recording(&rec).unwrap();

    let key = format!(
        "{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(rec_id.as_bytes())
    );
    let tr_dir = dir.path().join("recordings/transcripts");
    fs::create_dir_all(&tr_dir).unwrap();
    let partial_path = tr_dir.join(format!("{key}.partial.json"));
    // Step 1: Window 1 ([15, 30s)) is transcribed.
    fs::write(
        &partial_path,
        format!(
            "{}\n",
            serde_json::json!({
                "version": 2,
                "path": rec.path,
                "size_bytes": rec.size_bytes,
                "source": "sensevoice-small-int8:en:8:v3",
                "windows": [1],
                "end_ms": 38_000,
                "segments": [
                    {"epoch": 0, "start_ms": 16_000, "end_ms": 19_000, "text": "Second window English cue."}
                ]
            })
        ),
    )
    .unwrap();
    let tr1 = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &worker)
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            rec_id,
            "--from",
            "15",
            "--to",
            "30",
            "--translation",
            "bilingual",
            "--translation-direction",
            "en-zh",
            "--translate",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        tr1.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&tr1.stderr),
        String::from_utf8_lossy(&tr1.stdout)
    );
    let tr1_j: serde_json::Value = serde_json::from_slice(&tr1.stdout).unwrap();
    assert_eq!(tr1_j["data"]["translation_status"], "complete");

    // Step 2: Backfill window 0 ([0, 15s)) — prepending an earlier cue MUST keep [15,30s) complete!
    let mut partial_file = fs::OpenOptions::new()
        .append(true)
        .open(&partial_path)
        .unwrap();
    writeln!(
        partial_file,
        "{}",
        serde_json::json!([0, 38_000, [
            {"epoch": 0, "start_ms": 1_000, "end_ms": 4_000, "text": "Earlier prepended English cue."}
        ]])
    )
    .unwrap();
    drop(partial_file);

    let hit_after_backfill = radio(dir.path())
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            rec_id,
            "--from",
            "15",
            "--to",
            "30",
            "--translation",
            "bilingual",
            "--translation-direction",
            "en-zh",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(hit_after_backfill.status.success());
    let bf_j: serde_json::Value = serde_json::from_slice(&hit_after_backfill.stdout).unwrap();
    assert_eq!(
        bf_j["data"]["translation_status"], "complete",
        "backfilling earlier window must not invalidate unchanged 15-30s cue: {bf_j}"
    );
    assert_eq!(
        bf_j["data"]["items"][0]["translation"],
        "译:Second window English cue."
    );

    // Step 3: Promoting partial -> complete cache must ALSO preserve the cached 15-30s translation.
    fs::write(
        tr_dir.join(format!("{key}.json")),
        serde_json::json!({
            "version": 1,
            "path": rec.path,
            "size_bytes": rec.size_bytes,
            "source": "sensevoice-small-int8:en:8:v3",
            "language": "en",
            "end_ms": 38_000,
            "segments": [
                {"epoch": 0, "start_ms": 1_000, "end_ms": 4_000, "text": "Earlier prepended English cue."},
                {"epoch": 0, "start_ms": 16_000, "end_ms": 19_000, "text": "Second window English cue."}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let _ = fs::remove_file(&partial_path);
    let hit_after_promote = radio(dir.path())
        .args([
            "--json-v2",
            "recordings",
            "transcript",
            rec_id,
            "--from",
            "15",
            "--to",
            "30",
            "--translation",
            "bilingual",
            "--translation-direction",
            "en-zh",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(hit_after_promote.status.success());
    let prom_j: serde_json::Value = serde_json::from_slice(&hit_after_promote.stdout).unwrap();
    assert_eq!(prom_j["data"]["translation_status"], "complete");

    // --- P2-2: Concurrent --file re-import (same cue 1, changed cue 2) rejects stale --translate ---
    let feed = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Race Test Show</title>
<item>
  <title>Race Episode</title>
  <guid>ep-race-1</guid>
  <enclosure url="http://127.0.0.1/race.mp3" length="1234" type="audio/mpeg"/>
</item>
</channel></rss>"#;
    let server = support::Server::new(move |_req, stream| {
        support::response(stream, 200, "application/rss+xml", feed.as_bytes());
    });
    let sub = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "add",
            &format!("{}/feed.xml", server.url),
        ])
        .output()
        .unwrap();
    assert!(sub.status.success());
    let feed_id = serde_json::from_slice::<serde_json::Value>(&sub.stdout).unwrap()["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let eps = radio(dir.path())
        .args(["--json-v2", "podcast", "episodes", &feed_id])
        .output()
        .unwrap();
    let ep_id = serde_json::from_slice::<serde_json::Value>(&eps.stdout).unwrap()["data"]["items"]
        [0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let vtt_old = dir.path().join("old.vtt");
    fs::write(
        &vtt_old,
        "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nShared first English cue.\n\n00:00:04.000 --> 00:00:06.000\nOld second English cue.\n",
    )
    .unwrap();
    let vtt_new = dir.path().join("new.vtt");
    fs::write(
        &vtt_new,
        "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nShared first English cue.\n\n00:00:04.000 --> 00:00:06.000\nReplaced second English cue.\n",
    )
    .unwrap();
    let imp1 = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "subtitles",
            &ep_id,
            "--file",
            vtt_old.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(imp1.status.success());

    // Synchronized mock worker: signals when `translate` starts, waits for release file.
    let started_flag = dir.path().join("worker-started");
    let release_flag = dir.path().join("worker-release");
    let gated_worker = dir.path().join("gated-worker.sh");
    fs::write(
        &gated_worker,
        format!(
            r#"#!/bin/sh
exec python3 -u -c '
import json, os, sys, time
loaded_pack = None
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    op = req.get("op")
    if op == "load":
        loaded_pack = req.get("pack_id")
        print(json.dumps({{"ok": True, "version": "1", "pack_id": loaded_pack}}), flush=True)
    elif op == "translate":
        open({started:?}, "w").close()
        while not os.path.exists({release:?}):
            time.sleep(0.02)
        out = [{{"key": it["key"], "text": "译:" + it["text"]}} for it in req.get("items", [])]
        print(json.dumps({{"ok": True, "version": "1", "pack_id": loaded_pack, "req_id": req.get("req_id"), "items": out}}), flush=True)
    elif op == "shutdown":
        print(json.dumps({{"ok": True, "version": "1"}}), flush=True)
        break
'
"#,
            started = started_flag.to_str().unwrap(),
            release = release_flag.to_str().unwrap(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&gated_worker).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gated_worker, perms).unwrap();
    }

    let child = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &gated_worker)
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_id,
            "--translation",
            "bilingual",
            "--translate",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !started_flag.exists() {
        assert!(Instant::now() < deadline, "gated worker never started");
        thread::sleep(Duration::from_millis(20));
    }

    // Re-import while translation is in flight (same cue 1, changed cue 2).
    let imp2 = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "subtitles",
            &ep_id,
            "--file",
            vtt_new.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(imp2.status.success());

    // Release the stale translation worker; it MUST fail rather than returning exit 0 / complete!
    fs::write(&release_flag, b"go").unwrap();
    let stale_out = child.wait_with_output().unwrap();
    assert!(
        !stale_out.status.success(),
        "stale translate must fail on concurrent re-import, got stdout: {}",
        String::from_utf8_lossy(&stale_out.stdout)
    );
    let stale_j: serde_json::Value = serde_json::from_slice(&stale_out.stdout).unwrap();
    assert_eq!(stale_j["ok"], false);

    // Pure read on the new import must remain clean and untranslated (no stale leak).
    let fresh_ro = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_id,
            "--translation",
            "bilingual",
        ])
        .output()
        .unwrap();
    assert!(fresh_ro.status.success());
    let fresh_j: serde_json::Value = serde_json::from_slice(&fresh_ro.stdout).unwrap();
    assert_eq!(fresh_j["data"]["translation_status"], "untranslated");
    assert_eq!(
        fresh_j["data"]["items"][1]["text"],
        "Replaced second English cue."
    );
}

#[test]
fn podcast_translate_handles_partial_promotion_and_rejects_later_batch_drift() {
    let dir = tempfile::tempdir().unwrap();
    seed_sparse_translation_pack(dir.path(), "en-zh");

    let feed_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
<title>Promo Show</title>
<item><title>Ep Promo OK</title><guid>promo-ok</guid><enclosure url="http://127.0.0.1/promo-ok.mp3" length="1000" type="audio/mpeg"/></item>
<item><title>Ep Promo Drift</title><guid>promo-drift</guid><enclosure url="http://127.0.0.1/promo-drift.mp3" length="1000" type="audio/mpeg"/></item>
<item><title>Ep Promo Replace</title><guid>promo-replace</guid><enclosure url="http://127.0.0.1/promo-replace.mp3" length="1000" type="audio/mpeg"/></item>
<item><title>Ep Partial</title><guid>partial</guid><enclosure url="http://127.0.0.1/partial.mp3" length="1000" type="audio/mpeg"/></item>
</channel></rss>"#;
    let feed_server = support::Server::new(move |_req, stream| {
        support::response(stream, 200, "application/rss+xml", feed_xml.as_bytes());
    });
    let add = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "add",
            &format!("{}/feed.xml", feed_server.url),
        ])
        .output()
        .unwrap();
    assert!(add.status.success());
    let add_j: serde_json::Value = serde_json::from_slice(&add.stdout).unwrap();
    let feed_id = add_j["data"]["id"].as_str().unwrap().to_owned();
    let eps = radio(dir.path())
        .args(["--json-v2", "podcast", "episodes", &feed_id])
        .output()
        .unwrap();
    assert!(eps.status.success());
    let eps_j: serde_json::Value = serde_json::from_slice(&eps.stdout).unwrap();
    let items = eps_j["data"]["items"].as_array().unwrap();
    let find_ep = |title: &str| {
        items
            .iter()
            .find_map(|it| {
                let ep = it.get("episode").unwrap_or(it);
                (ep["title"] == title).then(|| ep["id"].as_str().unwrap().to_owned())
            })
            .unwrap()
    };
    let ep_ok = find_ep("Ep Promo OK");
    let ep_drift = find_ep("Ep Promo Drift");
    let ep_replace = find_ep("Ep Promo Replace");

    let tr_dir = dir.path().join("podcasts/transcripts");
    fs::create_dir_all(&tr_dir).unwrap();
    let make_segs = |changed_last: bool| -> Vec<serde_json::Value> {
        (0..6u64)
            .map(|i| {
                let text = if changed_last && i == 5 {
                    "Altered sixth English sentence in batch two.".to_owned()
                } else {
                    format!("English sentence number {} on the show.", i + 1)
                };
                serde_json::json!({
                    "epoch": 0,
                    "start_ms": i * 2_000 + 500,
                    "end_ms": i * 2_000 + 1_800,
                    "text": text,
                })
            })
            .collect()
    };

    let write_replacing_worker = |name: &str, ep_id: &str, next_json: &serde_json::Value| {
        let hash = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(ep_id.as_bytes())
        );
        let complete_path = tr_dir.join(format!("{hash}.json"));
        let partial_path = tr_dir.join(format!("{hash}.partial.json"));
        let next_path = tr_dir.join(format!("{hash}.next.json"));
        fs::write(&next_path, serde_json::to_vec(next_json).unwrap()).unwrap();
        let worker_path = dir.path().join(name);
        fs::write(
            &worker_path,
            format!(
                r#"#!/bin/sh
exec python3 -u -c '
import json, os, sys
loaded_pack = None
promoted = False
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    op = req.get("op")
    if op == "load":
        loaded_pack = req.get("pack_id")
        print(json.dumps({{"ok": True, "version": "1", "pack_id": loaded_pack}}), flush=True)
    elif op == "translate":
        if not promoted and os.path.exists({next_p:?}):
            if {partial}:
                os.replace({next_p:?}, {part_p:?})
            else:
                os.replace({next_p:?}, {comp_p:?})
                if os.path.exists({part_p:?}):
                    os.unlink({part_p:?})
            promoted = True
        out = [{{"key": it["key"], "text": "译:" + it["text"]}} for it in req.get("items", [])]
        print(json.dumps({{"ok": True, "version": "1", "pack_id": loaded_pack, "req_id": req.get("req_id"), "items": out}}), flush=True)
    elif op == "shutdown":
        print(json.dumps({{"ok": True, "version": "1"}}), flush=True)
        break
'
"#,
                partial = u8::from(next_json.get("windows").is_some()),
                next_p = next_path.to_str().unwrap(),
                comp_p = complete_path.to_str().unwrap(),
                part_p = partial_path.to_str().unwrap(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&worker_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&worker_path, perms).unwrap();
        }
        worker_path
    };

    let seed_partial = |ep_id: &str, url: &str, segs: &[serde_json::Value]| {
        let hash = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(ep_id.as_bytes())
        );
        let partial = serde_json::json!({
            "version": 2,
            "media": {"url": url, "bytes": 1000, "duration_ms": null},
            "source": "sensevoice-small-int8:en:8:v3",
            "windows": [0],
            "end_ms": null,
            "segments": segs,
        });
        fs::write(
            tr_dir.join(format!("{hash}.partial.json")),
            format!("{}\n", partial),
        )
        .unwrap();
    };

    // Case 1: 6 cues (2 batches), clean same-source promotion during batch 1 -> succeeds on 1st try!
    let segs_ok = make_segs(false);
    seed_partial(&ep_ok, "http://127.0.0.1/promo-ok.mp3", &segs_ok);
    let comp_ok = serde_json::json!({
        "version": 1,
        "media": {"url": "http://127.0.0.1/promo-ok.mp3", "bytes": 1000, "duration_ms": null},
        "source": "local-asr",
        "language": "en",
        "end_ms": 16000,
        "segments": segs_ok,
    });
    let w_ok = write_replacing_worker("worker-promo-ok.sh", &ep_ok, &comp_ok);
    let r_ok = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &w_ok)
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_ok,
            "--translation",
            "bilingual",
            "--translate",
            "--translation-direction",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(
        r_ok.status.success(),
        "clean partial->complete promotion must succeed on first attempt: stdout={} stderr={}",
        String::from_utf8_lossy(&r_ok.stdout),
        String::from_utf8_lossy(&r_ok.stderr)
    );
    let r_ok_j: serde_json::Value = serde_json::from_slice(&r_ok.stdout).unwrap();
    assert_eq!(r_ok_j["data"]["translation_status"], "complete");
    assert_eq!(r_ok_j["data"]["items"].as_array().unwrap().len(), 6);
    assert_eq!(
        r_ok_j["data"]["items"][5]["translation"],
        "译:English sentence number 6 on the show."
    );
    // Pure read on promoted complete transcript hits all 6 cached translations.
    let ro_ok = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_ok,
            "--translation",
            "bilingual",
            "--translation-direction",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(ro_ok.status.success());
    let ro_ok_j: serde_json::Value = serde_json::from_slice(&ro_ok.stdout).unwrap();
    assert_eq!(ro_ok_j["data"]["coverage"], "complete");
    assert_eq!(ro_ok_j["data"]["translation_status"], "complete");

    // Case 2: 6 cues (2 batches), promotion during batch 1 keeps batch 1 (cues 1-4) identical
    // but alters cue 6 (batch 2) -> MUST reject rather than fast-pathing batch 2!
    let segs_orig = make_segs(false);
    let segs_drift = make_segs(true);
    seed_partial(&ep_drift, "http://127.0.0.1/promo-drift.mp3", &segs_orig);
    let comp_drift = serde_json::json!({
        "version": 1,
        "media": {"url": "http://127.0.0.1/promo-drift.mp3", "bytes": 1000, "duration_ms": null},
        "source": "local-asr",
        "language": "en",
        "end_ms": 16000,
        "segments": segs_drift,
    });
    let w_drift = write_replacing_worker("worker-promo-drift.sh", &ep_drift, &comp_drift);
    let r_drift = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &w_drift)
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_drift,
            "--translation",
            "bilingual",
            "--translate",
            "--translation-direction",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(
        !r_drift.status.success(),
        "promotion with altered batch-2 cue must be rejected, got: {}",
        String::from_utf8_lossy(&r_drift.stdout)
    );
    let r_drift_j: serde_json::Value = serde_json::from_slice(&r_drift.stdout).unwrap();
    assert_eq!(r_drift_j["ok"], false);
    assert_eq!(r_drift_j["error"]["code"], "podcast_failed");

    // Case 3: Concurrent replacement with a different source ("import") MUST still be rejected!
    seed_partial(
        &ep_replace,
        "http://127.0.0.1/promo-replace.mp3",
        &segs_orig,
    );
    let comp_replace = serde_json::json!({
        "version": 1,
        "media": {"url": "http://127.0.0.1/promo-replace.mp3", "bytes": 1000, "duration_ms": null},
        "source": "import",
        "language": null,
        "end_ms": 16000,
        "segments": segs_orig,
    });
    let w_replace = write_replacing_worker("worker-promo-replace.sh", &ep_replace, &comp_replace);
    let r_replace = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &w_replace)
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_replace,
            "--translation",
            "bilingual",
            "--translate",
            "--translation-direction",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(!r_replace.status.success());
    let r_replace_j: serde_json::Value = serde_json::from_slice(&r_replace.stdout).unwrap();
    assert_eq!(r_replace_j["ok"], false);
    assert_eq!(r_replace_j["error"]["code"], "podcast_failed");

    // A partial may be compacted or restarted without ever creating a complete file.
    let ep = find_ep("Ep Partial");
    let url = "http://127.0.0.1/partial.mp3";
    for (language, drift, allowed) in [
        ("zh", false, false),
        ("en", true, false),
        ("en", false, true),
    ] {
        seed_partial(&ep, url, &segs_orig);
        let next = serde_json::json!({
            "version": 2, "windows": [0, 1],
            "media": {"url": url, "bytes": 1000, "duration_ms": null},
            "source": format!("sensevoice-small-int8:{language}:8:v3"),
            "end_ms": null, "segments": make_segs(drift),
        });
        let worker = write_replacing_worker("worker-partial.sh", &ep, &next);
        let result = radio(dir.path())
            .env("RADIO_TRANSLATE_WORKER", worker)
            .args(["--lang", if drift { "zh-CN" } else { "en" }])
            .args([
                "--json-v2",
                "podcast",
                "transcript",
                &ep,
                "--translate",
                "--translation-direction",
                "en-zh",
            ])
            .output()
            .unwrap();
        let as_json: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(result.status.success(), allowed, "{as_json}");
        if allowed {
            assert_eq!(as_json["data"]["translation_status"], "complete");
        } else {
            assert_eq!(as_json["error"]["code"], "podcast_failed");
            let detail = as_json["error"]["params"]["detail"].as_str().unwrap();
            assert!(
                detail.contains(if drift {
                    "重新加载字幕"
                } else {
                    "Reload the subtitles"
                }),
                "{detail}"
            );
            let db =
                rusqlite::Connection::open(dir.path().join("translation/cache.sqlite3")).unwrap();
            let written: i64 = db
                .query_row(
                    "SELECT count(*) FROM translation_entries WHERE item_hash=?1",
                    [radio_cli::translate::cache::item_hash(&ep)],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(written, 0);
        }
    }
}

#[cfg(unix)]
#[test]
fn podcast_translate_episode_lock_sigint_and_busy_are_cancellable_and_side_effect_free() {
    use fs2::FileExt;
    let dir = tempfile::tempdir().unwrap();
    seed_sparse_translation_pack(dir.path(), "en-zh");
    let worker = write_mock_translate_worker(dir.path());

    let feed_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Lock Show</title>
<item><title>Ep Lock</title><guid>ep-lock</guid><enclosure url="http://127.0.0.1/ep-lock.mp3" length="1234" type="audio/mpeg"/></item>
</channel></rss>"#;
    let feed_server = support::Server::new(move |_req, stream| {
        support::response(stream, 200, "application/rss+xml", feed_xml.as_bytes());
    });
    let add = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "add",
            &format!("{}/feed.xml", feed_server.url),
        ])
        .output()
        .unwrap();
    assert!(add.status.success());
    let feed_id = serde_json::from_slice::<serde_json::Value>(&add.stdout).unwrap()["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let eps = radio(dir.path())
        .args(["--json-v2", "podcast", "episodes", &feed_id])
        .output()
        .unwrap();
    let ep_id = serde_json::from_slice::<serde_json::Value>(&eps.stdout).unwrap()["data"]["items"]
        [0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let vtt = dir.path().join("ep-lock.vtt");
    fs::write(
        &vtt,
        "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello from the locked show.\n",
    )
    .unwrap();
    let imp = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "subtitles",
            &ep_id,
            "--file",
            vtt.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(imp.status.success());

    // Pre-seed SQLite with a sentinel row under an older source_version so we can verify
    // neither SIGINT nor TranslateBusy purges cache or bumps epoch.
    let cfg = radio_cli::config::Config::load(
        Some(std::path::Path::new("/dev/null")),
        Some(dir.path()),
        None,
    )
    .unwrap();
    let store = Store::open(&dir.path().join("radio.db")).unwrap();
    let ep = store.podcast_episode(&ep_id).unwrap();
    let fp = radio_cli::translate::cache::episode_media_fingerprint(&ep);
    let sentinel_sv = radio_cli::translate::cache::source_version_tag("import", None, "sentinel");
    let sentinel_epoch =
        radio_cli::translate::cache::prepare_item(&cfg, "episode", &ep_id, &fp, &sentinel_sv)
            .unwrap();
    let sentinel_key = radio_cli::translate::cue_key(1_000, 2_000, "Sentinel");
    assert!(
        radio_cli::translate::cache::upsert_entries(
            &cfg,
            "episode",
            &ep_id,
            &fp,
            &sentinel_sv,
            sentinel_epoch,
            radio_cli::translate::PackId::EnZh,
            &[(sentinel_key.clone(), "哨兵".into())],
        )
        .unwrap()
    );

    // Part A: Hold exclusive episode transcript lock; CLI must NOT hold global inference lock
    // and must exit promptly on SIGINT without touching SQLite.
    let hash = format!(
        "{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(ep_id.as_bytes())
    );
    let lock_path = dir
        .path()
        .join("podcasts/transcripts")
        .join(format!("{hash}.lock"));
    let excl = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    excl.lock_exclusive().unwrap();

    let cancel_while_locked = |episode_locked: bool| {
        let mut child = radio(dir.path())
            .env("RADIO_TRANSLATE_WORKER", &worker)
            .args([
                "--json-v2",
                "podcast",
                "transcript",
                &ep_id,
                "--translation",
                "bilingual",
                "--translate",
                "--translation-direction",
                "en-zh",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        // Give the CLI time to reach the contended lock.
        thread::sleep(Duration::from_millis(200));
        assert!(
            child.try_wait().unwrap().is_none(),
            "CLI should be waiting on the contended lock"
        );

        if episode_locked {
            let probe_inf = radio_cli::translate::models::acquire_inference(&cfg).expect(
                "CLI must not hold translation-inference.lock while waiting on episode lock",
            );
            drop(probe_inf);
        }

        // SIGINT must interrupt either wait before the lock is released.
        let pid = child.id().to_string();
        let kill_status = Command::new("kill").args(["-INT", &pid]).status().unwrap();
        assert!(kill_status.success());

        let t_sig = Instant::now();
        let out = loop {
            if let Some(_status) = child.try_wait().unwrap() {
                break child.wait_with_output().unwrap();
            }
            assert!(
                t_sig.elapsed() < Duration::from_millis(800),
                "CLI did not exit promptly after SIGINT while lock held"
            );
            thread::sleep(Duration::from_millis(15));
        };
        assert!(!out.status.success());
        let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["error"]["code"], "cancelled");

        // SQLite sentinel row & epoch must be untouched after SIGINT.
        let kept_after_sig = radio_cli::translate::cache::load_entries(
            &cfg,
            "episode",
            &ep_id,
            &fp,
            Some(&sentinel_sv),
            radio_cli::translate::PackId::EnZh,
        )
        .unwrap();
        assert_eq!(
            kept_after_sig.get(&sentinel_key).map(String::as_str),
            Some("哨兵")
        );
    };
    cancel_while_locked(true);
    excl.unlock().unwrap();

    // A blocked BEGIN IMMEDIATE must not resume with stale writes after Ctrl-C.
    let writer = rusqlite::Connection::open(radio_cli::translate::cache::db_path(&cfg)).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    cancel_while_locked(false);
    writer.execute_batch("ROLLBACK").unwrap();
    let epoch: i64 = writer
        .query_row(
            "SELECT epoch FROM translation_items WHERE item_hash=?1",
            [radio_cli::translate::cache::item_hash(&ep_id)],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(epoch, sentinel_epoch);

    // Part B: Release episode lock, hold global inference lock -> CLI returns translate_busy
    // with ZERO SQLite side effects (sentinel row & epoch still untouched!).
    let held_inf = radio_cli::translate::models::acquire_inference(&cfg).unwrap();
    let busy = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &worker)
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_id,
            "--translation",
            "bilingual",
            "--translate",
            "--translation-direction",
            "en-zh",
        ])
        .output()
        .unwrap();
    drop(held_inf);
    assert!(!busy.status.success());
    let busy_j: serde_json::Value = serde_json::from_slice(&busy.stdout).unwrap();
    assert_eq!(busy_j["error"]["code"], "translate_busy");

    let kept_after_busy = radio_cli::translate::cache::load_entries(
        &cfg,
        "episode",
        &ep_id,
        &fp,
        Some(&sentinel_sv),
        radio_cli::translate::PackId::EnZh,
    )
    .unwrap();
    assert_eq!(
        kept_after_busy.get(&sentinel_key).map(String::as_str),
        Some("哨兵")
    );
}

#[test]
fn cli_translate_rejects_control_char_only_output_and_preserves_partial_success() {
    let dir = tempfile::tempdir().unwrap();
    seed_sparse_translation_pack(dir.path(), "en-zh");

    let feed_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Ctrl Show</title>
<item><title>Ep Single Ctrl</title><guid>ctrl-1</guid><enclosure url="http://127.0.0.1/ctrl-1.mp3" length="1234" type="audio/mpeg"/></item>
<item><title>Ep Partial Ctrl</title><guid>ctrl-2</guid><enclosure url="http://127.0.0.1/ctrl-2.mp3" length="1234" type="audio/mpeg"/></item>
</channel></rss>"#;
    let feed_server = support::Server::new(move |_req, stream| {
        support::response(stream, 200, "application/rss+xml", feed_xml.as_bytes());
    });
    let add = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "add",
            &format!("{}/feed.xml", feed_server.url),
        ])
        .output()
        .unwrap();
    assert!(add.status.success());
    let feed_id = serde_json::from_slice::<serde_json::Value>(&add.stdout).unwrap()["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let eps = radio(dir.path())
        .args(["--json-v2", "podcast", "episodes", &feed_id])
        .output()
        .unwrap();
    let eps_j: serde_json::Value = serde_json::from_slice(&eps.stdout).unwrap();
    let items = eps_j["data"]["items"].as_array().unwrap();
    let find_ep = |title: &str| {
        items
            .iter()
            .find_map(|it| {
                let ep = it.get("episode").unwrap_or(it);
                (ep["title"] == title).then(|| ep["id"].as_str().unwrap().to_owned())
            })
            .unwrap()
    };
    let ep_single = find_ep("Ep Single Ctrl");
    let ep_partial = find_ep("Ep Partial Ctrl");

    let vtt1 = dir.path().join("single.vtt");
    fs::write(
        &vtt1,
        "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello from the show.\n",
    )
    .unwrap();
    let vtt2 = dir.path().join("partial.vtt");
    fs::write(
        &vtt2,
        "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nGood first sentence.\n\n00:00:03.000 --> 00:00:04.000\nBell second sentence.\n",
    )
    .unwrap();
    for (ep_id, vtt) in [(&ep_single, &vtt1), (&ep_partial, &vtt2)] {
        let imp = radio(dir.path())
            .args([
                "--json-v2",
                "podcast",
                "subtitles",
                ep_id,
                "--file",
                vtt.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(imp.status.success());
    }

    let ctrl_worker = dir.path().join("ctrl-worker.sh");
    fs::write(
        &ctrl_worker,
        r#"#!/bin/sh
exec python3 -u -c '
import json, sys
loaded = None
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    op = req.get("op")
    if op == "load":
        loaded = req.get("pack_id")
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded}), flush=True)
    elif op == "translate":
        out = []
        for it in req.get("items", []):
            if "Good" in it["text"]:
                out.append({"key": it["key"], "text": " \x07译:" + it["text"] + "\x07 "})
            else:
                out.append({"key": it["key"], "text": "\x07"})
        print(json.dumps({"ok": True, "version": "1", "pack_id": loaded, "req_id": req.get("req_id"), "items": out}), flush=True)
    elif op == "shutdown":
        print(json.dumps({"ok": True, "version": "1"}), flush=True)
        break
'
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&ctrl_worker).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&ctrl_worker, perms).unwrap();
    }

    // Case 1: Single cue returning only U+0007 -> untranslated (NEVER complete or "").
    let r1 = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &ctrl_worker)
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_single,
            "--translation",
            "bilingual",
            "--translate",
            "--translation-direction",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(r1.status.success());
    let j1: serde_json::Value = serde_json::from_slice(&r1.stdout).unwrap();
    assert_eq!(j1["data"]["translation_status"], "untranslated");
    assert!(j1["data"]["items"][0].get("translation").is_none());

    let ro1 = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_single,
            "--translation",
            "bilingual",
            "--translation-direction",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(ro1.status.success());
    let j1_ro: serde_json::Value = serde_json::from_slice(&ro1.stdout).unwrap();
    assert_eq!(j1_ro["data"]["translation_status"], "untranslated");
    assert!(j1_ro["data"]["items"][0].get("translation").is_none());

    // Case 2: Partial batch (cue 1 cleaned non-empty, cue 2 U+0007) -> partial, cue 1 cached & cleaned, cue 2 absent.
    let r2 = radio(dir.path())
        .env("RADIO_TRANSLATE_WORKER", &ctrl_worker)
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_partial,
            "--translation",
            "bilingual",
            "--translate",
            "--translation-direction",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(r2.status.success());
    let j2: serde_json::Value = serde_json::from_slice(&r2.stdout).unwrap();
    assert_eq!(j2["data"]["translation_status"], "partial");
    assert_eq!(
        j2["data"]["items"][0]["translation"],
        "译:Good first sentence."
    );
    assert!(j2["data"]["items"][1].get("translation").is_none());

    let ro2 = radio(dir.path())
        .args([
            "--json-v2",
            "podcast",
            "transcript",
            &ep_partial,
            "--translation",
            "bilingual",
            "--translation-direction",
            "en-zh",
        ])
        .output()
        .unwrap();
    assert!(ro2.status.success());
    let j2_ro: serde_json::Value = serde_json::from_slice(&ro2.stdout).unwrap();
    assert_eq!(j2_ro["data"]["translation_status"], "partial");
    assert_eq!(
        j2_ro["data"]["items"][0]["translation"],
        "译:Good first sentence."
    );
    assert!(j2_ro["data"]["items"][1].get("translation").is_none());
}
