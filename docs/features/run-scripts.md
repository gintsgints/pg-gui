# Running scripts from the files panel

`cmd-shift-enter` (or Connection ▸ **Run Selected Scripts**) runs a set of
`.sql` files from the files panel against the current connection — the way you
would apply a folder of migrations.

## Selecting the files

The panel's selection is multi-select:

| Gesture | Effect |
| --- | --- |
| Click a `.sql` file | Opens it and anchors the selection there |
| Shift-click another | Takes the whole range from the anchor |
| Cmd / ctrl-click | Adds or drops that one row |

Switching working folder clears the selection, and a file the periodic
re-scan no longer finds drops out of it.

## How the batch runs

Each batch opens a **run tab** next to the active tab, listing the scripts
with their status — queued, running, ok, failed or skipped — how many
statements each ran and how long it took. The header names the connection and
keeps a running tally; **Stop** cancels the running script and skips the rest.

- **In tree order** — which, for timestamp-named migration files, is the
  order they were written. A script inside a folder you collapsed after
  picking it still runs in its place.
- **From disk.** A tab's unsaved edits are *not* run; the run's log notes
  that they were skipped.
- **Stopping at the first failure** — the same rule as
  `psql -v ON_ERROR_STOP=1`, which is what `sql/00-run-init.sh` uses.
- **On a session of its own, autocommitted**: each statement commits as it
  finishes, so a script that fails partway keeps what ran before the failure, independent of every editor tab's
  [transaction](transactions.md).

**Click a script's row** to see its log lines and result sets in the bottom
panel. While nothing is clicked, the panel follows the script that is
running.

A run tab stays until you close it, and each batch gets a new one. It belongs
to its connection like any tab — switch away and the batch keeps running in
the background (see [Connections](connections.md#what-switching-connection-does))
— but it is not kept across a restart.

## One script

**Run Script** in a file row's
[right-click menu](files.md#right-click-menu) runs that one file the same way,
confirmation included. Inside a multi-row selection the item runs the whole
selection instead.

## The confirmation

A batch is the only action that executes files you are not looking at, several
at once, against whatever connection the window happens to be on — so it
confirms first. The dialog names the target connection (its saved name, or the
masked URL) and lists the files, the first dozen in full and the rest
summarised.
