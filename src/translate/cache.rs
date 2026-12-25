//! Incremental, cross-process-safe SQLite translation cache under
//! `<data_dir>/translation/cache.sqlite3`.
//!
//! Guarantees:
//! - Pure reads never create the database file or `translation/` directory.
//! - Media fingerprints hash URLs/paths (never persisting plaintext remote URLs
//!   or local filesystem paths).
//! - Each `(item_kind, item_hash)` tracks a monotonic `epoch`, `media_fingerprint`,
//!   and `source_version` inside `IMMEDIATE` transactions so concurrent CLI/TUI
//!   writers never lose updates and stale workers cannot write back after
//!   deletion or transcript replacement.
use super::{PackId, VOCAB_MODE_FULL, models};
use crate::config::Config;
use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SCHEMA_VERSION: &str = "1";

pub fn db_path(config: &Config) -> PathBuf {
    models::root(config).join("cache.sqlite3")
}

pub(crate) fn sha256_hex(input: &[u8]) -> String {
    format!("{:x}", Sha256::digest(input))
}

pub fn item_hash(item_id: &str) -> String {
    sha256_hex(item_id.as_bytes())
}

/// Sanitized episode media fingerprint (remote URL hashed with SHA-256).
pub fn episode_media_fingerprint(episode: &crate::podcast::Episode) -> String {
    let url_hash = sha256_hex(episode.url.trim().as_bytes());
    format!(
        "ep:sha256:{url_hash}|{}|{}",
        episode.bytes.map_or_else(|| "-".into(), |b| b.to_string()),
        episode
            .duration_ms
            .map_or_else(|| "-".into(), |d| d.to_string())
    )
}

/// Sanitized recording media fingerprint (local path hashed with SHA-256).
pub fn recording_media_fingerprint(
    path: &str,
    size_bytes: u64,
    stamp_token: Option<&str>,
) -> String {
    let path_hash = sha256_hex(path.as_bytes());
    format!(
        "rec:sha256:{path_hash}|{size_bytes}|{}",
        stamp_token.unwrap_or("-")
    )
}

pub fn source_version_tag(source: &str, language: Option<&str>, revision_hint: &str) -> String {
    let lang = language.unwrap_or("-");
    let hint_hash = sha256_hex(revision_hint.as_bytes());
    format!("{source}:{lang}:{}", &hint_hash[..16])
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn open_readonly(config: &Config) -> Result<Option<Connection>> {
    let path = db_path(config);
    if !path.exists() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(2))?;
    Ok(Some(conn))
}

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_POLL: Duration = Duration::from_millis(25);

/// Retry a whole write attempt so callers can release their locks between
/// attempts. Never retry the inference itself.
pub(crate) fn retry_write<T>(
    stop: &AtomicBool,
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    let started = std::time::Instant::now();
    loop {
        crate::error::check_cancelled(stop)?;
        match attempt() {
            Err(err) if crate::store::Store::is_busy(&err) => {
                crate::error::check_cancelled(stop)?;
                if started.elapsed() >= WRITE_TIMEOUT {
                    anyhow::bail!(crate::error::DomainError::new(
                        crate::error::ErrorCode::TranslateBusy
                    ));
                }
                std::thread::sleep(WRITE_POLL);
            }
            result => return result,
        }
    }
}

fn open_readwrite(config: &Config, timeout: Duration) -> Result<Connection> {
    let path = db_path(config);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(timeout)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS cache_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS translation_items (
            item_kind TEXT NOT NULL,
            item_hash TEXT NOT NULL,
            media_fingerprint TEXT NOT NULL,
            source_version TEXT NOT NULL,
            epoch INTEGER NOT NULL DEFAULT 1,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (item_kind, item_hash)
         );
         CREATE TABLE IF NOT EXISTS translation_entries (
            item_kind TEXT NOT NULL,
            item_hash TEXT NOT NULL,
            media_fingerprint TEXT NOT NULL,
            pack_id TEXT NOT NULL,
            model_version TEXT NOT NULL,
            vocab_mode TEXT NOT NULL,
            cue_key TEXT NOT NULL,
            translated_text TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (item_kind, item_hash, media_fingerprint, pack_id, model_version, vocab_mode, cue_key)
         );",
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO cache_meta (key, value) VALUES ('schema_version', ?1)",
        params![SCHEMA_VERSION],
    )?;
    Ok(conn)
}

