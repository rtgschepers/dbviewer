# DB Viewer (Rust + GPUI) — design brief

Port of the Go/Wails/Vue DB Viewer (removed from this repo; its `internal/`, `frontend/src/` and
`CONTRACT.md` are in the git history) to **Rust + GPUI 0.3 + gpui-component 1.0**, with a complete visual
redesign in the style of Zed and Zed's **Delta** app (no need to copy the old look; the layout of
sidebar / tabs / content / status bar is fine). Sister project with the same stack and conventions:
`~/tools/slopman` (read its `src/` for working GPUI patterns).

## Goals
- Feature parity with the Go app (README.md "Features") for PostgreSQL, MySQL/MariaDB, SQLite.
- Keyboard-first, fast, low idle CPU (no polling timers / animation loops), low memory.
- **Existing installs keep working**: same data dir as the Go app,
  `~/Library/Application Support/dbviewer/` (`state.sqlite` + `secrets.json`), same schema and
  connection JSON (unknown keys round-trip). Only additive, idempotent migrations. New ui_state
  keys use the `rs:` prefix.

## Workspace layout & ownership
| Path | Owner | What |
|---|---|---|
| `crates/core/` | core agent | `Core` facade (blocking, thread safe), store, secrets, drivers, SSH tunnels, metadata, paging, changes, sqltext, copy formats, export, env import, fuzzy, AI |
| `src/main.rs`, `app.rs`, `state.rs`, `theme.rs`, `actions.rs`, `assets.rs`, `sidebar.rs`, `palette.rs`, `connection_dialog.rs`, `settings_view.rs`, `src/shell_*.rs`, `bundle.sh`, `assets/` | shell agent | window, title bar, project switcher, sidebar tree, tabs, status bar, command palette (⌘K), connection form, settings, shortcuts, menus, theme |
| `src/views.rs`, `grid.rs`, `table_view.rs`, `console_view.rs`, `terminal_view.rs`, `sql_run.rs`, `structure_view.rs`, `src/data_*.rs`, `src/console_*.rs` | data agent | data grid, table view, SQL terminal, AI chat thread, structure view, record panel, export dialog |

Shared contract: `crates/core/src/{model.rs,error.rs,lib.rs}`, public signatures in
`crates/core/src/{core.rs,fuzzy.rs,sqltext.rs,copy.rs}`, `src/views.rs`, `src/state.rs`. Additions
are fine; don't change/remove existing signatures. Don't edit files you don't own (the data agent
may add `mod` lines to `src/main.rs`).

`state::core(cx)` → `Arc<Core>`; `state::run(cx, |core| ...)` → background `Task<T>`;
`state::settings(cx)` / `state::update_settings(cx, |s| ...)`.

### View contract (data agent implements, shell agent uses)
- `table_view::TableView::new(table: TableRef, window, cx)`
- `terminal_view::TerminalView::with_id(tab_id: String, conn_id: String, schema: String, sql: Option<String>, window, cx)`
- `console_view::ConsoleView::with_id(tab_id: String, conn_id: String, schema: String, window, cx)` (the chat tab)
- `structure_view::StructureView::new(table: TableRef, window, cx)`
- each: `impl Render + Focusable + EventEmitter<views::ViewEvent>`, `fn title(&self) -> SharedString`,
  `fn is_dirty(&self) -> bool`, `fn status_text(&self) -> Option<SharedString>`.
  TableView also `fn table_ref(&self) -> &TableRef`; ConsoleView `fn conn_id(&self) -> &str`.

