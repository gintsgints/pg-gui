//! Two [`SchemaModel`]s compared into the [`SchemaDiff`] that `script`
//! renders. Pure: no IO, no SQL text, no mode — Additive versus Full is a
//! rendering decision, so the diff reports every difference and `script`
//! decides which of them it may emit.
//!
//! Direction: the *target* is the database as it is, the *source* is what it
//! should become. `Added` exists only in the source, `Removed` only in the
//! target.
//!
//! A changed object's comment is reported apart from its definition, because
//! the two render differently: a comment-only change is a `COMMENT ON`, never
//! a replace or an alter.

use std::collections::BTreeMap;

use super::model::{
    Attribute, Column, Constraint, Extension, Index, QualifiedName, Routine, RoutineKey,
    RoutineKind, Schema, SchemaModel, Sequence, Table, Trigger, UserType, View,
};

/// How one object differs between the two sides.
#[derive(Clone, Debug, PartialEq)]
pub enum Delta<K, V> {
    Added {
        key: K,
        source: V,
    },
    Removed {
        key: K,
        target: V,
    },
    /// At least one of `definition` / `comment` is true.
    Changed {
        key: K,
        target: V,
        source: V,
        /// Anything other than the comment differs.
        definition: bool,
        comment: bool,
    },
}

impl<K, V> Delta<K, V> {
    pub fn key(&self) -> &K {
        match self {
            Self::Added { key, .. } | Self::Removed { key, .. } | Self::Changed { key, .. } => key,
        }
    }
}

/// How a table differs. Tables are never replaced, only altered (design §4),
/// so a changed table carries the differences of its parts.
#[derive(Clone, Debug, PartialEq)]
pub enum TableChange {
    Added {
        name: QualifiedName,
        source: Table,
    },
    Removed {
        name: QualifiedName,
        target: Table,
    },
    Altered {
        name: QualifiedName,
        alter: TableAlter,
    },
}

/// The differences inside a table that exists on both sides. Never empty:
/// a table with nothing to report is not in the diff at all.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableAlter {
    /// Added and changed columns in the source's attribute order, then the
    /// removed ones in the target's.
    pub columns: Vec<Delta<String, Column>>,
    pub constraints: Vec<Delta<String, Constraint>>,
    pub indexes: Vec<Delta<String, Index>>,
    pub triggers: Vec<Delta<String, Trigger>>,
    /// `(target, source)` when the partition key differs — never emitted,
    /// only reported (design §9).
    pub partition_by: Option<(Option<String>, Option<String>)>,
    /// `(target, source)` when the table's own comment differs.
    pub comment: Option<(Option<String>, Option<String>)>,
}

impl TableAlter {
    fn is_empty(&self) -> bool {
        self.columns.is_empty()
            && self.constraints.is_empty()
            && self.indexes.is_empty()
            && self.triggers.is_empty()
            && self.partition_by.is_none()
            && self.comment.is_none()
    }
}

/// Every difference between two models, each list in key order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SchemaDiff {
    pub schemas: Vec<Delta<String, Schema>>,
    pub extensions: Vec<Delta<String, Extension>>,
    pub tables: Vec<TableChange>,
    pub views: Vec<Delta<QualifiedName, View>>,
    pub matviews: Vec<Delta<QualifiedName, View>>,
    pub sequences: Vec<Delta<QualifiedName, Sequence>>,
    pub types: Vec<Delta<QualifiedName, UserType>>,
    pub routines: Vec<Delta<RoutineKey, Routine>>,
}

impl SchemaDiff {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.schemas.is_empty()
            && self.extensions.is_empty()
            && self.tables.is_empty()
            && self.views.is_empty()
            && self.matviews.is_empty()
            && self.sequences.is_empty()
            && self.types.is_empty()
            && self.routines.is_empty()
    }
}

