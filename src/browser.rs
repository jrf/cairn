//! Browser integration: the native-messaging host behind the extension in
//! `extension/`, and `cairn browser install|uninstall|status`.
//!
//! One extension serves Chrome-based browsers and Firefox. Only the manifest
//! differs: Firefox's is derived from Chrome's by [`firefox_manifest`].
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
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::capture;
use crate::config::{self, Library};
use crate::db::{self, AddResult, NewBookmark, Record, Store};
use crate::fetch;
use crate::model::Bookmark;
use crate::urls;

/// Native-messaging host name; must match `HOST` in `extension/cairn.js`.
pub const HOST_NAME: &str = "com.cairn.bookmarks";

/// The extension's fixed ID, derived from the public `key` in
/// `extension/manifest.json` (a test checks they agree). Chrome only lets
/// this extension start cairn.
pub const EXTENSION_ID: &str = "apmffhelebkdeealnkhiaohpdmjkphlo";

/// The extension's ID in Firefox, set in its manifest. Firefox only lets
/// this extension start cairn.
pub const FIREFOX_EXTENSION_ID: &str = "cairn-bookmarks@local";

/// Chrome refuses replies over 1 MB; stay well under it.
const MAX_REPLY_BYTES: usize = 1024 * 1024;
/// Requests come from our own extension, but bound them anyway.
const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
/// Page text kept for the reader view and search.
const MAX_ARTICLE_CHARS: usize = 200_000;

/// The extension files, embedded so `cairn browser install` can write them
/// next to the database without needing the source tree.
const EXTENSION_FILES: &[(&str, &[u8])] = &[
    (
        "manifest.json",
        include_bytes!("../extension/manifest.json"),
    ),
    (
        "background.js",
        include_bytes!("../extension/background.js"),
    ),
    ("cairn.js", include_bytes!("../extension/cairn.js")),
    ("omnibox.js", include_bytes!("../extension/omnibox.js")),
    ("page.js", include_bytes!("../extension/page.js")),
    ("popup.html", include_bytes!("../extension/popup.html")),
    ("popup.css", include_bytes!("../extension/popup.css")),
    ("popup.js", include_bytes!("../extension/popup.js")),
    ("search.html", include_bytes!("../extension/search.html")),
    ("search.js", include_bytes!("../extension/search.js")),
    (
        "icons/icon16.png",
        include_bytes!("../extension/icons/icon16.png"),
    ),
    (
        "icons/icon32.png",
        include_bytes!("../extension/icons/icon32.png"),
    ),
    (
        "icons/icon48.png",
        include_bytes!("../extension/icons/icon48.png"),
    ),
    (
        "icons/icon128.png",
        include_bytes!("../extension/icons/icon128.png"),
    ),
];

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

// --- Install --------------------------------------------------------------

/// Which extension a browser runs, and how its host manifest names it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Family {
    Chrome,
    Firefox,
}

/// A browser: its name, where it looks for native-messaging host manifests
/// (per user), and how to tell it is installed.
struct BrowserDir {
    name: &'static str,
    family: Family,
    hosts_dir: PathBuf,
    /// macOS app bundle names; on Linux, executable names on `PATH`.
    apps: &'static [&'static str],
}

fn browser_dirs() -> Vec<BrowserDir> {
    let home = dirs::home_dir().unwrap_or_default();
    let b = |name, hosts_dir: PathBuf, apps| BrowserDir {
        name,
        family: Family::Chrome,
        hosts_dir,
        apps,
    };
    // Firefox, Developer Edition and Nightly share one folder.
    let firefox = |hosts_dir: PathBuf, apps| BrowserDir {
        name: "Firefox",
        family: Family::Firefox,
        hosts_dir,
        apps,
    };
    if cfg!(target_os = "macos") {
        let support = home.join("Library/Application Support");
        vec![
            b(
                "Google Chrome",
                support.join("Google/Chrome/NativeMessagingHosts"),
                &["Google Chrome.app"],
            ),
            b(
                "Chrome Beta",
                support.join("Google/Chrome Beta/NativeMessagingHosts"),
                &["Google Chrome Beta.app"],
            ),
            b(
                "Chromium",
                support.join("Chromium/NativeMessagingHosts"),
                &["Chromium.app"],
            ),
            b(
                "Brave",
                support.join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
                &["Brave Browser.app"],
            ),
            b(
                "Microsoft Edge",
                support.join("Microsoft Edge/NativeMessagingHosts"),
                &["Microsoft Edge.app"],
            ),
            b(
                "Arc",
                support.join("Arc/User Data/NativeMessagingHosts"),
                &["Arc.app"],
            ),
            firefox(
                support.join("Mozilla/NativeMessagingHosts"),
                &[
                    "Firefox.app",
                    "Firefox Developer Edition.app",
                    "Firefox Nightly.app",
                ],
            ),
        ]
    } else {
        let config = home.join(".config");
        vec![
            b(
                "Google Chrome",
                config.join("google-chrome/NativeMessagingHosts"),
                &["google-chrome", "google-chrome-stable"],
            ),
            b(
                "Chromium",
                config.join("chromium/NativeMessagingHosts"),
                &["chromium", "chromium-browser"],
            ),
            b(
                "Brave",
                config.join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
                &["brave", "brave-browser"],
            ),
            b(
                "Microsoft Edge",
                config.join("microsoft-edge/NativeMessagingHosts"),
                &["microsoft-edge", "microsoft-edge-stable"],
            ),
            firefox(
                home.join(".mozilla/native-messaging-hosts"),
                &["firefox", "firefox-developer-edition", "firefox-nightly"],
            ),
        ]
    }
}

