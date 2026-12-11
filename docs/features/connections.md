# Connection manager

Connections are created and edited in a per-field dialog — host, port, user,
password, database, schema — with an inline **Test Connection** check, so a typo is
caught in the dialog instead of on the first query.

The **Schema** field sets the session's `search_path` (comma-separated, e.g.
`app,public`; empty keeps the server default). It is stored in the connection
string as `options=-c search_path=…`, so every connection the app opens —
queries, the browser, the language server — sees the same schemas. A pasted
string in the `--search_path=…` form is read into the field too.

Under the fields the dialog shows the connection string they add up to, with
the password replaced by `****`. The copy button at its right puts the full
string — password included — on the clipboard, ready for `psql` or another
tool.

A connection can be given a **name**. Switch between saved connections from
the combobox in the title bar or from Connection ▸ Recent.

Connection ▸ **Copy Connection…** opens the same dialog seeded with the current
connection's details — password included — and saves the result as a new
entry, so a second database on the same server, or the same database as
another user, is one field away. A named connection's copy starts as
`<name> (copy)`, since keeping the original name would overwrite the
original.

## A connection is its name

A saved connection is identified by its name (or by its URL when it has none),
not by its connection string. Editing a connection is how its URL changes, so
re-pointing a connection at another server updates the one entry instead of
adding a second, and renaming it keeps everything that belongs to it. Two
entries pointing at the same server stay distinguishable in the combobox.

## What switching connection does

Every tab belongs to the connection it was opened under — untitled tabs and
tabs on a file alike. Switching connection parks the whole tab bar and brings
back the one the incoming connection last had, with the same tab selected.

- **Nothing is stopped.** A parked tab keeps its live session: a query or
  script still running keeps going and reports into that tab's results and
  [message log](message-log.md), and an open transaction stays open so you
  can Commit or Roll Back when you return.
- **Work on a parked connection stays in sight.** The status bar shows a
  segment per parked connection with something going on — `2 running on
  prod`, `open transaction on prod` — and, once its work ends, `prod: done`
  or `prod: failed` until you go back. Click a segment to switch there. The
  connection picker marks the same connections (`⟳ running`, `● open
  transaction`). The details wait in the tab's log.
- **Parked tabs survive a restart.** Their scripts, unsaved edits included,
  are kept in `config.json`; rows, logs and plans are not.
- **The same file can be open under two connections**, as two separate tabs.
  If one saves while the other has unsaved edits, the other is flagged as
  changed on disk and asks before overwriting, as with any external edit.
  Renaming or deleting a file in the files panel follows into parked tabs.

Editing the connection you are currently on is not a switch: the tabs stay
put. If the edit changes the URL, their sessions belong to the old server
and are closed — when a tab is still running or has an open transaction,
pg-gui asks first (**Stop & Apply** stops the runs and rolls the
transactions back).

Closing an untitled tab loses its script, so that gets a prompt — with
Save As. Quitting asks about unsaved files on every connection, parked ones
included, and names the connection each is under.