/// The kinds of object a comparison can be limited to, in the dialog's
/// order. One per list of a [`SchemaDiff`], except that routines split into
/// functions and procedures; a table brings its columns, constraints,
/// indexes and triggers with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObjectKind {
    Schema,
    Extension,
    Type,
    Sequence,
    Table,
    View,
    MaterializedView,
    Function,
    Procedure,
}

impl ObjectKind {
    pub const ALL: [Self; 9] = [
        Self::Schema,
        Self::Extension,
        Self::Type,
        Self::Sequence,
        Self::Table,
        Self::View,
        Self::MaterializedView,
        Self::Function,
        Self::Procedure,
    ];

    /// Plural, as the dialog's checkbox and the script header name it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Schema => "Schemas",
            Self::Extension => "Extensions",
            Self::Type => "Types",
            Self::Sequence => "Sequences",
            Self::Table => "Tables",
            Self::View => "Views",
            Self::MaterializedView => "Materialized views",
            Self::Function => "Functions",
            Self::Procedure => "Procedures",
        }
    }

    fn of_routine(kind: RoutineKind) -> Self {
        match kind {
            RoutineKind::Function => Self::Function,
            RoutineKind::Procedure => Self::Procedure,
        }
    }
}

impl SchemaDiff {
    /// Only the differences of the given kinds. A routine whose kind differs
    /// between the two sides stays when either kind is kept.
    ///
    /// The models themselves are untouched, so the script still re-creates
    /// the views a kept change forces it to, even with views left out:
    /// without them the change could not be applied at all.
    pub fn only(mut self, kinds: &[ObjectKind]) -> Self {
        let keep = |kind| kinds.contains(&kind);
        if !keep(ObjectKind::Schema) {
            self.schemas.clear();
        }
        if !keep(ObjectKind::Extension) {
            self.extensions.clear();
        }
        if !keep(ObjectKind::Type) {
            self.types.clear();
        }
        if !keep(ObjectKind::Sequence) {
            self.sequences.clear();
        }
        if !keep(ObjectKind::Table) {
            self.tables.clear();
        }
        if !keep(ObjectKind::View) {
            self.views.clear();
        }
        if !keep(ObjectKind::MaterializedView) {
            self.matviews.clear();
        }
        self.routines.retain(|delta| {
            let kept = |routine: &Routine| keep(ObjectKind::of_routine(routine.kind));
            match delta {
                Delta::Added { source, .. } => kept(source),
                Delta::Removed { target, .. } => kept(target),
                Delta::Changed { target, source, .. } => kept(target) || kept(source),
            }
        });
        self
    }
}

/// What it takes to turn `target` into `source`.
pub fn diff(target: &SchemaModel, source: &SchemaModel) -> SchemaDiff {
    SchemaDiff {
        schemas: diff_map(&target.schemas, &source.schemas),
        extensions: diff_map(&target.extensions, &source.extensions),
        tables: diff_tables(&target.tables, &source.tables),
        views: diff_map(&target.views, &source.views),
        matviews: diff_map(&target.matviews, &source.matviews),
        sequences: diff_map(&target.sequences, &source.sequences),
        types: diff_map(&target.types, &source.types),
        routines: diff_map(&target.routines, &source.routines),
    }
}

/// Whether `CREATE OR REPLACE VIEW` can turn `target` into `source`: the
/// existing columns keep their names, types and collations, in order, and
/// any new ones come after them.
pub fn view_replaceable(target: &View, source: &View) -> bool {
    source.columns.starts_with(&target.columns)
}

/// Whether `CREATE OR REPLACE` can turn `target` into `source`: same kind and
/// same result type. The identity arguments already match, since they are
/// part of the key. Postgres also refuses to drop a parameter default this
/// way, which the model does not track; such a script fails at that
/// statement, naming the routine.
pub fn routine_replaceable(target: &Routine, source: &Routine) -> bool {
    target.kind == source.kind && target.result == source.result
}

