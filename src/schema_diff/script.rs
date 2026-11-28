//! A [`SchemaDiff`] rendered as the SQL script that applies it, in one
//! [`Mode`] (design §4–§6). Pure: the text is built from the diff and the two
//! models alone, and running it stays the user's own action.
//!
//! Statements are collected into [`Phase`]s and written out in phase order —
//! drops first, then creates and alters — so the order they are found in here
//! never matters. Inside the view and type phases a topological sort over the
//! models' dependency edges orders them: the source's edges for what is
//! created, the target's, reversed, for what is dropped. Function bodies are
//! not ordered at all; the script's `SET check_function_bodies = off` makes
//! that safe, as it does for `pg_dump`.
//!
//! What a mode may not emit is not silently dropped: it lands in the header,
//! as skipped (with the reason) or as extra in the target.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};

use crate::db::{quote_ident, quote_literal};

use super::diff::{self, Delta, EnumPosition, ObjectKind, SchemaDiff, TableAlter, TableChange};
use super::model::{
    Attribute, Column, Constraint, ConstraintKind, Domain, Extension, Identity, Index, ObjectKey,
    QualifiedName, Routine, RoutineKey, RoutineKind, Schema, SchemaModel, Sequence, Table, Trigger,
    TypeKind, UserType, View,
};

/// What the script may do to the target (design §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Never a `DROP` of any kind, never a column type change.
    Additive,
    /// Everything, drops included.
    Full,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Additive => "Additive (no DROP, no column type change)",
            Self::Full => "Full (drops included)",
        })
    }
}

/// What the script's header says about the comparison.
pub struct Header<'a> {
    pub source: &'a str,
    pub target: &'a str,
    pub generated_at: &'a str,
    /// The kinds the diff was limited to ([`SchemaDiff::only`]).
    pub kinds: &'a [ObjectKind],
}

/// A difference the script does not apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skip {
    pub object: String,
    pub reason: String,
    /// Full mode would have applied it; otherwise neither mode can.
    pub needs_full: bool,
}

pub struct Script {
    pub text: String,
    pub statements: usize,
    pub skipped: Vec<Skip>,
    /// Objects only the target has, left in place by Additive mode.
    pub extra: Vec<String>,
}

/// Render `diff` — what turns `target` into `source` — as a script.
///
/// Fails only on a dependency cycle between the views or types it has to
/// order, naming them.
pub fn render(
    diff: &SchemaDiff,
    target: &SchemaModel,
    source: &SchemaModel,
    header: &Header,
    mode: Mode,
) -> Result<Script, String> {
    let mut builder = Builder {
        mode,
        target,
        source,
        phases: BTreeMap::new(),
        skipped: Vec::new(),
        extra: Vec::new(),
        reshaped: BTreeSet::new(),
    };
    builder.schemas(&diff.schemas);
    builder.extensions(&diff.extensions);
    builder.types(&diff.types)?;
    builder.sequences(&diff.sequences);
    builder.tables(&diff.tables);
    builder.routines(&diff.routines);
    // Last: the views to re-create follow from what the others changed.
    builder.views(diff)?;
    Ok(builder.finish(header))
}

/// Where a statement runs, in script order (design §6). Schemas precede
/// extensions so an extension can be installed into a schema the script
/// creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    DropTrigger,
    DropView,
    DropRoutine,
    DropForeignKey,
    DropConstraint,
    DropIndex,
    DropColumn,
    DropTable,
    DropSequence,
    DropType,
    DropSchema,
    DropExtension,
    CreateSchema,
    CreateExtension,
    CreateType,
    CreateSequence,
    CreateTable,
    AlterColumn,
    Routine,
    View,
    Constraint,
    Index,
    ForeignKey,
    Trigger,
    SequenceOwner,
    Comment,
}

struct Item {
    note: String,
    sql: String,
    destructive: bool,
}

struct Builder<'a> {
    mode: Mode,
    target: &'a SchemaModel,
    source: &'a SchemaModel,
    phases: BTreeMap<Phase, Vec<Item>>,
    skipped: Vec<Skip>,
    extra: Vec<String>,
    /// Objects a Full-mode change reshapes — a dropped or retyped column's
    /// table, a dropped or re-created routine — so the views over them have
    /// to be dropped and re-created around it.
    reshaped: BTreeSet<ObjectKey>,
}

