//! Local collections share a stable, filtered query before pagination.
use super::download_files::DownloadFiles;
use crate::{model::Page, store::Store};
use anyhow::Result;
use clap::Args;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Debug, Clone, Args)]
pub struct LibraryQuery {
    #[arg(default_value = "all", value_parser = ["all", "inbox", "continue", "history", "saved"])]
    pub view: String,
    #[arg(long)]
    pub feed: Option<String>,
    #[arg(long, default_value = "")]
    pub query: String,
    #[arg(long, default_value = "all", value_parser = ["all", "unplayed", "progress", "played"])]
    pub status: String,
    #[arg(long, default_value = "newest", value_parser = ["newest", "oldest", "title"])]
    pub sort: String,
    #[arg(long)]
    pub downloaded: bool,
    #[command(flatten)]
    pub page: Page,
}
impl Default for LibraryQuery {
    fn default() -> Self {
        Self {
            view: "all".into(),
            feed: None,
            query: String::new(),
            status: "all".into(),
            sort: "newest".into(),
            downloaded: false,
            page: Page {
                offset: 0,
                limit: 100,
                all: false,
            },
        }
    }
}
impl Store {
    pub fn podcast_library(&self, q: &LibraryQuery) -> Result<Value> {
        self.podcast_library_with_files(q, &Arc::default())
    }