/// Where `ALTER TYPE … ADD VALUE` places a new enum label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnumPosition {
    Before(String),
    After(String),
    /// The target enum has no labels at all.
    End,
}

/// The `ADD VALUE` statements, in order, that turn the `target` labels into
/// the `source` ones, or `None` when that is impossible in place: a label was
/// removed, or the labels both sides share are in a different order.
pub fn enum_additions(target: &[String], source: &[String]) -> Option<Vec<(String, EnumPosition)>> {
    let shared: Vec<&String> = source
        .iter()
        .filter(|label| target.contains(label))
        .collect();
    if shared.len() != target.len() || !shared.iter().copied().eq(target.iter()) {
        return None;
    }
    let mut additions = Vec::new();
    let mut previous: Option<&String> = None;
    for label in source {
        if !target.contains(label) {
            // A label added before it was itself emitted earlier, so placing
            // each one after its predecessor builds the run in order.
            let position = match (previous, target.first()) {
                (Some(prev), _) => EnumPosition::After(prev.clone()),
                (None, Some(first)) => EnumPosition::Before(first.clone()),
                (None, None) => EnumPosition::End,
            };
            additions.push((label.clone(), position));
        }
        previous = Some(label);
    }
    Some(additions)
}

/// Added and changed attributes of a composite type in the source's order,
/// then the removed ones in the target's.
pub fn attribute_changes(
    target: &[Attribute],
    source: &[Attribute],
) -> Vec<Delta<String, Attribute>> {
    diff_ordered(
        target,
        source,
        |attribute| &attribute.name,
        |_, _| (true, false),
    )
}

/// An object whose comment is reported apart from its definition.
trait Commented: Clone + PartialEq {
    fn comment(&self) -> Option<&String>;
    fn comment_mut(&mut self) -> &mut Option<String>;
}

macro_rules! commented {
    ($($ty:ty),*) => {$(
        impl Commented for $ty {
            fn comment(&self) -> Option<&String> {
                self.comment.as_ref()
            }
            fn comment_mut(&mut self) -> &mut Option<String> {
                &mut self.comment
            }
        }
    )*};
}

commented!(
    Schema, Extension, Column, Constraint, Index, Trigger, View, Sequence, UserType, Routine
);

/// `(definition differs, comment differs)` for two versions of one object.
fn split<V: Commented>(target: &V, source: &V) -> (bool, bool) {
    let comment = target.comment() != source.comment();
    let definition = if comment {
        let (mut target, mut source) = (target.clone(), source.clone());
        *target.comment_mut() = None;
        *source.comment_mut() = None;
        target != source
    } else {
        target != source
    };
    (definition, comment)
}

fn diff_map<K: Ord + Clone, V: Commented>(
    target: &BTreeMap<K, V>,
    source: &BTreeMap<K, V>,
) -> Vec<Delta<K, V>> {
    let mut deltas = Vec::new();
    for (key, source_value) in source {
        match target.get(key) {
            None => deltas.push(Delta::Added {
                key: key.clone(),
                source: source_value.clone(),
            }),
            Some(target_value) => {
                if let Some(delta) = changed(key, target_value, source_value, split) {
                    deltas.push(delta);
                }
            }
        }
    }
    for (key, target_value) in target {
        if !source.contains_key(key) {
            deltas.push(Delta::Removed {
                key: key.clone(),
                target: target_value.clone(),
            });
        }
    }
    // Key order, as the maps had it, rather than added-then-removed.
    deltas.sort_by(|a, b| a.key().cmp(b.key()));
    deltas
}

/// A `Changed` delta, or `None` when `compare` finds nothing different.
fn changed<K: Clone, V: Clone>(
    key: &K,
    target: &V,
    source: &V,
    compare: impl Fn(&V, &V) -> (bool, bool),
) -> Option<Delta<K, V>> {
    let (definition, comment) = compare(target, source);
    (definition || comment).then(|| Delta::Changed {
        key: key.clone(),
        target: target.clone(),
        source: source.clone(),
        definition,
        comment,
    })
}

