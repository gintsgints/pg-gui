//! The data model around one table: the table, the tables its foreign keys
//! connect it to within a number of hops, and the foreign keys between them —
//! rendered as a Mermaid `erDiagram`.
//!
//! Loading reads every foreign key in the database in one query into a
//! [`Graph`] and walks it here ([`Graph::reach`]), rather than with a
//! recursive CTE, so the walk is plain Rust the tests can drive and the Data
//! Model dialog can re-run it on every pick without a round trip. Only the
//! tables finally chosen have their columns read ([`Graph::model`]), again in
//! one query.

pub mod layout;
pub mod svg;

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Write as _;

use postgres::SimpleQueryRow;

use crate::db::{Catalog, quote_literal};

/// The tables of one data model and the foreign keys among them.
#[derive(Default)]
pub struct DataModel {
    /// The table the model was drawn around first, the rest by schema and
    /// name.
    pub tables: Vec<Table>,
    /// Link-only tables, by schema and name: classifiers and other lookup
    /// tables the user wants to see referenced but not drawn as one shared
    /// table, which would make every table that uses them look related.
    /// They get no box (and no entity in Mermaid); each key onto or from one
    /// is drawn as a tag beside the table on the other end.
    pub links: Vec<LinkTable>,
    /// Foreign keys between two tables of `tables`, or between one of them
    /// and one of `links`, by name.
    pub foreign_keys: Vec<ForeignKey>,
}

/// A link-only table of a [`DataModel`]: just what names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkTable {
    pub oid: u32,
    pub schema: String,
    pub name: String,
}

impl DataModel {
    /// The link-only table `oid`, if it is one.
    #[must_use]
    pub fn link(&self, oid: u32) -> Option<&LinkTable> {
        self.links.iter().find(|link| link.oid == oid)
    }
}

pub struct Table {
    pub oid: u32,
    pub schema: String,
    pub name: String,
    pub columns: Vec<Column>,
}

pub struct Column {
    pub attnum: i16,
    pub name: String,
    /// `format_type`.
    pub data_type: String,
    pub not_null: bool,
    /// Part of the primary key.
    pub primary: bool,
}

/// One foreign key, from the referencing (`child`) table to the referenced
/// (`parent`) one.
#[derive(Clone)]
pub struct ForeignKey {
    pub name: String,
    pub child: u32,
    /// The referencing columns' `attnum`s, in key order.
    pub child_columns: Vec<i16>,
    pub parent: u32,
    /// The referenced columns' `attnum`s, aligned with `child_columns`.
    pub parent_columns: Vec<i16>,
    /// The referencing columns are exactly a unique key of the child, so each
    /// parent row has at most one child row.
    pub unique: bool,
}

/// Which foreign keys a walk follows from a table it has reached.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    /// Both kinds below.
    Both,
    /// The table's own keys, to the tables it references.
    References,
    /// Other tables' keys onto it, to the tables that reference it.
    ReferencedBy,
}

/// A table a walk reached, `hops` foreign keys away from the seed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Reached {
    pub oid: u32,
    pub hops: usize,
}

/// Every foreign key in the database, the names of the tables they join,
/// and the table a data model is drawn around.
#[derive(Clone)]
pub struct Graph {
    pub seed: u32,
    /// `(schema, name)` of the seed and of every table a foreign key joins.
    names: BTreeMap<u32, (String, String)>,
    foreign_keys: Vec<ForeignKey>,
}

/// Read the data model around `schema.table`: the tables at most `depth`
/// foreign-key hops away from it, following keys in both directions. The
/// graph comes back too, for a drawing to grow from later.
pub fn load(
    catalog: &mut Catalog,
    schema: &str,
    table: &str,
    depth: usize,
) -> Result<(Graph, DataModel), String> {
    let graph = Graph::load(catalog, schema, table)?;
    let oids: Vec<u32> = graph
        .reach(Direction::Both, depth, &HashSet::new())
        .iter()
        .map(|reached| reached.oid)
        .collect();
    let model = graph.model(catalog, &oids, &HashSet::new())?;
    Ok((graph, model))
}