impl Builder<'_> {
    fn full(&self) -> bool {
        self.mode == Mode::Full
    }

    fn push(&mut self, phase: Phase, note: impl Into<String>, sql: impl Into<String>) {
        self.add(phase, note.into(), sql.into(), false);
    }

    fn push_destructive(&mut self, phase: Phase, note: impl Into<String>, sql: impl Into<String>) {
        self.add(phase, note.into(), sql.into(), true);
    }

    fn add(&mut self, phase: Phase, note: String, sql: String, destructive: bool) {
        self.phases.entry(phase).or_default().push(Item {
            note,
            sql,
            destructive,
        });
    }

    /// Whether a change only Full mode makes may go ahead. In Additive mode
    /// it is recorded as skipped instead.
    fn allowed(&mut self, object: &str, reason: &str) -> bool {
        if !self.full() {
            self.skip(object, reason, true);
        }
        self.full()
    }

    fn unsupported(&mut self, object: &str, reason: &str) {
        self.skip(object, reason, false);
    }

    fn skip(&mut self, object: &str, reason: &str, needs_full: bool) {
        self.skipped.push(Skip {
            object: object.to_owned(),
            reason: reason.to_owned(),
            needs_full,
        });
    }

    /// Drop an object only the target has — in Full mode. In Additive mode
    /// it is listed as extra instead. Returns whether it was dropped.
    fn remove(&mut self, phase: Phase, object: String, sql: String, destructive: bool) -> bool {
        if self.full() {
            self.add(phase, format!("{object}: dropped"), sql, destructive);
        } else {
            self.extra.push(object);
        }
        self.full()
    }

    /// `COMMENT ON {on} IS …`; `None` removes the comment.
    fn comment(&mut self, object: &str, on: &str, comment: Option<&String>) {
        let value = comment.map_or_else(|| "NULL".to_owned(), |text| quote_literal(text));
        self.push(
            Phase::Comment,
            format!("{object}: comment"),
            format!("COMMENT ON {on} IS {value}"),
        );
    }

    /// The comment of an object the script creates, if it has one.
    fn initial_comment(&mut self, object: &str, on: &str, comment: Option<&String>) {
        if comment.is_some() {
            self.comment(object, on, comment);
        }
    }

    fn schemas(&mut self, deltas: &[Delta<String, Schema>]) {
        for delta in deltas {
            let object = format!("schema {}", delta.key());
            let on = format!("SCHEMA {}", quote_ident(delta.key()));
            match delta {
                Delta::Added { source, .. } => {
                    self.push(
                        Phase::CreateSchema,
                        format!("{object}: created"),
                        format!("CREATE {on}"),
                    );
                    self.initial_comment(&object, &on, source.comment.as_ref());
                }
                Delta::Removed { .. } => {
                    self.remove(Phase::DropSchema, object, format!("DROP {on}"), false);
                }
                Delta::Changed {
                    source, comment, ..
                } => {
                    if *comment {
                        self.comment(&object, &on, source.comment.as_ref());
                    }
                }
            }
        }
    }

    fn extensions(&mut self, deltas: &[Delta<String, Extension>]) {
        for delta in deltas {
            let object = format!("extension {}", delta.key());
            let on = format!("EXTENSION {}", quote_ident(delta.key()));
            match delta {
                Delta::Added { source, .. } => {
                    self.push(
                        Phase::CreateExtension,
                        format!("{object}: created"),
                        format!(
                            "CREATE {on} WITH SCHEMA {} VERSION {}",
                            quote_ident(&source.schema),
                            quote_literal(&source.version),
                        ),
                    );
                    self.initial_comment(&object, &on, source.comment.as_ref());
                }
                Delta::Removed { .. } => {
                    self.remove(Phase::DropExtension, object, format!("DROP {on}"), true);
                }
                Delta::Changed {
                    target,
                    source,
                    comment,
                    ..
                } => {
                    if target.version != source.version {
                        self.push(
                            Phase::CreateExtension,
                            format!("{object}: {} → {}", target.version, source.version),
                            format!("ALTER {on} UPDATE TO {}", quote_literal(&source.version)),
                        );
                    }
                    if target.schema != source.schema {
                        self.push(
                            Phase::CreateExtension,
                            format!("{object}: moved to schema {}", source.schema),
                            format!("ALTER {on} SET SCHEMA {}", quote_ident(&source.schema)),
                        );
                    }
                    if *comment {
                        self.comment(&object, &on, source.comment.as_ref());
                    }
                }
            }
        }
    }

    fn types(&mut self, deltas: &[Delta<QualifiedName, UserType>]) -> Result<(), String> {
        let mut created = Vec::new();
        let mut dropped = Vec::new();
        for delta in deltas {
            let name = delta.key();
            match delta {
                Delta::Added { .. } => created.push(name.clone()),
                Delta::Removed { target, .. } => {
                    if self.full() {
                        dropped.push(name.clone());
                    } else {
                        self.extra.push(type_object(name, target));
                    }
                }
                Delta::Changed {
                    target,
                    source,
                    definition,
                    comment,
                    ..
                } => {
                    let recreated = *definition && self.alter_type(name, target, source).is_err();
                    if recreated {
                        dropped.push(name.clone());
                        created.push(name.clone());
                    } else if *comment {
                        self.comment(
                            &type_object(name, source),
                            &type_on(name, source),
                            source.comment.as_ref(),
                        );
                    }
                }
            }
        }

        let depends = |model: &SchemaModel, a: &QualifiedName, b: &QualifiedName| {
            depends_on(
                model,
                &ObjectKey::Type(a.clone()),
                &ObjectKey::Type(b.clone()),
            )
        };
        for name in topo_sort(dropped, |a, b| depends(self.target, a, b))?
            .into_iter()
            .rev()
        {
            let user_type = &self.target.types[&name];
            self.push_destructive(
                Phase::DropType,
                format!("{}: dropped", type_object(&name, user_type)),
                format!("DROP {}", type_on(&name, user_type)),
            );
        }
        for name in topo_sort(created, |a, b| depends(self.source, a, b))? {
            let user_type = &self.source.types[&name];
            let object = type_object(&name, user_type);
            self.push(
                Phase::CreateType,
                format!("{object}: created"),
                create_type(&name, user_type),
            );
            self.initial_comment(
                &object,
                &type_on(&name, user_type),
                user_type.comment.as_ref(),
            );
        }
        Ok(())
    }

    /// Alter a type in place. `Err(())` when it has to be dropped and
    /// re-created instead — and Full mode allows that; the caller does it.
    fn alter_type(
        &mut self,
        name: &QualifiedName,
        target: &UserType,
        source: &UserType,
    ) -> Result<(), ()> {
        let object = type_object(name, source);
        let reason = match (&target.kind, &source.kind) {
            (TypeKind::Enum(from), TypeKind::Enum(to)) => {
                self.alter_enum(name, &object, from, to);
                return Ok(());
            }
            (TypeKind::Composite(from), TypeKind::Composite(to)) => {
                self.alter_composite(name, &object, from, to);
                return Ok(());
            }
            (TypeKind::Domain(from), TypeKind::Domain(to))
                if from.base_type == to.base_type && from.collation == to.collation =>
            {
                self.alter_domain(name, &object, from, to);
                return Ok(());
            }
            (TypeKind::Domain(_), TypeKind::Domain(_)) => "base type or collation changed",
            _ => "kind of type changed",
        };
        let reason = format!(
            "{reason}; it must be dropped and re-created, which fails while columns use it"
        );
        if self.allowed(&object, &reason) {
            Err(())
        } else {
            Ok(())
        }
    }

    fn alter_enum(&mut self, name: &QualifiedName, object: &str, from: &[String], to: &[String]) {
        let Some(additions) = diff::enum_additions(from, to) else {
            self.unsupported(
                object,
                "enum labels removed or reordered, which Postgres cannot do in place",
            );
            return;
        };
        for (label, position) in additions {
            let place = match position {
                EnumPosition::Before(other) => format!(" BEFORE {}", quote_literal(&other)),
                EnumPosition::After(other) => format!(" AFTER {}", quote_literal(&other)),
                EnumPosition::End => String::new(),
            };
            self.push(
                Phase::CreateType,
                format!("{object}: label {label} added"),
                format!(
                    "ALTER TYPE {} ADD VALUE {}{place}",
                    qualified(name),
                    quote_literal(&label),
                ),
            );
        }
    }

    fn alter_composite(
        &mut self,
        name: &QualifiedName,
        object: &str,
        from: &[Attribute],
        to: &[Attribute],
    ) {
        let alter = format!("ALTER TYPE {}", qualified(name));
        for delta in diff::attribute_changes(from, to) {
            let attribute = format!("{object}: attribute {}", delta.key());
            match delta {
                Delta::Added { source, .. } => self.push(
                    Phase::CreateType,
                    format!("{attribute} added"),
                    format!("{alter} ADD ATTRIBUTE {}", attribute_definition(&source)),
                ),
                Delta::Removed { key, .. } => {
                    if self.allowed(&attribute, "attribute removed") {
                        self.push_destructive(
                            Phase::CreateType,
                            format!("{attribute} dropped"),
                            format!("{alter} DROP ATTRIBUTE {}", quote_ident(&key)),
                        );
                    }
                }
                Delta::Changed { key, source, .. } => {
                    if self.allowed(&attribute, "attribute type changed") {
                        self.push_destructive(
                            Phase::CreateType,
                            format!("{attribute} retyped"),
                            format!(
                                "{alter} ALTER ATTRIBUTE {} TYPE {}{}",
                                quote_ident(&key),
                                source.data_type,
                                collate(source.collation.as_ref()),
                            ),
                        );
                    }
                }
            }
        }
    }

    fn alter_domain(&mut self, name: &QualifiedName, object: &str, from: &Domain, to: &Domain) {
        let alter = format!("ALTER DOMAIN {}", qualified(name));
        match (&from.default, &to.default) {
            (_, Some(default)) if from.default != to.default => self.push(
                Phase::CreateType,
                format!("{object}: default set"),
                format!("{alter} SET DEFAULT {default}"),
            ),
            (Some(_), None) if self.allowed(object, "default removed") => self.push(
                Phase::CreateType,
                format!("{object}: default dropped"),
                format!("{alter} DROP DEFAULT"),
            ),
            _ => {}
        }
        if to.not_null && !from.not_null {
            self.push(
                Phase::CreateType,
                format!("{object}: NOT NULL set"),
                format!("{alter} SET NOT NULL"),
            );
        } else if from.not_null && !to.not_null && self.allowed(object, "NOT NULL removed") {
            self.push(
                Phase::CreateType,
                format!("{object}: NOT NULL dropped"),
                format!("{alter} DROP NOT NULL"),
            );
        }
        for (constraint, definition) in &to.constraints {
            let label = format!("{object}: constraint {constraint}");
            match from.constraints.get(constraint) {
                None => self.add_checked(
                    Phase::CreateType,
                    &label,
                    &alter,
                    constraint,
                    definition,
                    true,
                ),
                Some(old) if old != definition => {
                    if self.allowed(
                        &label,
                        "definition changed; it must be dropped and re-added",
                    ) {
                        self.push(
                            Phase::CreateType,
                            format!("{label}: dropped"),
                            format!("{alter} DROP CONSTRAINT {}", quote_ident(constraint)),
                        );
                        self.add_checked(
                            Phase::CreateType,
                            &label,
                            &alter,
                            constraint,
                            definition,
                            true,
                        );
                    }
                }
                Some(_) => {}
            }
        }
        for constraint in from.constraints.keys() {
            let label = format!("{object}: constraint {constraint}");
            if !to.constraints.contains_key(constraint)
                && self.allowed(&label, "constraint removed")
            {
                self.push(
                    Phase::CreateType,
                    format!("{label}: dropped"),
                    format!("{alter} DROP CONSTRAINT {}", quote_ident(constraint)),
                );
            }
        }
    }

    /// `{alter} ADD CONSTRAINT`. On an object that may already hold rows
    /// (`deferred`), a constraint that checks them goes in `NOT VALID` and is
    /// validated by a statement of its own, so a failure names it and the
    /// lock is short (design §5). One the source itself holds `NOT VALID`
    /// stays that way.
    fn add_checked(
        &mut self,
        phase: Phase,
        object: &str,
        alter: &str,
        constraint: &str,
        definition: &str,
        deferred: bool,
    ) {
        let add = format!(
            "{alter} ADD CONSTRAINT {} {definition}",
            quote_ident(constraint)
        );
        if deferred && !definition.ends_with("NOT VALID") {
            self.push(
                phase,
                format!("{object}: added NOT VALID"),
                format!("{add} NOT VALID"),
            );
            self.push(
                phase,
                format!("{object}: validated"),
                format!("{alter} VALIDATE CONSTRAINT {}", quote_ident(constraint)),
            );
        } else {
            self.push(phase, format!("{object}: added"), add);
        }
    }

    fn sequences(&mut self, deltas: &[Delta<QualifiedName, Sequence>]) {
        for delta in deltas {
            let name = delta.key();
            let object = format!("sequence {name}");
            let on = format!("SEQUENCE {}", qualified(name));
            match delta {
                Delta::Added { source, .. } => {
                    self.push(
                        Phase::CreateSequence,
                        format!("{object}: created"),
                        format!("CREATE {on}{}", sequence_options(None, source)),
                    );
                    if let Some(owner) = &source.owned_by {
                        self.push(
                            Phase::SequenceOwner,
                            format!("{object}: owned"),
                            owned_by(&on, owner),
                        );
                    }
                    self.initial_comment(&object, &on, source.comment.as_ref());
                }
                Delta::Removed { target, .. } => {
                    // An owned sequence went with its column if the script
                    // dropped that first.
                    let exists = if target.owned_by.is_some() {
                        " IF EXISTS"
                    } else {
                        ""
                    };
                    self.remove(
                        Phase::DropSequence,
                        object,
                        format!("DROP SEQUENCE{exists} {}", qualified(name)),
                        true,
                    );
                }
                Delta::Changed {
                    target,
                    source,
                    definition,
                    comment,
                    ..
                } => {
                    if *definition {
                        self.alter_sequence(&object, &on, target, source);
                    }
                    if *comment {
                        self.comment(&object, &on, source.comment.as_ref());
                    }
                }
            }
        }
    }

    fn alter_sequence(&mut self, object: &str, on: &str, target: &Sequence, source: &Sequence) {
        let options = sequence_options(Some(target), source);
        if !options.is_empty() {
            self.push(
                Phase::CreateSequence,
                format!("{object}: options changed"),
                format!("ALTER {on}{options}"),
            );
        }
        if target.owned_by != source.owned_by {
            match &source.owned_by {
                Some(owner) => {
                    self.push(
                        Phase::SequenceOwner,
                        format!("{object}: owned"),
                        owned_by(on, owner),
                    );
                }
                None => {
                    if self.allowed(object, "OWNED BY link removed") {
                        self.push(
                            Phase::SequenceOwner,
                            format!("{object}: no longer owned"),
                            format!("ALTER {on} OWNED BY NONE"),
                        );
                    }
                }
            }
        }
    }

    fn tables(&mut self, changes: &[TableChange]) {
        for change in changes {
            match change {
                TableChange::Added { name, source } => self.create_table(name, source),
                TableChange::Removed { name, .. } => {
                    self.remove(
                        Phase::DropTable,
                        format!("table {name}"),
                        format!("DROP TABLE {}", qualified(name)),
                        true,
                    );
                }
                TableChange::Altered { name, alter } => self.alter_table(name, alter),
            }
        }
    }

    fn create_table(&mut self, name: &QualifiedName, table: &Table) {
        let object = format!("table {name}");
        let columns: Vec<String> = table
            .columns
            .iter()
            .map(|column| format!("    {}", column_definition(column)))
            .collect();
        let mut sql = format!(
            "CREATE TABLE {} (\n{}\n)",
            qualified(name),
            columns.join(",\n")
        );
        if let Some(key) = &table.partition_by {
            let _ = write!(sql, " PARTITION BY {key}");
        }
        self.push(Phase::CreateTable, format!("{object}: created"), sql);
        self.initial_comment(
            &object,
            &format!("TABLE {}", qualified(name)),
            table.comment.as_ref(),
        );
        for column in &table.columns {
            self.initial_comment(
                &format!("{object}: column {}", column.name),
                &column_on(name, &column.name),
                column.comment.as_ref(),
            );
        }
        // A new table is empty: nothing to validate.
        for (constraint, definition) in &table.constraints {
            self.add_constraint(name, constraint, definition, false);
        }
        for (index, definition) in &table.indexes {
            self.create_index(name, index, definition);
        }
        for (trigger, definition) in &table.triggers {
            self.create_trigger(name, trigger, definition);
        }
    }

    fn alter_table(&mut self, name: &QualifiedName, alter: &TableAlter) {
        let object = format!("table {name}");
        if let Some((from, to)) = &alter.partition_by {
            let show = |key: &Option<String>| key.clone().unwrap_or_else(|| "none".into());
            self.unsupported(
                &object,
                &format!("partition key changed ({} → {})", show(from), show(to)),
            );
        }
        for delta in &alter.columns {
            self.column(name, delta);
        }
        for delta in &alter.constraints {
            self.constraint(name, delta);
        }
        for delta in &alter.indexes {
            self.index(name, delta);
        }
        for delta in &alter.triggers {
            self.trigger(name, delta);
        }
        if let Some((_, comment)) = &alter.comment {
            self.comment(
                &object,
                &format!("TABLE {}", qualified(name)),
                comment.as_ref(),
            );
        }
    }

    fn column(&mut self, table: &QualifiedName, delta: &Delta<String, Column>) {
        let object = format!("table {table}: column {}", delta.key());
        let on = column_on(table, delta.key());
        match delta {
            Delta::Added { source, .. } => {
                self.push(
                    Phase::AlterColumn,
                    format!("{object} added"),
                    format!(
                        "ALTER TABLE {} ADD COLUMN {}",
                        qualified(table),
                        column_definition(source)
                    ),
                );
                self.initial_comment(&object, &on, source.comment.as_ref());
            }
            Delta::Removed { key, .. } => {
                let sql = format!(
                    "ALTER TABLE {} DROP COLUMN {}",
                    qualified(table),
                    quote_ident(key)
                );
                if self.remove(Phase::DropColumn, object, sql, true) {
                    self.reshaped.insert(ObjectKey::Relation(table.clone()));
                }
            }
            Delta::Changed {
                target,
                source,
                definition,
                comment,
                ..
            } => {
                let recreated = *definition && self.alter_column(table, &object, target, source);
                if recreated {
                    self.initial_comment(&object, &on, source.comment.as_ref());
                } else if *comment {
                    self.comment(&object, &on, source.comment.as_ref());
                }
            }
        }
    }

    /// Alter a column in place, field by field. Returns whether it was
    /// dropped and re-added instead, which only a changed generation
    /// expression needs.
    fn alter_column(
        &mut self,
        table: &QualifiedName,
        object: &str,
        target: &Column,
        source: &Column,
    ) -> bool {
        let column = quote_ident(&source.name);
        let alter = format!("ALTER TABLE {} ALTER COLUMN {column}", qualified(table));
        if target.generated != source.generated {
            if self.allowed(
                object,
                "generation expression changed; the column must be dropped and re-added",
            ) {
                self.push_destructive(
                    Phase::DropColumn,
                    format!("{object} dropped, to be re-added"),
                    format!("ALTER TABLE {} DROP COLUMN {column}", qualified(table)),
                );
                self.push(
                    Phase::AlterColumn,
                    format!("{object} re-added"),
                    format!(
                        "ALTER TABLE {} ADD COLUMN {}",
                        qualified(table),
                        column_definition(source)
                    ),
                );
                self.reshaped.insert(ObjectKey::Relation(table.clone()));
                return true;
            }
            return false;
        }
        if (target.data_type != source.data_type || target.collation != source.collation)
            && self.allowed(
                object,
                &format!("type change ({} → {})", target.data_type, source.data_type),
            )
        {
            self.push_destructive(
                Phase::AlterColumn,
                format!(
                    "{object} retyped {} → {}",
                    target.data_type, source.data_type
                ),
                format!(
                    "{alter} TYPE {ty}{} USING {column}::{ty}",
                    collate(source.collation.as_ref()),
                    ty = source.data_type,
                ),
            );
            self.reshaped.insert(ObjectKey::Relation(table.clone()));
        }
        self.alter_column_properties(object, &alter, target, source);
        false
    }

    /// The default, NOT NULL and identity of a column that stays.
    fn alter_column_properties(
        &mut self,
        object: &str,
        alter: &str,
        target: &Column,
        source: &Column,
    ) {
        // An identity and a default exclude each other, so the identity goes
        // first and comes back last.
        if target.identity.is_some()
            && source.identity.is_none()
            && self.allowed(object, "identity removed")
        {
            self.push(
                Phase::AlterColumn,
                format!("{object}: identity dropped"),
                format!("{alter} DROP IDENTITY"),
            );
        }
        if target.default != source.default {
            match &source.default {
                Some(default) => self.push(
                    Phase::AlterColumn,
                    format!("{object}: default set"),
                    format!("{alter} SET DEFAULT {default}"),
                ),
                None => {
                    if self.allowed(object, "default removed") {
                        self.push(
                            Phase::AlterColumn,
                            format!("{object}: default dropped"),
                            format!("{alter} DROP DEFAULT"),
                        );
                    }
                }
            }
        }
        if source.not_null && !target.not_null {
            self.push(
                Phase::AlterColumn,
                format!("{object}: NOT NULL set"),
                format!("{alter} SET NOT NULL"),
            );
        } else if target.not_null && !source.not_null && self.allowed(object, "NOT NULL removed") {
            self.push(
                Phase::AlterColumn,
                format!("{object}: NOT NULL dropped"),
                format!("{alter} DROP NOT NULL"),
            );
        }
        match (target.identity, source.identity) {
            (None, Some(identity)) => self.push(
                Phase::AlterColumn,
                format!("{object}: identity added"),
                format!("{alter} ADD {} AS IDENTITY", identity_clause(identity)),
            ),
            (Some(from), Some(to)) if from != to => self.push(
                Phase::AlterColumn,
                format!("{object}: identity changed"),
                format!("{alter} SET {}", identity_clause(to)),
            ),
            _ => {}
        }
    }

    fn constraint(&mut self, table: &QualifiedName, delta: &Delta<String, Constraint>) {
        let object = format!("table {table}: constraint {}", delta.key());
        match delta {
            Delta::Added { key, source } => self.add_constraint(table, key, source, true),
            Delta::Removed { key, target } => {
                let (phase, sql) = drop_constraint(table, key, target);
                self.remove(phase, object, sql, false);
            }
            Delta::Changed {
                key,
                target,
                source,
                definition,
                comment,
            } => {
                let recreated = *definition
                    && self.allowed(
                        &object,
                        "definition changed; it must be dropped and re-added",
                    );
                if recreated {
                    let (phase, sql) = drop_constraint(table, key, target);
                    self.push(phase, format!("{object}: dropped, to be re-added"), sql);
                    self.add_constraint(table, key, source, true);
                } else if *comment {
                    self.comment(&object, &constraint_on(table, key), source.comment.as_ref());
                }
            }
        }
    }

    fn add_constraint(
        &mut self,
        table: &QualifiedName,
        name: &str,
        constraint: &Constraint,
        existing: bool,
    ) {
        let object = format!("table {table}: constraint {name}");
        let phase = if constraint.kind == ConstraintKind::ForeignKey {
            Phase::ForeignKey
        } else {
            Phase::Constraint
        };
        let checks_rows = matches!(
            constraint.kind,
            ConstraintKind::Check | ConstraintKind::ForeignKey
        );
        self.add_checked(
            phase,
            &object,
            &format!("ALTER TABLE {}", qualified(table)),
            name,
            &constraint.definition,
            existing && checks_rows,
        );
        self.initial_comment(
            &object,
            &constraint_on(table, name),
            constraint.comment.as_ref(),
        );
    }

    fn index(&mut self, table: &QualifiedName, delta: &Delta<String, Index>) {
        let object = format!("table {table}: index {}", delta.key());
        let on = format!(
            "INDEX {}",
            qualified(&QualifiedName::new(&table.schema, delta.key()))
        );
        match delta {
            Delta::Added { key, source } => self.create_index(table, key, source),
            Delta::Removed { .. } => {
                self.remove(Phase::DropIndex, object, format!("DROP {on}"), false);
            }
            Delta::Changed {
                key,
                source,
                definition,
                comment,
                ..
            } => {
                let recreated = *definition
                    && self.allowed(
                        &object,
                        "definition changed; it must be dropped and re-created",
                    );
                if recreated {
                    self.push(
                        Phase::DropIndex,
                        format!("{object}: dropped, to be re-created"),
                        format!("DROP {on}"),
                    );
                    self.create_index(table, key, source);
                } else if *comment {
                    self.comment(&object, &on, source.comment.as_ref());
                }
            }
        }
    }

    fn create_index(&mut self, table: &QualifiedName, name: &str, index: &Index) {
        let object = format!("table {table}: index {name}");
        self.push(
            Phase::Index,
            format!("{object}: created"),
            index.definition.clone(),
        );
        self.initial_comment(
            &object,
            &format!(
                "INDEX {}",
                qualified(&QualifiedName::new(&table.schema, name))
            ),
            index.comment.as_ref(),
        );
    }

    fn trigger(&mut self, table: &QualifiedName, delta: &Delta<String, Trigger>) {
        let object = format!("table {table}: trigger {}", delta.key());
        let on = trigger_on(table, delta.key());
        match delta {
            Delta::Added { key, source } => self.create_trigger(table, key, source),
            Delta::Removed { .. } => {
                self.remove(Phase::DropTrigger, object, format!("DROP {on}"), false);
            }
            Delta::Changed {
                key,
                source,
                definition,
                comment,
                ..
            } => {
                let mut recreated = false;
                if *definition {
                    if let Some(sql) = or_replace_trigger(&source.definition) {
                        self.push(Phase::Trigger, format!("{object}: replaced"), sql);
                    } else if self.allowed(
                        &object,
                        "constraint trigger changed; it must be dropped and re-created",
                    ) {
                        self.push(
                            Phase::DropTrigger,
                            format!("{object}: dropped, to be re-created"),
                            format!("DROP {on}"),
                        );
                        self.create_trigger(table, key, source);
                        recreated = true;
                    }
                }
                if *comment && !recreated {
                    self.comment(&object, &on, source.comment.as_ref());
                }
            }
        }
    }

    fn create_trigger(&mut self, table: &QualifiedName, name: &str, trigger: &Trigger) {
        let object = format!("table {table}: trigger {name}");
        self.push(
            Phase::Trigger,
            format!("{object}: created"),
            trigger.definition.clone(),
        );
        self.initial_comment(&object, &trigger_on(table, name), trigger.comment.as_ref());
    }

    fn routines(&mut self, deltas: &[Delta<RoutineKey, Routine>]) {
        for delta in deltas {
            let key = delta.key();
            match delta {
                Delta::Added { source, .. } => self.create_routine(key, source, "created"),
                Delta::Removed { target, .. } => {
                    let object = routine_object(key, target.kind);
                    if self.full() {
                        self.push(
                            Phase::DropRoutine,
                            format!("{object}: dropped"),
                            format!("DROP {}", routine_on(key, target.kind)),
                        );
                        self.reshaped.insert(ObjectKey::Routine(key.clone()));
                    } else if self
                        .source
                        .routines
                        .keys()
                        .any(|other| other.name == key.name)
                    {
                        self.skip(
                            &object,
                            "signature changed; the new overload is created and this one left in place",
                            true,
                        );
                    } else {
                        self.extra.push(object);
                    }
                }
                Delta::Changed {
                    target,
                    source,
                    definition,
                    comment,
                    ..
                } => {
                    let object = routine_object(key, source.kind);
                    let mut recreated = false;
                    if *definition {
                        if diff::routine_replaceable(target, source) {
                            self.push(
                                Phase::Routine,
                                format!("{object}: replaced"),
                                source.definition.trim_end(),
                            );
                        } else if self.allowed(
                            &object,
                            "kind or result type changed; it must be dropped and re-created",
                        ) {
                            self.push(
                                Phase::DropRoutine,
                                format!("{object}: dropped, to be re-created"),
                                format!("DROP {}", routine_on(key, target.kind)),
                            );
                            self.create_routine(key, source, "re-created");
                            self.reshaped.insert(ObjectKey::Routine(key.clone()));
                            recreated = true;
                        }
                    }
                    if *comment && !recreated {
                        self.comment(
                            &object,
                            &routine_on(key, source.kind),
                            source.comment.as_ref(),
                        );
                    }
                }
            }
        }
    }

    fn create_routine(&mut self, key: &RoutineKey, routine: &Routine, how: &str) {
        let object = routine_object(key, routine.kind);
        self.push(
            Phase::Routine,
            format!("{object}: {how}"),
            routine.definition.trim_end(),
        );
        self.initial_comment(
            &object,
            &routine_on(key, routine.kind),
            routine.comment.as_ref(),
        );
    }

    fn views(&mut self, diff: &SchemaDiff) -> Result<(), String> {
        let mut created = Vec::new();
        let mut dropped = Vec::new();
        let mut replaced = Vec::new();
        let mut commented = Vec::new();
        let mut seeds = self.reshaped.clone();
        for (materialized, deltas) in [(false, &diff.views), (true, &diff.matviews)] {
            for delta in deltas {
                let name = delta.key();
                match delta {
                    Delta::Added { .. } => created.push(name.clone()),
                    Delta::Removed { .. } => {
                        if self.full() {
                            dropped.push(name.clone());
                        } else {
                            self.extra.push(view_object(name, materialized));
                        }
                    }
                    Delta::Changed {
                        target,
                        source,
                        definition,
                        comment,
                        ..
                    } => {
                        if *definition {
                            if !materialized && diff::view_replaceable(target, source) {
                                replaced.push(name.clone());
                            } else {
                                let reason = if materialized {
                                    "definition changed; it must be dropped and re-created"
                                } else {
                                    "columns changed, not only appended; it must be dropped and re-created"
                                };
                                if self.allowed(&view_object(name, materialized), reason) {
                                    seeds.insert(ObjectKey::Relation(name.clone()));
                                }
                            }
                        }
                        if *comment {
                            commented.push(name.clone());
                        }
                    }
                }
            }
        }

        if self.full() {
            for name in self.rebuilt_views(&seeds) {
                if !dropped.contains(&name) {
                    dropped.push(name.clone());
                }
                replaced.retain(|other| *other != name);
                if find_view(self.source, &name).is_some() && !created.contains(&name) {
                    created.push(name);
                }
            }
        }

        self.write_views(dropped, &created, &replaced, commented)
    }

    /// The view statements, in dependency order: drops reversed over the
    /// target's edges, creates and replaces over the source's.
    fn write_views(
        &mut self,
        dropped: Vec<QualifiedName>,
        created: &[QualifiedName],
        replaced: &[QualifiedName],
        commented: Vec<QualifiedName>,
    ) -> Result<(), String> {
        let depends = |model: &SchemaModel, a: &QualifiedName, b: &QualifiedName| {
            depends_on(
                model,
                &ObjectKey::Relation(a.clone()),
                &ObjectKey::Relation(b.clone()),
            )
        };
        for name in topo_sort(dropped, |a, b| depends(self.target, a, b))?
            .into_iter()
            .rev()
        {
            let materialized = self.target.matviews.contains_key(&name);
            self.push(
                Phase::DropView,
                format!("{}: dropped", view_object(&name, materialized)),
                format!("DROP {}", view_on(&name, materialized)),
            );
        }
        let mut written = created.to_vec();
        written.extend(replaced.iter().cloned());
        for name in topo_sort(written, |a, b| depends(self.source, a, b))? {
            let Some((view, materialized)) = find_view(self.source, &name) else {
                continue;
            };
            let object = view_object(&name, materialized);
            let on = view_on(&name, materialized);
            let query = view.definition.trim().trim_end_matches(';');
            if replaced.contains(&name) {
                self.push(
                    Phase::View,
                    format!("{object}: replaced"),
                    format!("CREATE OR REPLACE {on} AS\n{query}"),
                );
            } else if materialized {
                self.push(
                    Phase::View,
                    format!("{object}: created empty; run REFRESH MATERIALIZED VIEW to fill it, and re-create its indexes, which are not compared"),
                    format!("CREATE {on} AS\n{query}\nWITH NO DATA"),
                );
            } else {
                self.push(
                    Phase::View,
                    format!("{object}: created"),
                    format!("CREATE {on} AS\n{query}"),
                );
            }
            if created.contains(&name) {
                self.initial_comment(&object, &on, view.comment.as_ref());
            }
        }
        for name in commented {
            if !created.contains(&name)
                && let Some((view, materialized)) = find_view(self.source, &name)
            {
                self.comment(
                    &view_object(&name, materialized),
                    &view_on(&name, materialized),
                    view.comment.as_ref(),
                );
            }
        }
        Ok(())
    }

    /// The target's views and materialized views that have to be dropped and
    /// re-created: the seeds that are views themselves, and every view that
    /// depends on a seed, directly or through another such view.
    fn rebuilt_views(&self, seeds: &BTreeSet<ObjectKey>) -> Vec<QualifiedName> {
        let is_view = |key: &ObjectKey| match key {
            ObjectKey::Relation(name) => find_view(self.target, name).is_some(),
            _ => false,
        };
        let mut found: Vec<ObjectKey> = seeds.iter().filter(|key| is_view(key)).cloned().collect();
        let mut queue: Vec<ObjectKey> = seeds.iter().cloned().collect();
        while let Some(on) = queue.pop() {
            for (dependent, depends) in &self.target.dependencies {
                if depends.contains(&on) && is_view(dependent) && !found.contains(dependent) {
                    found.push(dependent.clone());
                    queue.push(dependent.clone());
                }
            }
        }
        found
            .into_iter()
            .filter_map(|key| match key {
                ObjectKey::Relation(name) => Some(name),
                _ => None,
            })
            .collect()
    }

    fn finish(self, header: &Header) -> Script {
        let statements = self.phases.values().map(Vec::len).sum();
        let mut text = String::new();
        let _ = writeln!(text, "-- Schema comparison");
        let _ = writeln!(text, "--   source:    {}", header.source);
        let _ = writeln!(text, "--   target:    {}", header.target);
        let _ = writeln!(text, "--   generated: {}", header.generated_at);
        let _ = writeln!(text, "--   mode:      {}", self.mode);
        let _ = writeln!(text, "--   objects:   {}", objects(header.kinds));
        let _ = writeln!(
            text,
            "--\n-- Running this script makes the target's schemas match the source's."
        );
        let (source_major, target_major) =
            (self.source.major_version(), self.target.major_version());
        if source_major != target_major {
            let _ = writeln!(
                text,
                "-- WARNING: the source runs PostgreSQL {source_major}, the target {target_major}; \
                 view definitions may differ in spelling alone."
            );
        }
        if self.source.ignored_partitions + self.target.ignored_partitions > 0 {
            let _ = writeln!(
                text,
                "-- Partitions are not compared: {} in the source and {} in the target were ignored.",
                self.source.ignored_partitions, self.target.ignored_partitions,
            );
        }
        let inheriting: BTreeSet<String> = self
            .source
            .inheritance_children
            .iter()
            .chain(&self.target.inheritance_children)
            .map(ToString::to_string)
            .collect();
        if !inheriting.is_empty() {
            let names: Vec<String> = inheriting.into_iter().collect();
            let _ = writeln!(
                text,
                "-- Inheritance is not compared; these are treated as plain tables: {}.",
                names.join(", "),
            );
        }
        let (needs_full, unsupported): (Vec<&Skip>, Vec<&Skip>) =
            self.skipped.iter().partition(|skip| skip.needs_full);
        let lines = |skips: &[&Skip]| {
            skips
                .iter()
                .map(|skip| format!("{}: {}", skip.object, skip.reason))
                .collect()
        };
        section(&mut text, "Skipped — needs Full mode", lines(&needs_full));
        section(&mut text, "Skipped — not supported", lines(&unsupported));
        section(
            &mut text,
            "Extra in target, left in place",
            self.extra.clone(),
        );

        if statements == 0 {
            text.push_str("\n-- No changes to apply.\n");
        } else {
            text.push_str("\nSET check_function_bodies = off;\n");
            for item in self.phases.values().flatten() {
                let marker = if item.destructive {
                    "DESTRUCTIVE — "
                } else {
                    ""
                };
                let _ = write!(text, "\n-- {marker}{}\n{};\n", item.note, item.sql);
            }
        }
        Script {
            text,
            statements,
            skipped: self.skipped,
            extra: self.extra,
        }
    }
}

