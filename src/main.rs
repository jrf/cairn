mod browser;
mod browser_setup;
mod capture;
mod config;
mod db;
mod fetch;
mod import;
mod metadata;
mod migrate;
mod model;
mod search;
mod theme;
mod tui;
mod urls;
mod validate;

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use config::{Config, Library};
use db::{AddResult, Store};

#[derive(Parser)]
#[command(name = "cairn", about = "A fast TUI bookmark manager")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Search query (pre-fills TUI filter)
    #[arg(global = false)]
    query: Vec<String>,

    /// Library to use: a name from [libraries] in config.toml, or a .db path
    #[arg(short = 'L', long, global = true, value_name = "NAME|PATH")]
    library: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Save a URL and fetch metadata when available
    Add {
        /// URL to bookmark
        url: String,
    },
    /// Import bookmarks from a browser HTML export or a list of URLs
    Import {
        /// Bookmark export (.html) or text file with one URL per line; `-` reads stdin
        file: String,
        /// Tag to add to every imported bookmark (repeatable)
        #[arg(short, long = "tag")]
        tags: Vec<String>,
        /// Fetch metadata and article text for each imported bookmark (slow)
        #[arg(long)]
        fetch: bool,
        /// Show what would be imported without writing anything
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Copy an old folder library (one directory per bookmark) into the database
    Migrate {
        /// The folder library, e.g. ~/Bookmarks
        source: PathBuf,
        /// Allow adding to a database that already has bookmarks
        #[arg(long)]
        merge: bool,
    },
    /// List or rename tags
    Tag {
        #[command(subcommand)]
        action: TagAction,
    },
    /// List configured libraries
    Libraries,
    /// Rebuild the full-text search index
    Reindex,
    /// Validate library integrity
    Validate {
        /// Automatically fix issues
        #[arg(short, long)]
        fix: bool,
    },
    /// Move a bookmark to the trash
    Rm {
        /// Bookmark slug (e.g. example-com-attention)
        slug: String,
        /// Skip confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Restore a bookmark from the trash
    Restore {
        /// Bookmark slug, as shown by `cairn trash list`
        slug: String,
    },
    /// List or empty the trash
    Trash {
        #[command(subcommand)]
        action: TrashAction,
    },
    /// Write a consistent snapshot of the library to a new file
    Backup {
        /// Destination file (must not exist)
        dest: PathBuf,
    },
    /// Connect the browser extension (save the current tab from the toolbar)
    Browser {
        #[command(subcommand)]
        action: BrowserAction,
    },
}

#[derive(Subcommand)]
enum BrowserAction {
    /// Connect installed browsers to this library and write the extension
    /// for "Load unpacked"
    Install,
    /// Disconnect cairn from every browser
    Uninstall,
    /// Show which browsers are connected, and to which library
    Status,
    /// Write the extension's files (chrome/ and firefox/) to a directory,
    /// for packaging or signing; connects no browser
    Export {
        /// Destination directory (created if missing)
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum TagAction {
    /// List tags with bookmark counts
    List,
    /// Rename a tag on every bookmark at once (merges if the new name exists)
    Rename { old: String, new: String },
}

#[derive(Subcommand)]
enum TrashAction {
    /// List trashed bookmarks
    List,
    /// Permanently delete everything in the trash
    Empty {
        /// Skip confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
}

fn main() -> Result<()> {
    // Chrome starts us as the extension's native-messaging host with the
    // extension's origin as the only argument (after any wrapper flags).
    let args: Vec<String> = std::env::args().collect();
    if let Some(cli_args) = browser::host_invocation_args(&args) {
        let cli = Cli::try_parse_from(cli_args).unwrap_or_else(|_| Cli {
            command: None,
            query: vec![],
            library: None,
        });
        let config = Config::load()?;
        let library = config.resolve_library(cli.library.as_deref())?;
        return browser::run_host(&library);
    }

    let cli = Cli::parse();
    let config = Config::load()?;
    let library = config.resolve_library(cli.library.as_deref())?;

    match cli.command {
        None => {
            let initial = (!cli.query.is_empty()).then(|| cli.query.join(" "));
            require_terminal_for_tui(initial.as_deref())?;
            let store = open_store(&library)?;
            tui::browse(&config, library, store, initial.as_deref())
        }
        Some(Command::Libraries) => cmd_libraries(&config, &library),
        Some(Command::Browser { action }) => match action {
            BrowserAction::Install => browser_setup::install(&library),
            BrowserAction::Uninstall => browser_setup::uninstall(),
            BrowserAction::Status => browser_setup::status(),
            BrowserAction::Export { dir } => browser_setup::export(&dir),
        },
        Some(Command::Migrate { source, merge }) => cmd_migrate(&library, &source, merge),
        Some(command) => {
            let mut store = open_store(&library)?;
            match command {
                Command::Add { url } => cmd_add(&mut store, &url),
                Command::Import {
                    file,
                    tags,
                    fetch,
                    dry_run,
                } => cmd_import(&mut store, &file, tags, fetch, dry_run),
                Command::Tag { action } => cmd_tag(&mut store, action),
                Command::Reindex => {
                    let count = store.rebuild_search()?;
                    println!("Indexed {} bookmarks.", count);
                    Ok(())
                }
                Command::Validate { fix } => validate::run(&mut store, fix),
                Command::Rm { slug, yes } => cmd_rm(&mut store, &slug, yes),
                Command::Restore { slug } => {
                    let record = store.restore(&slug)?;
                    println!("Restored: {}", record.bookmark.title);
                    Ok(())
                }
                Command::Trash { action } => cmd_trash(&mut store, action),
                Command::Backup { dest } => {
                    store.backup_to(&dest)?;
                    println!(
                        "Backed up {} bookmarks to {}",
                        store.count()?,
                        dest.display()
                    );
                    Ok(())
                }
                Command::Libraries | Command::Migrate { .. } | Command::Browser { .. } => {
                    unreachable!()
                }
            }
        }
    }
}

/// Open a library's database, explaining what to do with old folder libraries.
fn open_store(library: &Library) -> Result<Store> {
    let path = &library.path;
    if migrate::is_folder_library(path) {
        bail!(
            "{} is an old folder library. Copy it into a database with:\n\n    cairn migrate {}\n\nthen remove `library` from config.toml (or point it at {}).",
            path.display(),
            config::tilde_path(path),
            config::tilde_path(&config::default_library_path())
        );
    }
    Store::open(path)
}

/// The TUI draws on `/dev/tty`, so without this check it would take over the
/// terminal of whatever started cairn (a script, an editor, an AI agent) and
/// wait for keys that never come. Refuse unless cairn is being used directly
/// from a terminal.
fn require_terminal_for_tui(query: Option<&str>) -> Result<()> {
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return Ok(());
    }
    let what = match query {
        Some(query) => format!("`cairn {}` opens", query),
        None => "`cairn` with no command opens".to_string(),
    };
    bail!(
        "{what} the interactive browser, which needs a terminal for input and output.\n\
         For scripts, use a subcommand instead (see `cairn --help`)."
    );
}

/// Ask a yes/no question on the terminal. Without a terminal there is no one
/// to answer, so this fails rather than guessing either way; `--yes` skips it.
fn confirm(prompt: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("{prompt}\nNo terminal to confirm on; re-run with --yes to go ahead.");
    }
    eprint!("{} [y/N] ", prompt);
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

fn cmd_add(store: &mut Store, input: &str) -> Result<()> {
    match capture::capture_url(store, input)? {
        AddResult::Existing(record) => {
            println!(
                "Already saved: {}  ({})",
                record.bookmark.title, record.slug
            );
        }
        AddResult::Created(record) => {
            match capture::enrich_saved_bookmark(store, &record) {
                Ok(enriched) => println!("Added: {}", enriched.bookmark.title),
                Err(error) => {
                    println!("Saved: {}", record.bookmark.url);
                    eprintln!("Metadata fetch failed: {}", error);
                }
            }
            println!("  → {}", record.slug);
        }
    }
    Ok(())
}

fn cmd_import(
    store: &mut Store,
    file: &str,
    extra_tags: Vec<String>,
    fetch: bool,
    dry_run: bool,
) -> Result<()> {
    let contents = if file == "-" {
        std::io::read_to_string(std::io::stdin()).context("Failed to read stdin")?
    } else {
        std::fs::read_to_string(file).with_context(|| format!("Failed to read {}", file))?
    };

    let entries = import::parse(&contents);
    if entries.is_empty() {
        bail!("No bookmarks found in {}", file);
    }

    let options = import::ImportOptions {
        extra_tags,
        dry_run,
    };
    let report = import::import_entries(store, entries, &options)?;

    for (url, reason) in &report.invalid {
        eprintln!("Skipped {}: {}", url, reason);
    }

    if dry_run {
        for record in &report.created {
            let b = &record.bookmark;
            let tags = if b.tags.is_empty() {
                String::new()
            } else {
                format!("  [{}]", b.tags.join(", "))
            };
            println!("Would add: {}{}", b.title, tags);
            println!("  {}", b.url);
        }
        println!(
            "Dry run: {} new, {} duplicates, {} invalid.",
            report.created.len(),
            report.duplicates.len(),
            report.invalid.len()
        );
        return Ok(());
    }

    let mut fetch_failures = 0;
    if fetch {
        let total = report.created.len();
        for (i, record) in report.created.iter().enumerate() {
            eprintln!("[{}/{}] Fetching {}", i + 1, total, record.bookmark.url);
            if let Err(error) = capture::enrich_saved_bookmark(store, record) {
                fetch_failures += 1;
                eprintln!("  Metadata fetch failed: {}", error);
            }
        }
    }

    println!(
        "Imported {} bookmarks ({} duplicates skipped, {} invalid).",
        report.created.len(),
        report.duplicates.len(),
        report.invalid.len()
    );
    if fetch_failures > 0 {
        println!(
            "{} metadata fetches failed; those bookmarks are saved and can be re-enriched with `r` in the TUI.",
            fetch_failures
        );
    }
    Ok(())
}

fn cmd_migrate(library: &Library, source: &Path, merge: bool) -> Result<()> {
    let source = PathBuf::from(shellexpand::tilde(&source.to_string_lossy()).as_ref());
    if !migrate::is_folder_library(&source) {
        bail!("{} does not look like a folder library", source.display());
    }
    if library.path == source || migrate::is_folder_library(&library.path) {
        bail!(
            "The target library {} is a folder, not a database. Choose a .db file with -L, e.g.:\n\n    cairn migrate {} -L {}",
            library.path.display(),
            config::tilde_path(&source),
            config::tilde_path(&config::default_library_path())
        );
    }

    let mut store = Store::open(&library.path)?;
    let report = migrate::migrate(&source, &mut store, merge)?;

    for (dir, reason) in &report.unreadable {
        eprintln!("Skipped {}: {}", dir.display(), reason);
    }
    for (slug, files) in &report.dropped_files {
        eprintln!(
            "Note: {} listed files that are not stored in the database: {}",
            slug,
            files.join(", ")
        );
    }
    println!(
        "Migrated {} bookmarks ({} in trash, {} with article text) into {}.",
        report.live,
        report.trashed,
        report.articles,
        library.path.display()
    );
    if !report.duplicates.is_empty() {
        println!("{} duplicate URLs were skipped:", report.duplicates.len());
        for url in &report.duplicates {
            println!("  {}", url);
        }
    }
    println!(
        "{} was not modified; delete it once you are happy with the database.",
        source.display()
    );
    Ok(())
}

fn cmd_tag(store: &mut Store, action: TagAction) -> Result<()> {
    match action {
        TagAction::List => {
            let tags = store.tags()?;
            let width = tags
                .iter()
                .map(|t| t.count.to_string().len())
                .max()
                .unwrap_or(1);
            for tag in tags {
                println!("{:>width$}  {}", tag.count, tag.name, width = width);
            }
        }
        TagAction::Rename { old, new } => {
            let n = store.rename_tag(&old, &new)?;
            let new = db::normalize_tag(&new).unwrap_or(new);
            println!("Renamed {} → {} on {} bookmarks.", old, new, n);
        }
    }
    Ok(())
}

fn cmd_rm(store: &mut Store, slug: &str, yes: bool) -> Result<()> {
    let record = store
        .get_by_slug(slug)?
        .with_context(|| format!("No bookmark named {}", slug))?;
    if !yes
        && !confirm(&format!(
            "Move \"{}\" ({}) to trash?",
            record.bookmark.title, slug
        ))?
    {
        println!("Cancelled.");
        return Ok(());
    }
    store.trash(record.id)?;
    println!("Moved to trash: {}", record.bookmark.title);
    println!("  Restore with: cairn restore {}", slug);
    Ok(())
}

fn cmd_trash(store: &mut Store, action: TrashAction) -> Result<()> {
    match action {
        TrashAction::List => {
            let trash = store.list_trash()?;
            if trash.is_empty() {
                println!("Trash is empty.");
            }
            for record in trash {
                println!("{}  {}", record.slug, record.bookmark.title);
            }
        }
        TrashAction::Empty { yes } => {
            let n = store.list_trash()?.len();
            if n == 0 {
                println!("Trash is empty.");
                return Ok(());
            }
            if !yes && !confirm(&format!("Permanently delete {} bookmarks?", n))? {
                println!("Cancelled.");
                return Ok(());
            }
            println!("Deleted {} bookmarks.", store.empty_trash()?);
        }
    }
    Ok(())
}

fn cmd_libraries(config: &Config, current: &Library) -> Result<()> {
    let mut libraries = config.libraries();
    if !libraries.iter().any(|lib| lib.path == current.path) {
        libraries.insert(0, current.clone());
    }
    let width = libraries
        .iter()
        .filter_map(|l| l.name.as_ref().map(String::len))
        .max()
        .unwrap_or(0);
    for lib in &libraries {
        let marker = if lib.path == current.path { "*" } else { " " };
        let status = if !lib.path.exists() {
            "not created yet".to_string()
        } else if migrate::is_folder_library(&lib.path) {
            "old folder library — run `cairn migrate`".to_string()
        } else {
            match Store::open_existing(&lib.path).and_then(|s| s.count()) {
                Ok(n) => format!("{} bookmarks", n),
                Err(e) => format!("unreadable: {}", e),
            }
        };
        println!(
            "{} {:width$}  {}  ({})",
            marker,
            lib.name.as_deref().unwrap_or(""),
            config::tilde_path(&lib.path),
            status,
            width = width
        );
    }
    if config.libraries().is_empty() {
        eprintln!(
            "\nNo named libraries. Add a [libraries] table to {} to switch between them.",
            config::config_dir().join("config.toml").display()
        );
    }
    Ok(())
}
