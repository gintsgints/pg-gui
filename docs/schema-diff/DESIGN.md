# Schema comparison and change-script generation

Design record for comparing two PostgreSQL schemas and generating the script
that brings one in line with the other. Each section is a decision taken
during design review, with the reasoning behind it.

## 1. Sides of the comparison

The engine compares two `SchemaModel`s and does not care where they came from.

- **v1 (option A):** both sides are loaded from live connections.
- **Later (option C):** a side can also be the working folder, built through a
  shadow database (section 10).

Comparing catalog against catalog gives normalised, comparable text for free
(`pg_get_constraintdef`, `format_type`, `pg_get_functiondef`, ...). Parsing
files directly would mean re-implementing Postgres' defaults, implicit names
and type spelling.

## 2. Object kinds in v1

- schemas
- tables: columns, defaults, NOT NULL, constraints (PK / FK / unique / check /
  exclusion), indexes
- views, materialized views
- functions and procedures
- sequences
- types: enum, composite, domain
- triggers
- extensions
- comments (on every object kind above, and on columns)

Out of scope for v1, each a self-contained addition later: grants and
privileges, ownership, RLS policies, partitions (see section 9), publications,
event triggers.

## 3. Selection and identity

- The user picks a set of schemas. `pg_catalog`, `information_schema`,
  `pg_toast*` and objects belonging to an extension (`pg_depend.deptype = 'e'`)
  are always excluded, so for example the `pldbgapi` functions never show as
  differences.
- Schemas are matched by name only. There is no schema mapping
  (`app` → `app_staging`), because it would mean rewriting qualified names
  inside function bodies and view definitions.
- Identity keys:
  - tables, views, materialized views, sequences, types:
    `(kind, schema, name)`
  - functions and procedures: `(schema, name,
    pg_get_function_identity_arguments)`. Overloads are separate objects, so a
    signature change shows as a drop plus a create, never as an alter.
  - constraints, indexes, triggers: parent object plus their own name
  - columns: name
- There is no rename detection. A renamed column or table is a drop plus an add.

## 4. Changed objects: how each kind is altered

Values are compared in their server-rendered form (`pg_get_*def`,
`format_type`, `pg_get_expr`). Function bodies are compared verbatim, apart
from trimming whitespace at each end.

| Kind | Change |
|---|---|
| Table | Always `ALTER`. Columns: `ADD` / `DROP COLUMN`, `ALTER TYPE … USING`, `SET` / `DROP DEFAULT`, `SET` / `DROP NOT NULL`. |
| Constraint | Drop and re-add. Postgres cannot alter a constraint's definition. |
| Index | Drop and re-create. |
| Function / procedure | `CREATE OR REPLACE` when the signature and return type match, otherwise drop plus create. |
| View | `CREATE OR REPLACE VIEW` when columns are only appended at the end, otherwise drop plus create, including dependent views. |
| Materialized view | Always drop plus create, with a note that the data needs refreshing. |
| Sequence | `ALTER SEQUENCE` for its options. The current value is never touched. |
| Enum | `ALTER TYPE … ADD VALUE … BEFORE/AFTER`. Removing or reordering labels is reported as unsupported. |
| Composite type | `ALTER TYPE … ADD` / `DROP` / `ALTER ATTRIBUTE`. |
| Domain | `ALTER DOMAIN` for the default, NOT NULL and constraints. A base-type change is a drop plus create. |
| Trigger | `CREATE OR REPLACE TRIGGER` (PG 14+). |
| Extension | `ALTER EXTENSION … UPDATE TO` when the versions differ. |
| Comment | `COMMENT ON … IS '…'` / `IS NULL`. |

## 5. Mode: Additive or Full

The user picks the mode at the start, in the compare dialog.

**Full** emits everything in section 4, drops included.

**Additive** is strict:

- It never emits a `DROP` of any kind, and never emits `ALTER COLUMN TYPE`.
- A change that needs a drop is skipped, and listed with its reason in a
  `Skipped — needs Full mode` comment section at the top of the script. This
  covers non-appending view changes, materialized view changes, constraint and
  index definition changes, generated-column changes and domain base-type
  changes.
- A function signature change creates the new overload and leaves the old one
  in place. The old one is reported in the skipped section.
- `SET NOT NULL` and `ADD CONSTRAINT` are allowed. A new CHECK or FK constraint
  is added `NOT VALID` and then validated with `VALIDATE CONSTRAINT`, so a
  failure is clear and lock time stays short.
- Objects that exist only in the target are listed in an `Extra in target`
  comment section and never dropped.

## 6. Statement order

The script runs in two fixed phases, with a dependency sort inside each one.

1. **Drops** (Full mode only), in reverse dependency order: triggers, views and
   materialized views, functions, constraints (FKs first), indexes, columns,
   tables, sequences, types, schemas, extensions.
2. **Creates and alters**, in forward order: extensions, schemas, types (enum,
   domain, composite), sequences, tables without their FKs, columns, functions,
   views and materialized views, PK / unique / check constraints, indexes, FKs
   (last, so tables that reference each other work), triggers,
   `ALTER SEQUENCE … OWNED BY`, comments.

- Inside the views and types phases, objects are sorted topologically over
  `pg_depend` / `pg_rewrite` edges. Creates use the source side's edges; drops
  use the target side's.
- Function bodies are not ordered. The script begins with
  `SET check_function_bodies = off`, as `pg_dump` does.
- A dependency cycle is a hard error that names the objects involved.
- The script has no `BEGIN` / `COMMIT` wrapper. It runs on the tab's session,
  so the tab's autocommit toggle decides.