/// Pure-read lookup of cached translations for `(item_kind, item_id, media_fingerprint, pack_id)`.
/// Never creates `cache.sqlite3` or the `translation/` directory.
pub fn load_entries(
    config: &Config,
    item_kind: &str,
    item_id: &str,
    media_fingerprint: &str,
    source_version: Option<&str>,
    pack_id: PackId,
) -> Result<HashMap<String, String>> {
    let Some(conn) = open_readonly(config)? else {
        return Ok(HashMap::new());
    };
    let hash = item_hash(item_id);
    let item_row: Option<(String, String)> = conn
        .query_row(
            "SELECT media_fingerprint, source_version FROM translation_items WHERE item_kind = ?1 AND item_hash = ?2",
            params![item_kind, hash],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((stored_fp, stored_sv)) = item_row else {
        return Ok(HashMap::new());
    };
    if stored_fp != media_fingerprint {
        return Ok(HashMap::new());
    }
    if let Some(expected_sv) = source_version
        && stored_sv != expected_sv
    {
        return Ok(HashMap::new());
    }
    let model_version = models::lookup_spec(pack_id).version;
    let mut stmt = conn.prepare(
        "SELECT cue_key, translated_text FROM translation_entries
         WHERE item_kind = ?1 AND item_hash = ?2 AND media_fingerprint = ?3
           AND pack_id = ?4 AND model_version = ?5 AND vocab_mode = ?6",
    )?;
    let rows = stmt.query_map(
        params![
            item_kind,
            hash,
            media_fingerprint,
            pack_id.as_str(),
            model_version,
            VOCAB_MODE_FULL
        ],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )?;
    let mut out = HashMap::new();
    for row in rows {
        let (k, v) = row?;
        if !k.is_empty()
            && let Some(cleaned) = super::clean_translation_text(&v)
        {
            out.insert(k, cleaned);
        }
    }
    Ok(out)
}

/// Pure-read lookup of cached translations strictly for the requested `keys`
/// (chunked `IN (...)` queries), avoiding whole-episode scans on paginated CLI
/// reads. Never creates `cache.sqlite3` or the `translation/` directory.
#[allow(clippy::too_many_arguments)]
pub fn load_entries_for_keys(
    config: &Config,
    item_kind: &str,
    item_id: &str,
    media_fingerprint: &str,
    source_version: Option<&str>,
    pack_id: PackId,
    keys: &[&str],
) -> Result<HashMap<String, String>> {
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let Some(conn) = open_readonly(config)? else {
        return Ok(HashMap::new());
    };
    let hash = item_hash(item_id);
    let item_row: Option<(String, String)> = conn
        .query_row(
            "SELECT media_fingerprint, source_version FROM translation_items WHERE item_kind = ?1 AND item_hash = ?2",
            params![item_kind, hash],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((stored_fp, stored_sv)) = item_row else {
        return Ok(HashMap::new());
    };
    if stored_fp != media_fingerprint {
        return Ok(HashMap::new());
    }
    if let Some(expected_sv) = source_version
        && stored_sv != expected_sv
    {
        return Ok(HashMap::new());
    }
    let mut unique: Vec<&str> = Vec::with_capacity(keys.len());
    let mut seen = std::collections::HashSet::with_capacity(keys.len());
    for &k in keys {
        if !k.is_empty() && seen.insert(k) {
            unique.push(k);
        }
    }
    if unique.is_empty() {
        return Ok(HashMap::new());
    }
    let model_version = models::lookup_spec(pack_id).version;
    let mut out = HashMap::with_capacity(unique.len());
    for chunk in unique.chunks(400) {
        let placeholders = (0..chunk.len())
            .map(|i| format!("?{}", i + 7))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT cue_key, translated_text FROM translation_entries
             WHERE item_kind = ?1 AND item_hash = ?2 AND media_fingerprint = ?3
               AND pack_id = ?4 AND model_version = ?5 AND vocab_mode = ?6
               AND cue_key IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bind: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(6 + chunk.len());
        let pack_s = pack_id.as_str();
        let vocab_s = VOCAB_MODE_FULL;
        bind.push(&item_kind);
        bind.push(&hash);
        bind.push(&media_fingerprint);
        bind.push(&pack_s);
        bind.push(&model_version);
        bind.push(&vocab_s);
        for k in chunk {
            bind.push(k);
        }
        let rows = stmt.query_map(bind.as_slice(), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (k, v) = row?;
            if !k.is_empty()
                && let Some(cleaned) = super::clean_translation_text(&v)
            {
                out.insert(k, cleaned);
            }
        }
    }
    Ok(out)
}

/// Ensures `(item_kind, item_id)` is registered with `(media_fingerprint, source_version)`
/// and returns its monotonic write epoch. If media or source version changed,
/// purges stale entries and increments epoch atomically.
pub fn prepare_item(
    config: &Config,
    item_kind: &str,
    item_id: &str,
    media_fingerprint: &str,
    source_version: &str,
) -> Result<i64> {
    let stop = AtomicBool::new(false);
    retry_write(&stop, || {
        try_prepare_item(
            config,
            item_kind,
            item_id,
            media_fingerprint,
            source_version,
            &stop,
        )
    })
}

pub(crate) fn try_prepare_item(
    config: &Config,
    item_kind: &str,
    item_id: &str,
    media_fingerprint: &str,
    source_version: &str,
    stop: &AtomicBool,
) -> Result<i64> {
    crate::error::check_cancelled(stop)?;
    let mut conn = open_readwrite(config, WRITE_POLL)?;
    let hash = item_hash(item_id);
    let now = now_secs();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::error::check_cancelled(stop)?;
    let existing: Option<(String, String, i64)> = tx
        .query_row(
            "SELECT media_fingerprint, source_version, epoch FROM translation_items WHERE item_kind = ?1 AND item_hash = ?2",
            params![item_kind, hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let epoch = match existing {
        Some((fp, sv, ep)) if fp == media_fingerprint && sv == source_version => ep,
        Some((_, _, ep)) => {
            let next = ep.saturating_add(1);
            tx.execute(
                "DELETE FROM translation_entries WHERE item_kind = ?1 AND item_hash = ?2",
                params![item_kind, hash],
            )?;
            tx.execute(
                "UPDATE translation_items SET media_fingerprint = ?3, source_version = ?4, epoch = ?5, updated_at = ?6
                 WHERE item_kind = ?1 AND item_hash = ?2",
                params![item_kind, hash, media_fingerprint, source_version, next, now],
            )?;
            next
        }
        None => {
            tx.execute(
                "INSERT INTO translation_items (item_kind, item_hash, media_fingerprint, source_version, epoch, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                params![item_kind, hash, media_fingerprint, source_version, now],
            )?;
            1
        }
    };
    crate::error::check_cancelled(stop)?;
    tx.commit()?;
    Ok(epoch)
}

/// Incrementally upserts translated cues inside an `IMMEDIATE` transaction,
/// aborting cleanly (`Ok(false)`) if the item was deleted, replaced, or bumped
/// to a newer epoch since `expected_epoch`.
#[allow(clippy::too_many_arguments)]
pub fn upsert_entries(
    config: &Config,
    item_kind: &str,
    item_id: &str,
    media_fingerprint: &str,
    source_version: &str,
    expected_epoch: i64,
    pack_id: PackId,
    entries: &[(String, String)],
) -> Result<bool> {
    upsert_entries_cancellable(
        config,
        item_kind,
        item_id,
        media_fingerprint,
        source_version,
        expected_epoch,
        pack_id,
        entries,
        &AtomicBool::new(false),
        || Ok(()),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn upsert_entries_cancellable(
    config: &Config,
    item_kind: &str,
    item_id: &str,
    media_fingerprint: &str,
    source_version: &str,
    expected_epoch: i64,
    pack_id: PackId,
    entries: &[(String, String)],
    stop: &AtomicBool,
    mut verify: impl FnMut() -> Result<()>,
) -> Result<bool> {
    if entries.is_empty() {
        return Ok(true);
    }
    retry_write(stop, || {
        let mut conn = open_readwrite(config, WRITE_POLL)?;
        // Recheck after a contended open and before taking the write transaction.
        verify()?;
        let hash = item_hash(item_id);
        let model_version = models::lookup_spec(pack_id).version;
        let now = now_secs();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<(String, String, i64)> = tx
        .query_row(
            "SELECT media_fingerprint, source_version, epoch FROM translation_items WHERE item_kind = ?1 AND item_hash = ?2",
            params![item_kind, hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
        let Some((fp, sv, ep)) = current else {
            return Ok(false);
        };
        if fp != media_fingerprint || sv != source_version || ep != expected_epoch {
            return Ok(false);
        }
        {
            let mut stmt = tx.prepare(
            "INSERT INTO translation_entries
             (item_kind, item_hash, media_fingerprint, pack_id, model_version, vocab_mode, cue_key, translated_text, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(item_kind, item_hash, media_fingerprint, pack_id, model_version, vocab_mode, cue_key)
             DO UPDATE SET translated_text = excluded.translated_text, updated_at = excluded.updated_at",
        )?;
            for (cue_key, translated) in entries {
                if cue_key.is_empty() {
                    continue;
                }
                let Some(cleaned) = super::clean_translation_text(translated) else {
                    continue;
                };
                stmt.execute(params![
                    item_kind,
                    hash,
                    media_fingerprint,
                    pack_id.as_str(),
                    model_version,
                    VOCAB_MODE_FULL,
                    cue_key,
                    cleaned,
                    now
                ])?;
            }
        }
        crate::error::check_cancelled(stop)?;
        tx.commit()?;
        Ok(true)
    })
}

/// Invalidates all cached translations for `(item_kind, item_id)` and advances
/// its epoch so any concurrent writer holding an older epoch cannot write back
/// stale translations. No-op when `cache.sqlite3` does not exist.
pub fn invalidate_item(config: &Config, item_kind: &str, item_id: &str) -> Result<()> {
    if !db_path(config).exists() {
        return Ok(());
    }
    let mut conn = open_readwrite(config, WRITE_TIMEOUT)?;
    let hash = item_hash(item_id);
    let now = now_secs();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM translation_entries WHERE item_kind = ?1 AND item_hash = ?2",
        params![item_kind, hash],
    )?;
    let existing: Option<i64> = tx
        .query_row(
            "SELECT epoch FROM translation_items WHERE item_kind = ?1 AND item_hash = ?2",
            params![item_kind, hash],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(ep) = existing {
        tx.execute(
            "UPDATE translation_items SET media_fingerprint = '', source_version = '__invalidated__', epoch = ?3, updated_at = ?4
             WHERE item_kind = ?1 AND item_hash = ?2",
            params![item_kind, hash, ep.saturating_add(1), now],
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_read_never_creates_db_and_concurrent_upserts_do_not_lose_updates() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let ep = crate::podcast::Episode {
            id: "ep-1".into(),
            url: "https://cdn.example.test/private?token=secret-abc".into(),
            bytes: Some(1234),
            duration_ms: Some(60_000),
            ..Default::default()
        };
        let fp = episode_media_fingerprint(&ep);
        assert!(!fp.contains("secret-abc"));
        assert!(!fp.contains("cdn.example.test"));

        // Pure read on absent DB returns empty without creating files or dirs.
        let empty = load_entries(&config, "episode", &ep.id, &fp, None, PackId::EnZh).unwrap();
        assert!(empty.is_empty());
        assert!(!models::root(&config).exists());

        // Two writers prepare the same item and upsert disjoint cues without losing updates.
        let sv = source_version_tag("feed", Some("en"), "v1");
        let epoch_a = prepare_item(&config, "episode", &ep.id, &fp, &sv).unwrap();
        let epoch_b = prepare_item(&config, "episode", &ep.id, &fp, &sv).unwrap();
        assert_eq!(epoch_a, epoch_b);

        assert!(
            upsert_entries(
                &config,
                "episode",
                &ep.id,
                &fp,
                &sv,
                epoch_a,
                PackId::EnZh,
                &[("k1".into(), "第一句".into())],
            )
            .unwrap()
        );
        assert!(
            upsert_entries(
                &config,
                "episode",
                &ep.id,
                &fp,
                &sv,
                epoch_b,
                PackId::EnZh,
                &[("k2".into(), "第二句".into())],
            )
            .unwrap()
        );

        let loaded =
            load_entries(&config, "episode", &ep.id, &fp, Some(&sv), PackId::EnZh).unwrap();
        assert_eq!(loaded.get("k1").map(String::as_str), Some("第一句"));
        assert_eq!(loaded.get("k2").map(String::as_str), Some("第二句"));

        // Per-page key lookup returns strictly the requested keys without scanning unrelated ones.
        let page_only = load_entries_for_keys(
            &config,
            "episode",
            &ep.id,
            &fp,
            Some(&sv),
            PackId::EnZh,
            &["k2", "missing"],
        )
        .unwrap();
        assert_eq!(page_only.len(), 1);
        assert_eq!(page_only.get("k2").map(String::as_str), Some("第二句"));

        // Invalidation clears entries and blocks stale writers holding the old epoch.
        invalidate_item(&config, "episode", &ep.id).unwrap();
        assert!(
            !upsert_entries(
                &config,
                "episode",
                &ep.id,
                &fp,
                &sv,
                epoch_a,
                PackId::EnZh,
                &[("k3".into(), "过期写回".into())],
            )
            .unwrap()
        );
        assert!(
            load_entries(&config, "episode", &ep.id, &fp, Some(&sv), PackId::EnZh)
                .unwrap()
                .is_empty()
        );
    }
}
