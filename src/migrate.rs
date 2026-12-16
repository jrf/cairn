//! Migration from legacy folder libraries (`{slug}/info.toml` + `article.txt`).

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::db::{NewBookmark, Store};
use crate::metadata;

#[derive(Debug, Default)]
pub struct MigrateReport {
    pub live: usize,
    pub trashed: usize,
    pub articles: usize,
    pub duplicates: Vec<String>,
    /// Folders whose `info.toml` could not be read, with the reason.
    pub unreadable: Vec<(PathBuf, String)>,
    /// Bookmarks that listed extra files, which the database does not store.
    pub dropped_files: Vec<(String, Vec<String>)>,
}

/// Bookmark folders directly inside `dir` (those with an `info.toml`).
pub fn bookmark_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    if !dir.is_dir() {
        return Ok(dirs);
    }
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() && path.join("info.toml").is_file() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

/// True if `path` looks like a legacy folder library.
pub fn is_folder_library(path: &Path) -> bool {
    path.is_dir()
        && (path.join(".cairn.db").exists()
            || bookmark_dirs(path).map(|d| !d.is_empty()).unwrap_or(false))
}

/// Copy a folder library into `store` in a single transaction.
///
/// The source folders are only read, never modified.
pub fn migrate(source: &Path, store: &mut Store, merge: bool) -> Result<MigrateReport> {
    if !source.is_dir() {
        bail!("{} is not a directory", source.display());
    }
    if !merge && store.count()? + store.list_trash()?.len() > 0 {
        bail!(
            "{} already contains bookmarks; pass --merge to add to it",
            store.path().display()
        );
    }

    let mut report = MigrateReport::default();
    let mut items = Vec::new();

    let trash_dir = source.join(".trash");
    let sources = bookmark_dirs(source)?
        .into_iter()
        .map(|d| (d, false))
        .chain(bookmark_dirs(&trash_dir)?.into_iter().map(|d| (d, true)));

    for (dir, trashed) in sources {
        let (bookmark, files) = match metadata::read_legacy_info(&dir) {
            Ok(v) => v,
            Err(e) => {
                report.unreadable.push((dir, format!("{:#}", e)));
                continue;
            }
        };
        let slug = dir.file_name().map(|n| n.to_string_lossy().to_string());
        if !files.is_empty() {
            report
                .dropped_files
                .push((slug.clone().unwrap_or_default(), files));
        }
        let article = std::fs::read_to_string(dir.join("article.txt"))
            .ok()
            .filter(|t| !t.trim().is_empty());
        if article.is_some() {
            report.articles += 1;
        }
        let deleted_at = trashed.then(|| {
            std::fs::metadata(&dir)
                .and_then(|m| m.modified())
                .map(|t| chrono::DateTime::<chrono::Local>::from(t).to_rfc3339())
                .unwrap_or_else(|_| chrono::Local::now().to_rfc3339())
        });
        if trashed {
            report.trashed += 1;
        }
        items.push(NewBookmark {
            bookmark,
            article,
            slug,
            deleted_at,
        });
    }

    let bulk = store.add_many(items)?;
    report.duplicates = bulk.duplicates;
    report.live = bulk.created.len() - report.trashed.min(bulk.created.len());
    Ok(report)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn write(dir: &Path, slug: &str, url: &str, tags: &str, article: Option<&str>) {
        let d = dir.join(slug);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("info.toml"),
            format!(
                "url = \"{}\"\ntitle = \"{}\"\ntags = {}\nadded = \"2024-05-01\"\nfiles = []\n",
                url, slug, tags
            ),
        )
        .unwrap();
        if let Some(a) = article {
            std::fs::write(d.join("article.txt"), a).unwrap();
        }
    }

    #[test]
    fn migrates_live_trash_articles_and_keeps_slugs() {
        let temp = tempdir().unwrap();
        let lib = temp.path().join("Bookmarks");
        write(
            &lib,
            "example-one",
            "https://example.com/1",
            "[\"a\", \"b\"]",
            Some("Body text"),
        );
        write(&lib, "example-two", "https://example.com/2", "[]", None);
        write(
            &lib,
            "example-dup",
            "https://www.example.com/2/",
            "[]",
            None,
        );
        write(
            &lib.join(".trash"),
            "example-old",
            "https://example.com/old",
            "[]",
            None,
        );
        std::fs::create_dir_all(lib.join("broken")).unwrap();
        std::fs::write(lib.join("broken/info.toml"), "not = [valid").unwrap();

        let mut store = Store::open(&temp.path().join("lib.db")).unwrap();
        let report = migrate(&lib, &mut store, false).unwrap();

        assert_eq!(report.live, 2);
        assert_eq!(report.trashed, 1);
        assert_eq!(report.articles, 1);
        assert_eq!(report.duplicates.len(), 1);
        assert_eq!(report.unreadable.len(), 1);

        let one = store.get_by_slug("example-one").unwrap().unwrap();
        assert_eq!(one.bookmark.tags, vec!["a", "b"]);
        assert_eq!(one.bookmark.added.as_deref(), Some("2024-05-01"));
        assert_eq!(store.article(one.id).unwrap().as_deref(), Some("Body text"));
        assert_eq!(store.list_trash().unwrap()[0].slug, "example-old");

        // Source folders untouched.
        assert!(lib.join("example-one/info.toml").is_file());
        // Refuses to migrate twice without --merge.
        assert!(migrate(&lib, &mut store, false).is_err());
    }
}