/// The header's `objects:` value: `all`, or the kinds compared.
fn objects(kinds: &[ObjectKind]) -> String {
    if ObjectKind::ALL.iter().all(|kind| kinds.contains(kind)) {
        return "all".to_owned();
    }
    let labels: Vec<String> = ObjectKind::ALL
        .iter()
        .filter(|kind| kinds.contains(kind))
        .map(|kind| kind.label().to_lowercase())
        .collect();
    format!("{} only", labels.join(", "))
}

fn section(text: &mut String, title: &str, lines: Vec<String>) {
    if lines.is_empty() {
        return;
    }
    let _ = writeln!(text, "--\n-- {title}:");
    for line in lines {
        let _ = writeln!(text, "--   {line}");
    }
}

/// Order `nodes` so each comes after every other node it depends on, keeping
/// the given order where the edges leave it free. Fails on a cycle, naming
/// the nodes it could not place.
fn topo_sort<K: PartialEq + fmt::Display>(
    nodes: Vec<K>,
    depends_on: impl Fn(&K, &K) -> bool,
) -> Result<Vec<K>, String> {
    let mut remaining = nodes;
    let mut ordered = Vec::with_capacity(remaining.len());
    while !remaining.is_empty() {
        let ready = remaining.iter().position(|node| {
            !remaining
                .iter()
                .any(|other| other != node && depends_on(node, other))
        });
        let Some(ix) = ready else {
            let names: Vec<String> = remaining.iter().map(ToString::to_string).collect();
            return Err(format!("Dependency cycle between {}", names.join(", ")));
        };
        ordered.push(remaining.remove(ix));
    }
    Ok(ordered)
}

