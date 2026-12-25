//! Isolated internal translation worker subprocess (`current_exe()` with a
//! hidden internal flag, or an optional `RADIO_TRANSLATE_WORKER` override for
//! external SIMD builds or tests).
use super::{PackId, VOCAB_MODE_FULL};
use crate::error::{DomainError, ErrorCode};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub const INTERNAL_WORKER_ARG: &str = "__radio-internal-translate-worker";

const PROTOCOL_VERSION: &str = "1";
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_BATCH_ITEMS: usize = 64;
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const LOAD_TIMEOUT: Duration = Duration::from_secs(20);
const TRANSLATE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchItem {
    pub key: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeInfo {
    pub version: String,
    pub backend: String,
    pub simd_compiled: bool,
    pub vocab_mode: String,
}

#[derive(Debug, Clone)]
pub struct ModelPaths {
    pub model: PathBuf,
    pub src_vocab: PathBuf,
    pub trg_vocab: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WorkerRequest {
    Probe,
    Load {
        pack_id: String,
        model_path: String,
        src_vocab_path: String,
        trg_vocab_path: String,
    },
    Translate {
        req_id: String,
        items: Vec<BatchItem>,
    },
    Unload,
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
struct WorkerResponse {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    simd_compiled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vocab_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pack_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    req_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    items: Option<Vec<BatchItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct LoadedModel {
    pack_id: String,
    engine: fxtranslate::engine::Engine,
}

fn ok_probe(loaded_pack: Option<&str>) -> WorkerResponse {
    WorkerResponse {
        ok: true,
        version: Some(PROTOCOL_VERSION.into()),
        backend: Some("scalar".into()),
        simd_compiled: Some(false),
        vocab_mode: Some(VOCAB_MODE_FULL.into()),
        pack_id: loaded_pack.map(str::to_owned),
        req_id: None,
        items: None,
        error: None,
    }
}

fn err_resp(req_id: Option<String>, msg: impl Into<String>) -> WorkerResponse {
    WorkerResponse {
        ok: false,
        version: None,
        backend: None,
        simd_compiled: None,
        vocab_mode: None,
        pack_id: None,
        req_id,
        items: None,
        error: Some(msg.into()),
    }
}

fn write_json_line(out: &mut impl Write, resp: &WorkerResponse) -> io::Result<()> {
    serde_json::to_writer(&mut *out, resp).map_err(io::Error::other)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn read_bounded_line(reader: &mut impl BufRead, buf: &mut Vec<u8>) -> io::Result<Option<bool>> {
    buf.clear();
    let mut overflow = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() && !overflow {
                return Ok(None);
            }
            return Ok(Some(overflow));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !overflow {
                if buf.len() + pos > MAX_LINE_BYTES {
                    overflow = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(&available[..pos]);
                }
            }
            reader.consume(pos + 1);
            return Ok(Some(overflow));
        }
        let len = available.len();
        if !overflow {
            if buf.len() + len > MAX_LINE_BYTES {
                overflow = true;
                buf.clear();
            } else {
                buf.extend_from_slice(available);
            }
        }
        reader.consume(len);
    }
}

fn load_engine(
    model_path: &str,
    src_vocab_path: &str,
    trg_vocab_path: &str,
) -> std::result::Result<fxtranslate::engine::Engine, String> {
    let mp = Path::new(model_path);
    let sv = Path::new(src_vocab_path);
    let tv = Path::new(trg_vocab_path);
    // Prefer memory-mapped weights for lower resident memory; intentionally
    // omit any lexical shortlist to keep full-vocabulary decoding.
    fxtranslate::engine::Engine::load_mmapped(mp, sv, tv)
        .or_else(|_| fxtranslate::engine::Engine::load(mp, sv, tv))
}

fn handle_worker_request(
    req: WorkerRequest,
    state: &mut Option<LoadedModel>,
) -> (WorkerResponse, bool) {
    match req {
        WorkerRequest::Probe => (ok_probe(state.as_ref().map(|m| m.pack_id.as_str())), false),
        WorkerRequest::Load {
            pack_id,
            model_path,
            src_vocab_path,
            trg_vocab_path,
        } => {
            if pack_id.trim().is_empty() {
                return (err_resp(None, "empty pack_id"), false);
            }
            if state.as_ref().is_some_and(|m| m.pack_id == pack_id) {
                return (
                    WorkerResponse {
                        ok: true,
                        version: Some(PROTOCOL_VERSION.into()),
                        backend: Some("scalar".into()),
                        simd_compiled: Some(false),
                        vocab_mode: Some(VOCAB_MODE_FULL.into()),
                        pack_id: Some(pack_id),
                        req_id: None,
                        items: None,
                        error: None,
                    },
                    false,
                );
            }
            // Drop any previous engine before mapping the next to bound peak RSS.
            *state = None;
            match load_engine(&model_path, &src_vocab_path, &trg_vocab_path) {
                Ok(engine) => {
                    *state = Some(LoadedModel {
                        pack_id: pack_id.clone(),
                        engine,
                    });
                    (
                        WorkerResponse {
                            ok: true,
                            version: Some(PROTOCOL_VERSION.into()),
                            backend: Some("scalar".into()),
                            simd_compiled: Some(false),
                            vocab_mode: Some(VOCAB_MODE_FULL.into()),
                            pack_id: Some(pack_id),
                            req_id: None,
                            items: None,
                            error: None,
                        },
                        false,
                    )
                }
                Err(err) => (err_resp(None, format!("load failed: {err}")), false),
            }
        }
        WorkerRequest::Translate { req_id, items } => {
            if items.len() > MAX_BATCH_ITEMS {
                return (
                    err_resp(Some(req_id), "batch exceeds maximum item count"),
                    false,
                );
            }
            let Some(loaded) = state.as_ref() else {
                return (err_resp(Some(req_id), "no model loaded"), false);
            };
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let trimmed = item.text.trim();
                let translated = if trimmed.is_empty() {
                    String::new()
                } else {
                    loaded.engine.translate_long(trimmed)
                };
                out.push(BatchItem {
                    key: item.key,
                    text: translated,
                });
            }
            (
                WorkerResponse {
                    ok: true,
                    version: Some(PROTOCOL_VERSION.into()),
                    backend: None,
                    simd_compiled: None,
                    vocab_mode: None,
                    pack_id: Some(loaded.pack_id.clone()),
                    req_id: Some(req_id),
                    items: Some(out),
                    error: None,
                },
                false,
            )
        }
        WorkerRequest::Unload => {
            *state = None;
            (
                WorkerResponse {
                    ok: true,
                    version: Some(PROTOCOL_VERSION.into()),
                    backend: None,
                    simd_compiled: None,
                    vocab_mode: None,
                    pack_id: None,
                    req_id: None,
                    items: None,
                    error: None,
                },
                false,
            )
        }
        WorkerRequest::Shutdown => (
            WorkerResponse {
                ok: true,
                version: Some(PROTOCOL_VERSION.into()),
                backend: None,
                simd_compiled: None,
                vocab_mode: None,
                pack_id: None,
                req_id: None,
                items: None,
                error: None,
            },
            true,
        ),
    }
}

/// Entrypoint for the hidden internal translation worker subprocess.
pub fn run_internal_worker(probe: bool) -> i32 {
    let mut stdout = io::stdout().lock();
    if probe {
        return i32::from(write_json_line(&mut stdout, &ok_probe(None)).is_err());
    }
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut state: Option<LoadedModel> = None;
    let mut buf = Vec::with_capacity(4096);

    loop {
        match read_bounded_line(&mut reader, &mut buf) {
            Ok(None) => break,
            Ok(Some(true)) => {
                if write_json_line(&mut stdout, &err_resp(None, "request line too large")).is_err()
                {
                    break;
                }
                continue;
            }
            Ok(Some(false)) => {}
            Err(_) => break,
        }
        let trimmed = match std::str::from_utf8(&buf) {
            Ok(s) => s.trim(),
            Err(_) => {
                if write_json_line(&mut stdout, &err_resp(None, "invalid UTF-8 request")).is_err() {
                    break;
                }
                continue;
            }
        };
        if trimmed.is_empty() {
            continue;
        }
        let (resp, should_exit) = match serde_json::from_str::<WorkerRequest>(trimmed) {
            Ok(req) => handle_worker_request(req, &mut state),
            Err(err) => (err_resp(None, format!("invalid request: {err}")), false),
        };
        if write_json_line(&mut stdout, &resp).is_err() {
            break;
        }
        if should_exit {
            break;
        }
    }
    0
}

fn minimal_worker_env(cmd: &mut Command) {
    cmd.env_clear();
    for key in [
        "PATH",
        "HOME",
        "TMPDIR",
        "TEMP",
        "TMP",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
}

fn resolve_worker_command(probe: bool) -> Result<Command> {
    if let Ok(override_bin) = std::env::var("RADIO_TRANSLATE_WORKER") {
        let trimmed = override_bin.trim();
        if !trimmed.is_empty() {
            let mut cmd = Command::new(trimmed);
            if probe {
                cmd.arg("--probe");
            }
            minimal_worker_env(&mut cmd);
            return Ok(cmd);
        }
    }
    let exe = std::env::current_exe().map_err(|err| {
        DomainError::new(ErrorCode::TranslateFailed)
            .with("detail", format!("cannot resolve radio executable: {err}"))
    })?;
    let mut cmd = Command::new(exe);
    cmd.arg(INTERNAL_WORKER_ARG);
    if probe {
        cmd.arg("--probe");
    }
    minimal_worker_env(&mut cmd);
    Ok(cmd)
}

struct RunningChild {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Option<Receiver<std::result::Result<Vec<u8>, String>>>,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<Vec<u8>>>,
}

impl RunningChild {
    fn shutdown(mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"{\"op\":\"shutdown\"}\n");
            let _ = stdin.flush();
            drop(stdin);
        }
        let deadline = Instant::now() + Duration::from_millis(400);
        let mut exited = false;
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.lines.take();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
    }

    fn kill_now(mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.lines.take();
        // Detach reader/stderr handles on forced kill so a custom external
        // wrapper script that leaked a grandchild holding stdio cannot stall
        // bounded cancellation; normal subprocesses exit immediately on kill.
        self.reader.take();
        self.stderr.take();
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.lines.take();
        self.reader.take();
        self.stderr.take();
    }
}

/// Manages a single lazy, cancellable, idle-reclaimed translation subprocess.
pub struct WorkerClient {
    proc: Option<RunningChild>,
    loaded_pack: Option<PackId>,
    req_seq: u64,
    last_used: Instant,
    idle_timeout: Duration,
    custom_command: Option<Box<dyn Fn(bool) -> Command + Send>>,
}

impl Default for WorkerClient {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerClient {
    pub fn new() -> Self {
        Self {
            proc: None,
            loaded_pack: None,
            req_seq: 0,
            last_used: Instant::now(),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            custom_command: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_command_factory(factory: impl Fn(bool) -> Command + Send + 'static) -> Self {
        Self {
            custom_command: Some(Box::new(factory)),
            ..Self::new()
        }
    }

    fn build_command(&self, probe: bool) -> Result<Command> {
        if let Some(factory) = &self.custom_command {
            return Ok(factory(probe));
        }
        resolve_worker_command(probe)
    }

    pub fn probe(stop: &Arc<AtomicBool>) -> Result<ProbeInfo> {
        Self::new().probe_with(stop)
    }

    pub fn probe_with(&self, stop: &Arc<AtomicBool>) -> Result<ProbeInfo> {
        crate::error::check_cancelled(stop)?;
        let mut cmd = self.build_command(true)?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = crate::process::output(&mut cmd, PROBE_TIMEOUT, stop).map_err(|err| {
            if err
                .downcast_ref::<DomainError>()
                .is_some_and(|e| e.code == ErrorCode::Cancelled)
            {
                return err;
            }
            DomainError::new(ErrorCode::TranslateFailed)
                .with("detail", format!("translate worker probe failed: {err:#}"))
                .into()
        })?;
        let resp: WorkerResponse = serde_json::from_slice(&out).map_err(|err| {
            DomainError::new(ErrorCode::TranslateFailed)
                .with("detail", format!("invalid translate probe response: {err}"))
        })?;
        ensure!(
            resp.ok,
            DomainError::new(ErrorCode::TranslateFailed).with(
                "detail",
                resp.error.unwrap_or_else(|| "probe returned not ok".into())
            )
        );
        let version = resp.version.unwrap_or_default();
        ensure!(
            version == PROTOCOL_VERSION,
            DomainError::new(ErrorCode::TranslateFailed).with(
                "detail",
                format!("unsupported translate worker protocol version: {version:?}")
            )
        );
        let backend = resp.backend.unwrap_or_default();
        let vocab_mode = resp.vocab_mode.unwrap_or_default();
        ensure!(
            !backend.trim().is_empty() && !vocab_mode.trim().is_empty(),
            DomainError::new(ErrorCode::TranslateFailed)
                .with("detail", "incomplete translate worker probe metadata")
        );
        Ok(ProbeInfo {
            version,
            backend,
            simd_compiled: resp.simd_compiled.unwrap_or(false),
            vocab_mode,
        })
    }

    fn ensure_started(&mut self) -> Result<()> {
        if self.proc.is_some() {
            return Ok(());
        }
        let mut cmd = self.build_command(false)?;
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::process::spawn_owned(cmd).map_err(|err| {
            DomainError::new(ErrorCode::TranslateFailed).with(
                "detail",
                format!("failed to start translate worker: {err:#}"),
            )
        })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let stderr = crate::process::drain(child.stderr.take().unwrap(), 16384);
        let (tx, rx) = mpsc::sync_channel(8);
        let reader = thread::spawn(move || {
            let mut br = BufReader::new(stdout);
            let mut buf = Vec::with_capacity(4096);
            loop {
                match read_bounded_line(&mut br, &mut buf) {
                    Ok(None) => break,
                    Ok(Some(true)) => {
                        let _ = tx.send(Err("translate worker line exceeded size limit".into()));
                        break;
                    }
                    Ok(Some(false)) => {
                        if tx.send(Ok(buf.clone())).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err.to_string()));
                        break;
                    }
                }
            }
        });
        self.proc = Some(RunningChild {
            child,
            stdin,
            lines: Some(rx),
            reader: Some(reader),
            stderr: Some(stderr),
        });
        self.loaded_pack = None;
        Ok(())
    }

    fn kill_proc(&mut self) {
        self.loaded_pack = None;
        if let Some(proc) = self.proc.take() {
            proc.kill_now();
        }
    }

    pub fn close(&mut self) {
        self.loaded_pack = None;
        if let Some(proc) = self.proc.take() {
            proc.shutdown();
        }
    }

    pub fn reclaim_if_idle(&mut self) {
        if self.proc.is_some() && self.last_used.elapsed() >= self.idle_timeout {
            self.close();
        }
    }

    fn round_trip(
        &mut self,
        payload: &serde_json::Value,
        timeout: Duration,
        stop: &AtomicBool,
    ) -> Result<WorkerResponse> {
        let mut raw = serde_json::to_vec(payload)?;
        raw.push(b'\n');
        let write_result = self
            .proc
            .as_mut()
            .and_then(|p| p.stdin.as_mut())
            .ok_or_else(|| anyhow::anyhow!("translate worker stdin unavailable"))
            .and_then(|stdin| {
                stdin.write_all(&raw)?;
                stdin.flush()?;
                Ok(())
            });
        if let Err(err) = write_result {
            self.kill_proc();
            bail!(
                DomainError::new(ErrorCode::TranslateFailed)
                    .with("detail", format!("translate worker write failed: {err}"))
            );
        }

        let deadline = Instant::now() + timeout;
        loop {
            if stop.load(Ordering::Relaxed) {
                self.kill_proc();
                bail!(DomainError::new(ErrorCode::Cancelled));
            }
            if Instant::now() >= deadline {
                self.kill_proc();
                bail!(
                    DomainError::new(ErrorCode::TranslateFailed)
                        .with("detail", "translate worker timed out")
                );
            }
            let recv = self
                .proc
                .as_ref()
                .unwrap()
                .lines
                .as_ref()
                .unwrap()
                .recv_timeout(Duration::from_millis(25));
            match recv {
                Ok(Ok(line)) => {
                    let resp: WorkerResponse = serde_json::from_slice(&line).map_err(|err| {
                        self.kill_proc();
                        DomainError::new(ErrorCode::TranslateFailed)
                            .with("detail", format!("invalid translate response: {err}"))
                    })?;
                    if !resp.ok {
                        let detail = resp
                            .error
                            .unwrap_or_else(|| "translate worker error".into());
                        bail!(DomainError::new(ErrorCode::TranslateFailed).with("detail", detail));
                    }
                    self.last_used = Instant::now();
                    return Ok(resp);
                }
                Ok(Err(err)) => {
                    self.kill_proc();
                    bail!(DomainError::new(ErrorCode::TranslateFailed).with("detail", err));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let diag = self
                        .proc
                        .take()
                        .and_then(|mut p| {
                            let _ = p.child.kill();
                            let _ = p.child.wait();
                            p.stderr.take().and_then(|h| h.join().ok())
                        })
                        .unwrap_or_default();
                    self.loaded_pack = None;
                    let tail = crate::clean_text(&String::from_utf8_lossy(&diag));
                    let detail = if tail.is_empty() {
                        "translate worker closed unexpectedly".into()
                    } else {
                        format!("translate worker closed unexpectedly: {tail}")
                    };
                    bail!(DomainError::new(ErrorCode::TranslateFailed).with("detail", detail));
                }
            }
        }
    }

    /// Loads `pack_id` if needed and translates `items` in one subprocess call.
    /// Retries once on a transient subprocess crash; never retries cancellation.
    pub fn translate_batch(
        &mut self,
        pack_id: PackId,
        paths: &ModelPaths,
        items: &[BatchItem],
        stop: &AtomicBool,
    ) -> Result<Vec<BatchItem>> {
        if items.is_empty() {
            return Ok(vec![]);
        }
        let mut last_err = None;
        for _attempt in 0..2 {
            crate::error::check_cancelled(stop)?;
            self.ensure_started()?;
            if self.loaded_pack != Some(pack_id) {
                let req = serde_json::json!({
                    "op": "load",
                    "pack_id": pack_id.as_str(),
                    "model_path": paths.model,
                    "src_vocab_path": paths.src_vocab,
                    "trg_vocab_path": paths.trg_vocab,
                });
                match self.round_trip(&req, LOAD_TIMEOUT, stop) {
                    Ok(resp) => {
                        let proto_ok = resp.version.as_deref() == Some(PROTOCOL_VERSION);
                        let pack_ok = resp.pack_id.as_deref() == Some(pack_id.as_str());
                        if !proto_ok || !pack_ok {
                            self.kill_proc();
                            last_err = Some(
                                DomainError::new(ErrorCode::TranslateFailed)
                                    .with(
                                        "detail",
                                        format!(
                                            "invalid translate load response (version={:?}, pack_id={:?})",
                                            resp.version, resp.pack_id
                                        ),
                                    )
                                    .into(),
                            );
                            continue;
                        }
                        self.loaded_pack = Some(pack_id);
                    }
                    Err(err) => {
                        if err
                            .downcast_ref::<DomainError>()
                            .is_some_and(|e| e.code == ErrorCode::Cancelled)
                        {
                            return Err(err);
                        }
                        self.kill_proc();
                        last_err = Some(err);
                        continue;
                    }
                }
            }
            self.req_seq = self.req_seq.wrapping_add(1);
            let req_id = format!("t-{}", self.req_seq);
            let req = serde_json::json!({
                "op": "translate",
                "req_id": req_id,
                "items": items,
            });
            match self.round_trip(&req, TRANSLATE_TIMEOUT, stop) {
                Ok(resp) => {
                    let proto_ok = resp.version.as_deref() == Some(PROTOCOL_VERSION);
                    let pack_ok = resp.pack_id.as_deref() == Some(pack_id.as_str());
                    let req_ok = resp.req_id.as_deref() == Some(req_id.as_str());
                    let valid_items = resp.items.as_ref().and_then(|out| {
                        let expected: std::collections::HashSet<&str> =
                            items.iter().map(|i| i.key.as_str()).collect();
                        let mut seen = std::collections::HashSet::with_capacity(out.len());
                        let all_valid = out.iter().all(|it| {
                            expected.contains(it.key.as_str()) && seen.insert(it.key.as_str())
                        });
                        if all_valid && seen.len() == expected.len() {
                            Some(out.clone())
                        } else {
                            None
                        }
                    });
                    if proto_ok
                        && pack_ok
                        && req_ok
                        && let Some(out) = valid_items
                    {
                        return Ok(out);
                    }
                    self.kill_proc();
                    last_err = Some(
                        DomainError::new(ErrorCode::TranslateFailed)
                            .with(
                                "detail",
                                format!(
                                    "invalid translate response (version={:?}, pack_id={:?}, req_id={:?})",
                                    resp.version, resp.pack_id, resp.req_id
                                ),
                            )
                            .into(),
                    );
                }
                Err(err) => {
                    if err
                        .downcast_ref::<DomainError>()
                        .is_some_and(|e| e.code == ErrorCode::Cancelled)
                    {
                        return Err(err);
                    }
                    self.kill_proc();
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            DomainError::new(ErrorCode::TranslateFailed)
                .with("detail", "translation failed")
                .into()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_protocol_handles_probe_errors_and_oversized_lines() {
        let mut state = None;
        let (resp, exit) = handle_worker_request(WorkerRequest::Probe, &mut state);
        assert!(resp.ok);
        assert!(!exit);
        assert_eq!(resp.vocab_mode.as_deref(), Some("full"));
        assert_eq!(resp.backend.as_deref(), Some("scalar"));

        let (resp, exit) = handle_worker_request(
            WorkerRequest::Translate {
                req_id: "r1".into(),
                items: vec![BatchItem {
                    key: "k1".into(),
                    text: "hello".into(),
                }],
            },
            &mut state,
        );
        assert!(!resp.ok);
        assert!(!exit);
        assert_eq!(resp.req_id.as_deref(), Some("r1"));

        let (resp, exit) = handle_worker_request(WorkerRequest::Shutdown, &mut state);
        assert!(resp.ok);
        assert!(exit);

        let mut raw = vec![b'x'; MAX_LINE_BYTES + 32];
        raw.push(b'\n');
        raw.extend_from_slice(b"{\"op\":\"probe\"}\n");
        let mut cur = io::Cursor::new(raw);
        let mut buf = Vec::new();
        assert_eq!(read_bounded_line(&mut cur, &mut buf).unwrap(), Some(true));
        assert_eq!(read_bounded_line(&mut cur, &mut buf).unwrap(), Some(false));
        assert_eq!(std::str::from_utf8(&buf).unwrap(), "{\"op\":\"probe\"}");
        assert_eq!(read_bounded_line(&mut cur, &mut buf).unwrap(), None);
    }

    #[test]
    fn worker_client_retries_once_on_crash_and_aborts_promptly_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let crash_flag = dir.path().join("crashed-once");
        let flag_str = crash_flag.display().to_string();
        let mut client = WorkerClient::with_command_factory(move |probe| {
            let mut cmd = Command::new("sh");
            if probe {
                cmd.args([
                    "-c",
                    r#"printf '%s\n' '{"ok":true,"version":"1","backend":"mock","simd_compiled":false,"vocab_mode":"full"}'"#,
                ]);
            } else {
                let script = format!(
                    "while IFS= read -r line; do \
                       case \"$line\" in \
                         *'\"op\":\"load\"'*) printf '%s\\n' '{{\"ok\":true,\"version\":\"1\",\"pack_id\":\"en-zh\"}}' ;; \
                         *'\"op\":\"translate\"'*) \
                           if [ ! -e '{flag_str}' ]; then touch '{flag_str}'; exit 1; fi; \
                           printf '%s\\n' '{{\"ok\":true,\"version\":\"1\",\"pack_id\":\"en-zh\",\"req_id\":\"t-2\",\"items\":[{{\"key\":\"k1\",\"text\":\"你好\"}}]}}' ;; \
                         *'\"op\":\"shutdown\"'*) printf '%s\\n' '{{\"ok\":true,\"version\":\"1\"}}'; exit 0 ;; \
                       esac; \
                     done"
                );
                cmd.args(["-c", &script]);
            }
            cmd
        });

        let stop = Arc::new(AtomicBool::new(false));
        let probe = client.probe_with(&stop).unwrap();
        assert_eq!(probe.backend, "mock");
        let paths = ModelPaths {
            model: dir.path().join("m"),
            src_vocab: dir.path().join("s"),
            trg_vocab: dir.path().join("t"),
        };
        let out = client
            .translate_batch(
                PackId::EnZh,
                &paths,
                &[BatchItem {
                    key: "k1".into(),
                    text: "hello".into(),
                }],
                &stop,
            )
            .unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "你好");
        client.close();

        // Verify cancellation kills a hung worker quickly without retrying.
        let mut hung = WorkerClient::with_command_factory(|_| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "exec sleep 30"]);
            cmd
        });
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        let killer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            c2.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let err = hung
            .translate_batch(
                PackId::EnZh,
                &paths,
                &[BatchItem {
                    key: "k1".into(),
                    text: "hello".into(),
                }],
                &cancel,
            )
            .unwrap_err();
        killer.join().unwrap();
        assert_eq!(
            err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::Cancelled
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn worker_client_rejects_mismatched_protocol_pack_req_id_and_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModelPaths {
            model: dir.path().join("m"),
            src_vocab: dir.path().join("s"),
            trg_vocab: dir.path().join("t"),
        };
        let stop = Arc::new(AtomicBool::new(false));

        // 1. Bad protocol version on probe.
        let bad_probe = WorkerClient::with_command_factory(|_| {
            let mut cmd = Command::new("sh");
            cmd.args([
                "-c",
                r#"printf '%s\n' '{"ok":true,"version":"999","backend":"mock","vocab_mode":"full"}'"#,
            ]);
            cmd
        });
        assert_eq!(
            bad_probe
                .probe_with(&stop)
                .unwrap_err()
                .downcast_ref::<DomainError>()
                .unwrap()
                .code,
            ErrorCode::TranslateFailed
        );

        // 2. Bad pack_id on load, bad req_id on translate, unknown key on translate,
        //    empty items [] (missing requested key), and missing second key.
        for (load_resp, tr_resp) in [
            (
                r#"{"ok":true,"version":"1","pack_id":"zh-en"}"#,
                r#"{"ok":true,"version":"1","pack_id":"en-zh","req_id":"t-1","items":[{"key":"k1","text":"你好"}]}"#,
            ),
            (
                r#"{"ok":true,"version":"1","pack_id":"en-zh"}"#,
                r#"{"ok":true,"version":"1","pack_id":"en-zh","req_id":"wrong","items":[{"key":"k1","text":"你好"}]}"#,
            ),
            (
                r#"{"ok":true,"version":"1","pack_id":"en-zh"}"#,
                r#"{"ok":true,"version":"1","pack_id":"en-zh","req_id":"t-1","items":[{"key":"foreign","text":"坏数据"}]}"#,
            ),
            (
                r#"{"ok":true,"version":"1","pack_id":"en-zh"}"#,
                r#"{"ok":true,"version":"1","pack_id":"en-zh","req_id":"t-1","items":[]}"#,
            ),
        ] {
            let load_s = load_resp.to_owned();
            let tr_s = tr_resp.to_owned();
            let mut client = WorkerClient::with_command_factory(move |_| {
                let mut cmd = Command::new("sh");
                let script = format!(
                    "while IFS= read -r line; do \
                       case \"$line\" in \
                         *'\"op\":\"load\"'*) printf '%s\\n' '{load_s}' ;; \
                         *'\"op\":\"translate\"'*) printf '%s\\n' '{tr_s}' ;; \
                         *'\"op\":\"shutdown\"'*) exit 0 ;; \
                       esac; \
                     done"
                );
                cmd.args(["-c", &script]);
                cmd
            });
            let err = client
                .translate_batch(
                    PackId::EnZh,
                    &paths,
                    &[BatchItem {
                        key: "k1".into(),
                        text: "hello".into(),
                    }],
                    &stop,
                )
                .unwrap_err();
            assert_eq!(
                err.downcast_ref::<DomainError>().unwrap().code,
                ErrorCode::TranslateFailed
            );
        }
    }
}
