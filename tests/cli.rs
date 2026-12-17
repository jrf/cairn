//! Run the real `cairn` binary the way a script or an AI agent does: no
//! terminal on stdin or stdout, and a throwaway home so the user's config and
//! library are never touched.
//!
//! Each run is also in a new session with no controlling terminal. Otherwise
//! a cairn that wrongly opened the TUI would take over the terminal running
//! the tests (it draws on `/dev/tty`) and the whole test run would stop.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Sandbox {
    _dir: tempfile::TempDir,
    home: PathBuf,
    library: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let library = home.join("lib.db");
        Sandbox {
            _dir: dir,
            home,
            library,
        }
    }

    /// `cairn -L <library> args…` with stdin and stdout not terminals. Kills
    /// the process and fails the test if it is still running after 20 s, so a
    /// command that waits for input shows up as a failure, not a hung run.
    fn cairn(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cairn"));
        detach_from_terminal(&mut command);
        let mut child = command
            .arg("-L")
            .arg(&self.library)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_DATA_HOME", self.home.join("data"))
            .env_remove("CAIRN_LIBRARY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > Duration::from_secs(20) {
                child.kill().unwrap();
                panic!("`cairn {}` was still running after 20 s", args.join(" "));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }

    /// Save a bookmark without going to the network: `import` only fetches
    /// with `--fetch`. Returns its slug.
    fn save(&self, url: &str) -> String {
        let list = self.home.join("urls.txt");
        std::fs::write(&list, format!("{url}\n")).unwrap();
        let out = self.cairn(&["import", path(&list)]);
        assert!(out.status.success(), "import failed: {}", text(&out.stderr));
        slug_for(&self.library, url)
    }

    /// Save bookmarks with titles, tags and dates, as a browser export does.
    /// `(url, title, tags, unix time added)`.
    fn save_all(&self, bookmarks: &[(&str, &str, &str, u64)]) {
        let mut html = String::from("<!DOCTYPE NETSCAPE-Bookmark-file-1>\n<DL><p>\n");
        for (url, title, tags, added) in bookmarks {
            html.push_str(&format!(
                "<DT><A HREF=\"{url}\" ADD_DATE=\"{added}\" TAGS=\"{tags}\">{title}</A>\n"
            ));
        }
        html.push_str("</DL><p>\n");
        let file = self.home.join("bookmarks.html");
        std::fs::write(&file, html).unwrap();
        let out = self.cairn(&["import", path(&file)]);
        assert!(out.status.success(), "import failed: {}", text(&out.stderr));
    }

    /// `cairn --json args…`: must exit 0 with `ok: true`; returns `data`.
    fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let out = self.cairn(&all);
        let reply: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {}", text(&out.stdout)));
        assert!(out.status.success(), "{reply:#}");
        assert_eq!(reply["ok"], true, "{reply:#}");
        assert_eq!(reply["errors"], serde_json::json!([]));
        reply["data"].clone()
    }

    /// `cairn --json args…`: must exit 1 with `ok: false`; returns the error.
    fn json_error(&self, args: &[&str]) -> String {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let out = self.cairn(&all);
        let reply: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {}", text(&out.stdout)));
        assert_eq!(out.status.code(), Some(1), "{reply:#}");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["data"], serde_json::Value::Null);
        reply["errors"][0].as_str().unwrap().to_string()
    }
}

/// Three bookmarks, oldest first: Rust (tags rust, lang), Go (lang), and a
/// cooking page (no tags).
fn sample(sandbox: &Sandbox) {
    sandbox.save_all(&[
        (
            "https://doc.rust-lang.org/book/",
            "The Rust Programming Language",
            "rust,lang",
            1_700_000_000,
        ),
        (
            "https://go.dev/tour/",
            "A Tour of Go",
            "lang",
            1_710_000_000,
        ),
        (
            "https://example.com/bread",
            "Sourdough bread at home",
            "",
            1_720_000_000,
        ),
    ]);
}

fn titles(results: &serde_json::Value) -> Vec<&str> {
    results
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap())
        .collect()
}