impl Graph {
    /// The foreign-key graph, seeded at `schema.table`.
    pub fn load(catalog: &mut Catalog, schema: &str, table: &str) -> Result<Self, String> {
        let seed = find_table(catalog, schema, table)?;
        let foreign_keys = load_foreign_keys(catalog)?;
        let mut oids: Vec<u32> = foreign_keys
            .iter()
            .flat_map(|fk| [fk.child, fk.parent])
            .chain([seed])
            .collect();
        oids.sort_unstable();
        oids.dedup();
        let names = catalog
            .rows(&format!(
                "SELECT c.oid, n.nspname, c.relname FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.oid = ANY ({}::pg_catalog.oid[])",
                oid_array(&oids),
            ))?
            .iter()
            .map(|row| (number(row, 0), (text(row, 1), text(row, 2))))
            .collect();
        Ok(Self {
            seed,
            names,
            foreign_keys,
        })
    }

    /// A graph of just `foreign_keys`, with no table names.
    #[cfg(test)]
    pub fn from_keys(seed: u32, foreign_keys: Vec<ForeignKey>) -> Self {
        Self {
            seed,
            names: BTreeMap::new(),
            foreign_keys,
        }
    }

    /// `schema.name` of a table in the graph.
    pub fn qualified_name(&self, oid: u32) -> String {
        self.names.get(&oid).map_or_else(
            || oid.to_string(),
            |(schema, name)| format!("{schema}.{name}"),
        )
    }

    /// The tables one foreign key away from `oid`, either way, by oid; never
    /// `oid` itself.
    pub fn neighbours(&self, oid: u32) -> Vec<u32> {
        let mut out: Vec<u32> = self
            .foreign_keys
            .iter()
            .filter_map(|fk| {
                if fk.child == oid {
                    Some(fk.parent)
                } else if fk.parent == oid {
                    Some(fk.child)
                } else {
                    None
                }
            })
            .filter(|&other| other != oid)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Whether `child` has a foreign key onto `parent`.
    pub fn references(&self, child: u32, parent: u32) -> bool {
        self.foreign_keys
            .iter()
            .any(|fk| fk.child == child && fk.parent == parent)
    }

    /// The tables at most `depth` foreign-key hops from the seed, following
    /// keys in `direction`, in the order a breadth-first walk reaches them
    /// (the seed first). A table in `pruned` is reached but not walked
    /// through, so what lies only beyond it drops out — the dialog's way of
    /// leaving a branch out of the model.
    pub fn reach(&self, direction: Direction, depth: usize, pruned: &HashSet<u32>) -> Vec<Reached> {
        let mut reached = vec![Reached {
            oid: self.seed,
            hops: 0,
        }];
        let mut visited = HashSet::from([self.seed]);
        let mut queue = VecDeque::from([(self.seed, 0)]);
        while let Some((oid, hops)) = queue.pop_front() {
            if hops == depth {
                continue;
            }
            for fk in &self.foreign_keys {
                let next = if fk.child == oid && direction != Direction::ReferencedBy {
                    fk.parent
                } else if fk.parent == oid && direction != Direction::References {
                    fk.child
                } else {
                    continue;
                };
                if visited.insert(next) {
                    reached.push(Reached {
                        oid: next,
                        hops: hops + 1,
                    });
                    if !pruned.contains(&next) {
                        queue.push_back((next, hops + 1));
                    }
                }
            }
        }
        reached
    }

    /// The data model of the tables `oids` names, with their columns and
    /// the foreign keys among them. Those also in `links` are link-only:
    /// named, not read, and never joined to each other.
    pub fn model(
        &self,
        catalog: &mut Catalog,
        oids: &[u32],
        links: &HashSet<u32>,
    ) -> Result<DataModel, String> {
        let drawn: Vec<u32> = oids
            .iter()
            .copied()
            .filter(|oid| !links.contains(oid) || *oid == self.seed)
            .collect();
        let mut tables = load_tables(catalog, &drawn)?;
        let seed = self.seed;
        tables.sort_by(|a, b| {
            (a.oid != seed, &a.schema, &a.name).cmp(&(b.oid != seed, &b.schema, &b.name))
        });
        let drawn: HashSet<u32> = drawn.into_iter().collect();
        let mut link_tables: Vec<LinkTable> = oids
            .iter()
            .filter(|oid| !drawn.contains(oid))
            .filter_map(|&oid| {
                let (schema, name) = self.names.get(&oid)?;
                Some(LinkTable {
                    oid,
                    schema: schema.clone(),
                    name: name.clone(),
                })
            })
            .collect();
        link_tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        let linked: HashSet<u32> = link_tables.iter().map(|link| link.oid).collect();
        let foreign_keys = self
            .foreign_keys
            .iter()
            .filter(|fk| {
                let (child, parent) = (drawn.contains(&fk.child), drawn.contains(&fk.parent));
                (child && (parent || linked.contains(&fk.parent)))
                    || (parent && linked.contains(&fk.child))
            })
            .cloned()
            .collect();
        Ok(DataModel {
            tables,
            links: link_tables,
            foreign_keys,
        })
    }
}

/// The oid of table `schema.table` — a plain or partitioned table, the
/// kinds a data model draws.
pub fn find_table(catalog: &mut Catalog, schema: &str, table: &str) -> Result<u32, String> {
    catalog
        .scalar(&format!(
            "SELECT c.oid FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {schema} AND c.relname = {table} AND c.relkind IN ('r', 'p')",
            schema = quote_literal(schema),
            table = quote_literal(table),
        ))?
        .and_then(|oid| oid.parse().ok())
        .ok_or_else(|| format!("table {schema}.{table} not found"))
}

/// A table a drawing could add: its oid and qualified name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRef {
    pub oid: u32,
    pub schema: String,
    pub name: String,
}

