//! Foreign keys: what a statement must check, and what it changes in other tables.
//!
//! As in PostgreSQL, both happen after all rows of the statement have changed, so that it can
//! insert rows that refer to each other. A deferred check waits for the end of the transaction.
//!
//! Two transactions must not add a row and remove the one it refers to at the same time, although
//! they write different keys. So who removes a key also writes its marker, which who refers to it
//! guards, and guards the place where rows that refer to it would be.

use std::collections::{HashSet, VecDeque};

use crate::catalog::{Catalog, ForeignKey, IndexSchema, PRIMARY_KEY, RefAction, TableSchema};
use crate::encoding::{
    decode_pk_from_index_key, decode_row, encode_index_key, encode_memcomparable_tuple,
    encode_row_key, encode_unique_sentinel_key, end_of_values, foreign_key_marker,
    increment_prefix, table_row_prefix,
};
use crate::error::{Result, SqlError};
use crate::exec::{
    TargetRow, duplicate_column, fill_defaults, fill_index, get_table_for_write, remove_row,
    replace_row, validate_not_null, visible_column,
};
use crate::mvcc::Transaction;
use crate::pg_catalog;
use crate::sql::ast::ForeignKeySpec;
use crate::types::{KeyValue, Value};

/// A reference that must hold at the end of the statement or transaction. It is looked up again
/// then, so it does not matter if the rows have changed since.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Check {
    /// The table that refers to another one.
    child: u32,
    foreign_key: u32,
    /// The values that refer to a row, encoded so that they can be compared.
    key: Vec<u8>,
    /// Whether the row that is referred to was removed, rather than one added that refers to it.
    removed: bool,
}

/// A key of a table that no longer exists, or has changed.
struct KeyChange {
    table: u32,
    key: u32,
    old: Vec<Value>,
    new: Option<Vec<Value>>,
}

/// Collects what one statement means for foreign keys.
#[derive(Default)]
pub(crate) struct ForeignKeys {
    checks: Vec<(Check, Vec<Value>)>,
    seen: HashSet<Check>,
    changes: VecDeque<KeyChange>,
}

fn values_at(row: &[Value], columns: &[usize]) -> Result<Vec<Value>> {
    (columns.iter())
        .map(|idx| {
            (row.get(*idx).cloned())
                .ok_or_else(|| SqlError::Internal(format!("row missing column index {idx}")))
        })
        .collect()
}

fn encoded(values: &[Value]) -> Vec<u8> {
    let mut key = Vec::new();
    encode_memcomparable_tuple(&mut key, values);
    key
}

fn is_same(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && (a.iter().zip(b)).all(|(a, b)| KeyValue(a.clone()) == KeyValue(b.clone()))
}

fn violation(msg: String) -> SqlError {
    SqlError::Other {
        sqlstate: "23503",
        msg,
    }
}

/// Error for dropping what a foreign key needs.
fn dependent(msg: String) -> SqlError {
    SqlError::Other {
        sqlstate: "2BP01",
        msg,
    }
}

impl ForeignKeys {
    fn check(&mut self, table: &TableSchema, fk: &ForeignKey, values: Vec<Value>, removed: bool) {
        // As with `MATCH SIMPLE`, a reference with a NULL is none.
        if values.iter().any(Value::is_null) {
            return;
        }
        let check = Check {
            child: table.id,
            foreign_key: fk.id,
            key: encoded(&values),
            removed,
        };
        if self.seen.insert(check.clone()) {
            self.checks.push((check, values));
        }
    }

    pub(crate) fn inserted(&mut self, table: &TableSchema, row: &[Value]) -> Result<()> {
        for fk in &table.foreign_keys {
            self.check(table, fk, values_at(row, &fk.columns)?, false);
        }
        Ok(())
    }

    pub(crate) fn updated(
        &mut self,
        table: &TableSchema,
        old: &[Value],
        new: &[Value],
    ) -> Result<()> {
        for fk in &table.foreign_keys {
            let values = values_at(new, &fk.columns)?;
            if !is_same(&values, &values_at(old, &fk.columns)?) {
                self.check(table, fk, values, false);
            }
        }
        self.key_changes(table, old, Some(new))
    }

    pub(crate) fn deleted(&mut self, table: &TableSchema, old: &[Value]) -> Result<()> {
        self.key_changes(table, old, None)
    }