    pub(super) fn podcast_library_with_files(
        &self,
        q: &LibraryQuery,
        files: &Arc<DownloadFiles>,
    ) -> Result<Value> {
        let mut q = q.clone();
        q.feed = q
            .feed
            .as_deref()
            .map(|id| self.podcast_feed_id(id))
            .transpose()?;
        super::storage::register_download_availability(&self.conn, files.clone())?;
        let result = files.read_page_with(|| {
            self.read_snapshot(|store| {
            // Build concrete per-view FROM + WHERE clauses so SQLite drives from
            // small collection tables and uses podcast_episode_dates / podcast_continue.
            let mut clauses = Vec::new();
            let mut args: Vec<rusqlite::types::Value> = Vec::new();
            let from = match q.view.as_str() {
                "saved" => "FROM podcast_saved s
                    CROSS JOIN podcast_episodes e ON e.id=s.episode_id
                    JOIN podcast_feeds f ON f.id=e.feed_id
                    LEFT JOIN podcast_progress p ON p.episode_id=e.id
                    LEFT JOIN podcast_downloads d ON d.episode_id=e.id",
                "inbox" => {
                    clauses.push("f.subscribed=1");
                    "FROM podcast_inbox i
                    CROSS JOIN podcast_episodes e ON e.id=i.episode_id
                    JOIN podcast_feeds f ON f.id=e.feed_id
                    LEFT JOIN podcast_progress p ON p.episode_id=e.id
                    LEFT JOIN podcast_downloads d ON d.episode_id=e.id
                    LEFT JOIN podcast_saved s ON s.episode_id=e.id"
                }
                "continue" => {
                    clauses.push("p.completed=0 AND p.position_ms>0");
                    "FROM podcast_progress p
                    CROSS JOIN podcast_episodes e ON e.id=p.episode_id
                    JOIN podcast_feeds f ON f.id=e.feed_id
                    LEFT JOIN podcast_downloads d ON d.episode_id=e.id
                    LEFT JOIN podcast_saved s ON s.episode_id=e.id"
                }
                "history" => "FROM (SELECT episode_id,MAX(played_at) AS played_at FROM podcast_history GROUP BY episode_id) h
                    CROSS JOIN podcast_episodes e ON e.id=h.episode_id
                    JOIN podcast_feeds f ON f.id=e.feed_id
                    LEFT JOIN podcast_progress p ON p.episode_id=e.id
                    LEFT JOIN podcast_downloads d ON d.episode_id=e.id
                    LEFT JOIN podcast_saved s ON s.episode_id=e.id",
                _ if q.downloaded => {
                    clauses.push("f.subscribed=1");
                    "FROM podcast_downloads d
                    CROSS JOIN podcast_episodes e ON e.id=d.episode_id
                    JOIN podcast_feeds f ON f.id=e.feed_id
                    LEFT JOIN podcast_progress p ON p.episode_id=e.id
                    LEFT JOIN podcast_saved s ON s.episode_id=e.id"
                }
                _ => {
                    clauses.push("f.subscribed=1");
                    "FROM podcast_episodes e
                    JOIN podcast_feeds f ON f.id=e.feed_id
                    LEFT JOIN podcast_progress p ON p.episode_id=e.id
                    LEFT JOIN podcast_downloads d ON d.episode_id=e.id
                    LEFT JOIN podcast_saved s ON s.episode_id=e.id"
                }
            };
            if let Some(feed) = &q.feed {
                clauses.push("e.feed_id=?");
                args.push(feed.clone().into());
            }
            let query = q.query.to_lowercase();
            if !query.is_empty() {
                clauses.push("instr(podcast_lower(json_extract(e.json,'$.title')),?)>0");
                args.push(query.into());
            }
            match q.status.as_str() {
                "played" => clauses.push("COALESCE(p.completed,0)=1"),
                "unplayed" => clauses.push("COALESCE(p.completed,0)=0"),
                "progress" => clauses.push("COALESCE(p.completed,0)=0 AND p.position_ms>0"),
                _ => {}
            }
            let candidates = if clauses.is_empty() {
                "1".to_owned()
            } else {
                clauses.join(" AND ")
            };
            // CASE short-circuits even when SQLite reorders the joins, so excluded
            // rows never invoke filesystem probes.
            let filter = if q.downloaded {
                format!("CASE WHEN {candidates} THEN podcast_download_available(d.json,e.json) ELSE 0 END")
            } else {
                candidates
            };
            let base = format!("{from} WHERE {filter}");
            let total: usize = store
                .conn
                .prepare_cached(&format!("SELECT count(*) {base}"))?
                .query_row(rusqlite::params_from_iter(&args), |r| r.get(0))?;
            let order = if q.view == "history" {
                "h.played_at DESC,e.id"
            } else if q.view == "continue" {
                "p.updated_at DESC,e.id"
            } else {
                match q.sort.as_str() {
                    "oldest" => {
                        "json_extract(e.json,'$.published') IS NULL,json_extract(e.json,'$.published'),COALESCE(json_extract(e.json,'$.source_order'),e.legacy_order),e.id"
                    }
                    "title" => "podcast_lower(json_extract(e.json,'$.title')),e.id",
                    _ => super::storage::EPISODE_NEWEST_ORDER_E,
                }
            };
            let sql = format!(
                "SELECT e.json,p.position_ms,p.duration_ms,p.completed,
                COALESCE(json_extract(f.json,'$.title'),''), COALESCE(json_extract(f.json,'$.author'),''),
                s.episode_id IS NOT NULL,EXISTS(SELECT 1 FROM podcast_queue q WHERE q.episode_id=e.id),
                d.json {base} ORDER BY {order} LIMIT ? OFFSET ?"
            );
            args.push(
                (if q.page.all {
                    -1
                } else {
                    i64::from(q.page.limit)
                })
                .into(),
            );
            args.push((q.page.offset.min(i64::MAX as usize) as i64).into());
            let mut stmt = store.conn.prepare_cached(&sql)?;
            let mut page = stmt.query(rusqlite::params_from_iter(&args))?;
            let mut rows = Vec::new();
            while let Some(row) = page.next()? {
                let episode = super::storage::episode_from_row(row)?;
                let download = row
                    .get::<_, Option<String>>(8)?
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?;
                rows.push(super::episode_details(
                    &episode,
                    &row.get::<_, String>(4)?,
                    &row.get::<_, String>(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    download.as_ref(),
                    |path| files.observed_file(path),
                ));
            }
            let mut value = super::page_result(&rows, total, q.page.clone());
            if let Some(feed) = &q.feed {
                value["feed_title"] = json!(store.podcast_feed(feed)?.title);
            }
            Ok(value)
            })
        });
        let removed = self.conn.remove_function("podcast_download_available", 2);
        let value = result?;
        removed?;
        Ok(value)
    }
    pub fn podcast_save_episode(&self, id: &str, remove: bool) -> Result<()> {
        let id = self.podcast_episode_id(id)?;
        if remove {
            self.conn
                .execute("DELETE FROM podcast_saved WHERE episode_id=?1", [id])?;
        } else {
            self.conn
                .execute("INSERT OR IGNORE INTO podcast_saved VALUES (?1)", [id])?;
        }
        Ok(())
    }
    pub fn podcast_dismiss_inbox(&self, id: &str) -> Result<()> {
        let id = self.podcast_episode_id(id)?;
        self.conn
            .execute("DELETE FROM podcast_inbox WHERE episode_id=?1", [id])?;
        Ok(())
    }
}
