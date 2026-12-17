//! The bookmark database: a single SQLite file that is the source of truth.
//!
//! Every write runs in an `IMMEDIATE` transaction (the write lock is taken up
//! front, so concurrent writers queue instead of failing mid-transaction), and
//! the full-text index is maintained in the same transaction, so it can never
//! drift from the data. `url_key UNIQUE` makes duplicate bookmarks impossible
//! even when several processes add the same URL at once.
//!
//! Updates are optimistic: each bookmark carries a `version`, and an update
//! must name the version it was based on. A stale update is rejected with
//! [`StaleWrite`] rather than overwriting someone else's change.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::model::Bookmark;
use crate::urls;

const SCHEMA_VERSION: i64 = 1;
/// Identifies cairn databases in the SQLite header (`PRAGMA application_id`).
const APPLICATION_ID: i64 = 0x6361_6972; // "cair"
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// A bookmark as stored, with its identity and concurrency metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub id: i64,
    pub slug: String,
    pub version: i64,
    pub bookmark: Bookmark,
}

/// Returned (inside `anyhow::Error`) when an update is based on an old version.
#[derive(Debug)]
pub struct StaleWrite {
    pub slug: String,
}

impl std::fmt::Display for StaleWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} was changed by another program; reload and try again",
            self.slug
        )
    }
}

impl std::error::Error for StaleWrite {}

pub fn is_stale_write(error: &anyhow::Error) -> bool {
    error.downcast_ref::<StaleWrite>().is_some()
}

pub enum AddResult {
    Created(Record),
    Existing(Record),
}

/// Outcome of a bulk insert.
#[derive(Debug, Default)]
pub struct BulkReport {
    pub created: Vec<Record>,
    pub duplicates: Vec<String>,
}

/// A bookmark to insert, plus optional article text and trash state.
pub struct NewBookmark {
    pub bookmark: Bookmark,
    pub article: Option<String>,
    /// Preferred slug (e.g. when migrating); a suffix is added on collision.
    pub slug: Option<String>,
    /// `Some(timestamp)` inserts the bookmark directly into the trash.
    pub deleted_at: Option<String>,
}

impl NewBookmark {
    pub fn new(bookmark: Bookmark) -> Self {
        Self {
            bookmark,
            article: None,
            slug: None,
            deleted_at: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TagCount {
    pub name: String,
    pub count: usize,
}

pub struct Store {
    conn: Connection,
    path: PathBuf,
}

impl Store {
    /// Open (creating if needed) the database at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if path.is_dir() {
            bail!(
                "{} is a directory, not a cairn database. If it is an old folder library, run `cairn migrate {}`.",
                path.display(),
                path.display()
            );
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open database {}", path.display()))?;
        Self::init(conn, path)
    }

    /// Open an existing database without creating it.
    pub fn open_existing(path: &Path) -> Result<Self> {
        if !path.is_file() {
            bail!("No cairn database at {}", path.display());
        }
        Self::open(path)
    }

    fn init(conn: Connection, path: &Path) -> Result<Self> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;

        let app_id: i64 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let has_tables: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table')",
            [],
            |r| r.get(0),
        )?;

        if has_tables && app_id != APPLICATION_ID {
            bail!(
                "{} is an SQLite file, but not a cairn database",
                path.display()
            );
        }
        if version > SCHEMA_VERSION {
            bail!(
                "{} was created by a newer cairn (schema {}, this build supports {})",
                path.display(),
                version,
                SCHEMA_VERSION
            );
        }

        let mut store = Self {
            conn,
            path: path.to_path_buf(),
        };
        if version < SCHEMA_VERSION {
            store.migrate_schema(version)?;
        }
        Ok(store)
    }

