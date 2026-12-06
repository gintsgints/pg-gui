# Parameterized queries

A statement can use Postgres' own positional parameters, `$1`, `$2`, …, and
pg-gui asks for their values when you run it (`cmd-enter`) or explain it
(`cmd-e`, `cmd-shift-e`). The values are substituted as literals before the
statement goes to the server, so everything else about a run — the result
table, cursors, the message log, transactions, Cancel — works as usual. The
design record is [`docs/params/DESIGN.md`](../params/DESIGN.md).

## Replaying a statement from the server log

The main use: Postgres logs a slow statement (`log_min_duration_statement`,
`auto_explain`) with its parameters on a separate line. Paste both, the
`Parameters:` line as a comment:

```sql
-- DETAIL:  Parameters: $1 = '2025-06-30', $2 = '1105'
SELECT * FROM orders WHERE created_at >= $1 AND customer_id = $2;
```

`cmd-enter` runs it with those values, without a dialog, and `cmd-e` explains
it — something Postgres cannot do with unbound `$n`. Values are read the way
Postgres writes them: quoted with `''` for a quote, or a bare `NULL`. A value
longer than `log_parameter_max_length` is logged cut short with a `...`
suffix; pg-gui flags such a value and always shows the dialog for it, since
it is not what the server ran.

## Declaring parameters

For scripts of your own, name the parameters, give them a type and a default:

```sql
-- @param $1 status = 'shipped' -- order status
-- @param $2 since date
-- @param $3 lim int = 100 -- max rows
SELECT * FROM orders WHERE status = $1 AND created_at >= $2 LIMIT $3;
```

`@param $n name [type] [= default] [-- description]`:

- **type** is everything between the name and `=` (multi-word types such as
  `timestamp with time zone` need no quoting). With a type the value goes in
  as `'…'::type`; without one as a plain literal, which Postgres types from
  the context, like an untyped parameter.
- **default** is SQL: a quoted literal is a value, `NULL` is NULL, anything
  else is an expression (`current_date - 7`).
- **description** follows ` -- ` and shows under the field.

Both kinds of comment are read from the statement's own leading comments (or
from comments inside it). `$n` inside strings, comments, dollar-quoted bodies,
`PREPARE … AS` and `CREATE FUNCTION` / `CREATE PROCEDURE` are left alone —
those belong to something else.

## The dialog

The dialog shows when a value is missing, cut short, or only remembered (not
visible in the buffer). `cmd-option-enter` (Connection ▸ Run with
Parameters…) always shows it.

- One group of fields per statement: each statement's `$1` is its own, as it
  is to Postgres.
- Each field is a **Value** (typed as is, quoted for you), **NULL**, or **SQL**
  (an expression, put in parentheses).
- The box at the top takes a pasted `Parameters:` line and fills the
  statement whose field you were last in.
- Enter runs, Esc cancels.

## Remembered values

Values confirmed in the dialog are kept in `config.json` (`param_values`) and
pre-fill the next dialog: per file for a saved script, per connection for
untitled tabs. A declared parameter is remembered by name, so editing the
query keeps it; an undeclared `$n` by the statement's text, so editing the
query forgets it. A `Parameters:` comment wins over a remembered value, which
wins over an `@param` default. At most 500 values are kept; the least
recently used go first.

## In the log

Each statement's log line keeps the text as written, followed by the values
in the server log's notation:

```
1. SELECT * FROM orders WHERE status = $1 … — ok (12 rows) in 3ms
   params: $1 = 'shipped', $2 = NULL
```

so a line can be pasted back as a `Parameters:` comment. An error inside a
value names the parameter (`In parameter $2 (since)`), and an error position
elsewhere points into the statement as you wrote it.

Run Selected Scripts from the files panel does not ask: a script with `$n`
fails at the server like any other error. Open it and run it from the editor.