/// A view or materialized view of `model`, and which of the two it is.
fn find_view<'m>(model: &'m SchemaModel, name: &QualifiedName) -> Option<(&'m View, bool)> {
    model
        .views
        .get(name)
        .map(|view| (view, false))
        .or_else(|| model.matviews.get(name).map(|view| (view, true)))
}

fn depends_on(model: &SchemaModel, object: &ObjectKey, on: &ObjectKey) -> bool {
    model
        .dependencies
        .get(object)
        .is_some_and(|depends| depends.contains(on))
}

fn qualified(name: &QualifiedName) -> String {
    format!("{}.{}", quote_ident(&name.schema), quote_ident(&name.name))
}

fn collate(collation: Option<&String>) -> String {
    collation.map_or_else(String::new, |name| format!(" COLLATE {name}"))
}

fn column_on(table: &QualifiedName, column: &str) -> String {
    format!("COLUMN {}.{}", qualified(table), quote_ident(column))
}

fn constraint_on(table: &QualifiedName, constraint: &str) -> String {
    format!(
        "CONSTRAINT {} ON {}",
        quote_ident(constraint),
        qualified(table)
    )
}

fn trigger_on(table: &QualifiedName, trigger: &str) -> String {
    format!("TRIGGER {} ON {}", quote_ident(trigger), qualified(table))
}

