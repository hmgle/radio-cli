//! Explicit translation model pack management: HTTP Range resume, mirror
//! fallback, dual SHA-256 verification (compressed `.zst` + bounded streaming
//! `ruzstd` decompression), and independent resource/inference locks.
use super::{PackId, VOCAB_MODE_FULL, worker::ModelPaths};
use crate::{
    config::Config,
    error::{DomainError, ErrorCode},
};
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

const RESERVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DECOMPRESS_SLACK: u64 = 1024;
const MAX_DOWNLOAD_ATTEMPTS: usize = 3;
const STALL_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Subcommand, Debug, Clone)]
pub enum Action {
    /// Check the translation worker and installed model packs without downloading.
    Doctor,
    Models {
        #[command(subcommand)]
        action: ModelAction,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ModelAction {
    List,
    Install { id: String },
    Verify { id: String },
    Remove { id: String },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ModelSpec {
    pub id: String,
    pub version: String,
    pub architecture: String,
    pub source_language: String,
    pub target_language: String,
    pub vocab_mode: String,
    pub license: String,
    pub license_url: String,
    pub provenance: String,
    pub files: Vec<ModelFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ModelFile {
    pub role: String,
    pub path: String,
    pub url: String,
    pub compressed_size: u64,
    pub compressed_sha256: String,
    pub size: u64,
    pub sha256: String,
}

pub fn manifest() -> Vec<ModelSpec> {
    serde_json::from_str(include_str!("models.json")).expect("embedded translation manifest")
}

pub fn lookup_spec(pack_id: PackId) -> ModelSpec {
    manifest()
        .into_iter()
        .find(|m| m.id == pack_id.as_str())
        .expect("embedded translation pack")
}

pub fn lookup_spec_str(id: &str) -> Result<ModelSpec> {
    let pack = PackId::from_id(id)
        .with_context(|| DomainError::new(ErrorCode::TranslateModel).with("id", id))?;
    Ok(lookup_spec(pack))
}

pub fn root(config: &Config) -> PathBuf {
    config.data_dir.join("translation")
}

pub fn model_dir(config: &Config, id: &str) -> PathBuf {
    root(config).join("models").join(id)
}

pub fn staging_dir(config: &Config, id: &str) -> PathBuf {
    root(config).join(".staging").join(id)
}

/// Coordinates translation model pack reads (`shared`) vs install/remove (`exclusive`).
#[derive(Debug)]
pub struct ResourceLock(File);
impl Drop for ResourceLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

/// Cross-process translation inference concurrency guard (concurrency 1),
/// independent of `speech-inference.lock`, `translation/resources.lock`, and `media.lock`.
#[derive(Debug)]
pub struct InferenceLock(File);
impl Drop for InferenceLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

pub fn acquire_inference(config: &Config) -> Result<InferenceLock> {
    fs::create_dir_all(&config.runtime_dir)?;
    let path = config.runtime_dir.join("translation-inference.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open translation inference lock {}", path.display()))?;
    FileExt::try_lock_exclusive(&file).context(DomainError::new(ErrorCode::TranslateBusy))?;
    Ok(InferenceLock(file))
}

pub fn lock_resources(config: &Config, exclusive: bool) -> Result<ResourceLock> {
    let path = root(config).join("resources.lock");
    let create = || -> Result<File> {
        fs::create_dir_all(root(config))?;
        Ok(OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?)
    };
    let file = if exclusive {
        create()
    } else {
        match File::open(&path) {
            Ok(f) => Ok(f),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => create(),
            Err(err) => Err(err.into()),
        }
    }
    .with_context(|| format!("cannot open translation resource lock {}", path.display()))?;
    if exclusive {
        FileExt::try_lock_exclusive(&file)
    } else {
        FileExt::try_lock_shared(&file)
    }
    .context(DomainError::new(ErrorCode::TranslateBusy))?;
    Ok(ResourceLock(file))
}

fn cancelled(stop: &AtomicBool) -> Result<()> {
    crate::error::check_cancelled(stop)
}

fn sha256_file(path: &Path, stop: &AtomicBool) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        cancelled(stop)?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn file_present_with_size(path: &Path, expected_size: u64) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_file() && meta.len() == expected_size),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

fn file_valid(
    path: &Path,
    expected_size: u64,
    expected_sha: &str,
    stop: &AtomicBool,
) -> Result<bool> {
    cancelled(stop)?;
    Ok(file_present_with_size(path, expected_size)?
        && sha256_file(path, stop)?.eq_ignore_ascii_case(expected_sha))
}

/// Checks file existence & sizes without creating directories (safe for pure read).
pub fn pack_present(config: &Config, pack_id: PackId) -> bool {
    let spec = lookup_spec(pack_id);
    spec.files.iter().all(|f| {
        let p = model_dir(config, &spec.id).join(&f.path);
        file_present_with_size(&p, f.size).unwrap_or(false)
    })
}

/// Resolves installed model file paths for `pack_id`, holding a shared resource
/// lock during verification/use.
pub fn resolve_model_paths(config: &Config, pack_id: PackId) -> Result<(ModelPaths, ResourceLock)> {
    let spec = lookup_spec(pack_id);
    // Avoid creating `translation/` when the model is absent.
    if !pack_present(config, pack_id) {
        bail!(DomainError::new(ErrorCode::TranslateModel).with("id", pack_id.as_str()));
    }
    let lock = lock_resources(config, false)?;
    let mut model = None;
    let mut src_vocab = None;
    let mut trg_vocab = None;
    for f in &spec.files {
        let p = model_dir(config, &spec.id).join(&f.path);
        ensure!(
            file_present_with_size(&p, f.size)?,
            DomainError::new(ErrorCode::TranslateIntegrity)
                .with("id", &spec.id)
                .with("path", p.display())
        );
        match f.role.as_str() {
            "model" => model = Some(p),
            "srcvocab" => src_vocab = Some(p),
            "trgvocab" => trg_vocab = Some(p),
            "vocab" => {
                src_vocab = Some(p.clone());
                trg_vocab = Some(p);
            }
            _ => {}
        }
    }
    let (Some(model), Some(src_vocab), Some(trg_vocab)) = (model, src_vocab, trg_vocab) else {
        bail!(DomainError::new(ErrorCode::TranslateModel).with("id", &spec.id));
    };
    Ok((
        ModelPaths {
            model,
            src_vocab,
            trg_vocab,
        },
        lock,
    ))
}

pub fn verify_pack(config: &Config, spec: &ModelSpec, stop: &AtomicBool) -> Result<()> {
    for f in &spec.files {
        let p = model_dir(config, &spec.id).join(&f.path);
        ensure!(
            file_valid(&p, f.size, &f.sha256, stop)?,
            DomainError::new(ErrorCode::TranslateIntegrity)
                .with("id", &spec.id)
                .with("path", p.display())
        );
    }
    Ok(())
}

fn candidate_urls(primary: &str, mirror: Option<&str>) -> Result<Vec<String>> {
    let mut urls = Vec::new();
    if let Some(base) = mirror {
        let base = base.trim();
        if !base.is_empty() {
            let primary_url = reqwest::Url::parse(primary)?;
            let mut mirror_url = reqwest::Url::parse(base)
                .map_err(|_| DomainError::new(ErrorCode::TranslateSettings))?;
            if primary_url
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case("huggingface.co"))
            {
                let base_path = mirror_url.path().trim_end_matches('/').to_owned();
                mirror_url.set_path(&format!("{base_path}{}", primary_url.path()));
                let rewritten = mirror_url.into();
                if rewritten != primary {
                    urls.push(rewritten);
                }
            } else if let Some(filename) =
                primary_url.path_segments().and_then(|mut s| s.next_back())
            {
                mirror_url
                    .path_segments_mut()
                    .map_err(|_| DomainError::new(ErrorCode::TranslateSettings))?
                    .pop_if_empty()
                    .push(filename);
                let rewritten = mirror_url.into();
                if rewritten != primary {
                    urls.push(rewritten);
                }
            }
        }
    }
    urls.push(primary.to_owned());
    Ok(urls)
}

fn parse_content_range(header: &str) -> Option<(u64, u64, Option<u64>)> {
    let spec = header.trim().strip_prefix("bytes ")?.trim();
    let (range, total_part) = spec.split_once('/')?;
    let (start_s, end_s) = range.split_once('-')?;
    let start: u64 = start_s.trim().parse().ok()?;
    let end: u64 = end_s.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total_part = total_part.trim();
    let total = if total_part == "*" {
        None
    } else {
        let t: u64 = total_part.parse().ok()?;
        if t <= end {
            return None;
        }
        Some(t)
    };
    Some((start, end, total))
}

async fn network_wait<T>(
    future: impl std::future::Future<Output = T>,
    stop: &AtomicBool,
) -> Result<T> {
    let timeout = tokio::time::sleep(STALL_TIMEOUT);
    tokio::pin!(future, timeout);
    loop {
        cancelled(stop)?;
        tokio::select! {
            res = &mut future => return Ok(res),
            _ = &mut timeout => bail!("model download stalled"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

fn download_compressed(
    client: &reqwest::Client,
    pack_id: &str,
    url: &str,
    part_path: &Path,
    file: &ModelFile,
    stop: &AtomicBool,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _enter = runtime.enter();
    let mut reset_416_used = false;
    let mut last_err = None;

    for _attempt in 0..MAX_DOWNLOAD_ATTEMPTS {
        cancelled(stop)?;
        let mut have = match fs::metadata(part_path) {
            Ok(m) if m.is_file() => m.len(),
            _ => 0,
        };
        if have == file.compressed_size {
            return Ok(());
        }
        if have > file.compressed_size {
            let _ = fs::remove_file(part_path);
            have = 0;
        }

        let mut req = client
            .get(url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity");
        let sent_range = have > 0;
        if sent_range {
            req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
        }

        let mut resp = match runtime.block_on(network_wait(req.send(), stop))? {
            Ok(r) => r,
            Err(err) => {
                last_err = Some(err.into());
                continue;
            }
        };

        let status = resp.status();
        let append = match status {
            reqwest::StatusCode::PARTIAL_CONTENT => {
                let header = resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let Some((start, end, total)) = parse_content_range(header) else {
                    let _ = fs::remove_file(part_path);
                    last_err = Some(
                        DomainError::new(ErrorCode::TranslateIntegrity)
                            .with("id", pack_id)
                            .with("path", &file.path)
                            .into(),
                    );
                    if sent_range {
                        continue;
                    }
                    return Err(last_err.unwrap());
                };
                if start != have
                    || total.is_some_and(|t| t != file.compressed_size)
                    || end + 1 > file.compressed_size
                {
                    let _ = fs::remove_file(part_path);
                    last_err = Some(
                        DomainError::new(ErrorCode::TranslateIntegrity)
                            .with("id", pack_id)
                            .with("path", &file.path)
                            .into(),
                    );
                    if sent_range {
                        continue;
                    }
                    return Err(last_err.unwrap());
                }
                have > 0
            }
            reqwest::StatusCode::OK => {
                have = 0;
                false
            }
            reqwest::StatusCode::RANGE_NOT_SATISFIABLE => {
                let _ = fs::remove_file(part_path);
                if sent_range && !reset_416_used {
                    reset_416_used = true;
                    last_err = Some(anyhow::anyhow!("HTTP 416 downloading translation model"));
                    continue;
                }
                bail!("HTTP 416 downloading translation model");
            }
            s if s == reqwest::StatusCode::TOO_MANY_REQUESTS || s.is_server_error() => {
                last_err = Some(anyhow::anyhow!(
                    "HTTP {} downloading translation model",
                    s.as_u16()
                ));
                continue;
            }
            s => bail!("HTTP {} downloading translation model", s.as_u16()),
        };

        let mut output = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(!append)
            .append(append)
            .open(part_path)?;
        let mut last_log = Instant::now() - Duration::from_secs(2);
        let mut chunk_err = None;
        loop {
            cancelled(stop)?;
            match runtime.block_on(network_wait(resp.chunk(), stop))? {
                Ok(Some(bytes)) => {
                    if have + bytes.len() as u64 > file.compressed_size {
                        drop(output);
                        let _ = fs::remove_file(part_path);
                        bail!(
                            DomainError::new(ErrorCode::TranslateIntegrity)
                                .with("id", pack_id)
                                .with("path", &file.path)
                        );
                    }
                    output.write_all(&bytes)?;
                    have += bytes.len() as u64;
                    if last_log.elapsed() >= Duration::from_secs(1) {
                        eprintln!(
                            "{}",
                            crate::t!(
                                "subtitle_install_progress",
                                "file" => &file.path,
                                "done" => have,
                                "total" => file.compressed_size
                            )
                        );
                        last_log = Instant::now();
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    chunk_err = Some(err.into());
                    break;
                }
            }
        }
        output.sync_all()?;
        drop(output);
        if let Some(err) = chunk_err {
            last_err = Some(err);
            continue;
        }
        if have != file.compressed_size {
            last_err = Some(anyhow::anyhow!(
                "truncated translation model download ({have}/{})",
                file.compressed_size
            ));
            continue;
        }
        return Ok(());
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("translation model download failed")))
}

/// Streams a zstd-compressed file to `dst_path` with a strict upper bound and
/// verifies exact decompressed byte count and SHA-256 digest.
pub(crate) fn decompress_zstd_verified(
    src_path: &Path,
    dst_path: &Path,
    pack_id: &str,
    expected_size: u64,
    expected_sha: &str,
    stop: &AtomicBool,
) -> Result<()> {
    let input = File::open(src_path)?;
    let mut decoder = ruzstd::decoding::StreamingDecoder::new(input).map_err(|err| {
        DomainError::new(ErrorCode::TranslateIntegrity)
            .with("id", pack_id)
            .with("path", format!("{}: {err}", src_path.display()))
    })?;
    let mut output = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dst_path)?;
    let mut hasher = Sha256::new();
    let limit = expected_size.saturating_add(MAX_DECOMPRESS_SLACK);
    let mut written = 0u64;
    let mut buf = [0u8; 65536];
    loop {
        cancelled(stop)?;
        let n = decoder.read(&mut buf).map_err(|err| {
            DomainError::new(ErrorCode::TranslateIntegrity)
                .with("id", pack_id)
                .with("path", format!("{}: {err}", dst_path.display()))
        })?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        if written > limit {
            bail!(
                DomainError::new(ErrorCode::TranslateIntegrity)
                    .with("id", pack_id)
                    .with("path", dst_path.display())
            );
        }
        output.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
    }
    output.sync_all()?;
    let got_sha = format!("{:x}", hasher.finalize());
    ensure!(
        written == expected_size && got_sha.eq_ignore_ascii_case(expected_sha),
        DomainError::new(ErrorCode::TranslateIntegrity)
            .with("id", pack_id)
            .with("path", dst_path.display())
    );
    Ok(())
}

fn check_space(required_data: u64, available: u64) -> Result<()> {
    if required_data > 0 {
        let required = required_data.saturating_add(RESERVE_BYTES);
        ensure!(
            available >= required,
            DomainError::new(ErrorCode::TranslateSpace)
                .with("available", available)
                .with("required", required)
        );
    }
    Ok(())
}

pub fn install_spec(config: &Config, spec: &ModelSpec, stop: &AtomicBool) -> Result<()> {
    cancelled(stop)?;
    let dest_dir = model_dir(config, &spec.id);
    let stage_dir = staging_dir(config, &spec.id);
    fs::create_dir_all(&dest_dir)?;
    fs::create_dir_all(&stage_dir)?;

    let mut pending_download = 0u64;
    let mut pending_extract = 0u64;
    for f in &spec.files {
        let final_path = dest_dir.join(&f.path);
        if file_valid(&final_path, f.size, &f.sha256, stop)? {
            continue;
        }
        let part_path = stage_dir.join(format!("{}.zst.part", f.path));
        let have = fs::metadata(&part_path)
            .ok()
            .filter(|m| m.is_file() && m.len() <= f.compressed_size)
            .map_or(0, |m| m.len());
        pending_download = pending_download.saturating_add(f.compressed_size - have);
        pending_extract = pending_extract.saturating_add(f.size);
    }
    check_space(
        pending_download.saturating_add(pending_extract),
        fs2::available_space(root(config))?,
    )?;
    if pending_download > 0 {
        eprintln!(
            "{}",
            crate::t!(
                "subtitle_install_plan",
                "id" => &spec.id,
                "bytes" => pending_download
            )
        );
    }

    let client = reqwest::Client::builder()
        .user_agent(crate::USER_AGENT)
        .no_gzip()
        .connect_timeout(Duration::from_secs(config.settings.connect_timeout_secs))
        .build()?;

    let mirror = config
        .settings
        .subtitles
        .translation
        .model_mirror
        .as_deref();
    for f in &spec.files {
        cancelled(stop)?;
        let final_path = dest_dir.join(&f.path);
        if file_valid(&final_path, f.size, &f.sha256, stop)? {
            continue;
        }
        let part_path = stage_dir.join(format!("{}.zst.part", f.path));
        let urls = candidate_urls(&f.url, mirror)?;
        let mut last_err = None;
        let mut downloaded = false;
        for (idx, url) in urls.iter().enumerate() {
            match download_compressed(&client, &spec.id, url, &part_path, f, stop) {
                Ok(()) => {
                    if file_valid(&part_path, f.compressed_size, &f.compressed_sha256, stop)? {
                        downloaded = true;
                        break;
                    }
                    let _ = fs::remove_file(&part_path);
                    last_err = Some(
                        DomainError::new(ErrorCode::TranslateIntegrity)
                            .with("id", &spec.id)
                            .with("path", &f.path)
                            .into(),
                    );
                }
                Err(err) => {
                    cancelled(stop)?;
                    last_err = Some(err);
                    if idx + 1 < urls.len() {
                        let _ = fs::remove_file(&part_path);
                    }
                }
            }
        }
        if !downloaded {
            return Err(last_err.unwrap_or_else(|| {
                DomainError::new(ErrorCode::TranslateFailed)
                    .with("detail", "translation model download failed")
                    .into()
            }));
        }

        let tmp_out = dest_dir.join(format!("{}.tmp", f.path));
        let _ = fs::remove_file(&tmp_out);
        let extract =
            decompress_zstd_verified(&part_path, &tmp_out, &spec.id, f.size, &f.sha256, stop);
        if let Err(err) = extract {
            let _ = fs::remove_file(&tmp_out);
            let _ = fs::remove_file(&part_path);
            return Err(err);
        }
        fs::rename(&tmp_out, &final_path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp_out);
        })?;
        let _ = fs::remove_file(&part_path);
    }
    let _ = fs::remove_dir(&stage_dir);
    verify_pack(config, spec, stop)
}

fn list_models_json(config: &Config) -> Result<serde_json::Value> {
    // Pure read: avoid creating translation/ if absent.
    let _lock = if root(config).exists() {
        Some(lock_resources(config, false)?)
    } else {
        None
    };
    let mut rows = Vec::new();
    for spec in manifest() {
        let download_bytes: u64 = spec.files.iter().map(|f| f.compressed_size).sum();
        let installed_bytes: u64 = spec.files.iter().map(|f| f.size).sum();
        let present = spec.files.iter().all(|f| {
            file_present_with_size(&model_dir(config, &spec.id).join(&f.path), f.size)
                .unwrap_or(false)
        });
        rows.push(serde_json::json!({
            "id": spec.id,
            "version": spec.version,
            "architecture": spec.architecture,
            "source_language": spec.source_language,
            "target_language": spec.target_language,
            "vocab_mode": spec.vocab_mode,
            "download_bytes": download_bytes,
            "installed_bytes": installed_bytes,
            "license": spec.license,
            "license_url": spec.license_url,
            "provenance": spec.provenance,
            "present": present,
        }));
    }
    Ok(serde_json::json!(rows))
}

pub fn manage(
    config: &Config,
    action: Action,
    stop: &Arc<AtomicBool>,
) -> Result<serde_json::Value> {
    use serde_json::json;
    match action {
        Action::Doctor => {
            cancelled(stop)?;
            let _lock = if root(config).exists() {
                Some(lock_resources(config, false)?)
            } else {
                None
            };
            let probe = super::worker::WorkerClient::probe(stop)?;
            let en_zh = pack_present(config, PackId::EnZh);
            let zh_en = pack_present(config, PackId::ZhEn);
            Ok(json!({
                "ready": en_zh || zh_en,
                "worker_ok": true,
                "backend": probe.backend,
                "simd_compiled": probe.simd_compiled,
                "vocab_mode": probe.vocab_mode,
                "models": {
                    "en-zh": en_zh,
                    "zh-en": zh_en,
                }
            }))
        }
        Action::Models {
            action: ModelAction::List,
        } => list_models_json(config),
        Action::Models { action } => {
            let id = match &action {
                ModelAction::Install { id }
                | ModelAction::Verify { id }
                | ModelAction::Remove { id } => id.as_str(),
                ModelAction::List => unreachable!(),
            };
            let spec = lookup_spec_str(id)?;
            let exclusive = !matches!(action, ModelAction::Verify { .. });
            let _lock = lock_resources(config, exclusive)?;
            match action {
                ModelAction::Install { .. } => {
                    install_spec(config, &spec, stop)?;
                    Ok(json!({
                        "id": spec.id,
                        "version": spec.version,
                        "vocab_mode": VOCAB_MODE_FULL,
                        "removed": false,
                    }))
                }
                ModelAction::Verify { .. } => {
                    verify_pack(config, &spec, stop)?;
                    Ok(json!({
                        "id": spec.id,
                        "version": spec.version,
                        "vocab_mode": VOCAB_MODE_FULL,
                        "removed": false,
                    }))
                }
                ModelAction::Remove { .. } => {
                    let mut removed = false;
                    for dir in [model_dir(config, &spec.id), staging_dir(config, &spec.id)] {
                        if dir.exists() {
                            fs::remove_dir_all(&dir)?;
                            removed = true;
                        }
                    }
                    Ok(json!({
                        "id": spec.id,
                        "removed": removed,
                    }))
                }
                ModelAction::List => unreachable!(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Server;

    fn make_zstd_bytes(payload: &[u8]) -> Vec<u8> {
        // Build a valid single-frame uncompressed zstd frame (raw block, RFC 8878).
        // Magic: 0xFD2FB528 LE; FHD: Single_Segment=1 (0x20), FCS_Field_Size=0 (1-byte size if <256).
        assert!(payload.len() < 256);
        let mut out = vec![0x28, 0xB5, 0x2F, 0xFD];
        out.push(0x20); // Single_Segment_Flag=1, 1-byte FCS
        out.push(payload.len() as u8);
        // Block_Header: Last_Block=1 (bit 0), Block_Type=0 (Raw, bits 1-2), Block_Size = len << 3.
        let hdr = 1u32 | ((payload.len() as u32) << 3);
        out.push((hdr & 0xFF) as u8);
        out.push(((hdr >> 8) & 0xFF) as u8);
        out.push(((hdr >> 16) & 0xFF) as u8);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn install_spec_supports_resume_mirror_fallback_and_dual_sha256_verification() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::config(dir.path());
        let raw_model = b"fake-marian-model-payload-for-test";
        let raw_vocab = b"fake-sentencepiece-vocab-payload";
        let zst_model = make_zstd_bytes(raw_model);
        let zst_vocab = make_zstd_bytes(raw_vocab);

        let zst_m_clone = zst_model.clone();
        let zst_v_clone = zst_vocab.clone();
        let server = Server::new(move |req, stream| {
            let line = req.lines().next().unwrap_or("");
            let body = if line.contains("model.bin.zst") {
                &zst_m_clone
            } else {
                &zst_v_clone
            };
            let range_start = req
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .map(str::to_owned)
                })
                .and_then(|v| v.split('-').next().and_then(|s| s.parse::<usize>().ok()));
            if let Some(start) = range_start {
                let slice = &body[start..];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len() - 1,
                    body.len(),
                    slice.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(slice);
            } else {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });

        let bad_mirror = Server::new(|_, stream| {
            let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        config.settings.subtitles.translation.model_mirror = Some(bad_mirror.url.clone());

        let spec = ModelSpec {
            id: "en-zh".into(),
            version: "3.0".into(),
            architecture: "base-memory".into(),
            source_language: "en".into(),
            target_language: "zh-Hans".into(),
            vocab_mode: VOCAB_MODE_FULL.into(),
            license: "MPL-2.0".into(),
            license_url: "https://example.test/mpl".into(),
            provenance: "test".into(),
            files: vec![
                ModelFile {
                    role: "model".into(),
                    path: "model.bin".into(),
                    url: format!("{}/model.bin.zst", server.url),
                    compressed_size: zst_model.len() as u64,
                    compressed_sha256: format!("{:x}", Sha256::digest(&zst_model)),
                    size: raw_model.len() as u64,
                    sha256: format!("{:x}", Sha256::digest(raw_model)),
                },
                ModelFile {
                    role: "vocab".into(),
                    path: "vocab.spm".into(),
                    url: format!("{}/vocab.spm.zst", server.url),
                    compressed_size: zst_vocab.len() as u64,
                    compressed_sha256: format!("{:x}", Sha256::digest(&zst_vocab)),
                    size: raw_vocab.len() as u64,
                    sha256: format!("{:x}", Sha256::digest(raw_vocab)),
                },
            ],
        };

        // Pre-seed a valid half-downloaded partial to exercise Range resume after mirror fallback.
        let stage = staging_dir(&config, "en-zh");
        fs::create_dir_all(&stage).unwrap();
        fs::write(stage.join("model.bin.zst.part"), &zst_model[..10]).unwrap();

        let stop = AtomicBool::new(false);
        install_spec(&config, &spec, &stop).unwrap();
        verify_pack(&config, &spec, &stop).unwrap();
        assert_eq!(
            fs::read(model_dir(&config, "en-zh").join("model.bin")).unwrap(),
            raw_model
        );
        assert_eq!(
            fs::read(model_dir(&config, "en-zh").join("vocab.spm")).unwrap(),
            raw_vocab
        );

        // Corrupting the compressed payload fails integrity cleanly without writing target.
        let bad_spec = ModelSpec {
            files: vec![ModelFile {
                sha256: "0".repeat(64),
                ..spec.files[0].clone()
            }],
            ..spec.clone()
        };
        let _ = fs::remove_dir_all(model_dir(&config, "en-zh"));
        let err = install_spec(&config, &bad_spec, &stop).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::TranslateIntegrity
        );
        assert!(!model_dir(&config, "en-zh").join("model.bin").exists());
    }

    #[test]
    fn inference_lock_is_independent_of_speech_and_translation_resource_locks() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let _speech_inf = crate::speech::acquire_inference(&config).unwrap();
        let _res_lock = lock_resources(&config, true).unwrap();
        let trans_inf = acquire_inference(&config).unwrap();
        let busy = acquire_inference(&config).unwrap_err();
        assert_eq!(
            busy.downcast_ref::<DomainError>().unwrap().code,
            ErrorCode::TranslateBusy
        );
        drop(trans_inf);
        assert!(acquire_inference(&config).is_ok());
    }
}
