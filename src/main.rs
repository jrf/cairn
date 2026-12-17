mod browser;
mod browser_setup;
mod capture;
mod cli;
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
use serde_json::json;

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

    /// Print one JSON object on stdout: {ok, data, warnings, errors}
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Search titles, sites, URLs, descriptions and saved page text, best match first
    Search {
        /// Words to find; `#tag` keeps only bookmarks with that tag
        #[arg(required = true)]
        query: Vec<String>,
        /// Return at most this many; 0 for all
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// List bookmarks, newest first
    List {
        /// Only bookmarks with this tag (repeat to require several)
        #[arg(short, long = "tag")]
        tags: Vec<String>,
        /// Return at most this many (default: all)
        #[arg(short = 'n', long)]
        limit: Option<usize>,
    },
    /// Show one bookmark in full
    Show {
        /// Its slug (from `list` or `search`) or its URL
        bookmark: String,
        /// Also print the saved page text
        #[arg(long)]
        article: bool,
    },
    /// Change a bookmark's title, URL, tags or other details
    #[command(after_help = "Examples:\n  \
        cairn update example-com-attention --title 'Attention' --add-tag ml\n  \
        cairn update https://example.com/a --remove-tag inbox --year 2017 --dry-run")]
    Update {
        /// Its slug (from `list` or `search`) or its URL
        bookmark: String,
        #[arg(long)]
        title: Option<String>,
        /// Point the bookmark at a different URL (its slug stays the same)
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long, conflicts_with = "description")]
        clear_description: bool,
        /// Replace the author list (repeatable)
        #[arg(long = "author", value_name = "AUTHOR")]
        authors: Vec<String>,
        #[arg(long, conflicts_with = "authors")]
        clear_authors: bool,
        #[arg(long)]
        site: Option<String>,
        #[arg(long, conflicts_with = "site")]
        clear_site: bool,
        #[arg(long)]
        year: Option<u16>,
        #[arg(long, conflicts_with = "year")]
        clear_year: bool,
        /// Add a tag (repeatable)
        #[arg(long = "add-tag", value_name = "TAG")]
        add_tags: Vec<String>,
        /// Remove a tag (repeatable); done before --add-tag
        #[arg(long = "remove-tag", value_name = "TAG")]
        remove_tags: Vec<String>,
        /// Show what would change without saving
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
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
            json: false,
        });
        let config = Config::load()?;
        let library = config.resolve_library(cli.library.as_deref())?;
        return browser::run_host(&library);
    }

    let cli = Cli::parse();
    let json = cli.json;
    if let Err(error) = run(cli) {
        if json {
            cli::print_json_error(&error);
        } else {
            eprintln!("Error: {error:#}");
        }
        std::process::exit(1);
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let config = Config::load()?;
    let library = config.resolve_library(cli.library.as_deref())?;
    let json = cli.json;

    if json {
        match &cli.command {
            None => bail!("--json needs a command, e.g. `cairn search --json WORDS`"),
            Some(command) if !command.supports_json() => {
                bail!("--json is not supported by this command yet")
            }
            Some(_) => {}
        }
    }

    match cli.command {
        None => {
            let initial = (!cli.query.is_empty()).then(|| cli.query.join(" "));
            require_terminal_for_tui(initial.as_deref())?;
            let store = open_store(&library)?;
            tui::browse(&config, library, store, initial.as_deref())
        }
        Some(Command::Libraries) => cmd_libraries(&config, &library, json),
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
                Command::Search { query, limit } => {
                    cmd_search(&store, &query.join(" "), limit, json)
                }
                Command::List { tags, limit } => cmd_list(&store, &tags, limit, json),
                Command::Show { bookmark, article } => cmd_show(&store, &bookmark, article, json),
                Command::Update {
                    bookmark,
                    title,
                    url,
                    description,
                    clear_description,
                    authors,
                    clear_authors,
                    site,
                    clear_site,
                    year,
                    clear_year,
                    add_tags,
                    remove_tags,
                    dry_run,
                } => {
                    let edits = cli::Edits {
                        url,
                        title,
                        description,
                        clear_description,
                        authors,
                        clear_authors,
                        site,
                        clear_site,
                        year,
                        clear_year,
                        add_tags,
                        remove_tags,
                    };
                    cmd_update(&mut store, &bookmark, &edits, dry_run, json)
                }
                Command::Add { url } => cmd_add(&mut store, &url, json),
                Command::Import {
                    file,
                    tags,
                    fetch,
                    dry_run,
                } => cmd_import(&mut store, &file, tags, fetch, dry_run),
                Command::Tag { action } => cmd_tag(&mut store, action, json),
                Command::Reindex => {
                    let count = store.rebuild_search()?;
                    println!("Indexed {} bookmarks.", count);
                    Ok(())
                }
                Command::Validate { fix } => validate::run(&mut store, fix),
                Command::Rm { slug, yes } => cmd_rm(&mut store, &slug, yes, json),
                Command::Restore { slug } => {
                    let record = store.restore(&slug)?;
                    if json {
                        return cli::print_json(cli::BookmarkRecord::new(&store, record)?);
                    }
                    println!("Restored: {}", record.bookmark.title);
                    Ok(())
                }
                Command::Trash { action } => cmd_trash(&mut store, action, json),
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

impl Command {
    /// Commands whose output `--json` turns into data. The others print
    /// reports for people and refuse `--json` rather than ignore it.
    fn supports_json(&self) -> bool {
        match self {
            Command::Search { .. }
            | Command::List { .. }
            | Command::Show { .. }
            | Command::Update { .. }
            | Command::Add { .. }
            | Command::Tag { .. }
            | Command::Libraries
            | Command::Rm { .. }
            | Command::Restore { .. } => true,
            Command::Trash { action } => matches!(action, TrashAction::List),
            Command::Import { .. }
            | Command::Migrate { .. }
            | Command::Reindex
            | Command::Validate { .. }
            | Command::Backup { .. }
            | Command::Browser { .. } => false,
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

/// One line per bookmark for people: slug, then title, tab-separated so the
/// slug is easy to cut out.
fn print_record_line(record: &cli::BookmarkRecord) {
    let tags = if record.bookmark.tags.is_empty() {
        String::new()
    } else {
        format!("  [{}]", record.bookmark.tags.join(", "))
    };
    println!("{}\t{}{}", record.slug, record.bookmark.title, tags);
}

fn records(store: &Store, records: Vec<db::Record>) -> Result<Vec<cli::BookmarkRecord>> {
    let with_article = store.ids_with_article()?;
    Ok(records
        .into_iter()
        .map(|r| {
            let has_article = with_article.contains(&r.id);
            cli::BookmarkRecord::from_record(r, has_article)
        })
        .collect())
}

fn cmd_search(store: &Store, query: &str, limit: usize, json: bool) -> Result<()> {
    let mut found = search::find(store, query)?;
    let total = found.len();
    if limit > 0 {
        found.truncate(limit);
    }
    let found = records(store, found)?;
    if json {
        return cli::print_json(json!({ "total": total, "results": found }));
    }
    for record in &found {
        print_record_line(record);
    }
    if found.len() < total {
        eprintln!("({} of {} matches; --limit 0 for all)", found.len(), total);
    } else if total == 0 {
        eprintln!("No bookmarks match.");
    }
    Ok(())
}

fn cmd_list(store: &Store, tags: &[String], limit: Option<usize>, json: bool) -> Result<()> {
    let mut wanted = Vec::new();
    for tag in tags {
        wanted.push(db::normalize_tag(tag).with_context(|| format!("Not a tag: {tag:?}"))?);
    }
    let mut found: Vec<db::Record> = store
        .list()?
        .into_iter()
        .filter(|r| wanted.iter().all(|t| r.bookmark.tags.contains(t)))
        .collect();
    if let Some(limit) = limit {
        found.truncate(limit);
    }
    let found = records(store, found)?;
    if json {
        return cli::print_json(found);
    }
    for record in &found {
        print_record_line(record);
    }
    Ok(())
}

fn cmd_show(store: &Store, wanted: &str, article: bool, json: bool) -> Result<()> {
    let record = cli::find(store, wanted)?;
    let id = record.id;
    let mut record = cli::BookmarkRecord::new(store, record)?;
    if article {
        record.article = store.article(id)?;
    }
    if json {
        return cli::print_json(record);
    }
    let b = &record.bookmark;
    println!("{}", b.title);
    println!("  url:    {}", b.url);
    println!("  slug:   {}", record.slug);
    if let Some(site) = &b.site {
        println!("  site:   {}", site);
    }
    if !b.authors.is_empty() {
        println!("  by:     {}", b.authors.join(", "));
    }
    if let Some(year) = b.year {
        println!("  year:   {}", year);
    }
    if !b.tags.is_empty() {
        println!("  tags:   {}", b.tags.join(", "));
    }
    if let Some(added) = &b.added {
        println!("  added:  {}", added);
    }
    if let Some(description) = &b.description {
        println!("\n{}", description);
    }
    match (&record.article, article, record.has_article) {
        (Some(text), _, _) => println!("\n{}", text.trim_end()),
        (None, true, _) => eprintln!("\n(no saved page text)"),
        (None, false, true) => eprintln!("\n(saved page text: add --article to print it)"),
        (None, false, false) => {}
    }
    Ok(())
}

fn cmd_update(
    store: &mut Store,
    wanted: &str,
    edits: &cli::Edits,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let record = cli::find(store, wanted)?;
    let (updated, warnings) = edits.apply(&record.bookmark)?;
    let changes = cli::changes(&record.bookmark, &updated)?;
    let apply = !dry_run && !changes.is_empty();
    let result = if apply {
        // Saved against the version just read, so a change made meanwhile
        // (in the TUI, the extension) is refused rather than overwritten.
        let saved = store
            .update(record.id, record.version, &updated)
            .map_err(|e| {
                if db::is_stale_write(&e) {
                    anyhow::anyhow!(
                        "{} changed while updating it; run the command again",
                        record.slug
                    )
                } else {
                    e
                }
            })?;
        cli::BookmarkRecord::new(store, saved)?
    } else {
        let mut preview = cli::BookmarkRecord::new(store, record)?;
        preview.bookmark = updated;
        preview
    };

    if json {
        let data = json!({
            "slug": result.slug,
            "changed": !changes.is_empty(),
            "applied": apply,
            "changes": changes,
            "bookmark": result,
        });
        return cli::print_json_with_warnings(data, warnings);
    }
    for warning in &warnings {
        eprintln!("{warning}");
    }
    if changes.is_empty() {
        println!("No changes: {}", result.slug);
        return Ok(());
    }
    let verb = if apply { "Updated" } else { "Would update" };
    println!("{verb} {}:", result.slug);
    let show = |value: &serde_json::Value| match value {
        serde_json::Value::Null => "(none)".to_string(),
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(items) if items.is_empty() => "(none)".to_string(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|i| {
                i.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| i.to_string())
            })
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    };
    for change in &changes {
        println!(
            "  {}: {} → {}",
            change.field,
            show(&change.before),
            show(&change.after)
        );
    }
    if dry_run {
        eprintln!("Dry run: nothing saved.");
    }
    Ok(())
}

fn cmd_add(store: &mut Store, input: &str, json: bool) -> Result<()> {
    let (record, created, warnings) = match capture::capture_url(store, input)? {
        AddResult::Existing(record) => (record, false, Vec::new()),
        AddResult::Created(record) => match capture::enrich_saved_bookmark(store, &record) {
            Ok(enriched) => (enriched, true, Vec::new()),
            Err(error) => {
                let warning = format!("Saved, but fetching the page failed: {error:#}");
                (record, true, vec![warning])
            }
        },
    };
    if json {
        let record = cli::BookmarkRecord::new(store, record)?;
        let data = json!({ "created": created, "bookmark": record });
        return cli::print_json_with_warnings(data, warnings);
    }
    if !created {
        println!(
            "Already saved: {}  ({})",
            record.bookmark.title, record.slug
        );
        return Ok(());
    }
    if warnings.is_empty() {
        println!("Added: {}", record.bookmark.title);
    } else {
        println!("Saved: {}", record.bookmark.url);
        for warning in warnings {
            eprintln!("{warning}");
        }
    }
    println!("  → {}", record.slug);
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

fn cmd_tag(store: &mut Store, action: TagAction, json: bool) -> Result<()> {
    match action {
        TagAction::List => {
            let tags = store.tags()?;
            if json {
                let tags: Vec<_> = tags
                    .iter()
                    .map(|t| json!({ "name": t.name, "count": t.count }))
                    .collect();
                return cli::print_json(tags);
            }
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
            if json {
                return cli::print_json(json!({ "old": old, "new": new, "bookmarks": n }));
            }
            println!("Renamed {} → {} on {} bookmarks.", old, new, n);
        }
    }
    Ok(())
}

fn cmd_rm(store: &mut Store, slug: &str, yes: bool, json: bool) -> Result<()> {
    let record = store
        .get_by_slug(slug)?
        .with_context(|| format!("No bookmark named {}", slug))?;
    if json && !yes {
        bail!("rm --json needs --yes (there is no one to confirm with)");
    }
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
    if json {
        return cli::print_json(json!({ "trashed": slug, "title": record.bookmark.title }));
    }
    println!("Moved to trash: {}", record.bookmark.title);
    println!("  Restore with: cairn restore {}", slug);
    Ok(())
}

fn cmd_trash(store: &mut Store, action: TrashAction, json: bool) -> Result<()> {
    match action {
        TrashAction::List => {
            let trash = store.list_trash()?;
            if json {
                return cli::print_json(records(store, trash)?);
            }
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

fn cmd_libraries(config: &Config, current: &Library, json: bool) -> Result<()> {
    let mut libraries = config.libraries();
    if !libraries.iter().any(|lib| lib.path == current.path) {
        libraries.insert(0, current.clone());
    }
    if json {
        let libraries: Vec<_> = libraries
            .iter()
            .map(|lib| {
                let bookmarks = Store::open_existing(&lib.path).and_then(|s| s.count()).ok();
                json!({
                    "name": lib.name,
                    "path": lib.path,
                    "current": lib.path == current.path,
                    "bookmarks": bookmarks,
                })
            })
            .collect();
        return cli::print_json(libraries);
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
