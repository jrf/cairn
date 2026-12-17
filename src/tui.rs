use std::fs::File;
use std::io::BufWriter;
use std::sync::mpsc;

use anyhow::Result;
use crossterm::ExecutableCommand;
use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::style::ResetColor;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use crate::config::{Config as AppConfig, Library};
use crate::db::{self, AddResult, Record, Store};
use crate::metadata;
use crate::model::Bookmark;
use crate::theme::{self, Theme};
use crate::validate;

#[derive(Clone, Copy, Debug, PartialEq)]
enum SortMode {
    Added,
    Site,
    Title,
    Year,
}

impl SortMode {
    /// The next mode in the `s` cycle. Year is skipped when no bookmark
    /// has one, since it would just repeat the added order.
    fn next(self, any_year: bool) -> Self {
        match self {
            SortMode::Added => SortMode::Site,
            SortMode::Site => SortMode::Title,
            SortMode::Title if any_year => SortMode::Year,
            SortMode::Title | SortMode::Year => SortMode::Added,
        }
    }

    /// Footer label, including the direction.
    fn label(self, reverse: bool) -> &'static str {
        match (self, reverse) {
            (SortMode::Added, false) => "added, newest first",
            (SortMode::Added, true) => "added, oldest first",
            (SortMode::Site, false) => "site A–Z",
            (SortMode::Site, true) => "site Z–A",
            (SortMode::Title, false) => "title A–Z",
            (SortMode::Title, true) => "title Z–A",
            (SortMode::Year, false) => "year, newest first",
            (SortMode::Year, true) => "year, oldest first",
        }
    }
}

/// Site as it should sort: lowercase, without a leading `www.`, so
/// `www.example.com` sits next to `example.com`.
fn site_sort_key(site: Option<&str>) -> String {
    let site = site.unwrap_or("").to_lowercase();
    match site.strip_prefix("www.") {
        Some(rest) => rest.to_string(),
        None => site,
    }
}

/// Order two bookmarks for the browse list. Each mode's natural direction
/// (newest first for dates, A–Z for text) is flipped by `reverse`. Ties
/// fall back to newest-added, then title, so the order is stable.
fn compare_bookmarks(
    a: &Bookmark,
    b: &Bookmark,
    mode: SortMode,
    reverse: bool,
) -> std::cmp::Ordering {
    let added = |x: &Bookmark| x.added.clone().unwrap_or_default();
    let title = |x: &Bookmark| x.title.to_lowercase();
    let newest_first = added(b).cmp(&added(a));
    let primary = match mode {
        SortMode::Added => newest_first,
        SortMode::Site => site_sort_key(a.site.as_deref()).cmp(&site_sort_key(b.site.as_deref())),
        SortMode::Title => title(a).cmp(&title(b)),
        SortMode::Year => b.year.unwrap_or(0).cmp(&a.year.unwrap_or(0)),
    };
    let ordering = primary
        .then(newest_first)
        .then_with(|| title(a).cmp(&title(b)));
    if reverse {
        ordering.reverse()
    } else {
        ordering
    }
}

struct Entry {
    id: i64,
    slug: String,
    version: i64,
    bookmark: Bookmark,
    display: String,
}

pub struct App {
    entries: Vec<Entry>,
    filtered_indices: Vec<usize>,
    filter: String,
    list_state: ListState,
    config: AppConfig,
    library: Library,
    store: Store,
    /// Last seen database change token; a different value means another
    /// program (or this one) wrote, and the list should be reloaded.
    change_token: (i64, u64),
    last_change_check: std::time::Instant,
    theme: Theme,
    /// File of the theme in use: the configured one, or the last one picked
    /// with `T`. Used to open the picker on it.
    theme_path: Option<String>,
    input_mode: InputMode,
    should_quit: bool,
    tag_filter: Option<String>,
    all_tags: Vec<String>,
    tag_popup: Option<TagPopup>,
    theme_popup: Option<ThemePopup>,
    library_popup: Option<LibraryPopup>,
    layout: LayoutMode,
    flash: Option<(String, std::time::Instant)>,
    preview_scroll: u16,
    show_help: bool,
    list_height: usize,
    add_input: Option<String>,
    add_rx: Option<mpsc::Receiver<AddOutcome>>,
    enrich_preview: Option<EnrichPreview>,
    enrich_rx: Option<mpsc::Receiver<Vec<EnrichItem>>>,
    sort_mode: SortMode,
    /// Flip the sort mode's natural direction (`S`).
    sort_reverse: bool,
    validate_popup: Option<ValidatePopup>,
    reader_view: Option<ReaderView>,
    delete_confirm: Option<DeleteConfirm>,
}

struct AddOutcome {
    id: i64,
    result: std::result::Result<String, String>,
}

struct DeleteConfirm {
    id: i64,
    title: String,
    slug: String,
}

struct ReaderView {
    title: String,
    text: String,
    scroll: u16,
}

struct ValidatePopup {
    summary: String,
    issues: Vec<String>,
    scroll: u16,
}

type FieldDiff = (String, String, String);
/// A fetched update for bookmark `id`, computed from `version`.
struct EnrichItem {
    id: i64,
    version: i64,
    updated: Bookmark,
    article: Option<String>,
    diffs: Vec<FieldDiff>,
}

struct EnrichPreview {
    id: i64,
    version: i64,
    updated: Bookmark,
    article: Option<String>,
    diffs: Vec<FieldDiff>,
    scroll: u16,
    batch_queue: Vec<EnrichItem>,
    applied: usize,
    skipped: usize,
}

struct TagPopup {
    filter: String,
    filtered_tags: Vec<String>,
    counts: std::collections::BTreeMap<String, usize>,
    total: usize,
    selected: usize,
    scroll: usize,
    prev_tag_filter: Option<String>,
}

impl TagPopup {
    fn new(all_tags: &[String], entries: &[Entry], current_tag_filter: &Option<String>) -> Self {
        let mut counts = std::collections::BTreeMap::new();
        for e in entries {
            for tag in &e.bookmark.tags {
                *counts.entry(tag.clone()).or_insert(0) += 1;
            }
        }
        let total = entries.len();
        let mut tags = vec!["(all)".to_string()];
        tags.extend(all_tags.iter().cloned());
        Self {
            filter: String::new(),
            filtered_tags: tags,
            counts,
            total,
            selected: 0,
            scroll: 0,
            prev_tag_filter: current_tag_filter.clone(),
        }
    }

    fn rebuild(&mut self, all_tags: &[String]) {
        let mut tags = vec!["(all)".to_string()];
        tags.extend(all_tags.iter().cloned());
        if self.filter.is_empty() {
            self.filtered_tags = tags;
        } else {
            let f = self.filter.to_lowercase();
            self.filtered_tags = tags
                .into_iter()
                .filter(|t| t.to_lowercase().contains(&f))
                .collect();
        }
        if self.selected >= self.filtered_tags.len() {
            self.selected = self.filtered_tags.len().saturating_sub(1);
        }
    }

    fn count_for(&self, tag: &str) -> usize {
        if tag == "(all)" {
            self.total
        } else {
            self.counts.get(tag).copied().unwrap_or(0)
        }
    }

    fn selected_as_filter(&self) -> Option<String> {
        match self.selected_tag() {
            Some("(all)") | None => None,
            Some(t) => Some(t.to_string()),
        }
    }

    fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    fn move_down(&mut self) {
        if !self.filtered_tags.is_empty() {
            self.selected = (self.selected + 1).min(self.filtered_tags.len() - 1);
        }
    }

    fn page_down(&mut self) {
        if !self.filtered_tags.is_empty() {
            self.selected = (self.selected + 20).min(self.filtered_tags.len() - 1);
        }
    }

    fn page_up(&mut self) {
        self.selected = self.selected.saturating_sub(20);
    }

    fn clamp_scroll(&mut self, visible: usize) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + visible {
            self.scroll = self.selected - visible + 1;
        }
    }

    fn selected_tag(&self) -> Option<&str> {
        self.filtered_tags.get(self.selected).map(|s| s.as_str())
    }
}

struct ThemePopup {
    names: Vec<String>,
    paths: Vec<String>,
    filter: String,
    /// Indices into `names` that match `filter`, in catalog order.
    filtered: Vec<usize>,
    /// Position in `filtered`.
    selected: usize,
    /// The theme in use when the picker opened, restored on Esc.
    original: theme::Theme,
    /// Catalog path of that theme, if it is in the catalog.
    original_path: Option<String>,
}

impl ThemePopup {
    /// Open the picker on the theme in use (`current_path`), if the catalog
    /// lists it; otherwise on the first theme.
    fn new(catalog_path: Option<&str>, original: theme::Theme, current_path: Option<&str>) -> Self {
        let (names, paths): (Vec<String>, Vec<String>) =
            theme::catalog_entries(catalog_path).into_iter().unzip();
        let filtered = (0..names.len()).collect();
        let current = current_path.and_then(|current| {
            paths
                .iter()
                .position(|path| theme::same_theme_path(path, current))
        });
        Self {
            original_path: current.map(|i| paths[i].clone()),
            selected: current.unwrap_or(0),
            names,
            paths,
            filter: String::new(),
            filtered,
            original,
        }
    }

    /// Keep names containing every typed word ("night moon" finds
    /// "tokyo night moon"), ignoring case.
    fn rebuild(&mut self) {
        let terms: Vec<String> = self
            .filter
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        self.filtered = self
            .names
            .iter()
            .enumerate()
            .filter(|(_, name)| {
                let name = name.to_lowercase();
                terms.iter().all(|term| name.contains(term))
            })
            .map(|(i, _)| i)
            .collect();
        // With the box cleared again, return to the theme in use.
        self.selected = match (&self.original_path, self.filter.trim().is_empty()) {
            (Some(path), true) => self
                .filtered
                .iter()
                .position(|&i| &self.paths[i] == path)
                .unwrap_or(0),
            _ => 0,
        };
    }

    fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    fn move_down(&mut self) {
        if !self.filtered.is_empty() {
            self.selected = (self.selected + 1).min(self.filtered.len() - 1);
        }
    }

    fn selected_path(&self) -> Option<&str> {
        let index = *self.filtered.get(self.selected)?;
        self.paths.get(index).map(String::as_str)
    }

    /// Width that fits the longest name, the prefix and the hint line.
    fn content_width(&self) -> u16 {
        let longest = self
            .names
            .iter()
            .map(|n| n.chars().count())
            .max()
            .unwrap_or(0);
        (longest + 3).max(THEME_HINT.chars().count()) as u16 + 1
    }
}

const THEME_HINT: &str = " ↑↓ preview  enter select  esc cancel";

struct LibraryPopup {
    libraries: Vec<Library>,
    current: usize,
    selected: usize,
}

impl LibraryPopup {
    fn new(config: &AppConfig, current: &Library) -> Self {
        let mut libraries = config.libraries();
        let current_idx = match libraries.iter().position(|lib| lib.path == current.path) {
            Some(i) => i,
            None => {
                libraries.insert(0, current.clone());
                0
            }
        };
        Self {
            libraries,
            current: current_idx,
            selected: current_idx,
        }
    }

    fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    fn move_down(&mut self) {
        if !self.libraries.is_empty() {
            self.selected = (self.selected + 1).min(self.libraries.len() - 1);
        }
    }

