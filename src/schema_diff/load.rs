//! A [`SchemaModel`] read from a live connection (design §8).
//!
//! One catalog query per object kind across every chosen schema — about a
//! dozen in all, however many objects there are — rather than the browser's
//! per-object `Catalog::*_definition` calls, which would take thousands of
//! round trips on a large schema. Rows are routed to their object by oid, so a
//! child row whose parent was left out (a partition's index, a column of an
//! extension's table) simply finds no parent and is dropped.
//!
//! Every comparable value is what the server renders (`format_type`,
//! `pg_get_*def`, `pg_get_expr`), never text rebuilt here; see
//! [`super::model`]. Objects that belong to an extension are left out, as
//! are partitions, identity sequences and the `plpgsql` extension every
//! database has.

use std::collections::{BTreeMap, HashMap};

use postgres::SimpleQueryRow;

use crate::db::{Catalog, quote_literal};

use super::ModelSource;
use super::model::{
    Attribute, Column, Constraint, ConstraintKind, Domain, Extension, Identity, Index, ObjectKey,
    QualifiedName, Routine, RoutineKey, RoutineKind, Schema, SchemaModel, Sequence, Table, Trigger,
    TypeKind, UserType, View,
};

/// A saved connection as one side of a comparison.
pub struct ConnectionSource {
    /// What the script header calls it: the saved name, else the masked URL.
    pub label: String,
    pub conn_str: String,
}

impl ModelSource for ConnectionSource {
    fn label(&self) -> String {
        self.label.clone()
    }

    fn load(&self, schemas: &[String]) -> Result<SchemaModel, String> {
        let mut catalog = Catalog::connect(&self.conn_str)?;
        load(&mut catalog, schemas)
    }
}

/// Read every modelled object of `schemas` through `catalog`.
pub fn load(catalog: &mut Catalog, schemas: &[String]) -> Result<SchemaModel, String> {
    let mut loader = Loader {
        catalog,
        schemas: schema_array(schemas),
        model: SchemaModel::default(),
        relations: HashMap::new(),
        types: HashMap::new(),
        composites: HashMap::new(),
        routines: HashMap::new(),
    };
    loader.server_version()?;
    loader.schemas()?;
    loader.extensions()?;
    loader.relations()?;
    loader.sequences()?;
    loader.types()?;
    loader.enum_labels()?;
    loader.columns()?;
    loader.constraints()?;
    loader.indexes()?;
    loader.triggers()?;
    loader.routines()?;
    loader.dependencies()?;
    Ok(loader.model)
}

/// What a `pg_class` row became in the model.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RelationKind {
    Table,
    View,
    Matview,
    Sequence,
}

struct Loader<'a> {
    catalog: &'a mut Catalog,
    /// The chosen schemas as a SQL `name[]` literal.
    schemas: String,
    model: SchemaModel,
    /// `pg_class` oid → the modelled relation.
    relations: HashMap<u32, (QualifiedName, RelationKind)>,
    /// `pg_type` oid → the modelled type.
    types: HashMap<u32, QualifiedName>,
    /// A composite type's `typrelid` → the type, so its attributes (rows of
    /// `pg_attribute`) and dependencies (recorded on `pg_class`) find it.
    composites: HashMap<u32, QualifiedName>,
    /// `pg_proc` oid → the modelled routine.
    routines: HashMap<u32, RoutineKey>,
}