    fn key_changes(
        &mut self,
        table: &TableSchema,
        old: &[Value],
        new: Option<&[Value]>,
    ) -> Result<()> {
        if table.referenced_by.is_empty() {
            return Ok(());
        }
        let unique = table.indexes.iter().filter(|i| i.unique);
        let keys = unique.map(|i| (i.id, i.columns.as_slice()));
        for (key, columns) in keys.chain([(PRIMARY_KEY, table.primary_key.as_slice())]) {
            let old = values_at(old, columns)?;
            let new = new.map(|row| values_at(row, columns)).transpose()?;
            let changed = new.as_ref().is_none_or(|new| !is_same(new, &old));
            if changed && !old.iter().any(Value::is_null) {
                self.changes.push_back(KeyChange {
                    table: table.id,
                    key,
                    old,
                    new,
                });
            }
        }
        Ok(())
    }

    /// Changes the rows that refer to those that this statement has changed, and checks the
    /// references that need not wait.
    pub(crate) fn finish(mut self, tx: &mut Transaction) -> Result<()> {
        let tables = match self.changes.is_empty() {
            true => Vec::new(),
            false => Catalog::list_tables(tx)?,
        };
        while let Some(change) = self.changes.pop_front() {
            tx.check_cancelled()?;
            for child in &tables {
                for fk in &child.foreign_keys {
                    if fk.parent == change.table && fk.parent_key == change.key {
                        self.follow(tx, &tables, child, fk, &change)?;
                    }
                }
            }
        }
        for (check, values) in self.checks {
            tx.check_cancelled()?;
            let found;
            let child = match tables.iter().find(|t| t.id == check.child) {
                Some(table) => table,
                None => match table_by_id(tx, check.child)? {
                    Some(table) => {
                        found = table;
                        &found
                    }
                    None => continue,
                },
            };
            let Some(fk) = child
                .foreign_keys
                .iter()
                .find(|f| f.id == check.foreign_key)
            else {
                continue;
            };
            if fk.deferrable && tx.defers_constraints(fk.deferred) {
                tx.defer_check(check, values);
            } else {
                verify(tx, child, fk, &values, check.removed)?;
            }
        }
        Ok(())
    }

    /// Does to the rows of `child` what `fk` says about this change.
    fn follow(
        &mut self,
        tx: &mut Transaction,
        tables: &[TableSchema],
        child: &TableSchema,
        fk: &ForeignKey,
        change: &KeyChange,
    ) -> Result<()> {
        tx.delete(foreign_key_marker(fk.parent, fk.parent_key, &change.old));
        let place = Place::of(child, fk, &change.old);
        tx.guard_range(place.start.clone(), place.end.clone());
        let action = match change.new {
            Some(_) => fk.on_update,
            None => fk.on_delete,
        };
        if action == RefAction::NoAction {
            self.check(child, fk, change.old.clone(), true);
            return Ok(());
        }
        let rows = place.rows(tx, child, fk, &change.old)?;
        if rows.is_empty() {
            return Ok(());
        }
        if action == RefAction::Restrict {
            let parent = tables.iter().find(|t| t.id == fk.parent);
            return Err(still_referenced(parent, child, fk));
        }
        // Like any statement that changes rows: not while the table itself changes.
        let child = &get_table_for_write(tx, &child.name)?;
        for target in rows {
            tx.check_cancelled()?;
            if action == RefAction::Cascade && change.new.is_none() {
                self.deleted(child, &target.2)?;
                remove_row(tx, child, target)?;
                continue;
            }
            let old = target.2.clone();
            let mut new = old.clone();
            for (position, idx) in fk.columns.iter().enumerate() {
                if let Some(slot) = new.get_mut(*idx) {
                    *slot = match (action, &change.new) {
                        (RefAction::Cascade, Some(key)) => {
                            key.get(position).cloned().unwrap_or(Value::Null)
                        }
                        (RefAction::SetDefault, _) => match child.columns.get(*idx) {
                            Some(column) => column.default_at(tx.started())?,
                            None => Value::Null,
                        },
                        _ => Value::Null,
                    };
                }
            }
            if action == RefAction::SetDefault {
                fill_defaults(tx, child, &mut new, |idx| !fk.columns.contains(&idx))?;
            }
            validate_not_null(child, &new)?;
            self.updated(child, &old, &new)?;
            replace_row(tx, child, target, &new)?;
        }
        Ok(())
    }
}

fn table_by_id(tx: &mut Transaction, id: u32) -> Result<Option<TableSchema>> {
    let mut tables = Catalog::list_tables(tx)?.into_iter();
    Ok(tables.find(|t| t.id == id))
}