/// Is the browser itself installed? A leftover settings folder is not
/// enough: tools such as 1Password write into every browser's folder.
fn browser_installed(browser: &BrowserDir) -> bool {
    if cfg!(target_os = "macos") {
        let home = dirs::home_dir().unwrap_or_default();
        browser.apps.iter().any(|app| {
            Path::new("/Applications").join(app).is_dir()
                || home.join("Applications").join(app).is_dir()
        })
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        browser
            .apps
            .iter()
            .any(|exe| std::env::split_paths(&path).any(|dir| dir.join(exe).is_file()))
    }
}

fn installed_browsers() -> Vec<BrowserDir> {
    browser_dirs()
        .into_iter()
        .filter(browser_installed)
        .collect()
}

/// Where the unpacked extension for `family` is written for loading.
fn extension_dir(family: Family) -> PathBuf {
    config::default_library_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(match family {
            Family::Chrome => "chrome-extension",
            Family::Firefox => "firefox-extension",
        })
}

/// The browser starts the host without a shell or arguments of our
/// choosing, so a small wrapper pins the library: the one in use when
/// installing.
fn wrapper_script(cairn: &Path, library: &Path) -> String {
    format!(
        "#!/bin/sh\n# Started by the browser for the cairn extension. Written by `cairn browser install`.\nexec {} --library {} \"$@\"\n",
        shell_quote(&cairn.display().to_string()),
        shell_quote(&library.display().to_string()),
    )
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn host_manifest(family: Family, wrapper: &Path) -> Value {
    let mut manifest = json!({
        "name": HOST_NAME,
        "description": "cairn bookmark manager",
        "path": wrapper.display().to_string(),
        "type": "stdio",
    });
    match family {
        Family::Chrome => {
            manifest["allowed_origins"] = json!([format!("chrome-extension://{EXTENSION_ID}/")]);
        }
        Family::Firefox => manifest["allowed_extensions"] = json!([FIREFOX_EXTENSION_ID]),
    }
    manifest
}

/// Firefox's manifest, from Chrome's: Firefox fixes the extension ID with
/// `browser_specific_settings` rather than a public key, and runs the
/// background as a script rather than a service worker.
fn firefox_manifest() -> Result<Value> {
    let mut manifest: Value = serde_json::from_slice(include_bytes!("../extension/manifest.json"))
        .context("extension/manifest.json is not valid JSON")?;
    let fields = manifest
        .as_object_mut()
        .context("extension/manifest.json is not an object")?;
    fields.remove("key");
    fields.remove("minimum_chrome_version");
    fields.insert(
        "background".into(),
        json!({ "scripts": ["background.js"], "type": "module" }),
    );
    fields.insert(
        "browser_specific_settings".into(),
        json!({
            "gecko": {
                "id": FIREFOX_EXTENSION_ID,
                "strict_min_version": "128.0",
                // Everything stays on this computer.
                "data_collection_permissions": { "required": ["none"] },
            }
        }),
    );
    Ok(manifest)
}

pub fn install(library: &Library) -> Result<()> {
    let cairn = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("Could not find the cairn executable")?;
    Store::open_existing(&library.path).with_context(|| {
        format!(
            "No cairn library at {} yet. Add a bookmark first, or pass --library.",
            config::tilde_path(&library.path)
        )
    })?;

    let browsers = installed_browsers();
    if browsers.is_empty() {
        bail!(
            "No supported browser found (looked for Chrome, Chromium, Brave, Edge, Arc and Firefox)."
        );
    }

    for family in [Family::Chrome, Family::Firefox] {
        let here: Vec<&BrowserDir> = browsers.iter().filter(|b| b.family == family).collect();
        if here.is_empty() {
            continue;
        }
        let ext_dir = extension_dir(family);
        write_extension(&ext_dir, family)?;
        let wrapper = ext_dir.join("cairn-host.sh");
        write_executable(&wrapper, &wrapper_script(&cairn, &library.path))?;
        let manifest = serde_json::to_string_pretty(&host_manifest(family, &wrapper))? + "\n";
        for browser in &here {
            let dir = &browser.hosts_dir;
            std::fs::create_dir_all(dir)
                .with_context(|| format!("Failed to create {}", dir.display()))?;
            let path = dir.join(format!("{HOST_NAME}.json"));
            std::fs::write(&path, &manifest)
                .with_context(|| format!("Failed to write {}", path.display()))?;
        }

        let names: Vec<&str> = here.iter().map(|b| b.name).collect();
        println!("Connected cairn to {}.", names.join(", "));
        println!("  library    {}", config::tilde_path(&library.path));
        println!("  extension  {}", config::tilde_path(&ext_dir));
        println!();
        match family {
            Family::Chrome => {
                println!("To add the extension (once):");
                println!("  1. Open chrome://extensions");
                println!("  2. Turn on \"Developer mode\" (top right)");
                println!(
                    "  3. Click \"Load unpacked\" and choose {}",
                    config::tilde_path(&ext_dir)
                );
                println!();
                println!("After upgrading cairn, run `cairn browser install` again and click the");
                println!("reload button on the extension's card in chrome://extensions.");
            }
            Family::Firefox => {
                println!("To add the extension:");
                println!("  1. Open about:debugging#/runtime/this-firefox");
                println!(
                    "  2. Click \"Load Temporary Add-on\" and choose {}/manifest.json",
                    config::tilde_path(&ext_dir)
                );
                println!();
                println!("Firefox removes temporary add-ons when it quits. To keep it, use");
                println!("Firefox Developer Edition or Nightly with xpinstall.signatures.required");
                println!("set to false in about:config, or sign it yourself with `web-ext sign`.");
            }
        }
        println!();
    }
    Ok(())
}

fn write_extension(dir: &Path, family: Family) -> Result<()> {
    let firefox_manifest = match family {
        Family::Chrome => None,
        Family::Firefox => Some(serde_json::to_vec_pretty(&firefox_manifest()?)?),
    };
    for (name, bytes) in EXTENSION_FILES {
        let bytes = match (&firefox_manifest, *name) {
            (Some(manifest), "manifest.json") => manifest.as_slice(),
            _ => bytes,
        };
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }
        std::fs::write(&path, bytes)
            .with_context(|| format!("Failed to write {}", path.display()))?;
    }
    Ok(())
}