fn type_object(name: &QualifiedName, user_type: &UserType) -> String {
    match user_type.kind {
        TypeKind::Domain(_) => format!("domain {name}"),
        _ => format!("type {name}"),
    }
}

fn type_on(name: &QualifiedName, user_type: &UserType) -> String {
    match user_type.kind {
        TypeKind::Domain(_) => format!("DOMAIN {}", qualified(name)),
        _ => format!("TYPE {}", qualified(name)),
    }
}

fn view_object(name: &QualifiedName, materialized: bool) -> String {
    if materialized {
        format!("materialized view {name}")
    } else {
        format!("view {name}")
    }
}

fn view_on(name: &QualifiedName, materialized: bool) -> String {
    if materialized {
        format!("MATERIALIZED VIEW {}", qualified(name))
    } else {
        format!("VIEW {}", qualified(name))
    }
}

fn routine_object(key: &RoutineKey, kind: RoutineKind) -> String {
    match kind {
        RoutineKind::Function => format!("function {key}"),
        RoutineKind::Procedure => format!("procedure {key}"),
    }
}

fn routine_on(key: &RoutineKey, kind: RoutineKind) -> String {
    let keyword = match kind {
        RoutineKind::Function => "FUNCTION",
        RoutineKind::Procedure => "PROCEDURE",
    };
    format!("{keyword} {}({})", qualified(&key.name), key.identity_args)
}