fn still_referenced(
    parent: Option<&TableSchema>,
    child: &TableSchema,
    fk: &ForeignKey,
) -> SqlError {
    violation(format!(
        "update or delete on table \"{}\" violates foreign key constraint \"{}\" on table \"{}\"",
        parent.map_or("", |t| t.name.as_str()),
        fk.name,
        child.name
    ))
}

/// Fails if `child` has a row with these values and there is none that they refer to.
fn verify(
    tx: &mut Transaction,
    child: &TableSchema,
    fk: &ForeignKey,
    values: &[Value],
    removed: bool,
) -> Result<()> {
    let marker = foreign_key_marker(fk.parent, fk.parent_key, values);
    let mut end = marker.clone();
    end.push(0);
    tx.guard_range(marker, Some(end));
    let key = match fk.parent_key {
        PRIMARY_KEY => encode_row_key(fk.parent, values),
        index => encode_unique_sentinel_key(fk.parent, index, values),
    };
    if tx.get(&key)?.is_some() {
        return Ok(());
    }
    if Place::of(child, fk, values)
        .rows(tx, child, fk, values)?
        .is_empty()
    {
        return Ok(());
    }
    let parent = table_by_id(tx, fk.parent)?;
    if removed {
        return Err(still_referenced(parent.as_ref(), child, fk));
    }
    let columns = |table: &TableSchema, columns: &[usize]| {
        let names = columns.iter().filter_map(|idx| table.columns.get(*idx));
        names
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(violation(format!(
        "insert or update on table \"{}\" violates foreign key constraint \"{}\": there is no row \
         in table \"{}\" for ({})",
        child.name,
        fk.name,
        parent.map_or_else(String::new, |t| t.name),
        columns(child, &fk.columns)
    )))
}

/// Makes the checks that were left for the end of the transaction.
pub(crate) fn check_deferred(tx: &mut Transaction) -> Result<()> {
    let checks = tx.take_deferred_checks();
    if checks.is_empty() {
        return Ok(());
    }
    let tables = Catalog::list_tables(tx)?;
    for (check, values) in checks {
        tx.check_cancelled()?;
        // They may have been dropped since.
        let child = tables.iter().find(|t| t.id == check.child);
        let fk = child.and_then(|t| t.foreign_keys.iter().find(|f| f.id == check.foreign_key));
        if let (Some(child), Some(fk)) = (child, fk) {
            verify(tx, child, fk, &values, check.removed)?;
        }
    }
    Ok(())
}

/// Where the rows of a table that refer to a key are: a range of its keys, or of an index.
struct Place<'a> {
    index: Option<&'a IndexSchema>,
    start: Vec<u8>,
    end: Option<Vec<u8>>,
}

impl<'a> Place<'a> {
    fn of(child: &'a TableSchema, fk: &ForeignKey, values: &[Value]) -> Self {
        // The values in the order of a key that begins with the columns of `fk`.
        let ordered = |columns: &[usize]| {
            let first = columns.get(..fk.columns.len())?;
            (first.iter())
                .map(|idx| {
                    let position = fk.columns.iter().position(|c| c == idx)?;
                    values.get(position).cloned()
                })
                .collect::<Option<Vec<_>>>()
        };
        let by_index = (child.indexes.iter()).find_map(|index| {
            let start = encode_index_key(child.id, index.id, &ordered(&index.columns)?, &[]);
            Some((Some(index), start))
        });
        let (index, start) = match ordered(&child.primary_key) {
            Some(values) => (None, encode_row_key(child.id, &values)),
            None => by_index.unwrap_or_else(|| (None, table_row_prefix(child.id))),
        };
        Self {
            index,
            end: Some(end_of_values(&start)),
            start,
        }
    }

    fn rows(
        &self,
        tx: &mut Transaction,
        child: &TableSchema,
        fk: &ForeignKey,
        values: &[Value],
    ) -> Result<Vec<TargetRow>> {
        let mut rows = Vec::new();
        for (mut key, mut bytes) in tx.scan(Some(&self.start), self.end.as_deref())? {
            tx.check_cancelled()?;
            if let Some(index) = self.index {
                let pk =
                    decode_pk_from_index_key(&key, index.columns.len(), child.primary_key.len())?;
                key = encode_row_key(child.id, &pk);
                let Some(found) = tx.get(&key)? else {
                    continue;
                };
                bytes = found;
            }
            let row = decode_row(&bytes)?;
            if is_same(&values_at(&row, &fk.columns)?, values) {
                rows.push((key, child.pk_values_from_row(&row)?, row));
            }
        }
        Ok(rows)
    }
}

