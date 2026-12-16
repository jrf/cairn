//! Import bookmarks from browser exports and URL lists.
//!
//! Supported inputs:
//! - Netscape bookmark HTML, the format produced by "Export bookmarks" in
//!   Chrome, Firefox, Safari, and Edge, as well as Pinboard, Raindrop, etc.
//!   Folder names become tags; `ADD_DATE`, `TAGS`, and `<DD>` descriptions are
//!   preserved.
//! - Plain text with one URL per line (blank lines and `#` comments ignored).

use std::collections::HashSet;

use anyhow::Result;
use scraper::{ElementRef, Html, Selector};

use crate::db::{NewBookmark, Record, Store, normalize_tag};
use crate::{capture, urls};

/// A bookmark parsed from an import source, before it is written to disk.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportEntry {
    pub url: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub added: Option<String>,
}

#[derive(Default)]
pub struct ImportOptions {
    /// Extra tags applied to every imported bookmark.
    pub extra_tags: Vec<String>,
    /// Report what would happen without writing anything.
    pub dry_run: bool,
}

#[derive(Default)]
pub struct ImportReport {
    /// Newly created bookmarks (in dry-run: what would be created, id 0).
    pub created: Vec<Record>,
    /// URLs already in the library or repeated within the import source.
    pub duplicates: Vec<String>,
    /// Entries that were not valid HTTP(S) URLs, with the reason.
    pub invalid: Vec<(String, String)>,
}

/// Parse an import source, auto-detecting HTML versus a plain URL list.
pub fn parse(contents: &str) -> Vec<ImportEntry> {
    if looks_like_html(contents) {
        parse_netscape_html(contents)
    } else {
        parse_url_list(contents)
    }
}

fn looks_like_html(contents: &str) -> bool {
    let head: String = contents
        .chars()
        .take(4096)
        .collect::<String>()
        .to_lowercase();
    head.contains("<!doctype netscape-bookmark-file")
        || head.contains("<dl")
        || head.contains("<a ")
        || head.contains("<html")
}

fn parse_url_list(contents: &str) -> Vec<ImportEntry> {
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| ImportEntry {
            url: line.to_string(),
            title: None,
            description: None,
            tags: vec![],
            added: None,
        })
        .collect()
}

fn parse_netscape_html(contents: &str) -> Vec<ImportEntry> {
    let doc = Html::parse_document(contents);
    let Ok(links) = Selector::parse("a[href]") else {
        return Vec::new();
    };

    doc.select(&links)
        .filter_map(|link| {
            let url = link.value().attr("href")?.trim().to_string();
            if url.is_empty() {
                return None;
            }

            let mut tags = folder_tags(link);
            if let Some(explicit) = link.value().attr("tags") {
                tags.extend(explicit.split(',').filter_map(normalize_tag));
            }
            dedup_in_place(&mut tags);

            Some(ImportEntry {
                url,
                title: non_empty(link.text().collect::<String>()),
                description: description_for(link),
                tags,
                added: link.value().attr("add_date").and_then(timestamp_to_date),
            })
        })
        .collect()
}

/// Folder names enclosing a link, outermost first, as tags.
///
/// In the Netscape format each folder is an `<H3>` immediately followed by the
/// `<DL>` holding its children, so every ancestor `<DL>` whose preceding
/// element is an `<H3>` names a folder.
fn folder_tags(link: ElementRef) -> Vec<String> {
    let mut tags: Vec<String> = link
        .ancestors()
        .filter_map(ElementRef::wrap)
        .filter(|el| el.value().name() == "dl")
        .filter_map(|dl| {
            let heading = dl.prev_siblings().find_map(ElementRef::wrap)?;
            if heading.value().name() != "h3" || is_browser_root_folder(heading) {
                return None;
            }
            normalize_tag(&heading.text().collect::<String>())
        })
        .collect();
    tags.reverse();
    tags
}

/// Browser-provided container folders carry no meaning as tags.
fn is_browser_root_folder(heading: ElementRef) -> bool {
    let attrs = heading.value();
    if attrs.attr("personal_toolbar_folder").is_some()
        || attrs.attr("unfiled_bookmarks_folder").is_some()
    {
        return true;
    }
    let name = heading.text().collect::<String>().trim().to_lowercase();
    matches!(
        name.as_str(),
        "bookmarks bar"
            | "bookmarks toolbar"
            | "bookmarks menu"
            | "other bookmarks"
            | "mobile bookmarks"
            | "favorites bar"
            | "favourites bar"
            | "favorites"
            | "favourites"
    )
}