    fn selected_library(&self) -> Option<&Library> {
        self.libraries.get(self.selected)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum LayoutMode {
    Wide,
    Tall,
    Auto,
    /// The list alone, full width, without the preview pane. The default,
    /// as in grimoire.
    Full,
}

impl LayoutMode {
    fn from_config(s: Option<&str>) -> Self {
        match s {
            Some("wide") => Self::Wide,
            Some("tall") => Self::Tall,
            Some("auto") => Self::Auto,
            Some("full" | "list") | None => Self::Full,
            Some(_) => Self::Full,
        }
    }

    /// The `L` key: full → wide → tall → full. Auto first becomes the
    /// layout it currently shows, so the first press always changes it.
    fn next(self, width: u16, height: u16) -> Self {
        let current = match self.resolve(width, height) {
            ResolvedLayout::Wide => Self::Wide,
            ResolvedLayout::Tall => Self::Tall,
            ResolvedLayout::Full => Self::Full,
        };
        match current {
            Self::Wide => Self::Tall,
            Self::Tall => Self::Full,
            Self::Full | Self::Auto => Self::Wide,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Wide => "wide",
            Self::Tall => "tall",
            Self::Auto => "auto",
            Self::Full => "full",
        }
    }

    fn resolve(self, width: u16, height: u16) -> ResolvedLayout {
        match self {
            Self::Wide => ResolvedLayout::Wide,
            Self::Tall => ResolvedLayout::Tall,
            Self::Full => ResolvedLayout::Full,
            Self::Auto => {
                if width as u32 >= height as u32 * 2 {
                    ResolvedLayout::Wide
                } else {
                    ResolvedLayout::Tall
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ResolvedLayout {
    Wide,
    Tall,
    Full,
}

#[derive(Clone, Copy, PartialEq)]
enum InputMode {
    Browse,
    Search,
}

pub fn browse(
    config: &AppConfig,
    library: Library,
    store: Store,
    initial_query: Option<&str>,
) -> Result<()> {
    let app = App::new(config, library, store, initial_query)?;
    run_app(app)
}

fn run_app(mut app: App) -> Result<()> {
    let tty = File::options().read(true).write(true).open("/dev/tty")?;
    let mut tty_ctl = tty.try_clone()?;

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = terminal::disable_raw_mode();
        if let Ok(mut f) = File::options().write(true).open("/dev/tty") {
            let _ = f.execute(LeaveAlternateScreen);
            let _ = f.execute(ResetColor);
            let _ = f.execute(Show);
        }
        prev_hook(info);
    }));

    tty_ctl.execute(EnterAlternateScreen)?;
    terminal::enable_raw_mode()?;

    let backend = CrosstermBackend::new(BufWriter::new(tty.try_clone()?));
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let result = run_event_loop(&mut terminal, &mut app, &mut tty_ctl);

    terminal::disable_raw_mode()?;
    tty_ctl.execute(LeaveAlternateScreen)?;
    tty_ctl.execute(ResetColor)?;
    tty_ctl.execute(Show)?;

    result
}

type Term = Terminal<CrosstermBackend<BufWriter<File>>>;

fn run_event_loop(terminal: &mut Term, app: &mut App, tty_ctl: &mut File) -> Result<()> {
    loop {
        terminal.draw(|f| draw(f, app))?;

        if app.should_quit {
            return Ok(());
        }

        if let Some(ref rx) = app.add_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    app.add_rx = None;
                    app.reload_entries();
                    app.jump_to_id(outcome.id);
                    let message = match outcome.result {
                        Ok(title) => format!("Added: {}", title),
                        Err(error) => format!("Saved; metadata fetch failed: {}", error),
                    };
                    app.flash = Some((message, std::time::Instant::now()));
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    app.add_rx = None;
                    app.flash = Some((
                        "Saved; metadata worker stopped".to_string(),
                        std::time::Instant::now(),
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(ref rx) = app.enrich_rx {
            match rx.try_recv() {
                Ok(items) => {
                    app.enrich_rx = None;
                    if items.is_empty() {
                        app.flash =
                            Some(("Nothing to enrich".to_string(), std::time::Instant::now()));
                    } else {
                        app.advance_enrich_queue(items, 0, 0);
                    }
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    app.enrich_rx = None;
                    app.flash = Some(("Enrich failed".to_string(), std::time::Instant::now()));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        app.poll_external_changes();

        // Wake at least once a second so writes by other programs show up.
        let timeout = if app.flash.is_some() || app.add_rx.is_some() || app.enrich_rx.is_some() {
            std::time::Duration::from_millis(100)
        } else {
            std::time::Duration::from_secs(1)
        };
        if !event::poll(timeout)? {
            if app.add_rx.is_some() {
                app.flash = Some((
                    "Saved; fetching metadata...".to_string(),
                    std::time::Instant::now(),
                ));
            } else if app.enrich_rx.is_some() {
                app.flash = Some(("Fetching...".to_string(), std::time::Instant::now()));
            } else if app.flash_message().is_none() {
                app.flash = None;
            }
            continue;
        }
        if let Event::Key(key) = event::read()? {
            if app.show_help {
                app.show_help = false;
                continue;
            }

            if let Some(ref mut rv) = app.reader_view {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        app.reader_view = None;
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        rv.scroll = rv.scroll.saturating_add(1);
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        rv.scroll = rv.scroll.saturating_sub(1);
                    }
                    KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        rv.scroll = rv.scroll.saturating_add(10);
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        rv.scroll = rv.scroll.saturating_sub(10);
                    }
                    KeyCode::Char(' ') => {
                        rv.scroll = rv.scroll.saturating_add(20);
                    }
                    KeyCode::Char('g') => {
                        rv.scroll = 0;
                    }
                    _ => {}
                }
                continue;
            }

            if let Some(ref mut vp) = app.validate_popup {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                        app.validate_popup = None;
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        vp.scroll = vp.scroll.saturating_add(1);
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        vp.scroll = vp.scroll.saturating_sub(1);
                    }
                    KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        vp.scroll = vp.scroll.saturating_add(10);
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        vp.scroll = vp.scroll.saturating_sub(10);
                    }
                    _ => {}
                }
                continue;
            }

            if app.delete_confirm.is_some() {
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                        app.confirm_delete();
                    }
                    _ => {
                        app.delete_confirm = None;
                    }
                }
                continue;
            }

            if app.add_input.is_some() {
                match key.code {
                    KeyCode::Esc => {
                        app.add_input = None;
                    }
                    KeyCode::Enter => {
                        app.submit_add();
                    }
                    KeyCode::Tab => {
                        if let Some(text) = app.add_input.take() {
                            app.filter = text;
                            app.rebuild_filter();
                        }
                        app.input_mode = InputMode::Search;
                    }
                    KeyCode::Char('a')
                        if key.modifiers.contains(KeyModifiers::ALT)
                            || key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        if let Some(text) = app.add_input.take() {
                            app.filter = text;
                            app.rebuild_filter();
                        }
                        app.input_mode = InputMode::Search;
                    }
                    KeyCode::Backspace => {
                        if let Some(ref mut s) = app.add_input {
                            s.pop();
                        }
                    }
                    KeyCode::Char(c)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        if let Some(ref mut s) = app.add_input {
                            s.push(c);
                        }
                    }
                    _ => {}
                }
                continue;
            }

            if app.enrich_preview.is_some() {
                match key.code {
                    KeyCode::Enter | KeyCode::Char('y') => {
                        app.apply_enrich();
                    }
                    KeyCode::Char('n') | KeyCode::Char('s') => {
                        app.skip_enrich();
                    }
                    KeyCode::Esc | KeyCode::Char('q') => {
                        app.finish_enrich();
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        if let Some(ref mut ep) = app.enrich_preview {
                            ep.scroll = ep.scroll.saturating_add(1);
                        }
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        if let Some(ref mut ep) = app.enrich_preview {
                            ep.scroll = ep.scroll.saturating_sub(1);
                        }
                    }
                    _ => {}
                }
                continue;
            }

            if app.tag_popup.is_some() {
                match (key.code, key.modifiers) {
                    (KeyCode::Esc, _) => {
                        let prev = app.tag_popup.as_ref().unwrap().prev_tag_filter.clone();
                        app.tag_popup = None;
                        app.tag_filter = prev;
                        app.rebuild_filter();
                    }
                    (KeyCode::Up, _) => {
                        app.tag_popup.as_mut().unwrap().move_up();
                        app.tag_filter = app.tag_popup.as_ref().unwrap().selected_as_filter();
                        app.rebuild_filter();
                    }
                    (KeyCode::Down, _) => {
                        app.tag_popup.as_mut().unwrap().move_down();
                        app.tag_filter = app.tag_popup.as_ref().unwrap().selected_as_filter();
                        app.rebuild_filter();
                    }
                    (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
                        app.tag_popup.as_mut().unwrap().page_down();
                        app.tag_filter = app.tag_popup.as_ref().unwrap().selected_as_filter();
                        app.rebuild_filter();
                    }
                    (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
                        app.tag_popup.as_mut().unwrap().page_up();
                        app.tag_filter = app.tag_popup.as_ref().unwrap().selected_as_filter();
                        app.rebuild_filter();
                    }
                    (KeyCode::Backspace, _) => {
                        let popup = app.tag_popup.as_mut().unwrap();
                        popup.filter.pop();
                        popup.rebuild(&app.all_tags);
                        app.tag_filter = app.tag_popup.as_ref().unwrap().selected_as_filter();
                        app.rebuild_filter();
                    }
                    (KeyCode::Char(c), _) => {
                        let popup = app.tag_popup.as_mut().unwrap();
                        popup.filter.push(c);
                        popup.rebuild(&app.all_tags);
                        app.tag_filter = app.tag_popup.as_ref().unwrap().selected_as_filter();
                        app.rebuild_filter();
                    }
                    (KeyCode::Enter, _) => {
                        app.tag_popup = None;
                    }
                    _ => {}
                }
                continue;
            }

            if app.library_popup.is_some() {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        app.library_popup = None;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        app.library_popup.as_mut().unwrap().move_up();
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        app.library_popup.as_mut().unwrap().move_down();
                    }
                    KeyCode::Enter => {
                        let popup = app.library_popup.take().unwrap();
                        if let Some(library) = popup.selected_library() {
                            app.switch_library(library.clone());
                        }
                    }
                    _ => {}
                }
                continue;
            }

            if let Some(popup) = app.theme_popup.as_mut() {
                // Typing filters, so moving uses the arrows (or Ctrl-p/Ctrl-n).
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Esc => {
                        app.theme = popup.original;
                        app.theme_popup = None;
                        continue;
                    }
                    KeyCode::Enter => {
                        if let Some(path) = popup.selected_path() {
                            app.theme_path = Some(path.to_string());
                        }
                        app.theme_popup = None;
                        continue;
                    }
                    KeyCode::Up => popup.move_up(),
                    KeyCode::Char('p') if ctrl => popup.move_up(),
                    KeyCode::Down => popup.move_down(),
                    KeyCode::Char('n') if ctrl => popup.move_down(),
                    KeyCode::Backspace => {
                        popup.filter.pop();
                        popup.rebuild();
                    }
                    KeyCode::Char(c) if !ctrl => {
                        popup.filter.push(c);
                        popup.rebuild();
                    }
                    _ => continue,
                }
                // Preview the highlighted theme; with no match, show the
                // original rather than whatever was last highlighted.
                app.theme = match popup.selected_path() {
                    Some(path) => theme::load_theme(Some(path)),
                    None => popup.original,
                };
                continue;
            }

            match app.input_mode {
                InputMode::Search => match (key.code, key.modifiers) {
                    (KeyCode::Esc, _) => {
                        app.input_mode = InputMode::Browse;
                    }
                    (KeyCode::Char('c'), KeyModifiers::CONTROL) => app.should_quit = true,

                    (KeyCode::Char('a'), KeyModifiers::ALT)
                    | (KeyCode::Char('a'), KeyModifiers::CONTROL)
                    | (KeyCode::Tab, _) => {
                        app.add_input = Some(app.filter.clone());
                        app.filter.clear();
                        app.rebuild_filter();
                        app.input_mode = InputMode::Browse;
                    }

                    (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                        app.filter.push(c);
                        app.rebuild_filter();
                    }
                    (KeyCode::Backspace, _) => app.search_backspace(),
                    (KeyCode::Up, _)
                    | (KeyCode::Char('p'), KeyModifiers::CONTROL)
                    | (KeyCode::Char('k'), KeyModifiers::CONTROL) => app.move_up(),
                    (KeyCode::Down, _)
                    | (KeyCode::Char('n'), KeyModifiers::CONTROL)
                    | (KeyCode::Char('j'), KeyModifiers::CONTROL) => app.move_down(),
                    (KeyCode::Char('d'), KeyModifiers::CONTROL) => app.half_page_down(),
                    (KeyCode::Char('u'), KeyModifiers::CONTROL) => app.half_page_up(),
                    (KeyCode::Char('f'), KeyModifiers::CONTROL) => app.page_down(),
                    (KeyCode::Char('b'), KeyModifiers::CONTROL) => app.page_up(),
                    (KeyCode::Char('t'), KeyModifiers::CONTROL) => {
                        app.tag_popup =
                            Some(TagPopup::new(&app.all_tags, &app.entries, &app.tag_filter));
                    }
                    (KeyCode::Enter, _) => {
                        app.input_mode = InputMode::Browse;
                    }
                    _ => {}
                },
                InputMode::Browse => match (key.code, key.modifiers) {
                    (KeyCode::Esc, _) | (KeyCode::Char('q'), KeyModifiers::NONE) => {
                        app.should_quit = true;
                    }
                    (KeyCode::Char('c'), KeyModifiers::CONTROL) => app.should_quit = true,
                    (KeyCode::Char('/'), KeyModifiers::NONE)
                    | (KeyCode::Char('i'), KeyModifiers::NONE) => {
                        app.input_mode = InputMode::Search;
                    }
                    (KeyCode::Char('j'), KeyModifiers::NONE)
                    | (KeyCode::Down, _)
                    | (KeyCode::Char('n'), KeyModifiers::CONTROL)
                    | (KeyCode::Char('j'), KeyModifiers::CONTROL) => app.move_down(),
                    (KeyCode::Char('k'), KeyModifiers::NONE)
                    | (KeyCode::Up, _)
                    | (KeyCode::Char('p'), KeyModifiers::CONTROL)
                    | (KeyCode::Char('k'), KeyModifiers::CONTROL) => app.move_up(),
                    (KeyCode::Char('d'), KeyModifiers::CONTROL) => app.half_page_down(),
                    (KeyCode::Char('u'), KeyModifiers::CONTROL) => app.half_page_up(),
                    (KeyCode::Char('f'), KeyModifiers::CONTROL) => app.page_down(),
                    (KeyCode::Char('b'), KeyModifiers::CONTROL) => app.page_up(),
                    (KeyCode::Char('g'), KeyModifiers::NONE) => app.move_to_top(),
                    (KeyCode::Char('G'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.move_to_bottom();
                    }
                    (KeyCode::Char('t'), KeyModifiers::NONE) => {
                        app.tag_popup =
                            Some(TagPopup::new(&app.all_tags, &app.entries, &app.tag_filter));
                    }
                    (KeyCode::Char('w'), KeyModifiers::NONE) => {
                        app.action_library_popup();
                    }
                    (KeyCode::Char('L'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        let size = terminal.size()?;
                        app.layout = app.layout.next(size.width, size.height);
                        app.flash = Some((
                            format!("Layout: {}", app.layout.label()),
                            std::time::Instant::now(),
                        ));
                    }
                    (KeyCode::Char('T'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.theme_popup = Some(ThemePopup::new(
                            app.config.theme_catalog.as_deref(),
                            app.theme,
                            app.theme_path.as_deref(),
                        ));
                    }
                    (KeyCode::Char('c'), KeyModifiers::NONE) => {
                        app.filter.clear();
                        app.tag_filter = None;
                        app.rebuild_filter();
                    }
                    (KeyCode::Backspace, _) => app.search_backspace(),
                    (KeyCode::Enter, _) => {
                        app.action_open();
                    }
                    (KeyCode::Char('e'), KeyModifiers::NONE) => {
                        app.action_edit(terminal, tty_ctl)?;
                    }
                    (KeyCode::Char('y'), KeyModifiers::NONE) => {
                        app.action_copy_url();
                    }
                    (KeyCode::Char('Y'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.action_copy_markdown();
                    }
                    (KeyCode::Char('a'), KeyModifiers::NONE) => {
                        if app.add_rx.is_none() {
                            app.add_input = Some(String::new());
                        } else {
                            app.flash = Some((
                                "A bookmark is still being enriched".to_string(),
                                std::time::Instant::now(),
                            ));
                        }
                    }
                    (KeyCode::Char('r'), KeyModifiers::NONE) => {
                        app.action_enrich_selected();
                    }
                    (KeyCode::Char('R'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.action_enrich_all();
                    }
                    (KeyCode::Char('d'), KeyModifiers::NONE) => {
                        run_dedup(terminal, app)?;
                    }
                    (KeyCode::Char('D'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.action_delete_prompt();
                    }
                    (KeyCode::Char('I'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.action_reindex();
                    }
                    (KeyCode::Char('V'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.action_validate();
                    }
                    (KeyCode::Char('s'), KeyModifiers::NONE) => {
                        let any_year = app.entries.iter().any(|e| e.bookmark.year.is_some());
                        app.sort_mode = app.sort_mode.next(any_year);
                        app.sort_reverse = false;
                        app.resort();
                    }
                    (KeyCode::Char('S'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.sort_reverse = !app.sort_reverse;
                        app.resort();
                    }
                    (KeyCode::Char('J'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.preview_scroll = app.preview_scroll.saturating_add(3);
                    }
                    (KeyCode::Char('K'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                        app.preview_scroll = app.preview_scroll.saturating_sub(3);
                    }
                    (KeyCode::Char('?'), _) => {
                        app.show_help = true;
                    }
                    (KeyCode::Char(' '), _) => {
                        app.action_open_reader();
                    }
                    _ => {}
                },
            }
        }
    }
}

impl App {
    fn new(
        config: &AppConfig,
        library: Library,
        store: Store,
        initial_query: Option<&str>,
    ) -> Result<Self> {
        let entries: Vec<Entry> = store.list()?.into_iter().map(make_entry).collect();
        let change_token = store.change_token()?;

        let filter = initial_query.unwrap_or("").to_string();
        let filtered_indices: Vec<usize> = (0..entries.len()).collect();

        let theme = theme::load_theme(config.theme.as_deref());

        let mut tag_set = std::collections::BTreeSet::new();
        for e in &entries {
            for tag in &e.bookmark.tags {
                tag_set.insert(tag.clone());
            }
        }
        let all_tags: Vec<String> = tag_set.into_iter().collect();

        let mut app = App {
            entries,
            filtered_indices,
            filter,
            list_state: ListState::default(),
            config: config.clone(),
            library,
            store,
            change_token,
            last_change_check: std::time::Instant::now(),
            theme,
            theme_path: config.theme.clone(),
            input_mode: InputMode::Browse,
            should_quit: false,
            tag_filter: None,
            all_tags,
            tag_popup: None,
            theme_popup: None,
            library_popup: None,
            layout: LayoutMode::from_config(config.layout.as_deref()),
            flash: None,
            preview_scroll: 0,
            show_help: false,
            list_height: 20,
            add_input: None,
            add_rx: None,
            enrich_preview: None,
            enrich_rx: None,
            sort_mode: SortMode::Added,
            sort_reverse: false,
            validate_popup: None,
            reader_view: None,
            delete_confirm: None,
        };

        app.rebuild_filter();
        if !app.filtered_indices.is_empty() {
            app.list_state.select(Some(0));
        }

        Ok(app)
    }

    /// Backspace in the search bar, which shows `[tag] text`: delete the
    /// last character of the text, and once the text is empty, the tag.
    fn search_backspace(&mut self) {
        if self.filter.pop().is_none() && self.tag_filter.take().is_none() {
            return;
        }
        self.rebuild_filter();
    }

    fn rebuild_filter(&mut self) {
        let tag_filtered: Vec<usize> = if let Some(ref tag) = self.tag_filter {
            self.entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.bookmark.tags.iter().any(|t| t == tag))
                .map(|(i, _)| i)
                .collect()
        } else {
            (0..self.entries.len()).collect()
        };

        if self.filter.is_empty() {
            self.filtered_indices = tag_filtered;
            self.apply_sort();
        } else {
            let fts_ids = self.store.search(&self.filter).unwrap_or_default();
            let ids: Vec<i64> = self.entries.iter().map(|e| e.id).collect();
            let displays: Vec<String> = self.entries.iter().map(|e| e.display.clone()).collect();
            let ordered =
                crate::search::rank(&self.filter, tag_filtered, &ids, &displays, &fts_ids);
            self.filtered_indices = ordered;
        }

        if self.filtered_indices.is_empty() {
            self.list_state.select(None);
        } else {
            self.list_state.select(Some(0));
        }
        self.preview_scroll = 0;
    }

    fn apply_sort(&mut self) {
        let entries = &self.entries;
        let (mode, reverse) = (self.sort_mode, self.sort_reverse);
        self.filtered_indices.sort_by(|&a, &b| {
            compare_bookmarks(&entries[a].bookmark, &entries[b].bookmark, mode, reverse)
        });
    }

    /// Re-apply the sort after `s`/`S`, keeping the selected bookmark
    /// selected. The footer shows the active sort. Search results stay
    /// ranked by relevance; the new order takes effect once the search is
    /// cleared, which the flash says, since the footer hides it then.
    fn resort(&mut self) {
        if !self.filter.is_empty() {
            self.flash = Some((
                format!(
                    "Sort: {} (after search; results are ranked by match)",
                    self.sort_mode.label(self.sort_reverse)
                ),
                std::time::Instant::now(),
            ));
            return;
        }
        let selected_id = self.selected_entry().map(|e| e.id);
        self.rebuild_filter();
        if let Some(id) = selected_id {
            self.jump_to_id(id);
        }
    }

    fn selected_entry(&self) -> Option<&Entry> {
        let selected = self.list_state.selected()?;
        let &idx = self.filtered_indices.get(selected)?;
        self.entries.get(idx)
    }

    fn move_up(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let i = match self.list_state.selected() {
            Some(0) | None => 0,
            Some(i) => i - 1,
        };
        self.list_state.select(Some(i));
        self.preview_scroll = 0;
    }

    fn move_down(&mut self) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let i = match self.list_state.selected() {
            Some(i) if i >= self.filtered_indices.len() - 1 => self.filtered_indices.len() - 1,
            Some(i) => i + 1,
            None => 0,
        };
        self.list_state.select(Some(i));
        self.preview_scroll = 0;
    }

    fn scroll_up(&mut self, lines: usize) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let i = self.list_state.selected().unwrap_or(0);
        self.list_state.select(Some(i.saturating_sub(lines)));
        self.preview_scroll = 0;
    }

    fn scroll_down(&mut self, lines: usize) {
        if self.filtered_indices.is_empty() {
            return;
        }
        let i = self.list_state.selected().unwrap_or(0);
        let max = self.filtered_indices.len() - 1;
        self.list_state.select(Some((i + lines).min(max)));
        self.preview_scroll = 0;
    }

    fn half_page_up(&mut self) {
        self.scroll_up(self.list_height / 2);
    }

    fn half_page_down(&mut self) {
        self.scroll_down(self.list_height / 2);
    }

    fn page_up(&mut self) {
        self.scroll_up(self.list_height);
    }

    fn page_down(&mut self) {
        self.scroll_down(self.list_height);
    }

    fn move_to_top(&mut self) {
        if !self.filtered_indices.is_empty() {
            self.list_state.select(Some(0));
            self.preview_scroll = 0;
        }
    }

    fn move_to_bottom(&mut self) {
        if !self.filtered_indices.is_empty() {
            self.list_state
                .select(Some(self.filtered_indices.len() - 1));
            self.preview_scroll = 0;
        }
    }

    fn action_open(&mut self) {
        let entry = match self.selected_entry() {
            Some(e) => e,
            None => return,
        };
        let url = entry.bookmark.url.clone();
        if url.is_empty() {
            self.flash = Some(("No URL".to_string(), std::time::Instant::now()));
            return;
        }
        match std::process::Command::new(self.config.browser())
            .arg(&url)
            .spawn()
        {
            Ok(_) => {
                self.flash = Some(("Opened in browser".to_string(), std::time::Instant::now()))
            }
            Err(e) => self.flash = Some((format!("Error: {}", e), std::time::Instant::now())),
        }
    }

    fn action_open_reader(&mut self) {
        let entry = match self.selected_entry() {
            Some(e) => e,
            None => return,
        };
        let title = entry.bookmark.title.clone();
        match self.store.article(entry.id) {
            Ok(Some(text)) => {
                self.reader_view = Some(ReaderView {
                    title,
                    text,
                    scroll: 0,
                });
            }
            _ => {
                self.flash = Some((
                    "No article text saved".to_string(),
                    std::time::Instant::now(),
                ));
            }
        }
    }

    fn action_delete_prompt(&mut self) {
        let selected = match self.list_state.selected() {
            Some(s) => s,
            None => return,
        };
        let idx = match self.filtered_indices.get(selected) {
            Some(&i) => i,
            None => return,
        };
        let entry = &self.entries[idx];
        self.delete_confirm = Some(DeleteConfirm {
            id: entry.id,
            title: entry.bookmark.title.clone(),
            slug: entry.slug.clone(),
        });
    }

    fn confirm_delete(&mut self) {
        let confirm = match self.delete_confirm.take() {
            Some(c) => c,
            None => return,
        };
        match self.store.trash(confirm.id) {
            Ok(()) => {
                let tag_before = self.tag_filter.clone();
                self.reload_entries();
                let visible = self.filtered_indices.len();
                if visible == 0 {
                    self.list_state.select(None);
                } else {
                    let pos = self.list_state.selected().unwrap_or(0).min(visible - 1);
                    self.list_state.select(Some(pos));
                }
                let mut message = format!(
                    "Moved to trash: {}  (cairn restore {})",
                    confirm.title, confirm.slug
                );
                if let Some(tag) = tag_before.filter(|_| self.tag_filter.is_none()) {
                    message.push_str(&format!("; [{tag}] is empty, filter cleared"));
                }
                self.flash = Some((message, std::time::Instant::now()));
            }
            Err(e) => {
                self.flash = Some((format!("Delete failed: {}", e), std::time::Instant::now()));
            }
        }
    }

    /// Edit the selected bookmark as TOML in `$EDITOR`.
    ///
    /// The edit is saved with the version it started from, so if another
    /// program changed the bookmark meanwhile, the save is refused (and the
    /// edited text is kept in a file so nothing is lost).
    fn action_edit(&mut self, terminal: &mut Term, tty_ctl: &mut File) -> Result<()> {
        let Some(entry) = self.selected_entry() else {
            return Ok(());
        };
        let (id, version, slug) = (entry.id, entry.version, entry.slug.clone());
        let original = metadata::to_toml(&entry.bookmark)?;

        let path = std::env::temp_dir().join(format!("cairn-{}-{}.toml", std::process::id(), slug));
        std::fs::write(&path, &original)?;

        terminal::disable_raw_mode()?;
        tty_ctl.execute(LeaveAlternateScreen)?;
        let status = std::process::Command::new(self.config.editor())
            .arg(&path)
            .status();
        tty_ctl.execute(EnterAlternateScreen)?;
        terminal::enable_raw_mode()?;
        terminal.clear()?;

        let edited = std::fs::read_to_string(&path).unwrap_or_default();
        let outcome = match status {
            Err(e) => Err(format!("Could not start editor: {}", e)),
            Ok(_) if edited == original => Ok("No changes".to_string()),
            Ok(_) => match metadata::from_toml(&edited) {
                Err(e) => Err(format!("Invalid TOML, not saved: {}", e)),
                Ok(bookmark) => match crate::urls::normalize(&bookmark.url) {
                    Err(e) => Err(format!("Not saved: {}", e)),
                    Ok(_) => match self.store.update(id, version, &bookmark) {
                        Ok(_) => Ok("Saved".to_string()),
                        Err(e) => Err(format!("Not saved: {}", e)),
                    },
                },
            },
        };

        match outcome {
            Ok(message) => {
                let _ = std::fs::remove_file(&path);
                self.flash = Some((message, std::time::Instant::now()));
            }
            Err(message) => {
                // Keep the user's text so the edit is not lost.
                self.flash = Some((
                    format!("{} (your edit is in {})", message, path.display()),
                    std::time::Instant::now(),
                ));
            }
        }
        self.reload_entries();
        self.jump_to_id(id);
        Ok(())
    }

    fn action_copy_url(&mut self) {
        let entry = match self.selected_entry() {
            Some(e) => e,
            None => return,
        };
        let url = entry.bookmark.url.clone();
        if url.is_empty() {
            self.flash = Some(("No URL".to_string(), std::time::Instant::now()));
            return;
        }
        if pipe_to_pbcopy(&url).is_ok() {
            self.flash = Some(("Copied URL".to_string(), std::time::Instant::now()));
        } else {
            self.flash = Some(("Copy failed".to_string(), std::time::Instant::now()));
        }
    }

    fn action_copy_markdown(&mut self) {
        let entry = match self.selected_entry() {
            Some(e) => e,
            None => return,
        };
        let b = &entry.bookmark;
        if b.url.is_empty() {
            self.flash = Some(("No URL".to_string(), std::time::Instant::now()));
            return;
        }
        let title = if b.title.is_empty() {
            b.url.as_str()
        } else {
            b.title.as_str()
        };
        let md = format!("[{}]({})", title, b.url);
        if pipe_to_pbcopy(&md).is_ok() {
            self.flash = Some(("Copied markdown".to_string(), std::time::Instant::now()));
        } else {
            self.flash = Some(("Copy failed".to_string(), std::time::Instant::now()));
        }
    }

    fn flash_message(&self) -> Option<&str> {
        self.flash.as_ref().and_then(|(msg, t)| {
            if t.elapsed().as_secs() < 2 {
                Some(msg.as_str())
            } else {
                None
            }
        })
    }

    fn submit_add(&mut self) {
        if self.add_rx.is_some() {
            self.flash = Some((
                "A bookmark is still being enriched".to_string(),
                std::time::Instant::now(),
            ));
            return;
        }
        let input = match self.add_input.take() {
            Some(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => {
                self.add_input = None;
                return;
            }
        };

        match crate::capture::capture_url(&mut self.store, &input) {
            Ok(AddResult::Existing(record)) => {
                self.filter.clear();
                self.tag_filter = None;
                self.reload_entries();
                self.jump_to_id(record.id);
                self.flash = Some((
                    format!("Already saved: {}", record.bookmark.title),
                    std::time::Instant::now(),
                ));
            }
            Ok(AddResult::Created(record)) => {
                let id = record.id;
                self.filter.clear();
                self.tag_filter = None;
                self.reload_entries();
                self.jump_to_id(id);
                self.flash = Some((
                    "Saved; fetching metadata...".to_string(),
                    std::time::Instant::now(),
                ));

                // The worker opens its own connection: SQLite serializes
                // its write with ours, and the version check protects any
                // edit made while the fetch was in flight.
                let (tx, rx) = mpsc::channel();
                self.add_rx = Some(rx);
                let path = self.library.path.clone();
                std::thread::spawn(move || {
                    let result = Store::open(&path)
                        .and_then(|mut store| {
                            crate::capture::enrich_saved_bookmark(&mut store, &record)
                        })
                        .map(|saved| saved.bookmark.title)
                        .map_err(|error| error.to_string());
                    let _ = tx.send(AddOutcome { id, result });
                });
            }
            Err(error) => {
                self.flash = Some((format!("Add failed: {}", error), std::time::Instant::now()));
            }
        }
    }

    fn action_reindex(&mut self) {
        let message = match self.store.rebuild_search() {
            Ok(count) => format!("Reindexed {} bookmarks", count),
            Err(error) => format!("Reindex error: {}", error),
        };
        self.flash = Some((message, std::time::Instant::now()));
        self.reload_entries();
    }

    fn action_validate(&mut self) {
        match validate::validate(&mut self.store, false) {
            Ok(result) => {
                self.validate_popup = Some(ValidatePopup {
                    summary: result.summary(),
                    issues: result.issues,
                    scroll: 0,
                });
            }
            Err(e) => {
                self.flash = Some((format!("Validate error: {}", e), std::time::Instant::now()));
            }
        }
    }

    fn action_library_popup(&mut self) {
        let popup = LibraryPopup::new(&self.config, &self.library);
        if popup.libraries.len() < 2 {
            self.flash = Some((
                "No other libraries; add [libraries] to config.toml".to_string(),
                std::time::Instant::now(),
            ));
            return;
        }
        self.library_popup = Some(popup);
    }

    /// Switch the session to another library, resetting library-specific state.
    fn switch_library(&mut self, library: Library) {
        if library.path == self.library.path {
            return;
        }
        // Background workers hold entry indices and paths from the current
        // library; switching underneath them would apply results to the
        // wrong bookmarks.
        if self.add_rx.is_some() || self.enrich_rx.is_some() || self.enrich_preview.is_some() {
            self.flash = Some((
                "Wait for the current fetch to finish before switching".to_string(),
                std::time::Instant::now(),
            ));
            return;
        }

        let store = match Store::open(&library.path) {
            Ok(store) => store,
            Err(error) => {
                self.flash = Some((
                    format!("Cannot open {}: {}", library.label(), error),
                    std::time::Instant::now(),
                ));
                return;
            }
        };
        self.library = library;
        self.store = store;
        self.filter.clear();
        self.tag_filter = None;
        self.add_input = None;
        self.delete_confirm = None;
        self.reader_view = None;
        self.validate_popup = None;
        self.preview_scroll = 0;
        self.input_mode = InputMode::Browse;
        self.reload_entries();
        self.list_state
            .select((!self.filtered_indices.is_empty()).then_some(0));
        self.flash = Some((
            format!(
                "Library: {} ({} bookmarks)",
                self.library.label(),
                self.entries.len()
            ),
            std::time::Instant::now(),
        ));
    }

    /// Re-read the list if another program wrote to the database.
    fn poll_external_changes(&mut self) {
        if self.last_change_check.elapsed() < std::time::Duration::from_millis(900) {
            return;
        }
        self.last_change_check = std::time::Instant::now();
        // Don't pull the list out from under a modal interaction.
        if self.delete_confirm.is_some() || self.add_input.is_some() {
            return;
        }
        if let Ok(token) = self.store.change_token()
            && token != self.change_token
        {
            let selected_id = self.selected_entry().map(|e| e.id);
            self.reload_entries();
            if let Some(id) = selected_id {
                self.jump_to_id(id);
            }
        }
    }

    /// Reload entries from the database, keeping filters.
    fn reload_entries(&mut self) {
        match self.store.list() {
            Ok(records) => {
                self.entries = records.into_iter().map(make_entry).collect();
            }
            Err(error) => {
                self.flash = Some((
                    format!("Could not read library: {}", error),
                    std::time::Instant::now(),
                ));
                return;
            }
        }
        if let Ok(token) = self.store.change_token() {
            self.change_token = token;
        }

        let mut tag_set = std::collections::BTreeSet::new();
        for e in &self.entries {
            for tag in &e.bookmark.tags {
                tag_set.insert(tag.clone());
            }
        }
        self.all_tags = tag_set.into_iter().collect();
        // A tag exists only while a bookmark has it. If the filtered tag's
        // last bookmark was deleted or retagged (here or elsewhere), drop
        // the filter rather than leave an empty list behind a tag that is
        // no longer in the tag list.
        if let Some(tag) = &self.tag_filter
            && !self.all_tags.contains(tag)
        {
            self.flash = Some((
                format!("No bookmarks left in [{}]; tag filter cleared", tag),
                std::time::Instant::now(),
            ));
            self.tag_filter = None;
        }
        self.rebuild_filter();
    }

    fn action_enrich_selected(&mut self) {
        if self.enrich_rx.is_some() {
            return;
        }
        let selected = match self.list_state.selected() {
            Some(s) => s,
            None => return,
        };
        let Some(&idx) = self.filtered_indices.get(selected) else {
            return;
        };
        let work = vec![self.enrich_work(idx)];
        self.flash = Some(("Fetching...".to_string(), std::time::Instant::now()));
        self.spawn_enrich(work);
    }

    fn action_enrich_all(&mut self) {
        if self.enrich_rx.is_some() {
            return;
        }
        let work: Vec<_> = (0..self.entries.len())
            .filter(|&i| needs_enrich(&self.entries[i].bookmark))
            .map(|i| self.enrich_work(i))
            .collect();
        if work.is_empty() {
            self.flash = Some(("Nothing to enrich".to_string(), std::time::Instant::now()));
            return;
        }
        self.flash = Some((
            format!("Fetching {} entries...", work.len()),
            std::time::Instant::now(),
        ));
        self.spawn_enrich(work);
    }

    fn enrich_work(&self, idx: usize) -> (i64, i64, Bookmark) {
        let e = &self.entries[idx];
        (e.id, e.version, e.bookmark.clone())
    }

    /// Fetch in the background (network only, no database access); results
    /// are reviewed and saved with a version check in `apply_enrich`.
    fn spawn_enrich(&mut self, work: Vec<(i64, i64, Bookmark)>) {
        let (tx, rx) = mpsc::channel();
        self.enrich_rx = Some(rx);
        std::thread::spawn(move || {
            let mut items: Vec<EnrichItem> = Vec::new();
            for (id, version, bookmark) in work {
                if let Ok(Some((updated, article))) = enrich_bookmark(&bookmark) {
                    let diffs = compute_diffs(&bookmark, &updated);
                    if !diffs.is_empty() {
                        items.push(EnrichItem {
                            id,
                            version,
                            updated,
                            article,
                            diffs,
                        });
                    }
                }
            }
            let _ = tx.send(items);
        });
    }

    fn apply_enrich(&mut self) {
        let ep = match self.enrich_preview.take() {
            Some(ep) => ep,
            None => return,
        };
        let (mut applied, mut skipped) = (ep.applied, ep.skipped);
        match self.store.update(ep.id, ep.version, &ep.updated) {
            Ok(saved) => {
                if let Some(text) = ep.article.as_deref() {
                    let _ = self.store.set_article(saved.id, Some(text));
                }
                applied += 1;
            }
            Err(error) => {
                skipped += 1;
                let message = if db::is_stale_write(&error) {
                    "Not saved: bookmark was edited since the fetch started; press r to refetch"
                        .to_string()
                } else {
                    format!("Not saved: {}", error)
                };
                self.flash = Some((message, std::time::Instant::now()));
            }
        }
        self.reload_entries();
        self.advance_enrich_queue(ep.batch_queue, applied, skipped);
    }

    fn skip_enrich(&mut self) {
        let ep = match self.enrich_preview.take() {
            Some(ep) => ep,
            None => return,
        };
        let skipped = ep.skipped + 1;
        self.advance_enrich_queue(ep.batch_queue, ep.applied, skipped);
    }

    fn finish_enrich(&mut self) {
        let ep = match self.enrich_preview.take() {
            Some(ep) => ep,
            None => return,
        };
        if ep.applied > 0 || ep.skipped > 0 {
            self.flash = Some((
                format!(
                    "Enriched {}, skipped {}",
                    ep.applied,
                    ep.skipped + ep.batch_queue.len() + 1
                ),
                std::time::Instant::now(),
            ));
        }
    }

    fn advance_enrich_queue(&mut self, mut queue: Vec<EnrichItem>, applied: usize, skipped: usize) {
        if queue.is_empty() {
            let msg = format!("Enriched {}, skipped {}", applied, skipped);
            self.flash = Some((msg, std::time::Instant::now()));
            return;
        }
        let item = queue.remove(0);
        self.jump_to_id(item.id);
        self.enrich_preview = Some(EnrichPreview {
            id: item.id,
            version: item.version,
            updated: item.updated,
            article: item.article,
            diffs: item.diffs,
            scroll: 0,
            batch_queue: queue,
            applied,
            skipped,
        });
    }

    fn jump_to_entry(&mut self, entry_idx: usize) {
        if let Some(pos) = self.filtered_indices.iter().position(|&i| i == entry_idx) {
            self.list_state.select(Some(pos));
            self.preview_scroll = 0;
        }
    }

    fn jump_to_id(&mut self, id: i64) {
        if let Some(entry_idx) = self.entries.iter().position(|entry| entry.id == id) {
            self.jump_to_entry(entry_idx);
        }
    }
}

fn make_entry(record: Record) -> Entry {
    let display = entry_display(&record.bookmark);
    Entry {
        id: record.id,
        slug: record.slug,
        version: record.version,
        bookmark: record.bookmark,
        display,
    }
}

fn entry_display(b: &Bookmark) -> String {
    crate::search::display_text(b)
}

fn compute_diffs(old: &Bookmark, new: &Bookmark) -> Vec<FieldDiff> {
    let mut diffs = Vec::new();

    if old.title != new.title && !new.title.is_empty() {
        diffs.push(("title".into(), old.title.clone(), new.title.clone()));
    }
    if old.description != new.description && new.description.is_some() {
        diffs.push((
            "description".into(),
            old.description.clone().unwrap_or_default(),
            new.description.clone().unwrap_or_default(),
        ));
    }
    if old.authors != new.authors && !new.authors.is_empty() {
        diffs.push((
            "authors".into(),
            old.authors.join(", "),
            new.authors.join(", "),
        ));
    }
    if old.site != new.site && new.site.is_some() {
        diffs.push((
            "site".into(),
            old.site.clone().unwrap_or_default(),
            new.site.clone().unwrap_or_default(),
        ));
    }
    if old.year != new.year && new.year.is_some() {
        diffs.push((
            "year".into(),
            old.year.map(|y| y.to_string()).unwrap_or_default(),
            new.year.map(|y| y.to_string()).unwrap_or_default(),
        ));
    }

    diffs
}

fn needs_enrich(b: &Bookmark) -> bool {
    b.title.is_empty()
        || b.title == b.url
        || b.description.is_none()
        || b.site.is_none()
        || b.year.is_none()
}

/// Fetch metadata (and article text) for `b`. Network only.
fn enrich_bookmark(b: &Bookmark) -> Result<Option<(Bookmark, Option<String>)>> {
    use crate::fetch;

    if b.url.is_empty() {
        return Ok(None);
    }
    let fetched = match fetch::fetch_url(&b.url) {
        Ok(f) => f,
        Err(_) => return Ok(None),
    };
    let article = fetch::extract_article(&fetched.html, &b.url);
    let mut updated = b.clone();
    crate::capture::merge_missing(&mut updated, fetched.bookmark);
    Ok(Some((updated, article)))
}

fn pipe_to_pbcopy(s: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut child = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(s.as_bytes())?;
    }
    child.wait()?;
    Ok(())
}

fn is_importable(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.starts_with("http://") || trimmed.starts_with("https://")
}

fn draw(f: &mut Frame, app: &mut App) {
    let t = &app.theme;
    let s_text = Style::default().fg(t.text);
    let s_dim = Style::default().fg(t.text_dim);
    let s_muted = Style::default().fg(t.text_muted);
    let s_author = Style::default().fg(t.author);
    let s_hl = Style::default().fg(t.highlight);
    let s_link = Style::default().fg(t.link);
    let s_date = Style::default().fg(t.date);

    let area = f.area();
    f.render_widget(
        Block::default().style(Style::default().bg(t.background)),
        area,
    );
    let resolved = app.layout.resolve(area.width, area.height);

    let border_style = Style::default().fg(t.border);

    let (left_col, preview_area) = match resolved {
        ResolvedLayout::Wide => {
            let chunks =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .split(area);
            (chunks[0], Some(chunks[1]))
        }
        ResolvedLayout::Tall => {
            let chunks = Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(area);
            (chunks[0], Some(chunks[1]))
        }
        ResolvedLayout::Full => (area, None),
    };

    let left_parts = Layout::vertical([Constraint::Length(3), Constraint::Min(1)]).split(left_col);
    let search_area = left_parts[0];
    let list_area = left_parts[1];

    let search_content = if let Some(ref add_text) = app.add_input {
        Line::from(Span::styled(add_text.as_str(), s_text))
    } else {
        let mut spans = Vec::new();
        if let Some(ref tag) = app.tag_filter {
            spans.push(Span::styled(format!("[{}] ", tag), s_hl));
        }
        if !app.filter.is_empty() {
            spans.push(Span::styled(&app.filter, s_text));
        }
        Line::from(spans)
    };

    let search_title = if app.add_input.is_some() {
        Line::from(Span::styled(" Add URL ", s_hl))
    } else {
        Line::from(Span::styled(" Search ", s_hl))
    };

    let search_block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(search_title);
    let search_inner = search_block.inner(search_area);
    f.render_widget(search_block, search_area);
    f.render_widget(Paragraph::new(search_content), search_inner);

    if let Some(add_text) = &app.add_input {
        let cursor_x = search_inner.x + add_text.len() as u16;
        f.set_cursor_position((cursor_x, search_inner.y));
    } else if app.input_mode == InputMode::Search {
        let tag_label_len = app.tag_filter.as_ref().map(|t| t.len() + 3).unwrap_or(0);
        let cursor_x = search_inner.x + tag_label_len as u16 + app.filter.len() as u16;
        f.set_cursor_position((cursor_x, search_inner.y));
    }

    let mode_indicator = if app.add_input.is_some() {
        Span::styled(
            " ADD ",
            Style::default()
                .fg(t.status_fg)
                .bg(t.highlight)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        match app.input_mode {
            InputMode::Browse => Span::styled(
                " BROWSE ",
                Style::default()
                    .fg(t.status_fg)
                    .bg(t.normal_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            InputMode::Search => Span::styled(
                " SEARCH ",
                Style::default()
                    .fg(t.status_fg)
                    .bg(t.insert_bg)
                    .add_modifier(Modifier::BOLD),
            ),
        }
    };
    // Colours match grimoire's status bar: shown/total counts, then each
    // key in an accent colour followed by its action in plain text.
    let mut bottom_spans = vec![
        mode_indicator,
        Span::styled(
            format!(" {}", app.filtered_indices.len()),
            s_date.add_modifier(Modifier::BOLD),
        ),
        Span::styled("/", s_text),
        Span::styled(
            app.entries.len().to_string(),
            s_hl.add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ", s_text),
    ];
    if let Some(flash) = app.flash_message() {
        bottom_spans.push(Span::styled(format!(" {} ", flash), s_hl));
    } else if app.add_input.is_some() {
        bottom_spans.extend([
            Span::styled(" enter", s_link.add_modifier(Modifier::BOLD)),
            Span::styled(" add  ", s_text),
            Span::styled("esc", s_hl.add_modifier(Modifier::BOLD)),
            Span::styled(" cancel ", s_text),
        ]);
    } else if app.input_mode == InputMode::Search {
        bottom_spans.extend([
            Span::styled(" esc", s_hl.add_modifier(Modifier::BOLD)),
            Span::styled(" browse ", s_text),
        ]);
    } else {
        bottom_spans.extend([
            Span::styled(" /", s_link.add_modifier(Modifier::BOLD)),
            Span::styled(" search  ", s_text),
            Span::styled("c", s_author.add_modifier(Modifier::BOLD)),
            Span::styled(" clear  ", s_text),
            Span::styled("q", s_hl.add_modifier(Modifier::BOLD)),
            Span::styled(" quit ", s_text),
        ]);
    }
    let bottom_left = Line::from(bottom_spans);

    let default_sort = app.sort_mode == SortMode::Added && !app.sort_reverse;
    let sort_right = if !default_sort && app.filter.is_empty() {
        Line::from(Span::styled(
            format!(" sort: {} ", app.sort_mode.label(app.sort_reverse)),
            s_hl,
        ))
    } else {
        Line::default()
    };

    let list_title = if app.config.libraries().is_empty() {
        " Bookmarks ".to_string()
    } else {
        format!(" Bookmarks · {} ", app.library.label())
    };
    let list_block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(Line::from(Span::styled(list_title, s_hl)))
        .title_bottom(bottom_left)
        .title_bottom(sort_right.alignment(ratatui::layout::Alignment::Right));

    let list_inner = list_block.inner(list_area);
    f.render_widget(list_block, list_area);

    let list_width = list_inner.width as usize;
    // marker (" > ") + indent + site column + title. The site column is
    // dropped when the list is too narrow to leave the title room.
    let marker_width = 3;
    let site_width = if list_width >= marker_width + TITLE_INDENT + SITE_COLUMN + MIN_TITLE_WIDTH {
        SITE_COLUMN
    } else {
        0
    };
    let title_max = list_width.saturating_sub(marker_width + TITLE_INDENT + site_width);

    if app.filtered_indices.is_empty() {
        let is_query_importable = is_importable(&app.filter);
        let msg = if is_query_importable {
            vec![
                Line::from(Span::styled("No bookmarks match this query.", s_dim)),
                Line::from(""),
                Line::from(Span::styled(
                    "This query looks like an importable URL!",
                    s_hl.add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled("Press ", s_dim),
                    Span::styled("Tab", s_hl.add_modifier(Modifier::BOLD)),
                    Span::styled(" or ", s_dim),
                    Span::styled("Ctrl-A", s_hl.add_modifier(Modifier::BOLD)),
                    Span::styled(" to load it into the Add bar.", s_dim),
                ]),
            ]
        } else {
            vec![Line::from(Span::styled(
                "No bookmarks match this query.",
                s_dim,
            ))]
        };

        let num_lines = msg.len();
        let paragraph = Paragraph::new(msg)
            .alignment(ratatui::layout::Alignment::Center)
            .wrap(Wrap { trim: true });

        // Center vertically inside list_inner
        let vertical_margin = (list_inner.height as usize).saturating_sub(num_lines) / 2;
        let hint_area = Layout::vertical([
            Constraint::Length(vertical_margin as u16),
            Constraint::Min(num_lines as u16),
        ])
        .split(list_inner)[1];

        f.render_widget(paragraph, hint_area);
    } else {
        let items: Vec<ListItem> = app
            .filtered_indices
            .iter()
            .map(|&idx| {
                let b = &app.entries[idx].bookmark;

                // Each row is the site's domain, in the same colour on every
                // row, then the title, wrapped. The full address, URL and
                // added date are in the preview pane. Wrapped lines hang a
                // little further right so each title's first line stands out.
                let wrapped = wrap_words_hanging(
                    &b.title,
                    title_max,
                    title_max.saturating_sub(HANGING_INDENT),
                    MAX_TITLE_LINES,
                );
                let lines: Vec<Line> = wrapped
                    .into_iter()
                    .enumerate()
                    .map(|(i, text)| {
                        let mut spans = vec![Span::raw(" ".repeat(TITLE_INDENT))];
                        if i == 0 {
                            if site_width > 0 {
                                let site = site_label(b.site.as_deref(), site_width - SITE_GAP);
                                spans.push(Span::styled(
                                    format!("{site:<width$}", width = site_width),
                                    s_author,
                                ));
                            }
                        } else {
                            spans.push(Span::raw(" ".repeat(site_width + HANGING_INDENT)));
                        }
                        spans.push(Span::styled(text, s_text));
                        Line::from(spans)
                    })
                    .collect();
                ListItem::new(lines)
            })
            .collect();

        // Page/half-page scrolling moves by items, so count how many fit.
        let heights: Vec<usize> = items.iter().map(ListItem::height).collect();
        app.list_height = items_that_fit(
            &heights,
            app.list_state.offset(),
            list_inner.height as usize,
        );

        let list = List::new(items)
            .highlight_style(
                Style::default()
                    .bg(t.selection)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol(" > ");

        f.render_stateful_widget(list, list_inner, &mut app.list_state);
    }

    if let Some(pane_area) = preview_area {
        let preview_title = app
            .selected_entry()
            .map(|e| Line::from(Span::styled(format!(" {} ", e.slug), s_hl)))
            .unwrap_or_default();

        let preview_block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .title(preview_title)
            .padding(ratatui::widgets::Padding::horizontal(1));

        let content_area = preview_block.inner(pane_area);
        f.render_widget(preview_block, pane_area);

        let styles = Styles {
            text: s_text,
            dim: s_dim,
            muted: s_muted,
            author: s_author,
            highlight: s_hl,
            link: s_link,
            date: s_date,
        };
        draw_preview(f, app, content_area, &styles);
    }

    if let Some(ref mut popup) = app.tag_popup {
        let area = f.area();
        let max_visible = 20.min(popup.filtered_tags.len());
        let height = max_visible as u16 + 4;
        let width = 36.min(area.width.saturating_sub(4));
        let x = area.width.saturating_sub(width) / 2;
        let y = area.height.saturating_sub(height) / 2;
        let popup_area = ratatui::layout::Rect::new(x, y, width, height);

        f.render_widget(Clear, popup_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(t.popup_bg))
            .border_style(Style::default().fg(t.popup_border))
            .title(" Tags ")
            .title_style(s_author.add_modifier(Modifier::BOLD));
        let inner = block.inner(popup_area);
        f.render_widget(block, popup_area);

        let popup_chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

        let filter_line = if popup.filter.is_empty() {
            Line::from(Span::styled(" type to filter...", s_dim))
        } else {
            Line::from(vec![
                Span::styled(" > ", s_author),
                Span::styled(&popup.filter, s_text),
            ])
        };
        f.render_widget(Paragraph::new(filter_line), popup_chunks[0]);

        popup.clamp_scroll(max_visible);

        let inner_width = popup_chunks[1].width as usize;
        let lines: Vec<Line> = popup
            .filtered_tags
            .iter()
            .enumerate()
            .skip(popup.scroll)
            .take(max_visible)
            .map(|(i, tag)| {
                let is_selected = i == popup.selected;
                let prefix = if is_selected { " > " } else { "   " };
                let style = if is_selected {
                    Style::default()
                        .fg(t.text)
                        .bg(t.selection)
                        .add_modifier(Modifier::BOLD)
                } else {
                    s_text
                };
                let count = popup.count_for(tag);
                let count_str = format!("{} ", count);
                let label = format!("{}{}", prefix, tag);
                let pad = inner_width.saturating_sub(label.len() + count_str.len());
                let count_style = if is_selected {
                    Style::default().fg(t.text).bg(t.selection)
                } else {
                    s_dim
                };
                Line::from(vec![
                    Span::styled(label, style),
                    Span::styled(" ".repeat(pad), style),
                    Span::styled(count_str, count_style),
                ])
            })
            .collect();
        f.render_widget(Paragraph::new(lines), popup_chunks[1]);

        let hint = Line::from(Span::styled(" enter select  esc cancel", s_dim));
        f.render_widget(Paragraph::new(hint), popup_chunks[2]);
    }

    if let Some(ref popup) = app.theme_popup {
        let area = f.area();
        // Sized to the catalog (not the current matches), so the box keeps
        // its size while you type.
        let rows = popup.names.len().max(1) as u16;
        let height = (rows + 4).min(area.height.saturating_sub(2)).max(5);
        let width = (popup.content_width() + 2).min(area.width.saturating_sub(4));
        let popup_area = Rect::new(
            area.x + area.width.saturating_sub(width) / 2,
            area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        );

        f.render_widget(Clear, popup_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(t.popup_bg))
            .border_style(Style::default().fg(t.popup_border))
            .title(" Theme ")
            .title_style(s_author.add_modifier(Modifier::BOLD));
        let inner = block.inner(popup_area);
        f.render_widget(block, popup_area);

        let popup_chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

        let filter_line = if popup.filter.is_empty() {
            Line::from(Span::styled(" type to filter...", s_dim))
        } else {
            Line::from(vec![
                Span::styled(" > ", s_author),
                Span::styled(&popup.filter, s_text),
            ])
        };
        f.render_widget(Paragraph::new(filter_line), popup_chunks[0]);

        let max_visible = usize::from(popup_chunks[1].height).max(1);
        let scroll = popup.selected.saturating_sub(max_visible.saturating_sub(1));

        let mut lines: Vec<Line> = popup
            .filtered
            .iter()
            .map(|&i| &popup.names[i])
            .enumerate()
            .skip(scroll)
            .take(max_visible)
            .map(|(i, name)| {
                let is_selected = i == popup.selected;
                let prefix = if is_selected { " > " } else { "   " };
                let style = if is_selected {
                    Style::default()
                        .fg(t.text)
                        .bg(t.selection)
                        .add_modifier(Modifier::BOLD)
                } else {
                    s_text
                };
                Line::from(Span::styled(format!("{}{}", prefix, name), style))
            })
            .collect();
        if lines.is_empty() {
            lines.push(Line::from(Span::styled("   no matching theme", s_dim)));
        }
        f.render_widget(Paragraph::new(lines), popup_chunks[1]);

        let hint = Line::from(Span::styled(THEME_HINT, s_dim));
        f.render_widget(Paragraph::new(hint), popup_chunks[2]);
    }

    if let Some(ref popup) = app.library_popup {
        let area = f.area();
        let label_width = popup
            .libraries
            .iter()
            .map(|lib| lib.label().chars().count())
            .max()
            .unwrap_or(0);
        let height = (popup.libraries.len() as u16 + 3).min(area.height.saturating_sub(2));
        let width = 64.min(area.width.saturating_sub(4));
        let popup_area = Rect::new(
            area.x + area.width.saturating_sub(width) / 2,
            area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        );

        f.render_widget(Clear, popup_area);
        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(t.popup_bg))
            .border_style(Style::default().fg(t.popup_border))
            .title(" Library ")
            .title_style(s_author.add_modifier(Modifier::BOLD));
        let inner = block.inner(popup_area);
        f.render_widget(block, popup_area);

        let popup_chunks =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
        let max_visible = usize::from(popup_chunks[0].height).max(1);
        let scroll = popup.selected.saturating_sub(max_visible.saturating_sub(1));

        let lines: Vec<Line> = popup
            .libraries
            .iter()
            .enumerate()
            .skip(scroll)
            .take(max_visible)
            .map(|(i, lib)| {
                let is_selected = i == popup.selected;
                let prefix = if is_selected { " > " } else { "   " };
                let current = if i == popup.current { " *" } else { "  " };
                let (name_style, path_style) = if is_selected {
                    let sel = Style::default().bg(t.selection);
                    (
                        sel.fg(t.text).add_modifier(Modifier::BOLD),
                        sel.fg(t.text_dim),
                    )
                } else {
                    (s_text, s_dim)
                };
                Line::from(vec![
                    Span::styled(
                        format!(
                            "{}{:width$}{}  ",
                            prefix,
                            lib.label(),
                            current,
                            width = label_width
                        ),
                        name_style,
                    ),
                    Span::styled(crate::config::tilde_path(&lib.path), path_style),
                ])
            })
            .collect();
        f.render_widget(Paragraph::new(lines), popup_chunks[0]);

        let hint = Line::from(Span::styled(" enter switch  esc cancel", s_dim));
        f.render_widget(Paragraph::new(hint), popup_chunks[1]);
    }

    if let Some(ref ep) = app.enrich_preview {
        let current_title = app
            .entries
            .iter()
            .find(|e| e.id == ep.id)
            .map(|e| e.bookmark.title.as_str())
            .unwrap_or(ep.updated.title.as_str());
        let title_text = truncate_ellipsis(current_title, 40);
        let batch_info = if !ep.batch_queue.is_empty() || ep.applied > 0 || ep.skipped > 0 {
            let remaining = ep.batch_queue.len() + 1;
            let total = ep.applied + ep.skipped + remaining;
            format!(" [{}/{}] ", ep.applied + ep.skipped + 1, total)
        } else {
            String::new()
        };
        let header = format!(" Enrich{}: {} ", batch_info, title_text);

        let mut lines: Vec<Line> = Vec::new();
        for (field, old_val, new_val) in &ep.diffs {
            lines.push(Line::from(Span::styled(
                format!(" {}:", field),
                s_author.add_modifier(Modifier::BOLD),
            )));
            if !old_val.is_empty() {
                lines.push(Line::from(vec![
                    Span::styled("  - ", Style::default().fg(t.highlight)),
                    Span::styled(old_val.as_str(), s_dim),
                ]));
            }
            lines.push(Line::from(vec![
                Span::styled("  + ", Style::default().fg(t.insert_bg)),
                Span::styled(new_val.as_str(), s_text),
            ]));
        }

        let content_height = lines.len() as u16;
        let height = (content_height + 5).min(area.height.saturating_sub(4));
        let width = 70.min(area.width.saturating_sub(4));
        let x = area.width.saturating_sub(width) / 2;
        let y = area.height.saturating_sub(height) / 2;
        let popup_area = ratatui::layout::Rect::new(x, y, width, height);

        f.render_widget(Clear, popup_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(t.popup_bg))
            .border_style(Style::default().fg(t.popup_border))
            .title(header)
            .title_style(s_author.add_modifier(Modifier::BOLD));
        let inner = block.inner(popup_area);
        f.render_widget(block, popup_area);

        let popup_chunks =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);

        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((ep.scroll, 0)),
            popup_chunks[0],
        );

        let hint = Line::from(vec![
            Span::styled(" enter/y", s_author),
            Span::styled("=apply  ", s_dim),
            Span::styled("n/s", s_author),
            Span::styled("=skip  ", s_dim),
            Span::styled("esc", s_author),
            Span::styled("=cancel", s_dim),
        ]);
        f.render_widget(Paragraph::new(hint), popup_chunks[1]);
    }

    if let Some(ref vp) = app.validate_popup {
        let line_count = vp.issues.len() as u16 + 3;
        let height = (line_count + 4).min(area.height.saturating_sub(4));
        let width = 60.min(area.width.saturating_sub(4));
        let x = area.width.saturating_sub(width) / 2;
        let y = area.height.saturating_sub(height) / 2;
        let popup_area = ratatui::layout::Rect::new(x, y, width, height);

        f.render_widget(Clear, popup_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(t.popup_bg))
            .border_style(Style::default().fg(t.popup_border))
            .title(" Validate ")
            .title_style(s_author.add_modifier(Modifier::BOLD));
        let inner = block.inner(popup_area);
        f.render_widget(block, popup_area);

        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(Span::styled(format!(" {}", vp.summary), s_text)));
        lines.push(Line::from(""));

        for issue in &vp.issues {
            lines.push(Line::from(Span::styled(format!(" {}", issue), s_dim)));
        }

        f.render_widget(Paragraph::new(lines).scroll((vp.scroll, 0)), inner);
    }

    if let Some(ref rv) = app.reader_view {
        let area = f.area();
        f.render_widget(Clear, area);
        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(t.popup_bg))
            .border_style(Style::default().fg(t.popup_border))
            .title(Line::from(Span::styled(
                format!(" {} ", rv.title),
                s_hl.add_modifier(Modifier::BOLD),
            )))
            .title_bottom(
                Line::from(vec![
                    Span::styled(" j/k", s_author),
                    Span::styled(" scroll  ", s_dim),
                    Span::styled("space", s_author),
                    Span::styled(" page down  ", s_dim),
                    Span::styled("g", s_author),
                    Span::styled(" top  ", s_dim),
                    Span::styled("q/esc", s_author),
                    Span::styled(" close ", s_dim),
                ])
                .alignment(ratatui::layout::Alignment::Right),
            );
        let inner = block.inner(area);
        f.render_widget(block, area);
        f.render_widget(
            Paragraph::new(rv.text.as_str())
                .style(s_text)
                .wrap(Wrap { trim: false })
                .scroll((rv.scroll, 0)),
            inner,
        );
    }

    if app.show_help {
        let help_lines = vec![
            ("", "Browse mode"),
            ("j / k", "Move down / up"),
            ("g / G", "Jump to top / bottom"),
            ("^d / ^u", "Half-page down / up"),
            ("^f / ^b", "Page down / up"),
            ("J / K", "Scroll preview down / up"),
            ("/ or i", "Enter search mode"),
            ("enter", "Open URL in browser"),
            ("e", "Edit bookmark in $EDITOR"),
            ("y", "Copy URL"),
            ("Y", "Copy as markdown link"),
            ("space", "Open reader (article text)"),
            ("a", "Add bookmark (URL)"),
            ("r", "Refetch metadata for selected"),
            ("R", "Refetch metadata for all w/ missing fields"),
            ("s", "Cycle sort (added/site/title/year)"),
            ("S", "Reverse sort direction"),
            ("d", "Deduplicate library"),
            ("D", "Move selected bookmark to trash"),
            ("I", "Reindex library"),
            ("V", "Validate library (read-only)"),
            ("c", "Clear search and tag filter"),
            ("backspace", "Delete search text, then the tag"),
            ("t", "Browse tags"),
            ("w", "Switch library"),
            ("T", "Switch theme"),
            ("L", "Cycle layout (full/wide/tall)"),
            ("?", "Show this help"),
            ("q / esc", "Quit"),
            ("", ""),
            ("", "Search mode"),
            ("esc", "Return to browse mode"),
            ("^p / ^n", "Move up / down"),
            ("^d / ^u", "Half-page down / up"),
            ("^f / ^b", "Page down / up"),
            ("^t", "Browse tags"),
            ("backspace", "Delete search text, then the tag"),
            ("tab / ^a", "Load filter into Add bar"),
            ("enter", "Confirm search"),
        ];

        let height = help_lines.len() as u16 + 4;
        let width = 56.min(area.width.saturating_sub(4));
        let x = area.width.saturating_sub(width) / 2;
        let y = area.height.saturating_sub(height) / 2;
        let popup_area = ratatui::layout::Rect::new(x, y, width, height);

        f.render_widget(Clear, popup_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(t.popup_bg))
            .border_style(Style::default().fg(t.popup_border))
            .title(" Help ")
            .title_style(s_author.add_modifier(Modifier::BOLD));
        let inner = block.inner(popup_area);
        f.render_widget(block, popup_area);

        let popup_chunks =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);

        let key_width = 10;
        let lines: Vec<Line> = help_lines
            .iter()
            .map(|(key, desc)| {
                if key.is_empty() {
                    Line::from(Span::styled(
                        format!(" {}", desc),
                        s_author.add_modifier(Modifier::BOLD),
                    ))
                } else {
                    Line::from(vec![
                        Span::styled(format!(" {:>width$}  ", key, width = key_width), s_author),
                        Span::styled(*desc, s_dim),
                    ])
                }
            })
            .collect();
        f.render_widget(Paragraph::new(lines), popup_chunks[0]);

        let hint = Line::from(Span::styled(" press any key to close", s_dim));
        f.render_widget(Paragraph::new(hint), popup_chunks[1]);
    }

    if let Some(ref confirm) = app.delete_confirm {
        let title_line = truncate_ellipsis(&confirm.title, 60);
        let width = (title_line.len() as u16 + 6)
            .max(40)
            .min(area.width.saturating_sub(4));
        let height: u16 = 6;
        let x = area.width.saturating_sub(width) / 2;
        let y = area.height.saturating_sub(height) / 2;
        let popup_area = ratatui::layout::Rect::new(x, y, width, height);

        f.render_widget(Clear, popup_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(t.popup_bg))
            .border_style(Style::default().fg(t.popup_border))
            .title(" Move bookmark to trash? ")
            .title_style(s_author.add_modifier(Modifier::BOLD));
        let inner = block.inner(popup_area);
        f.render_widget(block, popup_area);

        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(format!(" {}", title_line), s_text)),
            Line::from(""),
            Line::from(Span::styled(" [y] move   [n/esc] cancel", s_dim)),
        ];
        f.render_widget(Paragraph::new(lines), inner);
    }
}

struct Styles {
    text: Style,
    dim: Style,
    muted: Style,
    author: Style,
    highlight: Style,
    link: Style,
    date: Style,
}

fn draw_preview(f: &mut Frame, app: &App, area: ratatui::layout::Rect, s: &Styles) {
    let s_text = s.text;
    let s_dim = s.dim;
    let s_muted = s.muted;
    let s_author = s.author;
    let s_hl = s.highlight;
    let s_link = s.link;
    let s_date = s.date;

    let text_area = area;

    if let Some(entry) = app.selected_entry() {
        let b = &entry.bookmark;
        let mut lines: Vec<Line> = Vec::new();

        lines.push(Line::from(""));

        lines.push(Line::from(Span::styled(
            &b.title,
            s_text.add_modifier(Modifier::BOLD),
        )));

        if b.site.is_some() || b.year.is_some() {
            let mut parts: Vec<Span> = Vec::new();
            if let Some(ref site) = b.site {
                parts.push(Span::styled(site.as_str(), s_author));
            }
            if let Some(year) = b.year {
                if b.site.is_some() {
                    parts.push(Span::styled(" · ", s_dim));
                }
                parts.push(Span::styled(year.to_string(), s_date));
            }
            lines.push(Line::from(parts));
        }

        lines.push(Line::from(""));

        lines.push(Line::from(Span::styled(b.url.as_str(), s_link)));

        if !b.authors.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(b.authors.join(" · "), s_author)));
        }

        if let Some(ref added) = b.added {
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("added ", s_dim),
                Span::styled(added.as_str(), s_date),
            ]));
        }

        if !b.tags.is_empty() {
            lines.push(Line::from(vec![
                Span::styled("tags  ", s_dim),
                Span::styled(b.tags.join(", "), s_hl),
            ]));
        }

        if let Some(ref desc) = b.description {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(desc.as_str(), s_text)));
        }

        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((app.preview_scroll, 0)),
            text_area,
        );
    } else {
        f.render_widget(
            Paragraph::new(Span::styled("No selection", s_muted)),
            text_area,
        );
    }
}