fn write_executable(path: &Path, contents: &str) -> Result<()> {
    std::fs::write(path, contents)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let mut removed = 0;
    // Every known browser, installed or not, so nothing is left behind.
    for browser in browser_dirs() {
        let name = browser.name;
        let path = browser.hosts_dir.join(format!("{HOST_NAME}.json"));
        if path.exists() {
            std::fs::remove_file(&path)
                .with_context(|| format!("Failed to remove {}", path.display()))?;
            println!("Disconnected {name}.");
            removed += 1;
        }
    }
    if removed == 0 {
        println!("cairn was not connected to any browser.");
    }
    println!(
        "Remove the extension itself from chrome://extensions or about:addons. Its files are in {} and {}.",
        config::tilde_path(&extension_dir(Family::Chrome)),
        config::tilde_path(&extension_dir(Family::Firefox)),
    );
    Ok(())
}

pub fn status() -> Result<()> {
    let mut any = false;
    for browser in installed_browsers() {
        let name = browser.name;
        let path = browser.hosts_dir.join(format!("{HOST_NAME}.json"));
        let Ok(text) = std::fs::read_to_string(&path) else {
            println!("{name:16} not connected");
            continue;
        };
        any = true;
        let wrapper = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["path"].as_str().map(PathBuf::from));
        let library = wrapper
            .as_deref()
            .and_then(|w| std::fs::read_to_string(w).ok())
            .and_then(|script| wrapper_library(&script));
        match (wrapper, library) {
            (Some(w), Some(lib)) if w.exists() => {
                println!("{name:16} connected → {lib}");
            }
            _ => println!("{name:16} broken: run `cairn browser install` again"),
        }
    }
    if !any {
        println!("Run `cairn browser install` to connect the browser extension.");
    }
    Ok(())
}

