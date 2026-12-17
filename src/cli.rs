//! Output for scripts and AI agents. With `--json`, every command prints one
//! JSON object on stdout, the same shape as grimoire's:
//!
//! ```json
//! { "ok": true,  "data": …,    "warnings": [], "errors": [] }
//! { "ok": false, "data": null, "warnings": [], "errors": ["…"] }
//! ```
//!
//! Progress and notes for people go to stderr, so stdout is only the result.

use anyhow::{Context, Result};
use serde::Serialize;

use crate::db::{Record, Store};
use crate::model::Bookmark;

#[derive(Serialize)]
struct Response<T> {
    ok: bool,
    data: T,
    warnings: Vec<String>,
    errors: Vec<String>,
}

pub fn print_json<T: Serialize>(data: T) -> Result<()> {
    print_json_with_warnings(data, Vec::new())
}

pub fn print_json_with_warnings<T: Serialize>(data: T, warnings: Vec<String>) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(&Response {
            ok: true,
            data,
            warnings,
            errors: Vec::new(),
        })?
    );
    Ok(())
}

pub fn print_json_error(error: &anyhow::Error) {
    let response = Response {
        ok: false,
        data: (),
        warnings: Vec::new(),
        errors: vec![format!("{error:#}")],
    };
    println!("{}", serde_json::to_string_pretty(&response).unwrap());
}

/// A bookmark as `list`, `search` and `show` report it. `article` (the saved
/// page text) is only filled in by `show`, and only when asked for.
#[derive(Debug, Serialize)]
pub struct BookmarkRecord {
    pub slug: String,
    pub id: i64,
    #[serde(flatten)]
    pub bookmark: Bookmark,
    pub has_article: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub article: Option<String>,
}

impl BookmarkRecord {
    pub fn new(store: &Store, record: Record) -> Result<Self> {
        let has_article = store.article(record.id)?.is_some();
        Ok(Self::from_record(record, has_article))
    }

    pub fn from_record(record: Record, has_article: bool) -> Self {
        BookmarkRecord {
            slug: record.slug,
            id: record.id,
            bookmark: record.bookmark,
            has_article,
            article: None,
        }
    }
}

/// A live bookmark by slug, or by URL (matching the way duplicates are
/// detected, so `http://`, `www.` and tracking parameters don't matter).
pub fn find(store: &Store, slug_or_url: &str) -> Result<Record> {
    let wanted = slug_or_url.trim();
    let found = if wanted.contains("://") {
        store.find_by_url(wanted)?
    } else {
        store.get_by_slug(wanted)?
    };
    found.with_context(|| format!("No bookmark {wanted} (give a slug from `cairn list`, or a URL)"))
}