/// Blank columns between the selection marker and the title.
const TITLE_INDENT: usize = 1;
/// Extra indent for a wrapped title's continuation lines.
const HANGING_INDENT: usize = 2;
/// Titles longer than this many lines end with an ellipsis.
const MAX_TITLE_LINES: usize = 3;
/// Width of the site column, including the gap before the title.
const SITE_COLUMN: usize = 18;
/// Blank columns between the site and the title.
const SITE_GAP: usize = 2;
/// Below this much room for titles, the site column is hidden.
const MIN_TITLE_WIDTH: usize = 30;

/// The site column's text: the bookmark's domain without subdomains
/// (`docs.mcc.mayo.edu` → `mayo.edu`, `www.youtube.com` → `youtube.com`),
/// keeping three labels for country domains such as `bbc.co.uk`. Cut to
/// `max` columns with `…`.
fn site_label(site: Option<&str>, max: usize) -> String {
    use unicode_width::UnicodeWidthStr;

    let host = site
        .unwrap_or("")
        .trim()
        .trim_end_matches('.')
        .to_lowercase();
    let labels: Vec<&str> = host.split('.').filter(|l| !l.is_empty()).collect();
    let keep = match labels.as_slice() {
        // bbc.co.uk, abc.net.au: a two-letter country code after a short
        // second-level label.
        [.., _, second, tld] if tld.len() == 2 && second.len() <= 3 => 3,
        _ => 2,
    };
    let domain = if labels.iter().all(|l| l.chars().all(|c| c.is_ascii_digit())) {
        // An IP address: keep all of it.
        labels.join(".")
    } else {
        labels[labels.len().saturating_sub(keep)..].join(".")
    };
    if domain.width() <= max {
        return domain;
    }
    let mut out = String::new();
    for c in domain.chars() {
        if out.width() + 2 > max {
            break;
        }
        out.push(c);
    }
    out + "…"
}

