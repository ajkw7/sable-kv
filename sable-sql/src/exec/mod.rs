mod aggregate;
pub mod expr;
pub(crate) mod foreign_keys;
mod join;
pub mod operator;
pub(crate) mod sequences;
pub(crate) mod spill;

use std::collections::HashSet;
use std::time::Instant;

use crate::catalog::{Catalog, IndexSchema, TableSchema, is_nested_key};
use crate::datetime::{CurrentTime, is_utc};
use crate::encoding::{
    catalog_table_key, decode_pk_from_index_key, decode_row, encode_index_key, encode_row,
    encode_row_key, encode_unique_sentinel_key, end_of_values, increment_prefix, index_prefix,
    table_row_prefix, unique_sentinel_prefix,
};
use crate::error::{Result, SqlError};
use crate::exec::expr::{eval_expr, eval_expr_in};
use crate::exec::foreign_keys::{ForeignKeys, check_deferred};
use crate::exec::operator::{Operator, build_operator};
use crate::exec::spill::{WORK_MEM, show_work_mem};
use crate::mvcc::{IsolationLevel, Transaction};
use crate::pg_catalog;
use crate::planner::logical::{
    Binder, BoundExpr, LogicalPlan, bind_expr_at, bind_returning, bind_select, names_as_text,
};
use crate::planner::optimizer::optimize;
use crate::planner::physical::{PhysicalPlan, plan_physical};
use crate::sequence::{SequenceKind, SequenceOptions};
use crate::spool::{Space, Spool};
use crate::sql::ast::{
    AlterAction, AlterTableStmt, ColumnSpec, ConflictTarget, CopyStmt, CreateIndexStmt,
    CreateTableStmt, DeleteStmt, Expr, InsertStmt, OnConflict, Overriding, SelectItem, SelectStmt,
    Statement, UpdateStmt,
};
use crate::sql::parser::{DEFAULT_ISOLATION, DEFAULT_READ_ONLY};
use crate::types::{ColumnDef, DataType, Schema, SchemaColumn, Value};

/// Result returned by executing a SQL statement.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
    Rows {
        columns: Vec<SchemaColumn>,
        rows: Vec<Vec<Value>>,
    },
    Command {
        tag: String,
        rows_affected: u64,
    },
    /// An `INSERT`, `UPDATE` or `DELETE` with a `RETURNING` clause, or a `FETCH`.
    Returning {
        tag: String,
        rows_affected: u64,
        columns: Vec<SchemaColumn>,
        rows: Vec<Vec<Value>>,
    },
}

/// Executes a non-session-control SQL statement inside `tx`.
pub fn execute_statement(
    stmt: &Statement,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    tx.check_cancelled()?;
    match stmt {
        Statement::Select(s) => execute_select(s, tx, params),
        Statement::Insert(i) => execute_insert(i, tx, params),
        Statement::Update(u) => execute_update(u, tx, params),
        Statement::Delete(d) => execute_delete(d, tx, params),
        Statement::CreateTable(ct) => execute_create_table(ct, tx),
        Statement::DropTable {
            if_exists,
            names,
            cascade,
        } => execute_drop_tables(*if_exists, names, *cascade, tx),
        Statement::AlterTable(at) => execute_alter_table(at, tx),
        Statement::CreateIndex(ci) => execute_create_index(ci, tx),
        Statement::DropIndex { if_exists, name } => execute_drop_index(*if_exists, name, tx),
        Statement::CreateSequence {
            if_not_exists,
            name,
            options,
        } => sequences::create_sequence(tx, *if_not_exists, name, options),
        Statement::AlterSequence {
            if_exists,
            name,
            action,
        } => sequences::alter_sequence(tx, *if_exists, name, action),
        Statement::DropSequence {
            if_exists,
            names,
            cascade,
        } => sequences::drop_sequences(tx, *if_exists, names, *cascade),
        Statement::Explain { analyze, inner } => execute_explain(*analyze, inner, tx, params),
        Statement::ShowTables => execute_show_tables(tx),
        Statement::SetParam { name, value }
            if name.eq_ignore_ascii_case("timezone") && !is_utc_setting(value) =>
        {
            Err(SqlError::InvalidParameter(format!(
                "time zone \"{value}\" is not supported, sessions always use UTC"
            )))
        }
        Statement::SetParam { .. } => Ok(command("SET")),
        Statement::SetConstraints { deferred } => {
            tx.set_defers_constraints(*deferred);
            if !deferred {
                check_deferred(tx)?;
            }
            Ok(command("SET CONSTRAINTS"))
        }
        Statement::ShowParam(name) => {
            let (name, value) = setting(name, tx)?;
            Ok(QueryResult::Rows {
                columns: vec![text_column(name)],
                rows: vec![vec![Value::Text(value)]],
            })
        }
        Statement::Deallocate(_) => Ok(command("DEALLOCATE")),
        Statement::Nothing(tag) => Ok(command(tag)),
        Statement::Begin { .. }
        | Statement::SetTransaction { .. }
        | Statement::SetDefaults { .. }
        | Statement::SetLocalWorkMem(_)
        | Statement::ResetDefaults { .. }
        | Statement::DiscardAll
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::RollbackTo(_)
        | Statement::ReleaseSavepoint(_)
        | Statement::DeclareCursor { .. }
        | Statement::FetchCursor { .. }
        | Statement::CloseCursor(_)
        | Statement::Copy(_) => Err(SqlError::Internal(
            "session control statements must be handled by Session".into(),
        )),
    }
}

/// Computes the output schema for a `SELECT` statement without executing it (used by `pgwire` `Describe`).
pub fn describe_select(stmt: &SelectStmt, tx: &mut Transaction) -> Result<Vec<SchemaColumn>> {
    describe_select_with_params(stmt, tx, &[])
}

/// Like [`describe_select`], for a statement with parameters. Only the types of `params` matter.
pub fn describe_select_with_params(
    stmt: &SelectStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<Vec<SchemaColumn>> {
    let logical = bind_select(stmt, tx, params)?;
    Ok(logical.schema().columns.clone())
}

fn command(tag: &str) -> QueryResult {
    QueryResult::Command {
        tag: tag.into(),
        rows_affected: 0,
    }
}

fn text_column(name: &str) -> SchemaColumn {
    SchemaColumn {
        table: None,
        name: name.into(),
        data_type: DataType::Text,
        nullable: false,
    }
}

/// The settings that clients are told when they connect.
pub(crate) const REPORTED_SETTINGS: [(&str, &str); 8] = [
    ("server_version", "16.0 (sable-sql)"),
    ("client_encoding", "UTF8"),
    ("server_encoding", "UTF8"),
    ("DateStyle", "ISO, MDY"),
    ("IntervalStyle", "postgres"),
    ("TimeZone", "UTC"),
    ("integer_datetimes", "on"),
    // Backslashes in strings are ordinary characters. Without this, clients double them.
    ("standard_conforming_strings", "on"),
];

/// Returns the name and value of a setting.
pub(crate) fn setting(name: &str, tx: &Transaction) -> Result<(&'static str, String)> {
    let level = |isolation| match isolation {
        IsolationLevel::SnapshotIsolation => "repeatable read",
        IsolationLevel::Serializable => "serializable",
    };
    let switch = |on| if on { "on" } else { "off" };
    if name.eq_ignore_ascii_case(WORK_MEM) {
        return Ok((WORK_MEM, show_work_mem(tx.work_mem())));
    }
    let defaults = tx.session_defaults();
    let others = [
        ("transaction_isolation", level(tx.isolation())),
        ("transaction_read_only", switch(tx.is_read_only())),
        (DEFAULT_ISOLATION, level(defaults.isolation)),
        (DEFAULT_READ_ONLY, switch(defaults.read_only)),
    ];
    (REPORTED_SETTINGS.iter().chain(&others))
        .find(|(known, _)| name.eq_ignore_ascii_case(known))
        .map(|(known, value)| (*known, (*value).to_owned()))
        .ok_or_else(|| {
            SqlError::UndefinedParameter(format!("unrecognized configuration parameter \"{name}\""))
        })
}

/// Returns whether `stmt` changes tables or their rows.
pub(crate) fn changes_data(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::CreateTable(_)
            | Statement::DropTable { .. }
            | Statement::AlterTable(_)
            | Statement::CreateIndex(_)
            | Statement::DropIndex { .. }
            | Statement::CreateSequence { .. }
            | Statement::AlterSequence { .. }
            | Statement::DropSequence { .. }
    ) || matches!(stmt, Statement::Copy(copy) if match copy {
        CopyStmt::From { .. } => true,
        CopyStmt::To { query, .. } => changes_data(query),
    })
}