fn identity_clause(identity: Identity) -> &'static str {
    match identity {
        Identity::Always => "GENERATED ALWAYS",
        Identity::ByDefault => "GENERATED BY DEFAULT",
    }
}

fn column_definition(column: &Column) -> String {
    let mut sql = format!(
        "{} {}{}",
        quote_ident(&column.name),
        column.data_type,
        collate(column.collation.as_ref()),
    );
    if let Some(expression) = &column.generated {
        let _ = write!(sql, " GENERATED ALWAYS AS ({expression}) STORED");
    }
    if let Some(identity) = column.identity {
        let _ = write!(sql, " {} AS IDENTITY", identity_clause(identity));
    }
    if let Some(default) = &column.default {
        let _ = write!(sql, " DEFAULT {default}");
    }
    if column.not_null {
        sql.push_str(" NOT NULL");
    }
    sql
}

fn attribute_definition(attribute: &Attribute) -> String {
    format!(
        "{} {}{}",
        quote_ident(&attribute.name),
        attribute.data_type,
        collate(attribute.collation.as_ref()),
    )
}

fn create_type(name: &QualifiedName, user_type: &UserType) -> String {
    match &user_type.kind {
        TypeKind::Enum(labels) => {
            let labels: Vec<String> = labels.iter().map(|label| quote_literal(label)).collect();
            format!(
                "CREATE TYPE {} AS ENUM ({})",
                qualified(name),
                labels.join(", ")
            )
        }
        TypeKind::Composite(attributes) => {
            let attributes: Vec<String> = attributes
                .iter()
                .map(|attribute| format!("    {}", attribute_definition(attribute)))
                .collect();
            format!(
                "CREATE TYPE {} AS (\n{}\n)",
                qualified(name),
                attributes.join(",\n")
            )
        }
        TypeKind::Domain(domain) => {
            let mut sql = format!(
                "CREATE DOMAIN {} AS {}{}",
                qualified(name),
                domain.base_type,
                collate(domain.collation.as_ref()),
            );
            if let Some(default) = &domain.default {
                let _ = write!(sql, " DEFAULT {default}");
            }
            if domain.not_null {
                sql.push_str(" NOT NULL");
            }
            for (constraint, definition) in &domain.constraints {
                let _ = write!(
                    sql,
                    "\n    CONSTRAINT {} {definition}",
                    quote_ident(constraint)
                );
            }
            sql
        }
    }
}

/// The options clause of `CREATE SEQUENCE` (no `target`) or of the
/// `ALTER SEQUENCE` that turns `target` into `source` — only the options
/// that differ. The current value is never touched (design §4).
fn sequence_options(target: Option<&Sequence>, source: &Sequence) -> String {
    type Field = fn(&Sequence) -> String;
    let differs = |field: Field| target.is_none_or(|target| field(target) != field(source));
    let mut sql = String::new();
    let options: [(Field, &str); 6] = [
        (|s| s.data_type.clone(), "AS"),
        (|s| s.increment.to_string(), "INCREMENT BY"),
        (|s| s.min.to_string(), "MINVALUE"),
        (|s| s.max.to_string(), "MAXVALUE"),
        (|s| s.start.to_string(), "START WITH"),
        (|s| s.cache.to_string(), "CACHE"),
    ];
    for (field, keyword) in options {
        if differs(field) {
            let _ = write!(sql, " {keyword} {}", field(source));
        }
    }
    if target.is_none_or(|target| target.cycle != source.cycle) {
        sql.push_str(if source.cycle { " CYCLE" } else { " NO CYCLE" });
    }
    sql
}

