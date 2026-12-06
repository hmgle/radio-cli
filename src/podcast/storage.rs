use super::*;
use crate::store::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

const EPISODE_NEWEST_ORDER: &str = "CASE WHEN json_valid(json) THEN json_extract(json,'$.published') END DESC,
    CASE WHEN json_valid(json) THEN COALESCE(json_extract(json,'$.source_order'),legacy_order) END,id";
pub(super) const EPISODE_NEWEST_ORDER_E: &str = "CASE WHEN json_valid(e.json) THEN json_extract(e.json,'$.published') END DESC,
    CASE WHEN json_valid(e.json) THEN COALESCE(json_extract(e.json,'$.source_order'),e.legacy_order) END,e.id";

fn episode_page_sql() -> String {
    format!(
        "SELECT e.json,p.position_ms,p.duration_ms,p.completed FROM podcast_episodes e
         LEFT JOIN podcast_progress p ON p.episode_id=e.id WHERE e.feed_id=?1
         AND (?2='' OR instr(podcast_lower(json_extract(e.json,'$.title')),?2)>0)
         ORDER BY {EPISODE_NEWEST_ORDER} LIMIT ?3 OFFSET ?4",
    )
}

fn read_episode_rows(
    stmt: &mut rusqlite::Statement<'_>,
    parameters: impl rusqlite::Params,
) -> Result<Vec<Episode>> {
    let mut rows = stmt.query(parameters)?;
    let mut episodes = Vec::new();
    while let Some(row) = rows.next()? {
        episodes.push(episode_from_row(row)?);
    }
    Ok(episodes)
}

fn resolve_unique_id(ids: Vec<String>) -> Result<String> {
    match ids.as_slice() {
        [id] => Ok(id.clone()),
        [] => Err(error(crate::t!("podcast_not_found"))),
        _ => Err(error(&format!(
            "{}: {}",
            crate::t!("podcast_ambiguous"),
            ids.join(", ")
        ))),
    }
}

pub(super) fn episode_from_row(row: &rusqlite::Row<'_>) -> Result<Episode> {
    let mut episode: Episode = serde_json::from_str(&row.get::<_, String>(0)?)?;
    if let Some(position) = row.get::<_, Option<u64>>(1)? {
        episode.position_ms = position;
        episode.observed_duration_ms = row.get(2)?;
        episode.completed = row.get(3)?;
    }
    Ok(episode)
}

pub(crate) fn register_functions(conn: &rusqlite::Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;

    conn.create_scalar_function(
        "podcast_lower",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| Ok(context.get::<String>(0)?.to_lowercase()),
    )?;
    Ok(())
}

pub(super) fn register_download_availability(
    conn: &rusqlite::Connection,
    files: std::sync::Arc<super::download_files::DownloadFiles>,
) -> Result<()> {
    use rusqlite::{Error, functions::FunctionFlags};

    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct DownloadCheck {
        state: String,
        url: String,
        media: Option<EpisodeMedia>,
        path: String,
    }

    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct EpisodeCheck {
        url: String,
        bytes: Option<u64>,
        duration_ms: Option<u64>,
    }

    // Availability also depends on the filesystem, so this function is not deterministic.
    conn.create_scalar_function(
        "podcast_download_available",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY,
        move |context| {
            let Some(download) = context.get::<Option<String>>(0)? else {
                return Ok(false);
            };
            let d: DownloadCheck = serde_json::from_str(&download)
                .map_err(|e| Error::UserFunctionError(Box::new(e)))?;
            if d.state != "complete" {
                return Ok(false);
            }
            let Some(media) = d.media else {
                return Ok(false);
            };
            let episode = context.get::<String>(1)?;
            let e: EpisodeCheck = serde_json::from_str(&episode)
                .map_err(|e| Error::UserFunctionError(Box::new(e)))?;
            Ok(d.url == e.url
                && media.url == e.url
                && media.bytes == e.bytes
                && media.duration_ms == e.duration_ms
                && files.observed_file(&d.path))
        },
    )?;
    Ok(())
}