/// Word-wrap `s` to `width` display columns, using at most `max_lines`
/// lines; overflow is cut with `…`. Words longer than a line are broken.
#[cfg(test)]
fn wrap_words(s: &str, width: usize, max_lines: usize) -> Vec<String> {
    wrap_words_hanging(s, width, width, max_lines)
}

/// Like `wrap_words`, but the first line may be `first_width` wide and
/// the continuation lines `rest_width`, for a hanging indent.
fn wrap_words_hanging(
    s: &str,
    first_width: usize,
    rest_width: usize,
    max_lines: usize,
) -> Vec<String> {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    if first_width < 2 || rest_width < 2 || max_lines == 0 {
        return vec![s.to_string()];
    }
    let line_width = |line_index: usize| {
        if line_index == 0 {
            first_width
        } else {
            rest_width
        }
    };
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    let mut truncated = false;

    'words: for word in s.split_whitespace() {
        let width = line_width(lines.len());
        let word_width = word.width();
        let gap = usize::from(!current.is_empty());
        if current_width + gap + word_width <= width {
            if gap == 1 {
                current.push(' ');
            }
            current.push_str(word);
            current_width += gap + word_width;
            continue;
        }
        // Start a new line for the word, breaking it if it is too long.
        let mut rest = word;
        loop {
            if !current.is_empty() {
                if lines.len() + 1 == max_lines {
                    truncated = true;
                    break 'words;
                }
                lines.push(std::mem::take(&mut current));
            }
            let width = line_width(lines.len());
            if rest.width() <= width {
                current.push_str(rest);
                current_width = rest.width();
                break;
            }
            let mut taken = 0;
            let split = rest
                .char_indices()
                .find(|&(_, ch)| {
                    taken += ch.width().unwrap_or(0);
                    taken > width
                })
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            current.push_str(&rest[..split]);
            current_width = width;
            rest = &rest[split..];
        }
    }

    if truncated {
        // Make room for the ellipsis on the last line.
        let width = line_width(lines.len());
        while current_width + 1 > width {
            match current.pop() {
                Some(ch) => current_width -= ch.width().unwrap_or(0),
                None => break,
            }
        }
        current = current.trim_end().to_string();
        current.push('…');
    }
    lines.push(current);
    lines
}

