# Parameterized queries

Design record for running statements that contain `$n` parameters: values are
prompted for on run, remembered, and read from comments — chiefly so a
statement copied out of the server log can be replayed together with the
`Parameters:` line Postgres logged beside it. Each section is a decision taken
during design review, with the reasoning behind it.

## 1. Use case

Prompt for values on run (the DBeaver/DataGrip model), remember them, and read
them from comments. Binding through the extended protocol (testing prepared
statements as an application sends them) is out of scope: every run path is
built on `simple_query`'s text results, cursor paging and multi-statement
blocks, and literal substitution in front of that path keeps all of it.

## 2. Placeholder syntax: `$n`

Postgres' own positional parameters. libpg_query parses them, so pgls
diagnostics, completion, hover and the formatter are unaffected, and the same
text runs unchanged from application code. `:name` (psql style) was rejected:
it is a syntax error to the language server and would need a fork change to
tolerate. Names come from comments instead (section 3).

## 3. Declarations in comments

Two comment forms, read from the comments inside the statement's own range (a
statement range starts after the previous semicolon, so its leading comments
are part of it; a selection that leaves the comment out does not see it).

```sql
-- @param $1 status = 'shipped'
-- @param $2 since date -- lower bound, inclusive
-- @param $3 limit int = 100 -- max rows
SELECT * FROM orders WHERE status = $1 AND created_at >= $2 LIMIT $3;
```

`@param $n name [type] [= default] [-- description]`

- *type* is everything between the name and `=` / `--` / the end of the line,
  so multi-word types (`timestamp with time zone`) need no quoting. With a
  type, the value is substituted as `'…'::type`; without one, as a bare
  literal, which Postgres types from context exactly like an untyped
  parameter.
- *default* is SQL: a quoted literal is a value, `NULL` is NULL, anything else
  is an expression (section 6).
- *description* follows ` -- `, since a default expression may itself contain
  spaces and a ` - `.

```sql
-- Parameters: $1 = '2025-06-30', $2 = NULL, $10 = '1105'
```

The server-log format (`log_min_duration_statement`, `auto_explain`),
accepted with or without the `DETAIL:` prefix: each value a quoted literal with
`''` escaping, or bare `NULL`. A value longer than `log_parameter_max_length`
is logged cut short with a `...` suffix and nothing else to tell; such a value
is flagged as truncated (section 5). A parenthesised value is read as an
expression, so a line copied from pg-gui's own log (section 8) round-trips.

A `$n` with no declaration still works: it is labelled `$n`, untyped.

## 4. What counts as a parameter

A `$` followed by digits, outside strings (`'…'`, `E'…'` with backslash
escapes), quoted identifiers, comments and dollar-quoted bodies, and not part
of an identifier (`foo$1` is a legal name). Two statement kinds are skipped
whole, because their `$n` belong to something else: `PREPARE … AS …`, and
`CREATE [OR REPLACE] FUNCTION|PROCEDURE` (the SQL-standard body forms
`RETURN $1 + 1` / `BEGIN ATOMIC` carry unquoted `$n` meaning the routine's own
arguments). Only the numbers actually used are asked for; gaps are fine, since
literals do not care.

## 5. Where it applies, and when the dialog shows

- `cmd-enter` (Run), `cmd-e` / `cmd-shift-e` (Explain / Explain Analyze)
  substitute. Explain matters most: Postgres cannot `EXPLAIN` a statement with
  unbound `$n`, and replaying a slow logged statement is the main use.
- Run Scripts (files panel) does not: a batch must not stop to ask per file. A
  file with `$n` fails at the server like any other error and stops the batch;
  its log line adds a hint to open it and run with `cmd-alt-enter`.
- The debugger does not; its arguments are its own.

Per run, by statement: no `$n` → runs exactly as before. Every value resolved
from a *comment* (a `Parameters:` value, or an `@param` default not
overridden by a remembered value) and none truncated → runs without the
dialog. Anything else → the dialog, pre-filled. A remembered value never
allows the skip, because it is not visible in the buffer.

`cmd-alt-enter` (Connection ▸ Run with Parameters…, and the `:` palette)
always shows the dialog.

## 6. Values

Pre-fill precedence: `Parameters:` value > remembered value > `@param` default.

Each field has a mode:

- **Value** — raw text, substituted as a quoted literal: `'…'` with quotes
  doubled, or `E'…'` with backslashes doubled when the text holds one (safe
  under either `standard_conforming_strings`). `::type` appended when declared.
