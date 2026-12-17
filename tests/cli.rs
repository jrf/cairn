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