fn items_that_fit(heights: &[usize], offset: usize, height: usize) -> usize {
    let mut used = 0;
    let mut count = 0;
    for &h in heights.iter().skip(offset) {
        if used + h > height {
            break;
        }
        used += h;
        count += 1;
    }
    count.max(1)
}

fn truncate_ellipsis(s: &str, max: usize) -> String {
    if max < 2 || s.len() <= max {
        s.to_string()
    } else {
        let end = s.floor_char_boundary(max - 1);
        format!("{}…", &s[..end])
    }
}

// --- Dedup TUI ---

fn run_dedup(terminal: &mut Term, app: &mut App) -> Result<()> {
    let records = app.store.list()?;
    let groups = db::duplicate_groups(&records);
    if groups.is_empty() {
        app.flash = Some(("No duplicates found".to_string(), std::time::Instant::now()));
        return Ok(());
    }

    let mut removed = 0usize;
    let total_groups = groups.len();

    for (group_idx, group) in groups.iter().enumerate() {
        let mut selected: usize = 0;
        let entries: Vec<DedupEntry> = group
            .iter()
            .filter_map(|id| records.iter().find(|r| r.id == *id))
            .map(DedupEntry::from_record)
            .collect();
        if entries.len() < 2 {
            continue;
        }

        if let Some((best, _)) = entries.iter().enumerate().max_by_key(|(_, e)| e.score) {
            selected = best;
        }

        loop {
            let theme = &app.theme;
            terminal.draw(|f| {
                draw_dedup(f, theme, &entries, selected, group_idx, total_groups);
            })?;

            if let Event::Key(key) = event::read()? {
                match (key.code, key.modifiers) {
                    (KeyCode::Char('q'), _)
                    | (KeyCode::Esc, _)
                    | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                        let msg = if removed > 0 {
                            format!("Dedup: removed {}", removed)
                        } else {
                            "Dedup cancelled".to_string()
                        };
                        app.flash = Some((msg, std::time::Instant::now()));
                        terminal.clear()?;
                        return Ok(());
                    }
                    (KeyCode::Char('s'), _) => break,
                    (KeyCode::Up, _) | (KeyCode::Char('k'), _) => {
                        selected = selected.saturating_sub(1);
                    }
                    (KeyCode::Down, _) | (KeyCode::Char('j'), _) => {
                        selected = (selected + 1).min(entries.len() - 1);
                    }
                    (KeyCode::Enter, _) => {
                        for (i, entry) in entries.iter().enumerate() {
                            if i != selected {
                                app.store.trash(entry.id)?;
                                removed += 1;
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    let msg = if removed > 0 {
        format!("Dedup: moved {} to trash", removed)
    } else {
        "Dedup: no changes".to_string()
    };
    app.flash = Some((msg, std::time::Instant::now()));
    app.reload_entries();
    terminal.clear()?;
    Ok(())
}

struct DedupEntry {
    id: i64,
    slug: String,
    bookmark: Bookmark,
    score: u32,
}

impl DedupEntry {
    fn from_record(record: &Record) -> Self {
        Self {
            id: record.id,
            slug: record.slug.clone(),
            score: metadata_score(&record.bookmark),
            bookmark: record.bookmark.clone(),
        }
    }
}

fn metadata_score(b: &Bookmark) -> u32 {
    let mut score = 0u32;
    if !b.title.is_empty() {
        score += 1;
    }
    if !b.url.is_empty() {
        score += 1;
    }
    if b.description.is_some() {
        score += 1;
    }
    if !b.authors.is_empty() {
        score += 1;
    }
    if b.site.is_some() {
        score += 1;
    }
    if b.year.is_some() {
        score += 1;
    }
    if !b.tags.is_empty() {
        score += 1;
    }
    if b.added.is_some() {
        score += 1;
    }
    score
}

fn draw_dedup(
    f: &mut Frame,
    theme: &Theme,
    entries: &[DedupEntry],
    selected: usize,
    group_idx: usize,
    total_groups: usize,
) {
    let t = theme;
    let s_text = Style::default().fg(t.text);
    let s_dim = Style::default().fg(t.text_dim);
    let s_muted = Style::default().fg(t.text_muted);
    let s_author = Style::default().fg(t.author);
    let s_hl = Style::default().fg(t.highlight);
    let s_link = Style::default().fg(t.link);

    let area = f.area();

    let chunks =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).split(area);

    let left = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(2),
    ])
    .split(chunks[0]);

    let title = &entries[0].bookmark.title;
    let header = Line::from(vec![
        Span::styled(format!(" [{}/{}] ", group_idx + 1, total_groups), s_dim),
        Span::styled(
            truncate_ellipsis(title, left[0].width.saturating_sub(12) as usize),
            s_text,
        ),
    ]);
    f.render_widget(Paragraph::new(header), left[0]);

    let items: Vec<ListItem> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let marker = if i == selected { "> " } else { "  " };
            let label = format!("{}{} ({}/8)", marker, e.slug, e.score);
            let style = if i == selected {
                s_author.add_modifier(Modifier::BOLD)
            } else {
                s_dim
            };
            ListItem::new(Span::styled(label, style))
        })
        .collect();

    f.render_widget(
        List::new(items).block(Block::default().borders(Borders::TOP).border_style(s_muted)),
        left[1],
    );

    let footer = Line::from(vec![
        Span::styled(" enter", s_author),
        Span::styled("=keep  ", s_dim),
        Span::styled("s", s_author),
        Span::styled("=skip  ", s_dim),
        Span::styled("q", s_author),
        Span::styled("=quit", s_dim),
    ]);
    f.render_widget(Paragraph::new(footer), left[2]);

    let entry = &entries[selected];
    let b = &entry.bookmark;
    let mut lines: Vec<Line> = Vec::new();

    lines.push(Line::from(Span::styled(
        &b.title,
        s_text.add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::default());

    if !b.url.is_empty() {
        lines.push(Line::from(Span::styled(b.url.as_str(), s_link)));
    }
    if let Some(ref site) = b.site {
        lines.push(Line::from(Span::styled(site.as_str(), s_author)));
    }
    if let Some(year) = b.year {
        lines.push(Line::from(Span::styled(format!("{}", year), s_dim)));
    }
    if !b.authors.is_empty() {
        lines.push(Line::from(Span::styled(b.authors.join(" · "), s_author)));
    }
    if let Some(ref added) = b.added {
        lines.push(Line::from(vec![
            Span::styled("added: ", s_dim),
            Span::styled(added.as_str(), s_dim),
        ]));
    }
    if !b.tags.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("tags: ", s_dim),
            Span::styled(b.tags.join(", "), s_hl),
        ]));
    }

    if let Some(ref desc) = b.description {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(desc.as_str(), s_dim)));
    }

    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::LEFT)
                    .border_style(s_muted),
            )
            .wrap(Wrap { trim: false }),
        chunks[1],
    );
}