pub(crate) fn migrate(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS podcast_feeds(id TEXT PRIMARY KEY,url TEXT NOT NULL UNIQUE,subscribed INTEGER NOT NULL,json TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS podcast_aliases(url TEXT PRIMARY KEY,feed_id TEXT NOT NULL REFERENCES podcast_feeds(id));
    CREATE TABLE IF NOT EXISTS podcast_episodes(id TEXT PRIMARY KEY,feed_id TEXT NOT NULL REFERENCES podcast_feeds(id),identity TEXT NOT NULL,json TEXT NOT NULL,UNIQUE(feed_id,identity));
    CREATE TABLE IF NOT EXISTS podcast_progress(episode_id TEXT PRIMARY KEY REFERENCES podcast_episodes(id),position_ms INTEGER NOT NULL,duration_ms INTEGER,completed INTEGER NOT NULL,updated_at TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS podcast_history(id INTEGER PRIMARY KEY,episode_id TEXT NOT NULL REFERENCES podcast_episodes(id),played_at TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS podcast_downloads(episode_id TEXT PRIMARY KEY REFERENCES podcast_episodes(id),json TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS podcast_queue(episode_id TEXT PRIMARY KEY REFERENCES podcast_episodes(id),position INTEGER NOT NULL);
    CREATE INDEX IF NOT EXISTS podcast_feed_episodes ON podcast_episodes(feed_id);")?;
    Ok(())
}

pub(crate) fn migrate_library(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS podcast_bookmarks(id TEXT PRIMARY KEY,episode_id TEXT NOT NULL REFERENCES podcast_episodes(id),position_ms INTEGER NOT NULL,note TEXT NOT NULL);
    CREATE INDEX IF NOT EXISTS podcast_bookmark_episode ON podcast_bookmarks(episode_id,position_ms);
    CREATE TABLE IF NOT EXISTS podcast_saved(episode_id TEXT PRIMARY KEY REFERENCES podcast_episodes(id));
    CREATE TABLE IF NOT EXISTS podcast_inbox(episode_id TEXT PRIMARY KEY REFERENCES podcast_episodes(id));")?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS podcast_revision(n INTEGER NOT NULL); INSERT INTO podcast_revision SELECT 0 WHERE NOT EXISTS(SELECT 1 FROM podcast_revision);
        CREATE INDEX IF NOT EXISTS podcast_history_episode ON podcast_history(episode_id,played_at DESC);")?;
    for table in [
        "podcast_feeds",
        "podcast_episodes",
        "podcast_progress",
        "podcast_downloads",
        "podcast_queue",
        "podcast_saved",
        "podcast_inbox",
        "podcast_bookmarks",
        "podcast_history",
    ] {
        for operation in ["INSERT", "UPDATE", "DELETE"] {
            conn.execute_batch(&format!("CREATE TRIGGER IF NOT EXISTS changed_{table}_{operation} AFTER {operation} ON {table} BEGIN UPDATE podcast_revision SET n=n+1; END;"))?;
        }
    }
    Ok(())
}

pub(crate) fn migrate_episode_order(conn: &rusqlite::Connection) -> Result<()> {
    // A rowid cannot appear in an index expression. Save the old fallback for
    // episodes without a source position so existing pages keep their order.
    conn.execute_batch(&format!(
        "DROP INDEX IF EXISTS podcast_episode_dates;
         ALTER TABLE podcast_episodes ADD COLUMN legacy_order INTEGER;
         UPDATE podcast_episodes SET legacy_order=rowid
         WHERE CASE WHEN json_valid(json) THEN json_extract(json,'$.source_order') IS NULL END;
         CREATE INDEX podcast_episode_dates ON podcast_episodes(feed_id,{EPISODE_NEWEST_ORDER});"
    ))?;
    Ok(())
}

impl Store {
    pub fn podcast_settings(&self, id: &str) -> Result<ShowSettings> {
        let id = self.podcast_feed_id(id)?;
        Ok(self
            .meta(&format!("podcast_settings:{id}"))?
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default())
    }
    pub fn podcast_revision(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT n FROM podcast_revision", [], |r| r.get(0))?)
    }
    pub fn podcast_feeds(&self) -> Result<Vec<Feed>> {
        let mut stmt = self.conn.prepare("SELECT json FROM podcast_feeds WHERE subscribed=1 ORDER BY json_extract(json,'$.title'),id")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    pub fn podcast_feed_id(&self, value: &str) -> Result<String> {
        let exact: bool = self
            .conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM podcast_feeds WHERE id=?1)")?
            .query_row([value], |r| r.get(0))?;
        if exact {
            return Ok(value.into());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM podcast_feeds WHERE json_extract(json,'$.title')=?1 ORDER BY id",
        )?;
        let ids = stmt
            .query_map([value], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        resolve_unique_id(ids)
    }
    pub(super) fn podcast_subscribed_urls(
        &self,
    ) -> Result<std::collections::HashMap<String, String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT url,id FROM podcast_feeds WHERE subscribed=1
             UNION ALL
             SELECT a.url,f.id FROM podcast_aliases a
             JOIN podcast_feeds f ON f.id=a.feed_id WHERE f.subscribed=1",
        )?;
        let mut map = std::collections::HashMap::new();
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (url, id) = row?;
            map.entry(url).or_insert(id);
        }
        Ok(map)
    }
    pub(super) fn podcast_feeds_page_details(
        &self,
        query: &str,
        page: &crate::model::Page,
    ) -> Result<(Vec<serde_json::Value>, usize)> {
        let query = query.to_lowercase();
        let mut stmt = self.conn.prepare_cached(
            "SELECT f.json, COALESCE(u.unplayed, 0), m.value
             FROM podcast_feeds f
             LEFT JOIN (
                 SELECT e.feed_id, count(*) AS unplayed
                 FROM podcast_episodes e
                 LEFT JOIN podcast_progress p ON p.episode_id=e.id
                 WHERE COALESCE(p.completed,0)=0
                 GROUP BY e.feed_id
             ) u ON u.feed_id=f.id
             LEFT JOIN meta m ON m.key='podcast_settings:'||f.id
             WHERE f.subscribed=1
               AND (?1='' OR instr(podcast_lower(json_extract(f.json,'$.title')),?1)>0)
             ORDER BY json_extract(f.json,'$.title'),f.id",
        )?;
        let all_rows = stmt
            .query_map([&query], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, usize>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let total = all_rows.len();
        let limit = if page.all {
            total
        } else {
            usize::from(page.limit)
        };
        let mut rows = Vec::with_capacity(limit.min(total.saturating_sub(page.offset)));
        for (feed_json, unplayed, settings_json) in
            all_rows.into_iter().skip(page.offset).take(limit)
        {
            let feed: Feed = serde_json::from_str(&feed_json)?;
            let settings: ShowSettings = settings_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let mut value = serde_json::json!(feed);
            value["unplayed_count"] = serde_json::json!(unplayed);
            value["sort"] = serde_json::json!(settings.sort);
            rows.push(value);
        }
        Ok((rows, total))
    }
    pub(super) fn podcast_episodes_details_page(
        &self,
        id: &str,
        query: &str,
        page: &crate::model::Page,
        is_file: impl Fn(&str) -> bool,
    ) -> Result<(String, Vec<serde_json::Value>, usize)> {
        let resolved = self.podcast_feed_id(id)?;
        let query = query.to_lowercase();
        let feed = self.podcast_feed(&resolved)?;
        let total: usize = self
            .conn
            .prepare_cached(
                "SELECT count(*) FROM podcast_episodes WHERE feed_id=?1
                 AND (?2='' OR instr(podcast_lower(json_extract(json,'$.title')),?2)>0)",
            )?
            .query_row(params![&feed.id, &query], |r| r.get(0))?;
        let sql = format!(
            "SELECT e.json,p.position_ms,p.duration_ms,p.completed,
                    s.episode_id IS NOT NULL,
                    EXISTS(SELECT 1 FROM podcast_queue q WHERE q.episode_id=e.id),
                    d.json
             FROM podcast_episodes e
             LEFT JOIN podcast_progress p ON p.episode_id=e.id
             LEFT JOIN podcast_saved s ON s.episode_id=e.id
             LEFT JOIN podcast_downloads d ON d.episode_id=e.id
             WHERE e.feed_id=?1
               AND (?2='' OR instr(podcast_lower(json_extract(e.json,'$.title')),?2)>0)
             ORDER BY {EPISODE_NEWEST_ORDER_E} LIMIT ?3 OFFSET ?4"
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(params![
            &feed.id,
            &query,
            if page.all { -1 } else { i64::from(page.limit) },
            page.offset.min(i64::MAX as usize) as i64,
        ])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            let episode = episode_from_row(row)?;
            let saved: bool = row.get(4)?;
            let queued: bool = row.get(5)?;
            let download: Option<Download> = row
                .get::<_, Option<String>>(6)?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            items.push(episode_details(
                &episode,
                &feed.title,
                &feed.author,
                saved,
                queued,
                download.as_ref(),
                &is_file,
            ));
        }
        Ok((feed.title, items, total))
    }
    pub(super) fn podcast_downloads_details(
        &self,
        is_file: impl Fn(&str) -> bool,
    ) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.json,p.position_ms,p.duration_ms,p.completed,
                    COALESCE(json_extract(f.json,'$.title'),''),
                    COALESCE(json_extract(f.json,'$.author'),''),
                    s.episode_id IS NOT NULL,
                    EXISTS(SELECT 1 FROM podcast_queue q WHERE q.episode_id=e.id),
                    d.json
             FROM podcast_downloads d
             JOIN podcast_episodes e ON e.id=d.episode_id
             JOIN podcast_feeds f ON f.id=e.feed_id
             LEFT JOIN podcast_progress p ON p.episode_id=e.id
             LEFT JOIN podcast_saved s ON s.episode_id=e.id
             ORDER BY d.episode_id",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let episode = episode_from_row(row)?;
            let feed_title: String = row.get(4)?;
            let feed_author: String = row.get(5)?;
            let saved: bool = row.get(6)?;
            let queued: bool = row.get(7)?;
            let download: Download = serde_json::from_str(&row.get::<_, String>(8)?)?;
            let mut value = episode_details(
                &episode,
                &feed_title,
                &feed_author,
                saved,
                queued,
                Some(&download),
                &is_file,
            );
            value
                .as_object_mut()
                .unwrap()
                .extend(serde_json::json!(download).as_object().unwrap().clone());
            out.push(value);
        }
        Ok(out)
    }
    pub(super) fn podcast_queue_details(
        &self,
        is_file: impl Fn(&str) -> bool,
    ) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.json,p.position_ms,p.duration_ms,p.completed,
                    COALESCE(json_extract(f.json,'$.title'),''),
                    COALESCE(json_extract(f.json,'$.author'),''),
                    s.episode_id IS NOT NULL,
                    d.json
             FROM podcast_queue q
             JOIN podcast_episodes e ON e.id=q.episode_id
             JOIN podcast_feeds f ON f.id=e.feed_id
             LEFT JOIN podcast_progress p ON p.episode_id=e.id
             LEFT JOIN podcast_saved s ON s.episode_id=e.id
             LEFT JOIN podcast_downloads d ON d.episode_id=e.id
             ORDER BY q.position",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let episode = episode_from_row(row)?;
            let feed_title: String = row.get(4)?;
            let feed_author: String = row.get(5)?;
            let saved: bool = row.get(6)?;
            let download: Option<Download> = row
                .get::<_, Option<String>>(7)?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            out.push(episode_details(
                &episode,
                &feed_title,
                &feed_author,
                saved,
                true,
                download.as_ref(),
                &is_file,
            ));
        }
        Ok(out)
    }
    pub fn podcast_episode_id(&self, value: &str) -> Result<String> {
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM podcast_episodes WHERE id=?1)",
            [value],
            |r| r.get(0),
        )?;
        if exists {
            return Ok(value.into());
        }
        let (feed, title) = value
            .split_once("::")
            .ok_or_else(|| error(crate::t!("podcast_not_found")))?;
        let feed = self.podcast_feed_id(feed)?;
        let mut stmt = self.conn.prepare("SELECT id FROM podcast_episodes WHERE feed_id=?1 AND json_extract(json,'$.title')=?2 ORDER BY id")?;
        let ids = stmt
            .query_map(params![feed, title], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        resolve_unique_id(ids)
    }
    pub fn podcast_feed(&self, id: &str) -> Result<Feed> {
        let id = self.podcast_feed_id(id)?;
        let json: Option<String> = self
            .conn
            .query_row("SELECT json FROM podcast_feeds WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(serde_json::from_str(
            &json.ok_or_else(|| error(crate::t!("podcast_not_found")))?,
        )?)
    }
    pub fn podcast_by_url(&self, url: &str) -> Result<Option<Feed>> {
        let id: Option<String> = self.conn.query_row("SELECT id FROM podcast_feeds WHERE url=?1 UNION SELECT feed_id FROM podcast_aliases WHERE url=?1 LIMIT 1",[url],|r|r.get(0)).optional()?;
        id.map(|id| self.podcast_feed(&id)).transpose()
    }
    pub fn podcast_subscribe(&self, preview: &Preview, requested: &str) -> Result<Feed> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut feed = self
            .podcast_by_url(requested)?
            .or(self.podcast_by_url(&preview.feed.url)?)
            .unwrap_or_else(|| Feed {
                id: uuid::Uuid::new_v4().to_string(),
                ..Default::default()
            });
        let id = feed.id.clone();
        let revision = feed.revision.saturating_add(1);
        feed = preview.feed.clone();
        feed.revision = revision;
        feed.id = id;
        feed.subscribed = true;
        self.podcast_write(&feed)?;
        for url in [requested, &feed.url] {
            self.conn.execute(
                "INSERT INTO podcast_aliases VALUES (?1,?2) ON CONFLICT(url) DO NOTHING",
                params![url, feed.id],
            )?;
        }
        self.podcast_merge(&feed.id, &preview.episodes, false)?;
        tx.commit()?;
        Ok(feed)
    }
    pub(crate) fn podcast_write(&self, feed: &Feed) -> Result<()> {
        self.conn.execute("INSERT INTO podcast_feeds VALUES (?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET url=excluded.url,subscribed=excluded.subscribed,json=excluded.json",params![feed.id,feed.url,feed.subscribed,serde_json::to_string(feed)?])?;
        Ok(())
    }
    pub(crate) fn podcast_refresh_error(&self, f: &Feed) -> Result<()> {
        self.conn.execute("UPDATE podcast_feeds SET json=?2 WHERE id=?1 AND subscribed=1 AND json_extract(json,'$.revision')=?3",params![f.id,serde_json::to_string(f)?,f.revision])?;
        Ok(())
    }
    pub fn podcast_refresh_merge(&self, old: &Feed, preview: Option<Preview>) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current = self.podcast_feed(&old.id)?;
        if !current.subscribed || current.revision != old.revision {
            return Ok(());
        }
        let mut feed = preview.as_ref().map(|p| p.feed.clone()).unwrap_or(current);
        feed.id = old.id.clone();
        feed.subscribed = true;
        feed.error = None;
        feed.failures = 0;
        feed.revision = old.revision.saturating_add(1);
        feed.refreshed_at = Some(crate::timestamp::now());
        if self
            .podcast_by_url(&feed.url)?
            .is_some_and(|owner| owner.id != feed.id)
        {
            return Err(error(crate::t!("podcast_url_conflict")));
        }
        self.podcast_write(&feed)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO podcast_aliases VALUES (?1,?2)",
            params![feed.url, feed.id],
        )?;
        if let Some(p) = preview {
            self.podcast_merge(&feed.id, &p.episodes, true)?;
        }
        tx.commit()?;
        Ok(())
    }
    fn podcast_merge(&self, feed_id: &str, episodes: &[Episode], baseline: bool) -> Result<()> {
        let settings = self.podcast_settings(feed_id)?;
        let mut existing: std::collections::HashMap<String, (String, String)> = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT identity,id,json FROM podcast_episodes WHERE feed_id=?1")?;
            stmt.query_map([feed_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut upsert_stmt = self.conn.prepare_cached(
            "INSERT INTO podcast_episodes(id,feed_id,identity,json) VALUES (?1,?2,?3,?4)
             ON CONFLICT(feed_id,identity) DO UPDATE SET json=excluded.json
             WHERE podcast_episodes.json IS NOT excluded.json",
        )?;
        let mut reset_progress_stmt = self
            .conn
            .prepare_cached("UPDATE podcast_progress SET completed=0 WHERE episode_id=?1")?;
        let mut inbox_stmt = self
            .conn
            .prepare_cached("INSERT OR IGNORE INTO podcast_inbox VALUES (?1)")?;
        for (order, item) in episodes.iter().enumerate() {
            let identity = item
                .guid
                .as_ref()
                .map(|g| format!("guid:{g}"))
                .unwrap_or_else(|| format!("url:{}", item.url));
            let mut e = item.clone();
            e.source_order = e.source_order.or(Some(order as u64));
            e.feed_id = feed_id.into();
            let old_entry = existing.get(&identity);
            let new_episode = old_entry.is_none();
            if let Some((old_id, old_json)) = old_entry {
                e.id = old_id.clone();
                let new_json = serde_json::to_string(&e)?;
                if new_json == *old_json {
                    continue;
                }
                let old: Episode = serde_json::from_str(old_json)?;
                if (old.bytes.is_some() && e.bytes.is_some() && old.bytes != e.bytes)
                    || (old.duration_ms.is_some()
                        && e.duration_ms.is_some()
                        && old.duration_ms != e.duration_ms)
                {
                    reset_progress_stmt.execute([&old.id])?;
                }
                upsert_stmt.execute(params![e.id, feed_id, identity, new_json])?;
                existing.insert(identity, (e.id, new_json));
            } else {
                e.id = uuid::Uuid::new_v4().to_string();
                let new_json = serde_json::to_string(&e)?;
                upsert_stmt.execute(params![e.id, feed_id, identity, new_json])?;
                existing.insert(identity, (e.id.clone(), new_json));
                if baseline && new_episode {
                    if settings.auto_download && !e.completed {
                        self.podcast_save_download(&Download {
                            episode_id: e.id.clone(),
                            state: DownloadState::Queued.as_str().into(),
                            enqueued_at: Some(crate::timestamp::now()),
                            ..Default::default()
                        })?;
                    }
                    inbox_stmt.execute([&e.id])?;
                }
            }
        }
        Ok(())
    }
    pub fn podcast_unsubscribe(&self, id: &str) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut f = self.podcast_feed(id)?;
        f.subscribed = false;
        f.revision = f.revision.saturating_add(1);
        self.podcast_write(&f)?;
        tx.commit()?;
        Ok(())
    }
    pub fn podcast_episode(&self, id: &str) -> Result<Episode> {
        let resolved = self.podcast_episode_id(id)?;
        self.conn
            .prepare_cached(
                "SELECT e.json,p.position_ms,p.duration_ms,p.completed
                 FROM podcast_episodes e
                 LEFT JOIN podcast_progress p ON p.episode_id=e.id
                 WHERE e.id=?1",
            )?
            .query_row([resolved.as_str()], |row| {
                episode_from_row(row).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        e.into(),
                    )
                })
            })
            .optional()?
            .ok_or_else(|| error(crate::t!("podcast_not_found")))
    }
    pub fn podcast_episodes(&self, id: &str) -> Result<Vec<Episode>> {
        let feed = self.podcast_feed(id)?;
        self.podcast_episode_rows(&feed.id, "", -1, 0)
    }
    pub(crate) fn podcast_episode_position(&self, feed: &str, id: &str) -> Result<Option<usize>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT position FROM (
                        SELECT id,row_number() OVER (ORDER BY {EPISODE_NEWEST_ORDER})-1 AS position
                        FROM podcast_episodes WHERE feed_id=?1
                     ) WHERE id=?2",
                ),
                params![feed, id],
                |r| r.get(0),
            )
            .optional()?)
    }
    pub fn podcast_episodes_page(
        &self,
        id: &str,
        query: &str,
        page: &crate::model::Page,
    ) -> Result<(Vec<Episode>, usize)> {
        let feed = self.podcast_feed(id)?;
        let id = feed.id.as_str();
        let query = query.to_lowercase();
        self.read_snapshot(|store| {
            store.podcast_feed(id)?;
            let total = store.conn.query_row(
                "SELECT count(*) FROM podcast_episodes WHERE feed_id=?1
                 AND (?2='' OR instr(podcast_lower(json_extract(json,'$.title')),?2)>0)",
                params![id, query],
                |r| r.get(0),
            )?;
            let items = store.podcast_episode_rows(
                id,
                &query,
                if page.all { -1 } else { i64::from(page.limit) },
                page.offset.min(i64::MAX as usize) as i64,
            )?;
            Ok((items, total))
        })
    }
    fn podcast_episode_rows(
        &self,
        id: &str,
        query: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Episode>> {
        let mut stmt = self.conn.prepare_cached(&episode_page_sql())?;
        read_episode_rows(&mut stmt, params![id, query, limit, offset])
    }
    /// Save progress only while the supplied media snapshot is still current.
    pub fn podcast_progress(
        &self,
        episode: &Episode,
        pos: u64,
        duration: Option<u64>,
        completed: bool,
    ) -> Result<()> {
        self.podcast_save_progress(
            &episode.id,
            &EpisodeProgress {
                media: episode.media(),
                position_ms: pos,
                observed_duration_ms: duration,
                completed,
            },
        )
    }
    pub(crate) fn podcast_save_progress(&self, id: &str, progress: &EpisodeProgress) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::write_podcast_progress(&tx, id, progress)?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn write_podcast_progress(
        tx: &rusqlite::Transaction<'_>,
        id: &str,
        progress: &EpisodeProgress,
    ) -> Result<()> {
        let json: Option<String> = tx
            .query_row("SELECT json FROM podcast_episodes WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(json) = json else { return Ok(()) };
        let episode: Episode = serde_json::from_str(&json)?;
        // The write transaction also excludes refreshes between this check and
        // the UPSERT. An old media snapshot must not undo a refresh's reset.
        if episode.media() != progress.media {
            return Ok(());
        }
        tx.execute("INSERT INTO podcast_progress VALUES (?1,?2,?3,?4,?5) ON CONFLICT(episode_id) DO UPDATE SET position_ms=excluded.position_ms,duration_ms=COALESCE(excluded.duration_ms,duration_ms),completed=excluded.completed,updated_at=excluded.updated_at",params![id,progress.position_ms.min(i64::MAX as u64),progress.observed_duration_ms.map(|d|d.min(i64::MAX as u64)),progress.completed,crate::timestamp::now()])?;
        Ok(())
    }
    pub fn podcast_played(&self, id: &str) -> Result<()> {
        self.save_session(
            &Default::default(),
            &[(
                crate::store::Played::Episode(id.into()),
                crate::timestamp::now(),
            )],
        )
    }
    pub fn podcast_download(&self, id: &str) -> Result<Option<Download>> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT json FROM podcast_downloads WHERE episode_id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        json.map(|j| Ok(serde_json::from_str(&j)?)).transpose()
    }
    pub(crate) fn podcast_claim_download(&self, expected: &Download) -> Result<Option<Download>> {
        let json: Option<String> = self
            .conn
            .query_row(
                "UPDATE podcast_downloads
                 SET json=json_set(json,'$.state','downloading','$.error',NULL,'$.generation',?4)
                 WHERE episode_id=?1 AND json_extract(json,'$.state')=?2
                 AND json_extract(json,'$.state') IN ('queued','downloading')
                 AND COALESCE(json_extract(json,'$.generation'),0)=?3
                 RETURNING json",
                params![
                    expected.episode_id,
                    expected.state,
                    expected.generation,
                    expected.generation.saturating_add(1)
                ],
                |r| r.get(0),
            )
            .optional()?;
        json.map(|j| Ok(serde_json::from_str(&j)?)).transpose()
    }
    pub(crate) fn podcast_download_transaction<T>(
        &self,
        id: &str,
        update: impl FnOnce(Option<Download>) -> Result<T>,
    ) -> Result<T> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let value = update(self.podcast_download(id)?)?;
        tx.commit()?;
        Ok(value)
    }
    pub(crate) fn podcast_download_update(&self, d: &Download) -> Result<()> {
        let changed=self.conn.execute("UPDATE podcast_downloads SET json=?2 WHERE episode_id=?1 AND COALESCE(json_extract(json,'$.generation'),0)=?3",params![d.episode_id,serde_json::to_string(d)?,d.generation])?;
        if changed == 0 {
            return Err(DomainError::new(ErrorCode::Cancelled).into());
        }
        Ok(())
    }
    pub fn podcast_save_download(&self, d: &Download) -> Result<()> {
        self.conn.execute("INSERT INTO podcast_downloads VALUES (?1,?2) ON CONFLICT(episode_id) DO UPDATE SET json=excluded.json",params![d.episode_id,serde_json::to_string(d)?])?;
        Ok(())
    }
    pub(super) fn scheduled_downloads(&self) -> Result<Vec<Download>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT d.json, json_extract(d.json,'$.state')='complete'
             FROM podcast_downloads d JOIN podcast_episodes e ON e.id=d.episode_id
             LEFT JOIN podcast_progress p ON p.episode_id=e.id
             LEFT JOIN meta m ON m.key='podcast_settings:' || e.feed_id
             WHERE json_extract(d.json,'$.state') IN ('queued','downloading')
                OR (json_extract(d.json,'$.state')='complete'
                    AND COALESCE(p.completed,json_extract(e.json,'$.completed'),0)
                    AND json_extract(m.value,'$.auto_cleanup')
                    AND NOT EXISTS(SELECT 1 FROM podcast_queue q WHERE q.episode_id=e.id))
             ORDER BY COALESCE(json_extract(d.json,'$.enqueued_at'),''),d.rowid",
        )?;
        let mut rows = stmt.query([])?;
        let mut downloads = Vec::new();
        while let Some(row) = rows.next()? {
            let mut download: Download = serde_json::from_str(&row.get::<_, String>(0)?)?;
            download.cleanup_eligible = row.get(1)?;
            downloads.push(download);
        }
        Ok(downloads)
    }
    pub fn podcast_downloads(&self) -> Result<Vec<Download>> {
        let mut stmt = self
            .conn
            .prepare("SELECT json FROM podcast_downloads ORDER BY COALESCE(json_extract(json,'$.enqueued_at'),''),rowid")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .map(|j| Ok(serde_json::from_str(&j?)?))
            .collect()
    }
    pub fn podcast_queue(&self) -> Result<Vec<Episode>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.json,p.position_ms,p.duration_ms,p.completed FROM podcast_queue q
             LEFT JOIN podcast_episodes e ON e.id=q.episode_id
             LEFT JOIN podcast_progress p ON p.episode_id=q.episode_id
             ORDER BY q.position,q.rowid",
        )?;
        read_episode_rows(&mut stmt, [])
    }
    fn queue_ids(&self) -> Result<Vec<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT episode_id FROM podcast_queue ORDER BY position,rowid")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn podcast_queue_set(&self, ids: &[String]) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut seen = std::collections::HashSet::new();
        let unique: Vec<_> = ids.iter().filter(|id| seen.insert(*id)).cloned().collect();
        if unique != self.queue_ids()? {
            self.podcast_queue_write(&unique)?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn podcast_queue_update(&self, action: QueueAction) -> Result<Vec<Episode>> {
        self.podcast_queue_update_revision(action)
            .map(|(items, _)| items)
    }
    pub(crate) fn podcast_queue_revision(&self) -> Result<u64> {
        Ok(self
            .meta("podcast_queue_revision")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }
    pub(crate) fn podcast_queue_snapshot(&self) -> Result<(Vec<Episode>, u64)> {
        self.read_snapshot(|store| Ok((store.podcast_queue()?, store.podcast_queue_revision()?)))
    }
    pub(crate) fn podcast_queue_update_revision(
        &self,
        action: QueueAction,
    ) -> Result<(Vec<Episode>, u64)> {
        if matches!(action, QueueAction::List) {
            return self.podcast_queue_snapshot();
        }
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let original = self.queue_ids()?;
        let mut ids = original.clone();
        match action {
            QueueAction::Add { id } => {
                self.podcast_episode(&id)?;
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            QueueAction::Next { id, after } => {
                self.podcast_episode(&id)?;
                if after.as_ref() == Some(&id) {
                    return Err(error(crate::t!("podcast_invalid_time")));
                }
                ids.retain(|v| v != &id);
                let position = after
                    .and_then(|after| ids.iter().position(|v| v == &after))
                    .map_or(0, |p| p + 1);
                ids.insert(position, id);
            }
            QueueAction::Remove { id } => ids.retain(|v| v != &id),
            QueueAction::Clear => ids.clear(),
            QueueAction::Move { id, position } => {
                if position == 0 || position > ids.len() || !ids.contains(&id) {
                    return Err(error(crate::t!("podcast_invalid_time")));
                }
                ids.retain(|v| v != &id);
                ids.insert(position - 1, id);
            }
            QueueAction::MoveAdjacent { id, up } => {
                let current = ids
                    .iter()
                    .position(|v| v == &id)
                    .ok_or_else(|| error(crate::t!("podcast_not_found")))?;
                let target = if up {
                    current.saturating_sub(1)
                } else {
                    (current + 1).min(ids.len() - 1)
                };
                ids.swap(current, target);
            }
            QueueAction::Play { .. } | QueueAction::Start { .. } => {
                return Err(error(crate::t!("podcast_playback_only")));
            }
            QueueAction::List => unreachable!(),
        }
        if ids != original {
            self.podcast_queue_write(&ids)?;
        }
        let items = self.podcast_queue()?;
        let revision = self.podcast_queue_revision()?;
        tx.commit()?;
        Ok((items, revision))
    }
    pub(crate) fn podcast_queue_complete(
        &self,
        id: &str,
    ) -> Result<(Vec<Episode>, u64, std::collections::HashSet<String>)> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut items = self.podcast_queue()?;
        let earlier = items
            .iter()
            .take_while(|e| e.id != id)
            .map(|e| e.id.clone())
            .collect();
        if tx.execute("DELETE FROM podcast_queue WHERE episode_id=?1", [id])? != 0 {
            items.retain(|e| e.id != id);
            self.advance_queue_revision()?;
        }
        let revision = self.podcast_queue_revision()?;
        tx.commit()?;
        Ok((items, revision, earlier))
    }
    fn podcast_queue_write(&self, ids: &[String]) -> Result<()> {
        self.conn.execute("DELETE FROM podcast_queue", [])?;
        for (i, id) in ids.iter().enumerate() {
            self.conn.execute(
                "INSERT OR IGNORE INTO podcast_queue VALUES (?1,?2)",
                params![id, i],
            )?;
        }
        self.advance_queue_revision()
    }
    fn advance_queue_revision(&self) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key,value) VALUES ('podcast_queue_revision','1')
            ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1",
            [],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_ten_episode_order_keeps_legacy_rows_and_uses_the_date_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("radio.db");
        let store = Store::open(&path).unwrap();
        let preview = Preview {
            feed: Feed {
                url: "https://example.test/rss".into(),
                ..Default::default()
            },
            episodes: [
                ("Undated", None, 0),
                ("Legacy", Some("2026-01-01T00:00:00Z"), 70),
                ("Newest", Some("2026-01-02T00:00:00Z"), 0),
                ("First on day", Some("2026-01-01T00:00:00Z"), 1),
                ("Last on day", Some("2026-01-01T00:00:00Z"), 3),
            ]
            .into_iter()
            .map(|(title, published, order)| Episode {
                title: title.into(),
                url: format!("https://example.test/{}", title.replace(' ', "-")),
                published: published.map(str::to_owned),
                source_order: Some(order),
                ..Default::default()
            })
            .collect(),
        };
        let feed = store
            .podcast_subscribe(&preview, &preview.feed.url)
            .unwrap();
        crate::test_support::strip_podcast_episode_order(&store.conn);
        store
            .conn
            .execute_batch(
                "UPDATE podcast_episodes SET json=json_remove(json,'$.source_order') WHERE rowid=2;
             CREATE INDEX podcast_episode_dates ON podcast_episodes(
                 feed_id,CASE WHEN json_valid(json) THEN json_extract(json,'$.published') END DESC,
                 CASE WHEN json_valid(json) THEN json_extract(json,'$.source_order') END,id);
             PRAGMA user_version=10;",
            )
            .unwrap();
        drop(store);

        let store = Store::open(&path).unwrap();
        let episodes = store.podcast_episodes(&feed.id).unwrap();
        assert_eq!(
            episodes
                .iter()
                .map(|e| e.title.as_str())
                .collect::<Vec<_>>(),
            ["Newest", "First on day", "Legacy", "Last on day", "Undated"],
        );
        let legacy = &episodes[2];
        assert_eq!(legacy.source_order, None);
        assert_eq!(
            store
                .podcast_episode_position(&feed.id, &legacy.id)
                .unwrap(),
            Some(2)
        );
        let page = crate::model::Page {
            offset: 2,
            limit: 2,
            all: false,
        };
        let (rows, total) = store.podcast_episodes_page(&feed.id, "", &page).unwrap();
        assert_eq!(rows, episodes[2..4]);
        assert_eq!(total, episodes.len());
        let plan = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", episode_page_sql()))
            .unwrap()
            .query_map(params![feed.id, "", page.limit, page.offset as i64], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter().any(|row| row.contains("podcast_episode_dates")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|row| row.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }
    use std::sync::{Arc, Barrier, atomic::AtomicBool};

    fn queue_fixture() -> (tempfile::TempDir, crate::config::Config, Vec<Episode>) {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::config(dir.path());
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let preview = Preview {
            feed: Feed {
                url: "https://example.test/rss".into(),
                ..Default::default()
            },
            episodes: (0..2)
                .map(|i| Episode {
                    guid: Some(i.to_string()),
                    url: format!("https://example.test/{i}.mp3"),
                    ..Default::default()
                })
                .collect(),
        };
        let feed = store
            .podcast_subscribe(&preview, &preview.feed.url)
            .unwrap();
        let episodes = store.podcast_episodes(&feed.id).unwrap();
        (dir, config, episodes)
    }

    #[test]
    fn unsubscribing_preserves_a_refresh_committed_before_the_write_lock() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
        let (_dir, config, episodes) = queue_fixture();
        let path = config.data_dir.join("radio.db");
        let mut store = Store::open(&path)?;
        let feed = store.podcast_feed(&episodes[0].feed_id)?;
        let old = feed.clone();
        let mut refreshed = false;
        store
            .conn
            .authorizer(Some(move |context: AuthContext<'_>| {
                if !refreshed
                    && matches!(
                        context.action,
                        AuthAction::Transaction {
                            operation: TransactionOperation::Begin
                        } | AuthAction::Insert {
                            table_name: "podcast_feeds"
                        }
                    )
                {
                    refreshed = true;
                    let mut updated = old.clone();
                    updated.title = "Updated".into();
                    Store::open(&path)
                        .unwrap()
                        .podcast_refresh_merge(
                            &old,
                            Some(Preview {
                                feed: updated,
                                episodes: vec![],
                            }),
                        )
                        .unwrap();
                }
                Authorization::Allow
            }))?;
        store.podcast_unsubscribe(&feed.id)?;
        let saved = store.podcast_feed(&feed.id)?;
        assert_eq!(saved.title, "Updated");
        assert_eq!(saved.revision, feed.revision + 2);
        assert!(!saved.subscribed);
        Ok(())
    }

    #[test]
    fn downloaded_filter_only_probes_members_of_the_selected_collection() {
        let (_dir, config, episodes) = queue_fixture();
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let episode = &episodes[0];
        let path = config.data_dir.join("local.audio");
        std::fs::write(&path, b"fixture").unwrap();
        store
            .podcast_save_download(&Download {
                episode_id: episode.id.clone(),
                state: "complete".into(),
                url: episode.url.clone(),
                media: Some(episode.media()),
                path: path.to_str().unwrap().into(),
                ..Default::default()
            })
            .unwrap();
        let files = Arc::new(super::super::download_files::DownloadFiles::default());
        for view in ["inbox", "history", "saved", "continue"] {
            let query = LibraryQuery {
                view: view.into(),
                downloaded: true,
                ..Default::default()
            };
            let page = store.podcast_library_with_files(&query, &files).unwrap();
            assert_eq!(page["total"], 0, "{view}");
            assert!(
                files.take_observations().is_empty(),
                "{view} probed an excluded file"
            );
        }
        store.podcast_save_episode(&episode.id, false).unwrap();
        let query = LibraryQuery {
            view: "saved".into(),
            downloaded: true,
            ..Default::default()
        };
        let page = store.podcast_library_with_files(&query, &files).unwrap();
        assert_eq!(page["total"], 1);
        assert_eq!(page["items"][0]["id"], episode.id);
        assert_eq!(
            files.take_observations().get(path.to_str().unwrap()),
            Some(&true)
        );
    }

    #[test]
    fn downloaded_library_releases_the_read_snapshot_before_probing_files() {
        let (_dir, config, episodes) = queue_fixture();
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let episode = &episodes[0];
        let audio = config.data_dir.join("local.audio");
        std::fs::write(&audio, b"fixture").unwrap();
        store
            .podcast_save_download(&Download {
                episode_id: episode.id.clone(),
                state: "complete".into(),
                url: episode.url.clone(),
                media: Some(episode.media()),
                path: audio.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();
        let mut files = super::super::download_files::DownloadFiles::default();
        files.before_probe = Some(|path| {
            let db = std::path::Path::new(path).with_file_name("radio.db");
            let writer = rusqlite::Connection::open(db).unwrap();
            writer.busy_timeout(std::time::Duration::ZERO).unwrap();
            writer
                .execute(
                    "INSERT INTO meta(key,value) VALUES ('checkpoint-test','ok')",
                    [],
                )
                .unwrap();
            let busy: i64 = writer
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
                .unwrap();
            assert_eq!(busy, 0);
        });
        let query = LibraryQuery {
            downloaded: true,
            ..Default::default()
        };
        let result = store
            .podcast_library_with_files(&query, &std::sync::Arc::new(files))
            .unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["items"][0]["id"], episode.id);
        assert_eq!(result["items"][0]["download_state"], "complete");
    }

    #[test]
    fn cli_marks_cannot_overwrite_progress_after_a_concurrent_media_refresh() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
        use std::{sync::mpsc, time::Duration};

        for state in ["played", "unplayed"] {
            for changed in ["duration", "bytes", "url", "title", "unchanged"] {
                let dir = tempfile::tempdir().unwrap();
                let config = crate::test_support::config(dir.path());
                let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
                let mut preview = Preview {
                    feed: Feed {
                        url: "https://example.test/rss".into(),
                        ..Default::default()
                    },
                    episodes: vec![Episode {
                        guid: Some("episode".into()),
                        url: "https://example.test/audio".into(),
                        duration_ms: Some(20000),
                        bytes: Some(100),
                        ..Default::default()
                    }],
                };
                let feed = store
                    .podcast_subscribe(&preview, &preview.feed.url)
                    .unwrap();
                let episode = store.podcast_episodes(&feed.id).unwrap().remove(0);
                store
                    .podcast_progress(&episode, 15000, Some(20000), true)
                    .unwrap();

                let (ready, wait) = mpsc::channel();
                let (release, go) = mpsc::channel();
                let id = episode.id.clone();
                let worker = std::thread::spawn(move || {
                    let mut store = Store::open(&config.data_dir.join("radio.db")).unwrap();
                    let mut synchronized = false;
                    // Mark has read its media snapshot before requesting the
                    // write transaction. The INSERT hook catches the old path
                    // which bypassed that transaction and its media guard.
                    store
                        .conn
                        .authorizer(Some(move |context: AuthContext<'_>| {
                            if !synchronized
                                && matches!(
                                    context.action,
                                    AuthAction::Transaction {
                                        operation: TransactionOperation::Begin
                                    } | AuthAction::Insert {
                                        table_name: "podcast_progress"
                                    }
                                )
                            {
                                synchronized = true;
                                ready.send(()).unwrap();
                                go.recv_timeout(Duration::from_secs(3)).unwrap();
                            }
                            Authorization::Allow
                        }))
                        .unwrap();
                    manage(
                        &config,
                        &store,
                        Action::Mark {
                            id,
                            state: state.into(),
                        },
                        &Arc::new(AtomicBool::new(false)),
                    )
                    .unwrap()
                });
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
                match changed {
                    "duration" => preview.episodes[0].duration_ms = Some(40000),
                    "bytes" => preview.episodes[0].bytes = Some(200),
                    "url" => preview.episodes[0].url = "https://example.test/new-audio".into(),
                    "title" => preview.episodes[0].title = "Updated title".into(),
                    "unchanged" => {}
                    _ => unreachable!(),
                }
                store.podcast_refresh_merge(&feed, Some(preview)).unwrap();
                let mut expected = store.podcast_episode(&episode.id).unwrap();
                if matches!(changed, "title" | "unchanged") {
                    expected.completed = state == "played";
                    expected.position_ms = if expected.completed { 20000 } else { 0 };
                }
                release.send(()).unwrap();
                let result = worker.join().unwrap();
                assert_eq!(
                    store.podcast_episode(&episode.id).unwrap(),
                    expected,
                    "{state}: {changed}"
                );
                assert_eq!(result, serde_json::to_value(&expected).unwrap());
            }
        }
    }

    #[test]
    fn download_controls_read_the_generation_after_a_concurrent_claim() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
        use std::sync::mpsc;
        for control in ["pause", "cancel", "enqueue"] {
            let (_dir, config, episodes) = queue_fixture();
            let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
            let snapshot = Download {
                episode_id: episodes[0].id.clone(),
                state: "queued".into(),
                generation: 7,
                ..Default::default()
            };
            store.podcast_save_download(&snapshot).unwrap();
            let (ready, wait) = mpsc::channel();
            let (release, go) = mpsc::channel();
            let id = snapshot.episode_id.clone();
            let config = config.clone();
            let worker = std::thread::spawn(move || {
                let mut store = Store::open(&config.data_dir.join("radio.db")).unwrap();
                let mut synchronized = false;
                // Pause immediately before acquiring the write lock. Without
                // a transaction this hook runs at INSERT, after the stale read.
                store
                    .conn
                    .authorizer(Some(move |context: AuthContext<'_>| {
                        if !synchronized
                            && matches!(
                                context.action,
                                AuthAction::Transaction {
                                    operation: TransactionOperation::Begin
                                } | AuthAction::Insert {
                                    table_name: "podcast_downloads"
                                }
                            )
                        {
                            synchronized = true;
                            ready.send(()).unwrap();
                            go.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
                        }
                        Authorization::Allow
                    }))
                    .unwrap();
                if control == "enqueue" {
                    super::download::enqueue(&store, &id).unwrap();
                } else {
                    manage(
                        &config,
                        &store,
                        Action::Downloads {
                            action: if control == "pause" {
                                DownloadAction::Pause { id: id.clone() }
                            } else {
                                DownloadAction::Cancel { id: id.clone() }
                            },
                        },
                        &Arc::new(AtomicBool::new(false)),
                    )
                    .unwrap();
                }
            });
            wait.recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
            let mut claimed = store.podcast_claim_download(&snapshot).unwrap().unwrap();
            claimed.bytes = 123;
            store.podcast_download_update(&claimed).unwrap();
            release.send(()).unwrap();
            worker.join().unwrap();
            let current = store
                .podcast_download(&snapshot.episode_id)
                .unwrap()
                .unwrap();
            assert_eq!(current.generation, claimed.generation + 1, "{control}");
            assert_eq!(current.bytes, 123);
            assert_eq!(
                current.state,
                match control {
                    "pause" => "paused",
                    "cancel" => "cancelled",
                    _ => "queued",
                }
            );
            assert!(store.podcast_download_update(&claimed).is_err());
        }
    }

    #[test]
    fn concurrent_queue_additions_preserve_both_updates() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
        let (_dir, config, episodes) = queue_fixture();
        let barrier = Arc::new(Barrier::new(2));
        let workers: Vec<_> = episodes
            .iter()
            .map(|e| {
                let config = config.clone();
                let id = e.id.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut store = Store::open(&config.data_dir.join("radio.db")).unwrap();
                    let mut synchronized = false;
                    // Align the first write transactions. Reading before BEGIN
                    // makes both workers overwrite the same old queue snapshot.
                    store
                        .conn
                        .authorizer(Some(move |context: AuthContext<'_>| {
                            if !synchronized
                                && matches!(
                                    context.action,
                                    AuthAction::Transaction {
                                        operation: TransactionOperation::Begin
                                    }
                                )
                            {
                                synchronized = true;
                                barrier.wait();
                            }
                            Authorization::Allow
                        }))
                        .unwrap();
                    manage(
                        &config,
                        &store,
                        Action::Queue {
                            action: QueueAction::Add { id },
                        },
                        &Arc::new(AtomicBool::new(false)),
                    )
                    .unwrap();
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        let mut actual: Vec<_> = store
            .podcast_queue()
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        let mut expected: Vec<_> = episodes.into_iter().map(|e| e.id).collect();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[test]
    fn completing_an_episode_only_removes_its_queue_entry() -> Result<()> {
        let (_dir, config, episodes) = queue_fixture();
        let store = Store::open(&config.data_dir.join("radio.db"))?;
        store.podcast_queue_set(&episodes.iter().map(|e| e.id.clone()).collect::<Vec<_>>())?;
        store.podcast_progress(&episodes[1], 100, Some(200), false)?;
        let revision = store.podcast_revision()?;
        let (remaining, queue_revision, _) = store.podcast_queue_complete(&episodes[0].id)?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, episodes[1].id);
        assert_eq!(remaining[0].position_ms, 100);
        assert_eq!(store.podcast_revision()?, revision + 1);
        assert_eq!(
            store.podcast_queue_complete(&episodes[0].id)?.1,
            queue_revision
        );
        Ok(())
    }

    #[test]
    fn listing_the_queue_is_read_only() {
        let (_dir, config, episodes) = queue_fixture();
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        store.podcast_queue_set(&[episodes[0].id.clone()]).unwrap();
        store.conn.execute_batch("PRAGMA query_only=ON").unwrap();
        let value = manage(
            &config,
            &store,
            Action::Queue {
                action: QueueAction::List,
            },
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(value[0]["id"], episodes[0].id);
    }

    #[test]
    fn repeated_episode_starts_in_one_batch_remain_separate_events() -> Result<()> {
        use crate::store::Played;
        let (_dir, config, episodes) = queue_fixture();
        let store = Store::open(&config.data_dir.join("radio.db"))?;
        let events: Vec<_> = [0, 1, 0]
            .map(|i| {
                (
                    Played::Episode(episodes[i].id.clone()),
                    crate::timestamp::now(),
                )
            })
            .into();
        store.save_session(&Default::default(), &events)?;
        let ids = store
            .conn
            .prepare("SELECT episode_id FROM podcast_history ORDER BY id")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            ids,
            [
                episodes[0].id.clone(),
                episodes[1].id.clone(),
                episodes[0].id.clone()
            ]
        );
        assert_eq!(
            store.meta("pref_last_episode")?,
            Some(episodes[0].id.clone())
        );
        Ok(())
    }
    #[test]
    fn schedule_reads_only_runnable_downloads_and_eligible_completions() -> Result<()> {
        let (_dir, config, episodes) = queue_fixture();
        let store = Store::open(&config.data_dir.join("radio.db"))?;
        for (e, state) in episodes.iter().zip(["queued", "complete", "future-state"]) {
            store.podcast_save_download(&Download {
                episode_id: e.id.clone(),
                state: state.into(),
                ..Default::default()
            })?;
        }
        let candidates = || -> Result<Vec<_>> {
            Ok(store
                .scheduled_downloads()?
                .into_iter()
                .map(|d| (d.episode_id, d.cleanup_eligible))
                .collect())
        };
        assert_eq!(candidates()?, [(episodes[0].id.clone(), false)]);
        let e = &episodes[1];
        store.podcast_progress(e, 100, Some(100), true)?;
        store.podcast_set_setting(&e.feed_id, "auto_cleanup", "true")?;
        assert_eq!(
            candidates()?,
            [(episodes[0].id.clone(), false), (e.id.clone(), true)]
        );
        store.podcast_queue_set(std::slice::from_ref(&e.id))?;
        assert_eq!(candidates()?, [(episodes[0].id.clone(), false)]);
        Ok(())
    }

    #[test]
    fn equivalent_edits_keep_the_queue_revision_and_rows() -> Result<()> {
        let (_dir, config, episodes) = queue_fixture();
        let store = Store::open(&config.data_dir.join("radio.db"))?;
        store.podcast_queue_update(QueueAction::Clear)?;
        assert_eq!(store.podcast_queue_revision()?, 0);
        let id = episodes[0].id.clone();
        store.podcast_queue_set(std::slice::from_ref(&id))?;
        let before = store.conn.total_changes();
        store.podcast_queue_set(&[id.clone(), id.clone()])?;
        for action in [
            QueueAction::Add { id: id.clone() },
            QueueAction::Next {
                id: id.clone(),
                after: None,
            },
            QueueAction::Move { id, position: 1 },
            QueueAction::Remove {
                id: episodes[1].id.clone(),
            },
        ] {
            store.podcast_queue_update(action)?;
        }
        assert_eq!(store.conn.total_changes(), before);
        Ok(())
    }

    #[test]
    fn queue_edits_preserve_order_and_rollback_invalid_moves() {
        let (_dir, config, episodes) = queue_fixture();
        let store = Store::open(&config.data_dir.join("radio.db")).unwrap();
        for episode in [&episodes[0], &episodes[1], &episodes[0]] {
            store
                .podcast_queue_update(QueueAction::Add {
                    id: episode.id.clone(),
                })
                .unwrap();
        }
        let reordered = store
            .podcast_queue_update(QueueAction::Move {
                id: episodes[0].id.clone(),
                position: 2,
            })
            .unwrap();
        assert_eq!(
            reordered.iter().map(|e| &e.id).collect::<Vec<_>>(),
            vec![&episodes[1].id, &episodes[0].id]
        );
        assert!(
            store
                .podcast_queue_update(QueueAction::Move {
                    id: episodes[0].id.clone(),
                    position: 3,
                })
                .is_err()
        );
        assert_eq!(store.podcast_queue().unwrap(), reordered);
        let remaining = store
            .podcast_queue_update(QueueAction::Remove {
                id: episodes[1].id.clone(),
            })
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, episodes[0].id);
        assert!(
            store
                .podcast_queue_update(QueueAction::Clear)
                .unwrap()
                .is_empty()
        );
    }
}
