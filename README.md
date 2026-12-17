<p align="center"><img src="build/appicon.png" width="96" alt=""></p>

<h1 align="center">DB Viewer</h1>

<p align="center">A fast, keyboard-first desktop database viewer for PostgreSQL, MySQL and SQLite.<br>Built with Rust and GPUI.</p>

<p align="center">
  <a href="https://github.com/AVMG20/dbviewer/releases/latest">Download</a> ·
  <a href="https://dbviewer.bitploy.nl">Website</a>
</p>

![DB Viewer](site/assets/table-dark.webp)

## Features

- **Projects** with multiple connections, each with an optional color that tints its tabs
- **Read-only connections**, enforced in the UI, the backend and the database session
- **Staged editing**: inline edits, row inserts and deletes are only written on Save, in one transaction
- **Sidebar filter**: type to filter tables and columns of the open databases; tables expand to show their columns, Esc clears it
- **Jump anywhere** with Cmd/Ctrl+K: tables, columns (`orders total`), connections, saved queries and recent tables
- **Filtering** with raw SQL `WHERE` / `ORDER BY` (highlighting and completion), quick find, per-column filters
- **SQL console** with schema-aware autocomplete, formatting, export, history, saved queries and EXPLAIN; asks before UPDATE/DELETE without WHERE and before writes on red (production) connections
- **AI** through an agent CLI you are already logged in to: Claude Code (`claude`), Codex (`codex`) or Antigravity (`agy`), picked with a model per provider in Settings → AI: Cmd/Ctrl+\ writes or changes SQL inline, fix failed queries, plain-language table filters, explain a query or its EXPLAIN plan, and convert between dialects; console tabs and saved queries are named by their own provider and model (e.g. Claude `haiku`). Optional local [Ollama](https://ollama.com) (off by default) only powers inline ghost-text suggestions while you type
- **Selection totals**: count, sum, average, min and max of the selected cells in the status bar
- **Foreign keys**: Cmd/Ctrl-click a value to open the referenced row; mouse back/forward to return
- **Copy as** TSV, CSV, JSON, SQL INSERT or Markdown; paste TSV/CSV from a spreadsheet
- **Connections** over TCP, Unix socket or SSH tunnel (agent, `~/.ssh/config`, default keys); paste a connection URL or Laravel `.env` to fill the form
- **Settings** (Cmd/Ctrl+,): theme, zoom, row height, page size, NULL and date display; all shortcuts under Cmd/Ctrl+/

## Install

Grab `DB-Viewer-macos-universal.zip` (Apple Silicon + Intel) from the [latest release](https://github.com/AVMG20/dbviewer/releases/latest).

Release builds are not code-signed, so macOS asks for Keychain access again after each update. After moving the app to Applications:

```sh
xattr -dr com.apple.quarantine "/Applications/DB Viewer.app"
```

## Build from source

Requirements: a stable [Rust](https://rustup.rs) toolchain and the Xcode command line tools.

```sh
cargo run                        # debug build
cargo test --workspace           # tests (live database tests skip themselves without testdata/)
./bundle.sh                      # release build in target/DB Viewer.app
./bundle.sh --install            # same, and copies it to /Applications
./bundle.sh --universal          # Apple Silicon + Intel in one app (used by CI)
```

The release build from `./bundle.sh` keeps saved passwords in the Keychain. Run `scripts/setup-signing.sh` once before your first bundle so every build is signed with the same identity. After each rebuild macOS still asks for your login password once when the app first reads the Keychain: a self-signed certificate has no Team ID, so macOS ties Keychain access to the exact build. Click Always Allow and that build won't ask again. Copied to another Mac, these builds still need the quarantine step above.

## Releases

Pushing a tag like `v0.2.0` runs [the build workflow](.github/workflows/build.yml), which builds the universal macOS app and publishes it to a GitHub release.

## License

[MIT](LICENSE)
