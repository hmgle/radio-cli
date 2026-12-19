use std::{
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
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
    let path = exe.with_extension("commands");
    let mut log = OpenOptions::new().create(true).append(true).open(path).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let (mut stream, _) = listener.accept().unwrap();
    let input = BufReader::new(stream.try_clone().unwrap());
    let mut volume = args.iter().find_map(|s| s.strip_prefix("--volume=")).unwrap_or("80").parse::<i32>().unwrap();
    let _ = fs::write(exe.with_extension("volume"), volume.to_string());
    let delay_at = fs::read_to_string(exe.with_extension("volume-delay-at"))
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok());
    let mut volume_cmds = 0usize;
    let episode=args.iter().any(|s|s=="--pause=yes");
    let mut episode_eof=false;
    let mut paused = episode;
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
            if let Some(id)=id {let _=writeln!(stream,"{{\"request_id\":{id},\"error\":\"success\"}}");}
            if line.contains("\"loadfile\"") {
                episode_eof=line.contains("/episode-eof");
                let seekable=!line.contains("/noseek");
                let _=writeln!(stream,"{{\"event\":\"file-loaded\"}}\n{{\"event\":\"property-change\",\"name\":\"seekable\",\"data\":{seekable}}}");
                continue;
            }
            if line.contains("\"set_property\",\"pause\",false") {
                let _=writeln!(stream,"{{\"event\":\"playback-restart\"}}");
                if episode_eof {let _=writeln!(stream,"{{\"event\":\"end-file\",\"reason\":\"eof\"}}");}
                continue;
            }
        }
        let event = if line.contains("\"loadfile\"") {
            if args.iter().any(|s| s == "--audio-device=test/fail") {
                writeln!(stream, "{{\"event\":\"end-file\",\"reason\":\"error\",\"file_error\":\"audio output initialization failed\"}}").unwrap();
                break;
            }
            else if line.contains("/fail") { "{\"event\":\"end-file\",\"reason\":\"error\"}".to_owned() }
            else if line.contains("/live-eof") { "{\"event\":\"playback-restart\"}\n{\"event\":\"end-file\",\"reason\":\"eof\"}".to_owned() }
            else { "{\"event\":\"playback-restart\"}".to_owned() }
        } else if line.contains("\"cycle\",\"pause\"") {
            paused = !paused;
            format!("{{\"event\":\"property-change\",\"name\":\"pause\",\"data\":{paused}}}")
        } else if let Some(value) = line.split("\"set_property\",\"volume\",").nth(1) {
            volume = value.split(']').next().unwrap().parse::<i32>().unwrap();
            let _ = fs::write(exe.with_extension("volume"), volume.to_string());
            let change = format!("{{\"event\":\"property-change\",\"name\":\"volume\",\"data\":{volume}}}");
            if let Some(id) = id {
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
        if writeln!(stream,"{event}").is_err() { break; }
        let _ = stream.flush();
    }
    let _ = fs::remove_file(socket);
}
