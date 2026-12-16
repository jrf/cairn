# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project overview

cairn is a CLI/TUI bookmark manager for web URLs, written in Rust. A library is a single SQLite file — the source of truth for bookmarks, tags, article text, and the FTS5 search index, all kept consistent by transactions. Multiple processes may use one library concurrently.

Architecturally, cairn closely mirrors [grimoire](../grimoire) — a paper reference manager — but adapted for web URLs instead of PDFs.

## Build commands

- `cargo build` — debug build
- `cargo build --release` — release build
- `cargo run -- <args>` — run CLI with arguments
- `cargo clippy` — lint
- `cargo fmt --check` — check formatting
- `just install` — release build + copy to `~/.local/bin/cairn` + codesign on macOS

## Architecture

### Module overview

- **main.rs** — CLI entry point (clap). Bare invocation opens the TUI; subcommands `add`, `import`, `migrate`, `tag list|rename`, `libraries`, `reindex`, `validate`, `rm`, `restore`, `trash list|empty`, `backup`.
- **db.rs** — `Store`: the only code that touches the database. Schema, versioned updates, tags, trash, FTS, integrity checks, backup.
- **capture.rs** — Save-before-fetch workflow; merges fetched metadata with a version-checked update.
- **import.rs** — Parse Netscape bookmark HTML exports and URL lists; bulk insert in one transaction with folder-derived tags.
- **migrate.rs** — One-way copy of a legacy folder library (`{slug}/info.toml`, `article.txt`, `.trash/`) into a database. Never modifies the source.
- **model.rs** — `Bookmark` struct. The core data type used by every other module.
- **metadata.rs** — TOML view of a bookmark (for the `e` editor) and legacy `info.toml` reading.
- **tui.rs** — Interactive TUI (ratatui). Browse/Search modes, combined FTS/fuzzy filtering, tag/theme/library popups, dedup workflow, preview pane, live reload on external writes.
- **fetch.rs** — Fetch HTML, extract OpenGraph / meta-tag metadata (title, description, author, site, year).
- **urls.rs** — HTTP(S) validation and canonical keys for duplicate detection.
- **config.rs** — Load `~/.config/cairn/config.toml`. Named `[libraries]` and `resolve_library` (`--library` > `$CAIRN_LIBRARY` > `library` > `default_library_path()`, i.e. `$XDG_DATA_HOME/cairn/bookmarks.db` or `~/.local/share/cairn/bookmarks.db`, also on macOS).
- **theme.rs** — Grimoire-compatible semantic theme system. Loads a configured theme path directly, uses an explicit theme catalog for the session-only picker, and falls back to terminal colors.
- **validate.rs** — Integrity checks (SQLite integrity, FTS consistency, metadata) with an explicit `--fix`.

### Core design principles

- **The database is truth, and every change is one transaction.** Writes use `BEGIN IMMEDIATE` (writers queue on the lock instead of failing mid-way); the FTS row is updated in the same transaction as the data, so search never drifts. Bulk operations (`import`, `migrate`, `tag rename`) are a single transaction: all or nothing.
- **Concurrent use is safe.** `UNIQUE` on the canonical URL key (for live rows) makes duplicates impossible across processes. Every bookmark has a `version`; `Store::update` takes the version it was based on and fails with `StaleWrite` otherwise. Never write without a version check, and never hold a transaction across network I/O (fetch first, then a version-checked update).
- **Capture before enrichment.** A valid URL is written before network metadata fetching, so an offline or blocked fetch does not lose the bookmark.
- **Defaults over config.** Library at `~/.local/share/cairn/bookmarks.db`, `$EDITOR` for editing, `open` for URLs. Config is optional.

### Database schema (db.rs)

- `bookmarks` — `id`, `slug UNIQUE`, `url`, `url_key` (unique among live rows), metadata columns, `authors` (JSON array), `article`, `version`, `created_at`, `updated_at`, `deleted_at` (non-null = in trash).
- `tags (id, name UNIQUE)` and `bookmark_tags (bookmark_id, tag_id, position)`. Tags are normalized by `db::normalize_tag` (lowercase, `-` for spaces, no `&`).
- `bookmarks_fts` — FTS5 over title, description, authors, site, tags, url, article; `rowid` = `bookmarks.id`, refreshed by `refresh_fts` inside each write.
- `PRAGMA application_id` marks cairn databases; `user_version` is the schema version (`SCHEMA_VERSION`), migrated forward in `Store::migrate_schema`.

Slugs: `{site-slug}-{title-slug}`, with `-2` suffix on collision; stable after edits.

### TUI modes

The TUI has two input modes: **Browse** (single-key shortcuts) and **Search** (typing filters the list). The TUI holds the active `Library` and its `Store` in `App`; every operation must use them (never re-resolve from config), since `L` can switch libraries mid-session. Entries are keyed by bookmark `id` (never list position). Background workers do network I/O only, or open their own `Store`; results are saved with a version check. The event loop polls `Store::change_token` about once a second and reloads when another process wrote. The `LayoutMode` auto-detects terminal aspect ratio with manual `wide`/`tall` override.

### Editable bookmark view (TOML, via `e`)

```toml
url = "https://example.com/article"
title = "Article Title"
description = "From meta tags."
authors = ["Author Name"]
site = "example.com"
year = 2025
tags = ["tag1", "tag2"]
added = "2026-05-22"
```
