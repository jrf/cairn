//! Output for scripts and AI agents. With `--json`, every command prints one
//! JSON object on stdout, the same shape as grimoire's:
//!
//! ```json
//! { "ok": true,  "data": …,    "warnings": [], "errors": [] }
//! { "ok": false, "data": null, "warnings": [], "errors": ["…"] }
//! ```
//!
//! Progress and notes for people go to stderr, so stdout is only the result.

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::db::{self, Record, Store};
use crate::model::Bookmark;
use crate::urls;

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

/// Changes asked for by `cairn update`. Unset fields stay as they are.
#[derive(Debug, Default)]
pub struct Edits {
    pub url: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub clear_description: bool,
    pub authors: Vec<String>,
    pub clear_authors: bool,
    pub site: Option<String>,
    pub clear_site: bool,
    pub year: Option<u16>,
    pub clear_year: bool,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
}

impl Edits {
    fn is_empty(&self) -> bool {
        self.url.is_none()
            && self.title.is_none()
            && self.description.is_none()
            && !self.clear_description
            && self.authors.is_empty()
            && !self.clear_authors
            && self.site.is_none()
            && !self.clear_site
            && self.year.is_none()
            && !self.clear_year
            && self.add_tags.is_empty()
            && self.remove_tags.is_empty()
    }

    /// `bookmark` with these edits made, plus warnings for edits that had
    /// nothing to do (removing a tag the bookmark doesn't have). Tags are
    /// removed before they are added, and new ones go at the end.
    pub fn apply(&self, bookmark: &Bookmark) -> Result<(Bookmark, Vec<String>)> {
        if self.is_empty() {
            bail!("No changes requested (see `cairn update --help`)");
        }
        let mut warnings = Vec::new();
        let mut updated = bookmark.clone();
        if let Some(url) = &self.url {
            updated.url = urls::normalize(url)?;
        }
        if let Some(title) = &self.title {
            updated.title = collapse(title);
            if updated.title.is_empty() {
                bail!("The title can't be empty");
            }
        }
        set_or_clear(
            &mut updated.description,
            &self.description,
            self.clear_description,
        );
        set_or_clear(&mut updated.site, &self.site, self.clear_site);
        if !self.authors.is_empty() {
            updated.authors = self.authors.iter().map(|a| collapse(a)).collect();
            updated.authors.retain(|a| !a.is_empty());
        } else if self.clear_authors {
            updated.authors.clear();
        }
        if self.year.is_some() {
            updated.year = self.year;
        } else if self.clear_year {
            updated.year = None;
        }
        for raw in &self.remove_tags {
            let tag = tag(raw)?;
            let before = updated.tags.len();
            updated.tags.retain(|t| *t != tag);
            if updated.tags.len() == before {
                warnings.push(format!("Not tagged {tag}, so nothing to remove"));
            }
        }
        for raw in &self.add_tags {
            let tag = tag(raw)?;
            if !updated.tags.contains(&tag) {
                updated.tags.push(tag);
            }
        }
        Ok((updated, warnings))
    }
}

fn set_or_clear(field: &mut Option<String>, value: &Option<String>, clear: bool) {
    if let Some(value) = value {
        let value = collapse(value);
        *field = (!value.is_empty()).then_some(value);
    } else if clear {
        *field = None;
    }
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tag(raw: &str) -> Result<String> {
    db::normalize_tag(raw).with_context(|| format!("Not a tag: {raw:?}"))
}

/// One field `cairn update` changed (or would change, with `--dry-run`).
#[derive(Debug, Serialize, PartialEq)]
pub struct FieldChange {
    pub field: String,
    pub before: serde_json::Value,
    pub after: serde_json::Value,
}

/// The fields of `Bookmark` in the order people expect to read them.
const FIELDS: [&str; 8] = [
    "title",
    "url",
    "description",
    "authors",
    "site",
    "year",
    "tags",
    "added",
];

/// The fields that differ between `before` and `after`.
pub fn changes(before: &Bookmark, after: &Bookmark) -> Result<Vec<FieldChange>> {
    let before = serde_json::to_value(before)?;
    let after = serde_json::to_value(after)?;
    Ok(FIELDS
        .iter()
        .filter(|field| before[**field] != after[**field])
        .map(|field| FieldChange {
            field: field.to_string(),
            before: before[*field].clone(),
            after: after[*field].clone(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bookmark() -> Bookmark {
        Bookmark {
            url: "https://example.com/a".into(),
            title: "A page".into(),
            description: Some("About a.".into()),
            authors: vec!["Ann".into()],
            site: Some("example.com".into()),
            year: Some(2020),
            tags: vec!["one".into(), "two".into()],
            added: Some("2026-01-01".into()),
        }
    }

    #[test]
    fn changes_cover_every_bookmark_field() {
        let value = serde_json::to_value(bookmark()).unwrap();
        let mut fields: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        let mut known = FIELDS.to_vec();
        fields.sort();
        known.sort();
        assert_eq!(
            fields, known,
            "a new Bookmark field must be added to FIELDS"
        );
    }

    #[test]
    fn edits_set_clear_and_retag() {
        let edits = Edits {
            title: Some("  A   better\ttitle ".into()),
            clear_description: true,
            year: Some(2024),
            remove_tags: vec!["ONE".into(), "absent".into()],
            add_tags: vec!["Two".into(), "Rust Libs".into()],
            ..Edits::default()
        };
        let (after, warnings) = edits.apply(&bookmark()).unwrap();
        assert_eq!(after.title, "A better title");
        assert_eq!(after.description, None);
        assert_eq!(after.year, Some(2024));
        assert_eq!(after.tags, ["two", "rust-libs"]);
        assert_eq!(after.authors, ["Ann"], "untouched");
        assert_eq!(warnings, ["Not tagged absent, so nothing to remove"]);

        let fields: Vec<String> = changes(&bookmark(), &after)
            .unwrap()
            .into_iter()
            .map(|c| c.field)
            .collect();
        assert_eq!(fields, ["title", "description", "year", "tags"]);
    }

    #[test]
    fn bad_edits_are_refused() {
        let refused = |edits: Edits| edits.apply(&bookmark()).unwrap_err().to_string();
        assert!(refused(Edits::default()).contains("No changes requested"));
        assert!(
            refused(Edits {
                title: Some("  ".into()),
                ..Edits::default()
            })
            .contains("empty")
        );
        assert!(
            refused(Edits {
                url: Some("ftp://x.example/".into()),
                ..Edits::default()
            })
            .contains("http")
        );
        assert!(
            refused(Edits {
                add_tags: vec!["&".into()],
                ..Edits::default()
            })
            .contains("Not a tag")
        );
    }

    #[test]
    fn an_edit_matching_the_bookmark_changes_nothing() {
        let edits = Edits {
            title: Some("A page".into()),
            add_tags: vec!["one".into()],
            ..Edits::default()
        };
        let (after, _) = edits.apply(&bookmark()).unwrap();
        assert!(changes(&bookmark(), &after).unwrap().is_empty());
    }
}