/// Every table a data model could draw, ordered by schema and name: plain
/// and partitioned tables outside the system schemas, partitions left out
/// (a partitioned table draws as one box, as its keys do).
pub fn list_tables(catalog: &mut Catalog) -> Result<Vec<TableRef>, String> {
    Ok(catalog
        .rows(
            "SELECT c.oid, n.nspname, c.relname FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition \
               AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') \
               AND n.nspname NOT LIKE 'pg\\_temp\\_%' \
               AND n.nspname NOT LIKE 'pg\\_toast\\_temp\\_%' \
             ORDER BY n.nspname, c.relname",
        )?
        .iter()
        .map(|row| TableRef {
            oid: number(row, 0),
            schema: text(row, 1),
            name: text(row, 2),
        })
        .collect())
}

/// Every foreign key in the database. The copies Postgres makes of a
/// partitioned table's key on each partition (`conparentid` set) are left
/// out, so a partitioned table draws one edge, not one per partition.
fn load_foreign_keys(catalog: &mut Catalog) -> Result<Vec<ForeignKey>, String> {
    // `indkey` is an `int2vector`, 0-based once cast; its first `indnkeyatts`
    // entries are the key (the rest are INCLUDE columns). A key of the same
    // size that contains every referencing column is exactly that set.
    let rows = catalog.rows(
        "SELECT con.conname, con.conrelid, con.confrelid, con.conkey, con.confkey, \
                EXISTS (SELECT 1 FROM pg_catalog.pg_index i \
                        WHERE i.indrelid = con.conrelid AND i.indisunique \
                          AND i.indpred IS NULL \
                          AND i.indnkeyatts = pg_catalog.cardinality(con.conkey) \
                          AND (i.indkey::pg_catalog.int2[])[0:i.indnkeyatts - 1] @> con.conkey) \
         FROM pg_catalog.pg_constraint con \
         WHERE con.contype = 'f' AND con.conparentid = 0 \
         ORDER BY con.conname",
    )?;
    Ok(rows
        .iter()
        .map(|row| ForeignKey {
            name: text(row, 0),
            child: number(row, 1),
            child_columns: int_array(row.get(3).unwrap_or_default()),
            parent: number(row, 2),
            parent_columns: int_array(row.get(4).unwrap_or_default()),
            unique: row.get(5) == Some("t"),
        })
        .collect())
}