    fn migrate_schema(&mut self, from: i64) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Re-check under the write lock: another process may have migrated.
        let current: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if current >= SCHEMA_VERSION {
            return Ok(());
        }
        if from == 0 {
            tx.execute_batch(SCHEMA_V1)?;
        }
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write_tx(&mut self) -> Result<Transaction<'_>> {
        Ok(self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    // --- Reads ---------------------------------------------------------

    /// All live (non-trashed) bookmarks, newest first.
    pub fn list(&self) -> Result<Vec<Record>> {
        self.query_records(
            "WHERE b.deleted_at IS NULL ORDER BY b.added DESC, b.id DESC",
            [],
        )
    }

    /// Trashed bookmarks, most recently trashed first.
    pub fn list_trash(&self) -> Result<Vec<Record>> {
        self.query_records(
            "WHERE b.deleted_at IS NOT NULL ORDER BY b.deleted_at DESC, b.id DESC",
            [],
        )
    }

    pub fn get(&self, id: i64) -> Result<Option<Record>> {
        Ok(self
            .query_records("WHERE b.id = ?1", [id])?
            .into_iter()
            .next())
    }

    /// Look up a live bookmark by slug.
    pub fn get_by_slug(&self, slug: &str) -> Result<Option<Record>> {
        Ok(self
            .query_records("WHERE b.slug = ?1 AND b.deleted_at IS NULL", [slug])?
            .into_iter()
            .next())
    }

    /// Look up a live bookmark whose URL is a canonical duplicate of `url`.
    pub fn find_by_url(&self, url: &str) -> Result<Option<Record>> {
        let Some(key) = urls::canonical_key(url) else {
            return Ok(None);
        };
        Ok(self
            .query_records("WHERE b.url_key = ?1 AND b.deleted_at IS NULL", [key])?
            .into_iter()
            .next())
    }

    /// Ids of bookmarks with saved page text (the same test as `article`),
    /// without reading the text itself.
    pub fn ids_with_article(&self) -> Result<std::collections::HashSet<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM bookmarks
                 WHERE trim(coalesce(article, ''), ' ' || char(9, 10, 13)) != ''",
        )?;
        let ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    pub fn article(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT article FROM bookmarks WHERE id = ?1", [id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten()
            .filter(|text| !text.trim().is_empty()))
    }

    pub fn count(&self) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM bookmarks WHERE deleted_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Live tags with bookmark counts, alphabetically.
    pub fn tags(&self) -> Result<Vec<TagCount>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.name, COUNT(b.id)
             FROM tags t
             JOIN bookmark_tags bt ON bt.tag_id = t.id
             JOIN bookmarks b ON b.id = bt.bookmark_id AND b.deleted_at IS NULL
             GROUP BY t.id
             ORDER BY t.name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(TagCount {
                name: r.get(0)?,
                count: r.get::<_, i64>(1)? as usize,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Full-text search; returns live bookmark ids, best match first.
    pub fn search(&self, query: &str) -> Result<Vec<i64>> {
        let Some(query) = match_query(query) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare(
            "SELECT f.rowid
             FROM bookmarks_fts f
             JOIN bookmarks b ON b.id = f.rowid AND b.deleted_at IS NULL
             WHERE bookmarks_fts MATCH ?1
             ORDER BY bm25(bookmarks_fts, 10.0, 3.0, 2.0, 4.0, 6.0, 2.0, 1.0)
             LIMIT 1000",
        )?;
        let rows = stmt.query_map([query], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A value that changes whenever any connection commits a write.
    ///
    /// SQLite's `data_version` only reflects *other* connections' commits, so
    /// combine it with this connection's own change counter.
    pub fn change_token(&self) -> Result<(i64, u64)> {
        let data_version: i64 = self
            .conn
            .pragma_query_value(None, "data_version", |r| r.get(0))?;
        Ok((data_version, self.conn.total_changes()))
    }

    fn query_records<P: rusqlite::Params>(&self, clause: &str, params: P) -> Result<Vec<Record>> {
        let sql = format!(
            "SELECT b.id, b.slug, b.version, b.url, b.title, b.description, b.authors,
                    b.site, b.year, b.added,
                    (SELECT json_group_array(name) FROM (
                        SELECT t.name FROM bookmark_tags bt JOIN tags t ON t.id = bt.tag_id
                        WHERE bt.bookmark_id = b.id ORDER BY bt.position))
             FROM bookmarks b {}",
            clause
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params, |r| {
            let authors: String = r.get(6)?;
            let tags: String = r.get(10)?;
            Ok(Record {
                id: r.get(0)?,
                slug: r.get(1)?,
                version: r.get(2)?,
                bookmark: Bookmark {
                    url: r.get(3)?,
                    title: r.get(4)?,
                    description: r.get(5)?,
                    authors: serde_json::from_str(&authors).unwrap_or_default(),
                    site: r.get(7)?,
                    year: r.get(8)?,
                    tags: serde_json::from_str(&tags).unwrap_or_default(),
                    added: r.get(9)?,
                },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // --- Writes --------------------------------------------------------

    /// Add a bookmark unless a canonical duplicate already exists.
    pub fn add(&mut self, new: NewBookmark) -> Result<AddResult> {
        let tx = self.write_tx()?;
        let key = url_key(&new.bookmark.url)?;
        if let Some(id) = live_id_for_key(&tx, &key)? {
            tx.commit()?;
            let record = self.get(id)?.context("bookmark vanished")?;
            return Ok(AddResult::Existing(record));
        }
        let id = insert(&tx, &new, &key)?;
        tx.commit()?;
        Ok(AddResult::Created(
            self.get(id)?.context("bookmark vanished")?,
        ))
    }

    /// Insert many bookmarks in one transaction: all or nothing.
    pub fn add_many(&mut self, items: Vec<NewBookmark>) -> Result<BulkReport> {
        let tx = self.write_tx()?;
        let mut created_ids = Vec::new();
        let mut duplicates = Vec::new();
        for item in items {
            let key = url_key(&item.bookmark.url)?;
            // Trashed items (migration) never block or get blocked.
            if item.deleted_at.is_none() && live_id_for_key(&tx, &key)?.is_some() {
                duplicates.push(item.bookmark.url);
                continue;
            }
            created_ids.push(insert(&tx, &item, &key)?);
        }
        tx.commit()?;

        let mut created = Vec::with_capacity(created_ids.len());
        for id in created_ids {
            created.push(self.get(id)?.context("bookmark vanished")?);
        }
        Ok(BulkReport {
            created,
            duplicates,
        })
    }

    /// Replace a bookmark's metadata, if it is still at `expected_version`.
    pub fn update(
        &mut self,
        id: i64,
        expected_version: i64,
        bookmark: &Bookmark,
    ) -> Result<Record> {
        let tx = self.write_tx()?;
        let (slug, version, deleted): (String, i64, bool) = tx
            .query_row(
                "SELECT slug, version, deleted_at IS NOT NULL FROM bookmarks WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| anyhow!("Bookmark no longer exists"))?;
        if version != expected_version || deleted {
            return Err(StaleWrite { slug }.into());
        }

        let key = url_key(&bookmark.url)?;
        if let Some(other) = live_id_for_key(&tx, &key)?
            && other != id
        {
            let other_slug: String =
                tx.query_row("SELECT slug FROM bookmarks WHERE id = ?1", [other], |r| {
                    r.get(0)
                })?;
            bail!("Another bookmark already has this URL: {}", other_slug);
        }

        tx.execute(
            "UPDATE bookmarks SET url = ?2, url_key = ?3, title = ?4, description = ?5,
                 authors = ?6, site = ?7, year = ?8, added = ?9,
                 version = version + 1, updated_at = ?10
             WHERE id = ?1",
            params![
                id,
                bookmark.url,
                key,
                bookmark.title,
                bookmark.description,
                serde_json::to_string(&bookmark.authors)?,
                bookmark.site,
                bookmark.year,
                bookmark.added,
                now(),
            ],
        )?;
        set_tags(&tx, id, &bookmark.tags)?;
        refresh_fts(&tx, id)?;
        tx.commit()?;
        self.get(id)?.context("bookmark vanished")
    }

    /// Store extracted article text (does not bump the version: it is
    /// derived from the URL, not user-edited metadata).
    pub fn set_article(&mut self, id: i64, article: Option<&str>) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE bookmarks SET article = ?2 WHERE id = ?1",
            params![id, article],
        )?;
        refresh_fts(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    /// Move a live bookmark to the trash.
    pub fn trash(&mut self, id: i64) -> Result<()> {
        let tx = self.write_tx()?;
        let n = tx.execute(
            "UPDATE bookmarks SET deleted_at = ?2, version = version + 1
             WHERE id = ?1 AND deleted_at IS NULL",
            params![id, now()],
        )?;
        if n == 0 {
            bail!("Bookmark is not in the library");
        }
        refresh_fts(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    /// Restore the most recently trashed bookmark with this slug.
    pub fn restore(&mut self, slug: &str) -> Result<Record> {
        let tx = self.write_tx()?;
        let (id, key): (i64, String) = tx
            .query_row(
                "SELECT id, url_key FROM bookmarks
                 WHERE slug = ?1 AND deleted_at IS NOT NULL
                 ORDER BY deleted_at DESC LIMIT 1",
                [slug],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| anyhow!("No trashed bookmark named {}", slug))?;
        if let Some(existing) = live_id_for_key(&tx, &key)? {
            let existing_slug: String = tx.query_row(
                "SELECT slug FROM bookmarks WHERE id = ?1",
                [existing],
                |r| r.get(0),
            )?;
            bail!(
                "Cannot restore {}: the library already has this URL as {}",
                slug,
                existing_slug
            );
        }
        tx.execute(
            "UPDATE bookmarks SET deleted_at = NULL, version = version + 1 WHERE id = ?1",
            [id],
        )?;
        refresh_fts(&tx, id)?;
        tx.commit()?;
        self.get(id)?.context("bookmark vanished")
    }

    /// Permanently delete everything in the trash. Returns how many.
    pub fn empty_trash(&mut self) -> Result<usize> {
        let tx = self.write_tx()?;
        let ids: Vec<i64> = {
            let mut stmt = tx.prepare("SELECT id FROM bookmarks WHERE deleted_at IS NOT NULL")?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for id in &ids {
            tx.execute("DELETE FROM bookmarks_fts WHERE rowid = ?1", [id])?;
            tx.execute("DELETE FROM bookmarks WHERE id = ?1", [id])?;
        }
        delete_unused_tags(&tx)?;
        tx.commit()?;
        Ok(ids.len())
    }

    /// Rename a tag everywhere, atomically. If `new` already exists the two
    /// tags are merged. Returns the number of bookmarks affected.
    pub fn rename_tag(&mut self, old: &str, new: &str) -> Result<usize> {
        let new = normalize_tag(new).ok_or_else(|| anyhow!("Tag name cannot be empty"))?;
        let tx = self.write_tx()?;
        let old_id: i64 = tx
            .query_row("SELECT id FROM tags WHERE name = ?1", [old], |r| r.get(0))
            .optional()?
            .ok_or_else(|| anyhow!("No tag named {}", old))?;
        if old == new {
            return Ok(0);
        }

        let affected: Vec<i64> = {
            let mut stmt = tx.prepare("SELECT bookmark_id FROM bookmark_tags WHERE tag_id = ?1")?;
            stmt.query_map([old_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };

        let existing: Option<i64> = tx
            .query_row("SELECT id FROM tags WHERE name = ?1", [&new], |r| r.get(0))
            .optional()?;
        match existing {
            None => {
                tx.execute(
                    "UPDATE tags SET name = ?2 WHERE id = ?1",
                    params![old_id, new],
                )?;
            }
            Some(new_id) => {
                // Merge: bookmarks that already have `new` just lose `old`.
                tx.execute(
                    "DELETE FROM bookmark_tags WHERE tag_id = ?1 AND bookmark_id IN
                        (SELECT bookmark_id FROM bookmark_tags WHERE tag_id = ?2)",
                    params![old_id, new_id],
                )?;
                tx.execute(
                    "UPDATE bookmark_tags SET tag_id = ?2 WHERE tag_id = ?1",
                    params![old_id, new_id],
                )?;
                tx.execute("DELETE FROM tags WHERE id = ?1", [old_id])?;
            }
        }
        for id in &affected {
            tx.execute(
                "UPDATE bookmarks SET version = version + 1, updated_at = ?2 WHERE id = ?1",
                params![id, now()],
            )?;
            refresh_fts(&tx, *id)?;
        }
        tx.commit()?;
        Ok(affected.len())
    }

    /// Rebuild the full-text index from the bookmarks table.
    pub fn rebuild_search(&mut self) -> Result<usize> {
        let tx = self.write_tx()?;
        tx.execute("DELETE FROM bookmarks_fts", [])?;
        let ids: Vec<i64> = {
            let mut stmt = tx.prepare("SELECT id FROM bookmarks")?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for id in &ids {
            refresh_fts(&tx, *id)?;
        }
        tx.commit()?;
        self.count()
    }

    /// Snapshot the database to `dest`, safely, even while others write.
    pub fn backup_to(&self, dest: &Path) -> Result<()> {
        if dest.exists() {
            bail!("{} already exists", dest.display());
        }
        let dest_str = dest
            .to_str()
            .ok_or_else(|| anyhow!("Backup path must be valid UTF-8"))?;
        self.conn.execute("VACUUM INTO ?1", [dest_str])?;
        Ok(())
    }

    // --- Integrity -----------------------------------------------------

    /// Problems found by SQLite's integrity check, search-index consistency,
    /// and metadata sanity checks.
    pub fn check(&self) -> Result<Vec<String>> {
        let mut issues = Vec::new();

        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let row = row?;
            if row != "ok" {
                issues.push(format!("database: {}", row));
            }
        }
        let mut stmt = self.conn.prepare("PRAGMA foreign_key_check")?;
        let fk_problems = stmt.query_map([], |_| Ok(()))?.count();
        if fk_problems > 0 {
            issues.push(format!("database: {} broken tag links", fk_problems));
        }

        let indexed: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM bookmarks_fts", [], |r| r.get(0))?;
        let total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM bookmarks", [], |r| r.get(0))?;
        if indexed != total {
            issues.push(format!(
                "search index has {} entries for {} bookmarks (run `cairn reindex`)",
                indexed, total
            ));
        }

        for record in self.list()? {
            let b = &record.bookmark;
            if urls::normalize(&b.url).is_err() {
                issues.push(format!("invalid url: {} ({})", record.slug, b.url));
            }
            if b.title.trim().is_empty() {
                issues.push(format!("missing title: {}", record.slug));
            }
            if b.added.is_none() {
                issues.push(format!("missing added date: {}", record.slug));
            }
        }
        Ok(issues)
    }

    /// Fill in missing `added` dates with today. Returns how many were fixed.
    pub fn fix_missing_added(&mut self) -> Result<usize> {
        let tx = self.write_tx()?;
        let n = tx.execute(
            "UPDATE bookmarks SET added = ?1, version = version + 1
             WHERE added IS NULL AND deleted_at IS NULL",
            [today()],
        )?;
        tx.commit()?;
        Ok(n)
    }
}

// --- Helpers -------------------------------------------------------------

fn url_key(url: &str) -> Result<String> {
    urls::canonical_key(url).ok_or_else(|| anyhow!("Not a valid web URL: {}", url))
}

fn live_id_for_key(tx: &Transaction, key: &str) -> Result<Option<i64>> {
    Ok(tx
        .query_row(
            "SELECT id FROM bookmarks WHERE url_key = ?1 AND deleted_at IS NULL",
            [key],
            |r| r.get(0),
        )
        .optional()?)
}

fn insert(tx: &Transaction, new: &NewBookmark, key: &str) -> Result<i64> {
    let b = &new.bookmark;
    let base = new
        .slug
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| make_slug(b));
    let slug = unique_slug(tx, &base)?;
    tx.execute(
        "INSERT INTO bookmarks (slug, url, url_key, title, description, authors, site, year,
                                added, article, deleted_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
        params![
            slug,
            b.url,
            key,
            b.title,
            b.description,
            serde_json::to_string(&b.authors)?,
            b.site,
            b.year,
            b.added,
            new.article,
            new.deleted_at,
            now(),
        ],
    )?;
    let id = tx.last_insert_rowid();
    set_tags(tx, id, &b.tags)?;
    refresh_fts(tx, id)?;
    Ok(id)
}

fn unique_slug(tx: &Transaction, base: &str) -> Result<String> {
    let taken = |slug: &str| -> Result<bool> {
        Ok(tx
            .query_row(
                "SELECT 1 FROM bookmarks WHERE slug = ?1",
                [slug],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    };
    if !taken(base)? {
        return Ok(base.to_string());
    }
    for n in 2.. {
        let candidate = format!("{}-{}", base, n);
        if !taken(&candidate)? {
            return Ok(candidate);
        }
    }
    unreachable!()
}

fn set_tags(tx: &Transaction, id: i64, tags: &[String]) -> Result<()> {
    tx.execute("DELETE FROM bookmark_tags WHERE bookmark_id = ?1", [id])?;
    let mut seen = std::collections::HashSet::new();
    for (position, tag) in tags.iter().filter_map(|t| normalize_tag(t)).enumerate() {
        if !seen.insert(tag.clone()) {
            continue;
        }
        tx.execute("INSERT OR IGNORE INTO tags (name) VALUES (?1)", [&tag])?;
        let tag_id: i64 =
            tx.query_row("SELECT id FROM tags WHERE name = ?1", [&tag], |r| r.get(0))?;
        tx.execute(
            "INSERT INTO bookmark_tags (bookmark_id, tag_id, position) VALUES (?1, ?2, ?3)",
            params![id, tag_id, position as i64],
        )?;
    }
    delete_unused_tags(tx)?;
    Ok(())
}

fn delete_unused_tags(tx: &Transaction) -> Result<()> {
    tx.execute(
        "DELETE FROM tags WHERE id NOT IN (SELECT DISTINCT tag_id FROM bookmark_tags)",
        [],
    )?;
    Ok(())
}

/// Recompute a bookmark's full-text row from its current data.
fn refresh_fts(tx: &Transaction, id: i64) -> Result<()> {
    tx.execute("DELETE FROM bookmarks_fts WHERE rowid = ?1", [id])?;
    tx.execute(
        "INSERT INTO bookmarks_fts (rowid, title, description, authors, site, tags, url, article)
         SELECT b.id, b.title, coalesce(b.description, ''),
                (SELECT coalesce(group_concat(value, '; '), '') FROM json_each(b.authors)),
                coalesce(b.site, ''),
                (SELECT coalesce(group_concat(t.name, ', '), '')
                   FROM bookmark_tags bt JOIN tags t ON t.id = bt.tag_id
                  WHERE bt.bookmark_id = b.id),
                b.url, coalesce(b.article, '')
         FROM bookmarks b WHERE b.id = ?1",
        [id],
    )?;
    Ok(())
}

/// Lowercase, whitespace collapsed to `-`, `&` dropped, no repeated `-`.
pub fn normalize_tag(raw: &str) -> Option<String> {
    let joined = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase()
        .replace('&', "");
    let mut tag = String::with_capacity(joined.len());
    for ch in joined.chars() {
        if ch == '-' && tag.ends_with('-') {
            continue;
        }
        tag.push(ch);
    }
    let tag = tag.trim_matches('-').to_string();
    if tag.is_empty() { None } else { Some(tag) }
}

/// `{site}-{title}` slug, matching the old folder naming.
pub fn make_slug(bookmark: &Bookmark) -> String {
    use slug::slugify;

    let site = bookmark
        .site
        .as_deref()
        .map(|s| {
            let s = s.trim().trim_start_matches("www.");
            s.split_once('.').map(|(h, _)| h).unwrap_or(s).to_string()
        })
        .unwrap_or_else(|| "site".to_string());

    let title_source = if bookmark.title == bookmark.url {
        url::Url::parse(&bookmark.url)
            .ok()
            .and_then(|url| {
                url.path_segments()?
                    .rfind(|segment| !segment.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "home".to_string())
    } else {
        bookmark.title.clone()
    };
    let title = slugify(title_source);
    let title = if title.is_empty() {
        "untitled"
    } else {
        title.get(..title.len().min(48)).unwrap_or(&title)
    };
    slugify(format!("{}-{}", site, title))
}

fn match_query(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| format!("\"{}\"*", term.replace('"', "\"\"")))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" AND "))
    }
}

fn now() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// Group live bookmarks that look like duplicates: same canonical URL, or
/// same title (case-insensitive). Each group has two or more ids.
pub fn duplicate_groups(records: &[Record]) -> Vec<Vec<i64>> {
    let mut by_title: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut by_url: HashMap<String, Vec<i64>> = HashMap::new();
    for r in records {
        if let Some(key) = urls::canonical_key(&r.bookmark.url) {
            by_url.entry(key).or_default().push(r.id);
        }
        let title = r.bookmark.title.trim().to_lowercase();
        if !title.is_empty() && title != r.bookmark.url.to_lowercase() {
            by_title.entry(title).or_default().push(r.id);
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut groups = Vec::new();
    for ids in by_url.into_values().chain(by_title.into_values()) {
        let group: Vec<i64> = ids.into_iter().filter(|id| !seen.contains(id)).collect();
        if group.len() > 1 {
            seen.extend(group.iter().copied());
            groups.push(group);
        }
    }
    groups
}

const SCHEMA_V1: &str = "
CREATE TABLE bookmarks (
    id          INTEGER PRIMARY KEY,
    slug        TEXT NOT NULL UNIQUE,
    url         TEXT NOT NULL,
    url_key     TEXT NOT NULL,
    title       TEXT NOT NULL,
    description TEXT,
    authors     TEXT NOT NULL DEFAULT '[]',
    site        TEXT,
    year        INTEGER,
    added       TEXT,
    article     TEXT,
    version     INTEGER NOT NULL DEFAULT 1,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    deleted_at  TEXT
);
-- One live bookmark per canonical URL; trashed copies don't count.
CREATE UNIQUE INDEX bookmarks_live_url ON bookmarks(url_key) WHERE deleted_at IS NULL;

CREATE TABLE tags (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);

CREATE TABLE bookmark_tags (
    bookmark_id INTEGER NOT NULL REFERENCES bookmarks(id) ON DELETE CASCADE,
    tag_id      INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    position    INTEGER NOT NULL,
    PRIMARY KEY (bookmark_id, tag_id)
);
CREATE INDEX bookmark_tags_tag ON bookmark_tags(tag_id);

CREATE VIRTUAL TABLE bookmarks_fts USING fts5(
    title, description, authors, site, tags, url, article
);
";

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    pub fn bookmark(url: &str, title: &str, tags: &[&str]) -> Bookmark {
        Bookmark {
            url: url.to_string(),
            title: title.to_string(),
            description: Some("Synthetic description".to_string()),
            authors: vec!["Example Author".to_string()],
            site: url::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string)),
            year: Some(2026),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            added: Some("2026-01-01".to_string()),
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let temp = tempdir().unwrap();
        let store = Store::open(&temp.path().join("lib.db")).unwrap();
        (temp, store)
    }

    fn created(result: AddResult) -> Record {
        match result {
            AddResult::Created(r) => r,
            AddResult::Existing(_) => panic!("expected a new bookmark"),
        }
    }

    #[test]
    fn add_and_read_round_trip() {
        let (_t, mut s) = store();
        let b = bookmark("https://example.com/a", "Alpha", &["Rust", "tui"]);
        let r = created(s.add(NewBookmark::new(b.clone())).unwrap());
        assert_eq!(r.slug, "example-alpha");
        assert_eq!(r.version, 1);
        let mut expected = b;
        expected.tags = vec!["rust".into(), "tui".into()];
        assert_eq!(s.get(r.id).unwrap().unwrap().bookmark, expected);
    }

    #[test]
    fn canonical_duplicates_are_rejected() {
        let (_t, mut s) = store();
        let first = created(
            s.add(NewBookmark::new(bookmark(
                "https://www.example.com/a/",
                "A",
                &[],
            )))
            .unwrap(),
        );
        match s
            .add(NewBookmark::new(bookmark(
                "http://example.com/a?utm_source=x",
                "A again",
                &[],
            )))
            .unwrap()
        {
            AddResult::Existing(r) => assert_eq!(r.id, first.id),
            AddResult::Created(_) => panic!("duplicate was created"),
        }
        assert_eq!(s.count().unwrap(), 1);
    }

    #[test]
    fn slugs_get_suffixes() {
        let (_t, mut s) = store();
        let a = created(
            s.add(NewBookmark::new(bookmark(
                "https://example.com/1",
                "Same",
                &[],
            )))
            .unwrap(),
        );
        let b = created(
            s.add(NewBookmark::new(bookmark(
                "https://example.com/2",
                "Same",
                &[],
            )))
            .unwrap(),
        );
        assert_eq!(a.slug, "example-same");
        assert_eq!(b.slug, "example-same-2");
    }

    #[test]
    fn stale_update_is_rejected() {
        let (_t, mut s) = store();
        let r = created(
            s.add(NewBookmark::new(bookmark(
                "https://example.com/a",
                "A",
                &[],
            )))
            .unwrap(),
        );
        let mut edited = r.bookmark.clone();
        edited.title = "First edit".into();
        let r2 = s.update(r.id, r.version, &edited).unwrap();
        assert_eq!(r2.version, 2);

        edited.title = "Edit based on old version".into();
        let err = s.update(r.id, r.version, &edited).unwrap_err();
        assert!(is_stale_write(&err), "{}", err);
        assert_eq!(s.get(r.id).unwrap().unwrap().bookmark.title, "First edit");
    }

    #[test]
    fn update_cannot_create_duplicate_url() {
        let (_t, mut s) = store();
        created(
            s.add(NewBookmark::new(bookmark(
                "https://example.com/a",
                "A",
                &[],
            )))
            .unwrap(),
        );
        let b = created(
            s.add(NewBookmark::new(bookmark(
                "https://example.com/b",
                "B",
                &[],
            )))
            .unwrap(),
        );
        let mut edited = b.bookmark.clone();
        edited.url = "https://www.example.com/a".into();
        assert!(s.update(b.id, b.version, &edited).is_err());
    }

    #[test]
    fn rename_tag_is_atomic_and_merges() {
        let (_t, mut s) = store();
        for (i, tags) in [
            &["ml-&-vision"][..],
            &["ml-&-vision", "ml-vision"],
            &["other"],
        ]
        .iter()
        .enumerate()
        {
            let url = format!("https://example.com/{}", i);
            // Store raw tag text the way an old import would have.
            let mut b = bookmark(&url, &format!("B{}", i), &[]);
            b.tags = tags.iter().map(|t| t.to_string()).collect();
            s.add(NewBookmark::new(b)).unwrap();
        }
        // `&` is dropped on insert, so both collapse to ml-vision already.
        let tags = s.tags().unwrap();
        assert_eq!(
            tags,
            vec![
                TagCount {
                    name: "ml-vision".into(),
                    count: 2
                },
                TagCount {
                    name: "other".into(),
                    count: 1
                },
            ]
        );

        assert_eq!(s.rename_tag("ml-vision", "Vision").unwrap(), 2);
        assert_eq!(
            s.rename_tag("other", "vision").unwrap(),
            1,
            "merge into existing"
        );
        let tags = s.tags().unwrap();
        assert_eq!(
            tags,
            vec![TagCount {
                name: "vision".into(),
                count: 3
            }]
        );
        assert_eq!(
            s.search("vision").unwrap().len(),
            3,
            "search sees renamed tag"
        );
        assert!(s.rename_tag("missing", "x").is_err());
    }

    #[test]
    fn trash_restore_and_empty() {
        let (_t, mut s) = store();
        let r = created(
            s.add(NewBookmark::new(bookmark(
                "https://example.com/a",
                "Trash me",
                &["t"],
            )))
            .unwrap(),
        );
        s.trash(r.id).unwrap();
        assert_eq!(s.count().unwrap(), 0);
        assert!(s.search("Trash").unwrap().is_empty());
        assert!(s.tags().unwrap().is_empty(), "trashed tags are hidden");

        // While trashed, the URL can be added again...
        let again = created(
            s.add(NewBookmark::new(bookmark(
                "https://example.com/a",
                "New copy",
                &[],
            )))
            .unwrap(),
        );
        // ...and restoring the old one is refused while the new one is live.
        assert!(s.restore(&r.slug).is_err());
        s.trash(again.id).unwrap();

        let restored = s.restore(&r.slug).unwrap();
        assert_eq!(restored.bookmark.title, "Trash me");
        assert_eq!(s.search("Trash").unwrap(), vec![r.id]);

        assert_eq!(s.empty_trash().unwrap(), 1);
        assert_eq!(s.count().unwrap(), 1);
        assert!(s.check().unwrap().is_empty());
    }

    #[test]
    fn search_covers_article_and_tags() {
        let (_t, mut s) = store();
        let r = created(
            s.add(NewBookmark::new(bookmark(
                "https://example.com/a",
                "Plain",
                &["cartography"],
            )))
            .unwrap(),
        );
        s.set_article(r.id, Some("A uniquely searchable passage about cairns."))
            .unwrap();
        assert_eq!(s.search("searchable passage").unwrap(), vec![r.id]);
        assert_eq!(s.search("cartog").unwrap(), vec![r.id]);
        assert_eq!(
            s.article(r.id).unwrap().as_deref(),
            Some("A uniquely searchable passage about cairns.")
        );
    }

    #[test]
    fn add_many_is_all_or_nothing() {
        let (_t, mut s) = store();
        let items = vec![
            NewBookmark::new(bookmark("https://example.com/ok", "Ok", &[])),
            NewBookmark::new(bookmark("not a url", "Bad", &[])),
        ];
        assert!(s.add_many(items).is_err());
        assert_eq!(s.count().unwrap(), 0, "the valid row was rolled back");
    }

    #[test]
    fn concurrent_writers_never_duplicate() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("lib.db");
        Store::open(&path).unwrap();

        let handles: Vec<_> = (0..4)
            .map(|worker| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut s = Store::open(&path).unwrap();
                    for i in 0..50 {
                        // Every worker adds the same 50 URLs (canonical
                        // variants), plus 10 of its own.
                        let url = if worker % 2 == 0 {
                            format!("https://example.com/shared/{}", i)
                        } else {
                            format!("http://www.example.com/shared/{}/", i)
                        };
                        s.add(NewBookmark::new(bookmark(&url, "Shared", &["shared"])))
                            .unwrap();
                        if i < 10 {
                            let own = format!("https://example.com/w{}/{}", worker, i);
                            s.add(NewBookmark::new(bookmark(&own, "Own", &[]))).unwrap();
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let s = Store::open(&path).unwrap();
        assert_eq!(s.count().unwrap(), 50 + 4 * 10);
        assert!(s.check().unwrap().is_empty());
    }

    #[test]
    fn change_token_moves_on_external_write() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("lib.db");
        let watcher = Store::open(&path).unwrap();
        let before = watcher.change_token().unwrap();
        let mut writer = Store::open(&path).unwrap();
        writer
            .add(NewBookmark::new(bookmark(
                "https://example.com/a",
                "A",
                &[],
            )))
            .unwrap();
        assert_ne!(watcher.change_token().unwrap(), before);
    }

    #[test]
    fn rejects_foreign_sqlite_files_and_directories() {
        let temp = tempdir().unwrap();
        let foreign = temp.path().join("other.db");
        Connection::open(&foreign)
            .unwrap()
            .execute_batch("CREATE TABLE x (y)")
            .unwrap();
        assert!(Store::open(&foreign).is_err());
        assert!(Store::open(temp.path()).is_err());
    }

    #[test]
    fn backup_produces_openable_copy() {
        let (t, mut s) = store();
        s.add(NewBookmark::new(bookmark(
            "https://example.com/a",
            "A",
            &["x"],
        )))
        .unwrap();
        let dest = t.path().join("backup.db");
        s.backup_to(&dest).unwrap();
        let copy = Store::open_existing(&dest).unwrap();
        assert_eq!(copy.count().unwrap(), 1);
        assert!(s.backup_to(&dest).is_err(), "never overwrites");
    }

    #[test]
    fn normalize_tag_cleans_up() {
        assert_eq!(normalize_tag("ML & Vision").as_deref(), Some("ml-vision"));
        assert_eq!(normalize_tag("ml-&-vision").as_deref(), Some("ml-vision"));
        assert_eq!(normalize_tag(" & ").as_deref(), None);
    }

    #[test]
    fn duplicate_groups_by_url_and_title() {
        let mk = |id, url: &str, title: &str| Record {
            id,
            slug: format!("s{}", id),
            version: 1,
            bookmark: bookmark(url, title, &[]),
        };
        let records = vec![
            mk(1, "https://example.com/a", "One"),
            mk(2, "https://www.example.com/a/", "Two"),
            mk(3, "https://example.com/b", "Same title"),
            mk(4, "https://example.com/c", "same TITLE"),
            mk(5, "https://example.com/d", "Unique"),
        ];
        let mut groups = duplicate_groups(&records);
        groups.iter_mut().for_each(|g| g.sort());
        groups.sort();
        assert_eq!(groups, vec![vec![1, 2], vec![3, 4]]);
    }
}
