# Connection workspaces

Design record for issue #46 ("Can pg-gui keep two database connections
active?"). Today a connection switch tears every tab's session down
(`apply_connection` bumps `db_epoch` and sets each `session` to `None`): a run
in flight keeps executing on the server, but its output is discarded, it can no
longer be cancelled, and — with autocommit off — its work is rolled back when
the orphaned session drops. An idle open transaction is rolled back the same
way. Nothing warns. This record replaces that model. Each section is a decision
taken during design review, with the reasoning behind it.

## 1. A tab belongs to the connection it was opened under

Every tab — untitled *and* file-backed — belongs to one connection, identified
by `config::connection_key` as today. Selecting a connection shows exactly the
tabs opened under it; the others are parked with their own connections. This
extends the existing park (which takes only untitled tabs and the output of
file tabs) to whole tabs.

Rejected: one connection per tab with the picker, browser and LSP following the
active tab. It keeps every tab on screen, but the object browser, the language
server's schema cache and the status bar would have to re-target on every tab
switch, and "which database does this button act on" stops having one answer
per window.

## 2. Sessions survive a switch

A parked tab keeps its `db::Session`. A run in flight keeps running and keeps
reporting into its own tab; an open transaction stays open, and Commit /
Rollback work when its connection is selected again. Nothing is torn down by a
switch, so `db_epoch` and its discard paths go away.

Editing the URL of the connection we are on is still a teardown — the sessions
point at the old server. That path gets the guard the close path already has
(`prompt_running_before_close`): if any of the connection's tabs is running or
inside a transaction, prompt Cancel / Stop & Apply (Roll Back & Apply). A rename
alone keeps the sessions.

## 3. Mechanism: one workspace per connection, swapped in

```rust
struct Workspace {
    tabs: Vec<EditorTab>,          // live entities, sessions included
    active_tab: usize,
    conn_log: VecDeque<LogLine>,
}
// PgGuiApp
workspaces: HashMap<String, Workspace>,   // parked, by connection key
```

The active connection's tabs stay in `self.tabs` / `self.active_tab` /
`self.conn_log`, so the index-based UI code (tab bar, cycling, close, save,
~100 `self.tabs[ix]` sites) is untouched. A switch `mem::swap`s the outgoing
set into `workspaces[previous]` and takes `workspaces[key]` out. Tabs keep
their ids across a park, so `retag_log`, the positional `ParkedResults`
alignment and the "re-created under a new id" handling all disappear.

Rejected: one flat `Vec<EditorTab>` with a connection field and a filtered tab
bar. Cleaner model, but every index (`active_tab`, cmd-1…9, reorder, the
`config.tabs` mirror) would need a visible-to-absolute mapping.

Run callbacks currently resolve their tab with `tab_index_by_id`, which only
searches `self.tabs`; a miss means "tab closed". It becomes a lookup over the
active set *and* the parked workspaces (`tab_by_id_mut` returning the tab plus
which log to write into), so `on_run_event`, `settle_session`, `on_query_ok`,
`on_query_error` and fetch-more land on a parked tab exactly as on a visible
one. Status-bar messages and error dialogs from a parked tab are suppressed and
replaced by the background indicator (section 6); the error stays in that tab's
log for when the user comes back.

## 4. Persistence

`config.tabs` stays the active connection's tabs. `config.parked_tabs` becomes
`BTreeMap<String, ParkedWorkspace>` holding full `ScriptTab`s (script, file,
disk_time) plus the active index, so parked file tabs — including unsaved edits
— survive a restart like untitled ones do. Old configs (a `Vec<ParkedTab>` of
untitled scripts with slot indices) migrate on load: scripts become untitled
`ScriptTab`s in slot order. Sessions, results and logs are runtime-only, as
today.

The config watcher's externally-edited-`connection_string` swap uses the same
workspace swap.

## 5. The same file under two connections: separate buffers

Opening file X while on B when X is already open under A opens a second,
independent tab on X. No shared buffer. The existing disk-change machinery
covers the conflict: each tab tracks its own `disk_time`, `check_tab_files`
reloads a clean tab silently and flags a dirty one `diverged`, and saving a
diverged tab prompts before clobbering. The one addition: `check_tab_files`
must also run over a workspace when it is swapped in (it only walks
`self.tabs`), so a tab parked across a save on the other connection is
reloaded or flagged on return.

The quit guard (`dirty`) must cover parked workspaces too, and the prompt must
say which connection each unsaved file is under.

## 6. Background work is visible

- Status bar: a segment such as `⟳ 1 running on prod` (and `txn open on prod`
  for an idle open transaction) whenever a parked workspace has a running tab
  or a session inside a transaction. Clicking it switches to that connection.
- Connection combo: entries with running work or an open transaction carry a
  marker beside their name.
- A background run that finishes or fails updates the segment (`prod: done`,
  `prod: failed`) instead of raising a dialog over an unrelated connection.

## 7. Script runs get their own tab

Run Selected Scripts (cmd-shift-enter, Connection ▸ Run Selected Scripts, the
files panel's Run Script) no longer streams into the active editor tab. After
the existing confirmation (`prompt_run_scripts`) it opens a **run tab** in the
current connection's workspace:

- One row per script: status (queued / running / ok / failed / skipped),
  elapsed time, statement count, and rows affected where reported.
- Selecting a row shows that script's log lines and result sets in the bottom
  panel (Data / Log as usual). The tab-level log keeps the `▶ <path>` headers.
- Stop cancels the running script; the rest become skipped.
- Each batch opens a new run tab, which stays until closed. Run tabs park with
  their connection (their run keeps going in the background like any other
  tab) but are not persisted across a restart.

Session: the run tab opens its own connection, independent of every editor
tab's session and transaction, in autocommit, stopping at the first failure —
the `psql -v ON_ERROR_STOP=1` behaviour `run_files` already has.

Shape: `EditorTab` gains a kind — editor or run — rather than run tabs living in
a second list, so the tab bar, ordering, closing and parking stay one code
path. Editor-only operations (save, format, LSP sync, breakpoints, params) skip
a run tab. The `config.tabs` mirror skips run tabs on serialization, keeping
the index alignment in memory.

## 8. Phasing

1. Workspaces (sections 1–5) — **done**: swap model, whole-tab parking, sessions
   survive, run callbacks reach parked tabs, persistence and migration, URL-edit
   guard, quit guard over parked tabs. e2e: `connections` scenarios for parking
   file tabs and restoring them; a database-backed one that switches away
   mid-run and finds the result on return.
2. Background indicator (section 6) — **done**.
3. Run tab (section 7) — **done**: `run_batch` reports per-file outcomes (`RunEvent::FileDone`). Rows show statements and time; rows affected is not reported.

Each phase ships on its own; phase 1 alone resolves the data-loss bug.