#[cfg(test)]
mod tag_filter_tests {
    use super::*;
    use crate::db::NewBookmark;

    /// An app over a fresh library holding `(url, tags)` bookmarks.
    fn app_with(bookmarks: &[(&str, &[&str])]) -> (tempfile::TempDir, App) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lib.db");
        let mut store = Store::open(&path).unwrap();
        for (url, tags) in bookmarks {
            store
                .add(NewBookmark::new(Bookmark {
                    url: url.to_string(),
                    title: url.to_string(),
                    tags: tags.iter().map(|t| t.to_string()).collect(),
                    ..Default::default()
                }))
                .unwrap();
        }
        let config: AppConfig = toml::from_str("").unwrap();
        let library = Library { name: None, path };
        let app = App::new(&config, library, store, None).unwrap();
        (temp, app)
    }

    fn filter_by(app: &mut App, tag: &str) {
        app.tag_filter = Some(tag.to_string());
        app.rebuild_filter();
    }

    fn trash_selected(app: &mut App) {
        app.action_delete_prompt();
        app.confirm_delete();
    }

    #[test]
    fn deleting_a_tags_last_bookmark_clears_the_tag_filter() {
        let (_temp, mut app) = app_with(&[
            ("https://a.example/", &["gan"]),
            ("https://b.example/", &["other"]),
        ]);
        filter_by(&mut app, "gan");
        assert_eq!(app.filtered_indices.len(), 1);

        trash_selected(&mut app);

        assert_eq!(app.tag_filter, None);
        assert_eq!(app.all_tags, vec!["other".to_string()]);
        assert_eq!(
            app.filtered_indices.len(),
            1,
            "the rest of the library shows"
        );
        assert!(app.list_state.selected().is_some());
        let (flash, _) = app.flash.as_ref().unwrap();
        assert!(flash.starts_with("Moved to trash"), "{flash}");
        assert!(flash.contains("[gan] is empty, filter cleared"), "{flash}");

        // The tag list no longer offers the deleted tag, and picking another
        // tag from it works.
        let popup = TagPopup::new(&app.all_tags, &app.entries, &app.tag_filter);
        assert_eq!(popup.filtered_tags, vec!["(all)", "other"]);
        filter_by(&mut app, "other");
        assert_eq!(app.filtered_indices.len(), 1);
    }

    #[test]
    fn the_tag_filter_stays_while_the_tag_has_bookmarks() {
        let (_temp, mut app) = app_with(&[
            ("https://a.example/", &["gan"]),
            ("https://b.example/", &["gan"]),
            ("https://c.example/", &[]),
        ]);
        filter_by(&mut app, "gan");
        trash_selected(&mut app);

        assert_eq!(app.tag_filter.as_deref(), Some("gan"));
        assert_eq!(app.filtered_indices.len(), 1);
        assert!(!app.flash.as_ref().unwrap().0.contains("filter cleared"));
    }

    #[test]
    fn backspace_deletes_the_search_text_then_the_tag() {
        let (_temp, mut app) = app_with(&[
            ("https://a.example/", &["ibd"]),
            ("https://b.example/", &[]),
        ]);
        filter_by(&mut app, "ibd");
        app.filter = "ab".into();
        app.rebuild_filter();

        app.search_backspace();
        assert_eq!(
            (app.filter.as_str(), app.tag_filter.as_deref()),
            ("a", Some("ibd"))
        );
        app.search_backspace();
        assert_eq!(
            (app.filter.as_str(), app.tag_filter.as_deref()),
            ("", Some("ibd"))
        );
        assert_eq!(app.filtered_indices.len(), 1);

        app.search_backspace();
        assert_eq!(app.tag_filter, None);
        assert_eq!(app.filtered_indices.len(), 2, "the whole library shows");

        // Nothing left to delete: harmless.
        app.search_backspace();
        assert_eq!((app.filter.as_str(), app.tag_filter.as_deref()), ("", None));
    }

    #[test]
    fn a_tag_emptied_by_another_program_clears_the_filter_on_reload() {
        let (_temp, mut app) = app_with(&[("https://a.example/", &["gan"])]);
        filter_by(&mut app, "gan");
        // Retag it behind the TUI's back, as the browser popup would.
        let record = app.store.list().unwrap().remove(0);
        let mut bookmark = record.bookmark.clone();
        bookmark.tags = vec!["vision".into()];
        app.store
            .update(record.id, record.version, &bookmark)
            .unwrap();

        app.reload_entries();

        assert_eq!(app.tag_filter, None);
        assert_eq!(app.filtered_indices.len(), 1);
        assert!(app.flash.as_ref().unwrap().0.contains("[gan]"));
    }
}

