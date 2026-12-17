# cairn

A fast TUI bookmark manager for web URLs.

A library is a single SQLite file (`~/.local/share/cairn/bookmarks.db` by default) holding every
bookmark, its tags, extracted article text, and a full-text search index.
Every change is one transaction, so bulk operations such as importing or
renaming a tag either fully happen or not at all. Several programs can use the
same library at once: writes queue rather than conflict, duplicate URLs are
impossible, and an edit based on stale data is refused instead of silently
overwriting a newer change. The TUI picks up changes made by other programs
while it is open.

## Install

Requires Rust.

```
cargo install --path .
```

Or with just:

```
just install
```

## Usage

```
cairn                                  # browse library
cairn rust                             # browse with "rust" pre-filled
cairn search rust async                # best matches, one "slug<TAB>title" per line
cairn search '#reading' -n 5           # #tag narrows; -n limits (default 20, 0 = all)
cairn list --tag reading               # every bookmark (or with these tags), newest first
cairn show <slug-or-url>               # one bookmark in full; --article adds the page text
cairn add https://example.com/article  # save immediately, then fetch metadata
cairn update <slug-or-url> --title T --add-tag a --remove-tag b   # --dry-run to preview
cairn import bookmarks.html            # import a browser bookmark export
cairn import urls.txt -t reading       # import a URL list, tagging each bookmark
cairn tag list                         # tags with bookmark counts
cairn tag rename old new               # rename (or merge) a tag everywhere, atomically
cairn backup snapshot.db               # consistent copy, safe while others write
cairn reindex                          # rebuild the full-text search index
cairn libraries                        # list configured libraries
cairn -L work                          # browse the "work" library
cairn -L work add https://example.com  # any command accepts --library/-L
cairn validate                         # check library integrity
cairn validate --fix                   # auto-fix issues
cairn rm <slug>                        # move bookmark to the trash
cairn rm <slug> --yes                  # skip confirmation
cairn restore <slug>                   # restore bookmark from the trash
cairn trash list                       # show trashed bookmarks
cairn trash empty                      # permanently delete the trash
cairn migrate ~/Bookmarks              # copy an old folder library into the database
```

Adding a valid HTTP(S) URL saves it before attempting a network request. If metadata fetching fails, the bookmark remains saved and can be
enriched later with `r`. URLs are compared canonically, so common variants such
as tracking parameters, fragments, `www`, or HTTP versus HTTPS do not create
duplicate records.

`cairn import` reads the Netscape bookmark HTML that Chrome, Firefox, Safari,
and Edge produce via "Export bookmarks", or a plain text file with one URL per
line (`-` reads stdin). Folder names become tags (browser containers such as
"Bookmarks bar" are ignored), and `TAGS`, `ADD_DATE`, and descriptions are kept.
Imports are offline by default; pass `--fetch` to also fetch metadata and article
text, or `--dry-run` to preview. Duplicates — within the file or against the
library — are skipped, so re-running an import is safe.

## Scripts and AI agents

`search`, `list`, `show`, `update`, `add`, `tag list`, `tag rename`, `rm`, `restore`,
`trash list` and `libraries` take `--json` and print one object on stdout,
the same shape as grimoire's:

```json
{ "ok": true, "data": …, "warnings": [], "errors": [] }
```

On failure the exit code is 1 and the object is `{"ok": false, "data": null,
"errors": ["…"]}`. Notes for people (such as "3 of 40 matches") go to stderr,
so stdout is only the result. A bookmark's `slug` is the handle for `show`,
`rm` and `restore`; `show` also accepts its URL. `search` returns
`{"total", "results"}`, ranked as in the TUI.

```
cairn search --json 'rust async' -n 5 | jq -r '.data.results[] | "\(.slug) \(.url)"'
cairn add --json https://example.com/article   # data: {created, bookmark}
cairn update --json <slug> --add-tag reading   # data: {slug, changed, applied, changes, bookmark}
```

`update` sets `--title`, `--url`, `--description`, `--author` (repeatable;
replaces the list), `--site` and `--year`, clears them with `--clear-…`, and
adds or removes tags with `--add-tag`/`--remove-tag` (removals first). Each
entry in `changes` is `{field, before, after}`. It saves only if the bookmark
is unchanged since it was read, so an edit made meanwhile in the TUI or the
extension is not overwritten. Updating to the values a bookmark already has
succeeds with `changed: false`.

Without a terminal, cairn never waits for input: `cairn QUERY` (which would
open the TUI) fails with a pointer to the subcommands, and `rm` and `trash
empty` fail unless given `--yes`. Commands that print reports for people
(`import`, `reindex`, `validate`, `backup`, …) refuse `--json` instead of
ignoring it.

## Chrome extension

The extension in [`extension/`](extension/) saves the current tab from
Chrome's toolbar. It reads the page in the browser, where you are already
logged in, so pages behind a login or SSO get their real title,
description, and text. `cairn add` can't fetch those.

Set it up once:

```
cairn browser install          # or: cairn -L work browser install
```

This writes the extension (built into cairn) to
`~/.local/share/cairn/chrome-extension` (and `firefox-extension`), and tells
each installed browser (Chrome, Edge, Brave, Chromium, Arc, Firefox) how to
start cairn. Then in `chrome://extensions` (or `edge://extensions`), turn on
**Developer mode** and click **Load unpacked** on that folder. In Firefox, use
**Load Temporary Add-on** in `about:debugging`, or `just ext-sign` (from this
repo) for a signed `.xpi` that stays installed.