impl Loader<'_> {
    fn query(&mut self, what: &str, sql: &str) -> Result<Vec<SimpleQueryRow>, String> {
        self.catalog
            .rows(sql)
            .map_err(|err| format!("Reading {what} failed: {err}"))
    }

    fn server_version(&mut self) -> Result<(), String> {
        let rows = self.query(
            "the server version",
            "SELECT pg_catalog.current_setting('server_version_num')",
        )?;
        self.model.server_version = rows
            .first()
            .and_then(|row| row.get(0))
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        Ok(())
    }

    fn schemas(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT n.nspname, pg_catalog.obj_description(n.oid, 'pg_namespace') \
             FROM pg_catalog.pg_namespace n \
             WHERE n.nspname = ANY({schemas})",
            schemas = self.schemas,
        );
        for row in self.query("schemas", &sql)? {
            self.model.schemas.insert(
                text(&row, 0),
                Schema {
                    comment: opt(&row, 1),
                },
            );
        }
        Ok(())
    }

    /// Extensions installed into one of the chosen schemas.
    fn extensions(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT e.extname, e.extversion, n.nspname, \
                    pg_catalog.obj_description(e.oid, 'pg_extension') \
             FROM pg_catalog.pg_extension e \
             JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
             WHERE n.nspname = ANY({schemas}) AND e.extname <> 'plpgsql'",
            schemas = self.schemas,
        );
        for row in self.query("extensions", &sql)? {
            self.model.extensions.insert(
                text(&row, 0),
                Extension {
                    version: text(&row, 1),
                    schema: text(&row, 2),
                    comment: opt(&row, 3),
                },
            );
        }
        Ok(())
    }

    /// Tables, views and materialized views, empty for now: their columns,
    /// constraints, indexes and triggers are routed to them afterwards.
    fn relations(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT c.oid, n.nspname, c.relname, c.relkind, c.relispartition, \
                    pg_catalog.obj_description(c.oid, 'pg_class'), \
                    CASE WHEN c.relkind = 'p' THEN pg_catalog.pg_get_partkeydef(c.oid) END, \
                    CASE WHEN c.relkind IN ('v', 'm') THEN pg_catalog.pg_get_viewdef(c.oid) END, \
                    EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhrelid = c.oid) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = ANY({schemas}) AND c.relkind IN ('r', 'p', 'v', 'm') \
               AND {member}",
            schemas = self.schemas,
            member = not_extension_member("pg_class", "c.oid"),
        );
        for row in self.query("tables and views", &sql)? {
            let name = QualifiedName::new(text(&row, 1), text(&row, 2));
            if flag(&row, 4) {
                self.model.ignored_partitions += 1;
                continue;
            }
            let comment = opt(&row, 5);
            let kind = match text(&row, 3).as_str() {
                "v" | "m" => {
                    let view = View {
                        definition: text(&row, 7),
                        columns: Vec::new(),
                        comment,
                    };
                    if text(&row, 3) == "m" {
                        self.model.matviews.insert(name.clone(), view);
                        RelationKind::Matview
                    } else {
                        self.model.views.insert(name.clone(), view);
                        RelationKind::View
                    }
                }
                _ => {
                    if flag(&row, 8) {
                        self.model.inheritance_children.push(name.clone());
                    }
                    let table = Table {
                        partition_by: opt(&row, 6),
                        comment,
                        ..Table::default()
                    };
                    self.model.tables.insert(name.clone(), table);
                    RelationKind::Table
                }
            };
            self.relations.insert(oid(&row, 0), (name, kind));
        }
        Ok(())
    }

    /// Sequences other than identity ones, which belong to their column.
    fn sequences(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT s.seqrelid, n.nspname, c.relname, pg_catalog.format_type(s.seqtypid, NULL), \
                    s.seqstart, s.seqincrement, s.seqmin, s.seqmax, s.seqcache, s.seqcycle, \
                    dep.deptype, tn.nspname, tc.relname, ta.attname, \
                    pg_catalog.obj_description(s.seqrelid, 'pg_class') \
             FROM pg_catalog.pg_sequence s \
             JOIN pg_catalog.pg_class c ON c.oid = s.seqrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_catalog.pg_depend dep \
                    ON dep.classid = 'pg_catalog.pg_class'::regclass AND dep.objid = s.seqrelid \
                   AND dep.refclassid = 'pg_catalog.pg_class'::regclass AND dep.deptype IN ('a', 'i') \
             LEFT JOIN pg_catalog.pg_class tc ON tc.oid = dep.refobjid \
             LEFT JOIN pg_catalog.pg_namespace tn ON tn.oid = tc.relnamespace \
             LEFT JOIN pg_catalog.pg_attribute ta \
                    ON ta.attrelid = dep.refobjid AND ta.attnum = dep.refobjsubid \
             WHERE n.nspname = ANY({schemas}) AND {member}",
            schemas = self.schemas,
            member = not_extension_member("pg_class", "s.seqrelid"),
        );
        for row in self.query("sequences", &sql)? {
            if text(&row, 10) == "i" {
                continue;
            }
            let name = QualifiedName::new(text(&row, 1), text(&row, 2));
            let owned_by = opt(&row, 13)
                .map(|column| (QualifiedName::new(text(&row, 11), text(&row, 12)), column));
            self.model.sequences.insert(
                name.clone(),
                Sequence {
                    data_type: text(&row, 3),
                    start: int(&row, 4),
                    increment: int(&row, 5),
                    min: int(&row, 6),
                    max: int(&row, 7),
                    cache: int(&row, 8),
                    cycle: flag(&row, 9),
                    owned_by,
                    comment: opt(&row, 14),
                },
            );
            self.relations
                .insert(oid(&row, 0), (name, RelationKind::Sequence));
        }
        Ok(())
    }

    /// Enums, domains and stand-alone composite types (not a table's row
    /// type). Enum labels and composite attributes are filled in afterwards.
    fn types(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT t.oid, n.nspname, t.typname, t.typtype, t.typrelid, \
                    pg_catalog.format_type(t.typbasetype, t.typtypmod), t.typnotnull, t.typdefault, \
                    CASE WHEN t.typtype = 'd' AND t.typcollation <> bt.typcollation \
                         THEN {collation} END, \
                    pg_catalog.obj_description(t.oid, 'pg_type') \
             FROM pg_catalog.pg_type t \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
             LEFT JOIN pg_catalog.pg_type bt ON bt.oid = t.typbasetype \
             WHERE n.nspname = ANY({schemas}) \
               AND (t.typtype IN ('e', 'd') \
                    OR (t.typtype = 'c' AND (SELECT r.relkind FROM pg_catalog.pg_class r \
                                             WHERE r.oid = t.typrelid) = 'c')) \
               AND {member}",
            schemas = self.schemas,
            collation = collation_name("t.typcollation"),
            member = not_extension_member("pg_type", "t.oid"),
        );
        for row in self.query("types", &sql)? {
            let name = QualifiedName::new(text(&row, 1), text(&row, 2));
            let kind = match text(&row, 3).as_str() {
                "e" => TypeKind::Enum(Vec::new()),
                "c" => {
                    self.composites.insert(oid(&row, 4), name.clone());
                    TypeKind::Composite(Vec::new())
                }
                _ => TypeKind::Domain(Domain {
                    base_type: text(&row, 5),
                    default: opt(&row, 7),
                    not_null: flag(&row, 6),
                    collation: opt(&row, 8),
                    constraints: BTreeMap::new(),
                }),
            };
            self.model.types.insert(
                name.clone(),
                UserType {
                    kind,
                    comment: opt(&row, 9),
                },
            );
            self.types.insert(oid(&row, 0), name);
        }
        Ok(())
    }

    fn enum_labels(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT e.enumtypid, e.enumlabel \
             FROM pg_catalog.pg_enum e \
             JOIN pg_catalog.pg_type t ON t.oid = e.enumtypid \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
             WHERE n.nspname = ANY({schemas}) \
             ORDER BY e.enumtypid, e.enumsortorder",
            schemas = self.schemas,
        );
        for row in self.query("enum labels", &sql)? {
            let Some(name) = self.types.get(&oid(&row, 0)) else {
                continue;
            };
            if let Some(UserType {
                kind: TypeKind::Enum(labels),
                ..
            }) = self.model.types.get_mut(name)
            {
                labels.push(text(&row, 1));
            }
        }
        Ok(())
    }

    /// Columns of tables and views, and attributes of composite types, in
    /// attribute order. A table's inherited columns are left out with the
    /// inheritance itself (design §9).
    fn columns(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT a.attrelid, a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), \
                    a.attnotnull, pg_catalog.pg_get_expr(d.adbin, d.adrelid), \
                    CASE WHEN a.attcollation <> 0 AND a.attcollation <> t.typcollation \
                         THEN {collation} END, \
                    a.attidentity, a.attgenerated, a.attislocal, \
                    pg_catalog.col_description(a.attrelid, a.attnum) \
             FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             WHERE n.nspname = ANY({schemas}) AND c.relkind IN ('r', 'p', 'v', 'm', 'c') \
               AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attrelid, a.attnum",
            schemas = self.schemas,
            collation = collation_name("a.attcollation"),
        );
        for row in self.query("columns", &sql)? {
            let relid = oid(&row, 0);
            let attribute = Attribute {
                name: text(&row, 1),
                data_type: text(&row, 2),
                collation: opt(&row, 5),
            };
            if let Some(name) = self.composites.get(&relid) {
                if let Some(UserType {
                    kind: TypeKind::Composite(attributes),
                    ..
                }) = self.model.types.get_mut(name)
                {
                    attributes.push(attribute);
                }
                continue;
            }
            let Some((name, kind)) = self.relations.get(&relid) else {
                continue;
            };
            match kind {
                RelationKind::View | RelationKind::Matview => {
                    let views = if *kind == RelationKind::View {
                        &mut self.model.views
                    } else {
                        &mut self.model.matviews
                    };
                    if let Some(view) = views.get_mut(name) {
                        view.columns.push(attribute);
                    }
                }
                RelationKind::Table if flag(&row, 8) => {
                    // The expression of a generated column is stored as its
                    // default; it is not one.
                    let generated = !text(&row, 7).is_empty();
                    let expression = opt(&row, 4);
                    let column = Column {
                        name: attribute.name,
                        data_type: attribute.data_type,
                        not_null: flag(&row, 3),
                        default: if generated { None } else { expression.clone() },
                        collation: attribute.collation,
                        identity: Identity::from_code(&text(&row, 6)),
                        generated: if generated { expression } else { None },
                        comment: opt(&row, 9),
                    };
                    if let Some(table) = self.model.tables.get_mut(name) {
                        table.columns.push(column);
                    }
                }
                RelationKind::Table | RelationKind::Sequence => {}
            }
        }
        Ok(())
    }

    /// Table constraints and domain constraints. NOT NULL is a column (or
    /// domain) property in the model, and constraints inherited from a parent
    /// are left out with the inheritance.
    fn constraints(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT con.conrelid, con.contypid, con.conname, con.contype, \
                    pg_catalog.pg_get_constraintdef(con.oid), \
                    pg_catalog.obj_description(con.oid, 'pg_constraint') \
             FROM pg_catalog.pg_constraint con \
             JOIN pg_catalog.pg_namespace n ON n.oid = con.connamespace \
             WHERE n.nspname = ANY({schemas}) AND con.contype IN ('p', 'u', 'c', 'x', 'f') \
               AND con.conislocal",
            schemas = self.schemas,
        );
        for row in self.query("constraints", &sql)? {
            let (Some(kind), name, definition) = (
                ConstraintKind::from_code(&text(&row, 3)),
                text(&row, 2),
                text(&row, 4),
            ) else {
                continue;
            };
            if let Some(type_name) = self.types.get(&oid(&row, 1)) {
                if let Some(UserType {
                    kind: TypeKind::Domain(domain),
                    ..
                }) = self.model.types.get_mut(type_name)
                {
                    domain.constraints.insert(name, definition);
                }
            } else if let Some(table) = self.table_mut(oid(&row, 0)) {
                table.constraints.insert(
                    name,
                    Constraint {
                        kind,
                        definition,
                        comment: opt(&row, 5),
                    },
                );
            }
        }
        Ok(())
    }

    /// Indexes that do not implement a constraint; those come and go with it.
    fn indexes(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT ix.indrelid, ci.relname, pg_catalog.pg_get_indexdef(ix.indexrelid), \
                    pg_catalog.obj_description(ix.indexrelid, 'pg_class') \
             FROM pg_catalog.pg_index ix \
             JOIN pg_catalog.pg_class ci ON ci.oid = ix.indexrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = ci.relnamespace \
             WHERE n.nspname = ANY({schemas}) \
               AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint con \
                               WHERE con.conindid = ix.indexrelid)",
            schemas = self.schemas,
        );
        for row in self.query("indexes", &sql)? {
            if let Some(table) = self.table_mut(oid(&row, 0)) {
                table.indexes.insert(
                    text(&row, 1),
                    Index {
                        definition: text(&row, 2),
                        comment: opt(&row, 3),
                    },
                );
            }
        }
        Ok(())
    }

    /// User triggers; internal ones (a foreign key's) and the clones a
    /// partitioned table's trigger leaves on each partition are left out.
    fn triggers(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT t.tgrelid, t.tgname, pg_catalog.pg_get_triggerdef(t.oid), \
                    pg_catalog.obj_description(t.oid, 'pg_trigger') \
             FROM pg_catalog.pg_trigger t \
             JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = ANY({schemas}) AND NOT t.tgisinternal AND t.tgparentid = 0",
            schemas = self.schemas,
        );
        for row in self.query("triggers", &sql)? {
            if let Some(table) = self.table_mut(oid(&row, 0)) {
                table.triggers.insert(
                    text(&row, 1),
                    Trigger {
                        definition: text(&row, 2),
                        comment: opt(&row, 3),
                    },
                );
            }
        }
        Ok(())
    }

    /// Functions and procedures; aggregates and window functions are not
    /// modelled.
    fn routines(&mut self) -> Result<(), String> {
        let sql = format!(
            "SELECT p.oid, n.nspname, p.proname, \
                    pg_catalog.pg_get_function_identity_arguments(p.oid), p.prokind, \
                    CASE WHEN p.prokind = 'f' THEN pg_catalog.pg_get_function_result(p.oid) END, \
                    pg_catalog.pg_get_functiondef(p.oid), \
                    pg_catalog.obj_description(p.oid, 'pg_proc') \
             FROM pg_catalog.pg_proc p \
             JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = ANY({schemas}) AND p.prokind IN ('f', 'p') AND {member}",
            schemas = self.schemas,
            member = not_extension_member("pg_proc", "p.oid"),
        );
        for row in self.query("functions and procedures", &sql)? {
            let Some(kind) = RoutineKind::from_code(&text(&row, 4)) else {
                continue;
            };
            let key = RoutineKey {
                name: QualifiedName::new(text(&row, 1), text(&row, 2)),
                identity_args: text(&row, 3),
            };
            self.model.routines.insert(
                key.clone(),
                Routine {
                    kind,
                    result: opt(&row, 5),
                    definition: text(&row, 6),
                    comment: opt(&row, 7),
                },
            );
            self.routines.insert(oid(&row, 0), key);
        }
        Ok(())
    }

    /// Normal dependencies between modelled objects. A view's dependencies
    /// are recorded on its `_RETURN` rule, so they are lifted onto the view;
    /// a composite type's attribute types on its `pg_class` row, so they are
    /// lifted onto the type.
    fn dependencies(&mut self) -> Result<(), String> {
        let sql = "SELECT CASE WHEN d.classid = 'pg_catalog.pg_rewrite'::regclass \
                               THEN 'pg_class' ELSE d.classid::regclass::text END, \
                          CASE WHEN d.classid = 'pg_catalog.pg_rewrite'::regclass \
                               THEN r.ev_class ELSE d.objid END, \
                          d.refclassid::regclass::text, d.refobjid \
                   FROM pg_catalog.pg_depend d \
                   LEFT JOIN pg_catalog.pg_rewrite r \
                          ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND r.oid = d.objid \
                   WHERE d.deptype = 'n' \
                     AND d.classid IN ('pg_catalog.pg_class'::regclass, \
                                       'pg_catalog.pg_rewrite'::regclass, \
                                       'pg_catalog.pg_type'::regclass, \
                                       'pg_catalog.pg_proc'::regclass) \
                     AND d.refclassid IN ('pg_catalog.pg_class'::regclass, \
                                          'pg_catalog.pg_type'::regclass, \
                                          'pg_catalog.pg_proc'::regclass)";
        for row in self.query("dependencies", sql)? {
            let object = self.object_key(&text(&row, 0), oid(&row, 1));
            let on = self.object_key(&text(&row, 2), oid(&row, 3));
            if let (Some(object), Some(on)) = (object, on)
                && object != on
            {
                self.model
                    .dependencies
                    .entry(object)
                    .or_default()
                    .insert(on);
            }
        }
        Ok(())
    }

    /// The modelled object a `pg_depend` side names, if it is one.
    fn object_key(&self, catalog: &str, oid: u32) -> Option<ObjectKey> {
        match catalog {
            "pg_class" => self
                .relations
                .get(&oid)
                .map(|(name, _)| ObjectKey::Relation(name.clone()))
                .or_else(|| self.composites.get(&oid).cloned().map(ObjectKey::Type)),
            "pg_type" => self.types.get(&oid).cloned().map(ObjectKey::Type),
            "pg_proc" => self.routines.get(&oid).cloned().map(ObjectKey::Routine),
            _ => None,
        }
    }

    fn table_mut(&mut self, relid: u32) -> Option<&mut Table> {
        match self.relations.get(&relid) {
            Some((name, RelationKind::Table)) => self.model.tables.get_mut(name),
            _ => None,
        }
    }
}