#[cfg(test)]
mod wrap_tests {
    use super::*;

    fn bm(title: &str, site: Option<&str>, added: &str, year: Option<u16>) -> Bookmark {
        Bookmark {
            title: title.to_string(),
            site: site.map(str::to_string),
            added: Some(added.to_string()),
            year,
            ..Default::default()
        }
    }

    fn sorted(items: &[Bookmark], mode: SortMode, reverse: bool) -> Vec<String> {
        let mut v: Vec<&Bookmark> = items.iter().collect();
        v.sort_by(|a, b| compare_bookmarks(a, b, mode, reverse));
        v.into_iter().map(|b| b.title.clone()).collect()
    }

    #[test]
    fn site_sort_ignores_www_and_breaks_ties_by_newest() {
        let items = [
            bm("b-old", Some("example.com"), "2024-01-01", None),
            bm("z", Some("zeta.org"), "2025-01-01", None),
            bm("b-new", Some("www.Example.com"), "2026-01-01", None),
            bm("a", Some("alpha.net"), "2023-01-01", None),
        ];
        assert_eq!(
            sorted(&items, SortMode::Site, false),
            ["a", "b-new", "b-old", "z"]
        );
        assert_eq!(
            sorted(&items, SortMode::Site, true),
            ["z", "b-old", "b-new", "a"]
        );
    }

