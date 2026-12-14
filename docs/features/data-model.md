# Data model

Draws the tables around one table and the foreign keys between them, or copies
them as a [Mermaid](https://mermaid.js.org) `erDiagram`. It starts from a table
row in the [object browser](object-browser.md).

## Starting one

| On a table row | Does |
| --- | --- |
| Hover **⇄**, or right-click ▸ **Data Model…** | Opens the dialog below |
| Right-click ▸ **Draw Data Model** | Draws the table and every table one foreign key away, in either direction |
| Right-click ▸ **Copy Data Model as Mermaid** | Copies the same set as Mermaid |

The dialog picks the tables before anything is drawn:

- **Direction** — follow keys the table holds, keys pointing at it, or both.
- **Depth** — 1 to 5 hops, or All.
- **A checkbox per reached table**, grouped by hops. Unticking a table also
  drops whatever is reachable only through it, so the model stays connected.
- **link only** — for classifiers and other lookup tables that everything
  references. Such a table gets no box; each key to it is drawn as a small
  tag beside the referencing column (click it to open the table), so it does
  not sit in the middle joining unrelated tables. Each row shows how many
  tables it joins, which is how a classifier gives itself away.

**Draw** (`enter`) or **Copy as Mermaid** finishes it.

## The drawing

The model opens in the bottom panel as its own view, per tab like the
[query plan](query-plan.md).

- Drag a table by its header; its lines follow.
- Scroll to pan; `cmd`-scroll or pinch to zoom about the pointer.
- Click a table's header to open its definition.
- A **+N** on a header means N neighbours are not drawn yet; click it to add
  them beside the table.
- The footer has **Add table…**, zoom −/+, **Fit**, **Reset layout**, **Copy
  as Mermaid** and **Export SVG…**.

Lines end in a crow's foot on the many side; a line is solid when the key's
columns are part of the child's primary key. Moved tables and the zoom last as
long as the tab's drawing and are not saved.

## Adding any table

"+N" only follows foreign keys from a drawn table. Any other table of the
connection can be added too:

- **Add table…** in the Model view's footer lists the connection's tables
  (system schemas and partitions left out) in a searchable list — those a
  foreign key joins to the drawing first, each saying how many drawn tables
  it joins, or that it is drawn as a link-only tag. Type to filter; every
  word must occur in `schema.name`.
- In the object browser, right-click a table and choose **Add to Data
  Model**. It is disabled while the active tab has no drawing, or has one
  read from another connection.

A table a foreign key joins to the drawing goes beside the first drawn table
it is joined to — left when that table references it, right when it
references that table, as "+N" places them — and one joined to nothing goes
to the right of everything, level with the top. The view pans just enough to
show it, keeping the zoom. A link-only table added this way becomes a box of
its own, with its columns. Adding a table that is already drawn only pans to
it.