/// Like [`diff_map`] over a list matched by name, keeping the lists' order
/// instead of sorting: a `CREATE`/`ADD` emits new members in that order.
fn diff_ordered<V: Clone + PartialEq>(
    target: &[V],
    source: &[V],
    name: impl Fn(&V) -> &String,
    compare: impl Fn(&V, &V) -> (bool, bool),
) -> Vec<Delta<String, V>> {
    let find = |list: &[V], wanted: &String| list.iter().find(|item| name(item) == wanted).cloned();
    let mut deltas = Vec::new();
    for source_value in source {
        let key = name(source_value);
        match find(target, key) {
            None => deltas.push(Delta::Added {
                key: key.clone(),
                source: source_value.clone(),
            }),
            Some(target_value) if target_value != *source_value => {
                deltas.extend(changed(key, &target_value, source_value, &compare));
            }
            Some(_) => {}
        }
    }
    for target_value in target {
        let key = name(target_value);
        if find(source, key).is_none() {
            deltas.push(Delta::Removed {
                key: key.clone(),
                target: target_value.clone(),
            });
        }
    }
    deltas
}

fn diff_tables(
    target: &BTreeMap<QualifiedName, Table>,
    source: &BTreeMap<QualifiedName, Table>,
) -> Vec<TableChange> {
    let mut changes = Vec::new();
    for (name, source_table) in source {
        match target.get(name) {
            None => changes.push(TableChange::Added {
                name: name.clone(),
                source: source_table.clone(),
            }),
            Some(target_table) => {
                let alter = alter_table(target_table, source_table);
                if !alter.is_empty() {
                    changes.push(TableChange::Altered {
                        name: name.clone(),
                        alter,
                    });
                }
            }
        }
    }
    for (name, target_table) in target {
        if !source.contains_key(name) {
            changes.push(TableChange::Removed {
                name: name.clone(),
                target: target_table.clone(),
            });
        }
    }
    changes.sort_by(|a, b| table_name(a).cmp(table_name(b)));
    changes
}

fn table_name(change: &TableChange) -> &QualifiedName {
    match change {
        TableChange::Added { name, .. }
        | TableChange::Removed { name, .. }
        | TableChange::Altered { name, .. } => name,
    }
}

