use std::{
    collections::VecDeque,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args.iter().any(|s| s == "--version") { println!("fake mpv"); return; }
    let exe = std::env::current_exe().unwrap();
    if args.iter().any(|s| s == "--af=help") {
        let mut log = OpenOptions::new().create(true).append(true).open(exe.with_extension("probes")).unwrap();
        writeln!(log, "filters").unwrap();
        if !exe.with_extension("no-normalization").exists() { println!("  dynaudnorm : Dynamic Audio Normalizer"); }
        return;
    }
    if args.iter().any(|s| s == "--audio-device=help") {
        println!("List of detected audio devices:\n  'auto' (Autoselect device)\n  'test/headphones' (Test headphones)");
        return;
    }
    let socket = args.iter().find_map(|s| s.strip_prefix("--input-ipc-server=")).unwrap();
    if let Ok(gate_path) = fs::read_to_string(exe.with_extension("ipc-wait-file")) {
        let gate_path = gate_path.trim().to_owned();
        if !gate_path.is_empty() {
            let _ = fs::write(exe.with_extension("ipc-started"), "1");
            while !std::path::Path::new(&gate_path).exists() {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
    let path = exe.with_extension("commands");
    let mut log = OpenOptions::new().create(true).append(true).open(path).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let input = BufReader::new(stream.try_clone().unwrap());
    let writer = Arc::new(Mutex::new(stream));
    let mut volume = args.iter().find_map(|s| s.strip_prefix("--volume=")).unwrap_or("80").parse::<i32>().unwrap();
    let _ = fs::write(exe.with_extension("volume"), volume.to_string());
    let delay_at = fs::read_to_string(exe.with_extension("volume-delay-at"))
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok());
    let defer_events = exe.with_extension("volume-defer-events").exists();
    let deferred = Arc::new(Mutex::new(VecDeque::<String>::new()));
    let done = Arc::new(AtomicBool::new(false));
    let watcher = if defer_events {
        let exe_w = exe.clone();
        let writer_w = writer.clone();
        let deferred_w = deferred.clone();
        let done_w = done.clone();
        Some(thread::spawn(move || {
            let flush_one = exe_w.with_extension("volume-flush-one");
            let flush_all = exe_w.with_extension("volume-flush-all");
            let external = exe_w.with_extension("volume-external");
            while !done_w.load(Ordering::Relaxed) {
                if flush_one.exists() {
                    let _ = fs::remove_file(&flush_one);
                    if let Some(ev) = deferred_w.lock().unwrap().pop_front() {
                        let mut out = writer_w.lock().unwrap();
                        let _ = writeln!(out, "{ev}");
                        let _ = out.flush();
                    }
                    let _ = fs::write(exe_w.with_extension("volume-flushed-one"), "1");
                }
                if flush_all.exists() {
                    let _ = fs::remove_file(&flush_all);
                    let events: Vec<_> = deferred_w.lock().unwrap().drain(..).collect();
                    let mut out = writer_w.lock().unwrap();
                    for ev in events {
                        let _ = writeln!(out, "{ev}");
                    }
                    let _ = out.flush();
                    let _ = fs::write(exe_w.with_extension("volume-flushed-all"), "1");
                }
                if let Ok(text) = fs::read_to_string(&external) {
                    let _ = fs::remove_file(&external);
                    if let Ok(val) = text.trim().parse::<i32>() {
                        let _ = fs::write(exe_w.with_extension("volume"), val.to_string());
                        let mut out = writer_w.lock().unwrap();
                        let _ = writeln!(out, "{{\"event\":\"property-change\",\"name\":\"volume\",\"data\":{val}}}");
                        let _ = out.flush();
                        let _ = fs::write(exe_w.with_extension("volume-external-sent"), "1");
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        }))
    } else {
        None
    };
    let mut volume_cmds = 0usize;
    let rawaudio = args.iter().any(|s| s == "--demuxer=rawaudio");
    let episode = !rawaudio && args.iter().any(|s| s == "--pause=yes");
    let rawaudio_rate = args
        .iter()
        .find_map(|s| s.strip_prefix("--demuxer-rawaudio-rate="))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(48_000);
    let initial_paused = args.iter().any(|s| s == "--pause=yes");
    let mut muted = args.iter().any(|s| s == "--mute=yes");
    let shared_muted = Arc::new(AtomicBool::new(muted));
    let rawaudio_paused = Arc::new(AtomicBool::new(initial_paused));
    let mut rawaudio_reader: Option<thread::JoinHandle<()>> = None;
    let mut episode_eof = false;
    let mut paused = initial_paused;
    let send = |text: &str| -> std::io::Result<()> {
        let mut out = writer.lock().unwrap();
        writeln!(out, "{text}")?;
        out.flush()
    };
    for line in input.lines() {
        let Ok(line) = line else { break; };
        writeln!(log,"{line}").unwrap(); log.flush().unwrap();
        if line.contains("\"quit\"") { break; }
        let id = line
            .split("\"request_id\":")
            .nth(1)
            .and_then(|v| v.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|v| v.parse::<u64>().ok());
        let is_volume_cmd =
            line.contains("\"set_property\",\"volume\",") || line.contains("\"add\",\"volume\",");
        if is_volume_cmd {
            volume_cmds += 1;
            if delay_at == Some(volume_cmds) {
                let _ = fs::write(exe.with_extension("volume-blocked"), "1");
                while !exe.with_extension("volume-release").exists() {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
        if episode {
            if let Some(id)=id {let _=send(&format!("{{\"request_id\":{id},\"error\":\"success\"}}"));}
            if line.contains("\"loadfile\"") {
                episode_eof=line.contains("/episode-eof");
                let seekable=!line.contains("/noseek");
                let _=send(&format!("{{\"event\":\"file-loaded\"}}\n{{\"event\":\"property-change\",\"name\":\"seekable\",\"data\":{seekable}}}"));
                continue;
            }
            if line.contains("\"set_property\",\"pause\",false") {
                let _=send("{\"event\":\"playback-restart\"}");
                if episode_eof {let _=send("{\"event\":\"end-file\",\"reason\":\"eof\"}");}
                continue;
            }
        }
        let event = if defer_events && line.contains("\"observe_property\",3,\"volume\"") {
            format!("{{\"event\":\"property-change\",\"name\":\"volume\",\"data\":{volume}}}")
        } else if line.contains("\"observe_property\",4,\"mute\"") {
            format!("{{\"event\":\"property-change\",\"name\":\"mute\",\"data\":{muted}}}")
        } else if rawaudio && line.contains("\"observe_property\",2,\"pause\"") {
            format!("{{\"event\":\"property-change\",\"name\":\"pause\",\"data\":{paused}}}")
        } else if line.contains("\"loadfile\"") {
            if args.iter().any(|s| s == "--audio-device=test/fail") {
                let _ = send("{\"event\":\"end-file\",\"reason\":\"error\",\"file_error\":\"audio output initialization failed\"}");
                break;
            }
            else if rawaudio && line.contains("\"-\"") {
                if rawaudio_reader.is_none() {
                    let writer_r = writer.clone();
                    let paused_r = rawaudio_paused.clone();
                    let muted_r = shared_muted.clone();
                    let done_r = done.clone();
                    let exe_r = exe.clone();
                    let bytes_per_sec = rawaudio_rate * 4;
                    rawaudio_reader = Some(thread::spawn(move || {
                        use std::io::Read;
                        let delay_ms = fs::read_to_string(exe_r.with_extension("rawaudio-delay-ms"))
                            .ok()
                            .and_then(|s| s.trim().parse::<u64>().ok())
                            .unwrap_or(0);
                        let hold_stdin = exe_r.with_extension("rawaudio-hold-stdin").exists();
                        if paused_r.load(Ordering::Acquire) {
                            let mut out = writer_r.lock().unwrap();
                            let _ = writeln!(out, "{{\"event\":\"file-loaded\"}}");
                            let _ = writeln!(out, "{{\"event\":\"property-change\",\"name\":\"pause\",\"data\":true}}");
                            let _ = out.flush();
                        }
                        if hold_stdin {
                            let mut out = writer_r.lock().unwrap();
                            let _ = writeln!(out, "{{\"event\":\"file-loaded\"}}");
                            let _ = writeln!(out, "{{\"event\":\"playback-restart\"}}");
                            let _ = out.flush();
                            while !done_r.load(Ordering::Relaxed) {
                                thread::sleep(Duration::from_millis(10));
                            }
                            return;
                        }
                        let mut stdin = std::io::stdin();
                        let mut buf = [0u8; 3840];
                        let mut total: u64 = 0;
                        let mut started = false;
                        while !done_r.load(Ordering::Relaxed) {
                            if paused_r.load(Ordering::Acquire) {
                                thread::sleep(Duration::from_millis(10));
                                continue;
                            }
                            match stdin.read(&mut buf) {
                                Ok(0) => {
                                    let mut out = writer_r.lock().unwrap();
                                    let _ = writeln!(out, "{{\"event\":\"end-file\",\"reason\":\"eof\"}}");
                                    let _ = out.flush();
                                    break;
                                }
                                Ok(n) => {
                                    if !started {
                                        let _ = fs::write(
                                            exe_r.with_extension("first-pcm-muted"),
                                            if muted_r.load(Ordering::Acquire) { "true" } else { "false" },
                                        );
                                    }
                                    total += n as u64;
                                    let secs = total as f64 / bytes_per_sec as f64;
                                    if !started {
                                        if delay_ms > 0 {
                                            thread::sleep(Duration::from_millis(delay_ms));
                                            if done_r.load(Ordering::Relaxed) {
                                                break;
                                            }
                                        }
                                        started = true;
                                        let mut out = writer_r.lock().unwrap();
                                        let _ = writeln!(out, "{{\"event\":\"file-loaded\"}}");
                                        let _ = writeln!(out, "{{\"event\":\"playback-restart\"}}");
                                        let _ = writeln!(out, "{{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":{secs:.6}}}");
                                        let _ = out.flush();
                                    } else {
                                        let mut out = writer_r.lock().unwrap();
                                        let _ = writeln!(out, "{{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":{secs:.6}}}");
                                        let _ = out.flush();
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    }));
                }
                continue;
            }
            else if line.contains("/fail") { "{\"event\":\"end-file\",\"reason\":\"error\"}".to_owned() }
            else if line.contains("/live-eof") { "{\"event\":\"playback-restart\"}\n{\"event\":\"end-file\",\"reason\":\"eof\"}".to_owned() }
            else { "{\"event\":\"playback-restart\"}".to_owned() }
        } else if line.contains("\"cycle\",\"mute\"") {
            muted = !muted;
            shared_muted.store(muted, Ordering::Release);
            format!("{{\"event\":\"property-change\",\"name\":\"mute\",\"data\":{muted}}}")
        } else if line.contains("\"set_property\",\"mute\",true")
            || line.contains("\"set_property\",\"mute\",false")
        {
            let target = line.contains("\"set_property\",\"mute\",true");
            if let Ok(gate_path) = fs::read_to_string(exe.with_extension("mute-reply-gate")) {
                let gate_path = gate_path.trim().to_owned();
                if !gate_path.is_empty() {
                    let _ = fs::write(exe.with_extension("mute-reply-waiting"), "1");
                    let writer_m = writer.clone();
                    let shared_m = shared_muted.clone();
                    let exe_m = exe.clone();
                    let done_m = done.clone();
                    thread::spawn(move || {
                        while !std::path::Path::new(&gate_path).exists()
                            && !done_m.load(Ordering::Relaxed)
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        if done_m.load(Ordering::Relaxed) {
                            return;
                        }
                        let fail = exe_m.with_extension("mute-reply-fail").exists();
                        let mut out = writer_m.lock().unwrap();
                        if fail {
                            if let Some(id) = id {
                                let _ = writeln!(
                                    out,
                                    "{{\"request_id\":{id},\"error\":\"property unavailable\"}}"
                                );
                            }
                        } else {
                            shared_m.store(target, Ordering::Release);
                            if let Some(id) = id {
                                let _ = writeln!(
                                    out,
                                    "{{\"request_id\":{id},\"error\":\"success\"}}"
                                );
                            }
                            let _ = writeln!(
                                out,
                                "{{\"event\":\"property-change\",\"name\":\"mute\",\"data\":{target}}}"
                            );
                        }
                        let _ = out.flush();
                    });
                    continue;
                }
            }
            if exe.with_extension("mute-reply-fail").exists() {
                if let Some(id) = id {
                    format!("{{\"request_id\":{id},\"error\":\"property unavailable\"}}")
                } else {
                    continue;
                }
            } else {
                muted = target;
                shared_muted.store(target, Ordering::Release);
                if let Some(id) = id {
                    format!(
                        "{{\"request_id\":{id},\"error\":\"success\"}}\n{{\"event\":\"property-change\",\"name\":\"mute\",\"data\":{target}}}"
                    )
                } else {
                    format!("{{\"event\":\"property-change\",\"name\":\"mute\",\"data\":{target}}}")
                }
            }
        } else if line.contains("\"cycle\",\"pause\"") {
            paused = !paused;
            rawaudio_paused.store(paused, Ordering::Release);
            format!("{{\"event\":\"property-change\",\"name\":\"pause\",\"data\":{paused}}}")
        } else if line.contains("\"set_property\",\"pause\",true") {
            paused = true;
            rawaudio_paused.store(true, Ordering::Release);
            "{\"event\":\"property-change\",\"name\":\"pause\",\"data\":true}".to_owned()
        } else if line.contains("\"set_property\",\"pause\",false") {
            paused = false;
            rawaudio_paused.store(false, Ordering::Release);
            "{\"event\":\"property-change\",\"name\":\"pause\",\"data\":false}".to_owned()
        } else if let Some(value) = line.split("\"set_property\",\"volume\",").nth(1) {
            volume = value.split(']').next().unwrap().parse::<i32>().unwrap();
            let _ = fs::write(exe.with_extension("volume"), volume.to_string());
            let change = format!("{{\"event\":\"property-change\",\"name\":\"volume\",\"data\":{volume}}}");
            if defer_events {
                deferred.lock().unwrap().push_back(change);
                if let Some(id) = id {
                    if !episode {
                        format!("{{\"request_id\":{id},\"error\":\"success\"}}")
                    } else {
                        continue;
                    }
                } else {
                    continue;
                }
            } else if let Some(id) = id {
                if !episode {
                    format!("{{\"request_id\":{id},\"error\":\"success\"}}\n{change}")
                } else {
                    change
                }
            } else {
                change
            }
        } else if let Some(delta) = line.split("\"add\",\"volume\",").nth(1) {
            volume += delta.split(']').next().unwrap().parse::<i32>().unwrap();
            let _ = fs::write(exe.with_extension("volume"), volume.to_string());
            format!("{{\"event\":\"property-change\",\"name\":\"volume\",\"data\":{volume}}}")
        } else { continue; };
        if send(&event).is_err() { break; }
    }
    done.store(true, Ordering::Relaxed);
    if let Some(handle) = watcher {
        let _ = handle.join();
    }
    let _ = fs::remove_file(socket);
}
