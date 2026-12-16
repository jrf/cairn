//! The native-messaging host behind the browser extension in `extension/`.
//! Connecting browsers to it (host manifests, the unpacked extension, the
//! Firefox manifest) is done by `scripts/browser-extension.sh`, not here.
//!
//! The browser starts `cairn` for each message the extension sends, passing
//! the extension's identity as arguments, and speaks a tiny protocol on
//! stdio: every message is a 4-byte native-endian length followed by that
//! many bytes of UTF-8 JSON. cairn answers each request with one reply and
//! exits when the browser closes stdin. Nothing listens in the background.
//!
//! The extension reads the page in the browser, where the user is already
//! logged in, and sends the title and description with the URL. So saving
//! works on intranet and SSO pages that `cairn add` cannot fetch.

use std::io::{Read, Write};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::capture;
use crate::config::{self, Library};
use crate::db::{self, AddResult, NewBookmark, Record, Store};
use crate::fetch;
use crate::model::Bookmark;
use crate::urls;

/// The extension's ID in Firefox, which passes it when it starts cairn.
/// Set in the Firefox manifest by `scripts/browser-extension.sh`, whose
/// `check` confirms the two agree.
const FIREFOX_EXTENSION_ID: &str = "cairn-bookmarks@local";

/// Chrome refuses replies over 1 MB; stay well under it.
const MAX_REPLY_BYTES: usize = 1024 * 1024;
/// Requests come from our own extension, but bound them anyway.
const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
/// Page text kept for the reader view and search.
const MAX_ARTICLE_CHARS: usize = 200_000;

/// When a browser starts us as a native-messaging host it adds arguments
/// after the wrapper's `--library` flag: Chrome the calling extension's
/// origin (`chrome-extension://<id>/`), Firefox the path of our host
/// manifest followed by the extension's ID. Returns the other arguments, for
/// parsing the usual options, or `None` for an ordinary command line.
pub fn host_invocation_args(args: &[String]) -> Option<Vec<String>> {
    let rest = args.get(1..).unwrap_or_default();
    if let Some(at) = rest
        .iter()
        .position(|arg| arg.starts_with("chrome-extension://"))
    {
        let mut out = args[..at + 1].to_vec();
        out.extend_from_slice(&rest[at + 1..]);
        return Some(out);
    }
    let at = rest.iter().position(|arg| arg == FIREFOX_EXTENSION_ID)?;
    // The manifest path comes just before the ID.
    let start = match at.checked_sub(1) {
        Some(before) if rest[before].ends_with(".json") => before,
        _ => at,
    };
    let mut out = args[..start + 1].to_vec();
    out.extend_from_slice(&rest[at + 1..]);
    Some(out)
}

// --- Protocol -----------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Request {
    /// Is this URL saved? Used for the toolbar badge, and by the popup,
    /// which also asks for the library's tags to suggest.
    Lookup {
        url: String,
        #[serde(default)]
        include_tags: bool,
    },
    /// Save the page (or return the existing bookmark), with the title and
    /// tags chosen in the popup.
    Save(PageInfo),
    /// Change title and/or tags from the popup.
    Update {
        id: i64,
        version: i64,
        title: Option<String>,
        tags: Option<Vec<String>>,
    },
    /// Move to the trash (the popup's "Move to trash").
    Remove { id: i64 },
    /// Search the library: the popup's search box and the address bar.
    Search {
        query: String,
        #[serde(default = "default_search_limit")]
        limit: usize,
    },
}

fn default_search_limit() -> usize {
    20
}

/// Never send more than this many results, whatever the extension asks.
const MAX_SEARCH_RESULTS: usize = 200;

/// A search result: enough to show and open it.
#[derive(Debug, Serialize, PartialEq)]
struct SearchHit {
    id: i64,
    url: String,
    title: String,
    site: Option<String>,
    tags: Vec<String>,
    added: Option<String>,
}