    #[test]
    fn added_sort_reverses_to_oldest_first() {
        let items = [
            bm("mid", None, "2025-06-01", None),
            bm("new", None, "2026-01-01", None),
            bm("old", None, "2020-01-01", None),
        ];
        assert_eq!(
            sorted(&items, SortMode::Added, false),
            ["new", "mid", "old"]
        );
        assert_eq!(sorted(&items, SortMode::Added, true), ["old", "mid", "new"]);
    }

    #[test]
    fn title_sort_is_case_insensitive() {
        let items = [
            bm("beta", None, "2026-01-01", None),
            bm("Alpha", None, "2026-01-01", None),
        ];
        assert_eq!(sorted(&items, SortMode::Title, false), ["Alpha", "beta"]);
    }

    #[test]
    fn year_is_skipped_in_the_cycle_without_years() {
        assert_eq!(SortMode::Title.next(false), SortMode::Added);
        assert_eq!(SortMode::Title.next(true), SortMode::Year);
        assert_eq!(SortMode::Year.next(false), SortMode::Added);
    }

    #[test]
    fn site_column_shows_the_domain_without_subdomains() {
        let label = |s: &str| site_label(Some(s), 16);
        assert_eq!(label("mcsm.service-now.com"), "service-now.com");
        assert_eq!(label("docs.mcc.mayo.edu"), "mayo.edu");
        assert_eq!(label("www.youtube.com"), "youtube.com");
        assert_eq!(label("tome.gail-n.caf.mccapp.com"), "mccapp.com");
        assert_eq!(label("github.com"), "github.com");
        assert_eq!(label("www.bbc.co.uk"), "bbc.co.uk");
        assert_eq!(label("localhost"), "localhost");
        assert_eq!(label("127.0.0.1"), "127.0.0.1");
        assert_eq!(label("WWW.Example.COM."), "example.com");
        assert_eq!(site_label(None, 16), "");
        assert_eq!(site_label(Some(""), 16), "");
    }

    #[test]
    fn long_domains_are_cut_to_the_column() {
        let label = site_label(Some("www.mayoclinicplatform.org"), 16);
        assert_eq!(label, "mayoclinicplatf…");
        assert_eq!(unicode_width::UnicodeWidthStr::width(label.as_str()), 16);
        assert_eq!(
            site_label(Some("towardsdatascience.com"), 16)
                .chars()
                .count(),
            16
        );
    }

    #[test]
    fn hanging_wrap_gives_continuation_lines_less_room() {
        // 10 columns for the first line, 8 after it.
        assert_eq!(
            wrap_words_hanging("aaaa bbbbb cccc dddd", 10, 8, 3),
            vec!["aaaa bbbbb", "cccc", "dddd"]
        );
        let lines = wrap_words_hanging("aaaa bbbbb cccc dddd eeee ffff", 10, 8, 2);
        assert_eq!(lines, vec!["aaaa bbbbb", "cccc…"]);
    }

    #[test]
    fn short_titles_stay_on_one_line() {
        assert_eq!(wrap_words("TPRM", 20, 3), vec!["TPRM"]);
    }

    #[test]
    fn long_titles_wrap_at_word_boundaries() {
        assert_eq!(
            wrap_words("Onboard an Application Service - Launchpad ESC Pro", 30, 3),
            vec!["Onboard an Application Service", "- Launchpad ESC Pro"]
        );
    }

    #[test]
    fn overflow_ends_with_ellipsis_within_width() {
        let lines = wrap_words("one two three four five six seven eight", 9, 2);
        assert_eq!(lines, vec!["one two", "three…"]);
        assert!(lines.iter().all(|l| l.chars().count() <= 9));
    }

    #[test]
    fn long_words_are_broken() {
        assert_eq!(
            wrap_words("RITM3225411RITM3225411", 10, 3),
            vec!["RITM322541", "1RITM32254", "11"]
        );
    }

    #[test]
    fn wide_characters_count_double() {
        assert_eq!(
            wrap_words("日本語 テキスト", 7, 3),
            vec!["日本語", "テキス", "ト"]
        );
    }

    #[test]
    fn items_that_fit_counts_multi_line_items() {
        assert_eq!(items_that_fit(&[1, 2, 2, 1], 0, 5), 3);
        assert_eq!(items_that_fit(&[1, 2, 2, 1], 2, 5), 2);
        assert_eq!(items_that_fit(&[3], 0, 2), 1);
    }

    fn theme_popup(names: &[&str]) -> ThemePopup {
        ThemePopup {
            names: names.iter().map(|n| n.to_string()).collect(),
            paths: names.iter().map(|n| format!("/themes/{n}.toml")).collect(),
            filter: String::new(),
            filtered: (0..names.len()).collect(),
            selected: 0,
            original: theme::Theme::default(),
            original_path: None,
        }
    }

    #[test]
    fn theme_filter_matches_every_word_in_any_order() {
        let mut popup = theme_popup(&[
            "catppuccin mocha",
            "tokyo night",
            "tokyo night moon",
            "tokyo night storm",
        ]);
        popup.filter = "MOON night".into();
        popup.rebuild();
        assert_eq!(popup.selected_path(), Some("/themes/tokyo night moon.toml"));
        assert_eq!(popup.filtered.len(), 1);

        popup.filter = "tokyo".into();
        popup.rebuild();
        popup.move_down();
        popup.move_down();
        popup.move_down(); // stops at the last match
        assert_eq!(
            popup.selected_path(),
            Some("/themes/tokyo night storm.toml")
        );

        popup.filter = "zzz".into();
        popup.rebuild();
        assert_eq!(popup.selected_path(), None);
    }

    /// A catalog file listing `names` as `<dir>/<name>.toml`, returning the
    /// catalog path and the theme paths.
    fn catalog(dir: &std::path::Path, names: &[&str]) -> (String, Vec<String>) {
        let paths: Vec<String> = names
            .iter()
            .map(|n| {
                let path = dir.join(format!("{n}.toml"));
                std::fs::write(&path, "").unwrap();
                path.to_str().unwrap().to_string()
            })
            .collect();
        let list: Vec<String> = paths.iter().map(|p| format!("{p:?}")).collect();
        let catalog = dir.join("catalog.toml");
        std::fs::write(&catalog, format!("themes = [{}]", list.join(", "))).unwrap();
        (catalog.to_str().unwrap().to_string(), paths)
    }

    #[test]
    fn theme_picker_opens_on_the_theme_in_use() {
        let temp = tempfile::tempdir().unwrap();
        let (cat, paths) = catalog(temp.path(), &["fire", "ocean", "tokyo-night-moon"]);
        let popup = ThemePopup::new(Some(&cat), theme::Theme::default(), Some(&paths[2]));
        assert_eq!(popup.selected_path(), Some(paths[2].as_str()));

        // Not in the catalog, or no theme configured: the first entry.
        let other = temp.path().join("elsewhere.toml");
        std::fs::write(&other, "").unwrap();
        let popup = ThemePopup::new(
            Some(&cat),
            theme::Theme::default(),
            Some(other.to_str().unwrap()),
        );
        assert_eq!(popup.selected, 0);
        assert_eq!(popup.original_path, None);
        let popup = ThemePopup::new(Some(&cat), theme::Theme::default(), None);
        assert_eq!(popup.selected, 0);
    }

    #[cfg(unix)]
    #[test]
    fn theme_picker_matches_the_theme_through_a_symlink() {
        // ~/.config/themes/x.toml is often a link into a dotfiles repo.
        let temp = tempfile::tempdir().unwrap();
        let (cat, paths) = catalog(temp.path(), &["fire", "ocean"]);
        let link = temp.path().join("linked.toml");
        std::os::unix::fs::symlink(&paths[1], &link).unwrap();
        let popup = ThemePopup::new(
            Some(&cat),
            theme::Theme::default(),
            Some(link.to_str().unwrap()),
        );
        assert_eq!(popup.selected_path(), Some(paths[1].as_str()));
    }

    #[test]
    fn clearing_the_theme_filter_returns_to_the_theme_in_use() {
        let temp = tempfile::tempdir().unwrap();
        let (cat, paths) = catalog(temp.path(), &["fire", "ocean", "sunset"]);
        let mut popup = ThemePopup::new(Some(&cat), theme::Theme::default(), Some(&paths[2]));
        popup.filter = "o".into();
        popup.rebuild();
        assert_eq!(
            popup.selected_path(),
            Some(paths[1].as_str()),
            "first match"
        );
        popup.filter.clear();
        popup.rebuild();
        assert_eq!(popup.selected_path(), Some(paths[2].as_str()));
    }

    #[test]
    fn theme_popup_fits_its_content() {
        let popup = theme_popup(&["fire", "catppuccin macchiato"]);
        // Wide enough for the hint line, not the whole terminal.
        assert_eq!(
            popup.content_width() as usize,
            THEME_HINT.chars().count() + 1
        );
    }

    #[test]
    fn layout_defaults_to_full() {
        assert_eq!(LayoutMode::from_config(None), LayoutMode::Full);
        assert_eq!(LayoutMode::from_config(Some("unknown")), LayoutMode::Full);
    }

    #[test]
    fn layout_config_accepts_full_and_legacy_list() {
        assert_eq!(LayoutMode::from_config(Some("full")), LayoutMode::Full);
        assert_eq!(LayoutMode::from_config(Some("list")), LayoutMode::Full);
        assert_eq!(LayoutMode::from_config(Some("wide")), LayoutMode::Wide);
        assert_eq!(LayoutMode::from_config(Some("tall")), LayoutMode::Tall);
        assert_eq!(LayoutMode::from_config(Some("auto")), LayoutMode::Auto);
    }

    #[test]
    fn layout_cycle_wraps_after_three_visible_modes() {
        let full = LayoutMode::Full;
        let wide = full.next(120, 40);
        let tall = wide.next(120, 40);
        assert_eq!(wide, LayoutMode::Wide);
        assert_eq!(tall, LayoutMode::Tall);
        assert_eq!(tall.next(120, 40), full);
        assert_eq!(full.resolve(120, 40), ResolvedLayout::Full);
    }

    #[test]
    fn auto_advances_from_its_resolved_layout() {
        assert_eq!(LayoutMode::Auto.next(120, 40), LayoutMode::Tall);
        assert_eq!(LayoutMode::Auto.next(80, 50), LayoutMode::Full);
    }
}
