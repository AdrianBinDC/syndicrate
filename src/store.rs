use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Instant;

use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::clients::{PodcastPerson, PodcastTranscript};
use crate::error::{Result, SyndicrateError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchSort {
    #[default]
    Relevance,
    Newest,
}

const CACHE_TOUCH_INTERVAL_SECS: i64 = 6 * 3_600;
const MAX_PAGE_LIMIT: usize = 200;

const SCHEMA: &str = r#"
PRAGMA foreign_keys = ON;
PRAGMA recursive_triggers = ON;

CREATE TABLE IF NOT EXISTS feeds (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    url                 TEXT NOT NULL UNIQUE,
    title               TEXT NOT NULL,
    description         TEXT,
    site_url            TEXT,
    feed_type           TEXT NOT NULL DEFAULT 'rss',
    podcastindex_id     INTEGER,
    etag                TEXT,
    last_modified       TEXT,
    last_fetched_at     INTEGER,
    freshness_ttl_secs  INTEGER,
    created_at          INTEGER NOT NULL,
    updated_at          INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS feed_tags (
    feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
    tag     TEXT NOT NULL,
    PRIMARY KEY (feed_id, tag)
);

CREATE INDEX IF NOT EXISTS idx_feed_tags_tag ON feed_tags(tag);

CREATE TABLE IF NOT EXISTS items (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    feed_id          INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
    guid             TEXT NOT NULL,
    title            TEXT NOT NULL,
    link             TEXT,
    author           TEXT,
    summary          TEXT,
    content_text     TEXT,
    published_at     INTEGER,
    audio_url        TEXT,
    audio_mime       TEXT,
    duration_secs    INTEGER,
    chapters_url     TEXT,
    transcripts_json TEXT,
    persons_json     TEXT,
    season           INTEGER,
    episode_number   INTEGER,
    cached_at        INTEGER NOT NULL,
    UNIQUE(feed_id, guid)
);

CREATE INDEX IF NOT EXISTS idx_items_feed_pub ON items(feed_id, published_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_items_pub ON items(published_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_items_cached_at ON items(cached_at);
CREATE INDEX IF NOT EXISTS idx_items_effective_pub
    ON items(COALESCE(published_at, cached_at) DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_items_feed_effective_pub
    ON items(feed_id, COALESCE(published_at, cached_at) DESC, id DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(
    title,
    summary,
    content_text,
    author,
    content='items',
    content_rowid='id'
);

CREATE TRIGGER IF NOT EXISTS items_ai AFTER INSERT ON items BEGIN
    INSERT INTO items_fts(rowid, title, summary, content_text, author)
    VALUES (new.id, new.title, COALESCE(new.summary, ''), COALESCE(new.content_text, ''), COALESCE(new.author, ''));
END;

CREATE TRIGGER IF NOT EXISTS items_ad AFTER DELETE ON items BEGIN
    INSERT INTO items_fts(items_fts, rowid, title, summary, content_text, author)
    VALUES ('delete', old.id, old.title, COALESCE(old.summary, ''), COALESCE(old.content_text, ''), COALESCE(old.author, ''));
END;

CREATE TRIGGER IF NOT EXISTS items_au AFTER UPDATE ON items
WHEN old.title IS NOT new.title
  OR old.summary IS NOT new.summary
  OR old.content_text IS NOT new.content_text
  OR old.author IS NOT new.author
BEGIN
    INSERT INTO items_fts(items_fts, rowid, title, summary, content_text, author)
    VALUES ('delete', old.id, old.title, COALESCE(old.summary, ''), COALESCE(old.content_text, ''), COALESCE(old.author, ''));
    INSERT INTO items_fts(rowid, title, summary, content_text, author)
    VALUES (new.id, new.title, COALESCE(new.summary, ''), COALESCE(new.content_text, ''), COALESCE(new.author, ''));
END;

CREATE TABLE IF NOT EXISTS search_cache (
    cache_key TEXT PRIMARY KEY,
    provider  TEXT NOT NULL,
    payload   TEXT NOT NULL,
    cached_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_search_cache_cached_at ON search_cache(cached_at);

CREATE TABLE IF NOT EXISTS item_analyses (
    item_id      INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    schema_hash  TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    model        TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    analyzed_at  INTEGER NOT NULL,
    PRIMARY KEY (item_id, schema_hash)
);

CREATE INDEX IF NOT EXISTS idx_item_analyses_analyzed_at ON item_analyses(analyzed_at);
"#;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct FeedRecord {
    pub id: i64,
    pub url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site_url: Option<String>,
    pub feed_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub podcastindex_id: Option<u64>,
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fetched_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness_ttl_secs: Option<u64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct CreateFeedInput {
    pub url: String,
    pub title: String,
    pub description: Option<String>,
    pub site_url: Option<String>,
    pub feed_type: String,
    pub tags: Vec<String>,
    pub freshness_ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateFeedPatch {
    pub url: Option<String>,
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub feed_type: Option<String>,
    pub tags: Option<Vec<String>>,
    pub freshness_ttl_secs: Option<Option<u64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct ItemRecord {
    pub id: i64,
    pub feed_id: i64,
    pub guid: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at_iso: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chapters_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcripts: Vec<PodcastTranscript>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub persons: Vec<PodcastPerson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<u64>,
    pub cached_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct NewItem {
    pub guid: String,
    pub title: String,
    pub link: Option<String>,
    pub author: Option<String>,
    pub summary: Option<String>,
    pub content_text: Option<String>,
    pub published_at: Option<i64>,
    pub audio_url: Option<String>,
    pub audio_mime: Option<String>,
    pub duration_secs: Option<u64>,
    pub chapters_url: Option<String>,
    pub transcripts: Vec<PodcastTranscript>,
    pub persons: Vec<PodcastPerson>,
    pub season: Option<u64>,
    pub episode_number: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct DigestItem {
    pub feed_id: i64,
    pub feed_title: String,
    pub feed_tags: Vec<String>,
    pub item: ItemRecord,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct PurgeSummary {
    pub items_deleted: usize,
    pub search_entries_deleted: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct StoreCounts {
    pub feeds: u64,
    pub cached_items: u64,
    pub cached_searches: u64,
    #[serde(default)]
    pub cached_analyses: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedItemAnalysis {
    pub item_id: i64,
    pub content_hash: String,
    pub model: String,
    pub payload_json: String,
    pub analyzed_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct FetchMetadataUpdate<'a> {
    pub etag: Option<&'a str>,
    pub last_modified: Option<&'a str>,
    pub title: Option<&'a str>,
    pub description: Option<&'a str>,
    pub site_url: Option<&'a str>,
    pub feed_type: Option<&'a str>,
    pub podcastindex_id: Option<u64>,
    pub final_url: Option<&'a str>,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| SyndicrateError::Store(format!("create db dir: {e}")))?;
            }
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000i64)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        Self::migrate(&conn)?;
        Ok(Self { conn })
    }

    fn migrate(conn: &Connection) -> Result<()> {
        ensure_column(conn, "feeds", "podcastindex_id", "INTEGER")?;
        ensure_column(conn, "items", "chapters_url", "TEXT")?;
        ensure_column(conn, "items", "transcripts_json", "TEXT")?;
        ensure_column(conn, "items", "persons_json", "TEXT")?;
        ensure_column(conn, "items", "season", "INTEGER")?;
        ensure_column(conn, "items", "episode_number", "INTEGER")?;
        // Upgrade legacy unconditional `items_au` trigger so FTS5 only
        // re-indexes when indexed text columns actually change.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_items_effective_pub
                 ON items(COALESCE(published_at, cached_at) DESC, id DESC);
             CREATE INDEX IF NOT EXISTS idx_items_feed_effective_pub
                 ON items(feed_id, COALESCE(published_at, cached_at) DESC, id DESC);
             DROP TRIGGER IF EXISTS items_au;
             CREATE TRIGGER items_au AFTER UPDATE ON items
             WHEN old.title IS NOT new.title
               OR old.summary IS NOT new.summary
               OR old.content_text IS NOT new.content_text
               OR old.author IS NOT new.author
             BEGIN
                 INSERT INTO items_fts(items_fts, rowid, title, summary, content_text, author)
                 VALUES ('delete', old.id, old.title, COALESCE(old.summary, ''), COALESCE(old.content_text, ''), COALESCE(old.author, ''));
                 INSERT INTO items_fts(rowid, title, summary, content_text, author)
                 VALUES (new.id, new.title, COALESCE(new.summary, ''), COALESCE(new.content_text, ''), COALESCE(new.author, ''));
             END;
             CREATE TABLE IF NOT EXISTS item_analyses (
                 item_id      INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
                 schema_hash  TEXT NOT NULL,
                 content_hash TEXT NOT NULL,
                 model        TEXT NOT NULL,
                 payload_json TEXT NOT NULL,
                 analyzed_at  INTEGER NOT NULL,
                 PRIMARY KEY (item_id, schema_hash)
             );
             CREATE INDEX IF NOT EXISTS idx_item_analyses_analyzed_at ON item_analyses(analyzed_at);",
        )?;
        Ok(())
    }

    pub fn create_feed(&self, input: CreateFeedInput, now: i64) -> Result<FeedRecord> {
        let normalized_tags = normalize_tags(&input.tags);
        let ttl: Option<i64> = input.freshness_ttl_secs.map(|v| v as i64);

        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO feeds (url, title, description, site_url, feed_type, freshness_ttl_secs, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                input.url,
                input.title,
                input.description,
                input.site_url,
                input.feed_type,
                ttl,
                now
            ],
        )
        .map_err(map_feed_url_unique_err)?;
        let feed_id = tx.last_insert_rowid();
        for tag in &normalized_tags {
            tx.execute(
                "INSERT OR IGNORE INTO feed_tags (feed_id, tag) VALUES (?1, ?2)",
                params![feed_id, tag],
            )?;
        }
        tx.commit()?;

        self.get_feed(feed_id)?
            .ok_or_else(|| SyndicrateError::Store("inserted feed missing".into()))
    }

    pub fn get_feed(&self, id: i64) -> Result<Option<FeedRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, url, title, description, site_url, feed_type, podcastindex_id, etag,
                    last_modified, last_fetched_at, freshness_ttl_secs, created_at, updated_at
             FROM feeds WHERE id = ?1",
        )?;
        let row = stmt
            .query_row(params![id], |r| {
                Ok(FeedRecord {
                    id: r.get(0)?,
                    url: r.get(1)?,
                    title: r.get(2)?,
                    description: r.get(3)?,
                    site_url: r.get(4)?,
                    feed_type: r.get(5)?,
                    podcastindex_id: r
                        .get::<_, Option<i64>>(6)?
                        .and_then(|v| u64::try_from(v).ok()),
                    tags: Vec::new(),
                    etag: r.get(7)?,
                    last_modified: r.get(8)?,
                    last_fetched_at: r.get(9)?,
                    freshness_ttl_secs: r.get::<_, Option<i64>>(10)?.map(|v| v as u64),
                    created_at: r.get(11)?,
                    updated_at: r.get(12)?,
                })
            })
            .optional()?;

        match row {
            Some(mut feed) => {
                feed.tags = self.get_tags(feed.id)?;
                Ok(Some(feed))
            }
            None => Ok(None),
        }
    }

    pub fn get_feed_by_url(&self, url: &str) -> Result<Option<FeedRecord>> {
        let id: Option<i64> = self
            .conn
            .query_row("SELECT id FROM feeds WHERE url = ?1", params![url], |r| {
                r.get(0)
            })
            .optional()?;
        match id {
            Some(id) => self.get_feed(id),
            None => Ok(None),
        }
    }

    pub fn list_feeds(
        &self,
        tag: Option<&str>,
        feed_type: Option<&str>,
    ) -> Result<Vec<FeedRecord>> {
        let normalized_tag = tag.map(normalize_tag).filter(|t| !t.is_empty());
        let normalized_type = feed_type
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty());

        let ids: Vec<i64> = match (&normalized_tag, &normalized_type) {
            (Some(t), Some(ft)) => {
                let mut stmt = self.conn.prepare(
                    "SELECT f.id FROM feeds f
                     JOIN feed_tags ft ON ft.feed_id = f.id
                     WHERE ft.tag = ?1 AND f.feed_type = ?2
                     ORDER BY f.title COLLATE NOCASE ASC, f.id ASC",
                )?;
                let rows = stmt.query_map(params![t, ft], |r| r.get(0))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            }
            (Some(t), None) => {
                let mut stmt = self.conn.prepare(
                    "SELECT f.id FROM feeds f
                     JOIN feed_tags ft ON ft.feed_id = f.id
                     WHERE ft.tag = ?1
                     ORDER BY f.title COLLATE NOCASE ASC, f.id ASC",
                )?;
                let rows = stmt.query_map(params![t], |r| r.get(0))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            }
            (None, Some(ft)) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id FROM feeds
                     WHERE feed_type = ?1
                     ORDER BY title COLLATE NOCASE ASC, id ASC",
                )?;
                let rows = stmt.query_map(params![ft], |r| r.get(0))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            }
            (None, None) => {
                let mut stmt = self
                    .conn
                    .prepare("SELECT id FROM feeds ORDER BY title COLLATE NOCASE ASC, id ASC")?;
                let rows = stmt.query_map([], |r| r.get(0))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            }
        };

        let mut feeds = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(feed) = self.get_feed(id)? {
                feeds.push(feed);
            }
        }
        Ok(feeds)
    }

    pub fn list_tags(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT tag FROM feed_tags ORDER BY tag ASC")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn update_feed(&self, id: i64, patch: UpdateFeedPatch, now: i64) -> Result<FeedRecord> {
        let existing = self
            .get_feed(id)?
            .ok_or_else(|| SyndicrateError::NotFound(format!("feed {id}")))?;

        let url_changed = patch.url.as_ref().is_some_and(|u| u != &existing.url);
        let new_url = patch.url.unwrap_or(existing.url);
        let new_title = patch.title.unwrap_or(existing.title);
        let new_desc = match patch.description {
            Some(v) => v,
            None => existing.description,
        };
        let new_type = patch.feed_type.unwrap_or(existing.feed_type);
        let new_ttl: Option<i64> = match patch.freshness_ttl_secs {
            Some(v) => v.map(|n| n as i64),
            None => existing.freshness_ttl_secs.map(|n| n as i64),
        };

        let tx = self.conn.unchecked_transaction()?;
        if url_changed {
            // Reset HTTP validators and PodcastIndex ID when the URL changes so the next read fetches fresh data.
            tx.execute(
                "UPDATE feeds
                 SET url = ?1, title = ?2, description = ?3, feed_type = ?4,
                     freshness_ttl_secs = ?5, podcastindex_id = NULL, etag = NULL,
                     last_modified = NULL, last_fetched_at = NULL, updated_at = ?6
                 WHERE id = ?7",
                params![new_url, new_title, new_desc, new_type, new_ttl, now, id],
            )
            .map_err(map_feed_url_unique_err)?;
        } else {
            tx.execute(
                "UPDATE feeds
                 SET url = ?1, title = ?2, description = ?3, feed_type = ?4,
                     freshness_ttl_secs = ?5, updated_at = ?6
                 WHERE id = ?7",
                params![new_url, new_title, new_desc, new_type, new_ttl, now, id],
            )?;
        }

        if let Some(tags) = patch.tags {
            tx.execute("DELETE FROM feed_tags WHERE feed_id = ?1", params![id])?;
            for tag in normalize_tags(&tags) {
                tx.execute(
                    "INSERT OR IGNORE INTO feed_tags (feed_id, tag) VALUES (?1, ?2)",
                    params![id, tag],
                )?;
            }
        }
        tx.commit()?;

        self.get_feed(id)?
            .ok_or_else(|| SyndicrateError::NotFound(format!("feed {id}")))
    }

    pub fn delete_feed(&self, id: i64) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        // Delete items explicitly first so FTS5 delete triggers always run cleanly.
        tx.execute("DELETE FROM items WHERE feed_id = ?1", params![id])?;
        let deleted = tx.execute("DELETE FROM feeds WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    pub fn record_fetch_metadata(
        &self,
        feed_id: i64,
        now: i64,
        meta: FetchMetadataUpdate<'_>,
    ) -> Result<()> {
        let existing = self
            .get_feed(feed_id)?
            .ok_or_else(|| SyndicrateError::NotFound(format!("feed {feed_id}")))?;

        let title = meta
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(&existing.title);
        let description = meta.description.or(existing.description.as_deref());
        let site_url = meta.site_url.or(existing.site_url.as_deref());
        let feed_type = meta.feed_type.unwrap_or(&existing.feed_type);
        let podcastindex_id: Option<i64> = meta
            .podcastindex_id
            .or(existing.podcastindex_id)
            .and_then(|v| i64::try_from(v).ok());
        let etag = meta.etag.or(existing.etag.as_deref());
        let last_modified = meta.last_modified.or(existing.last_modified.as_deref());
        let url = meta.final_url.unwrap_or(&existing.url);

        self.conn
            .execute(
                "UPDATE feeds
                 SET url = ?1, title = ?2, description = ?3, site_url = ?4, feed_type = ?5,
                     podcastindex_id = ?6, etag = ?7, last_modified = ?8,
                     last_fetched_at = ?9, updated_at = ?9
                 WHERE id = ?10",
                params![
                    url,
                    title,
                    description,
                    site_url,
                    feed_type,
                    podcastindex_id,
                    etag,
                    last_modified,
                    now,
                    feed_id
                ],
            )
            .map_err(map_feed_url_unique_err)?;
        Ok(())
    }

    pub fn upsert_items(&self, feed_id: i64, items: &[NewItem], now: i64) -> Result<usize> {
        let start = Instant::now();
        let tx = self.conn.unchecked_transaction()?;
        let mut count = 0usize;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO items (
                    feed_id, guid, title, link, author, summary, content_text,
                    published_at, audio_url, audio_mime, duration_secs,
                    chapters_url, transcripts_json, persons_json, season, episode_number, cached_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                ON CONFLICT(feed_id, guid) DO UPDATE SET
                    title = excluded.title,
                    link = excluded.link,
                    author = excluded.author,
                    summary = excluded.summary,
                    content_text = excluded.content_text,
                    published_at = COALESCE(excluded.published_at, items.published_at),
                    audio_url = excluded.audio_url,
                    audio_mime = excluded.audio_mime,
                    duration_secs = excluded.duration_secs,
                    chapters_url = COALESCE(excluded.chapters_url, items.chapters_url),
                    transcripts_json = COALESCE(excluded.transcripts_json, items.transcripts_json),
                    persons_json = COALESCE(excluded.persons_json, items.persons_json),
                    season = COALESCE(excluded.season, items.season),
                    episode_number = COALESCE(excluded.episode_number, items.episode_number),
                    cached_at = excluded.cached_at
                WHERE items.title IS NOT excluded.title
                   OR items.link IS NOT excluded.link
                   OR items.author IS NOT excluded.author
                   OR items.summary IS NOT excluded.summary
                   OR items.content_text IS NOT excluded.content_text
                   OR COALESCE(excluded.published_at, items.published_at) IS NOT items.published_at
                   OR items.audio_url IS NOT excluded.audio_url
                   OR items.audio_mime IS NOT excluded.audio_mime
                   OR items.duration_secs IS NOT excluded.duration_secs
                   OR COALESCE(excluded.chapters_url, items.chapters_url) IS NOT items.chapters_url
                   OR COALESCE(excluded.transcripts_json, items.transcripts_json) IS NOT items.transcripts_json
                   OR COALESCE(excluded.persons_json, items.persons_json) IS NOT items.persons_json
                   OR COALESCE(excluded.season, items.season) IS NOT items.season
                   OR COALESCE(excluded.episode_number, items.episode_number) IS NOT items.episode_number
                   OR (excluded.cached_at - items.cached_at) >= ?18",
            )?;
            for item in items {
                let transcripts_json = if item.transcripts.is_empty() {
                    None
                } else {
                    serde_json::to_string(&item.transcripts).ok()
                };
                let persons_json = if item.persons.is_empty() {
                    None
                } else {
                    serde_json::to_string(&item.persons).ok()
                };
                stmt.execute(params![
                    feed_id,
                    item.guid,
                    item.title,
                    item.link,
                    item.author,
                    item.summary,
                    item.content_text,
                    item.published_at,
                    item.audio_url,
                    item.audio_mime,
                    item.duration_secs.map(|d| d as i64),
                    item.chapters_url,
                    transcripts_json,
                    persons_json,
                    item.season.map(|s| s as i64),
                    item.episode_number.map(|e| e as i64),
                    now,
                    CACHE_TOUCH_INTERVAL_SECS
                ])?;
                count += 1;
            }
        }
        tx.commit()?;
        debug!(
            feed_id,
            input_items = items.len(),
            upserted = count,
            duration_ms = start.elapsed().as_millis() as u64,
            "items upserted"
        );
        Ok(count)
    }

    pub fn list_items(
        &self,
        feed_id: i64,
        limit: usize,
        offset: usize,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<Vec<ItemRecord>> {
        let start = Instant::now();
        let limit = limit.min(MAX_PAGE_LIMIT) as i64;
        let offset = offset as i64;
        let since_bound = since.unwrap_or(i64::MIN);
        let until_bound = until.unwrap_or(i64::MAX);

        let mut stmt = self.conn.prepare(
            "SELECT id, feed_id, guid, title, link, author, summary, content_text,
                    published_at, audio_url, audio_mime, duration_secs,
                    chapters_url, transcripts_json, persons_json, season, episode_number, cached_at
             FROM items
             WHERE feed_id = ?1
               AND COALESCE(published_at, cached_at) >= ?2
               AND COALESCE(published_at, cached_at) <= ?3
             ORDER BY COALESCE(published_at, cached_at) DESC, id DESC
             LIMIT ?4 OFFSET ?5",
        )?;

        let rows = stmt.query_map(
            params![feed_id, since_bound, until_bound, limit, offset],
            row_to_item,
        )?;
        let returned = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        debug!(
            feed_id,
            limit,
            offset,
            returned = returned.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "items listed"
        );
        Ok(returned)
    }

    pub fn count_items(
        &self,
        feed_id: i64,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<usize> {
        let start = Instant::now();
        let since_bound = since.unwrap_or(i64::MIN);
        let until_bound = until.unwrap_or(i64::MAX);
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*)
             FROM items
             WHERE feed_id = ?1
               AND COALESCE(published_at, cached_at) >= ?2
               AND COALESCE(published_at, cached_at) <= ?3",
            params![feed_id, since_bound, until_bound],
            |r| r.get(0),
        )?;
        let total = usize::try_from(count).unwrap_or(0);
        debug!(
            feed_id,
            total,
            duration_ms = start.elapsed().as_millis() as u64,
            "items counted"
        );
        Ok(total)
    }

    pub fn list_items_with_total(
        &self,
        feed_id: i64,
        limit: usize,
        offset: usize,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<(Vec<ItemRecord>, usize)> {
        let items = self.list_items(feed_id, limit, offset, since, until)?;
        let capped_limit = limit.min(MAX_PAGE_LIMIT);
        let total = if items.len() < capped_limit && (offset == 0 || !items.is_empty()) {
            offset.saturating_add(items.len())
        } else {
            self.count_items(feed_id, since, until)?
        };
        Ok((items, total))
    }

    pub fn list_digest(
        &self,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DigestItem>> {
        self.list_digest_filtered(tag, None, since, until, limit, offset)
    }

    pub fn list_digest_filtered(
        &self,
        tag: Option<&str>,
        feed_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DigestItem>> {
        let start = Instant::now();
        let normalized_tag = tag.map(normalize_tag).filter(|t| !t.is_empty());
        let normalized_type = feed_type
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty());
        let limit = limit.min(MAX_PAGE_LIMIT) as i64;
        let offset = offset as i64;
        let since_bound = since.unwrap_or(i64::MIN);
        let until_bound = until.unwrap_or(i64::MAX);

        let raw: Vec<(ItemRecord, String)> = if let Some(t) = &normalized_tag {
            let mut stmt = self.conn.prepare(
                "SELECT i.id, i.feed_id, i.guid, i.title, i.link, i.author, i.summary,
                        i.content_text, i.published_at, i.audio_url, i.audio_mime,
                        i.duration_secs, i.chapters_url, i.transcripts_json, i.persons_json,
                        i.season, i.episode_number, i.cached_at, f.title
                 FROM items i
                 JOIN feeds f ON f.id = i.feed_id
                 JOIN feed_tags ft ON ft.feed_id = f.id
                 WHERE ft.tag = ?1
                   AND (?2 IS NULL OR f.feed_type = ?2)
                   AND COALESCE(i.published_at, i.cached_at) >= ?3
                   AND COALESCE(i.published_at, i.cached_at) <= ?4
                 ORDER BY COALESCE(i.published_at, i.cached_at) DESC, i.id DESC
                 LIMIT ?5 OFFSET ?6",
            )?;
            let rows = stmt.query_map(
                params![t, normalized_type, since_bound, until_bound, limit, offset],
                |r| Ok((row_to_item(r)?, r.get::<_, String>(18)?)),
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT i.id, i.feed_id, i.guid, i.title, i.link, i.author, i.summary,
                        i.content_text, i.published_at, i.audio_url, i.audio_mime,
                        i.duration_secs, i.chapters_url, i.transcripts_json, i.persons_json,
                        i.season, i.episode_number, i.cached_at, f.title
                 FROM items i
                 JOIN feeds f ON f.id = i.feed_id
                 WHERE (?1 IS NULL OR f.feed_type = ?1)
                   AND COALESCE(i.published_at, i.cached_at) >= ?2
                   AND COALESCE(i.published_at, i.cached_at) <= ?3
                 ORDER BY COALESCE(i.published_at, i.cached_at) DESC, i.id DESC
                 LIMIT ?4 OFFSET ?5",
            )?;
            let rows = stmt.query_map(
                params![normalized_type, since_bound, until_bound, limit, offset],
                |r| Ok((row_to_item(r)?, r.get::<_, String>(18)?)),
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };

        let results = self.hydrate_digest_items(raw)?;
        debug!(
            has_tag = normalized_tag.is_some(),
            has_feed_type = normalized_type.is_some(),
            limit,
            offset,
            returned = results.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "digest queried"
        );
        Ok(results)
    }

    pub fn count_digest(
        &self,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<usize> {
        self.count_digest_filtered(tag, None, since, until)
    }

    pub fn count_digest_filtered(
        &self,
        tag: Option<&str>,
        feed_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<usize> {
        let start = Instant::now();
        let normalized_tag = tag.map(normalize_tag).filter(|t| !t.is_empty());
        let normalized_type = feed_type
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty());
        let since_bound = since.unwrap_or(i64::MIN);
        let until_bound = until.unwrap_or(i64::MAX);

        let count: i64 = if let Some(t) = &normalized_tag {
            self.conn.query_row(
                "SELECT COUNT(*)
                 FROM items i
                 JOIN feeds f ON f.id = i.feed_id
                 JOIN feed_tags ft ON ft.feed_id = i.feed_id
                 WHERE ft.tag = ?1
                   AND (?2 IS NULL OR f.feed_type = ?2)
                   AND COALESCE(i.published_at, i.cached_at) >= ?3
                   AND COALESCE(i.published_at, i.cached_at) <= ?4",
                params![t, normalized_type, since_bound, until_bound],
                |r| r.get(0),
            )?
        } else {
            self.conn.query_row(
                "SELECT COUNT(*)
                 FROM items i
                 JOIN feeds f ON f.id = i.feed_id
                 WHERE (?1 IS NULL OR f.feed_type = ?1)
                   AND COALESCE(i.published_at, i.cached_at) >= ?2
                   AND COALESCE(i.published_at, i.cached_at) <= ?3",
                params![normalized_type, since_bound, until_bound],
                |r| r.get(0),
            )?
        };
        let total = usize::try_from(count).unwrap_or(0);
        debug!(
            has_tag = normalized_tag.is_some(),
            has_feed_type = normalized_type.is_some(),
            total,
            duration_ms = start.elapsed().as_millis() as u64,
            "digest counted"
        );
        Ok(total)
    }

    pub fn list_digest_with_total(
        &self,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<DigestItem>, usize)> {
        self.list_digest_filtered_with_total(tag, None, since, until, limit, offset)
    }

    pub fn list_digest_filtered_with_total(
        &self,
        tag: Option<&str>,
        feed_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<DigestItem>, usize)> {
        let items = self.list_digest_filtered(tag, feed_type, since, until, limit, offset)?;
        let capped_limit = limit.min(MAX_PAGE_LIMIT);
        let total = if items.len() < capped_limit && (offset == 0 || !items.is_empty()) {
            offset.saturating_add(items.len())
        } else {
            self.count_digest_filtered(tag, feed_type, since, until)?
        };
        Ok((items, total))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_items(
        &self,
        query: &str,
        feed_id: Option<i64>,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DigestItem>> {
        self.search_items_filtered(
            query,
            feed_id,
            tag,
            None,
            since,
            until,
            SearchSort::Relevance,
            limit,
            offset,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_items_filtered(
        &self,
        query: &str,
        feed_id: Option<i64>,
        tag: Option<&str>,
        feed_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        sort: SearchSort,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DigestItem>> {
        let start = Instant::now();
        let fts_query = sanitize_fts5_query(query)?;
        let normalized_tag = tag.map(normalize_tag).filter(|t| !t.is_empty());
        let normalized_type = feed_type
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty());
        let limit = limit.min(MAX_PAGE_LIMIT) as i64;
        let offset = offset as i64;
        let order_clause = match sort {
            SearchSort::Relevance => "bm25(items_fts), COALESCE(i.published_at, i.cached_at) DESC",
            SearchSort::Newest => "COALESCE(i.published_at, i.cached_at) DESC, bm25(items_fts)",
        };

        let raw: Vec<(ItemRecord, String)> = if let Some(t) = &normalized_tag {
            let sql = format!(
                "SELECT i.id, i.feed_id, i.guid, i.title, i.link, i.author, i.summary,
                        i.content_text, i.published_at, i.audio_url, i.audio_mime,
                        i.duration_secs, i.chapters_url, i.transcripts_json, i.persons_json,
                        i.season, i.episode_number, i.cached_at, f.title
                 FROM items_fts fts
                 JOIN items i ON i.id = fts.rowid
                 JOIN feeds f ON f.id = i.feed_id
                 JOIN feed_tags ft ON ft.feed_id = f.id
                 WHERE items_fts MATCH ?1
                   AND ft.tag = ?2
                   AND (?3 IS NULL OR f.feed_type = ?3)
                   AND (?4 IS NULL OR i.feed_id = ?4)
                   AND (?5 IS NULL OR COALESCE(i.published_at, i.cached_at) >= ?5)
                   AND (?6 IS NULL OR COALESCE(i.published_at, i.cached_at) <= ?6)
                 ORDER BY {order_clause}
                 LIMIT ?7 OFFSET ?8"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params![
                    fts_query,
                    t,
                    normalized_type,
                    feed_id,
                    since,
                    until,
                    limit,
                    offset
                ],
                |r| Ok((row_to_item(r)?, r.get::<_, String>(18)?)),
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let sql = format!(
                "SELECT i.id, i.feed_id, i.guid, i.title, i.link, i.author, i.summary,
                        i.content_text, i.published_at, i.audio_url, i.audio_mime,
                        i.duration_secs, i.chapters_url, i.transcripts_json, i.persons_json,
                        i.season, i.episode_number, i.cached_at, f.title
                 FROM items_fts fts
                 JOIN items i ON i.id = fts.rowid
                 JOIN feeds f ON f.id = i.feed_id
                 WHERE items_fts MATCH ?1
                   AND (?2 IS NULL OR f.feed_type = ?2)
                   AND (?3 IS NULL OR i.feed_id = ?3)
                   AND (?4 IS NULL OR COALESCE(i.published_at, i.cached_at) >= ?4)
                   AND (?5 IS NULL OR COALESCE(i.published_at, i.cached_at) <= ?5)
                 ORDER BY {order_clause}
                 LIMIT ?6 OFFSET ?7"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params![
                    fts_query,
                    normalized_type,
                    feed_id,
                    since,
                    until,
                    limit,
                    offset
                ],
                |r| Ok((row_to_item(r)?, r.get::<_, String>(18)?)),
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let results = self.hydrate_digest_items(raw)?;
        debug!(
            has_feed_id = feed_id.is_some(),
            has_tag = normalized_tag.is_some(),
            has_feed_type = normalized_type.is_some(),
            sort = ?sort,
            limit,
            offset,
            returned = results.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "items searched"
        );
        Ok(results)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn count_search_items(
        &self,
        query: &str,
        feed_id: Option<i64>,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<usize> {
        self.count_search_items_filtered(query, feed_id, tag, None, since, until)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn count_search_items_filtered(
        &self,
        query: &str,
        feed_id: Option<i64>,
        tag: Option<&str>,
        feed_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<usize> {
        let start = Instant::now();
        let fts_query = sanitize_fts5_query(query)?;
        let normalized_tag = tag.map(normalize_tag).filter(|t| !t.is_empty());
        let normalized_type = feed_type
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty());

        let count: i64 = if let Some(t) = &normalized_tag {
            self.conn.query_row(
                "SELECT COUNT(*)
                 FROM items_fts fts
                 JOIN items i ON i.id = fts.rowid
                 JOIN feeds f ON f.id = i.feed_id
                 JOIN feed_tags ft ON ft.feed_id = i.feed_id
                 WHERE items_fts MATCH ?1
                   AND ft.tag = ?2
                   AND (?3 IS NULL OR f.feed_type = ?3)
                   AND (?4 IS NULL OR i.feed_id = ?4)
                   AND (?5 IS NULL OR COALESCE(i.published_at, i.cached_at) >= ?5)
                   AND (?6 IS NULL OR COALESCE(i.published_at, i.cached_at) <= ?6)",
                params![fts_query, t, normalized_type, feed_id, since, until],
                |r| r.get(0),
            )?
        } else {
            self.conn.query_row(
                "SELECT COUNT(*)
                 FROM items_fts fts
                 JOIN items i ON i.id = fts.rowid
                 JOIN feeds f ON f.id = i.feed_id
                 WHERE items_fts MATCH ?1
                   AND (?2 IS NULL OR f.feed_type = ?2)
                   AND (?3 IS NULL OR i.feed_id = ?3)
                   AND (?4 IS NULL OR COALESCE(i.published_at, i.cached_at) >= ?4)
                   AND (?5 IS NULL OR COALESCE(i.published_at, i.cached_at) <= ?5)",
                params![fts_query, normalized_type, feed_id, since, until],
                |r| r.get(0),
            )?
        };
        let total = usize::try_from(count).unwrap_or(0);
        debug!(
            has_feed_id = feed_id.is_some(),
            has_tag = normalized_tag.is_some(),
            has_feed_type = normalized_type.is_some(),
            total,
            duration_ms = start.elapsed().as_millis() as u64,
            "search counted"
        );
        Ok(total)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_items_with_total(
        &self,
        query: &str,
        feed_id: Option<i64>,
        tag: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<DigestItem>, usize)> {
        self.search_items_filtered_with_total(
            query,
            feed_id,
            tag,
            None,
            since,
            until,
            SearchSort::Relevance,
            limit,
            offset,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_items_filtered_with_total(
        &self,
        query: &str,
        feed_id: Option<i64>,
        tag: Option<&str>,
        feed_type: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        sort: SearchSort,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<DigestItem>, usize)> {
        let items = self.search_items_filtered(
            query, feed_id, tag, feed_type, since, until, sort, limit, offset,
        )?;
        let capped_limit = limit.min(MAX_PAGE_LIMIT);
        let total = if items.len() < capped_limit && (offset == 0 || !items.is_empty()) {
            offset.saturating_add(items.len())
        } else {
            self.count_search_items_filtered(query, feed_id, tag, feed_type, since, until)?
        };
        Ok((items, total))
    }

    fn hydrate_digest_items(&self, raw: Vec<(ItemRecord, String)>) -> Result<Vec<DigestItem>> {
        let mut tags_by_feed: HashMap<i64, Vec<String>> = HashMap::new();
        let mut results = Vec::with_capacity(raw.len());
        for (item, feed_title) in raw {
            let feed_tags = match tags_by_feed.get(&item.feed_id) {
                Some(tags) => tags.clone(),
                None => {
                    let tags = self.get_tags(item.feed_id)?;
                    tags_by_feed.insert(item.feed_id, tags.clone());
                    tags
                }
            };
            results.push(DigestItem {
                feed_id: item.feed_id,
                feed_title,
                feed_tags,
                item,
            });
        }
        Ok(results)
    }

    pub fn get_search_cache(
        &self,
        cache_key: &str,
        min_cached_at: i64,
    ) -> Result<Option<(String, String, i64)>> {
        let start = Instant::now();
        let row = self
            .conn
            .query_row(
                "SELECT provider, payload, cached_at
                 FROM search_cache
                 WHERE cache_key = ?1 AND cached_at >= ?2",
                params![cache_key, min_cached_at],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        debug!(
            hit = row.is_some(),
            duration_ms = start.elapsed().as_millis() as u64,
            "search cache lookup"
        );
        Ok(row)
    }

    pub fn put_search_cache(
        &self,
        cache_key: &str,
        provider: &str,
        payload: &str,
        now: i64,
    ) -> Result<()> {
        let start = Instant::now();
        self.conn.execute(
            "INSERT INTO search_cache (cache_key, provider, payload, cached_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(cache_key) DO UPDATE SET
                 provider = excluded.provider,
                 payload = excluded.payload,
                 cached_at = excluded.cached_at",
            params![cache_key, provider, payload, now],
        )?;
        debug!(
            duration_ms = start.elapsed().as_millis() as u64,
            "search cache stored"
        );
        Ok(())
    }

    /// Retrieve cached NER analyses for the given item IDs and schema hash.
    ///
    /// Queries in chunks of at most 500 IDs to stay well below SQLite's bind
    /// parameter limit. Returns an empty map when `item_ids` is empty.
    pub fn get_item_analyses(
        &self,
        item_ids: &[i64],
        schema_hash: &str,
    ) -> Result<HashMap<i64, CachedItemAnalysis>> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let start = Instant::now();

        const CHUNK_SIZE: usize = 500;
        let mut results = HashMap::with_capacity(item_ids.len());

        for chunk in item_ids.chunks(CHUNK_SIZE) {
            let placeholders: Vec<String> = chunk.iter().map(|_| "?".to_string()).collect();
            let sql = format!(
                "SELECT item_id, content_hash, model, payload_json, analyzed_at
                 FROM item_analyses
                 WHERE schema_hash = ?1
                   AND item_id IN ({})",
                placeholders.join(", ")
            );
            let mut stmt = self.conn.prepare(&sql)?;

            let mut params_vec: Vec<&dyn rusqlite::ToSql> = vec![&schema_hash];
            for id in chunk {
                params_vec.push(id);
            }

            let rows = stmt.query_map(rusqlite::params_from_iter(params_vec), |r| {
                Ok(CachedItemAnalysis {
                    item_id: r.get(0)?,
                    content_hash: r.get(1)?,
                    model: r.get(2)?,
                    payload_json: r.get(3)?,
                    analyzed_at: r.get(4)?,
                })
            })?;

            for analysis in rows {
                let analysis = analysis?;
                results.insert(analysis.item_id, analysis);
            }
        }

        debug!(
            requested = item_ids.len(),
            found = results.len(),
            duration_ms = start.elapsed().as_millis() as u64,
            "item analyses looked up"
        );
        Ok(results)
    }

    /// Upsert NER analysis results for multiple items under a single schema hash.
    ///
    /// Each entry is `(item_id, content_hash, payload_json)`. Returns the number
    /// of entries processed.
    pub fn upsert_item_analyses(
        &self,
        schema_hash: &str,
        model: &str,
        entries: &[(i64, String, String)],
        now: i64,
    ) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let start = Instant::now();

        let tx = self.conn.unchecked_transaction()?;
        let mut count = 0usize;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO item_analyses (item_id, schema_hash, content_hash, model, payload_json, analyzed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(item_id, schema_hash) DO UPDATE SET
                     content_hash = excluded.content_hash,
                     model = excluded.model,
                     payload_json = excluded.payload_json,
                     analyzed_at = excluded.analyzed_at",
            )?;
            for (item_id, content_hash, payload_json) in entries {
                stmt.execute(params![
                    item_id,
                    schema_hash,
                    content_hash,
                    model,
                    payload_json,
                    now
                ])?;
                count += 1;
            }
        }
        tx.commit()?;
        debug!(
            input_entries = entries.len(),
            stored = count,
            duration_ms = start.elapsed().as_millis() as u64,
            "item analyses stored"
        );
        Ok(count)
    }

    /// Evict items and search cache entries older than `cutoff_ts`.
    pub fn purge_expired(&self, cutoff_ts: i64) -> Result<PurgeSummary> {
        let start = Instant::now();
        let tx = self.conn.unchecked_transaction()?;
        let items_deleted =
            tx.execute("DELETE FROM items WHERE cached_at < ?1", params![cutoff_ts])?;
        let search_entries_deleted = tx.execute(
            "DELETE FROM search_cache WHERE cached_at < ?1",
            params![cutoff_ts],
        )?;
        tx.execute(
            "DELETE FROM item_analyses WHERE analyzed_at < ?1",
            params![cutoff_ts],
        )?;
        // If a feed's last fetch is older than the retention cutoff, clear its fetch metadata
        // so the next read forces a full refresh instead of relying on expired validators.
        tx.execute(
            "UPDATE feeds
             SET last_fetched_at = NULL, etag = NULL, last_modified = NULL
             WHERE last_fetched_at IS NOT NULL AND last_fetched_at < ?1",
            params![cutoff_ts],
        )?;
        tx.commit()?;
        debug!(
            items_deleted,
            search_entries_deleted,
            duration_ms = start.elapsed().as_millis() as u64,
            "cache purged"
        );
        Ok(PurgeSummary {
            items_deleted,
            search_entries_deleted,
        })
    }

    /// Clear all cached items and search cache while preserving feed subscriptions.
    pub fn purge_all_cache(&self) -> Result<PurgeSummary> {
        let start = Instant::now();
        let tx = self.conn.unchecked_transaction()?;
        let items_deleted = tx.execute("DELETE FROM items", [])?;
        let search_entries_deleted = tx.execute("DELETE FROM search_cache", [])?;
        tx.execute("DELETE FROM item_analyses", [])?;
        tx.execute(
            "UPDATE feeds SET last_fetched_at = NULL, etag = NULL, last_modified = NULL",
            [],
        )?;
        tx.commit()?;
        debug!(
            items_deleted,
            search_entries_deleted,
            duration_ms = start.elapsed().as_millis() as u64,
            "cache purged"
        );
        Ok(PurgeSummary {
            items_deleted,
            search_entries_deleted,
        })
    }

    pub fn counts(&self) -> Result<StoreCounts> {
        let start = Instant::now();
        let feeds: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM feeds", [], |r| r.get(0))?;
        let cached_items: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))?;
        let cached_searches: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM search_cache", [], |r| r.get(0))?;
        let cached_analyses: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM item_analyses", [], |r| r.get(0))?;
        let counts = StoreCounts {
            feeds: feeds as u64,
            cached_items: cached_items as u64,
            cached_searches: cached_searches as u64,
            cached_analyses: cached_analyses as u64,
        };
        debug!(
            feeds = counts.feeds,
            cached_items = counts.cached_items,
            cached_searches = counts.cached_searches,
            cached_analyses = counts.cached_analyses,
            duration_ms = start.elapsed().as_millis() as u64,
            "store counts read"
        );
        Ok(counts)
    }

    fn get_tags(&self, feed_id: i64) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT tag FROM feed_tags WHERE feed_id = ?1 ORDER BY tag ASC")?;
        let rows = stmt.query_map(params![feed_id], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }
}

fn map_feed_url_unique_err(err: rusqlite::Error) -> SyndicrateError {
    match &err {
        rusqlite::Error::SqliteFailure(code, _)
            if code.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
        {
            SyndicrateError::Conflict("feed URL is already subscribed".into())
        }
        _ => err.into(),
    }
}

fn ensure_column(conn: &Connection, table: &str, column: &str, col_type: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !existing.iter().any(|c| c == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {col_type}"),
            [],
        )?;
    }
    Ok(())
}

/// Format an optional Unix epoch seconds timestamp as an RFC3339 UTC string.
pub fn format_unix_rfc3339(ts: Option<i64>) -> Option<String> {
    ts.and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn row_to_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<ItemRecord> {
    let published_at: Option<i64> = r.get(8)?;
    let transcripts_json: Option<String> = r.get(13)?;
    let persons_json: Option<String> = r.get(14)?;
    let transcripts: Vec<PodcastTranscript> = transcripts_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let persons: Vec<PodcastPerson> = persons_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    Ok(ItemRecord {
        id: r.get(0)?,
        feed_id: r.get(1)?,
        guid: r.get(2)?,
        title: r.get(3)?,
        link: r.get(4)?,
        author: r.get(5)?,
        summary: r.get(6)?,
        content_text: r.get(7)?,
        published_at,
        published_at_iso: format_unix_rfc3339(published_at),
        audio_url: r.get(9)?,
        audio_mime: r.get(10)?,
        duration_secs: r
            .get::<_, Option<i64>>(11)?
            .and_then(|v| u64::try_from(v).ok()),
        chapters_url: r.get(12)?,
        transcripts,
        persons,
        season: r
            .get::<_, Option<i64>>(15)?
            .and_then(|v| u64::try_from(v).ok()),
        episode_number: r
            .get::<_, Option<i64>>(16)?
            .and_then(|v| u64::try_from(v).ok()),
        cached_at: r.get(17)?,
    })
}

pub fn normalize_tag(tag: &str) -> String {
    tag.trim().to_ascii_lowercase()
}

pub fn normalize_tags(tags: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for tag in tags {
        let t = normalize_tag(tag);
        if !t.is_empty() {
            set.insert(t);
        }
    }
    set.into_iter().collect()
}

fn push_unquoted_tokens(segment: &str, tokens: &mut Vec<String>) {
    for tok in segment.split_whitespace() {
        let cleaned: String = tok
            .chars()
            .filter(|c| *c != '"' && *c != '\0' && !c.is_control())
            .collect();
        if !cleaned.is_empty() {
            tokens.push(format!("\"{cleaned}\""));
        }
    }
}

/// Convert arbitrary user search text into a safe FTS5 MATCH expression.
///
/// Balanced `"..."` segments become FTS5 phrase queries (`"word1 word2"`), while
/// unquoted text and unmatched quote tails are split on whitespace and each token is
/// individually quoted so FTS5 operators (`OR`, `NOT`, `NEAR`, `*`, column prefixes)
/// remain neutralized as literals.
fn sanitize_fts5_query(query: &str) -> Result<String> {
    let mut tokens = Vec::new();
    let mut rest = query;

    while let Some(open_idx) = rest.find('"') {
        let before = &rest[..open_idx];
        if !before.is_empty() {
            push_unquoted_tokens(before, &mut tokens);
        }

        let after_open = &rest[open_idx + 1..];
        if let Some(close_idx) = after_open.find('"') {
            let inside = &after_open[..close_idx];
            let phrase_words: Vec<String> = inside
                .split_whitespace()
                .map(|w| {
                    w.chars()
                        .filter(|c| *c != '\0' && !c.is_control())
                        .collect::<String>()
                })
                .filter(|w| !w.is_empty())
                .collect();
            if !phrase_words.is_empty() {
                tokens.push(format!("\"{}\"", phrase_words.join(" ")));
            }
            rest = &after_open[close_idx + 1..];
        } else {
            // Unmatched opening quote: fall back to literal token splitting for the tail.
            push_unquoted_tokens(after_open, &mut tokens);
            rest = "";
            break;
        }
    }

    if !rest.is_empty() {
        push_unquoted_tokens(rest, &mut tokens);
    }

    if tokens.is_empty() {
        return Err(SyndicrateError::InvalidInput(
            "search query must not be empty".into(),
        ));
    }
    Ok(tokens.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_feed(url: &str, title: &str, tags: &[&str]) -> CreateFeedInput {
        CreateFeedInput {
            url: url.to_string(),
            title: title.to_string(),
            description: Some("Test description".to_string()),
            site_url: Some("https://example.com".to_string()),
            feed_type: "rss".to_string(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            freshness_ttl_secs: None,
        }
    }

    #[test]
    fn crud_feeds_and_tag_filtering() {
        let store = Store::open_in_memory().unwrap();
        let f1 = store
            .create_feed(
                sample_feed(
                    "https://a.example/rss",
                    "Alpha",
                    &["Tech", " rust ", "tech"],
                ),
                1000,
            )
            .unwrap();
        assert_eq!(f1.tags, vec!["rust", "tech"]);

        let f2 = store
            .create_feed(
                sample_feed("https://b.example/rss", "Beta", &["podcasts"]),
                1001,
            )
            .unwrap();
        assert_eq!(store.list_feeds(None, None).unwrap().len(), 2);
        assert_eq!(store.list_feeds(Some("RUST"), None).unwrap().len(), 1);
        assert_eq!(
            store.list_feeds(Some("podcasts"), None).unwrap()[0].id,
            f2.id
        );

        // Duplicate URL rejected as Conflict
        let dup = store.create_feed(sample_feed("https://a.example/rss", "Dup", &[]), 1002);
        assert!(matches!(dup, Err(SyndicrateError::Conflict(_))));

        // Update tags and title
        let updated = store
            .update_feed(
                f1.id,
                UpdateFeedPatch {
                    title: Some("Alpha Updated".into()),
                    tags: Some(vec!["news".into()]),
                    freshness_ttl_secs: Some(Some(600)),
                    ..Default::default()
                },
                1010,
            )
            .unwrap();
        assert_eq!(updated.title, "Alpha Updated");
        assert_eq!(updated.tags, vec!["news"]);
        assert_eq!(updated.freshness_ttl_secs, Some(600));
        assert!(store.list_feeds(Some("rust"), None).unwrap().is_empty());

        assert!(store.delete_feed(f1.id).unwrap());
        assert!(!store.delete_feed(f1.id).unwrap());
        assert!(store.get_feed(f1.id).unwrap().is_none());
    }

    #[test]
    fn list_tags_returns_normalized_deduplicated_sorted_tags() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.list_tags().unwrap().is_empty());

        let f1 = store
            .create_feed(
                sample_feed(
                    "https://a.example/rss",
                    "Alpha",
                    &["Rust", " tech ", "rust", ""],
                ),
                1000,
            )
            .unwrap();
        let _f2 = store
            .create_feed(
                sample_feed("https://b.example/rss", "Beta", &["podcasts", "Tech", "AI"]),
                1001,
            )
            .unwrap();

        assert_eq!(
            store.list_tags().unwrap(),
            vec!["ai", "podcasts", "rust", "tech"]
        );

        assert!(store.delete_feed(f1.id).unwrap());
        assert_eq!(store.list_tags().unwrap(), vec!["ai", "podcasts", "tech"]);
    }

    #[test]
    fn fts5_search_digest_and_retention_eviction() {
        let store = Store::open_in_memory().unwrap();
        let f1 = store
            .create_feed(
                sample_feed("https://a.example/rss", "Rust Blog", &["tech"]),
                100,
            )
            .unwrap();

        let items = [
            NewItem {
                guid: "ep-1".into(),
                title: "Async Rust in Production".into(),
                link: Some("https://a.example/1".into()),
                author: Some("Ferris".into()),
                summary: Some("Deep dive into Tokio runtimes".into()),
                content_text: Some("Zero-cost abstractions and futures".into()),
                published_at: Some(1_000),
                ..Default::default()
            },
            NewItem {
                guid: "ep-2".into(),
                title: "Old Post".into(),
                link: Some("https://a.example/2".into()),
                author: None,
                summary: Some("Historical archive item".into()),
                content_text: None,
                published_at: Some(500),
                ..Default::default()
            },
        ];

        // Insert old item at t=500, newer item at t=2000
        store.upsert_items(f1.id, &items[1..2], 500).unwrap();
        store.upsert_items(f1.id, &items[0..1], 2_000).unwrap();
        store
            .put_search_cache("old-hash", "podcastindex", "[]", 500)
            .unwrap();
        store
            .put_search_cache("new-hash", "apple", "[]", 2_000)
            .unwrap();

        // FTS5 search matches safely even with punctuation
        let hits = store
            .search_items("Tokio", None, Some("tech"), None, None, 10, 0)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].item.guid, "ep-1");
        assert_eq!(
            hits[0].item.published_at_iso.as_deref(),
            Some("1970-01-01T00:16:40Z")
        );

        let digest = store
            .list_digest(Some("tech"), Some(900), None, 10, 0)
            .unwrap();
        assert_eq!(digest.len(), 1);
        assert_eq!(digest[0].item.guid, "ep-1");

        let upper_bounded = store
            .list_digest(Some("tech"), None, Some(600), 10, 0)
            .unwrap();
        assert_eq!(upper_bounded.len(), 1);
        assert_eq!(upper_bounded[0].item.guid, "ep-2");

        // Evict anything older than t=1000
        let purged = store.purge_expired(1_000).unwrap();
        assert_eq!(purged.items_deleted, 1);
        assert_eq!(purged.search_entries_deleted, 1);
        assert_eq!(store.list_items(f1.id, 10, 0, None, None).unwrap().len(), 1);
        assert!(store
            .search_items("Historical", None, None, None, None, 10, 0)
            .unwrap()
            .is_empty());
        assert!(store.get_search_cache("old-hash", 0).unwrap().is_none());
        assert!(store.get_search_cache("new-hash", 0).unwrap().is_some());

        // Deleting feed also cleans FTS5 index
        store.delete_feed(f1.id).unwrap();
        assert!(store
            .search_items("Tokio", None, None, None, None, 10, 0)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn duplicate_feed_url_returns_feed_specific_conflict() {
        let store = Store::open_in_memory().unwrap();
        let f1 = store
            .create_feed(sample_feed("https://a.example/rss", "Alpha", &[]), 1000)
            .unwrap();
        let f2 = store
            .create_feed(sample_feed("https://b.example/rss", "Beta", &[]), 1001)
            .unwrap();

        let create_dup = store
            .create_feed(sample_feed("https://a.example/rss", "Dup", &[]), 1002)
            .unwrap_err();
        match create_dup {
            SyndicrateError::Conflict(msg) => {
                assert_eq!(msg, "feed URL is already subscribed");
            }
            other => panic!("expected Conflict, got {other:?}"),
        }

        let update_dup = store
            .update_feed(
                f2.id,
                UpdateFeedPatch {
                    url: Some(f1.url),
                    ..Default::default()
                },
                1003,
            )
            .unwrap_err();
        match update_dup {
            SyndicrateError::Conflict(msg) => {
                assert_eq!(msg, "feed URL is already subscribed");
            }
            other => panic!("expected Conflict, got {other:?}"),
        }
    }

    #[test]
    fn migrates_v1_database_schema_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy.db");

        // Create a pre-Issue-#2 database without podcastindex_id or Podcasting 2.0 item columns
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE feeds (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    url TEXT NOT NULL UNIQUE,
                    title TEXT NOT NULL,
                    description TEXT,
                    site_url TEXT,
                    feed_type TEXT NOT NULL DEFAULT 'rss',
                    etag TEXT,
                    last_modified TEXT,
                    last_fetched_at INTEGER,
                    freshness_ttl_secs INTEGER,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE feed_tags (
                    feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
                    tag TEXT NOT NULL,
                    PRIMARY KEY (feed_id, tag)
                );
                CREATE TABLE items (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    feed_id INTEGER NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
                    guid TEXT NOT NULL,
                    title TEXT NOT NULL,
                    link TEXT,
                    author TEXT,
                    summary TEXT,
                    content_text TEXT,
                    published_at INTEGER,
                    audio_url TEXT,
                    audio_mime TEXT,
                    duration_secs INTEGER,
                    cached_at INTEGER NOT NULL,
                    UNIQUE(feed_id, guid)
                );
                INSERT INTO feeds (url, title, feed_type, created_at, updated_at)
                VALUES ('https://legacy.example/rss', 'Legacy Feed', 'podcast', 100, 100);
                INSERT INTO items (feed_id, guid, title, cached_at)
                VALUES (1, 'old-guid', 'Legacy Episode', 100);
                "#,
            )
            .unwrap();
        }

        // Opening via Store::open migrates in place while preserving existing rows
        let store = Store::open(&db_path).unwrap();
        let feed = store.get_feed(1).unwrap().unwrap();
        assert_eq!(feed.title, "Legacy Feed");
        assert_eq!(feed.podcastindex_id, None);
        let items = store.list_items(1, 10, 0, None, None).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].guid, "old-guid");
        assert!(items[0].transcripts.is_empty());

        // New columns can now be written and read back
        store
            .record_fetch_metadata(
                1,
                200,
                FetchMetadataUpdate {
                    podcastindex_id: Some(75075),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            store.get_feed(1).unwrap().unwrap().podcastindex_id,
            Some(75075)
        );
    }

    #[test]
    fn sanitize_fts5_query_handles_phrases_unmatched_quotes_and_operators() {
        // Balanced phrase + mixed phrase and keyword
        assert_eq!(
            sanitize_fts5_query(r#""borrow checker""#).unwrap(),
            r#""borrow checker""#
        );
        assert_eq!(
            sanitize_fts5_query("\"  borrow   checker\t\"  ").unwrap(),
            r#""borrow checker""#
        );
        assert_eq!(
            sanitize_fts5_query(r#""async rust" tokio"#).unwrap(),
            r#""async rust" "tokio""#
        );

        // Unmatched quotes fall back safely to per-token quoting
        assert_eq!(
            sanitize_fts5_query(r#""borrow checker"#).unwrap(),
            r#""borrow" "checker""#
        );
        assert_eq!(
            sanitize_fts5_query(r#"rust "async"#).unwrap(),
            r#""rust" "async""#
        );

        // Control chars and NUL stripped inside and outside quotes
        assert_eq!(
            sanitize_fts5_query("\"bor\0row \x07checker\"").unwrap(),
            r#""borrow checker""#
        );
        assert_eq!(
            sanitize_fts5_query("ru\0st \x1btokio").unwrap(),
            r#""rust" "tokio""#
        );

        // Operators neutralized inside and outside quotes
        assert_eq!(
            sanitize_fts5_query(r#""rust OR python""#).unwrap(),
            r#""rust OR python""#
        );
        assert_eq!(
            sanitize_fts5_query("title:foo NOT bar* NEAR/2 baz (qux)").unwrap(),
            r#""title:foo" "NOT" "bar*" "NEAR/2" "baz" "(qux)""#
        );

        // Empty or quotes/whitespace-only rejected
        for empty in ["", "   ", r#""""#, r#""   ""#, r#""""""#, r#"""#] {
            let err = sanitize_fts5_query(empty).unwrap_err();
            assert!(
                matches!(err, SyndicrateError::InvalidInput(_)),
                "expected InvalidInput for {empty:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn fts5_search_items_supports_quoted_phrases() {
        let store = Store::open_in_memory().unwrap();
        let feed = store
            .create_feed(
                sample_feed("https://rust.example/rss", "Rust Weekly", &["rust"]),
                100,
            )
            .unwrap();

        let items = [
            NewItem {
                guid: "phrase-match".into(),
                title: "Understanding the borrow checker rules".into(),
                summary: Some("Async rust with tokio in practice".into()),
                published_at: Some(2_000),
                ..Default::default()
            },
            NewItem {
                guid: "wrong-order".into(),
                title: "A checker for borrow lifetimes".into(),
                summary: Some("Rust async patterns without tokio".into()),
                published_at: Some(1_500),
                ..Default::default()
            },
            NewItem {
                guid: "literal-or".into(),
                title: "Comparing rust OR python for CLI tools".into(),
                summary: Some("Plain comparison".into()),
                published_at: Some(1_000),
                ..Default::default()
            },
        ];
        store.upsert_items(feed.id, &items, 2_000).unwrap();

        // Exact phrase matches only contiguous "borrow checker"
        let phrase_hits = store
            .search_items(r#""borrow checker""#, None, None, None, None, 10, 0)
            .unwrap();
        assert_eq!(phrase_hits.len(), 1);
        assert_eq!(phrase_hits[0].item.guid, "phrase-match");

        // Mixed phrase + keyword requires both exact phrase and keyword
        let mixed_hits = store
            .search_items(r#""async rust" tokio"#, None, None, None, None, 10, 0)
            .unwrap();
        assert_eq!(mixed_hits.len(), 1);
        assert_eq!(mixed_hits[0].item.guid, "phrase-match");

        // Unmatched quote falls back to keyword AND matching
        let unmatched_hits = store
            .search_items(r#""borrow checker"#, None, None, None, None, 10, 0)
            .unwrap();
        assert_eq!(unmatched_hits.len(), 2);

        // Operator inside quotes stays literal
        let operator_hits = store
            .search_items(r#""rust OR python""#, None, None, None, None, 10, 0)
            .unwrap();
        assert_eq!(operator_hits.len(), 1);
        assert_eq!(operator_hits[0].item.guid, "literal-or");
    }

    #[test]
    fn upsert_items_skips_unchanged_rows_and_fts5_reindex() {
        let store = Store::open_in_memory().unwrap();
        let feed = store
            .create_feed(
                CreateFeedInput {
                    url: "https://example.com/feed.xml".into(),
                    title: "Example Feed".into(),
                    description: None,
                    site_url: None,
                    feed_type: "rss".into(),
                    tags: vec![],
                    freshness_ttl_secs: None,
                },
                10_000,
            )
            .unwrap();

        let mut items: Vec<NewItem> = (0..25)
            .map(|i| NewItem {
                guid: format!("guid-{i}"),
                title: format!("OriginalTitle{i} Episode"),
                link: Some(format!("https://example.com/items/{i}")),
                author: Some(format!("Author {i}")),
                summary: Some(format!("OriginalSummary{i} details")),
                content_text: Some(format!("Full body {i}")),
                published_at: Some(10_000 - i as i64),
                ..Default::default()
            })
            .collect();

        store.upsert_items(feed.id, &items, 10_000).unwrap();

        // Re-upsert identical items inside the 6h touch window: 0 SQLite row changes.
        let before_in_window = store.conn.total_changes();
        store.upsert_items(feed.id, &items, 11_800).unwrap();
        let delta_in_window = store.conn.total_changes() - before_in_window;
        assert_eq!(delta_in_window, 0);

        // Re-upsert identical items past the 6h touch window: only the 25 `items` rows
        // update `cached_at`; zero FTS5 delete/insert trigger writes occur.
        let before_past_window = store.conn.total_changes();
        store
            .upsert_items(feed.id, &items, 10_000 + 25_000)
            .unwrap();
        let delta_past_window = store.conn.total_changes() - before_past_window;
        assert_eq!(delta_past_window, 25);

        store
            .conn
            .execute_batch("INSERT INTO items_fts(items_fts) VALUES('integrity-check')")
            .unwrap();

        // Modify title on item 0 and summary on item 1 and re-upsert.
        items[0].title = "UpdatedTitleZero Episode".into();
        items[1].summary = Some("UpdatedSummaryOne details".into());
        store
            .upsert_items(feed.id, &items, 10_000 + 25_100)
            .unwrap();

        assert_eq!(
            store
                .search_items("UpdatedTitleZero", None, None, None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );
        assert!(store
            .search_items("OriginalTitle0", None, None, None, None, 10, 0)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .search_items("UpdatedSummaryOne", None, None, None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );
        assert!(store
            .search_items("OriginalSummary1", None, None, None, None, 10, 0)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn migrate_upgrades_legacy_unconditional_items_au_trigger() {
        let temp_file = tempfile::NamedTempFile::new().unwrap();
        let path = temp_file.path();

        {
            let conn = Connection::open(path).unwrap();
            let legacy_schema = SCHEMA.replace(
                "CREATE TRIGGER IF NOT EXISTS items_au AFTER UPDATE ON items\n\
                 WHEN old.title IS NOT new.title\n\
                   OR old.summary IS NOT new.summary\n\
                   OR old.content_text IS NOT new.content_text\n\
                   OR old.author IS NOT new.author\n\
                 BEGIN",
                "CREATE TRIGGER IF NOT EXISTS items_au AFTER UPDATE ON items BEGIN",
            );
            conn.execute_batch(&legacy_schema).unwrap();
            conn.execute(
                "INSERT INTO feeds (url, title, feed_type, created_at, updated_at)
                 VALUES ('https://example.com/feed.xml', 'Feed', 'rss', 1000, 1000)",
                [],
            )
            .unwrap();
            let feed_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO items (feed_id, guid, title, summary, cached_at)
                 VALUES (?1, 'g1', 'Legacy Title', 'Legacy Summary', 1000)",
                params![feed_id],
            )
            .unwrap();
        }

        let store = Store::open(path).unwrap();
        let trigger_sql: String = store
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'items_au'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            trigger_sql.contains("WHEN"),
            "expected upgraded items_au trigger to have WHEN guard, got: {trigger_sql}"
        );

        let before = store.conn.total_changes();
        store
            .conn
            .execute("UPDATE items SET cached_at = 2000 WHERE guid = 'g1'", [])
            .unwrap();
        let delta = store.conn.total_changes() - before;
        assert_eq!(delta, 1);

        for idx_name in ["idx_items_effective_pub", "idx_items_feed_effective_pub"] {
            let exists: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    params![idx_name],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "expected migrated DB to have index {idx_name}");
        }
    }

    #[test]
    fn digest_and_list_items_use_effective_pub_expression_indexes() {
        let store = Store::open_in_memory().unwrap();
        let f1 = store
            .create_feed(
                sample_feed("https://a.example/rss", "Feed A", &["rust"]),
                100,
            )
            .unwrap();
        let f2 = store
            .create_feed(
                sample_feed("https://b.example/rss", "Feed B", &["news"]),
                100,
            )
            .unwrap();

        // Mix of explicit published_at and published_at = None (falling back to cached_at).
        store
            .upsert_items(
                f1.id,
                &[
                    NewItem {
                        guid: "a-pub-1000".into(),
                        title: "A Pub 1000".into(),
                        published_at: Some(1_000),
                        ..Default::default()
                    },
                    NewItem {
                        guid: "a-none-1500".into(),
                        title: "A None 1500".into(),
                        published_at: None,
                        ..Default::default()
                    },
                ],
                1_500,
            )
            .unwrap();
        store
            .upsert_items(
                f2.id,
                &[NewItem {
                    guid: "b-pub-2000".into(),
                    title: "B Pub 2000".into(),
                    published_at: Some(2_000),
                    ..Default::default()
                }],
                1_200,
            )
            .unwrap();

        let explain = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = store
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let lines: Vec<String> = stmt
                .query_map(p, |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            lines.join("\n")
        };

        // 1. Untagged list_digest
        let untagged_plan = explain(
            "SELECT i.id, i.feed_id, i.guid, i.title, i.link, i.author, i.summary,
                    i.content_text, i.published_at, i.audio_url, i.audio_mime,
                    i.duration_secs, i.chapters_url, i.transcripts_json, i.persons_json,
                    i.season, i.episode_number, i.cached_at, f.title
             FROM items i
             JOIN feeds f ON f.id = i.feed_id
             WHERE COALESCE(i.published_at, i.cached_at) >= ?1
               AND COALESCE(i.published_at, i.cached_at) <= ?2
             ORDER BY COALESCE(i.published_at, i.cached_at) DESC, i.id DESC
             LIMIT ?3 OFFSET ?4",
            &[&i64::MIN, &i64::MAX, &20i64, &0i64],
        );
        assert!(
            untagged_plan.contains("idx_items_effective_pub"),
            "expected untagged list_digest to use idx_items_effective_pub, got:\n{untagged_plan}"
        );
        assert!(
            !untagged_plan.contains("SCAN i") && !untagged_plan.contains("SCAN items"),
            "unexpected table scan in untagged list_digest plan:\n{untagged_plan}"
        );
        assert!(
            !untagged_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
            "unexpected temp B-tree sort in untagged list_digest plan:\n{untagged_plan}"
        );

        // 2. list_items
        let list_items_plan = explain(
            "SELECT id, feed_id, guid, title, link, author, summary, content_text,
                    published_at, audio_url, audio_mime, duration_secs,
                    chapters_url, transcripts_json, persons_json, season, episode_number, cached_at
             FROM items
             WHERE feed_id = ?1
               AND COALESCE(published_at, cached_at) >= ?2
               AND COALESCE(published_at, cached_at) <= ?3
             ORDER BY COALESCE(published_at, cached_at) DESC, id DESC
             LIMIT ?4 OFFSET ?5",
            &[&f1.id, &i64::MIN, &i64::MAX, &20i64, &0i64],
        );
        assert!(
            list_items_plan.contains("idx_items_feed_effective_pub"),
            "expected list_items to use idx_items_feed_effective_pub, got:\n{list_items_plan}"
        );
        assert!(
            !list_items_plan.contains("SCAN items"),
            "unexpected table scan in list_items plan:\n{list_items_plan}"
        );
        assert!(
            !list_items_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
            "unexpected temp B-tree sort in list_items plan:\n{list_items_plan}"
        );

        // 3. Tagged list_digest
        let tagged_plan = explain(
            "SELECT i.id, i.feed_id, i.guid, i.title, i.link, i.author, i.summary,
                    i.content_text, i.published_at, i.audio_url, i.audio_mime,
                    i.duration_secs, i.chapters_url, i.transcripts_json, i.persons_json,
                    i.season, i.episode_number, i.cached_at, f.title
             FROM items i
             JOIN feeds f ON f.id = i.feed_id
             JOIN feed_tags ft ON ft.feed_id = f.id
             WHERE ft.tag = ?1
               AND COALESCE(i.published_at, i.cached_at) >= ?2
               AND COALESCE(i.published_at, i.cached_at) <= ?3
             ORDER BY COALESCE(i.published_at, i.cached_at) DESC, i.id DESC
             LIMIT ?4 OFFSET ?5",
            &[&"rust", &i64::MIN, &i64::MAX, &20i64, &0i64],
        );
        assert!(
            !tagged_plan.contains("SCAN i") && !tagged_plan.contains("SCAN items"),
            "unexpected table scan in tagged list_digest plan:\n{tagged_plan}"
        );
        assert!(
            tagged_plan.contains("idx_items_feed_effective_pub")
                || tagged_plan.contains("idx_items_effective_pub"),
            "expected tagged list_digest to use effective_pub index, got:\n{tagged_plan}"
        );

        // Verify ordering and since/until filtering with published_at: None fallback.
        let all_digest = store.list_digest(None, None, None, 10, 0).unwrap();
        let guids: Vec<&str> = all_digest.iter().map(|d| d.item.guid.as_str()).collect();
        assert_eq!(guids, vec!["b-pub-2000", "a-none-1500", "a-pub-1000"]);

        let bounded_digest = store
            .list_digest(None, Some(1_200), Some(1_600), 10, 0)
            .unwrap();
        assert_eq!(bounded_digest.len(), 1);
        assert_eq!(bounded_digest[0].item.guid, "a-none-1500");

        let tagged_digest = store
            .list_digest(Some("rust"), Some(1_000), Some(1_500), 10, 0)
            .unwrap();
        let tagged_guids: Vec<&str> = tagged_digest.iter().map(|d| d.item.guid.as_str()).collect();
        assert_eq!(tagged_guids, vec!["a-none-1500", "a-pub-1000"]);

        let f1_all = store.list_items(f1.id, 10, 0, None, None).unwrap();
        let f1_guids: Vec<&str> = f1_all.iter().map(|i| i.guid.as_str()).collect();
        assert_eq!(f1_guids, vec!["a-none-1500", "a-pub-1000"]);

        let f1_bounded = store
            .list_items(f1.id, 10, 0, Some(1_100), Some(1_500))
            .unwrap();
        assert_eq!(f1_bounded.len(), 1);
        assert_eq!(f1_bounded[0].guid, "a-none-1500");

        // 4. count_items and count_digest (untagged and tagged) also avoid table scans
        let count_items_plan = explain(
            "SELECT COUNT(*)
             FROM items
             WHERE feed_id = ?1
               AND COALESCE(published_at, cached_at) >= ?2
               AND COALESCE(published_at, cached_at) <= ?3",
            &[&f1.id, &i64::MIN, &i64::MAX],
        );
        assert!(
            count_items_plan.contains("idx_items_feed_effective_pub"),
            "expected count_items to use idx_items_feed_effective_pub, got:\n{count_items_plan}"
        );
        assert!(
            !count_items_plan.contains("SCAN items"),
            "unexpected table scan in count_items plan:\n{count_items_plan}"
        );

        let count_untagged_digest_plan = explain(
            "SELECT COUNT(*)
             FROM items i
             WHERE COALESCE(i.published_at, i.cached_at) >= ?1
               AND COALESCE(i.published_at, i.cached_at) <= ?2",
            &[&i64::MIN, &i64::MAX],
        );
        assert!(
            count_untagged_digest_plan.contains("idx_items_effective_pub"),
            "expected untagged count_digest to use idx_items_effective_pub, got:\n{count_untagged_digest_plan}"
        );
        assert!(
            !count_untagged_digest_plan.contains("SCAN i")
                && !count_untagged_digest_plan.contains("SCAN items"),
            "unexpected table scan in untagged count_digest plan:\n{count_untagged_digest_plan}"
        );

        let count_tagged_digest_plan = explain(
            "SELECT COUNT(*)
             FROM items i
             JOIN feed_tags ft ON ft.feed_id = i.feed_id
             WHERE ft.tag = ?1
               AND COALESCE(i.published_at, i.cached_at) >= ?2
               AND COALESCE(i.published_at, i.cached_at) <= ?3",
            &[&"rust", &i64::MIN, &i64::MAX],
        );
        assert!(
            !count_tagged_digest_plan.contains("SCAN i")
                && !count_tagged_digest_plan.contains("SCAN items"),
            "unexpected table scan in tagged count_digest plan:\n{count_tagged_digest_plan}"
        );
        assert!(
            count_tagged_digest_plan.contains("idx_items_feed_effective_pub")
                || count_tagged_digest_plan.contains("idx_items_effective_pub"),
            "expected tagged count_digest to use effective_pub index, got:\n{count_tagged_digest_plan}"
        );
    }

    #[test]
    fn with_total_pagination_handles_boundaries_and_filters() {
        let store = Store::open_in_memory().unwrap();
        let f1 = store
            .create_feed(
                sample_feed("https://a.example/rss", "Feed A", &["rust", "systems"]),
                100,
            )
            .unwrap();
        let f2 = store
            .create_feed(
                sample_feed("https://b.example/rss", "Feed B", &["news"]),
                100,
            )
            .unwrap();

        let f1_items: Vec<NewItem> = (1..=4)
            .map(|n| NewItem {
                guid: format!("a-{n}"),
                title: format!("Rust Alpha {n}"),
                summary: Some(format!("Async Rust item {n}")),
                published_at: Some(1_000 + n * 100),
                ..Default::default()
            })
            .collect();
        store.upsert_items(f1.id, &f1_items, 2_000).unwrap();

        let f2_items: Vec<NewItem> = (1..=2)
            .map(|n| NewItem {
                guid: format!("b-{n}"),
                title: format!("News Beta {n}"),
                summary: Some(format!("Async news item {n}")),
                published_at: Some(2_000 + n * 100),
                ..Default::default()
            })
            .collect();
        store.upsert_items(f2.id, &f2_items, 2_500).unwrap();

        // list_items_with_total across partial, exact, truncated, final, past-end, and limit=0
        let (items, total) = store
            .list_items_with_total(f1.id, 10, 0, None, None)
            .unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(total, 4);

        let (items, total) = store
            .list_items_with_total(f1.id, 4, 0, None, None)
            .unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(total, 4);

        let (items, total) = store
            .list_items_with_total(f1.id, 2, 0, None, None)
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(total, 4);

        let (items, total) = store
            .list_items_with_total(f1.id, 3, 2, None, None)
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(total, 4);

        let (items, total) = store
            .list_items_with_total(f1.id, 2, 10, None, None)
            .unwrap();
        assert!(items.is_empty());
        assert_eq!(total, 4);

        let (items, total) = store
            .list_items_with_total(f1.id, 0, 0, None, None)
            .unwrap();
        assert!(items.is_empty());
        assert_eq!(total, 4);

        // list_digest_with_total untagged, tagged, and time-bounded
        let (items, total) = store
            .list_digest_with_total(None, None, None, 4, 0)
            .unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(total, 6);

        let (items, total) = store
            .list_digest_with_total(None, None, None, 4, 4)
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(total, 6);

        let (items, total) = store
            .list_digest_with_total(Some("rust"), Some(1_200), Some(1_400), 2, 0)
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(total, 3);

        let (items, total) = store
            .list_digest_with_total(Some("rust"), Some(1_200), Some(1_400), 2, 10)
            .unwrap();
        assert!(items.is_empty());
        assert_eq!(total, 3);

        // search_items_with_total untagged and tagged
        let (items, total) = store
            .search_items_with_total("Async", None, None, None, None, 4, 0)
            .unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(total, 6);

        let (items, total) = store
            .search_items_with_total("Async", None, Some("rust"), None, None, 2, 0)
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(total, 4);

        let (items, total) = store
            .search_items_with_total("Async", None, Some("rust"), None, None, 2, 4)
            .unwrap();
        assert!(items.is_empty());
        assert_eq!(total, 4);

        let (items, total) = store
            .search_items_with_total("Async", Some(f2.id), None, None, None, 0, 0)
            .unwrap();
        assert!(items.is_empty());
        assert_eq!(total, 2);
    }

    #[test]
    fn filtered_digest_and_search_sort_newest() {
        let store = Store::open_in_memory().unwrap();
        let mut pod_input = sample_feed("https://example.com/pod.xml", "Example Podcast", &[]);
        pod_input.feed_type = "podcast".into();
        let pod_untagged = store.create_feed(pod_input, 1_000).unwrap();

        let rss_tagged = store
            .create_feed(
                sample_feed("https://example.com/rss.xml", "Example News", &["news"]),
                1_000,
            )
            .unwrap();

        store
            .upsert_items(
                pod_untagged.id,
                &[
                    NewItem {
                        guid: "ep-old".into(),
                        title: "Topic Alpha Alpha Alpha".into(),
                        link: None,
                        author: None,
                        summary: Some("Topic Alpha repeated for high BM25 score".into()),
                        content_text: Some("Topic Alpha deep dive".into()),
                        published_at: Some(1_100),
                        audio_url: Some("https://cdn.example.com/ep-old.mp3".into()),
                        audio_mime: Some("audio/mpeg".into()),
                        duration_secs: Some(300),
                        chapters_url: None,
                        transcripts: Vec::new(),
                        persons: Vec::new(),
                        season: None,
                        episode_number: Some(1),
                    },
                    NewItem {
                        guid: "ep-new".into(),
                        title: "Latest Topic Brief".into(),
                        link: None,
                        author: None,
                        summary: Some("Short update".into()),
                        content_text: None,
                        published_at: Some(1_500),
                        audio_url: Some("https://cdn.example.com/ep-new.mp3".into()),
                        audio_mime: Some("audio/mpeg".into()),
                        duration_secs: Some(120),
                        chapters_url: None,
                        transcripts: Vec::new(),
                        persons: Vec::new(),
                        season: None,
                        episode_number: Some(2),
                    },
                ],
                1_500,
            )
            .unwrap();

        store
            .upsert_items(
                rss_tagged.id,
                &[NewItem {
                    guid: "art-1".into(),
                    title: "Topic Article".into(),
                    link: None,
                    author: None,
                    summary: Some("Topic news summary".into()),
                    content_text: None,
                    published_at: Some(1_600),
                    audio_url: None,
                    audio_mime: None,
                    duration_secs: None,
                    chapters_url: None,
                    transcripts: Vec::new(),
                    persons: Vec::new(),
                    season: None,
                    episode_number: None,
                }],
                1_600,
            )
            .unwrap();

        // list_digest_filtered_with_total with feed_type="podcast" includes untagged podcast, excludes RSS.
        let (digest_items, digest_total) = store
            .list_digest_filtered_with_total(None, Some("podcast"), None, None, 10, 0)
            .unwrap();
        assert_eq!(digest_total, 2);
        assert_eq!(digest_items.len(), 2);
        assert!(digest_items.iter().all(|d| d.feed_id == pod_untagged.id));

        // search_items_filtered_with_total with feed_type="podcast" and sort=Newest returns ep-new first.
        let (search_items, search_total) = store
            .search_items_filtered_with_total(
                "Topic",
                None,
                None,
                Some("podcast"),
                None,
                None,
                SearchSort::Newest,
                10,
                0,
            )
            .unwrap();
        assert_eq!(search_total, 2);
        assert_eq!(search_items[0].item.guid, "ep-new");
        assert_eq!(search_items[1].item.guid, "ep-old");
    }

    #[test]
    fn item_analyses_insert_and_lookup_by_schema_hash() {
        let store = Store::open_in_memory().unwrap();
        let feed = store
            .create_feed(sample_feed("https://a.example/rss", "Test", &[]), 1000)
            .unwrap();
        let items = [NewItem {
            guid: "g1".into(),
            title: "Item One".into(),
            ..Default::default()
        }];
        store.upsert_items(feed.id, &items, 1000).unwrap();
        let item_id = store.list_items(feed.id, 10, 0, None, None).unwrap()[0].id;

        // Insert analysis
        let count = store
            .upsert_item_analyses(
                "schema-abc",
                "gliner-model-v1",
                &[(
                    item_id,
                    "hash-xyz".to_string(),
                    "{\"entities\":[]}".to_string(),
                )],
                2000,
            )
            .unwrap();
        assert_eq!(count, 1);

        // Lookup by (item_id, schema_hash)
        let results = store.get_item_analyses(&[item_id], "schema-abc").unwrap();
        assert_eq!(results.len(), 1);
        let analysis = &results[&item_id];
        assert_eq!(analysis.item_id, item_id);
        assert_eq!(analysis.content_hash, "hash-xyz");
        assert_eq!(analysis.model, "gliner-model-v1");
        assert_eq!(analysis.payload_json, "{\"entities\":[]}");
        assert_eq!(analysis.analyzed_at, 2000);

        // Lookup with wrong schema_hash returns empty
        let results = store
            .get_item_analyses(&[item_id], "schema-different")
            .unwrap();
        assert!(results.is_empty());

        // Empty item_ids returns empty map
        let results = store.get_item_analyses(&[], "schema-abc").unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn item_analyses_independent_schema_hash_storage() {
        let store = Store::open_in_memory().unwrap();
        let feed = store
            .create_feed(sample_feed("https://a.example/rss", "Test", &[]), 1000)
            .unwrap();
        let items = [NewItem {
            guid: "g1".into(),
            title: "Item One".into(),
            ..Default::default()
        }];
        store.upsert_items(feed.id, &items, 1000).unwrap();
        let item_id = store.list_items(feed.id, 10, 0, None, None).unwrap()[0].id;

        // Insert two different schema hashes for the same item
        store
            .upsert_item_analyses(
                "schema-1",
                "model-a",
                &[(item_id, "hash-1".to_string(), "{\"a\":1}".to_string())],
                1000,
            )
            .unwrap();
        store
            .upsert_item_analyses(
                "schema-2",
                "model-b",
                &[(item_id, "hash-2".to_string(), "{\"b\":2}".to_string())],
                1500,
            )
            .unwrap();

        // Both should be independently retrievable
        let r1 = store.get_item_analyses(&[item_id], "schema-1").unwrap();
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[&item_id].model, "model-a");
        assert_eq!(r1[&item_id].payload_json, "{\"a\":1}");

        let r2 = store.get_item_analyses(&[item_id], "schema-2").unwrap();
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[&item_id].model, "model-b");
        assert_eq!(r2[&item_id].payload_json, "{\"b\":2}");

        // Counts should reflect both
        let counts = store.counts().unwrap();
        assert_eq!(counts.cached_analyses, 2);
    }

    #[test]
    fn item_analyses_on_conflict_overwrite() {
        let store = Store::open_in_memory().unwrap();
        let feed = store
            .create_feed(sample_feed("https://a.example/rss", "Test", &[]), 1000)
            .unwrap();
        let items = [NewItem {
            guid: "g1".into(),
            title: "Item One".into(),
            ..Default::default()
        }];
        store.upsert_items(feed.id, &items, 1000).unwrap();
        let item_id = store.list_items(feed.id, 10, 0, None, None).unwrap()[0].id;

        // Initial insert
        store
            .upsert_item_analyses(
                "schema-abc",
                "model-v1",
                &[(
                    item_id,
                    "hash-old".to_string(),
                    "{\"old\":true}".to_string(),
                )],
                1000,
            )
            .unwrap();

        // Overwrite with same (item_id, schema_hash)
        store
            .upsert_item_analyses(
                "schema-abc",
                "model-v2",
                &[(
                    item_id,
                    "hash-new".to_string(),
                    "{\"new\":true}".to_string(),
                )],
                2000,
            )
            .unwrap();

        // Should have the new values
        let results = store.get_item_analyses(&[item_id], "schema-abc").unwrap();
        assert_eq!(results.len(), 1);
        let analysis = &results[&item_id];
        assert_eq!(analysis.content_hash, "hash-new");
        assert_eq!(analysis.model, "model-v2");
        assert_eq!(analysis.payload_json, "{\"new\":true}");
        assert_eq!(analysis.analyzed_at, 2000);

        // Counts should still be 1 (overwrite, not insert)
        let counts = store.counts().unwrap();
        assert_eq!(counts.cached_analyses, 1);
    }

    #[test]
    fn item_analyses_cascade_delete_on_delete_feed() {
        let store = Store::open_in_memory().unwrap();
        let feed = store
            .create_feed(sample_feed("https://a.example/rss", "Test", &[]), 1000)
            .unwrap();
        let items = [NewItem {
            guid: "g1".into(),
            title: "Item One".into(),
            ..Default::default()
        }];
        store.upsert_items(feed.id, &items, 1000).unwrap();
        let item_id = store.list_items(feed.id, 10, 0, None, None).unwrap()[0].id;

        store
            .upsert_item_analyses(
                "schema-abc",
                "model-v1",
                &[(item_id, "hash".to_string(), "{}".to_string())],
                1000,
            )
            .unwrap();

        let counts_before = store.counts().unwrap();
        assert_eq!(counts_before.cached_analyses, 1);

        // Delete feed should cascade to items and then to item_analyses
        store.delete_feed(feed.id).unwrap();

        let counts_after = store.counts().unwrap();
        assert_eq!(counts_after.cached_analyses, 0);

        // Lookup should return empty
        let results = store.get_item_analyses(&[item_id], "schema-abc").unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn item_analyses_purge_expired() {
        let store = Store::open_in_memory().unwrap();
        let feed = store
            .create_feed(sample_feed("https://a.example/rss", "Test", &[]), 1000)
            .unwrap();

        // Insert two items with different cached_at timestamps
        store
            .upsert_items(
                feed.id,
                &[NewItem {
                    guid: "old".into(),
                    title: "Old Item".into(),
                    ..Default::default()
                }],
                500,
            )
            .unwrap();
        store
            .upsert_items(
                feed.id,
                &[NewItem {
                    guid: "new".into(),
                    title: "New Item".into(),
                    ..Default::default()
                }],
                2000,
            )
            .unwrap();

        let items = store.list_items(feed.id, 10, 0, None, None).unwrap();
        let old_item = items.iter().find(|i| i.guid == "old").unwrap();
        let new_item = items.iter().find(|i| i.guid == "new").unwrap();

        // Insert analyses with different timestamps
        store
            .upsert_item_analyses(
                "schema-old",
                "model",
                &[(old_item.id, "h1".to_string(), "{}".to_string())],
                500,
            )
            .unwrap();
        store
            .upsert_item_analyses(
                "schema-new",
                "model",
                &[(new_item.id, "h2".to_string(), "{}".to_string())],
                2000,
            )
            .unwrap();

        let counts_before = store.counts().unwrap();
        assert_eq!(counts_before.cached_analyses, 2);

        // Purge with cutoff at 1000 should remove the old item and its analysis
        store.purge_expired(1000).unwrap();

        // Old item should be gone
        let old_after = store
            .get_item_analyses(&[old_item.id], "schema-old")
            .unwrap();
        assert!(old_after.is_empty());

        // New item's analysis should still exist
        let new_after = store
            .get_item_analyses(&[new_item.id], "schema-new")
            .unwrap();
        assert_eq!(new_after.len(), 1);

        // Count should be 1 (only the new analysis remains)
        let counts_after = store.counts().unwrap();
        assert_eq!(counts_after.cached_analyses, 1);
    }

    #[test]
    fn item_analyses_purge_all_cache() {
        let store = Store::open_in_memory().unwrap();
        let feed = store
            .create_feed(sample_feed("https://a.example/rss", "Test", &[]), 1000)
            .unwrap();
        let items = [NewItem {
            guid: "g1".into(),
            title: "Item One".into(),
            ..Default::default()
        }];
        store.upsert_items(feed.id, &items, 1000).unwrap();
        let item_id = store.list_items(feed.id, 10, 0, None, None).unwrap()[0].id;

        store
            .upsert_item_analyses(
                "schema-abc",
                "model",
                &[(item_id, "hash".to_string(), "{}".to_string())],
                1000,
            )
            .unwrap();

        let counts_before = store.counts().unwrap();
        assert_eq!(counts_before.cached_analyses, 1);

        // Purge all cache
        store.purge_all_cache().unwrap();

        let counts_after = store.counts().unwrap();
        assert_eq!(counts_after.cached_analyses, 0);

        // Lookup should return empty
        let results = store.get_item_analyses(&[item_id], "schema-abc").unwrap();
        assert!(results.is_empty());

        // Feed should still exist (subscriptions preserved)
        assert!(store.get_feed(feed.id).unwrap().is_some());
    }

    #[test]
    fn item_analyses_counts_reflects_stored_entries() {
        let store = Store::open_in_memory().unwrap();
        let feed = store
            .create_feed(sample_feed("https://a.example/rss", "Test", &[]), 1000)
            .unwrap();
        let items = [
            NewItem {
                guid: "g1".into(),
                title: "Item One".into(),
                ..Default::default()
            },
            NewItem {
                guid: "g2".into(),
                title: "Item Two".into(),
                ..Default::default()
            },
        ];
        store.upsert_items(feed.id, &items, 1000).unwrap();
        let item_ids: Vec<i64> = store
            .list_items(feed.id, 10, 0, None, None)
            .unwrap()
            .iter()
            .map(|i| i.id)
            .collect();

        let counts = store.counts().unwrap();
        assert_eq!(counts.cached_analyses, 0);

        // Insert one analysis
        store
            .upsert_item_analyses(
                "schema-1",
                "model",
                &[(item_ids[0], "h1".to_string(), "{}".to_string())],
                1000,
            )
            .unwrap();
        assert_eq!(store.counts().unwrap().cached_analyses, 1);

        // Insert another
        store
            .upsert_item_analyses(
                "schema-2",
                "model",
                &[(item_ids[1], "h2".to_string(), "{}".to_string())],
                1000,
            )
            .unwrap();
        assert_eq!(store.counts().unwrap().cached_analyses, 2);

        // Batch insert multiple
        store
            .upsert_item_analyses(
                "schema-3",
                "model",
                &[
                    (item_ids[0], "h3".to_string(), "{}".to_string()),
                    (item_ids[1], "h4".to_string(), "{}".to_string()),
                ],
                1000,
            )
            .unwrap();
        assert_eq!(store.counts().unwrap().cached_analyses, 4);
    }
}