/// The library path pinned in a wrapper script, for `status`.
fn wrapper_library(script: &str) -> Option<String> {
    let line = script.lines().find(|l| l.starts_with("exec "))?;
    let after = line.split(" --library ").nth(1)?;
    let quoted = after.strip_prefix('\'')?;
    let end = quoted.find("' ")?;
    Some(config::tilde_path(Path::new(
        &quoted[..end].replace(r"'\''", "'"),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn extension_id_matches_the_manifest_key() {
        use base64::Engine;
        let manifest: Value =
            serde_json::from_slice(include_bytes!("../extension/manifest.json")).unwrap();
        let key = base64::engine::general_purpose::STANDARD
            .decode(manifest["key"].as_str().unwrap())
            .unwrap();
        // Chrome's ID: first 16 bytes of SHA-256(key), hex digits 0-f as a-p.
        let digest = <sha2::Sha256 as sha2::Digest>::digest(&key);
        let id: String = digest[..16]
            .iter()
            .flat_map(|b| [b >> 4, b & 0xf])
            .map(|n| (b'a' + n) as char)
            .collect();
        assert_eq!(id, EXTENSION_ID);
    }

    #[test]
    fn host_name_matches_the_extension() {
        let js = std::str::from_utf8(include_bytes!("../extension/cairn.js")).unwrap();
        assert!(js.contains(&format!("HOST = \"{HOST_NAME}\"")));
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
    fn wrapper_pins_the_library_and_status_can_read_it_back() {
        let script = wrapper_script(
            Path::new("/Users/me/.local/bin/cairn"),
            Path::new("/Users/me/it's here/bookmarks.db"),
        );
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains("exec '/Users/me/.local/bin/cairn' --library '/Users/me/it'\\''s here/bookmarks.db' \"$@\""));
        assert_eq!(
            wrapper_library(&script).as_deref(),
            Some("/Users/me/it's here/bookmarks.db")
        );
    }

    #[test]
    fn host_manifest_only_allows_our_extension() {
        let manifest = host_manifest(Family::Chrome, Path::new("/x/cairn-host.sh"));
        assert_eq!(manifest["name"], HOST_NAME);
        assert_eq!(manifest["type"], "stdio");
        assert_eq!(
            manifest["allowed_origins"],
            json!([format!("chrome-extension://{EXTENSION_ID}/")])
        );
        assert!(manifest.get("allowed_extensions").is_none());

        let manifest = host_manifest(Family::Firefox, Path::new("/x/cairn-host.sh"));
        assert_eq!(manifest["name"], HOST_NAME);
        assert_eq!(
            manifest["allowed_extensions"],
            json!([FIREFOX_EXTENSION_ID])
        );
        assert!(manifest.get("allowed_origins").is_none());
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

    #[test]
    fn firefox_manifest_is_chromes_with_a_gecko_id() {
        let chrome: Value =
            serde_json::from_slice(include_bytes!("../extension/manifest.json")).unwrap();
        let firefox = firefox_manifest().unwrap();
        assert_eq!(
            firefox["browser_specific_settings"]["gecko"]["id"],
            FIREFOX_EXTENSION_ID
        );
        assert!(firefox.get("key").is_none());
        assert!(firefox.get("minimum_chrome_version").is_none());
        assert_eq!(firefox["background"]["scripts"], json!(["background.js"]));
        assert!(firefox["background"].get("service_worker").is_none());
        for same in [
            "manifest_version",
            "name",
            "version",
            "permissions",
            "omnibox",
            "action",
            "commands",
            "icons",
        ] {
            assert_eq!(firefox[same], chrome[same], "{same} should match Chrome's");
        }
    }

    #[test]
    fn every_extension_file_is_embedded() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("extension");
        let mut on_disk = Vec::new();
        for entry in walk(&dir) {
            on_disk.push(
                entry
                    .strip_prefix(&dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
        on_disk.sort();
        let mut embedded: Vec<String> =
            EXTENSION_FILES.iter().map(|(n, _)| n.to_string()).collect();
        embedded.sort();
        assert_eq!(
            on_disk, embedded,
            "update EXTENSION_FILES in src/browser.rs"
        );
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }
}
