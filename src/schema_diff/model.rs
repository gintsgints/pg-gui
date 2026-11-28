//! The comparable shape of a database's schemas.
//!
//! Fields hold what the server itself renders — `format_type`, `pg_get_expr`,
//! `pg_get_constraintdef`, `pg_get_indexdef`, `pg_get_viewdef`,
//! `pg_get_functiondef`, `pg_get_triggerdef` — never DDL rebuilt here, so two
//! servers that agree on an object produce equal values and a difference is a
//! real one. Collections are `BTreeMap`s keyed by identity (design §3), which
//! keeps a diff walk and the generated script in a stable order.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// A schema-qualified object name. Ordered by schema, then name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QualifiedName {
    pub schema: String,
    pub name: String,
}

impl QualifiedName {
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: schema.into(),
            name: name.into(),
        }
    }
}

/// Unquoted `schema.name`, for the script's explanatory comments; the
/// statements themselves quote both parts.
impl fmt::Display for QualifiedName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.schema, self.name)
    }
}

/// Every object of the chosen schemas on one side of a comparison.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SchemaModel {
    /// `server_version_num` (`140011` for 14.11).
    pub server_version: u32,
    pub schemas: BTreeMap<String, Schema>,
    /// Keyed by extension name: extensions are database-wide, the schema they
    /// install into is a property.
    pub extensions: BTreeMap<String, Extension>,
    pub tables: BTreeMap<QualifiedName, Table>,
    pub views: BTreeMap<QualifiedName, View>,
    pub matviews: BTreeMap<QualifiedName, View>,
    pub sequences: BTreeMap<QualifiedName, Sequence>,
    pub types: BTreeMap<QualifiedName, UserType>,
    pub routines: BTreeMap<RoutineKey, Routine>,
    /// Partitions are left out of the model (design §9); the header reports
    /// how many were skipped.
    pub ignored_partitions: usize,
    /// Tables that inherit from another one. They are compared as plain
    /// tables with the link ignored, which the header says by name.
    pub inheritance_children: Vec<QualifiedName>,
    /// What each object depends on, from `pg_depend` / `pg_rewrite`, between
    /// modelled objects only. The script orders view and type statements by
    /// it, and finds the views a change forces it to re-create. plpgsql
    /// bodies are not tracked here, nor by Postgres.
    pub dependencies: BTreeMap<ObjectKey, BTreeSet<ObjectKey>>,
}

/// An object as a dependency edge names it. Tables, views, materialized
/// views and sequences share `pg_class`, so they share one variant.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObjectKey {
    Relation(QualifiedName),
    Type(QualifiedName),
    Routine(RoutineKey),
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Relation(name) => write!(f, "{name}"),
            Self::Type(name) => write!(f, "type {name}"),
            Self::Routine(key) => write!(f, "{key}"),
        }
    }
}