pub(crate) fn is_utc_setting(zone: &str) -> bool {
    is_utc(zone)
        || ["DEFAULT", "LOCAL", "0"]
            .iter()
            .any(|z| zone.eq_ignore_ascii_case(z))
}

/// Computes the output schema of any statement, or `None` if it returns no rows.
pub fn describe_statement(
    stmt: &Statement,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<Option<Vec<SchemaColumn>>> {
    let (table, alias, items) = match stmt {
        Statement::Select(s) => return describe_select_with_params(s, tx, params).map(Some),
        Statement::Insert(i) => (&i.table, &i.alias, &i.returning),
        Statement::Update(u) => (&u.table, &u.alias, &u.returning),
        Statement::Delete(d) => (&d.table, &d.alias, &d.returning),
        Statement::ShowTables => return Ok(Some(vec![text_column(TABLES_COLUMN)])),
        Statement::ShowParam(name) => return Ok(Some(vec![text_column(setting(name, tx)?.0)])),
        Statement::Explain { .. } => return Ok(Some(vec![text_column(PLAN_COLUMN)])),
        _ => return Ok(None),
    };
    if items.is_empty() {
        return Ok(None);
    }
    let table = Catalog::get_table(tx, table)?.ok_or_else(|| pg_catalog::undefined_table(table))?;
    let schema = target_schema(&table, alias.as_deref());
    Ok(Some(
        bind_returning(items, &schema, params, tx.started())?
            .1
            .columns,
    ))
}

fn execute_select(
    stmt: &SelectStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    let mut op = open_select(stmt, tx, params)?;
    let columns = op.schema().columns.clone();
    let mut rows = Vec::new();
    while let Some(row) = op.next(tx)? {
        rows.push(row);
    }
    Ok(QueryResult::Rows { columns, rows })
}

/// Like [`execute_select`], for rows that stay on the server for a while.
pub(crate) fn select_rows(
    stmt: &SelectStmt,
    tx: &mut Transaction,
    params: &[Value],
    space: &Space,
) -> Result<(Vec<SchemaColumn>, Spool)> {
    let mut op = open_select(stmt, tx, params)?;
    let columns = op.schema().columns.clone();
    let rows = Spool::fill(space, || {
        tx.check_cancelled()?;
        op.next(tx)
    })?;
    Ok((columns, rows))
}

fn open_select(
    stmt: &SelectStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<Box<dyn Operator>> {
    let plan = plan_physical(optimize(bind_select(stmt, tx, params)?));
    Ok(build_operator(&plan, params))
}

const PLAN_COLUMN: &str = "QUERY PLAN";
const TABLES_COLUMN: &str = "table_name";

fn execute_explain(
    analyze: bool,
    inner: &Statement,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    let Statement::Select(sel) = inner else {
        return Err(SqlError::Parse(
            "EXPLAIN currently supports SELECT statements".into(),
        ));
    };
    let logical = bind_select(sel, tx, params)?;
    let optimized = optimize(logical);
    let physical = plan_physical(optimized);
    let mut lines: Vec<String> = physical.format_plan().lines().map(str::to_string).collect();

    if analyze {
        let start = Instant::now();
        let written = tx.temporary_bytes();
        let mut op = build_operator(&physical, params);
        let mut count = 0u64;
        while op.next(tx)?.is_some() {
            count += 1;
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        lines.push(format!("Execution: rows={count}, time={elapsed_ms:.3} ms"));
        let written = tx.temporary_bytes() - written;
        if written > 0 {
            lines.push(format!("Temporary files: {} kB", written.div_ceil(1024)));
        }
    }

    Ok(QueryResult::Rows {
        columns: vec![text_column(PLAN_COLUMN)],
        rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect(),
    })
}

fn execute_show_tables(tx: &mut Transaction) -> Result<QueryResult> {
    let tables = Catalog::list_tables(tx)?;
    Ok(QueryResult::Rows {
        columns: vec![text_column(TABLES_COLUMN)],
        rows: tables
            .into_iter()
            .map(|t| vec![Value::Text(t.name)])
            .collect(),
    })
}

fn execute_create_table(stmt: &CreateTableStmt, tx: &mut Transaction) -> Result<QueryResult> {
    if stmt.if_not_exists && Catalog::has_relation(tx, &stmt.name)? {
        return Ok(QueryResult::Command {
            tag: "CREATE TABLE".into(),
            rows_affected: 0,
        });
    }

    let mut cols = Vec::with_capacity(stmt.columns.len());
    for c in &stmt.columns {
        cols.push(column_def(tx, None, c)?);
    }

    let mut pk_indices = Vec::with_capacity(stmt.primary_key.len());
    for pk_name in &stmt.primary_key {
        let idx = cols
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(pk_name))
            .ok_or_else(|| SqlError::UndefinedColumn(pk_name.clone()))?;
        pk_indices.push(idx);
    }

    let mut uniq_indices = Vec::with_capacity(stmt.unique_constraints.len());
    for (name, ugroup) in &stmt.unique_constraints {
        let mut group = Vec::with_capacity(ugroup.len());
        for uname in ugroup {
            let idx = cols
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(uname))
                .ok_or_else(|| SqlError::UndefinedColumn(uname.clone()))?;
            group.push(idx);
        }
        uniq_indices.push((name.clone(), group));
    }
    let mut table = Catalog::create_table(tx, stmt.name.clone(), cols, pk_indices, uniq_indices)?;
    for (idx, spec) in stmt.columns.iter().enumerate() {
        if let Some((kind, options)) = &spec.sequence {
            let options = SequenceOptions::changed(None, options)?;
            let sequence = Catalog::new_sequence(tx, &table.name, &spec.name, *kind, options)?;
            if let Some(column) = table.columns.get_mut(idx) {
                column.sequence = Some(sequence);
            }
            // The next one looks for names that are taken.
            Catalog::save_table(tx, &table);
        }
    }
    for spec in &stmt.foreign_keys {
        foreign_keys::add_foreign_key(tx, &mut table, spec)?;
    }
    Catalog::save_table(tx, &table);
    Ok(QueryResult::Command {
        tag: "CREATE TABLE".into(),
        rows_affected: 0,
    })
}

fn execute_drop_tables(
    if_exists: bool,
    names: &[String],
    cascade: bool,
    tx: &mut Transaction,
) -> Result<QueryResult> {
    // Their ids, as they may refer to each other.
    let mut dropped = Vec::with_capacity(names.len());
    let mut found = Vec::with_capacity(names.len());
    for name in names {
        match Catalog::get_table(tx, name)? {
            Some(table) if dropped.contains(&table.id) => {}
            Some(table) => {
                dropped.push(table.id);
                found.push(name);
            }
            None if if_exists => {}
            None => return Err(pg_catalog::undefined_table(name)),
        }
    }
    for name in found {
        drop_table(name, cascade, &dropped, tx)?;
    }
    Ok(command("DROP TABLE"))
}

/// Drops a table. Foreign keys that refer to it go too with `cascade` or in the tables `dropped`.
fn drop_table(name: &str, cascade: bool, dropped: &[u32], tx: &mut Transaction) -> Result<()> {
    // Rows that refer to this table must not be added meanwhile.
    let mut table = get_table_for_write(tx, name)?;
    foreign_keys::release_table(tx, &table, |id| cascade || dropped.contains(&id))?;
    foreign_keys::drop_foreign_keys(tx, &mut table, |_| true)?;
    sequences::drop_owned(tx, &mut table, None, |id| cascade || dropped.contains(&id))?;
    let table = Catalog::drop_table(tx, name)?;

    // Delete all row entries.
    let r_start = table_row_prefix(table.id);
    let r_end = increment_prefix(&r_start);
    tx.guard_range(r_start.clone(), r_end.clone());
    for (k, _) in tx.scan(Some(&r_start), r_end.as_deref())? {
        tx.delete(k);
    }
    // Delete all index entries and unique sentinels.
    for idx in &table.indexes {
        delete_index_storage(tx, table.id, idx.id)?;
    }
    Ok(())
}

fn execute_create_index(stmt: &CreateIndexStmt, tx: &mut Transaction) -> Result<QueryResult> {
    if stmt.if_not_exists && Catalog::has_relation(tx, &stmt.name)? {
        return Ok(command("CREATE INDEX"));
    }
    let idx_name = Catalog::new_name(tx, &stmt.name)?;

    let mut table = Catalog::get_table(tx, &stmt.table)?
        .ok_or_else(|| pg_catalog::undefined_table(&stmt.table))?;
    let mut col_indices = Vec::with_capacity(stmt.columns.len());
    for cname in &stmt.columns {
        let idx = table
            .column_index(cname)
            .ok_or_else(|| SqlError::UndefinedColumn(cname.clone()))?;
        col_indices.push(idx);
    }

    let index_id = Catalog::alloc_index_id(tx)?;
    let new_index = IndexSchema {
        id: index_id,
        name: idx_name,
        columns: col_indices,
        unique: stmt.unique,
        constraint: false,
    };

    fill_index(tx, &mut table, &new_index)?;
    table.indexes.push(new_index);
    Catalog::save_table(tx, &table);

    Ok(QueryResult::Command {
        tag: "CREATE INDEX".into(),
        rows_affected: 0,
    })
}

/// Adds the existing rows of `table` to `index`, and checks that they are unique if need be. The
/// caller saves `table`.
pub(crate) fn fill_index(
    tx: &mut Transaction,
    table: &mut TableSchema,
    index: &IndexSchema,
) -> Result<()> {
    // Backfill existing rows (and enforce UNIQUE before committing index metadata).
    let r_start = table_row_prefix(table.id);
    let r_end = increment_prefix(&r_start);
    // Rows committed after this snapshot would be missing from the index.
    tx.guard_range(r_start.clone(), r_end.clone());
    let existing = tx.scan(Some(&r_start), r_end.as_deref())?;
    for (_, val_bytes) in existing {
        tx.check_cancelled()?;
        let row = decode_row(&val_bytes)?;
        let pk_vals = table.pk_values_from_row(&row)?;
        let idx_vals = table.index_values_from_row(index, &row)?;
        table.nested_keys |= is_nested_key(&idx_vals);
        if index.unique && idx_vals.iter().all(|v| !v.is_null()) {
            let skey = encode_unique_sentinel_key(table.id, index.id, &idx_vals);
            if tx.get(&skey)?.is_some() {
                return Err(SqlError::UniqueViolation(format!(
                    "could not create unique index \"{}\": duplicate key",
                    index.name
                )));
            }
            tx.put(skey, Vec::new());
        }
        let ikey = encode_index_key(table.id, index.id, &idx_vals, &pk_vals);
        tx.put(ikey, Vec::new());
    }
    Ok(())
}

/// `own` is the table that changes, unless it is a new one.
fn column_def(
    tx: &mut Transaction,
    own: Option<&mut TableSchema>,
    spec: &ColumnSpec,
) -> Result<ColumnDef> {
    if !spec.data_type.is_storable() {
        return Err(SqlError::Unsupported(format!(
            "columns of type {} are not supported",
            spec.data_type
        )));
    }
    let mut column = ColumnDef {
        name: spec.name.to_ascii_lowercase(),
        data_type: spec.data_type,
        nullable: spec.nullable,
        unique: spec.unique,
        default: None,
        default_now: None,
        sequence: None,
        default_sequence: None,
    };
    if let Some(expr) = &spec.default {
        set_default(tx, own, &mut column, expr)?;
    }
    Ok(column)
}

/// Gives `column` a default in place of the one that it has.
fn set_default(
    tx: &mut Transaction,
    own: Option<&mut TableSchema>,
    column: &mut ColumnDef,
    expr: &Expr,
) -> Result<()> {
    let data_type = column.data_type;
    if let Some(name) = sequences::default_argument(expr) {
        let name = sequences::default_sequence(tx, own, name, data_type)?;
        (column.default, column.default_now) = (None, None);
        column.default_sequence = Some(name);
    } else {
        (column.default, column.default_now) = column_default(expr, data_type)?;
        column.default_sequence = None;
    }
    Ok(())
}

/// Returns the default that `expr` describes: a constant, or the current time of each insert.
fn column_default(
    expr: &Expr,
    data_type: DataType,
) -> Result<(Option<Value>, Option<CurrentTime>)> {
    let function = match expr {
        Expr::Function { name, args, .. } if args.is_empty() => CurrentTime::from_name(name),
        Expr::Column { table: None, name } => CurrentTime::from_word(name),
        _ => None,
    };
    if let Some(function) = function {
        // Fails now rather than at the first insert if the types do not fit.
        function.value(0).cast_to(data_type)?;
        return Ok((None, Some(function)));
    }
    let bound = Binder::new(None, &[]).assigned(expr, data_type, &Schema::default())?;
    let value = eval_expr(&bound, &[], &[])?.cast_to(data_type)?;
    Ok((Some(value), None))
}

fn execute_alter_table(stmt: &AlterTableStmt, tx: &mut Transaction) -> Result<QueryResult> {
    let done = QueryResult::Command {
        tag: "ALTER TABLE".into(),
        rows_affected: 0,
    };
    if stmt.if_exists && Catalog::get_table(tx, &stmt.name)?.is_none() {
        return Ok(done);
    }
    let mut table = get_table_for_write(tx, &stmt.name)?;
    // Rows committed after this snapshot would keep the old layout.
    let start = table_row_prefix(table.id);
    let end = increment_prefix(&start);
    tx.guard_range(start, end);
    for action in &stmt.actions {
        alter_table(tx, &mut table, action)?;
    }
    Ok(done)
}

pub(crate) fn duplicate_column(name: &str) -> SqlError {
    SqlError::DuplicateColumn(format!("column \"{name}\" already exists"))
}

/// Returns the position of a column that is not hidden.
pub(crate) fn visible_column(table: &TableSchema, name: &str) -> Result<usize> {
    table
        .column_index(name)
        .filter(|&idx| idx < table.visible_column_count())
        .ok_or_else(|| SqlError::UndefinedColumn(name.to_owned()))
}

fn alter_table(tx: &mut Transaction, table: &mut TableSchema, action: &AlterAction) -> Result<()> {
    match action {
        AlterAction::AddColumn {
            if_not_exists,
            column,
        } => {
            if table.column_index(&column.name).is_some() {
                if *if_not_exists {
                    return Ok(());
                }
                return Err(duplicate_column(&column.name));
            }
            add_column(tx, table, column)?;
        }
        AlterAction::DropColumn {
            if_exists,
            name,
            cascade,
        } => {
            let idx = match visible_column(table, name) {
                Err(_) if *if_exists => return Ok(()),
                idx => idx?,
            };
            sequences::drop_owned(tx, table, Some(idx), |_| *cascade)?;
            drop_column(tx, table, idx)?;
        }
        AlterAction::RenameColumn { from, to } => {
            let idx = visible_column(table, from)?;
            if table.column_index(to).is_some_and(|other| other != idx) {
                return Err(duplicate_column(to));
            }
            sequences::rename_owner(tx, table, from, &to.to_ascii_lowercase())?;
            if let Some(column) = table.columns.get_mut(idx) {
                column.name = to.to_ascii_lowercase();
            }
        }
        AlterAction::RenameTable(name) => return Catalog::rename_table(tx, table, name),
        AlterAction::SetDefault { column, default } => {
            let idx = visible_column(table, column)?;
            let kind = (table.columns.get(idx)).and_then(|c| Some(c.sequence.as_ref()?.kind));
            if kind.is_some_and(SequenceKind::is_identity) {
                return Err(SqlError::Parse(format!(
                    "column \"{column}\" is an identity column"
                )));
            }
            if kind.is_some() {
                // The sequence stays without the default.
                sequences::detach(tx, table, idx)?;
            }
            if let Some(mut column) = table.columns.get(idx).cloned() {
                match default {
                    Some(expr) => set_default(tx, Some(&mut *table), &mut column, expr)?,
                    None => {
                        (column.default, column.default_now) = (None, None);
                        column.default_sequence = None;
                    }
                }
                if let Some(slot) = table.columns.get_mut(idx) {
                    *slot = column;
                }
            }
        }
        AlterAction::SetNullable { column, nullable } => {
            let idx = visible_column(table, column)?;
            if *nullable && table.primary_key.contains(&idx) {
                return Err(SqlError::InvalidTableDefinition(format!(
                    "column \"{column}\" is in a primary key"
                )));
            }
            if let Some(column) = table.columns.get_mut(idx) {
                column.nullable = *nullable;
            }
            if !nullable {
                rewrite_rows(tx, table, |_, _| Ok(()))?;
            }
        }
        AlterAction::AddUnique { name, columns } => {
            foreign_keys::add_unique(tx, table, name.as_deref(), columns)?;
        }
        AlterAction::AddForeignKey(spec) => {
            let fk = foreign_keys::add_foreign_key(tx, table, spec)?;
            foreign_keys::check_existing_rows(tx, table, &fk)?;
        }
        AlterAction::DropConstraint { if_exists, name } => {
            let is_named = |other: &str| other.eq_ignore_ascii_case(name);
            let mut unique = table.indexes.iter().filter(|i| i.constraint);
            if table.foreign_keys.iter().any(|fk| is_named(&fk.name)) {
                foreign_keys::drop_foreign_keys(tx, table, |fk| is_named(&fk.name))?;
            } else if let Some(index) = unique.find(|i| is_named(&i.name)).cloned() {
                foreign_keys::check_index_unused(tx, table, &index)?;
                delete_index_storage(tx, table.id, index.id)?;
                table.indexes.retain(|i| i.id != index.id);
                for idx in index.columns.iter().filter(|_| index.columns.len() == 1) {
                    if let Some(column) = table.columns.get_mut(*idx) {
                        column.unique = false;
                    }
                }
            } else if pg_catalog::has_constraint(table, name) {
                return Err(SqlError::Unsupported(
                    "a primary key cannot be dropped".into(),
                ));
            } else if !if_exists {
                return Err(SqlError::UndefinedParameter(format!(
                    "constraint \"{name}\" of relation \"{}\" does not exist",
                    table.name
                )));
            }
        }
    }
    Catalog::save_table(tx, table);
    Ok(())
}

/// Applies `change` to every stored row and checks the result against the columns of `table`.
/// It must not change the primary key or indexed values.
fn rewrite_rows(
    tx: &mut Transaction,
    table: &TableSchema,
    mut change: impl FnMut(&mut Transaction, &mut Vec<Value>) -> Result<()>,
) -> Result<()> {
    let start = table_row_prefix(table.id);
    for (key, bytes) in tx.scan(Some(&start), increment_prefix(&start).as_deref())? {
        tx.check_cancelled()?;
        let mut row = decode_row(&bytes)?;
        change(tx, &mut row)?;
        validate_not_null(table, &row)?;
        let changed = encode_row(&row);
        if changed != bytes {
            tx.put(key, changed);
        }
    }
    Ok(())
}

fn add_column(tx: &mut Transaction, table: &mut TableSchema, spec: &ColumnSpec) -> Result<()> {
    if spec.primary_key {
        return Err(SqlError::Unsupported(
            "a primary key cannot be added to an existing table".into(),
        ));
    }
    let mut column = column_def(tx, Some(&mut *table), spec)?;
    if let Some((kind, options)) = &spec.sequence {
        let options = SequenceOptions::changed(None, options)?;
        let sequence = Catalog::new_sequence(tx, &table.name, &spec.name, *kind, options)?;
        column.sequence = Some(sequence);
    }
    let value = column.default_at(tx.started())?;
    // A hidden row id stays the last column.
    let position = table.visible_column_count();
    let indexed = table.indexes.iter_mut().flat_map(|i| &mut i.columns);
    for idx in table.primary_key.iter_mut().chain(indexed) {
        if *idx >= position {
            *idx += 1;
        }
    }
    table.columns.insert(position, column);
    rewrite_rows(tx, table, |tx, row| {
        let position = position.min(row.len());
        row.insert(position, value.clone());
        fill_defaults(tx, table, row, |idx| idx != position)
    })?;

    if spec.unique {
        let id = Catalog::alloc_index_id(tx)?;
        let index = IndexSchema {
            id,
            name: Catalog::unique_index_name(tx, &table.name, &spec.name, id)?,
            columns: vec![position],
            unique: true,
            constraint: true,
        };
        fill_index(tx, table, &index)?;
        table.indexes.push(index);
    }
    for reference in &spec.references {
        let fk = foreign_keys::add_foreign_key(tx, table, reference)?;
        foreign_keys::check_existing_rows(tx, table, &fk)?;
    }
    Ok(())
}

/// Removes a column and the indexes that contain it.
fn drop_column(tx: &mut Transaction, table: &mut TableSchema, position: usize) -> Result<()> {
    if table.primary_key.contains(&position) {
        return Err(SqlError::Unsupported(
            "a column of the primary key cannot be dropped".into(),
        ));
    }
    if table.visible_column_count() == 1 {
        return Err(SqlError::InvalidTableDefinition(
            "the only column of a table cannot be dropped".into(),
        ));
    }
    for index in &table.indexes {
        if index.columns.contains(&position) {
            foreign_keys::check_index_unused(tx, table, index)?;
        }
    }
    foreign_keys::drop_foreign_keys(tx, table, |fk| fk.columns.contains(&position))?;
    for index in &table.indexes {
        if index.columns.contains(&position) {
            delete_index_storage(tx, table.id, index.id)?;
        }
    }
    table.indexes.retain(|i| !i.columns.contains(&position));
    let indexed = table.indexes.iter_mut().flat_map(|i| &mut i.columns);
    let referring = table.foreign_keys.iter_mut().flat_map(|fk| &mut fk.columns);
    for idx in (table.primary_key.iter_mut().chain(indexed)).chain(referring) {
        if *idx > position {
            *idx -= 1;
        }
    }
    if let Some(sequence) = table.columns.remove(position).sequence {
        tx.delete(sequence.key());
    }
    rewrite_rows(tx, table, |_, row| {
        if position < row.len() {
            row.remove(position);
        }
        Ok(())
    })
}

fn execute_drop_index(if_exists: bool, name: &str, tx: &mut Transaction) -> Result<QueryResult> {
    let Some((mut table, idx)) = Catalog::find_index(tx, name)? else {
        if if_exists {
            return Ok(QueryResult::Command {
                tag: "DROP INDEX".into(),
                rows_affected: 0,
            });
        }
        return Err(SqlError::UndefinedIndex(name.into()));
    };

    foreign_keys::check_index_unused(tx, &table, &idx)?;
    delete_index_storage(tx, table.id, idx.id)?;
    table.indexes.retain(|i| i.id != idx.id);
    Catalog::save_table(tx, &table);

    Ok(QueryResult::Command {
        tag: "DROP INDEX".into(),
        rows_affected: 0,
    })
}

fn delete_index_storage(tx: &mut Transaction, table_id: u32, index_id: u32) -> Result<()> {
    let i_start = index_prefix(table_id, index_id);
    let i_end = increment_prefix(&i_start);
    for (k, _) in tx.scan(Some(&i_start), i_end.as_deref())? {
        tx.delete(k);
    }
    let s_start = unique_sentinel_prefix(table_id, index_id);
    let s_end = increment_prefix(&s_start);
    for (k, _) in tx.scan(Some(&s_start), s_end.as_deref())? {
        tx.delete(k);
    }
    Ok(())
}

/// Loads a table whose rows are about to change. Commit fails if its schema changes
/// first, because the rows would miss entries in an index created meanwhile.
pub(crate) fn get_table_for_write(tx: &mut Transaction, name: &str) -> Result<TableSchema> {
    let key = catalog_table_key(&name.to_ascii_lowercase());
    let mut end = key.clone();
    end.push(0);
    tx.guard_range(key, Some(end));
    Catalog::get_table(tx, name)?.ok_or_else(|| pg_catalog::undefined_table(name))
}

/// Schema of a table that a statement changes, under its alias if it has one.
fn target_schema(table: &TableSchema, alias: Option<&str>) -> Schema {
    table.to_schema(Some(
        &alias.map_or_else(|| table.name.clone(), str::to_ascii_lowercase),
    ))
}

/// Tag and result rows of a statement that changes `affected` rows.
struct ChangeResult {
    exprs: Vec<BoundExpr>,
    columns: Vec<SchemaColumn>,
    rows: Vec<Vec<Value>>,
    affected: u64,
}

impl ChangeResult {
    fn new(items: &[SelectItem], schema: &Schema, params: &[Value], now: i64) -> Result<Self> {
        let (exprs, output, _) = bind_returning(items, schema, params, now)?;
        Ok(Self {
            exprs,
            columns: output.columns,
            rows: Vec::new(),
            affected: 0,
        })
    }

    /// Counts a changed row, of which `RETURNING` sees the values in `row`.
    fn add(&mut self, row: &[Value], params: &[Value]) -> Result<()> {
        self.affected += 1;
        if !self.exprs.is_empty() {
            self.rows.push(
                self.exprs
                    .iter()
                    .map(|e| eval_expr(e, row, params))
                    .collect::<Result<_>>()?,
            );
        }
        Ok(())
    }

    fn finish(self, verb: &str) -> QueryResult {
        let tag = format!("{verb} {}", self.affected);
        if self.exprs.is_empty() {
            return QueryResult::Command {
                tag,
                rows_affected: self.affected,
            };
        }
        QueryResult::Returning {
            tag,
            rows_affected: self.affected,
            columns: self.columns,
            rows: self.rows,
        }
    }
}

/// Binds `column = expr` pairs that change `table`, with `expr` over `schema`.
fn bind_assignments(
    table: &TableSchema,
    assignments: &[(String, Expr)],
    schema: &Schema,
    binder: &mut Binder<'_>,
) -> Result<Assignments> {
    let visible = table.visible_column_count();
    let mut seen = HashSet::new();
    assignments
        .iter()
        .map(|(name, expr)| {
            let col_idx = table
                .column_index(name)
                .filter(|&i| i < visible)
                .ok_or_else(|| SqlError::UndefinedColumn(name.clone()))?;
            if !seen.insert(col_idx) {
                // PostgreSQL has another code here than for a column list.
                return Err(SqlError::Parse(format!(
                    "multiple assignments to same column \"{name}\""
                )));
            }
            let column = table.columns.get(col_idx);
            let value = match (expr, column) {
                (Expr::Default, Some(column)) => {
                    let sequence = column.sequence.as_ref().map(|s| &s.name);
                    match sequence.or(column.default_sequence.as_ref()) {
                        Some(sequence) => next_number(sequence),
                        None => BoundExpr::Literal(column.default_at(binder.now())?),
                    }
                }
                (_, Some(column)) => {
                    check_identity(column)?;
                    binder.assigned(expr, column.data_type, schema)?
                }
                _ => return Err(SqlError::UndefinedColumn(name.clone())),
            };
            Ok((col_idx, value))
        })
        .collect()
}

/// The call that takes the next number of `sequence`.
fn next_number(sequence: &str) -> BoundExpr {
    BoundExpr::Function {
        name: "NEXTVAL".into(),
        args: vec![BoundExpr::Literal(Value::Text(pg_catalog::quote_ident(
            sequence,
        )))],
    }
}

/// Fails if only the sequence of a column may give it a value.
fn check_identity(column: &ColumnDef) -> Result<()> {
    match &column.sequence {
        Some(sequence) if sequence.kind == SequenceKind::Always => Err(SqlError::Other {
            sqlstate: "428C9",
            msg: format!(
                "column \"{}\" is an identity column defined as GENERATED ALWAYS and can only be \
                 set to DEFAULT",
                column.name
            ),
        }),
        _ => Ok(()),
    }
}

/// Numbers the columns of a new row that have a sequence and for which `is_given` is false. All
/// other defaults are in it already.
pub(crate) fn fill_defaults(
    tx: &mut Transaction,
    table: &TableSchema,
    row: &mut [Value],
    is_given: impl Fn(usize) -> bool,
) -> Result<()> {
    for (idx, (column, slot)) in table.columns.iter().zip(row).enumerate() {
        if is_given(idx) {
            continue;
        }
        if let Some(sequence) = &column.sequence {
            *slot = Value::Int64(tx.next_number(sequence)?);
        } else if let Some(name) = &column.default_sequence {
            let sequence = Catalog::get_sequence(tx, name)?
                .ok_or_else(|| SqlError::UndefinedTable(name.clone()))?;
            *slot = Value::Int64(tx.next_number(&sequence)?).cast_to(column.data_type)?;
        }
    }
    Ok(())
}

/// Returns `old_row` with `assigns` applied, which are evaluated over `input`.
fn assign_columns(
    table: &TableSchema,
    old_row: &[Value],
    assigns: &[(usize, BoundExpr)],
    input: &[Value],
    params: &[Value],
    tx: &mut Transaction,
) -> Result<Vec<Value>> {
    let new_row = compute_columns(table, old_row, assigns, input, params, tx)?;
    validate_not_null(table, &new_row)?;
    Ok(new_row)
}

/// Like [`assign_columns`], without checking for `NOT NULL`.
fn compute_columns(
    table: &TableSchema,
    old_row: &[Value],
    assigns: &[(usize, BoundExpr)],
    input: &[Value],
    params: &[Value],
    tx: &mut Transaction,
) -> Result<Vec<Value>> {
    let mut new_row = old_row.to_vec();
    for (col_idx, expr) in assigns {
        let raw_val = eval_expr_in(expr, input, params, tx)?;
        let col_def = table
            .columns
            .get(*col_idx)
            .ok_or_else(|| SqlError::Internal("column index out of bounds".into()))?;
        let val = raw_val.cast_to(col_def.data_type)?;
        if let Some(slot) = new_row.get_mut(*col_idx) {
            *slot = val;
        }
    }
    Ok(new_row)
}

/// A unique key in which `ON CONFLICT` looks for an existing row.
enum Arbiter {
    PrimaryKey,
    Index(IndexSchema),
}

impl Arbiter {
    /// Returns the unique keys of `table` that match `target`.
    fn resolve(table: &TableSchema, target: &ConflictTarget) -> Result<Vec<Self>> {
        let has_key = !table.has_hidden_rowid;
        let unique = table.indexes.iter().filter(|i| i.unique);
        let mut found = Vec::new();
        match target {
            ConflictTarget::Any => {
                found.extend(has_key.then_some(Self::PrimaryKey));
                found.extend(unique.cloned().map(Self::Index));
            }
            ConflictTarget::Constraint(name) => {
                if has_key && name.eq_ignore_ascii_case(&format!("{}_pkey", table.name)) {
                    found.push(Self::PrimaryKey);
                }
                found.extend(
                    unique
                        .filter(|i| i.name.eq_ignore_ascii_case(name))
                        .cloned()
                        .map(Self::Index),
                );
                if found.is_empty() {
                    return Err(SqlError::UndefinedIndex(name.clone()));
                }
            }
            ConflictTarget::Columns(names) => {
                let mut wanted = HashSet::new();
                for name in names {
                    let idx = table
                        .column_index(name)
                        .filter(|&i| i < table.visible_column_count())
                        .ok_or_else(|| SqlError::UndefinedColumn(name.clone()))?;
                    wanted.insert(idx);
                }
                let matches =
                    |cols: &[usize]| cols.iter().copied().collect::<HashSet<_>>() == wanted;
                if has_key && matches(&table.primary_key) {
                    found.push(Self::PrimaryKey);
                }
                found.extend(
                    unique
                        .filter(|i| matches(&i.columns))
                        .cloned()
                        .map(Self::Index),
                );
                if found.is_empty() {
                    return Err(SqlError::InvalidColumnReference(
                        "there is no unique constraint matching the ON CONFLICT specification"
                            .into(),
                    ));
                }
            }
        }
        Ok(found)
    }

    /// Finds the stored row that has the same key as `row`.
    fn find(
        &self,
        tx: &mut Transaction,
        table: &TableSchema,
        row: &[Value],
    ) -> Result<Option<TargetRow>> {
        let pk_vals = match self {
            Self::PrimaryKey => table.pk_values_from_row(row)?,
            Self::Index(index) => {
                let idx_vals = table.index_values_from_row(index, row)?;
                if idx_vals.iter().any(Value::is_null) {
                    return Ok(None);
                }
                let start = encode_index_key(table.id, index.id, &idx_vals, &[]);
                let entries = tx.scan(Some(&start), Some(&end_of_values(&start)))?;
                let Some((key, _)) = entries.first() else {
                    return Ok(None);
                };
                decode_pk_from_index_key(key, index.columns.len(), table.primary_key.len())?
            }
        };
        let key = encode_row_key(table.id, &pk_vals);
        match tx.get(&key)? {
            Some(bytes) => Ok(Some((key, pk_vals, decode_row(&bytes)?))),
            None => Ok(None),
        }
    }
}

/// New values by column position.
type Assignments = Vec<(usize, BoundExpr)>;

/// Bound `ON CONFLICT` clause.
struct ConflictHandler {
    arbiters: Vec<Arbiter>,
    /// Assignments and condition of `DO UPDATE`, over the stored row followed by the new one.
    update: Option<(Assignments, Option<BoundExpr>)>,
    /// Keys of the rows that this statement has written.
    written: HashSet<Vec<u8>>,
    foreign_keys: ForeignKeys,
}

impl ConflictHandler {
    fn new(
        clause: &OnConflict,
        table: &TableSchema,
        schema: &Schema,
        params: &[Value],
        now: i64,
    ) -> Result<Self> {
        let arbiters = Arbiter::resolve(table, &clause.target)?;
        let update = match &clause.update {
            Some(update) => {
                let schema = schema.merge(&table.to_schema(Some("excluded")));
                let mut binder = Binder::without_tables(params, now);
                let assigns = bind_assignments(table, &update.assignments, &schema, &mut binder)?;
                let condition = update
                    .selection
                    .as_ref()
                    .map(|e| bind_expr_at(e, &schema, params, now))
                    .transpose()?;
                Some((assigns, condition))
            }
            None => None,
        };
        Ok(Self {
            arbiters,
            update,
            written: HashSet::new(),
            foreign_keys: ForeignKeys::default(),
        })
    }

    /// Handles `row` if its key is taken. Returns `false` if it can be inserted.
    fn handle(
        &mut self,
        tx: &mut Transaction,
        table: &TableSchema,
        row: &[Value],
        params: &[Value],
        result: &mut ChangeResult,
    ) -> Result<bool> {
        let mut existing = None;
        for arbiter in &self.arbiters {
            existing = arbiter.find(tx, table, row)?;
            if existing.is_some() {
                break;
            }
        }
        let Some(target) = existing else {
            return Ok(false);
        };
        let Some((assigns, condition)) = &self.update else {
            return Ok(true);
        };
        if self.written.contains(&target.0) {
            return Err(SqlError::CardinalityViolation(
                "ON CONFLICT DO UPDATE command cannot affect row a second time".into(),
            ));
        }
        let visible = table.visible_column_count();
        let mut input = target.2.get(..visible).unwrap_or(&target.2).to_vec();
        input.extend_from_slice(row.get(..visible).unwrap_or(row));
        if let Some(condition) = condition
            && eval_expr(condition, &input, params)?.as_bool_opt()? != Some(true)
        {
            return Ok(true);
        }
        let new_row = assign_columns(table, &target.2, assigns, &input, params, tx)?;
        self.foreign_keys.updated(table, &target.2, &new_row)?;
        self.written
            .insert(replace_row(tx, table, target, &new_row)?);
        result.add(new_row.get(..visible).unwrap_or(&new_row), params)?;
        Ok(true)
    }
}

/// Returns the positions of the columns that `names` lists, or of all columns.
pub(crate) fn target_columns(table: &TableSchema, names: Option<&[String]>) -> Result<Vec<usize>> {
    let Some(names) = names else {
        return Ok((0..table.visible_column_count()).collect());
    };
    let mut idxs: Vec<usize> = Vec::with_capacity(names.len());
    for n in names {
        let i = visible_column(table, n)?;
        if idxs.contains(&i) {
            return Err(duplicate_column(n));
        }
        idxs.push(i);
    }
    Ok(idxs)
}

/// Adds `row` to `table`, unless its key is taken. Returns its key and the full stored row.
pub(crate) fn store_new_row(
    tx: &mut Transaction,
    table: &TableSchema,
    mut row: Vec<Value>,
) -> Result<(Vec<u8>, Vec<Value>)> {
    // Assign hidden _rowid if present.
    if table.has_hidden_rowid {
        let rowid = Catalog::next_rowid(tx, table.id)?;
        if let Some(slot) = row.last_mut() {
            *slot = Value::Int64(rowid);
        }
    }

    let pk_vals = table.pk_values_from_row(&row)?;
    let pk_key = encode_row_key(table.id, &pk_vals);
    if tx.get(&pk_key)?.is_some() {
        return Err(SqlError::UniqueViolation(format!(
            "duplicate primary key on table \"{}\"",
            table.name
        )));
    }

    // Maintain secondary indexes & unique sentinels.
    write_indexes(tx, table, &pk_vals, &row)?;
    tx.put(pk_key.clone(), encode_row(&row));
    Ok((pk_key, row))
}

fn execute_insert(
    stmt: &InsertStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    let table = get_table_for_write(tx, &stmt.table)?;
    let visible = table.visible_column_count();
    let schema = target_schema(&table, stmt.alias.as_deref());

    let target_cols = target_columns(&table, stmt.columns.as_deref())?;

    let mut result = ChangeResult::new(&stmt.returning, &schema, params, tx.started())?;
    let mut on_conflict = match &stmt.on_conflict {
        Some(clause) => Some(ConflictHandler::new(
            clause,
            &table,
            &schema,
            params,
            tx.started(),
        )?),
        None => None,
    };

    // All rows are computed before the first one is written, so that queries see the table as
    // it was.
    let check_width = |width: usize| {
        let columns = target_cols.len();
        // Without a column list, the columns at the end may be left out.
        if width == columns || (width < columns && stmt.columns.is_none()) {
            return Ok(());
        }
        Err(SqlError::Parse(format!(
            "INSERT has {columns} target columns but {width} expressions"
        )))
    };
    if let [first, rest @ ..] = stmt.values.as_slice()
        && rest.iter().any(|row| row.len() != first.len())
    {
        return Err(SqlError::Parse(
            "VALUES lists must all be the same length".into(),
        ));
    }
    let empty_schema = Schema::default();
    // Which columns the rows of a query, or of `VALUES` without `DEFAULT`, have values for.
    let may_give = |idx: usize| match table.columns.get(idx) {
        Some(column) if stmt.overriding.is_none() => check_identity(column),
        _ => Ok(()),
    };
    let is_ignored = |idx: usize| {
        let sequence = table.columns.get(idx).and_then(|c| c.sequence.as_ref());
        stmt.overriding == Some(Overriding::User) && sequence.is_some_and(|s| s.kind.is_identity())
    };
    let mut binder = Binder::new(Some(&mut *tx), params);
    binder.with(&stmt.with)?;
    let query = match &stmt.query {
        Some(query) => Some(names_as_text(binder.select(query)?)?),
        None => None,
    };
    let mut values = Vec::with_capacity(stmt.values.len());
    for row_exprs in &stmt.values {
        check_width(row_exprs.len())?;
        let mut bound = Vec::with_capacity(row_exprs.len());
        for (expr, idx) in row_exprs.iter().zip(&target_cols) {
            if *expr != Expr::Default {
                may_give(*idx)?;
                let value = match table.columns.get(*idx) {
                    Some(column) => binder.assigned(expr, column.data_type, &empty_schema)?,
                    None => return Err(SqlError::Internal("column index out of bounds".into())),
                };
                if !is_ignored(*idx) {
                    bound.push((*idx, value));
                }
            }
        }
        values.push(bound);
    }
    drop(binder);
    if let Some(plan) = query {
        check_width(plan.schema().len())?;
        for idx in target_cols.iter().take(plan.schema().len()) {
            may_give(*idx)?;
        }
        let mut op = build_operator(&plan_physical(optimize(plan)), params);
        while let Some(row) = op.next(tx)? {
            tx.check_cancelled()?;
            let row = row.into_iter().map(BoundExpr::Literal);
            let assigns = target_cols.iter().copied().zip(row);
            values.push(assigns.filter(|(idx, _)| !is_ignored(*idx)).collect());
        }
    }

    let defaults: Vec<Value> = table
        .columns
        .iter()
        .map(|c| c.default_at(tx.started()))
        .collect::<Result<_>>()?;
    let rows = values
        .into_iter()
        .map(|assigns| {
            tx.check_cancelled()?;
            let mut row = compute_columns(&table, &defaults, &assigns, &[], params, tx)?;
            fill_defaults(tx, &table, &mut row, |idx| {
                assigns.iter().any(|(given, _)| *given == idx)
            })?;
            Ok(row)
        })
        .collect::<Result<Vec<_>>>()?;

    let mut foreign_keys = ForeignKeys::default();
    for row in rows {
        tx.check_cancelled()?;
        // Enforce NOT NULL constraints.
        validate_not_null(&table, row.get(..visible).unwrap_or(&row))?;

        if let Some(handler) = &mut on_conflict
            && handler.handle(tx, &table, &row, params, &mut result)?
        {
            continue;
        }

        let (pk_key, row) = store_new_row(tx, &table, row)?;
        foreign_keys.inserted(&table, &row)?;
        if let Some(handler) = &mut on_conflict {
            handler.written.insert(pk_key);
        }
        result.add(row.get(..visible).unwrap_or(&row), params)?;
    }

    foreign_keys.finish(tx)?;
    if let Some(handler) = on_conflict {
        handler.foreign_keys.finish(tx)?;
    }
    Ok(result.finish("INSERT 0"))
}

/// A row about to be changed, as `(row key, primary key values, full stored row)`.
pub(crate) type TargetRow = (Vec<u8>, Vec<Value>, Vec<Value>);

/// Finds the rows of `table` matching `predicate`, through the primary key or an index if
/// possible.
///
/// All of them are read before the caller changes any. Otherwise a row that an update moves
/// ahead in the scanned index would be visited again (the Halloween Problem).
fn collect_targets(
    tx: &mut Transaction,
    table: &TableSchema,
    schema: Schema,
    predicate: Option<BoundExpr>,
    params: &[Value],
) -> Result<Vec<TargetRow>> {
    let plan = plan_physical(optimize(LogicalPlan::Scan {
        table: table.clone(),
        alias: table.name.clone(),
        filter: predicate.clone(),
        projection: None,
        schema,
    }));

    let mut rows = match plan {
        PhysicalPlan::EmptyRelation { .. } => Vec::new(),
        PhysicalPlan::PkPointScan { pk_values, .. } => {
            let key = encode_row_key(table.id, &pk_values);
            tx.get(&key)?
                .map(|bytes| (key, bytes))
                .into_iter()
                .collect()
        }
        PhysicalPlan::PkRangeScan {
            start_key, end_key, ..
        } => tx.scan(Some(&start_key), end_key.as_deref())?,
        PhysicalPlan::IndexScan {
            index,
            start_key,
            end_key,
            ..
        } => {
            let mut rows = Vec::new();
            for (ikey, _) in tx.scan(Some(&start_key), end_key.as_deref())? {
                let pk_vals =
                    decode_pk_from_index_key(&ikey, index.columns.len(), table.primary_key.len())?;
                let key = encode_row_key(table.id, &pk_vals);
                if let Some(bytes) = tx.get(&key)? {
                    rows.push((key, bytes));
                }
            }
            rows
        }
        _ => {
            let start = table_row_prefix(table.id);
            tx.scan(Some(&start), increment_prefix(&start).as_deref())?
        }
    };
    // Change rows in the same order whatever the access path, since the order decides whether
    // an update such as `id = id - 1` runs into a key that is still taken.
    rows.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));

    let visible = table.visible_column_count();
    let mut targets = Vec::new();
    for (key, bytes) in rows {
        tx.check_cancelled()?;
        let row = decode_row(&bytes)?;
        // The access path only narrows the search, so the whole predicate is checked.
        if let Some(pred) = &predicate
            && eval_expr_in(pred, row.get(..visible).unwrap_or(&row), params, tx)?.as_bool_opt()?
                != Some(true)
        {
            continue;
        }
        targets.push((key, table.pk_values_from_row(&row)?, row));
    }
    Ok(targets)
}