/// The chosen schemas as a `name[]` literal for `= ANY(…)`.
fn schema_array(schemas: &[String]) -> String {
    let names: Vec<String> = schemas.iter().map(|schema| quote_literal(schema)).collect();
    format!("ARRAY[{}]::pg_catalog.name[]", names.join(", "))
}

/// A condition that holds when the object `oid` of `catalog` does not belong
/// to an extension.
fn not_extension_member(catalog: &str, oid: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend e \
                     WHERE e.classid = 'pg_catalog.{catalog}'::regclass \
                       AND e.objid = {oid} AND e.deptype = 'e')"
    )
}

/// The quoted, schema-qualified name of collation `oid`.
fn collation_name(oid: &str) -> String {
    format!(
        "(SELECT pg_catalog.quote_ident(cn.nspname) || '.' || pg_catalog.quote_ident(co.collname) \
          FROM pg_catalog.pg_collation co \
          JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace \
          WHERE co.oid = {oid})"
    )
}

fn text(row: &SimpleQueryRow, ix: usize) -> String {
    row.get(ix).unwrap_or_default().to_owned()
}

fn opt(row: &SimpleQueryRow, ix: usize) -> Option<String> {
    row.get(ix).map(ToOwned::to_owned)
}

fn flag(row: &SimpleQueryRow, ix: usize) -> bool {
    row.get(ix) == Some("t")
}

