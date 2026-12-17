//! Search ranking shared by the TUI, the browser extension and `cairn
//! search`: full-text matches (best first) followed by fuzzy matches over
//! site, title and URL.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::db::{self, Record, Store};
use crate::model::Bookmark;

/// Live bookmarks matching `query`, best first, ranked as the TUI ranks
/// them. Words starting with `#` narrow to bookmarks with that tag (all of
/// them, if several). A query with no other words lists the matching
/// bookmarks newest first.
pub fn find(store: &Store, query: &str) -> Result<Vec<Record>> {
    let mut records = store.list()?; // newest first
    let mut tags = Vec::new();
    let mut words = Vec::new();
    for word in query.split_whitespace() {
        match word.strip_prefix('#') {
            Some(tag) => tags.extend(db::normalize_tag(tag)),
            None => words.push(word),
        }
    }
    let text = words.join(" ");
    let candidates = (0..records.len()).filter(|&i| {
        tags.iter()
            .all(|tag| records[i].bookmark.tags.iter().any(|t| t == tag))
    });
    let ordered: Vec<usize> = if text.is_empty() {
        candidates.collect()
    } else {
        let ids: Vec<i64> = records.iter().map(|r| r.id).collect();
        let displays: Vec<String> = records.iter().map(|r| display_text(&r.bookmark)).collect();
        let fts = store.search(&text)?;
        rank(&text, candidates, &ids, &displays, &fts)
    };
    // Take the records out in ranked order without cloning them.
    let mut slots: Vec<Option<Record>> = records.drain(..).map(Some).collect();
    Ok(ordered
        .into_iter()
        .filter_map(|i| slots[i].take())
        .collect())
}

/// The text fuzzy matching runs over: site, title and URL.
pub fn display_text(b: &Bookmark) -> String {
    let site = b.site.as_deref().unwrap_or("");
    let parts: Vec<&str> = [site, b.title.as_str(), b.url.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    parts.join("  ")
}

/// Order `candidates` (indices into `ids`/`displays`) for `query`.
///
/// `fts_ids` are full-text hits, best first. They come first, then fuzzy
/// matches by score. Candidates matching neither are dropped.
pub fn rank(
    query: &str,
    candidates: impl IntoIterator<Item = usize>,
    ids: &[i64],
    displays: &[String],
    fts_ids: &[i64],
) -> Vec<usize> {
    let candidates: Vec<usize> = candidates.into_iter().collect();
    let allowed: HashSet<usize> = candidates.iter().copied().collect();
    let by_id: HashMap<i64, usize> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();

    for id in fts_ids {
        if let Some(&idx) = by_id.get(id)
            && allowed.contains(&idx)
            && seen.insert(idx)
        {
            ordered.push(idx);
        }
    }

    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut matcher = Matcher::new(Config::DEFAULT);
    let mut buf = Vec::new();
    let mut scored: Vec<(usize, u32)> = candidates
        .into_iter()
        .filter_map(|i| {
            let haystack = Utf32Str::new(&displays[i], &mut buf);
            pattern.score(haystack, &mut matcher).map(|s| (i, s))
        })
        .collect();
    scored.sort_by_key(|&(_, s)| std::cmp::Reverse(s));
    for (idx, _) in scored {
        if seen.insert(idx) {
            ordered.push(idx);
        }
    }
    ordered
}