/// Start the child in a new session, so it has no controlling terminal and
/// opening `/dev/tty` fails instead of reaching the terminal running the tests.
#[cfg(unix)]
fn detach_from_terminal(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe and touches no memory of ours.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn detach_from_terminal(_command: &mut Command) {}

fn path(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Read a bookmark's slug straight from the database file.
fn slug_for(library: &Path, url: &str) -> String {
    let db = rusqlite::Connection::open(library).unwrap();
    db.query_row("SELECT slug FROM bookmarks WHERE url = ?1", [url], |row| {
        row.get(0)
    })
    .unwrap()
}

fn in_trash(library: &Path, slug: &str) -> bool {
    let db = rusqlite::Connection::open(library).unwrap();
    db.query_row(
        "SELECT deleted_at IS NOT NULL FROM bookmarks WHERE slug = ?1",
        [slug],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn a_search_query_without_a_terminal_fails_instead_of_opening_the_tui() {
    let sandbox = Sandbox::new();
    let out = sandbox.cairn(&["attention"]);
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("`cairn attention` opens the interactive browser"),
        "{stderr}"
    );
    assert!(stderr.contains("cairn --help"), "{stderr}");
    assert!(
        out.stdout.is_empty(),
        "nothing drawn: {:?}",
        text(&out.stdout)
    );
}

#[test]
fn bare_cairn_without_a_terminal_fails_instead_of_opening_the_tui() {
    let sandbox = Sandbox::new();
    let out = sandbox.cairn(&[]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("`cairn` with no command opens"));
    assert!(
        !sandbox.library.exists(),
        "no library created just to refuse"
    );
}

#[test]
fn rm_without_a_terminal_or_yes_fails_and_keeps_the_bookmark() {
    let sandbox = Sandbox::new();
    let slug = sandbox.save("https://example.com/keep");

    let out = sandbox.cairn(&["rm", &slug]);
    assert!(!out.status.success(), "must not report success");
    let stderr = text(&out.stderr);
    assert!(stderr.contains("--yes"), "{stderr}");
    assert!(!in_trash(&sandbox.library, &slug));

    let out = sandbox.cairn(&["rm", "--yes", &slug]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(in_trash(&sandbox.library, &slug));
}

#[test]
fn emptying_the_trash_without_a_terminal_or_yes_fails_and_deletes_nothing() {
    let sandbox = Sandbox::new();
    let slug = sandbox.save("https://example.com/trashed");
    assert!(sandbox.cairn(&["rm", "--yes", &slug]).status.success());

    let out = sandbox.cairn(&["trash", "empty"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("--yes"));
    assert!(in_trash(&sandbox.library, &slug), "still in the trash");

    assert!(sandbox.cairn(&["trash", "empty", "--yes"]).status.success());
    let db = rusqlite::Connection::open(&sandbox.library).unwrap();
    let left: i64 = db
        .query_row("SELECT count(*) FROM bookmarks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn search_ranks_matches_and_narrows_by_tag() {
    let sandbox = Sandbox::new();
    sample(&sandbox);

    let data = sandbox.json(&["search", "rust"]);
    assert_eq!(data["total"], 1);
    assert_eq!(titles(&data["results"]), ["The Rust Programming Language"]);
    let hit = &data["results"][0];
    assert_eq!(hit["url"], "https://doc.rust-lang.org/book/");
    assert_eq!(hit["tags"], serde_json::json!(["rust", "lang"]), "as given");
    assert!(hit["slug"].as_str().unwrap().len() > 3);
    assert_eq!(hit["has_article"], false);

    // `#tag` alone lists that tag's bookmarks, newest first.
    let data = sandbox.json(&["search", "#lang"]);
    assert_eq!(
        titles(&data["results"]),
        ["A Tour of Go", "The Rust Programming Language"]
    );
    // Tag and words together. Matching is fuzzy as in the TUI ("tour" is also
    // t-o-u-r in "The Rust…"), but the real match comes first.
    let data = sandbox.json(&["search", "#lang", "tour"]);
    assert_eq!(titles(&data["results"])[0], "A Tour of Go");
    // --limit caps results but `total` still counts every match.
    let data = sandbox.json(&["search", "#lang", "-n", "1"]);
    assert_eq!(
        (data["total"].as_u64(), titles(&data["results"]).len()),
        (Some(2), 1)
    );

    let data = sandbox.json(&["search", "qqqzzzx"]);
    assert_eq!(data["total"], 0);
    assert_eq!(data["results"], serde_json::json!([]));
}

#[test]
fn search_and_list_print_one_slug_and_title_per_line() {
    let sandbox = Sandbox::new();
    sample(&sandbox);

    let out = sandbox.cairn(&["list"]);
    assert!(out.status.success());
    let lines: Vec<String> = text(&out.stdout).lines().map(String::from).collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].ends_with("\tSourdough bread at home"), "{lines:?}");
    assert!(lines[2].ends_with("\tThe Rust Programming Language  [rust, lang]"));
    let slug = lines[2].split('\t').next().unwrap();
    assert!(
        sandbox.cairn(&["show", slug]).status.success(),
        "slug column is usable"
    );

    let out = sandbox.cairn(&["search", "#lang", "-n", "1"]);
    assert_eq!(text(&out.stdout).lines().count(), 1);
    assert!(
        text(&out.stderr).contains("1 of 2 matches"),
        "the note is on stderr"
    );
}

#[test]
fn list_is_newest_first_and_filters_by_every_tag_given() {
    let sandbox = Sandbox::new();
    sample(&sandbox);

    let data = sandbox.json(&["list"]);
    assert_eq!(
        titles(&data),
        [
            "Sourdough bread at home",
            "A Tour of Go",
            "The Rust Programming Language"
        ]
    );
    assert_eq!(
        titles(&sandbox.json(&["list", "-n", "1"])),
        ["Sourdough bread at home"]
    );
    assert_eq!(titles(&sandbox.json(&["list", "--tag", "lang"])).len(), 2);
    assert_eq!(
        titles(&sandbox.json(&["list", "-t", "lang", "-t", "rust"])),
        ["The Rust Programming Language"]
    );
    // Tags are matched the way they are stored (lowercase).
    assert_eq!(titles(&sandbox.json(&["list", "--tag", "LANG"])).len(), 2);
    assert_eq!(
        sandbox.json(&["list", "--tag", "nothing"]),
        serde_json::json!([])
    );
}

#[test]
fn show_finds_a_bookmark_by_slug_or_url() {
    let sandbox = Sandbox::new();
    sample(&sandbox);
    let slug = slug_for(&sandbox.library, "https://go.dev/tour/");

    let by_slug = sandbox.json(&["show", &slug]);
    assert_eq!(by_slug["title"], "A Tour of Go");
    assert_eq!(by_slug["slug"], slug.as_str());
    assert!(by_slug.get("article").is_none(), "only with --article");
    // The URL needn't match exactly: same page, as duplicate detection sees it.
    let by_url = sandbox.json(&["show", "http://www.go.dev/tour/?utm_source=x"]);
    assert_eq!(by_url["slug"], slug.as_str());

    let out = sandbox.cairn(&["show", &slug]);
    assert!(text(&out.stdout).starts_with("A Tour of Go\n  url:    https://go.dev/tour/\n"));

    let error = sandbox.json_error(&["show", "no-such-bookmark"]);
    assert!(error.contains("No bookmark no-such-bookmark"), "{error}");
    let error = sandbox.json_error(&["show", "https://elsewhere.example/"]);
    assert!(
        error.contains("No bookmark https://elsewhere.example/"),
        "{error}"
    );
}

#[test]
fn show_article_prints_the_saved_page_text() {
    let sandbox = Sandbox::new();
    sample(&sandbox);
    let slug = slug_for(&sandbox.library, "https://example.com/bread");
    let db = rusqlite::Connection::open(&sandbox.library).unwrap();
    db.execute(
        "UPDATE bookmarks SET article = 'Mix flour and water.' WHERE slug = ?1",
        [&slug],
    )
    .unwrap();
    drop(db);

    let data = sandbox.json(&["show", &slug]);
    assert_eq!(data["has_article"], true);
    assert!(data.get("article").is_none());
    assert_eq!(
        sandbox.json(&["show", "--article", &slug])["article"],
        "Mix flour and water."
    );
    assert_eq!(sandbox.json(&["list", "-n", "1"])[0]["has_article"], true);

    let out = sandbox.cairn(&["show", &slug, "--article"]);
    assert!(
        text(&out.stdout).ends_with("\nMix flour and water.\n"),
        "{}",
        text(&out.stdout)
    );
    let out = sandbox.cairn(&["show", &slug]);
    assert!(!text(&out.stdout).contains("flour"));
    assert!(text(&out.stderr).contains("--article"));
}

#[test]
fn json_covers_tags_trash_and_restore() {
    let sandbox = Sandbox::new();
    sample(&sandbox);

    assert_eq!(
        sandbox.json(&["tag", "list"]),
        serde_json::json!([{ "name": "lang", "count": 2 }, { "name": "rust", "count": 1 }])
    );

    let slug = slug_for(&sandbox.library, "https://go.dev/tour/");
    let error = sandbox.json_error(&["rm", &slug]);
    assert!(error.contains("--yes"), "{error}");
    assert!(!in_trash(&sandbox.library, &slug));

    let data = sandbox.json(&["rm", "--yes", &slug]);
    assert_eq!(
        data,
        serde_json::json!({ "trashed": slug, "title": "A Tour of Go" })
    );
    assert_eq!(titles(&sandbox.json(&["trash", "list"])), ["A Tour of Go"]);
    assert_eq!(titles(&sandbox.json(&["list"])).len(), 2);

    assert_eq!(sandbox.json(&["restore", &slug])["title"], "A Tour of Go");
    assert_eq!(sandbox.json(&["trash", "list"]), serde_json::json!([]));
}

#[test]
fn json_errors_are_json_too() {
    let sandbox = Sandbox::new();
    sample(&sandbox);

    // Commands that only print reports refuse --json instead of ignoring it.
    for args in [
        &["reindex"][..],
        &["validate"],
        &["trash", "empty", "--yes"],
    ] {
        let error = sandbox.json_error(args);
        assert!(error.contains("not supported"), "{args:?}: {error}");
    }
    let error = sandbox.json_error(&["attention"]);
    assert!(error.contains("needs a command"), "{error}");
    // Nothing was emptied or changed by the refused commands.
    assert_eq!(titles(&sandbox.json(&["list"])).len(), 3);
}

#[test]
fn update_changes_fields_and_tags_and_reports_what_changed() {
    let sandbox = Sandbox::new();
    sample(&sandbox);
    let slug = slug_for(&sandbox.library, "https://go.dev/tour/");

    let data = sandbox.json(&[
        "update",
        &slug,
        "--title",
        "The Go Tour",
        "--remove-tag",
        "lang",
        "--add-tag",
        "Go Lang",
        "--year",
        "2024",
    ]);
    assert_eq!(data["applied"], true);
    assert_eq!(data["changed"], true);
    assert_eq!(
        data["changes"],
        serde_json::json!([
            { "field": "title", "before": "A Tour of Go", "after": "The Go Tour" },
            { "field": "year", "before": null, "after": 2024 },
            { "field": "tags", "before": ["lang"], "after": ["go-lang"] },
        ])
    );
    // Saved, and the slug is still the handle.
    let shown = sandbox.json(&["show", &slug]);
    assert_eq!(shown["title"], "The Go Tour");
    assert_eq!(shown["tags"], serde_json::json!(["go-lang"]));
    assert_eq!(
        titles(&sandbox.json(&["search", "#go-lang"])["results"]),
        ["The Go Tour"]
    );
    assert_eq!(titles(&sandbox.json(&["list", "--tag", "lang"])).len(), 1);

    // By URL, clearing a field.
    let data = sandbox.json(&["update", "https://go.dev/tour/", "--clear-year"]);
    assert_eq!(data["bookmark"]["year"], serde_json::Value::Null);

    // Plain output lists each change.
    let out = sandbox.cairn(&["update", &slug, "--add-tag", "tutorial"]);
    assert!(out.status.success());
    assert_eq!(
        text(&out.stdout),
        format!("Updated {slug}:\n  tags: go-lang → go-lang, tutorial\n")
    );
}

#[test]
fn update_dry_run_saves_nothing() {
    let sandbox = Sandbox::new();
    sample(&sandbox);
    let slug = slug_for(&sandbox.library, "https://go.dev/tour/");

    let data = sandbox.json(&["update", &slug, "--title", "Renamed", "--dry-run"]);
    assert_eq!(
        (data["changed"].as_bool(), data["applied"].as_bool()),
        (Some(true), Some(false))
    );
    assert_eq!(
        data["bookmark"]["title"], "Renamed",
        "the preview shows the result"
    );
    assert_eq!(sandbox.json(&["show", &slug])["title"], "A Tour of Go");

    let out = sandbox.cairn(&["update", &slug, "--title", "Renamed", "-n"]);
    assert!(text(&out.stdout).starts_with("Would update"));
    assert!(text(&out.stderr).contains("nothing saved"));
    assert_eq!(sandbox.json(&["show", &slug])["title"], "A Tour of Go");
}

#[test]
fn update_that_changes_nothing_succeeds_with_a_warning_where_useful() {
    let sandbox = Sandbox::new();
    sample(&sandbox);
    let slug = slug_for(&sandbox.library, "https://go.dev/tour/");

    let out = sandbox.cairn(&[
        "--json",
        "update",
        &slug,
        "--add-tag",
        "LANG",
        "--remove-tag",
        "absent",
    ]);
    assert!(out.status.success());
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (
            reply["data"]["changed"].as_bool(),
            reply["data"]["applied"].as_bool()
        ),
        (Some(false), Some(false))
    );
    assert_eq!(
        reply["warnings"],
        serde_json::json!(["Not tagged absent, so nothing to remove"])
    );
    let out = sandbox.cairn(&["update", &slug, "--title", "A Tour of Go"]);
    assert_eq!(text(&out.stdout), format!("No changes: {slug}\n"));
}

#[test]
fn update_refuses_bad_or_conflicting_changes() {
    let sandbox = Sandbox::new();
    sample(&sandbox);
    let go = slug_for(&sandbox.library, "https://go.dev/tour/");

    let error = sandbox.json_error(&["update", &go]);
    assert!(error.contains("No changes requested"), "{error}");
    let error = sandbox.json_error(&["update", &go, "--title", " "]);
    assert!(error.contains("empty"), "{error}");
    let error = sandbox.json_error(&["update", &go, "--url", "not a url"]);
    assert!(error.contains("Invalid URL"), "{error}");
    // Two bookmarks can't share a URL.
    let error = sandbox.json_error(&["update", &go, "--url", "https://doc.rust-lang.org/book/"]);
    assert!(
        error.contains("Another bookmark already has this URL"),
        "{error}"
    );
    let error = sandbox.json_error(&["update", "nope", "--title", "x"]);
    assert!(error.contains("No bookmark nope"), "{error}");
    // Trashed bookmarks aren't updated.
    assert!(sandbox.cairn(&["rm", "--yes", &go]).status.success());
    let error = sandbox.json_error(&["update", &go, "--title", "x"]);
    assert!(error.contains("No bookmark"), "{error}");

    // clap rejects contradictory flags before anything runs.
    let rust = slug_for(&sandbox.library, "https://doc.rust-lang.org/book/");
    let out = sandbox.cairn(&["update", &rust, "--year", "2020", "--clear-year"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        sandbox.json(&["show", &rust])["title"],
        "The Rust Programming Language"
    );
}