- **NULL** — `NULL`, or `NULL::type`. Distinct from the empty string.
- **SQL** — the text verbatim, parenthesised: `(current_date - 7)`, then
  `::type` when declared.

## 7. Scope of `$n`: per statement

To Postgres each statement's `$1` is its own, and the dialog keeps it so: one
group of fields per statement in the run. Two statements declaring the same
name share a remembered value as a pre-fill only; they are still two fields.

## 8. Dialog

An in-app modal like the name prompt:

```
Run with Parameters                                    [Esc]
┌ Paste a "Parameters:" line to fill… ─────────────────────┐
└──────────────────────────────────────────────────────────┘
Statement 1 · SELECT * FROM orders WHERE status = $1 AND…
  $1  status            [Value ▾] [shipped            ]
  $2  since   date      [SQL   ▾] [current_date - 7   ]
  $3  limit   int       [NULL  ▾] [                   ]  max rows
Statement 2 · UPDATE … SET d = $1 WHERE id = $2
  $1                    [Value ▾] [2025-06-30...     ] ⚠ truncated in log
  $2                    [Value ▾] [1105              ]
                                         [Cancel] [Run ⏎]
```

- The paste box takes a raw `Parameters:` / `DETAIL:  Parameters:` line and
  fills one statement's fields (the focused group when there are several), so
  a log line can be replayed without editing the file.
- Focus starts on the first empty or flagged field, else on Run. Enter runs
  from any field, Tab walks the inputs, Esc cancels. NULL disables the input.
- The title names the action: Run, Explain, Explain Analyze. Long forms
  scroll with the buttons pinned.

## 9. Remembered values

Persisted in `config.json` as `param_values`, keyed first by scope:
`file:<path>` for a tab backed by a file, `untitled:<connection key>` for an
untitled one. An untitled tab has no identity that survives a restart or a
park (it comes back under a new tab id), so all of a connection's untitled
tabs share one scope — which suits them, since they belong to that connection
(the declared names are shared between them; undeclared `$n` are keyed per
statement anyway). Within a scope:

- a declared parameter by its **name**, so editing the query keeps the value;
- an undeclared `$n` by a **fingerprint** of the statement (comments removed,
  whitespace collapsed, hashed) plus `n`, so any edit to the query forgets it
  — `$3` may mean something else now.

Saved when the dialog is confirmed (comment-sourced values included), kept
even if the run then fails — the next attempt likely fixes the SQL, not the
values. Capped at 500 entries in all (`config::PARAM_VALUES_CAP`), least
recently used dropped first; each entry carries a `used` stamp for that. Values
are typed by the user, the same sensitivity as the script text config.json
already holds.

## 10. Substitution, log and errors

Substitution happens app-side, before `Session::run` / `Session::explain`, so
cursor paging, notices, transactions and cancel are untouched.

- The log line shows the statement as written (with `$n`), followed by
  `params: $1 = '…', $2 = NULL, $3 = (…)` in the log notation of section 3, so
  it can be pasted back as a `Parameters:` comment. Result labels keep the
  original text.
- `describe`'s `At character N` counts into the substituted text; a splice map
  translates it back to the original statement, and a position inside a
  substituted value is reported as `in $n (name)`.
- Explain plans show the literals as constants: a custom plan. Reproducing a
  generic plan (`PREPARE` with `plan_cache_mode = force_generic_plan`) is out
  of scope.

## 11. Risks and tests

- The formatter keeps comments, so `@param` / `Parameters:` lines survive
  format-on-save.
- pgls typecheck on untyped `$n`: verified clean by
  `lsp::tests::embedded_server_accepts_parameters` (`#[ignore]`d, docker
  database). The typecheck still runs over a parameterized statement — a bad
  column in one is reported — but raises nothing about the `$n` themselves.
  The formatter keeps the comments and the `$n`, and spells `$2::int` as
  `CAST($2 AS int)`.
- Unit tests in `src/params.rs` (pure): the scanner, both comment grammars,
  quoting, the splice map, fingerprints.
- e2e (`query`, database-backed): a `Parameters:` comment plus `cmd-enter`
  writes a row into the scratch schema; the forced dialog filled from the paste
  box does the same.

## 12. Implementation order

1. `src/params.rs` with unit tests.
2. pgls typecheck probe.
3. Wire into the run and explain paths (`app/queries.rs`), log line, error
   positions.
4. Dialog.
5. Persistence in config.
6. Keybinding, menu, palette.
7. e2e scenarios.
8. CLAUDE.md, README, help panel.