impl SchemaModel {
    /// The server's major version (`14` for `140011`).
    pub fn major_version(&self) -> u32 {
        self.server_version / 10_000
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schema {
    pub comment: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extension {
    pub version: String,
    pub schema: String,
    pub comment: Option<String>,
}

/// An ordinary or partitioned table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Table {
    /// In attribute order, which is the order a `CREATE TABLE` lists them in.
    /// A diff matches columns by name and ignores the order (design §9).
    pub columns: Vec<Column>,
    pub constraints: BTreeMap<String, Constraint>,
    /// Indexes that do not implement a constraint; those come and go with
    /// the constraint itself.
    pub indexes: BTreeMap<String, Index>,
    pub triggers: BTreeMap<String, Trigger>,
    /// `pg_get_partkeydef` of a partitioned table (`RANGE (created_at)`).
    pub partition_by: Option<String>,
    pub comment: Option<String>,
}

impl Table {
    #[cfg(test)]
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|column| column.name == name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// `format_type(atttypid, atttypmod)`, modifiers included.
    pub data_type: String,
    pub not_null: bool,
    /// `pg_get_expr` of the default. Empty for a generated column, whose
    /// expression is in `generated` instead.
    pub default: Option<String>,
    /// Only when it differs from the type's default collation, as a quoted,
    /// ready-to-splice name (`"C"`, `pg_catalog."default"`) — the same holds
    /// for every `collation` field.
    pub collation: Option<String>,
    pub identity: Option<Identity>,
    /// The expression of a `GENERATED ALWAYS AS (…) STORED` column.
    pub generated: Option<String>,
    pub comment: Option<String>,
}

/// `pg_attribute.attidentity`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    Always,
    ByDefault,
}

impl Identity {
    /// From the catalog code: `a`, `d`, or empty for no identity.
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "a" => Some(Self::Always),
            "d" => Some(Self::ByDefault),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Constraint {
    pub kind: ConstraintKind,
    /// `pg_get_constraintdef`.
    pub definition: String,
    pub comment: Option<String>,
}

/// The `pg_constraint.contype` codes the model keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConstraintKind {
    PrimaryKey,
    Unique,
    Check,
    Exclusion,
    ForeignKey,
}

impl ConstraintKind {
    /// From the catalog code. Anything else — PG 18's `n` (NOT NULL, already
    /// a column property here), `t` (constraint trigger) — is not modelled.
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "p" => Some(Self::PrimaryKey),
            "u" => Some(Self::Unique),
            "c" => Some(Self::Check),
            "x" => Some(Self::Exclusion),
            "f" => Some(Self::ForeignKey),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    /// `pg_get_indexdef`.
    pub definition: String,
    pub comment: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    /// `pg_get_triggerdef`.
    pub definition: String,
    pub comment: Option<String>,
}

/// A view or a materialized view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    /// `pg_get_viewdef`.
    pub definition: String,
    /// Output columns in order: `CREATE OR REPLACE VIEW` is only possible
    /// when the new list extends the old one — same names, types and
    /// collations, new columns at the end (design §4).
    pub columns: Vec<Attribute>,
    pub comment: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sequence {
    pub data_type: String,
    pub start: i64,
    pub increment: i64,
    pub min: i64,
    pub max: i64,
    pub cache: i64,
    pub cycle: bool,
    /// The `(table, column)` it is `OWNED BY`. Identity sequences never
    /// reach the model; they belong to their column.
    pub owned_by: Option<(QualifiedName, String)>,
    pub comment: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserType {
    pub kind: TypeKind,
    pub comment: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeKind {
    /// Labels in `enumsortorder` order.
    Enum(Vec<String>),
    /// Attributes in order.
    Composite(Vec<Attribute>),
    Domain(Domain),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attribute {
    pub name: String,
    pub data_type: String,
    pub collation: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Domain {
    pub base_type: String,
    pub default: Option<String>,
    pub not_null: bool,
    pub collation: Option<String>,
    /// Constraint name → `pg_get_constraintdef`.
    pub constraints: BTreeMap<String, String>,
}

/// A routine's identity: overloads are separate objects (design §3).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoutineKey {
    pub name: QualifiedName,
    /// `pg_get_function_identity_arguments` (`customer_id integer, n text`).
    pub identity_args: String,
}

impl fmt::Display for RoutineKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", self.name, self.identity_args)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Routine {
    pub kind: RoutineKind,
    /// `pg_get_function_result`; `None` for a procedure. A change here rules
    /// out `CREATE OR REPLACE`.
    pub result: Option<String>,
    /// `pg_get_functiondef`: the whole `CREATE OR REPLACE` statement.
    pub definition: String,
    pub comment: Option<String>,
}

/// `pg_proc.prokind`, minus aggregates and window functions, which v1 does
/// not model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineKind {
    Function,
    Procedure,
}

impl RoutineKind {
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "f" => Some(Self::Function),
            "p" => Some(Self::Procedure),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn major_version_drops_the_minor_part() {
        let model = SchemaModel {
            server_version: 140_011,
            ..SchemaModel::default()
        };
        assert_eq!(model.major_version(), 14);
    }

    #[test]
    fn catalog_codes_map_to_modelled_kinds_only() {
        assert_eq!(Identity::from_code("a"), Some(Identity::Always));
        assert_eq!(Identity::from_code("d"), Some(Identity::ByDefault));
        assert_eq!(Identity::from_code(""), None);
        assert_eq!(
            ConstraintKind::from_code("f"),
            Some(ConstraintKind::ForeignKey)
        );
        assert_eq!(ConstraintKind::from_code("n"), None);
        assert_eq!(RoutineKind::from_code("p"), Some(RoutineKind::Procedure));
        assert_eq!(RoutineKind::from_code("a"), None);
    }

    #[test]
    fn names_display_unquoted_for_comments() {
        let key = RoutineKey {
            name: QualifiedName::new("app", "place_order"),
            identity_args: "customer_id integer".into(),
        };
        assert_eq!(key.to_string(), "app.place_order(customer_id integer)");
    }

    #[test]
    fn columns_are_found_by_name() {
        let table = Table {
            columns: vec![Column {
                name: "id".into(),
                data_type: "integer".into(),
                not_null: true,
                default: None,
                collation: None,
                identity: Some(Identity::Always),
                generated: None,
                comment: None,
            }],
            ..Table::default()
        };
        assert!(table.column("id").is_some());
        assert!(table.column("missing").is_none());
    }
}
