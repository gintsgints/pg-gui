# Executing scripts

`cmd-enter` (or Connection ▸ Run Query) runs SQL against the connection the
window is on.

## What runs

- If text is **selected** in the editor, only the selection runs.
- Otherwise the **statement under the cursor** runs, and it gets selected so
  you can see what went to the server.

A statement with `$n` placeholders asks for their values first, unless its
comments already supply them — see [Parameterized queries](parameters.md).

Multi-statement selections are supported through the simple query protocol.
Each statement gets its own line in the [message log](message-log.md); the
last result set is the one shown in the table.

## The results table

The table is virtualized, so a large result set does not cost anything to
draw. Columns are sized to their content — the header plus the first rows of
each — and a result of four columns or fewer stretches to fill the pane
instead of leaving an empty strip beside it.

See [Copying from the results grid](results-copy.md) for getting values back
out.

## Cursors and Fetch more

A single `SELECT` runs through a server-side cursor: only the first batch of
rows is transferred (`fetch_size` in `config.json`, default 500). The grid is
one continuous list that grows as you scroll: once you are within 50 rows of
the last one fetched, the next batch is fetched in the background and
appended to the same grid, so scrolling on meets rows that are already
there. The count under the table reads `N+ rows` while the cursor has more,
and a **Fetch more** button beside it pulls the next batch without
scrolling. Nothing is loaded that you did not scroll to or ask for.

Anything else that returns rows — DML with `RETURNING`, a `SELECT` inside a
multi-statement block, a `SELECT` the cursor rejects — arrives in one piece,
so it is capped instead: at most `max_result_rows` rows are kept (in
`config.json`, default 100000; `0` keeps every row). A capped set says so
twice — its log line ends in `note: result truncated at N rows`, and the
status bar reads `showing N of M row(s)` with the server's full count. The cap
limits what a result set holds for as long as its tab shows it; the rows still
cross the wire, so a huge statement is better narrowed (or run alone, through
the cursor) than capped.

A statement that returns no rows still shows its column header, with a muted
**0 rows** line over the empty table, so a query that matched nothing does not
look like one whose output never arrived.

## Cancelling

A long-running statement can be stopped with Connection ▸ Cancel Query, which
cancels on the server rather than just abandoning the result. The same cancel
token covers [EXPLAIN runs](query-plan.md), so a slow `EXPLAIN (ANALYZE)` is
cancellable too.

## Sessions

Each tab holds its own live session, so its transaction state and autocommit
setting are its own — see [Transactions](transactions.md).

Tabs belong to the connection they were opened under. Switching connection
parks them with their sessions, so a run keeps going in the background and
its rows, log and plan are there when you come back — see
[Connections](connections.md#what-switching-connection-does).