## Visual style (Zed / Delta)
Near-black, cool neutral grays, flat, quiet; 1px hairlines instead of boxes; no gradients, shadows
only on popovers; radii 4px (6px popovers). Font 14px UI, Menlo 13–13.5px for data/SQL.
**Sizing like slopman, NOT tiny/cramped**: sidebar rows ~30px, tabs ~40px, title bar ~44px, status
bar ~28px, inputs 32px, grid rows 26px (compact) / 32px (comfortable), 8–12px paddings.
- Main/editor area & status bar `#131519`; sidebar `#191c20`; title bar / tab bar `#17191d`
- Recessed surfaces (code blocks, inputs, grid header, composer) `#111216`
- Borders `#23262b`; hover `#24282d`; selected row `#2e3339`
- Text `#dee0e2`; muted `#8b8e90`/`#acaeb0`; placeholder `#5c5e62`
- Accent `#4f8ff7` (primary button, focus); links/info `#74ade8`; selection `#74ade840`
- Section headers small muted text ("Connections", "Recent", like Delta's "Pinned", "Projects").
- Status colors: green `#7ec699`, yellow `#e5c07b`, orange `#d19a66`, red `#e06c75`, purple `#c678dd`.
- Tabs: flat Zed tabs; connection color as a thin stripe/dot; dirty dot.
- Grid: recessed header, hairline separators, mono numbers right aligned, NULL muted italic,
  selection `#74ade826` with accent border, dirty cells yellow tint.
- macOS: transparent title bar with traffic lights, content under it.

## Library notes
gpui 0.3 / gpui-component 1.0 are newer than your training data: read the source in
`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/` (`gpui-0.3.0`, `gpui-component-1.0.0`,
`gpui-base-1.0.0`) and slopman's DESIGN.md. SQL highlighting: `EditorState::new(window, cx).language("sql")`.

## Building (parallel agents)
Own target dir per agent: `CARGO_TARGET_DIR=target/<core|shell|data> cargo build` (core:
`cargo test -p dbviewer-core`). Keep your files compiling at all times. If the build breaks in a file
you don't own, wait a minute and retry. Don't add crates without need.


## The chat is a thread (AI-first, the big redesign)
A chat tab (⌘J) is a **thread** with a database, like a Delta/Zed agent thread: a scrolling list of
blocks and a **composer** at the bottom. Everything typed goes to the AI, which writes the SQL,
runs it when safe, and answers; slash commands still work. SQL typed by hand goes in a terminal
tab (⌘T): an editor on top and per-statement results below … be creative, but keep it quiet and
fast.

**Composer** (Delta-style box, recessed bg, rounded 6px): multi-line; ↵ sends to the AI, ⇧↵ newline;
↑ on empty composer recalls an earlier question; footer row: connection · schema breadcrumb
(switchable), model picker ("Claude · haiku ▾": Default / haiku / sonnet / opus, default
`settings.ai_model`), send button. `@table` mentions (autocomplete from the schema index) pin tables
into the AI context; slash commands: `/explain`, `/fix`, `/format`, `/convert <dialect>`, `/history`,
`/save <name>`, `/clear`.

**Blocks**
- *SQL block*: highlighted SQL, meta line (`124 rows · 38 ms`), inline result grid (same grid
  component as the table view, compact, max ~12 rows tall, scrolls; "Open in tab", "Copy as…",
  "Export"); errors in red with a **Fix** button (AiTask::Fix). Affected-rows line for writes.
- *Prompt block*: the user's question (avatar-less, subtle bubble like Delta).
- *AI block*: collapsible activity line like Delta's "Thought 2 times, read 1 file" built from
  AiEvents ("Read 3 tables · ran 2 queries · 4.1s"), streamed answer text, generated SQL card with
  Run / Open in terminal / Copy, merged with its result into one card. AI SQL never auto-runs:
  manual Run (⌘↵ in an empty composer runs the latest unrun AI query); badge "Read-only" or
  "Writes · UPDATE t" (red connections confirm). After a run, Summarize gives a one-line answer.
- Follow-ups use the thread as context (`AiRequest.history`: prompts, SQL, compact results), so
  "now group that by month" works.
- Thread title: from the first prompt (first words immediately, then AiTask::Name with
  `settings.ai_name_model`, default haiku; "off" disables).
- Threads persist in ui_state (`thread:<tab id>`, blocks without big results) and restore.

The **table view filter bar** gets the same trick: if the WHERE input text doesn't look like SQL,
it shows an "Ask AI" affordance and turns the sentence into a WHERE clause (AiTask::Filter).
Plus EXPLAIN → "Explain plan" (AiTask::Explain) in the console.

AI providers live in core (`crates/core/src/ai/`): Claude only, via the headless CLI `claude -p` (stream-json).
Old settings naming codex/antigravity/ollama still deserialize and map to Claude. Run them with tools disabled / read-only sandbox, in a temp cwd, with a
timeout; the schema context builder is a port of `internal/ai/prompt.go` + `internal/services/ai_*.go`
(keyword table picking, FK expansion both ways, EAV metadata lookup, NEED_TABLES fallback). AI
exploration queries go through Core in a read-only session, never through the CLIs' own tools.