/// The tables `oids` names with their columns, in attribute order.
fn load_tables(catalog: &mut Catalog, oids: &[u32]) -> Result<Vec<Table>, String> {
    // A LEFT JOIN, so a table without columns still comes back as one row.
    let rows = catalog.rows(&format!(
        "SELECT c.oid, n.nspname, c.relname, a.attnum, a.attname, \
                pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull, \
                COALESCE(a.attnum = ANY (i.indkey), false) \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_attribute a \
                ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
         LEFT JOIN pg_catalog.pg_index i ON i.indrelid = c.oid AND i.indisprimary \
         WHERE c.oid = ANY ({list}::pg_catalog.oid[]) \
         ORDER BY c.oid, a.attnum",
        list = oid_array(oids),
    ))?;
    let mut tables: BTreeMap<u32, Table> = BTreeMap::new();
    for row in &rows {
        let oid = number(row, 0);
        let table = tables.entry(oid).or_insert_with(|| Table {
            oid,
            schema: text(row, 1),
            name: text(row, 2),
            columns: Vec::new(),
        });
        let Some(attnum) = row.get(3).and_then(|n| n.parse().ok()) else {
            continue;
        };
        table.columns.push(Column {
            attnum,
            name: text(row, 4),
            data_type: text(row, 5),
            not_null: row.get(6) == Some("t"),
            primary: row.get(7) == Some("t"),
        });
    }
    Ok(tables.into_values().collect())
}

/// `oids` as a quoted array literal, `'{1,2}'`.
fn oid_array(oids: &[u32]) -> String {
    let list = oids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    quote_literal(&format!("{{{list}}}"))
}

/// The model as a Mermaid `erDiagram`. Names are schema-qualified only when
/// the tables span more than one schema. Each relationship reads parent to
/// child: the parent side is "exactly one" when every referencing column is
/// NOT NULL, the child side "zero or one" when the key is unique; the line is
/// solid (identifying) when the referencing columns are all in the child's
/// primary key.
pub fn mermaid(model: &DataModel) -> String {
    let qualify = model
        .tables
        .iter()
        .map(|t| &t.schema)
        .chain(model.links.iter().map(|l| &l.schema))
        .any(|schema| *schema != model.tables[0].schema);
    let notes = link_notes(model, qualify);
    let names: BTreeMap<u32, String> = model
        .tables
        .iter()
        .map(|t| {
            let name = if qualify {
                format!("{}.{}", t.schema, t.name)
            } else {
                t.name.clone()
            };
            (t.oid, entity_name(&name))
        })
        .collect();

    let mut out = String::from("erDiagram\n");
    for table in &model.tables {
        let name = &names[&table.oid];
        if table.columns.is_empty() {
            let _ = writeln!(out, "    {name}");
            continue;
        }
        let referencing: HashSet<i16> = model
            .foreign_keys
            .iter()
            .filter(|fk| fk.child == table.oid)
            .flat_map(|fk| fk.child_columns.iter().copied())
            .collect();
        let _ = writeln!(out, "    {name} {{");
        for column in &table.columns {
            let keys = match (column.primary, referencing.contains(&column.attnum)) {
                (true, true) => " PK, FK",
                (true, false) => " PK",
                (false, true) => " FK",
                (false, false) => "",
            };
            let note = notes
                .get(&(table.oid, column.attnum))
                .map_or_default(|notes| format!(" \"{}\"", notes.join(", ").replace('"', "'")));
            let _ = writeln!(
                out,
                "        {} {}{keys}{note}",
                attribute_word(&column.data_type),
                attribute_word(&column.name),
            );
        }
        out.push_str("    }\n");
    }

    for fk in &model.foreign_keys {
        if !names.contains_key(&fk.child) || !names.contains_key(&fk.parent) {
            continue;
        }
        let child = model.tables.iter().find(|t| t.oid == fk.child);
        let column =
            |attnum: &i16| child.and_then(|t| t.columns.iter().find(|c| c.attnum == *attnum));
        let required = fk
            .child_columns
            .iter()
            .all(|n| column(n).is_some_and(|c| c.not_null));
        let identifying = fk
            .child_columns
            .iter()
            .all(|n| column(n).is_some_and(|c| c.primary));
        let _ = writeln!(
            out,
            "    {parent} {left}{line}{right} {child} : \"{label}\"",
            parent = names[&fk.parent],
            child = names[&fk.child],
            left = if required { "||" } else { "|o" },
            line = if identifying { "--" } else { ".." },
            right = if fk.unique { "o|" } else { "o{" },
            label = fk.name.replace('"', "'"),
        );
    }
    out
}