fn int(row: &SimpleQueryRow, ix: usize) -> i64 {
    row.get(ix)
        .and_then(|value| value.parse().ok())
        .unwrap_or_default()
}

fn oid(row: &SimpleQueryRow, ix: usize) -> u32 {
    row.get(ix)
        .and_then(|value| value.parse().ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::diff::{ObjectKind, diff};
    use super::super::script::{Header, Mode, render};
    use super::*;

    const CONN: &str = "postgres://pgui:pgui@localhost:5433/pgui_test";

    fn load_app() -> SchemaModel {
        let source = ConnectionSource {
            label: "docker".into(),
            conn_str: CONN.into(),
        };
        source.load(&["app".into()]).expect("app schema loads")
    }

    #[test]
    fn schema_array_quotes_each_name() {
        assert_eq!(
            schema_array(&["app".into(), "it's".into()]),
            "ARRAY['app', 'it''s']::pg_catalog.name[]"
        );
    }

    #[test]
    #[ignore = "requires the docker Postgres on localhost:5433"]
    fn embedded_docker_app_schema_loads() {
        let model = load_app();
        assert!(model.major_version() >= 14);
        assert!(model.schemas.contains_key("app"));

        let orders = &model.tables[&QualifiedName::new("app", "orders")];
        let id = orders.column("id").expect("orders.id");
        assert!(id.not_null);
        assert!(
            id.default
                .as_deref()
                .is_some_and(|d| d.starts_with("nextval("))
        );
        let amount = orders.column("amount").expect("orders.amount");
        assert_eq!(amount.data_type, "numeric(10,2)");
        assert!(
            orders
                .constraints
                .values()
                .any(|c| c.kind == ConstraintKind::PrimaryKey)
        );
        assert!(
            orders
                .constraints
                .values()
                .any(|c| c.kind == ConstraintKind::ForeignKey)
        );
        assert!(orders.indexes.contains_key("idx_orders_customer_id"));
        // The primary key's index belongs to the constraint, not the list.
        assert!(!orders.indexes.contains_key("orders_pkey"));

        let sequence = &model.sequences[&QualifiedName::new("app", "orders_id_seq")];
        assert_eq!(
            sequence.owned_by,
            Some((QualifiedName::new("app", "orders"), "id".into()))
        );

        let view = QualifiedName::new("app", "customer_open_order_total_amount");
        assert_ne!(model.views[&view].columns, Vec::new());
        assert!(
            model.dependencies[&ObjectKey::Relation(view)]
                .contains(&ObjectKey::Relation(QualifiedName::new("app", "orders")))
        );
        assert!(
            model
                .routines
                .keys()
                .any(|key| key.name.name == "place_order")
        );
    }

    #[test]
    #[ignore = "requires the docker Postgres on localhost:5433"]
    fn embedded_docker_schema_against_itself_has_no_diff() {
        let model = load_app();
        assert!(diff(&model, &load_app()).is_empty());
    }

    #[test]
    #[ignore = "requires the docker Postgres on localhost:5433"]
    fn embedded_docker_schema_renders_onto_an_empty_target() {
        let source = load_app();
        let target = SchemaModel {
            server_version: source.server_version,
            ..SchemaModel::default()
        };
        let header = Header {
            source: "docker",
            target: "empty",
            generated_at: "test",
            kinds: &ObjectKind::ALL,
        };
        let script = render(
            &diff(&target, &source),
            &target,
            &source,
            &header,
            Mode::Additive,
        )
        .expect("script renders");
        let text = &script.text;
        assert!(text.contains(r#"CREATE SCHEMA "app";"#));
        let table = text
            .find(r#"CREATE TABLE "app"."orders""#)
            .expect("orders created");
        let view = text
            .find(r#"CREATE VIEW "app"."customer_open_order_total_amount""#)
            .expect("view created");
        assert!(table < view);
    }
}
