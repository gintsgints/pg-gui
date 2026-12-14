# pg-gui

A small desktop app for editing and executing PostgreSQL scripts, built with
[GPUI](https://www.gpui.rs) (Zed's UI framework) and
[gpui-component](https://github.com/longbridge/gpui-component).

![pg-gui editing a SQL script](assets/screen1.png)

## Features

- **[SQL editor](docs/features/sql-editor.md)** — tree-sitter highlighting,
  line numbers, find and replace
- **[Language support](docs/features/language-server.md)** — completions,
  hover, diagnostics and formatting from the embedded Postgres Language Server
- **[Executing scripts](docs/features/running-queries.md)** — `cmd-enter` runs
  the selection or the statement at the cursor into a virtualized result table
- **[Parameterized queries](docs/features/parameters.md)** — `$n` values from
  a dialog, `@param` comments or a pasted server-log `Parameters:` line,
  remembered per file
- **[Copying from the results grid](docs/features/results-copy.md)** — `cmd-c`
  on a cell, row or column
- **[Message log](docs/features/message-log.md)** — timestamped, per tab,
  with per-statement timings and the server's own `RAISE NOTICE` output
- **[Transactions](docs/features/transactions.md)** — per-tab autocommit,
  Commit / Rollback, Cancel Query
- **[Exporting results](docs/features/export.md)** — every row as CSV or as a
  runnable `INSERT` script
- **[Database object browser](docs/features/object-browser.md)** — `cmd-1` for
  schemas, tables, views, routines, sequences and types
- **[Data model](docs/features/data-model.md)** — draw the tables around a
  table and their foreign keys, or copy them as Mermaid; export SVG
- **[Compare Schemas](docs/features/compare-schemas.md)** — generate the script
  that makes this connection's schemas match another's
- **[Go to Definition](docs/features/go-to-definition.md)** — cmd-click a name
  in the editor to open its source
- **[Query plan flame graph](docs/features/query-plan.md)** — `cmd-e`, or
  `cmd-shift-e` with `EXPLAIN (ANALYZE, BUFFERS)`
- **[PL/pgSQL step debugging](docs/features/debugging.md)** — `cmd-shift-d`,
  breakpoints, variables and call stack via pldebugger
- **[Connection manager](docs/features/connections.md)** — named connections,
  inline Test Connection, tabs parked per connection with their
  sessions, so runs and transactions survive a switch
- **[Opening and saving scripts](docs/features/files.md)** — native dialogs,
  one tab per file, dirty and changed-on-disk prompts; non-SQL files open as
  plain text
- **[Palette](docs/features/palette.md)** — `cmd-p` finds a file in the
  working folder; `>` switches it to snippets, `:` to commands
- **[Snippets](docs/features/snippets.md)** — `New:` templates with tab stops,
  extendable with your own `.sql` files
- **[Creating scripts in place](docs/features/new-scripts.md)** — the "+" on
  the files panel's title row or on a folder
- **[Running scripts from the files panel](docs/features/run-scripts.md)** —
  `cmd-shift-enter` for a batch, in a run tab of its own, that stops at the
  first failure
- **[Maximizing a pane](docs/features/maximize.md)** — `cmd-shift-m` fills
  the window with the editor or the results panel, and restores the layout
- **[Themes](docs/features/themes.md)** — Catppuccin Mocha and Latte, or
  follow the system
- **[AI completion](docs/features/ai-completion.md)** (optional) — fix a
  statement with errors, or change it on request, with the Claude API; every
  edit is shown as a diff to apply or dismiss

## Running

```sh
cargo run
```

The first build is slow: the embedded language server compiles `libpg_query`
from source, which needs a working C toolchain and libclang.

## Logging

The app writes a diagnostics log next to `config.json` —
`~/Library/Application Support/pg-gui/pg-gui.log` on macOS, `~/.config/pg-gui/pg-gui.log`
on Linux — and the same lines to stderr, so a `cargo run` shows them in the terminal
and a launch from Finder still leaves a file to read.

By default it records errors only, from the app and its libraries alike.

`PG_GUI_LOG` widens or narrows that, in the usual `target=level` syntax —
a bare level sets the default, `target=level` overrides one module tree, and the
levels are `error`, `warn`, `info`, `debug` and `trace`:

```sh
PG_GUI_LOG=debug cargo run                      # everything from debug up
PG_GUI_LOG=warn,pg_gui=trace cargo run          # all of pg-gui, warnings elsewhere
PG_GUI_LOG=pgls_workspace=debug cargo run       # just the language server
PG_GUI_LOG=off cargo run                        # nothing at all
```

## Test database

A disposable Postgres with sample data (customers/orders) is included. It is a
custom image (`docker/Dockerfile`) — `postgres:17` plus the
[pldebugger](https://github.com/EnterpriseDB/pldebugger) extension compiled from
source — so the first start builds the image:

```sh
docker compose up -d --build --wait
```

It listens on port **5433** (to avoid clashing with a local server on 5432).
Connect with:

```
postgres://pgui:pgui@localhost:5433/pgui_test
```

Preloaded libraries: `pg_stat_statements` and `plugin_debugger`. Seed scripts
live in `sql/`, which is mounted as the container's init directory and runs on
first start — they enable the `pg_stat_statements` and `pldbgapi` extensions and
create the sample schema. One folder per object type, one file per object,
`V.<version>__<name>.sql` for what is applied once and `R__<nnn>_<name>.sql` for
what is safe to re-apply, driven by `sql/00-run-init.sh` (see `sql/README.md`).
`docker compose down -v` resets the data.

## Testing

```sh
cargo test                                   # unit tests
cargo test -- --ignored embedded_server      # language server against the test database
```

### UI tests

End-to-end tests in `tests/e2e/` launch the real app and drive it with
keystrokes and clicks through System Events (`osascript`). They are macOS only
and built only behind the `e2e` feature, so a plain `cargo test` never runs
them:

```sh
cargo e2e                    # every scenario
cargo e2e results::          # one module (general, editor, files_panel, ...)
cargo e2e general::new_tab   # one test, by name filter
```

`cargo e2e` is an alias in `.cargo/config.toml` for
`cargo test --features e2e --test e2e -- --test-threads=1`.

Before the first run:

- Give the terminal that runs the tests Accessibility permission (System
  Settings ▸ Privacy & Security ▸ Accessibility). Without it, System Events
  cannot send keys.
- Quit any pg-gui left running by an earlier run, so its window cannot catch
  the keystrokes: `pkill -x pg-gui`.

#### Database scenarios

The scenarios that run SQL (`query`, `db_viewer`, `debugger`, `explain`, ...)
are skipped unless `PG_GUI_E2E_DATABASE` points them at a server you have
already started. The tests never start or provision one:

```sh
docker compose up -d --build --wait
PG_GUI_E2E_DATABASE=docker cargo e2e    # the test database above, on port 5433
PG_GUI_E2E_DATABASE=postgres://user:pass@host:5432/db cargo e2e
```

After changing anything under `tests/e2e/`, lint it with the feature on, since
a plain clippy run does not see that code:

```sh
cargo clippy --all-targets --features e2e -- -W clippy::pedantic -D warnings
```

## AI completion

Set an API key to enable Edit ▸ AI Complete: either `ai_api_key` in
`config.json` or the `ANTHROPIC_API_KEY` environment variable:

```sh
export ANTHROPIC_API_KEY=sk-ant-...
cargo run
```

Place the cursor in a statement (or select some SQL) and press `cmd-i`. Model and
prompt settings are in [docs/features/ai-completion.md](docs/features/ai-completion.md).

## Keybindings

Every command also lives in the application menu bar. Press `cmd-h` (macOS)
or `F1` (Linux) in the app to see this list in a dialog. On Linux, `cmd` is
`ctrl` throughout.

| Key | Action |
| --- | --- |
| `cmd-enter` / `ctrl-enter` | Run the selection or the statement at the cursor |
| `cmd-option-enter` | Run, always asking for the `$n` parameter values |
| `cmd-shift-enter` / `ctrl-shift-enter` | Run the scripts selected in the files panel |
| `cmd-i` / `ctrl-space` | AI: fix or change the SQL at the cursor |
| `cmd-e` / `cmd-shift-e` | Explain the statement / explain it with ANALYZE (runs it) |
| `cmd-shift-f` | Format the script |
| `cmd-/` | Comment or uncomment the line / selection |
| `cmd-j` / `cmd-k` | Next / previous problem (errors first, then warnings) |
| `cmd-f` / `ctrl-f` | Find in the script |
| `cmd-r` / `ctrl-r` | Find and replace in the script |
| `cmd-p` | Go to a file; type `>` for snippets, `:` for commands |
| `cmd-shift-p` | Run a command |
| `cmd-t` | New script tab |
| `cmd-w` | Close the tab |
| `ctrl-tab` / `ctrl-shift-tab` | Next / previous tab |
| `cmd-o` | Open a file (non-SQL files open as plain text) |
| `cmd-s` | Save (Save As on first save) |
| `cmd-1` | Show or hide the database browser |
| `cmd-b` / `cmd-2` | Show or hide the files panel |
| `cmd-3` | Show or hide the results panel |
| `cmd-shift-m` | Maximize the editor or the results panel (whichever has focus) / restore |
| `cmd-c` (results grid) | Copy the selected cell, row or column |
| `shift-click` / `cmd-click` (results grid) | Select a range of rows / toggle one row |
| `cmd-a` (results grid) | Select every result row fetched so far (cmd-c then copies the column names too) |
| `escape` (results grid) | Clear the row selection |
| `cmd-shift-d` | Start debugging a routine |
| `F10` / `F11` | Step over / step into |
| `F5` / `shift-F5` | Continue / stop debugging |
| `cmd-,` | Open `config.json` in the system editor |
| `cmd-plus` / `cmd-minus` | Zoom in / out |
| `cmd-0` | Reset zoom |
| `cmd-h` / `F1` | Show the command help dialog |
| `cmd-q` | Quit |

## License

pg-gui is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. See [LICENSE](LICENSE) for the full text.