```
cairn browser status           # which browsers are connected, to which library
cairn browser uninstall        # disconnect every browser
```

From the repo, `just browser` installs cairn and connects in one step;
`just ext-lint` and `just ext-package` check and zip the extension.

- **Click the toolbar icon** (or press ⌘⇧S) to open the popup. For a new
  page you can change the title and add tags (with suggestions from your
  library), then press **Save** or Enter. Nothing is saved until then: Esc
  or clicking away leaves the library alone.
- For a page **already in cairn**, the same popup edits the bookmark or
  moves it to the trash. Those edits are saved when the popup closes.
- **⌘⇧Y** saves without opening the popup.
- A **✓ on the icon** means the current page is already in cairn.

Chrome starts `cairn` only for each save or lookup (native messaging):
nothing runs in the background, and an open TUI shows new bookmarks
within a second. The extension uses whichever library was active when you
ran `cairn browser install`; run it again with `-L` to switch. After
upgrading cairn, run `cairn browser install` again and click reload on the
extension's card.

Search combines fuzzy matching over visible metadata with FTS5 matches across
title, description, authors, site, tags, URL, and extracted article text.

### TUI keybindings

| Key      | Action                                |
|----------|---------------------------------------|
| `j / k`  | Move down / up                        |
| `g / G`  | Jump to top / bottom                  |
| `/ or i` | Enter search mode                     |
| `enter`  | Open URL in browser                   |
| `e`      | Edit bookmark (as TOML) in `$EDITOR`  |
| `y`      | Copy URL                              |
| `Y`      | Copy as markdown link                 |
| `a`      | Add bookmark (URL)                    |
| `r`      | Re-enrich selected (refetch metadata) |
| `R`      | Enrich all with missing fields        |
| `s`      | Cycle sort (added/site/title, year if any bookmark has one) |
| `S`      | Reverse sort direction                |
| `d`      | Deduplicate library                   |
| `D`      | Move selected bookmark to trash       |
| `I`      | Reindex library                       |
| `V`      | Validate library (read-only)           |
| `t`      | Browse tags                           |
| `w`      | Switch library                        |
| `L`      | Cycle layout: full, wide, tall        |
| `T`      | Switch theme                          |
| `c`      | Clear search and tag filter           |
| `?`      | Help                                  |
| `q`      | Quit                                  |

## Library storage

Each library is one SQLite database file. While cairn is running, SQLite keeps
`-wal` and `-shm` files next to it; they are folded back in when the last cairn
process exits. Copy a library with `cairn backup`, not `cp`, so the snapshot is
consistent even while it is being written.

Each bookmark has a stable slug, `{site-slug}-{title-slug}` (with a `-2` suffix
on collision), used by `cairn rm` and `cairn restore`.

Pressing `e` opens the bookmark in `$EDITOR` as TOML:

```toml
url = "https://example.com/article"
title = "Article Title"
description = "Brief description from page meta tags."
authors = ["Jane Doe"]
site = "example.com"
year = 2025
tags = ["rust", "tui"]
added = "2026-05-22"
```

Saving writes it back in one transaction. If another program changed the
bookmark while you were editing, the save is refused and your text is kept in
a temporary file, so nothing is lost.

Tags are lowercase, with spaces turned into `-` and `&` dropped
(`ML & Vision` becomes `ml-vision`).

### Migrating from a folder library

Older versions stored one directory per bookmark (`info.toml` +
`article.txt`). Copy such a library into a database with:

```
cairn migrate ~/Bookmarks
```

The folders are only read, never changed; trashed bookmarks come along to the
database trash. Delete the folder once you are happy with the result.

## Configuration

Optional. cairn works without any config file.

`~/.config/cairn/config.toml`:

```toml
library = "personal"        # a .db path, or a name from [libraries]
editor = "hx"               # defaults to $EDITOR
browser = "open"            # defaults to $CAIRN_BROWSER or "open"
theme = "~/.config/themes/tokyo-night-moon.toml"
theme_catalog = "~/.config/themes/catalog.toml"
layout = "full"             # full (default), wide, tall, auto
```

### Multiple libraries

Each library is an independent database file. Name them in config to switch
between them:

```toml
library = "personal"        # which one opens by default

[libraries]                 # listed in this order in the picker
personal = "~/.local/share/cairn/bookmarks.db"
work = "~/.local/share/cairn/work.db"
```

Press `w` in the TUI to switch libraries, or pass `--library`/`-L` with a name
or a `.db` path to any command. Selection order: `--library` >
`$CAIRN_LIBRARY` > `library` in config > `$XDG_DATA_HOME/cairn/bookmarks.db`
(`~/.local/share/cairn/bookmarks.db` when `XDG_DATA_HOME` is unset); `$CAIRN_LIBRARY` and
`library` accept either a name or a path. A new library file is created on
first use.

`theme` is loaded directly. `theme_catalog` contains an explicit `themes = [...]`
array used by the picker. Cairn never scans a theme directory. Picker changes
apply to the current session only and never rewrite `config.toml`; edit `theme`
directly to change the startup theme. The files in [`themes/`](themes/) are
examples. If `theme` is unset or its file cannot be loaded, Cairn uses terminal
colors.

The palette's `bg` color fills the interface background; `[ui].background` can
name a different palette color when needed. Cairn resolves the same shared
palette names and semantic UI roles as Grimoire, including `cursor_bg` taking
precedence over `selection`.

Environment variables: `$CAIRN_LIBRARY`, `$CAIRN_BROWSER`, `$EDITOR`.
