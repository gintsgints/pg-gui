# Changelog

## v0.12.0

### New features

- **Tabs per connection** — switching connection parks the whole tab bar with its sessions and message log, so runs and open transactions keep going and come back on return
- **Background activity** — the status bar shows work on parked connections (running, open transaction, done, failed) and switches there on click; the connection picker marks them too
- **Run tabs** (`cmd-shift-enter`) — Run Scripts executes the batch in a tab of its own, one row per script with status, statement count and time, and per-script results and log
- **Parameterized queries** (`cmd-option-enter`) — `$n` placeholders filled from a dialog, `@param` comments or a pasted server-log `Parameters:` line, remembered per file
- **Plain-text files** — any file can be opened; non-SQL files open as plain text without SQL language features
- **Message log timestamps** — every line starts with its time, drawn muted
- **Scroll to last line** — a button in the log view jumps to the newest line
- **Active tab marker** — a line along the top edge of the active tab
- **Copy with column names** — copying the whole results table includes the header row
- **Quit guard** — quitting while a tab runs SQL offers Keep Running or Stop & Quit
- More default snippets for index status

### Fixes

- Each tab shows only its own message log lines
- cmd-q while a dialog is open no longer quits past running SQL
- AI requests retry over IPv4 when IPv6 is blocked

### Other

- Moved to gpui-kit `my_fixes5` and postgres-language-server `pg_gui_3` (tree-sitter 0.27)
- README no longer links to `scenario.md`
- Deterministic e2e test for closing a running tab

## v0.11.0

### New features

- **Data model** — draw the tables around a table and their foreign keys in the bottom panel, or copy them as Mermaid; from a table row's "⇄" or right-click menu in the object browser
- **Data model dialog** — pick direction, depth and tables; mark lookup tables "link only" to show them as tags instead of boxes
- **Interactive drawing** — drag tables, pan and zoom, "+N" to grow the drawing around a table, Fit / Reset layout, Export SVG…
- **Compare Schemas** (Connection ▸ Compare Schemas…) — generate the script that makes this connection's schemas match another saved connection's, Additive or Full, narrowed by object type
- **AI fix** (`cmd-i`) — a statement with errors gets a proposed correction
- **Ask AI** (`cmd-i`) — without errors, describe a change and the statement (or selection) is rewritten; every AI edit is shown as a diff to Apply or Dismiss
- **Continuous results grid** — scrolling fetches the next rows ahead of time; no more pages
- **Row numbers** — the results grid numbers its rows in the left gutter
- **Object browser icons** — schemas, tables and object-type folders carry an icon for their kind

### Fixes

- Escape dismisses hover and diagnostic popovers in the editor
- A run's log is kept when its tab is closed mid-run
- The debugger explains a missing `pldbgapi` extension before starting
- The debugger reaches `pldbgapi` when the connection sets its own `search_path`

### Other

- Feature pages for Data model and Compare Schemas; AI completion page rewritten
- Second sample database for trying Compare Schemas; SQL seed nested under a database folder
- End-to-end coverage for Compare Schemas, Fetch more, the message log and the debugger's `search_path`; text lookup retries on a point-size capture

## v0.10.0

### New features

- **Multi-mode palette** (`cmd-p`) — find a file in the working folder; `>` switches to snippets, `:` to commands (`cmd-shift-p`)
- **Next / previous problem** (`cmd-j` / `cmd-k`) — jump between diagnostics, errors first
- **Multi-row result selection** (`shift-click`, `cmd-click`, `cmd-a`) — select a range, toggle rows or the whole result across pages, and copy it
- **Connection schema** — a Schema field in the connection dialog sets the session's `search_path`
- **Copy Connection** — create a new connection seeded from the current one
- **Masked connection string** — the dialog shows the URL with the password hidden; the copy button still copies it in full
- **Connections keyed by name** — editing or renaming a connection updates one entry instead of adding another
- **Tabs and output per connection** — switching connection parks untitled tabs and every tab's results, and brings them back on return
- **Tab overflow menu** (`» N`) — lists tabs clipped by a narrow window
- **Files panel context menu** — New Script…, New Folder…, Rename…, Delete…, Open and Run Script on each row
- **New Folder and in-app script naming** — create folders and name new scripts without a native dialog
- **Filter clear buttons** — one click empties the database and files panel filters
- **Table columns in the object browser** — expand a table to list its columns
- **Schema-aware language server** — the status bar reports whether the schema cache loaded, and the cache reloads after a refresh or committed DDL
- **Richer completion list** — each item shows its kind, type and schema beside the label
- **Running indicator** — a live indicator while SQL executes, and the log follows its last line during a script run
- **Result size cap** — non-paged result sets stop at `max_result_rows`
- **AI completion retries** — rate-limited requests are retried; empty result sets get a hint
- **Diagnostics log** — `pg-gui.log` next to `config.json`, filtered with `PG_GUI_LOG`; language-server requests and answers can be traced

### Fixes

- Pass the workspace project key to every language-server request
- Keep the database browser's selection, and a filtered match's subtree, across filter changes
- Complete `create view` to the view template
- Stopping the debugger reaches a controller blocked in `pldbg_*` calls
- Highlight positional parameters like `$1`, and PL/pgSQL keywords the SQL grammar misses
- Log text is selectable and copyable
- Show the log when a run returns no rows
- Show the full query in the long-running query snippet
- Completions no longer go silent when the schema cache fails to load
- Log only errors by default

### Other

- `PgGuiApp` split into per-domain modules; one String/anyhow error boundary
- End-to-end UI test suite (`cargo e2e`) covering editor, results, connections, files panel, debugger, explain, export and more
- gpui-component moved to the gpui-kit fork (`my_fixes4`) on gpui-pre 0.3.11
- Feature documentation split into `docs/features/`