/// The notes link-only tables put on drawn columns, by `(table, attnum)`:
/// a key onto one becomes `→ name` on the referencing column, a key from
/// one `← name` on the referenced column.
fn link_notes(model: &DataModel, qualify: bool) -> BTreeMap<(u32, i16), Vec<String>> {
    let link_name = |link: &LinkTable| {
        if qualify {
            format!("{}.{}", link.schema, link.name)
        } else {
            link.name.clone()
        }
    };
    let mut notes: BTreeMap<(u32, i16), Vec<String>> = BTreeMap::new();
    for fk in &model.foreign_keys {
        if let Some(link) = model.link(fk.parent) {
            if let Some(&attnum) = fk.child_columns.first() {
                notes
                    .entry((fk.child, attnum))
                    .or_default()
                    .push(format!("→ {}", link_name(link)));
            }
        } else if let Some(link) = model.link(fk.child)
            && let Some(&attnum) = fk.parent_columns.first()
        {
            notes
                .entry((fk.parent, attnum))
                .or_default()
                .push(format!("← {}", link_name(link)));
        }
    }
    notes
}

/// An entity name as Mermaid accepts it: bare when it is a plain word,
/// otherwise double-quoted (with any `"` in it, which a quoted name cannot
/// hold, turned into `'`).
fn entity_name(name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if plain {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "'"))
    }
}

/// A column's type or name as one Mermaid attribute word: Mermaid has no
/// quoting there, so anything outside its word characters (spaces in
/// `character varying(20)`, the comma in `numeric(10,2)`, quotes) becomes
/// `_`, and a word that cannot start one gets a leading `_`.
fn attribute_word(text: &str) -> String {
    let mut word: String = text
        .chars()
        .filter(|&c| c != '"')
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '(' | ')' | '[' | ']') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        word.insert(0, '_');
    }
    word
}

fn text(row: &SimpleQueryRow, ix: usize) -> String {
    row.get(ix).unwrap_or_default().to_string()
}

fn number(row: &SimpleQueryRow, ix: usize) -> u32 {
    row.get(ix)
        .and_then(|value| value.parse().ok())
        .unwrap_or_default()
}