impl From<&Record> for SearchHit {
    fn from(r: &Record) -> Self {
        SearchHit {
            id: r.id,
            url: r.bookmark.url.clone(),
            title: r.bookmark.title.clone(),
            site: r.bookmark.site.clone(),
            tags: r.bookmark.tags.clone(),
            added: r.bookmark.added.clone(),
        }
    }
}

/// Bookmarks matching `query`, ranked exactly as the TUI ranks them.
/// Words starting with `#` narrow to bookmarks with that tag. An empty
/// query lists the newest bookmarks.
fn search(store: &Store, query: &str, limit: usize) -> Result<(Vec<SearchHit>, usize)> {
    let limit = limit.clamp(1, MAX_SEARCH_RESULTS);
    let records = store.list()?; // newest first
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
        let displays: Vec<String> = records
            .iter()
            .map(|r| crate::search::display_text(&r.bookmark))
            .collect();
        let fts = store.search(&text)?;
        crate::search::rank(&text, candidates, &ids, &displays, &fts)
    };
    let total = ordered.len();
    let hits = ordered
        .into_iter()
        .take(limit)
        .map(|i| SearchHit::from(&records[i]))
        .collect();
    Ok((hits, total))
}

/// What the extension read from the page. Everything but `url` is optional.
#[derive(Debug, Default, Deserialize)]
struct PageInfo {
    url: String,
    title: Option<String>,
    description: Option<String>,
    site: Option<String>,
    #[serde(default)]
    authors: Vec<String>,
    published: Option<String>,
    text: Option<String>,
    /// Chosen in the popup before saving. Ignored if the page was saved
    /// already (the popup then edits it with `update`).
    #[serde(default)]
    tags: Vec<String>,
}

/// A bookmark as the extension sees it.
#[derive(Debug, Serialize, PartialEq)]
struct BookmarkView {
    id: i64,
    version: i64,
    slug: String,
    url: String,
    title: String,
    tags: Vec<String>,
    added: Option<String>,
}

impl From<&Record> for BookmarkView {
    fn from(r: &Record) -> Self {
        BookmarkView {
            id: r.id,
            version: r.version,
            slug: r.slug.clone(),
            url: r.bookmark.url.clone(),
            title: r.bookmark.title.clone(),
            tags: r.bookmark.tags.clone(),
            added: r.bookmark.added.clone(),
        }
    }
}

/// Answer one request. Errors become `{"ok": false, "error": "..."}`.
fn handle(store: &mut Store, request: Request) -> Result<Value> {
    match request {
        Request::Lookup { url, include_tags } => {
            let found = urls::normalize(&url)
                .ok()
                .map(|u| store.find_by_url(&u))
                .transpose()?
                .flatten();
            let mut reply =
                json!({ "ok": true, "bookmark": found.as_ref().map(BookmarkView::from) });
            if include_tags {
                reply["tags"] = json!(tag_list(store)?);
            }
            Ok(reply)
        }
        Request::Save(page) => {
            let (record, created) = save_page(store, page)?;
            Ok(json!({
                "ok": true,
                "created": created,
                "bookmark": BookmarkView::from(&record),
                "tags": tag_list(store)?,
            }))
        }
        Request::Update {
            id,
            version,
            title,
            tags,
        } => {
            let current = store
                .get(id)?
                .filter(|r| r.version == version)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "This bookmark was changed elsewhere (for example in the cairn TUI). Reopen the popup and try again."
                    )
                })?;
            let mut bookmark = current.bookmark.clone();
            if let Some(title) = title.map(|t| collapse(&t)).filter(|t| !t.is_empty()) {
                bookmark.title = title;
            }
            if let Some(tags) = tags {
                bookmark.tags = tags;
            }
            let saved = store.update(id, version, &bookmark).map_err(|e| {
                if db::is_stale_write(&e) {
                    anyhow::anyhow!(
                        "This bookmark was changed elsewhere (for example in the cairn TUI). Reopen the popup and try again."
                    )
                } else {
                    e
                }
            })?;
            Ok(json!({ "ok": true, "bookmark": BookmarkView::from(&saved) }))
        }
        Request::Remove { id } => {
            store.trash(id)?;
            Ok(json!({ "ok": true }))
        }
        Request::Search { query, limit } => {
            let (results, total) = search(store, &query, limit)?;
            Ok(json!({ "ok": true, "results": results, "total": total }))
        }
    }
}