/// Adds a foreign key to `table`, without a check of the rows that it has. The caller saves
/// `table`.
pub(crate) fn add_foreign_key(
    tx: &mut Transaction,
    table: &mut TableSchema,
    spec: &ForeignKeySpec,
) -> Result<ForeignKey> {
    let mut other = None;
    if !spec.parent.eq_ignore_ascii_case(&table.name) {
        other = Some(get_table_for_write(tx, &spec.parent)?);
    }
    let parent = other.as_ref().unwrap_or(table);

    let mut columns = Vec::with_capacity(spec.columns.len());
    for name in &spec.columns {
        let idx = visible_column(table, name)?;
        if columns.contains(&idx) {
            return Err(duplicate_column(name));
        }
        columns.push(idx);
    }
    let bad_key = |msg: String| SqlError::Other {
        sqlstate: "42830",
        msg,
    };
    let (parent_key, parent_columns) = if spec.parent_columns.is_empty() {
        if parent.has_hidden_rowid {
            return Err(SqlError::UndefinedParameter(format!(
                "there is no primary key for referenced table \"{}\"",
                parent.name
            )));
        }
        (PRIMARY_KEY, parent.primary_key.clone())
    } else {
        let named = (spec.parent_columns.iter())
            .map(|name| visible_column(parent, name))
            .collect::<Result<Vec<_>>>()?;
        let is_match = |key: &[usize]| {
            key.len() == named.len()
                && key.iter().all(|idx| named.contains(idx))
                && named.iter().all(|idx| key.contains(idx))
        };
        let mut unique = parent.indexes.iter().filter(|i| i.unique);
        let (id, key) = if !parent.has_hidden_rowid && is_match(&parent.primary_key) {
            (PRIMARY_KEY, &parent.primary_key)
        } else if let Some(index) = unique.find(|i| is_match(&i.columns)) {
            (index.id, &index.columns)
        } else {
            return Err(bad_key(format!(
                "there is no unique constraint matching given keys for referenced table \"{}\"",
                parent.name
            )));
        };
        // The columns that refer to the key are kept in the order of the key.
        if columns.len() == named.len() {
            columns = (key.iter())
                .filter_map(|idx| named.iter().position(|n| n == idx))
                .filter_map(|position| columns.get(position).copied())
                .collect();
        }
        (id, key.clone())
    };
    if columns.len() != parent_columns.len() {
        return Err(bad_key(
            "number of referencing and referenced columns for foreign key disagree".into(),
        ));
    }
    for (idx, parent_idx) in columns.iter().zip(&parent_columns) {
        if let (Some(column), Some(key)) =
            (table.columns.get(*idx), parent.columns.get(*parent_idx))
            && column.data_type != key.data_type
        {
            return Err(SqlError::TypeMismatch(format!(
                "key columns \"{}\" and \"{}\" are of different types: {} and {}",
                column.name, key.name, column.data_type, key.data_type
            )));
        }
    }

    let parent_id = parent.id;
    let name = match &spec.name {
        Some(name) => {
            let name = name.to_ascii_lowercase();
            if pg_catalog::has_constraint(table, &name) {
                return Err(SqlError::Other {
                    sqlstate: "42710",
                    msg: format!(
                        "constraint \"{name}\" for relation \"{}\" already exists",
                        table.name
                    ),
                });
            }
            name
        }
        None => {
            let base = format!(
                "{}_{}_fkey",
                table.name,
                spec.columns.join("_").to_ascii_lowercase()
            );
            let mut name = base.clone();
            let mut number = 0;
            while pg_catalog::has_constraint(table, &name) {
                number += 1;
                name = format!("{base}{number}");
            }
            name
        }
    };
    let fk = ForeignKey {
        id: Catalog::alloc_index_id(tx)?,
        name,
        columns,
        parent: parent_id,
        parent_key,
        on_delete: spec.on_delete,
        on_update: spec.on_update,
        deferrable: spec.deferrable,
        deferred: spec.deferred,
    };
    let child_id = table.id;
    let parent = other.as_mut().unwrap_or(table);
    if !parent.referenced_by.contains(&child_id) {
        parent.referenced_by.push(child_id);
    }
    if let Some(parent) = other {
        Catalog::save_table(tx, &parent);
    }
    table.foreign_keys.push(fk.clone());
    Ok(fk)
}