/// A Postgres integer array in text form (`{2,3}`).
fn int_array(text: &str) -> Vec<i16> {
    text.trim_matches(['{', '}'])
        .split(',')
        .filter_map(|n| n.trim().parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fk(name: &str, child: u32, child_columns: &[i16], parent: u32) -> ForeignKey {
        ForeignKey {
            name: name.into(),
            child,
            child_columns: child_columns.to_vec(),
            parent,
            parent_columns: vec![1],
            unique: false,
        }
    }

    fn column(attnum: i16, name: &str, data_type: &str, not_null: bool, primary: bool) -> Column {
        Column {
            attnum,
            name: name.into(),
            data_type: data_type.into(),
            not_null,
            primary,
        }
    }

    fn table(oid: u32, schema: &str, name: &str, columns: Vec<Column>) -> Table {
        Table {
            oid,
            schema: schema.into(),
            name: name.into(),
            columns,
        }
    }

    fn graph(seed: u32, foreign_keys: Vec<ForeignKey>) -> Graph {
        Graph {
            seed,
            names: BTreeMap::new(),
            foreign_keys,
        }
    }

    /// The oids `reach` returns, in order.
    fn reach(graph: &Graph, direction: Direction, depth: usize, pruned: &[u32]) -> Vec<u32> {
        graph
            .reach(direction, depth, &pruned.iter().copied().collect())
            .iter()
            .map(|reached| reached.oid)
            .collect()
    }

    /// 1 `customers` ← 2 `orders` ← 3 `order_events`; 4 is unrelated.
    fn shop(seed: u32) -> Graph {
        graph(
            seed,
            vec![fk("orders_fk", 2, &[2], 1), fk("events_fk", 3, &[2], 2)],
        )
    }

    #[test]
    fn reach_follows_keys_both_ways_up_to_depth() {
        assert_eq!(reach(&shop(2), Direction::Both, 0, &[]), vec![2]);
        assert_eq!(reach(&shop(2), Direction::Both, 1, &[]), vec![2, 1, 3]);
        assert_eq!(reach(&shop(1), Direction::Both, 1, &[]), vec![1, 2]);
        assert_eq!(reach(&shop(1), Direction::Both, 2, &[]), vec![1, 2, 3]);
        assert_eq!(reach(&shop(4), Direction::Both, 5, &[]), vec![4]);
        let hops: Vec<usize> = shop(1)
            .reach(Direction::Both, 2, &HashSet::new())
            .iter()
            .map(|reached| reached.hops)
            .collect();
        assert_eq!(hops, vec![0, 1, 2]);
    }

    #[test]
    fn reach_follows_only_the_chosen_direction() {
        assert_eq!(reach(&shop(2), Direction::References, 3, &[]), vec![2, 1]);
        assert_eq!(reach(&shop(2), Direction::ReferencedBy, 3, &[]), vec![2, 3]);
        assert_eq!(
            reach(&shop(3), Direction::References, 3, &[]),
            vec![3, 2, 1]
        );
        assert_eq!(reach(&shop(3), Direction::ReferencedBy, 3, &[]), vec![3]);
    }

    #[test]
    fn reach_lists_a_pruned_table_but_not_what_lies_beyond_it() {
        assert_eq!(reach(&shop(1), Direction::Both, 5, &[2]), vec![1, 2]);
        // Pruning the seed changes nothing: it is always walked from.
        assert_eq!(reach(&shop(1), Direction::Both, 5, &[1]), vec![1, 2, 3]);
    }

    #[test]
    fn neighbours_lists_both_directions_once_and_never_itself() {
        let graph = graph(
            2,
            vec![
                fk("orders_fk", 2, &[2], 1),
                fk("orders_fk2", 2, &[3], 1),
                fk("events_fk", 3, &[2], 2),
                fk("self", 2, &[4], 2),
            ],
        );
        assert_eq!(graph.neighbours(2), vec![1, 3]);
        assert_eq!(graph.neighbours(4), Vec::<u32>::new());
        assert!(graph.references(2, 1));
        assert!(!graph.references(1, 2));
    }

    #[test]
    fn reach_survives_cycles_and_self_references() {
        let keys = vec![
            fk("a_b", 1, &[1], 2),
            fk("b_a", 2, &[1], 1),
            fk("a_parent", 1, &[2], 1),
        ];
        assert_eq!(reach(&graph(1, keys), Direction::Both, 10, &[]), vec![1, 2]);
    }

    #[test]
    fn mermaid_notes_link_only_tables_on_the_columns_instead_of_drawing_them() {
        let model = DataModel {
            links: vec![
                LinkTable {
                    oid: 9,
                    schema: "app".into(),
                    name: "status".into(),
                },
                LinkTable {
                    oid: 8,
                    schema: "app".into(),
                    name: "audit".into(),
                },
            ],
            tables: vec![table(
                2,
                "app",
                "orders",
                vec![
                    column(1, "id", "integer", true, true),
                    column(2, "status_id", "integer", true, false),
                ],
            )],
            foreign_keys: vec![
                fk("orders_status_fkey", 2, &[2], 9),
                fk("audit_order_fkey", 8, &[1], 2),
            ],
        };
        let text = mermaid(&model);
        assert!(
            text.contains("        integer status_id FK \"→ status\"\n"),
            "{text}"
        );
        assert!(
            text.contains("        integer id PK \"← audit\"\n"),
            "{text}"
        );
        assert!(!text.contains("||"), "{text}");
        assert!(!text.contains("status {"), "{text}");
    }

    #[test]
    fn int_array_parses_the_text_form() {
        assert_eq!(int_array("{2}"), vec![2]);
        assert_eq!(int_array("{1,3}"), vec![1, 3]);
        assert_eq!(int_array(""), Vec::<i16>::new());
    }

    #[test]
    fn attribute_words_keep_to_mermaid_word_characters() {
        assert_eq!(attribute_word("integer"), "integer");
        assert_eq!(attribute_word("numeric(10,2)"), "numeric(10_2)");
        assert_eq!(
            attribute_word("character varying(20)"),
            "character_varying(20)"
        );
        assert_eq!(attribute_word("\"Odd\" name"), "Odd_name");
        assert_eq!(attribute_word("2fa"), "_2fa");
    }

    #[test]
    fn entity_names_are_quoted_only_when_needed() {
        assert_eq!(entity_name("orders"), "orders");
        assert_eq!(entity_name("app.orders"), "\"app.orders\"");
        assert_eq!(entity_name("say \"hi\""), "\"say 'hi'\"");
    }

    #[test]
    fn mermaid_draws_tables_and_relationships() {
        let model = DataModel {
            links: Vec::new(),
            tables: vec![
                table(
                    2,
                    "app",
                    "orders",
                    vec![
                        column(1, "id", "integer", true, true),
                        column(2, "customer_id", "integer", true, false),
                        column(3, "amount", "numeric(10,2)", true, false),
                    ],
                ),
                table(
                    1,
                    "app",
                    "customers",
                    vec![column(1, "id", "integer", true, true)],
                ),
                table(3, "app", "empty", Vec::new()),
            ],
            foreign_keys: vec![fk("orders_customer_id_fkey", 2, &[2], 1)],
        };
        assert_eq!(
            mermaid(&model),
            "erDiagram\n\
             \x20   orders {\n\
             \x20       integer id PK\n\
             \x20       integer customer_id FK\n\
             \x20       numeric(10_2) amount\n\
             \x20   }\n\
             \x20   customers {\n\
             \x20       integer id PK\n\
             \x20   }\n\
             \x20   empty\n\
             \x20   customers ||..o{ orders : \"orders_customer_id_fkey\"\n"
        );
    }

    #[test]
    fn mermaid_cardinality_follows_nullability_uniqueness_and_key() {
        // A one-to-one extension table keyed by its parent's id, and an
        // optional self-reference.
        let mut profile = fk("profile_fk", 2, &[1], 1);
        profile.unique = true;
        let model = DataModel {
            links: Vec::new(),
            tables: vec![
                table(
                    1,
                    "app",
                    "users",
                    vec![
                        column(1, "id", "integer", true, true),
                        column(2, "manager_id", "integer", false, false),
                    ],
                ),
                table(
                    2,
                    "auth",
                    "profiles",
                    vec![column(1, "user_id", "integer", true, true)],
                ),
            ],
            foreign_keys: vec![profile, fk("manager_fk", 1, &[2], 1)],
        };
        let text = mermaid(&model);
        assert!(text.contains("        integer user_id PK, FK\n"), "{text}");
        assert!(
            text.contains("    \"app.users\" ||--o| \"auth.profiles\" : \"profile_fk\"\n"),
            "{text}"
        );
        assert!(
            text.contains("    \"app.users\" |o..o{ \"app.users\" : \"manager_fk\"\n"),
            "{text}"
        );
    }

    #[test]
    #[ignore = "requires the docker Postgres on localhost:5433"]
    fn embedded_docker_orders_model_reaches_both_neighbours() {
        let mut catalog = Catalog::connect("postgres://pgui:pgui@localhost:5433/pgui_test")
            .expect("docker database");
        let (_, model) = load(&mut catalog, "app", "orders", 1).expect("model loads");
        let names: Vec<&str> = model.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["orders", "customers", "order_events"]);
        assert_eq!(model.foreign_keys.len(), 2);
        let text = mermaid(&model);
        assert!(text.contains("customers ||..o{ orders"), "{text}");
        assert!(text.contains("orders ||..o{ order_events"), "{text}");
    }

    #[test]
    #[ignore = "requires the docker Postgres on localhost:5433"]
    fn embedded_docker_lists_tables_and_finds_one_by_name() {
        let mut catalog = Catalog::connect("postgres://pgui:pgui@localhost:5433/pgui_test")
            .expect("docker database");
        let tables = list_tables(&mut catalog).expect("tables list");
        let orders = tables
            .iter()
            .find(|t| t.schema == "app" && t.name == "orders")
            .expect("app.orders listed");
        assert!(tables.iter().all(|t| t.schema != "pg_catalog"));
        assert_eq!(
            find_table(&mut catalog, "app", "orders").expect("found"),
            orders.oid
        );
        assert!(find_table(&mut catalog, "app", "no_such_table").is_err());
    }
}