/// Save a page from the browser. The URL is saved first, exactly like
/// `cairn add`; the page's own metadata then fills in the empty fields, and
/// its text becomes the article for the reader view and search.
fn save_page(store: &mut Store, page: PageInfo) -> Result<(Record, bool)> {
    let url = urls::normalize(&page.url)?;
    match store.add(NewBookmark::new(capture::placeholder(&url)?))? {
        AddResult::Existing(record) => Ok((record, false)),
        AddResult::Created(record) => {
            let mut bookmark = record.bookmark.clone();
            capture::merge_missing(&mut bookmark, page_bookmark(&page, &url));
            bookmark.tags = page.tags.clone();
            let saved = store.update(record.id, record.version, &bookmark)?;
            if let Some(text) = page
                .text
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                let text: String = text.chars().take(MAX_ARTICLE_CHARS).collect();
                store.set_article(saved.id, Some(&text))?;
            }
            Ok((saved, true))
        }
    }
}

/// The page's metadata as a bookmark, for `merge_missing`.
fn page_bookmark(page: &PageInfo, url: &str) -> Bookmark {
    let clean = |s: &Option<String>| s.as_deref().map(collapse).filter(|s| !s.is_empty());
    Bookmark {
        url: url.to_string(),
        title: clean(&page.title).unwrap_or_default(),
        description: clean(&page.description),
        authors: page
            .authors
            .iter()
            .flat_map(|a| fetch::split_authors(a))
            .fold(Vec::new(), |mut acc, a| {
                if !acc.contains(&a) {
                    acc.push(a);
                }
                acc
            }),
        site: clean(&page.site),
        year: page.published.as_deref().and_then(fetch::extract_year),
        tags: vec![],
        added: None,
    }
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tag_list(store: &Store) -> Result<Vec<Value>> {
    Ok(store
        .tags()?
        .into_iter()
        .map(|t| json!({ "name": t.name, "count": t.count }))
        .collect())
}

fn read_message(input: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        // Chrome closed the pipe: the conversation is over.
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_ne_bytes(len) as usize;
    if len > MAX_REQUEST_BYTES {
        bail!("Message too large ({len} bytes)");
    }
    let mut body = vec![0u8; len];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

fn write_message(output: &mut impl Write, value: &Value) -> Result<()> {
    let mut body = serde_json::to_vec(value)?;
    if body.len() > MAX_REPLY_BYTES {
        body = serde_json::to_vec(&json!({ "ok": false, "error": "Reply too large" }))?;
    }
    output.write_all(&(body.len() as u32).to_ne_bytes())?;
    output.write_all(&body)?;
    output.flush()?;
    Ok(())
}

/// Serve requests until Chrome closes stdin. The database is opened lazily
/// so a broken library still produces a readable error in the popup.
fn serve(
    input: &mut impl Read,
    output: &mut impl Write,
    open: impl Fn() -> Result<Store>,
) -> Result<()> {
    let mut store: Option<Store> = None;
    while let Some(body) = read_message(input)? {
        let reply = match serde_json::from_slice::<Request>(&body) {
            Err(e) => json!({ "ok": false, "error": format!("Bad request: {e}") }),
            Ok(request) => {
                let result = match &mut store {
                    Some(store) => handle(store, request),
                    None => open().and_then(|mut s| {
                        let reply = handle(&mut s, request);
                        store = Some(s);
                        reply
                    }),
                };
                result.unwrap_or_else(|e| json!({ "ok": false, "error": format!("{e:#}") }))
            }
        };
        write_message(output, &reply)?;
    }
    Ok(())
}

/// Entry point when Chrome starts cairn. stdout belongs to the protocol,
/// so nothing else may print to it.
pub fn run_host(library: &Library) -> Result<()> {
    let path = library.path.clone();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    serve(&mut stdin.lock(), &mut stdout.lock(), || {
        Store::open_existing(&path).with_context(|| {
            format!(
                "Could not open the cairn library at {}",
                config::tilde_path(&path)
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::tempdir;

    fn frame(value: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(value).unwrap();
        let mut out = (body.len() as u32).to_ne_bytes().to_vec();
        out.extend(body);
        out
    }

    fn unframe(mut bytes: &[u8]) -> Vec<Value> {
        let mut out = Vec::new();
        while let Some(body) = read_message(&mut bytes).unwrap() {
            out.push(serde_json::from_slice(&body).unwrap());
        }
        out
    }

    /// Run a conversation against a fresh library and return the replies.
    fn converse(db: &Path, requests: &[Value]) -> Vec<Value> {
        let input: Vec<u8> = requests.iter().flat_map(frame).collect();
        let mut output = Vec::new();
        let path = db.to_path_buf();
        serve(&mut input.as_slice(), &mut output, || Store::open(&path)).unwrap();
        unframe(&output)
    }

    #[test]
    fn chrome_invocation_is_recognised() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let origin = "chrome-extension://apmffhelebkdeealnkhiaohpdmjkphlo/";
        // As the wrapper runs it: options first, then Chrome's argument.
        assert_eq!(
            host_invocation_args(&args(&["cairn", "--library", "/x.db", origin])),
            Some(args(&["cairn", "--library", "/x.db"]))
        );
        // Chrome on Windows adds a window handle after the origin.
        assert_eq!(
            host_invocation_args(&args(&["cairn", origin, "--parent-window=0"])),
            Some(args(&["cairn", "--parent-window=0"]))
        );
        assert_eq!(
            host_invocation_args(&args(&["cairn", "add", "https://x.y"])),
            None
        );
        assert_eq!(host_invocation_args(&args(&["cairn"])), None);
    }

    #[test]
    fn save_uses_page_metadata_and_text_without_fetching() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("lib.db");
        let replies = converse(
            &db,
            &[json!({
                "type": "save",
                "url": "https://intranet.example.org/wiki/page?id=7",
                "title": "  Team   Handbook ",
                "description": "How we work",
                "site": "Example Intranet",
                "authors": ["Ada Lovelace; Charles Babbage"],
                "published": "2024-03-01T10:00:00Z",
                "text": "The full page text."
            })],
        );
        assert_eq!(replies[0]["ok"], true);
        assert_eq!(replies[0]["created"], true);
        assert_eq!(replies[0]["bookmark"]["title"], "Team Handbook");

        let store = Store::open(&db).unwrap();
        let record = store
            .find_by_url("https://intranet.example.org/wiki/page?id=7")
            .unwrap()
            .unwrap();
        assert_eq!(record.bookmark.description.as_deref(), Some("How we work"));
        assert_eq!(
            record.bookmark.site.as_deref(),
            Some("intranet.example.org")
        );
        assert_eq!(record.bookmark.authors, ["Ada Lovelace", "Charles Babbage"]);
        assert_eq!(record.bookmark.year, Some(2024));
        assert_eq!(
            store.article(record.id).unwrap().as_deref(),
            Some("The full page text.")
        );
    }

    #[test]
    fn saving_twice_returns_the_existing_bookmark() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("lib.db");
        let save = json!({ "type": "save", "url": "https://example.com/a", "title": "A" });
        let again =
            json!({ "type": "save", "url": "https://www.example.com/a/", "title": "Other" });
        let replies = converse(&db, &[save, again]);
        assert_eq!(replies[0]["created"], true);
        assert_eq!(replies[1]["created"], false);
        assert_eq!(replies[1]["bookmark"]["title"], "A");
        assert_eq!(Store::open(&db).unwrap().count().unwrap(), 1);
    }

    #[test]
    fn lookup_reports_saved_and_unsaved_urls() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("lib.db");
        let replies = converse(
            &db,
            &[
                json!({ "type": "lookup", "url": "https://example.com/a" }),
                json!({ "type": "save", "url": "https://example.com/a" }),
                json!({ "type": "lookup", "url": "https://example.com/a?utm_source=x" }),
                json!({ "type": "lookup", "url": "chrome://settings" }),
            ],
        );
        assert!(replies[0]["bookmark"].is_null());
        assert_eq!(replies[2]["bookmark"]["url"], "https://example.com/a");
        assert!(replies[3]["bookmark"].is_null());
        // The badge doesn't need the tag list; only the popup asks for it.
        assert!(replies[0].get("tags").is_none());
    }

    #[test]
    fn looking_up_saves_nothing_and_save_applies_the_chosen_title_and_tags() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("lib.db");
        let url = "https://example.com/article";
        let replies = converse(
            &db,
            &[
                json!({ "type": "save", "url": "https://example.com/other", "tags": ["existing"] }),
                json!({ "type": "lookup", "url": url, "include_tags": true }),
                json!({ "type": "lookup", "url": url, "include_tags": true }),
                json!({
                    "type": "save",
                    "url": url,
                    "title": "My own title",
                    "tags": ["ML & Vision", "reading list", "existing"]
                }),
            ],
        );
        // Opening the popup twice saved nothing...
        assert!(replies[1]["bookmark"].is_null());
        assert!(replies[2]["bookmark"].is_null());
        // ...but offered the library's tags.
        assert_eq!(
            replies[1]["tags"],
            json!([{ "name": "existing", "count": 1 }])
        );
        // Pressing Save stores what was chosen.
        assert_eq!(replies[3]["created"], true);
        assert_eq!(replies[3]["bookmark"]["title"], "My own title");
        assert_eq!(
            replies[3]["bookmark"]["tags"],
            json!(["ml-vision", "reading-list", "existing"])
        );
        let store = Store::open(&db).unwrap();
        assert_eq!(store.list().unwrap().len(), 2);
    }

    #[test]
    fn update_changes_tags_and_title_and_rejects_stale_versions() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("lib.db");
        let saved = converse(
            &db,
            &[json!({ "type": "save", "url": "https://example.com/a", "title": "A" })],
        );
        let (id, version) = (
            saved[0]["bookmark"]["id"].clone(),
            saved[0]["bookmark"]["version"].as_i64().unwrap(),
        );
        let replies = converse(
            &db,
            &[
                json!({ "type": "update", "id": id, "version": version,
                        "title": "Better", "tags": ["Reading List", "rust"] }),
                // Same version again: someone else has changed it since.
                json!({ "type": "update", "id": id, "version": version, "tags": [] }),
            ],
        );
        assert_eq!(replies[0]["ok"], true);
        assert_eq!(replies[0]["bookmark"]["title"], "Better");
        assert_eq!(
            replies[0]["bookmark"]["tags"],
            json!(["reading-list", "rust"])
        );
        assert_eq!(replies[1]["ok"], false);
        assert!(
            replies[1]["error"]
                .as_str()
                .unwrap()
                .contains("changed elsewhere")
        );
    }

    #[test]
    fn remove_moves_to_trash() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("lib.db");
        let saved = converse(
            &db,
            &[json!({ "type": "save", "url": "https://example.com/a" })],
        );
        let id = saved[0]["bookmark"]["id"].clone();
        let replies = converse(&db, &[json!({ "type": "remove", "id": id })]);
        assert_eq!(replies[0]["ok"], true);
        let store = Store::open(&db).unwrap();
        assert_eq!(store.count().unwrap(), 0);
        assert_eq!(store.list_trash().unwrap().len(), 1);
    }

    #[test]
    fn bad_requests_get_an_error_reply_not_a_crash() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("lib.db");
        let replies = converse(
            &db,
            &[
                json!({ "type": "explode" }),
                json!({ "type": "save", "url": "ftp://example.com/file" }),
                json!({ "type": "lookup", "url": "https://example.com/" }),
            ],
        );
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["ok"], false);
        assert_eq!(replies[1]["ok"], false);
        assert_eq!(replies[2]["ok"], true);
    }

    #[test]
    fn missing_library_is_reported_to_the_popup() {
        let input = frame(&json!({ "type": "lookup", "url": "https://example.com/" }));
        let mut output = Vec::new();
        serve(&mut input.as_slice(), &mut output, || {
            Store::open_existing(Path::new("/nonexistent/cairn.db"))
        })
        .unwrap();
        let replies = unframe(&output);
        assert_eq!(replies[0]["ok"], false);
        assert!(
            replies[0]["error"]
                .as_str()
                .unwrap()
                .contains("No cairn database")
        );
    }

    #[test]
    fn search_ranks_like_the_tui_and_filters_by_tag() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("lib.db");
        let replies = converse(
            &db,
            &[
                json!({ "type": "save", "url": "https://a.example/rust", "title": "Rust ownership guide",
                        "text": "borrow checker" }),
                json!({ "type": "save", "url": "https://b.example/go", "title": "Go concurrency" }),
                json!({ "type": "save", "url": "https://c.example/borrow", "title": "Lending library hours" }),
            ],
        );
        let rust_id = replies[0]["bookmark"]["id"].clone();
        converse(
            &db,
            &[json!({ "type": "update", "id": rust_id,
                      "version": replies[0]["bookmark"]["version"], "tags": ["lang"] })],
        );

        let replies = converse(
            &db,
            &[
                // "borrow" is in one URL and in the other page's text; the
                // URL match ranks higher, as in the TUI.
                json!({ "type": "search", "query": "borrow" }),
                // "checker" appears only in the page text.
                json!({ "type": "search", "query": "checker" }),
                // Fuzzy over title/site/URL.
                json!({ "type": "search", "query": "concur" }),
                // Tag filter plus words.
                json!({ "type": "search", "query": "#lang guide" }),
                json!({ "type": "search", "query": "#lang go" }),
                // Empty: newest first, capped by limit.
                json!({ "type": "search", "query": "", "limit": 2 }),
            ],
        );
        let titles = |r: &Value| -> Vec<String> {
            r["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["title"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            titles(&replies[0]),
            ["Lending library hours", "Rust ownership guide"]
        );
        assert_eq!(titles(&replies[1]), ["Rust ownership guide"]);
        assert_eq!(titles(&replies[2]), ["Go concurrency"]);
        assert_eq!(titles(&replies[3]), ["Rust ownership guide"]);
        assert!(titles(&replies[4]).is_empty());
        assert_eq!(titles(&replies[5]).len(), 2);
        assert_eq!(replies[5]["total"], 3);
        assert_eq!(replies[5]["results"][0]["title"], "Lending library hours");
    }

    #[test]
    fn page_text_is_capped() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("lib.db");
        let huge = "x".repeat(MAX_ARTICLE_CHARS + 50);
        converse(
            &db,
            &[json!({ "type": "save", "url": "https://example.com/a", "text": huge })],
        );
        let store = Store::open(&db).unwrap();
        let id = store.list().unwrap()[0].id;
        assert_eq!(
            store.article(id).unwrap().unwrap().chars().count(),
            MAX_ARTICLE_CHARS
        );
    }

    #[test]
    fn firefox_invocation_is_recognised() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let manifest = "/Users/me/Library/Application Support/Mozilla/NativeMessagingHosts/com.cairn.bookmarks.json";
        assert_eq!(
            host_invocation_args(&args(&[
                "cairn",
                "--library",
                "/x.db",
                manifest,
                FIREFOX_EXTENSION_ID
            ])),
            Some(args(&["cairn", "--library", "/x.db"]))
        );
        // Another extension's ID is not ours.
        assert_eq!(
            host_invocation_args(&args(&["cairn", manifest, "other@example.org"])),
            None
        );
    }
}