/// A `<DD>` directly after a link's `<DT>` holds its description.
fn description_for(link: ElementRef) -> Option<String> {
    let dt = link.parent().and_then(ElementRef::wrap)?;
    if dt.value().name() != "dt" {
        return None;
    }
    let next = dt.next_siblings().find_map(ElementRef::wrap)?;
    if next.value().name() != "dd" {
        return None;
    }
    non_empty(next.text().collect::<String>())
}

fn non_empty(text: String) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() { None } else { Some(text) }
}

fn dedup_in_place(tags: &mut Vec<String>) {
    let mut seen = HashSet::new();
    tags.retain(|tag| seen.insert(tag.clone()));
}

/// Convert an export timestamp to `YYYY-MM-DD` in local time.
///
/// Browsers write seconds, but some tools write milliseconds or microseconds.
fn timestamp_to_date(raw: &str) -> Option<String> {
    let mut value: i64 = raw.trim().parse().ok()?;
    if value <= 0 {
        return None;
    }
    while value > 100_000_000_000 {
        value /= 1000;
    }
    let date = chrono::DateTime::from_timestamp(value, 0)?.with_timezone(&chrono::Local);
    Some(date.format("%Y-%m-%d").to_string())
}

/// Write import entries into the library in one transaction, skipping
/// duplicates (against the library and within the source) and invalid URLs.
pub fn import_entries(
    store: &mut Store,
    entries: Vec<ImportEntry>,
    options: &ImportOptions,
) -> Result<ImportReport> {
    let extra_tags: Vec<String> = options
        .extra_tags
        .iter()
        .filter_map(|t| normalize_tag(t))
        .collect();

    let mut report = ImportReport::default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut items = Vec::new();
    for entry in entries {
        let normalized = match urls::normalize(&entry.url) {
            Ok(url) => url,
            Err(error) => {
                report.invalid.push((entry.url, error.to_string()));
                continue;
            }
        };
        let Some(key) = urls::canonical_key(&normalized) else {
            report
                .invalid
                .push((entry.url, "URL has no canonical form".to_string()));
            continue;
        };
        if !seen.insert(key) || store.find_by_url(&normalized)?.is_some() {
            report.duplicates.push(normalized);
            continue;
        }

        let mut bookmark = capture::placeholder(&normalized)?;
        if let Some(title) = entry.title {
            bookmark.title = title;
        }
        bookmark.description = entry.description;
        if entry.added.is_some() {
            bookmark.added = entry.added;
        }
        let mut tags = entry.tags;
        tags.extend(extra_tags.iter().cloned());
        dedup_in_place(&mut tags);
        bookmark.tags = tags;

        items.push(NewBookmark::new(bookmark));
    }

    if options.dry_run {
        report.created = items
            .into_iter()
            .map(|item| Record {
                id: 0,
                slug: crate::db::make_slug(&item.bookmark),
                version: 0,
                bookmark: item.bookmark,
            })
            .collect();
        return Ok(report);
    }

    // A concurrent writer may have added some of these since the checks
    // above; add_many re-checks under the write lock.
    let bulk = store.add_many(items)?;
    report.duplicates.extend(bulk.duplicates);
    report.created = bulk.created;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    const CHROME_EXPORT: &str = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<META HTTP-EQUIV="Content-Type" CONTENT="text/html; charset=UTF-8">
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks</H1>
<DL><p>
    <DT><H3 ADD_DATE="1700000000" PERSONAL_TOOLBAR_FOLDER="true">Bookmarks bar</H3>
    <DL><p>
        <DT><A HREF="https://www.rust-lang.org/" ADD_DATE="1700000000">Rust Programming Language</A>
        <DT><H3>Dev Tools</H3>
        <DL><p>
            <DT><A HREF="https://github.com/ratatui/ratatui?utm_source=x" ADD_DATE="1650000000000000" TAGS="tui,Rust Libs">ratatui</A>
            <DD>Terminal UI library
            <DT><A HREF="javascript:alert(1)">bookmarklet</A>
        </DL><p>
        <DT><A HREF="https://example.com/after-folder">After folder</A>
    </DL><p>
    <DT><H3>Reading List</H3>
    <DL><p>
        <DT><A HREF="https://news.ycombinator.com/">Hacker News</A>
        <DT><A HREF="https://rust-lang.org">Rust again</A>
    </DL><p>
</DL><p>
"#;

    fn entry<'a>(entries: &'a [ImportEntry], url: &str) -> &'a ImportEntry {
        entries.iter().find(|e| e.url == url).unwrap()
    }

    #[test]
    fn parses_netscape_folders_tags_and_descriptions() {
        let entries = parse(CHROME_EXPORT);
        assert_eq!(entries.len(), 6);

        let rust = entry(&entries, "https://www.rust-lang.org/");
        assert_eq!(rust.title.as_deref(), Some("Rust Programming Language"));
        assert!(rust.tags.is_empty(), "toolbar folder is not a tag");
        assert!(rust.added.is_some());

        let ratatui = entry(&entries, "https://github.com/ratatui/ratatui?utm_source=x");
        assert_eq!(ratatui.tags, vec!["dev-tools", "tui", "rust-libs"]);
        assert_eq!(ratatui.description.as_deref(), Some("Terminal UI library"));
        assert!(ratatui.added.as_deref().unwrap().starts_with("2022-04"));

        let after = entry(&entries, "https://example.com/after-folder");
        assert!(after.tags.is_empty(), "folder scope ends at its </DL>");
        assert_eq!(after.description, None);

        let hn = entry(&entries, "https://news.ycombinator.com/");
        assert_eq!(hn.tags, vec!["reading-list"]);
    }

    #[test]
    fn parses_plain_url_list() {
        let entries = parse("# my links\nhttps://a.example/\n\n  https://b.example/x  \n");
        let urls: Vec<_> = entries.iter().map(|e| e.url.as_str()).collect();
        assert_eq!(urls, vec!["https://a.example/", "https://b.example/x"]);
    }

    fn store() -> (tempfile::TempDir, Store) {
        let temp = tempdir().unwrap();
        let store = Store::open(&temp.path().join("lib.db")).unwrap();
        (temp, store)
    }

    #[test]
    fn import_skips_duplicates_and_invalid_urls() {
        let (_t, mut s) = store();
        capture::capture_url(&mut s, "https://news.ycombinator.com").unwrap();

        let options = ImportOptions {
            extra_tags: vec!["Imported".to_string()],
            dry_run: false,
        };
        let report = import_entries(&mut s, parse(CHROME_EXPORT), &options).unwrap();

        assert_eq!(report.created.len(), 3);
        assert_eq!(
            report.duplicates.len(),
            2,
            "existing HN + repeated rust-lang"
        );
        assert_eq!(report.invalid.len(), 1, "javascript: bookmarklet");
        assert_eq!(s.count().unwrap(), 4);

        let ratatui = report
            .created
            .iter()
            .find(|r| r.bookmark.title == "ratatui")
            .unwrap();
        assert_eq!(
            ratatui.bookmark.tags,
            vec!["dev-tools", "tui", "rust-libs", "imported"]
        );
        assert_eq!(ratatui.bookmark.site.as_deref(), Some("github.com"));

        // Re-running the same import creates nothing new.
        let again = import_entries(&mut s, parse(CHROME_EXPORT), &options).unwrap();
        assert!(again.created.is_empty());
    }

    #[test]
    fn folder_names_with_ampersands_become_clean_tags() {
        let (_t, mut s) = store();
        let html = r#"<DL><p><DT><H3>ML &amp; Vision</H3><DL><p>
            <DT><A HREF="https://example.com/x">X</A></DL><p></DL>"#;
        let report = import_entries(&mut s, parse(html), &ImportOptions::default()).unwrap();
        assert_eq!(report.created[0].bookmark.tags, vec!["ml-vision"]);
    }

    #[test]
    fn dry_run_writes_nothing() {
        let (_t, mut s) = store();
        let options = ImportOptions {
            extra_tags: vec![],
            dry_run: true,
        };
        let report = import_entries(&mut s, parse(CHROME_EXPORT), &options).unwrap();
        assert_eq!(report.created.len(), 4);
        assert_eq!(s.count().unwrap(), 0);
    }
}