fn alter_table(target: &Table, source: &Table) -> TableAlter {
    let differs = |a: &Option<String>, b: &Option<String>| (a != b).then(|| (a.clone(), b.clone()));
    TableAlter {
        columns: diff_ordered(
            &target.columns,
            &source.columns,
            |column| &column.name,
            split,
        ),
        constraints: diff_map(&target.constraints, &source.constraints),
        indexes: diff_map(&target.indexes, &source.indexes),
        triggers: diff_map(&target.triggers, &source.triggers),
        partition_by: differs(&target.partition_by, &source.partition_by),
        comment: differs(&target.comment, &source.comment),
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::{ConstraintKind, TypeKind};
    use super::*;

    fn column(name: &str, data_type: &str) -> Column {
        Column {
            name: name.into(),
            data_type: data_type.into(),
            not_null: false,
            default: None,
            collation: None,
            identity: None,
            generated: None,
            comment: None,
        }
    }

    fn attribute(name: &str, data_type: &str) -> Attribute {
        Attribute {
            name: name.into(),
            data_type: data_type.into(),
            collation: None,
        }
    }

    fn table(columns: Vec<Column>) -> Table {
        Table {
            columns,
            ..Table::default()
        }
    }

    fn labels(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    fn orders() -> QualifiedName {
        QualifiedName::new("app", "orders")
    }

    #[test]
    fn identical_models_have_no_diff() {
        let mut model = SchemaModel::default();
        model
            .tables
            .insert(orders(), table(vec![column("id", "integer")]));
        model.schemas.insert("app".into(), Schema::default());
        assert!(diff(&model, &model.clone()).is_empty());
    }

    #[test]
    fn objects_on_one_side_only_are_added_or_removed() {
        let mut target = SchemaModel::default();
        let mut source = SchemaModel::default();
        target.schemas.insert("old".into(), Schema::default());
        source.schemas.insert("new".into(), Schema::default());
        source.tables.insert(orders(), table(Vec::new()));

        let result = diff(&target, &source);
        assert_eq!(
            result.schemas,
            vec![
                Delta::Added {
                    key: "new".into(),
                    source: Schema::default(),
                },
                Delta::Removed {
                    key: "old".into(),
                    target: Schema::default(),
                },
            ]
        );
        assert!(
            matches!(&result.tables[..], [TableChange::Added { name, .. }] if *name == orders())
        );
    }

    #[test]
    fn only_keeps_the_chosen_kinds() {
        let routine = |kind| Routine {
            kind,
            result: None,
            definition: String::new(),
            comment: None,
        };
        let key = |name: &str| RoutineKey {
            name: QualifiedName::new("app", name),
            identity_args: String::new(),
        };
        let mut source = SchemaModel::default();
        source.schemas.insert("app".into(), Schema::default());
        source.tables.insert(orders(), table(Vec::new()));
        source
            .routines
            .insert(key("f"), routine(RoutineKind::Function));
        source
            .routines
            .insert(key("p"), routine(RoutineKind::Procedure));
        let full = diff(&SchemaModel::default(), &source);

        let tables = full.clone().only(&[ObjectKind::Table]);
        assert_eq!(tables.tables.len(), 1);
        assert_eq!(tables.schemas, Vec::new());
        assert_eq!(tables.routines, Vec::new());

        let procedures = full.clone().only(&[ObjectKind::Procedure]);
        assert_eq!(procedures.tables, Vec::new());
        assert!(matches!(&procedures.routines[..], [delta] if *delta.key() == key("p")));

        assert_eq!(full.clone().only(&ObjectKind::ALL), full);
    }

    #[test]
    fn a_comment_change_is_reported_apart_from_the_definition() {
        let view = View {
            definition: " SELECT 1;".into(),
            columns: vec![attribute("one", "integer")],
            comment: None,
        };
        let commented = View {
            comment: Some("totals".into()),
            ..view.clone()
        };
        let mut target = SchemaModel::default();
        let mut source = SchemaModel::default();
        target.views.insert(orders(), view);
        source.views.insert(orders(), commented);

        let result = diff(&target, &source);
        assert!(matches!(
            &result.views[..],
            [Delta::Changed {
                definition: false,
                comment: true,
                ..
            }]
        ));
    }

    #[test]
    fn table_columns_keep_source_order_then_removals() {
        let target = table(vec![column("id", "integer"), column("gone", "text")]);
        let source = table(vec![
            column("id", "bigint"),
            column("b", "text"),
            column("a", "text"),
        ]);

        let alter = alter_table(&target, &source);
        let keys: Vec<&str> = alter
            .columns
            .iter()
            .map(|delta| delta.key().as_str())
            .collect();
        assert_eq!(keys, ["id", "b", "a", "gone"]);
        assert!(matches!(
            alter.columns[0],
            Delta::Changed {
                definition: true,
                comment: false,
                ..
            }
        ));
        assert!(matches!(alter.columns[3], Delta::Removed { .. }));
    }

    #[test]
    fn a_table_with_only_a_new_constraint_is_altered() {
        let target = table(vec![column("id", "integer")]);
        let mut source = target.clone();
        source.constraints.insert(
            "orders_pkey".into(),
            Constraint {
                kind: ConstraintKind::PrimaryKey,
                definition: "PRIMARY KEY (id)".into(),
                comment: None,
            },
        );
        let mut target_model = SchemaModel::default();
        let mut source_model = SchemaModel::default();
        target_model.tables.insert(orders(), target);
        source_model.tables.insert(orders(), source);

        let result = diff(&target_model, &source_model);
        let [TableChange::Altered { alter, .. }] = &result.tables[..] else {
            panic!("expected one altered table, got {:?}", result.tables);
        };
        assert_eq!(alter.columns, Vec::new());
        assert!(
            matches!(&alter.constraints[..], [Delta::Added { key, .. }] if key == "orders_pkey")
        );
    }

    #[test]
    fn views_are_replaceable_only_when_columns_are_appended() {
        let view = |columns| View {
            definition: String::new(),
            columns,
            comment: None,
        };
        let base = view(vec![attribute("id", "integer")]);
        assert!(view_replaceable(
            &base,
            &view(vec![attribute("id", "integer"), attribute("n", "text")])
        ));
        assert!(!view_replaceable(
            &base,
            &view(vec![attribute("id", "bigint")])
        ));
        assert!(!view_replaceable(
            &base,
            &view(vec![attribute("n", "text"), attribute("id", "integer")])
        ));
    }

    #[test]
    fn routines_are_replaceable_only_with_the_same_kind_and_result() {
        let routine = |kind, result: Option<&str>| Routine {
            kind,
            result: result.map(Into::into),
            definition: String::new(),
            comment: None,
        };
        let int = routine(RoutineKind::Function, Some("integer"));
        assert!(routine_replaceable(&int, &int.clone()));
        assert!(!routine_replaceable(
            &int,
            &routine(RoutineKind::Function, Some("bigint"))
        ));
        assert!(!routine_replaceable(
            &int,
            &routine(RoutineKind::Procedure, None)
        ));
    }

    #[test]
    fn enum_labels_are_added_in_place() {
        let additions = enum_additions(
            &labels(&["pending", "paid"]),
            &labels(&["draft", "new", "pending", "shipped", "paid", "closed"]),
        );
        assert_eq!(
            additions,
            Some(vec![
                ("draft".into(), EnumPosition::Before("pending".into())),
                ("new".into(), EnumPosition::After("draft".into())),
                ("shipped".into(), EnumPosition::After("pending".into())),
                ("closed".into(), EnumPosition::After("paid".into())),
            ])
        );
        assert_eq!(
            enum_additions(&[], &labels(&["a"])),
            Some(vec![("a".into(), EnumPosition::End)])
        );
    }

    #[test]
    fn enum_removals_and_reorders_cannot_be_done_in_place() {
        assert_eq!(enum_additions(&labels(&["a", "b"]), &labels(&["a"])), None);
        assert_eq!(
            enum_additions(&labels(&["a", "b"]), &labels(&["b", "a"])),
            None
        );
    }

    #[test]
    fn composite_attributes_are_matched_by_name() {
        let changes = attribute_changes(
            &[attribute("x", "integer"), attribute("y", "integer")],
            &[attribute("x", "bigint"), attribute("z", "text")],
        );
        let keys: Vec<&str> = changes.iter().map(|delta| delta.key().as_str()).collect();
        assert_eq!(keys, ["x", "z", "y"]);
        assert!(matches!(changes[0], Delta::Changed { .. }));
        assert!(matches!(changes[1], Delta::Added { .. }));
        assert!(matches!(changes[2], Delta::Removed { .. }));
    }

    #[test]
    fn a_changed_type_is_a_definition_change() {
        let user_type = |values: &[&str]| UserType {
            kind: TypeKind::Enum(labels(values)),
            comment: None,
        };
        let name = QualifiedName::new("app", "status");
        let mut target = SchemaModel::default();
        let mut source = SchemaModel::default();
        target.types.insert(name.clone(), user_type(&["a"]));
        source.types.insert(name, user_type(&["a", "b"]));
        assert!(matches!(
            &diff(&target, &source).types[..],
            [Delta::Changed {
                definition: true,
                comment: false,
                ..
            }]
        ));
    }
}