/// Replaces a stored row by `new_row`, maintaining the indexes. Returns its new key.
pub(crate) fn replace_row(
    tx: &mut Transaction,
    table: &TableSchema,
    (old_pk_key, old_pk_vals, old_row): TargetRow,
    new_row: &[Value],
) -> Result<Vec<u8>> {
    let new_pk_vals = table.pk_values_from_row(new_row)?;
    let new_pk_key = encode_row_key(table.id, &new_pk_vals);

    // Remove old indexes first so self-updates to the same unique value succeed.
    delete_indexes(tx, table, &old_pk_vals, &old_row)?;
    if new_pk_key != old_pk_key {
        tx.delete(old_pk_key);
        if tx.get(&new_pk_key)?.is_some() {
            return Err(SqlError::UniqueViolation(format!(
                "duplicate primary key on table \"{}\"",
                table.name
            )));
        }
    }

    write_indexes(tx, table, &new_pk_vals, new_row)?;
    tx.put(new_pk_key.clone(), encode_row(new_row));
    Ok(new_pk_key)
}

fn execute_update(
    stmt: &UpdateStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    let table = get_table_for_write(tx, &stmt.table)?;
    let visible = table.visible_column_count();
    let schema = target_schema(&table, stmt.alias.as_deref());

    let mut binder = Binder::new(Some(&mut *tx), params);
    binder.with(&stmt.with)?;
    let bound_where = match &stmt.selection {
        Some(expr) => Some(binder.expr(expr, &schema)?),
        None => None,
    };
    let assigns = bind_assignments(&table, &stmt.assignments, &schema, &mut binder)?;
    drop(binder);
    let mut result = ChangeResult::new(&stmt.returning, &schema, params, tx.started())?;

    // As with INSERT, subqueries must not see the changes of this statement.
    let mut changes = Vec::new();
    for target in collect_targets(tx, &table, schema, bound_where, params)? {
        tx.check_cancelled()?;
        let old_row = &target.2;
        let input = old_row.get(..visible).unwrap_or(old_row);
        let new_row = assign_columns(&table, old_row, &assigns, input, params, tx)?;
        changes.push((target, new_row));
    }
    let mut foreign_keys = ForeignKeys::default();
    for (target, new_row) in changes {
        tx.check_cancelled()?;
        foreign_keys.updated(&table, &target.2, &new_row)?;
        replace_row(tx, &table, target, &new_row)?;
        result.add(new_row.get(..visible).unwrap_or(&new_row), params)?;
    }
    foreign_keys.finish(tx)?;
    Ok(result.finish("UPDATE"))
}

