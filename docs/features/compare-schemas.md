# Compare Schemas

Connection ▸ Compare Schemas… (or `:` in the [palette](palette.md)) writes the
script that makes the **active** connection's schemas match another saved
connection's. Nothing runs by itself: the script opens in a new untitled tab
for you to read, edit and run like any other.

## The dialog

- **Source** — the saved connection whose schemas are the model to copy.
  The target is always the connection the window is on.
- **Schemas** — which schemas to compare.
- **Object types** — schemas, extensions, types, sequences, tables, views,
  materialized views, functions and procedures can each be left out. The
  header of the script lists what was compared.
- **Mode**
  - **Additive** — only adds: never a `DROP` of any kind and never a column
    type change. What it cannot do is listed in the script header as
    *skipped*, and objects only the target has as *extra*.
  - **Full** — also drops what the source lacks and changes column types.
    Views that depend on a dropped or retyped column, or on a re-created view
    or routine, are dropped and re-created around the change.

## The script

Statements come in a fixed order — drops first, then creates and alters,
foreign keys after every table exists, comments last — with views and types
ordered by their dependencies. Definitions are compared as the server renders
them (`pg_get_viewdef`, `pg_get_functiondef`, `format_type`, …), so two
objects that are the same compare equal regardless of how they were written.

A comparison that finishes after the window switched connection is discarded
rather than opened against the wrong server.

The design record, with the reasoning behind each rule, is
[docs/schema-diff/DESIGN.md](../schema-diff/DESIGN.md).