fn owned_by(on: &str, (table, column): &(QualifiedName, String)) -> String {
    format!(
        "ALTER {on} OWNED BY {}.{}",
        qualified(table),
        quote_ident(column)
    )
}

fn drop_constraint(table: &QualifiedName, name: &str, constraint: &Constraint) -> (Phase, String) {
    let phase = if constraint.kind == ConstraintKind::ForeignKey {
        Phase::DropForeignKey
    } else {
        Phase::DropConstraint
    };
    (
        phase,
        format!(
            "ALTER TABLE {} DROP CONSTRAINT {}",
            qualified(table),
            quote_ident(name)
        ),
    )
}

/// `pg_get_triggerdef` rewritten as `CREATE OR REPLACE TRIGGER` (PG 14+), or
/// `None` for a constraint trigger, which cannot be replaced in place.
fn or_replace_trigger(definition: &str) -> Option<String> {
    definition
        .strip_prefix("CREATE TRIGGER ")
        .map(|rest| format!("CREATE OR REPLACE TRIGGER {rest}"))
}

#[cfg(test)]
mod tests {
    use super::super::diff::diff;
    use super::*;

    const HEADER: Header<'static> = Header {
        source: "dev",
        target: "prod",
        generated_at: "2026-11-28 12:00",
        kinds: &ObjectKind::ALL,
    };

    fn script(target: &SchemaModel, source: &SchemaModel, mode: Mode) -> Script {
        render(&diff(target, source), target, source, &HEADER, mode).expect("script renders")
    }

    /// Byte offset of `needle` in `text`, failing the test when it is missing.
    fn at(text: &str, needle: &str) -> usize {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in script:\n{text}"))
    }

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

    fn table(columns: Vec<Column>) -> Table {
        Table {
            columns,
            ..Table::default()
        }
    }

    fn view(definition: &str, columns: &[(&str, &str)]) -> View {
        View {
            definition: definition.into(),
            columns: columns
                .iter()
                .map(|(name, data_type)| Attribute {
                    name: (*name).into(),
                    data_type: (*data_type).into(),
                    collation: None,
                })
                .collect(),
            comment: None,
        }
    }

    fn name(object: &str) -> QualifiedName {
        QualifiedName::new("app", object)
    }

    fn model_with_table(columns: Vec<Column>) -> SchemaModel {
        let mut model = SchemaModel::default();
        model.tables.insert(name("orders"), table(columns));
        model
    }

    fn depend(model: &mut SchemaModel, object: &str, on: &str) {
        model
            .dependencies
            .entry(ObjectKey::Relation(name(object)))
            .or_default()
            .insert(ObjectKey::Relation(name(on)));
    }

    #[test]
    fn no_differences_render_the_header_only() {
        let model = model_with_table(vec![column("id", "integer")]);
        let result = script(&model, &model.clone(), Mode::Full);
        assert_eq!(result.statements, 0);
        assert!(result.text.contains("-- No changes to apply."));
        assert!(!result.text.contains("SET check_function_bodies"));
        assert!(result.text.contains("--   target:    prod"));
    }

    #[test]
    fn additive_adds_columns_and_skips_type_changes() {
        let target = model_with_table(vec![column("id", "integer"), column("total", "integer")]);
        let source = model_with_table(vec![
            column("id", "integer"),
            column("total", "numeric"),
            column("note", "text"),
        ]);

        let additive = script(&target, &source, Mode::Additive);
        assert!(
            additive
                .text
                .contains(r#"ALTER TABLE "app"."orders" ADD COLUMN "note" text;"#)
        );
        assert!(!additive.text.contains("TYPE numeric"));
        assert_eq!(additive.skipped.len(), 1);
        assert!(additive.skipped[0].needs_full);
        assert!(additive.text.contains("-- Skipped — needs Full mode:"));

        let full = script(&target, &source, Mode::Full);
        assert!(full.text.contains(
            r#"ALTER TABLE "app"."orders" ALTER COLUMN "total" TYPE numeric USING "total"::numeric;"#
        ));
        assert!(
            full.text
                .contains("-- DESTRUCTIVE — table app.orders: column total retyped")
        );
        assert_eq!(full.skipped, Vec::new());
    }

    #[test]
    fn removed_tables_are_listed_in_additive_and_dropped_in_full() {
        let target = model_with_table(Vec::new());
        let source = SchemaModel::default();

        let additive = script(&target, &source, Mode::Additive);
        assert_eq!(additive.extra, ["table app.orders"]);
        assert!(!additive.text.contains("DROP TABLE"));

        let full = script(&target, &source, Mode::Full);
        assert!(full.text.contains(r#"DROP TABLE "app"."orders";"#));
        assert_eq!(full.extra, Vec::<String>::new());
    }

    #[test]
    fn foreign_keys_on_existing_tables_are_validated_separately() {
        let fk = Constraint {
            kind: ConstraintKind::ForeignKey,
            definition: "FOREIGN KEY (customer_id) REFERENCES app.customers(id)".into(),
            comment: None,
        };
        let target = model_with_table(vec![column("customer_id", "integer")]);
        let mut source = target.clone();
        source
            .tables
            .get_mut(&name("orders"))
            .expect("orders")
            .constraints
            .insert("orders_customer_fk".into(), fk.clone());
        let mut customers = table(vec![column("id", "integer")]);
        customers.constraints.insert(
            "customers_self_fk".into(),
            Constraint {
                definition: "FOREIGN KEY (id) REFERENCES app.customers(id)".into(),
                ..fk
            },
        );
        source.tables.insert(name("customers"), customers);

        let text = script(&target, &source, Mode::Additive).text;
        let added = at(
            &text,
            r#"ADD CONSTRAINT "orders_customer_fk" FOREIGN KEY (customer_id) REFERENCES app.customers(id) NOT VALID;"#,
        );
        let validated = at(&text, r#"VALIDATE CONSTRAINT "orders_customer_fk";"#);
        assert!(added < validated);
        // The new table's own key needs no validation, and comes after the table.
        let created = at(&text, r#"CREATE TABLE "app"."customers""#);
        let own = at(
            &text,
            r#"ADD CONSTRAINT "customers_self_fk" FOREIGN KEY (id) REFERENCES app.customers(id);"#,
        );
        assert!(created < own);
    }

    #[test]
    fn views_over_a_rebuilt_view_are_rebuilt_in_dependency_order() {
        let mut target = SchemaModel::default();
        target
            .views
            .insert(name("base"), view(" SELECT 1 AS id;", &[("id", "integer")]));
        target.views.insert(
            name("top"),
            view(" SELECT id FROM app.base;", &[("id", "integer")]),
        );
        depend(&mut target, "top", "base");
        let mut source = target.clone();
        source.views.insert(
            name("base"),
            view(" SELECT 1::bigint AS id;", &[("id", "bigint")]),
        );

        let full = script(&target, &source, Mode::Full).text;
        assert!(at(&full, r#"DROP VIEW "app"."top";"#) < at(&full, r#"DROP VIEW "app"."base";"#));
        assert!(
            at(
                &full,
                "CREATE VIEW \"app\".\"base\" AS\nSELECT 1::bigint AS id;"
            ) < at(
                &full,
                "CREATE VIEW \"app\".\"top\" AS\nSELECT id FROM app.base;"
            )
        );

        let additive = script(&target, &source, Mode::Additive);
        assert_eq!(additive.statements, 0);
        assert_eq!(additive.skipped[0].object, "view app.base");
    }

    #[test]
    fn a_retyped_column_rebuilds_the_views_over_its_table() {
        let mut target = model_with_table(vec![column("total", "integer")]);
        target.views.insert(
            name("totals"),
            view(" SELECT total FROM app.orders;", &[("total", "integer")]),
        );
        depend(&mut target, "totals", "orders");
        let mut source = model_with_table(vec![column("total", "numeric")]);
        source.views.insert(
            name("totals"),
            view(" SELECT total FROM app.orders;", &[("total", "numeric")]),
        );

        let text = script(&target, &source, Mode::Full).text;
        let dropped = at(&text, r#"DROP VIEW "app"."totals";"#);
        let retyped = at(&text, r#"ALTER COLUMN "total" TYPE numeric"#);
        let created = at(&text, r#"CREATE VIEW "app"."totals" AS"#);
        assert!(dropped < retyped && retyped < created);
    }

    #[test]
    fn a_tables_only_script_still_rebuilds_the_views_its_changes_need() {
        let mut target = model_with_table(vec![column("total", "integer")]);
        target.views.insert(
            name("totals"),
            view(" SELECT total FROM app.orders;", &[("total", "integer")]),
        );
        target
            .views
            .insert(name("unrelated"), view(" SELECT 1;", &[]));
        depend(&mut target, "totals", "orders");
        let mut source = model_with_table(vec![column("total", "numeric")]);
        source.views.insert(
            name("totals"),
            view(" SELECT total FROM app.orders;", &[("total", "numeric")]),
        );
        source.views.insert(name("new"), view(" SELECT 2;", &[]));

        let kinds = [ObjectKind::Table, ObjectKind::Function];
        let header = Header {
            kinds: &kinds,
            ..HEADER
        };
        let text = render(
            &diff(&target, &source).only(&kinds),
            &target,
            &source,
            &header,
            Mode::Full,
        )
        .expect("script renders")
        .text;
        assert!(text.contains("--   objects:   tables, functions only"));
        assert!(text.contains(r#"DROP VIEW "app"."totals";"#));
        assert!(text.contains(r#"CREATE VIEW "app"."totals" AS"#));
        assert!(!text.contains(r#""app"."new""#));
        assert!(!text.contains(r#""app"."unrelated""#));
    }

    #[test]
    fn appended_view_columns_replace_in_place() {
        let mut target = SchemaModel::default();
        target
            .views
            .insert(name("v"), view(" SELECT 1 AS a;", &[("a", "integer")]));
        let mut source = SchemaModel::default();
        source.views.insert(
            name("v"),
            view(
                " SELECT 1 AS a, 2 AS b;",
                &[("a", "integer"), ("b", "integer")],
            ),
        );

        let text = script(&target, &source, Mode::Additive).text;
        assert!(text.contains("CREATE OR REPLACE VIEW \"app\".\"v\" AS\nSELECT 1 AS a, 2 AS b;"));
    }

    #[test]
    fn a_new_signature_keeps_the_old_overload_in_additive() {
        let routine = |definition: &str| Routine {
            kind: RoutineKind::Function,
            result: Some("integer".into()),
            definition: definition.into(),
            comment: None,
        };
        let key = |args: &str| RoutineKey {
            name: name("add"),
            identity_args: args.into(),
        };
        let mut target = SchemaModel::default();
        target.routines.insert(
            key("a integer"),
            routine("CREATE OR REPLACE FUNCTION app.add(a integer) …\n"),
        );
        let mut source = SchemaModel::default();
        source.routines.insert(
            key("a integer, b integer"),
            routine("CREATE OR REPLACE FUNCTION app.add(a integer, b integer) …\n"),
        );

        let additive = script(&target, &source, Mode::Additive);
        assert!(
            additive
                .text
                .contains("CREATE OR REPLACE FUNCTION app.add(a integer, b integer) …;")
        );
        assert_eq!(additive.skipped[0].object, "function app.add(a integer)");
        assert_eq!(additive.extra, Vec::<String>::new());

        let full = script(&target, &source, Mode::Full).text;
        assert!(full.contains(r#"DROP FUNCTION "app"."add"(a integer);"#));
    }

    #[test]
    fn enum_labels_are_added_and_reorders_reported() {
        let status = |labels: &[&str]| UserType {
            kind: TypeKind::Enum(labels.iter().map(ToString::to_string).collect()),
            comment: None,
        };
        let mut target = SchemaModel::default();
        target
            .types
            .insert(name("status"), status(&["new", "paid"]));
        let mut source = SchemaModel::default();
        source
            .types
            .insert(name("status"), status(&["new", "shipped", "paid"]));

        let text = script(&target, &source, Mode::Additive).text;
        assert!(text.contains(r#"ALTER TYPE "app"."status" ADD VALUE 'shipped' AFTER 'new';"#));

        source
            .types
            .insert(name("status"), status(&["paid", "new"]));
        let reordered = script(&target, &source, Mode::Full);
        assert_eq!(reordered.statements, 0);
        assert!(!reordered.skipped[0].needs_full);
    }

    #[test]
    fn changed_triggers_are_replaced_in_place() {
        let trigger = |when: &str| Trigger {
            definition: format!(
                "CREATE TRIGGER touch {when} UPDATE ON app.orders FOR EACH ROW EXECUTE FUNCTION app.touch()"
            ),
            comment: None,
        };
        let mut target = model_with_table(Vec::new());
        let mut source = target.clone();
        target
            .tables
            .get_mut(&name("orders"))
            .expect("orders")
            .triggers
            .insert("touch".into(), trigger("BEFORE"));
        source
            .tables
            .get_mut(&name("orders"))
            .expect("orders")
            .triggers
            .insert("touch".into(), trigger("AFTER"));

        let text = script(&target, &source, Mode::Additive).text;
        assert!(text.contains("CREATE OR REPLACE TRIGGER touch AFTER UPDATE ON app.orders"));
        assert!(!text.contains("DROP TRIGGER"));
    }

    #[test]
    fn sequence_ownership_follows_the_owning_column() {
        let target = model_with_table(Vec::new());
        let mut source = model_with_table(vec![column("id", "integer")]);
        source.sequences.insert(
            name("orders_id_seq"),
            Sequence {
                data_type: "integer".into(),
                start: 1,
                increment: 1,
                min: 1,
                max: 2_147_483_647,
                cache: 1,
                cycle: false,
                owned_by: Some((name("orders"), "id".into())),
                comment: None,
            },
        );

        let text = script(&target, &source, Mode::Additive).text;
        let created = at(
            &text,
            r#"CREATE SEQUENCE "app"."orders_id_seq" AS integer INCREMENT BY 1"#,
        );
        let column = at(&text, r#"ADD COLUMN "id" integer"#);
        let owned = at(&text, r#"OWNED BY "app"."orders"."id";"#);
        assert!(created < column && column < owned);
    }

    #[test]
    fn a_dependency_cycle_is_an_error() {
        let mut source = SchemaModel::default();
        source.views.insert(name("a"), view(" SELECT 1;", &[]));
        source.views.insert(name("b"), view(" SELECT 1;", &[]));
        depend(&mut source, "a", "b");
        depend(&mut source, "b", "a");
        let target = SchemaModel::default();

        let error = render(
            &diff(&target, &source),
            &target,
            &source,
            &HEADER,
            Mode::Full,
        )
        .err()
        .expect("a cycle fails");
        assert_eq!(error, "Dependency cycle between app.a, app.b");
    }

    #[test]
    fn a_version_mismatch_is_warned_about() {
        let target = SchemaModel {
            server_version: 140_011,
            ..SchemaModel::default()
        };
        let source = SchemaModel {
            server_version: 170_002,
            ..SchemaModel::default()
        };
        let text = script(&target, &source, Mode::Full).text;
        assert!(text.contains("the source runs PostgreSQL 17, the target 14"));
    }

    #[test]
    fn comments_alone_are_comment_statements() {
        let target = model_with_table(vec![column("id", "integer")]);
        let mut source = target.clone();
        let orders = source.tables.get_mut(&name("orders")).expect("orders");
        orders.comment = Some("Customer's orders".into());
        orders.columns[0].comment = Some("key".into());

        let result = script(&target, &source, Mode::Additive);
        assert_eq!(result.statements, 2);
        assert!(
            result
                .text
                .contains(r#"COMMENT ON TABLE "app"."orders" IS 'Customer''s orders';"#)
        );
        assert!(
            result
                .text
                .contains(r#"COMMENT ON COLUMN "app"."orders"."id" IS 'key';"#)
        );
    }
}