fn execute_delete(
    stmt: &DeleteStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    let table = get_table_for_write(tx, &stmt.table)?;
    let visible = table.visible_column_count();
    let schema = target_schema(&table, stmt.alias.as_deref());

    let mut binder = Binder::new(Some(&mut *tx), params);
    binder.with(&stmt.with)?;
    let bound_where = match &stmt.selection {
        Some(expr) => Some(binder.expr(expr, &schema)?),
        None => None,
    };
    drop(binder);
    let mut result = ChangeResult::new(&stmt.returning, &schema, params, tx.started())?;

    let mut foreign_keys = ForeignKeys::default();
    for target in collect_targets(tx, &table, schema, bound_where, params)? {
        tx.check_cancelled()?;
        let row = &target.2;
        foreign_keys.deleted(&table, row)?;
        result.add(row.get(..visible).unwrap_or(row), params)?;
        remove_row(tx, &table, target)?;
    }
    foreign_keys.finish(tx)?;
    Ok(result.finish("DELETE"))
}

/// Removes a stored row and its entries in the indexes.
pub(crate) fn remove_row(
    tx: &mut Transaction,
    table: &TableSchema,
    (key, pk_vals, row): TargetRow,
) -> Result<()> {
    delete_indexes(tx, table, &pk_vals, &row)?;
    tx.delete(key);
    Ok(())
}