/// Checks the rows that `table` already has against a new foreign key.
pub(crate) fn check_existing_rows(
    tx: &mut Transaction,
    table: &TableSchema,
    fk: &ForeignKey,
) -> Result<()> {
    let start = table_row_prefix(table.id);
    let mut seen = HashSet::new();
    for (_, bytes) in tx.scan(Some(&start), increment_prefix(&start).as_deref())? {
        tx.check_cancelled()?;
        let values = values_at(&decode_row(&bytes)?, &fk.columns)?;
        if !values.iter().any(Value::is_null) && seen.insert(encoded(&values)) {
            verify(tx, table, fk, &values, false)?;
        }
    }
    Ok(())
}

/// Removes the foreign keys of `table` for which `drop` says so. The caller saves `table`.
pub(crate) fn drop_foreign_keys(
    tx: &mut Transaction,
    table: &mut TableSchema,
    drop: impl Fn(&ForeignKey) -> bool,
) -> Result<()> {
    let (dropped, kept) = std::mem::take(&mut table.foreign_keys)
        .into_iter()
        .partition::<Vec<_>, _>(drop);
    table.foreign_keys = kept;
    let mut parents: Vec<u32> = dropped.iter().map(|fk| fk.parent).collect();
    parents.retain(|id| !table.foreign_keys.iter().any(|fk| fk.parent == *id));
    parents.sort_unstable();
    parents.dedup();
    for id in parents {
        if id == table.id {
            table.referenced_by.retain(|child| *child != id);
        } else if let Some(parent) = table_by_id(tx, id)? {
            let mut parent = get_table_for_write(tx, &parent.name)?;
            parent.referenced_by.retain(|child| *child != table.id);
            Catalog::save_table(tx, &parent);
        }
    }
    Ok(())
}

/// Drops the foreign keys that refer to `table` in the other tables that `may_change` is true for,
/// and fails if there are any in others.
pub(crate) fn release_table(
    tx: &mut Transaction,
    table: &TableSchema,
    may_change: impl Fn(u32) -> bool,
) -> Result<()> {
    for id in table.referenced_by.iter().filter(|id| **id != table.id) {
        let Some(child) = table_by_id(tx, *id)? else {
            continue;
        };
        let fks = child.foreign_keys.iter();
        if !may_change(*id)
            && let Some(fk) = fks.clone().find(|fk| fk.parent == table.id)
        {
            return Err(dependent(format!(
                "cannot drop table {} because constraint {} on table {} depends on it",
                table.name, fk.name, child.name
            )));
        }
        let mut child = get_table_for_write(tx, &child.name)?;
        child.foreign_keys.retain(|fk| fk.parent != table.id);
        Catalog::save_table(tx, &child);
    }
    Ok(())
}

/// Fails if a foreign key refers to the columns of an index of `table`.
pub(crate) fn check_index_unused(
    tx: &mut Transaction,
    table: &TableSchema,
    index: &IndexSchema,
) -> Result<()> {
    for id in &table.referenced_by {
        let other = match *id == table.id {
            true => None,
            false => table_by_id(tx, *id)?,
        };
        let child = other.as_ref().unwrap_or(table);
        let mut fks = child.foreign_keys.iter();
        if let Some(fk) = fks.find(|fk| fk.parent == table.id && fk.parent_key == index.id) {
            return Err(dependent(format!(
                "cannot drop index {} because constraint {} on table {} depends on it",
                index.name, fk.name, child.name
            )));
        }
    }
    Ok(())
}

/// Adds a unique constraint to `table`. The caller saves `table`.
pub(crate) fn add_unique(
    tx: &mut Transaction,
    table: &mut TableSchema,
    name: Option<&str>,
    names: &[String],
) -> Result<()> {
    let mut columns = Vec::with_capacity(names.len());
    for name in names {
        let idx = visible_column(table, name)?;
        if columns.contains(&idx) {
            return Err(duplicate_column(name));
        }
        columns.push(idx);
    }
    let id = Catalog::alloc_index_id(tx)?;
    let name = match name {
        Some(name) => Catalog::new_name(tx, name)?,
        None => Catalog::unique_index_name(tx, &table.name, &names.join("_"), id)?,
    };
    let index = IndexSchema {
        id,
        name,
        columns,
        unique: true,
        constraint: true,
    };
    fill_index(tx, table, &index)?;
    table.indexes.push(index);
    Ok(())
}
