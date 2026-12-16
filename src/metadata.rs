//! TOML (de)serialization of a single bookmark.
//!
//! The database is the source of truth; TOML is only used as a human-editable
//! view (the TUI `e` editor) and to read legacy folder libraries (`migrate`).

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

use crate::model::Bookmark;

pub fn to_toml(bookmark: &Bookmark) -> Result<String> {
    Ok(toml::to_string_pretty(bookmark)?)
}

pub fn from_toml(contents: &str) -> Result<Bookmark> {
    Ok(toml::from_str(contents)?)
}

/// A bookmark from a legacy `info.toml`, which may carry fields the database
/// no longer stores.
#[derive(Deserialize)]
struct LegacyInfo {
    #[serde(flatten)]
    bookmark: Bookmark,
    #[serde(default)]
    files: Vec<String>,
}

/// Read a legacy `{dir}/info.toml`. Returns the bookmark and its `files` list.
pub fn read_legacy_info(dir: &Path) -> Result<(Bookmark, Vec<String>)> {
    let path = dir.join("info.toml");
    let contents = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let info: LegacyInfo =
        toml::from_str(&contents).with_context(|| format!("Invalid {}", path.display()))?;
    Ok((info.bookmark, info.files))
}

pub fn today() -> String {
    crate::db::today()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_info_with_files_parses() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("info.toml"),
            "url = \"https://example.com\"\ntitle = \"T\"\ntags = [\"a\"]\nfiles = [\"x.pdf\"]\n",
        )
        .unwrap();
        let (b, files) = read_legacy_info(temp.path()).unwrap();
        assert_eq!(b.title, "T");
        assert_eq!(b.tags, vec!["a"]);
        assert_eq!(files, vec!["x.pdf"]);
    }

    #[test]
    fn toml_round_trip() {
        let b = Bookmark {
            url: "https://example.com".into(),
            title: "T".into(),
            description: None,
            authors: vec![],
            site: None,
            year: Some(2020),
            tags: vec!["x".into()],
            added: Some("2026-01-01".into()),
        };
        assert_eq!(from_toml(&to_toml(&b).unwrap()).unwrap(), b);
    }
}