- The minimum server version is **PG 14**. That allows
  `CREATE OR REPLACE TRIGGER`, and `ALTER TYPE … ADD VALUE` inside a
  transaction.

## 7. UI and workflow

- **Entry points:** Connection ▸ Compare Schemas…, plus a `:` palette command
  entry.
- **Dialog fields:**
  - source connection (any saved connection)
  - schema set (checkboxes)
  - object types (checkboxes, all ticked by default): schemas, extensions,
    types, sequences, tables (with their columns, constraints, indexes and
    triggers), views, materialized views, functions, procedures. The diff is
    filtered (`SchemaDiff::only`) before rendering, the models are not, so a
    kept change still drops and re-creates the views it forces in Full mode
    even with views unticked — otherwise it could not be applied. An unticked
    kind is simply not compared: nothing about it is listed as skipped or
    extra.
  - mode (Additive / Full)
- **The target is always the active connection.** The generated script lands
  in a new untitled tab, which belongs to the active connection, so the script
  runs where it was generated for. Compare is never offered against any other
  target.
- Both models load on background threads, with progress in the status bar.
- **The script is the report** (there is no diff tree in v1):
  - header: source, target, timestamp, mode, the object types compared; a warning when the server major
    versions differ (section 8); counts of ignored partitions and inheritance
    links (section 9)
  - `Skipped — needs Full mode` and `Extra in target` sections
  - each change preceded by a one-line comment such as
    `-- table app.orders: column added`
- **Later:** a diff tree as its own `BottomView`, with an include / exclude
  choice per item.

## 8. Code layout and loading

```
src/schema_diff/
  model.rs    SchemaModel and per-kind structs holding normalised fields, not DDL text
  load.rs     loads a SchemaModel from a connection
  diff.rs     (model, model) → Vec<Change>; pure, no IO
  script.rs   (Vec<Change>, Mode) → script text plus the skipped / extra lists; pure
```

- **Bulk loading:** one query per object kind across all chosen schemas
  (`WHERE n.nspname = ANY(…)`), about a dozen per side, grouped in Rust. The
  per-object `Catalog::*_definition` methods would take thousands of round
  trips on a large schema. They stay as they are, for the browser.
- **Reuse:** `Catalog::connect` / `rows`, `quote_ident`, `quote_literal`.
- **Errors:** `Result<_, String>`, because load failures reach the user.
- **Source abstraction:**
  `trait ModelSource { fn load(&self, schemas: &[String]) -> Result<SchemaModel, String>; }`
  from v1, so the working folder can become a source later.
- **Tests:**
  - `diff` and `script` get unit tests over hand-built models.
  - `load` gets an `#[ignore]`d test against the docker database.
  - An e2e scenario comes later.
- **Known limitation:** `pg_get_viewdef` output can differ between PG major
  versions, so a cross-version compare may report false view differences. The
  script header warns when the major versions differ.

## 9. Table edge cases

- **Partitioned parent (`relkind 'p'`):** compared like a table, with its
  `PARTITION BY` clause as an extra field. A change to that clause is skipped
  in both modes as `partitioning change unsupported`.
- **Partitions (`relispartition`):** left out of the model. The header gives a
  single count, `N partitions ignored`.
- **Inheritance children (`pg_inherits`, not partitions):** compared as plain
  tables. The `INHERITS` link and the inherited columns are ignored, and the
  header says so.
- **Identity columns:** the identity kind is part of the column.
  `ADD` / `DROP IDENTITY` is supported, with the drop in Full mode only. The
  implicit sequence (`pg_depend.deptype = 'i'`) is left out of the sequence
  list.
- **`serial` / owned sequences:** compared as sequences. `OWNED BY` is emitted
  after the columns exist.
- **Generated columns:** the expression is part of the column. A change is a
  drop plus an add of the column, so Full mode only.
- **Collation:** part of the column. It only appears when it differs from the
  database default.
- **Column order:** ignored. New columns are appended.

## 10. Later: the working folder as a source (option C)

The working folder becomes a model through a **shadow database**: an empty
database the user creates and registers as a connection. The steps are:

1. **Reset the shadow.** Drop and re-create the chosen schemas there, and only
   there. A confirm dialog names the shadow connection first. The reset is
   refused when the shadow's connection key equals the target's or the
   source's.
2. **Apply the working folder's scripts** in exactly the order
   `sql/00-run-init.sh` uses:
   - one folder type at a time, in its fixed order: `extensions`, `roles`,
     `schemas`, `types`, `sequences`, `tables`, `functions`, `views`,
     `matviews`, `constraints`, `triggers`, `upgrade`, `indexes`, `refresh`,
     `grants`
   - within each folder type, first every `V*.sql` and then every `R*.sql`
   - each group sorted by basename and then path, byte-wise (`LC_ALL=C`),
     across the top-level folder and every schema's folder of that type

   This is **not** Flyway's global version order. The folder list becomes a
   Rust constant, with a comment saying to keep it in step with the script, and
   a unit test pins the order.
   - `roles` is skipped. Roles are cluster-wide and survive the reset, and a
     repeated `CREATE ROLE` would fail. The user makes sure the roles exist on
     the shadow server once. A missing role surfaces as a clear error from the
     script that needs it.
   - `grants` and `refresh` run, so the build stays faithful to the real setup,
     even though grants are not compared.
   - The apply stops at the first failure, like `psql -v ON_ERROR_STOP=1`. The
     error names the file, and the compare aborts before any diff.
3. **Load the shadow** with the same `load.rs` and diff it against the target.
   There is one loader and one normalisation path, so formatting never shows up
   as a difference.
