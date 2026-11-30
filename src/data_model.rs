//! The data model around one table: the table, every table its foreign keys
//! connect it to within a number of hops (in either direction), and the
//! foreign keys between them — rendered as a Mermaid `erDiagram`.
//!
//! Loading reads every foreign key in the database in one query and walks
//! the graph here ([`neighbourhood`]), rather than with a recursive CTE, so
//! the walk is plain Rust the tests can drive. Only the tables the walk
//! reaches have their columns read, again in one query.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt::Write as _;

use postgres::SimpleQueryRow;

use crate::db::{Catalog, quote_literal};

/// The tables of one data model and the foreign keys among them.
pub struct DataModel {
    /// The table the model was drawn around first, the rest by schema and
    /// name.
    pub tables: Vec<Table>,
    /// Foreign keys whose both ends are in `tables`, by name.
    pub foreign_keys: Vec<ForeignKey>,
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
pub struct ForeignKey {
    pub name: String,
    pub child: u32,
    /// The referencing columns' `attnum`s, in key order.
    pub child_columns: Vec<i16>,
    pub parent: u32,
    /// The referencing columns are exactly a unique key of the child, so each
    /// parent row has at most one child row.
    pub unique: bool,
}

/// Read the data model around `schema.table`: the tables at most `depth`
/// foreign-key hops away from it, following keys in both directions.
pub fn load(
    catalog: &mut Catalog,
    schema: &str,
    table: &str,
    depth: usize,
) -> Result<DataModel, String> {
    let seed = catalog
        .scalar(&format!(
            "SELECT c.oid FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {schema} AND c.relname = {table} AND c.relkind IN ('r', 'p')",
            schema = quote_literal(schema),
            table = quote_literal(table),
        ))?
        .and_then(|oid| oid.parse().ok())
        .ok_or_else(|| format!("table {schema}.{table} not found"))?;

    let mut foreign_keys = load_foreign_keys(catalog)?;
    let oids = neighbourhood(seed, &foreign_keys, depth);
    let mut tables = load_tables(catalog, &oids)?;
    tables.sort_by(|a, b| {
        (a.oid != seed, &a.schema, &a.name).cmp(&(b.oid != seed, &b.schema, &b.name))
    });
    let kept: HashSet<u32> = oids.into_iter().collect();
    foreign_keys.retain(|fk| kept.contains(&fk.child) && kept.contains(&fk.parent));
    Ok(DataModel {
        tables,
        foreign_keys,
    })
}

/// Every foreign key in the database. The copies Postgres makes of a
/// partitioned table's key on each partition (`conparentid` set) are left
/// out, so a partitioned table draws one edge, not one per partition.
fn load_foreign_keys(catalog: &mut Catalog) -> Result<Vec<ForeignKey>, String> {
    // `indkey` is an `int2vector`, 0-based once cast; its first `indnkeyatts`
    // entries are the key (the rest are INCLUDE columns). A key of the same
    // size that contains every referencing column is exactly that set.
    let rows = catalog.rows(
        "SELECT con.conname, con.conrelid, con.confrelid, con.conkey, \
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
            unique: row.get(4) == Some("t"),
        })
        .collect())
}

/// The tables `oids` names with their columns, in attribute order.
fn load_tables(catalog: &mut Catalog, oids: &[u32]) -> Result<Vec<Table>, String> {
    let list = oids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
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
        list = quote_literal(&format!("{{{list}}}")),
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

/// The tables at most `depth` foreign-key hops from `seed`, following keys
/// both ways, in the order a breadth-first walk reaches them (`seed` first).
fn neighbourhood(seed: u32, foreign_keys: &[ForeignKey], depth: usize) -> Vec<u32> {
    let mut reached = vec![seed];
    let mut visited = HashSet::from([seed]);
    let mut queue = VecDeque::from([(seed, 0)]);
    while let Some((oid, hops)) = queue.pop_front() {
        if hops == depth {
            continue;
        }
        for fk in foreign_keys {
            let next = if fk.child == oid {
                fk.parent
            } else if fk.parent == oid {
                fk.child
            } else {
                continue;
            };
            if visited.insert(next) {
                reached.push(next);
                queue.push_back((next, hops + 1));
            }
        }
    }
    reached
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
        .any(|t| t.schema != model.tables[0].schema);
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
            let _ = writeln!(
                out,
                "        {} {}{keys}",
                attribute_word(&column.data_type),
                attribute_word(&column.name),
            );
        }
        out.push_str("    }\n");
    }

    for fk in &model.foreign_keys {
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

    #[test]
    fn neighbourhood_follows_keys_both_ways_up_to_depth() {
        // 1 customers ← 2 orders ← 3 order_events; 4 is unrelated.
        let keys = [fk("orders_fk", 2, &[2], 1), fk("events_fk", 3, &[2], 2)];
        assert_eq!(neighbourhood(2, &keys, 0), vec![2]);
        assert_eq!(neighbourhood(2, &keys, 1), vec![2, 1, 3]);
        assert_eq!(neighbourhood(1, &keys, 1), vec![1, 2]);
        assert_eq!(neighbourhood(1, &keys, 2), vec![1, 2, 3]);
        assert_eq!(neighbourhood(4, &keys, 5), vec![4]);
    }

    #[test]
    fn neighbourhood_survives_cycles_and_self_references() {
        let keys = [
            fk("a_b", 1, &[1], 2),
            fk("b_a", 2, &[1], 1),
            fk("a_parent", 1, &[2], 1),
        ];
        assert_eq!(neighbourhood(1, &keys, 10), vec![1, 2]);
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
        let model = load(&mut catalog, "app", "orders", 1).expect("model loads");
        let names: Vec<&str> = model.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["orders", "customers", "order_events"]);
        assert_eq!(model.foreign_keys.len(), 2);
        let text = mermaid(&model);
        assert!(text.contains("customers ||..o{ orders"), "{text}");
        assert!(text.contains("orders ||..o{ order_events"), "{text}");
    }
}
