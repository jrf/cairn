use anyhow::Result;
use url::Url;

use crate::db::{AddResult, NewBookmark, Record, Store};
use crate::fetch::{self, FetchResult};
use crate::metadata;
use crate::model::Bookmark;
use crate::urls;

/// A minimal bookmark for a URL, before any metadata is fetched.
pub fn placeholder(normalized_url: &str) -> Result<Bookmark> {
    let parsed = Url::parse(normalized_url)?;
    Ok(Bookmark {
        url: normalized_url.to_string(),
        title: normalized_url.to_string(),
        description: None,
        authors: vec![],
        site: parsed.host_str().map(str::to_string),
        year: None,
        tags: vec![],
        added: Some(metadata::today()),
    })
}

/// Save a URL immediately (before any network access).
pub fn capture_url(store: &mut Store, input: &str) -> Result<AddResult> {
    let normalized = urls::normalize(input)?;
    store.add(NewBookmark::new(placeholder(&normalized)?))
}

/// Fetch metadata for a saved bookmark and merge it in, filling only empty
/// fields. The fetch happens outside any transaction; the write is
/// version-checked, so a concurrent edit is never overwritten.
pub fn enrich_saved_bookmark(store: &mut Store, record: &Record) -> Result<Record> {
    let fetched = fetch::fetch_url(&record.bookmark.url)?;
    apply_fetched(store, record, fetched)
}

fn apply_fetched(store: &mut Store, record: &Record, fetched: FetchResult) -> Result<Record> {
    let mut updated = record.bookmark.clone();
    merge_missing(&mut updated, fetched.bookmark);
    let saved = store.update(record.id, record.version, &updated)?;
    if let Some(text) = fetch::extract_article(&fetched.html, &updated.url) {
        store.set_article(saved.id, Some(&text))?;
    }
    Ok(saved)
}

/// Fill fields of `target` that are empty with values from `fetched`.
pub fn merge_missing(target: &mut Bookmark, fetched: Bookmark) {
    if target.title.is_empty() || target.title == target.url {
        target.title = fetched.title;
    }
    if target.description.is_none() {
        target.description = fetched.description;
    }
    if target.authors.is_empty() {
        target.authors = fetched.authors;
    }
    if target.site.is_none() {
        target.site = fetched.site;
    }
    if target.year.is_none() {
        target.year = fetched.year;
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::db;

    fn fetched(title: &str) -> FetchResult {
        FetchResult {
            bookmark: Bookmark {
                url: "https://example.com/article".into(),
                title: title.into(),
                description: Some("Fetched description".into()),
                authors: vec![],
                site: Some("example.com".into()),
                year: Some(2025),
                tags: vec![],
                added: None,
            },
            html: String::new(),
        }
    }

    #[test]
    fn capture_saves_before_fetching() {
        let temp = tempdir().unwrap();
        let mut store = Store::open(&temp.path().join("lib.db")).unwrap();
        let AddResult::Created(r) = capture_url(&mut store, "https://example.com/article").unwrap()
        else {
            panic!("expected a new bookmark");
        };
        assert_eq!(r.bookmark.title, "https://example.com/article");
        assert_eq!(store.count().unwrap(), 1);
    }

    #[test]
    fn enrichment_fills_missing_fields() {
        let temp = tempdir().unwrap();
        let mut store = Store::open(&temp.path().join("lib.db")).unwrap();
        let AddResult::Created(r) = capture_url(&mut store, "https://example.com/article").unwrap()
        else {
            panic!();
        };
        let saved = apply_fetched(&mut store, &r, fetched("Real title")).unwrap();
        assert_eq!(saved.bookmark.title, "Real title");
        assert_eq!(saved.bookmark.year, Some(2025));
    }

    #[test]
    fn enrichment_never_overwrites_a_concurrent_edit() {
        let temp = tempdir().unwrap();
        let mut store = Store::open(&temp.path().join("lib.db")).unwrap();
        let AddResult::Created(r) = capture_url(&mut store, "https://example.com/article").unwrap()
        else {
            panic!();
        };
        // Someone edits the bookmark while the fetch is in flight.
        let mut edited = r.bookmark.clone();
        edited.title = "Hand-written title".into();
        store.update(r.id, r.version, &edited).unwrap();

        let err = apply_fetched(&mut store, &r, fetched("Fetched title")).unwrap_err();
        assert!(db::is_stale_write(&err));
        assert_eq!(
            store.get(r.id).unwrap().unwrap().bookmark.title,
            "Hand-written title"
        );
    }

    #[test]
    fn canonical_duplicate_returns_existing() {
        let temp = tempdir().unwrap();
        let mut store = Store::open(&temp.path().join("lib.db")).unwrap();
        capture_url(&mut store, "https://www.example.com/article/").unwrap();
        assert!(matches!(
            capture_url(&mut store, "http://example.com/article?utm_source=x").unwrap(),
            AddResult::Existing(_)
        ));
    }
}