pub(crate) fn validate_not_null(table: &TableSchema, row: &[Value]) -> Result<()> {
    for (col, val) in table.columns.iter().zip(row.iter()) {
        if !col.nullable && val.is_null() {
            return Err(SqlError::NotNullViolation(format!(
                "column \"{}\" of relation \"{}\"",
                col.name, table.name
            )));
        }
    }
    Ok(())
}

/// Adds a row to the indexes. Its own key is written right after.
fn write_indexes(
    tx: &mut Transaction,
    table: &TableSchema,
    pk_vals: &[Value],
    row: &[Value],
) -> Result<()> {
    let mut has_nested = is_nested_key(pk_vals);
    for idx in &table.indexes {
        let idx_vals = table.index_values_from_row(idx, row)?;
        has_nested |= is_nested_key(&idx_vals);
        if idx.unique && idx_vals.iter().all(|v| !v.is_null()) {
            let skey = encode_unique_sentinel_key(table.id, idx.id, &idx_vals);
            if tx.get(&skey)?.is_some() {
                return Err(SqlError::UniqueViolation(format!(
                    "duplicate value in unique index \"{}\"",
                    idx.name
                )));
            }
            tx.put(skey, Vec::new());
        }
        let ikey = encode_index_key(table.id, idx.id, &idx_vals, pk_vals);
        tx.put(ikey, Vec::new());
    }
    if has_nested && !table.nested_keys {
        Catalog::mark_nested_keys(tx, &table.name)?;
    }
    Ok(())
}

fn delete_indexes(
    tx: &mut Transaction,
    table: &TableSchema,
    pk_vals: &[Value],
    row: &[Value],
) -> Result<()> {
    for idx in &table.indexes {
        let idx_vals = table.index_values_from_row(idx, row)?;
        if idx.unique && idx_vals.iter().all(|v| !v.is_null()) {
            let skey = encode_unique_sentinel_key(table.id, idx.id, &idx_vals);
            tx.delete(skey);
        }
        let ikey = encode_index_key(table.id, idx.id, &idx_vals, pk_vals);
        tx.delete(ikey);
    }
    Ok(())
}
