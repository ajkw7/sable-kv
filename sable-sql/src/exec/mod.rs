pub mod expr;
pub mod operator;

use std::time::Instant;

use crate::catalog::{Catalog, IndexSchema, TableSchema};
use crate::encoding::{
    decode_row, encode_index_key, encode_row, encode_row_key, encode_unique_sentinel_key,
    increment_prefix, index_prefix, table_row_prefix, unique_sentinel_prefix,
};
use crate::error::{Result, SqlError};
use crate::exec::expr::eval_expr;
use crate::exec::operator::build_operator;
use crate::mvcc::Transaction;
use crate::planner::logical::{bind_expr, bind_select};
use crate::planner::optimizer::optimize;
use crate::planner::physical::plan_physical;
use crate::sql::ast::{
    CreateIndexStmt, CreateTableStmt, DeleteStmt, InsertStmt, SelectStmt, Statement, UpdateStmt,
};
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
}

/// Executes a non-session-control SQL statement inside `tx`.
pub fn execute_statement(
    stmt: &Statement,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    match stmt {
        Statement::Select(s) => execute_select(s, tx, params),
        Statement::Insert(i) => execute_insert(i, tx, params),
        Statement::Update(u) => execute_update(u, tx, params),
        Statement::Delete(d) => execute_delete(d, tx, params),
        Statement::CreateTable(ct) => execute_create_table(ct, tx),
        Statement::DropTable { if_exists, name } => execute_drop_table(*if_exists, name, tx),
        Statement::CreateIndex(ci) => execute_create_index(ci, tx),
        Statement::DropIndex { if_exists, name } => execute_drop_index(*if_exists, name, tx),
        Statement::Explain { analyze, inner } => execute_explain(*analyze, inner, tx, params),
        Statement::ShowTables => execute_show_tables(tx),
        Statement::SetParam { .. } => Ok(QueryResult::Command {
            tag: "SET".into(),
            rows_affected: 0,
        }),
        Statement::Begin { .. }
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::RollbackTo(_)
        | Statement::ReleaseSavepoint(_) => Err(SqlError::Internal(
            "transaction control statements must be handled by Session".into(),
        )),
    }
}

/// Computes the output schema for a `SELECT` statement without executing it (used by `pgwire` `Describe`).
pub fn describe_select(stmt: &SelectStmt, tx: &mut Transaction) -> Result<Vec<SchemaColumn>> {
    let logical = bind_select(stmt, tx, &[])?;
    Ok(logical.schema().columns.clone())
}

fn execute_select(
    stmt: &SelectStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    let logical = bind_select(stmt, tx, params)?;
    let optimized = optimize(logical);
    let physical = plan_physical(optimized);
    let mut op = build_operator(&physical, params);
    let columns = op.schema().columns.clone();
    let mut rows = Vec::new();
    while let Some(row) = op.next(tx)? {
        rows.push(row);
    }
    Ok(QueryResult::Rows { columns, rows })
}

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
    let mut lines: Vec<String> = physical
        .format_plan()
        .lines()
        .map(str::to_string)
        .collect();

    if analyze {
        let start = Instant::now();
        let mut op = build_operator(&physical, params);
        let mut count = 0u64;
        while op.next(tx)?.is_some() {
            count += 1;
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        lines.push(format!("Execution: rows={count}, time={elapsed_ms:.3} ms"));
    }

    Ok(QueryResult::Rows {
        columns: vec![SchemaColumn {
            table: None,
            name: "QUERY PLAN".into(),
            data_type: DataType::Text,
            nullable: false,
        }],
        rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect(),
    })
}

fn execute_show_tables(tx: &mut Transaction) -> Result<QueryResult> {
    let tables = Catalog::list_tables(tx)?;
    Ok(QueryResult::Rows {
        columns: vec![SchemaColumn {
            table: None,
            name: "table_name".into(),
            data_type: DataType::Text,
            nullable: false,
        }],
        rows: tables
            .into_iter()
            .map(|t| vec![Value::Text(t.name)])
            .collect(),
    })
}

fn execute_create_table(stmt: &CreateTableStmt, tx: &mut Transaction) -> Result<QueryResult> {
    if stmt.if_not_exists && Catalog::get_table(tx, &stmt.name)?.is_some() {
        return Ok(QueryResult::Command {
            tag: "CREATE TABLE".into(),
            rows_affected: 0,
        });
    }

    let mut cols = Vec::with_capacity(stmt.columns.len());
    for c in &stmt.columns {
        let default = match &c.default {
            Some(expr) => {
                let bound = bind_expr(expr, &Schema::default(), &[])?;
                Some(eval_expr(&bound, &[], &[])?.cast_to(c.data_type)?)
            }
            None => None,
        };
        cols.push(ColumnDef {
            name: c.name.to_ascii_lowercase(),
            data_type: c.data_type,
            nullable: c.nullable,
            unique: c.unique,
            default,
        });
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
    for ugroup in &stmt.unique_constraints {
        let mut group = Vec::with_capacity(ugroup.len());
        for uname in ugroup {
            let idx = cols
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(uname))
                .ok_or_else(|| SqlError::UndefinedColumn(uname.clone()))?;
            group.push(idx);
        }
        uniq_indices.push(group);
    }

    Catalog::create_table(tx, stmt.name.clone(), cols, pk_indices, uniq_indices)?;
    Ok(QueryResult::Command {
        tag: "CREATE TABLE".into(),
        rows_affected: 0,
    })
}

fn execute_drop_table(if_exists: bool, name: &str, tx: &mut Transaction) -> Result<QueryResult> {
    if if_exists && Catalog::get_table(tx, name)?.is_none() {
        return Ok(QueryResult::Command {
            tag: "DROP TABLE".into(),
            rows_affected: 0,
        });
    }
    let table = Catalog::drop_table(tx, name)?;

    // Delete all row entries.
    let r_start = table_row_prefix(table.id);
    let r_end = increment_prefix(&r_start);
    for (k, _) in tx.scan(Some(&r_start), r_end.as_deref())? {
        tx.delete(k);
    }
    // Delete all index entries and unique sentinels.
    for idx in &table.indexes {
        delete_index_storage(tx, table.id, idx.id)?;
    }

    Ok(QueryResult::Command {
        tag: "DROP TABLE".into(),
        rows_affected: 0,
    })
}

fn execute_create_index(stmt: &CreateIndexStmt, tx: &mut Transaction) -> Result<QueryResult> {
    let idx_name = stmt.name.to_ascii_lowercase();
    if Catalog::find_index(tx, &idx_name)?.is_some() {
        if stmt.if_not_exists {
            return Ok(QueryResult::Command {
                tag: "CREATE INDEX".into(),
                rows_affected: 0,
            });
        }
        return Err(SqlError::DuplicateIndex(idx_name));
    }

    let mut table = Catalog::get_table(tx, &stmt.table)?
        .ok_or_else(|| SqlError::UndefinedTable(stmt.table.clone()))?;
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
    };

    // Backfill existing rows (and enforce UNIQUE before committing index metadata).
    let r_start = table_row_prefix(table.id);
    let r_end = increment_prefix(&r_start);
    let existing = tx.scan(Some(&r_start), r_end.as_deref())?;
    for (_, val_bytes) in existing {
        let row = decode_row(&val_bytes)?;
        let pk_vals = table.pk_values_from_row(&row)?;
        let idx_vals = table.index_values_from_row(&new_index, &row)?;
        if new_index.unique && idx_vals.iter().all(|v| !v.is_null()) {
            let skey = encode_unique_sentinel_key(table.id, new_index.id, &idx_vals);
            if tx.get(&skey)?.is_some() {
                return Err(SqlError::UniqueViolation(format!(
                    "could not create unique index \"{}\": duplicate key",
                    new_index.name
                )));
            }
            tx.put(skey, Vec::new());
        }
        let ikey = encode_index_key(table.id, new_index.id, &idx_vals, &pk_vals);
        tx.put(ikey, Vec::new());
    }

    table.indexes.push(new_index);
    Catalog::save_table(tx, &table);

    Ok(QueryResult::Command {
        tag: "CREATE INDEX".into(),
        rows_affected: 0,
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

fn execute_insert(
    stmt: &InsertStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    let table = Catalog::get_table(tx, &stmt.table)?
        .ok_or_else(|| SqlError::UndefinedTable(stmt.table.clone()))?;
    let visible = table.visible_column_count();

    let target_cols: Vec<usize> = match &stmt.columns {
        Some(names) => {
            let mut idxs = Vec::with_capacity(names.len());
            for n in names {
                let i = table
                    .column_index(n)
                    .filter(|&i| i < visible)
                    .ok_or_else(|| SqlError::UndefinedColumn(n.clone()))?;
                idxs.push(i);
            }
            idxs
        }
        None => (0..visible).collect(),
    };

    let empty_schema = Schema::default();
    let mut inserted = 0u64;

    for row_exprs in &stmt.values {
        if row_exprs.len() != target_cols.len() {
            return Err(SqlError::InvalidValue(format!(
                "INSERT has {} target columns but {} expressions",
                target_cols.len(),
                row_exprs.len()
            )));
        }

        let mut row: Vec<Value> = table
            .columns
            .iter()
            .map(|c| c.default.clone().unwrap_or(Value::Null))
            .collect();

        for (&col_idx, expr) in target_cols.iter().zip(row_exprs.iter()) {
            let bound = bind_expr(expr, &empty_schema, params)?;
            let raw_val = eval_expr(&bound, &[], params)?;
            let col_def = table.columns.get(col_idx).ok_or_else(|| {
                SqlError::Internal("column index out of bounds".into())
            })?;
            let val = raw_val.cast_to(col_def.data_type)?;
            if let Some(slot) = row.get_mut(col_idx) {
                *slot = val;
            }
        }

        // Assign hidden _rowid if present.
        if table.has_hidden_rowid {
            let rowid = Catalog::next_rowid(tx, table.id)?;
            if let Some(slot) = row.last_mut() {
                *slot = Value::Int64(rowid);
            }
        }

        // Enforce NOT NULL constraints.
        validate_not_null(&table, &row)?;

        let pk_vals = table.pk_values_from_row(&row)?;
        let pk_key = encode_row_key(table.id, &pk_vals);
        if tx.get(&pk_key)?.is_some() {
            return Err(SqlError::UniqueViolation(format!(
                "duplicate primary key on table \"{}\"",
                table.name
            )));
        }

        // Maintain secondary indexes & unique sentinels.
        write_indexes(tx, &table, &pk_vals, &row)?;
        tx.put(pk_key, encode_row(&row));
        inserted += 1;
    }

    Ok(QueryResult::Command {
        tag: format!("INSERT 0 {inserted}"),
        rows_affected: inserted,
    })
}

fn execute_update(
    stmt: &UpdateStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    let table = Catalog::get_table(tx, &stmt.table)?
        .ok_or_else(|| SqlError::UndefinedTable(stmt.table.clone()))?;
    let visible = table.visible_column_count();
    let alias = stmt.alias.as_deref().unwrap_or(&table.name);
    let schema = table.to_schema(Some(alias));

    let bound_where = match &stmt.selection {
        Some(expr) => Some(bind_expr(expr, &schema, params)?),
        None => None,
    };

    let mut bound_assigns = Vec::with_capacity(stmt.assignments.len());
    for (col_name, expr) in &stmt.assignments {
        let col_idx = table
            .column_index(col_name)
            .filter(|&i| i < visible)
            .ok_or_else(|| SqlError::UndefinedColumn(col_name.clone()))?;
        let bexpr = bind_expr(expr, &schema, params)?;
        bound_assigns.push((col_idx, bexpr));
    }

    // Materialize matching rows first to prevent the Halloween Problem.
    let start = table_row_prefix(table.id);
    let end = increment_prefix(&start);
    let all_rows = tx.scan(Some(&start), end.as_deref())?;
    let mut targets: Vec<(Vec<u8>, Vec<Value>, Vec<Value>)> = Vec::new();
    for (old_key, val_bytes) in all_rows {
        let old_row = decode_row(&val_bytes)?;
        let vis_row = old_row.get(..visible).unwrap_or(&old_row);
        if let Some(ref pred) = bound_where
            && eval_expr(pred, vis_row, params)?.as_bool_opt()? != Some(true)
        {
            continue;
        }
        let old_pk = table.pk_values_from_row(&old_row)?;
        targets.push((old_key, old_pk, old_row));
    }

    let mut updated = 0u64;
    for (old_pk_key, old_pk_vals, old_row) in targets {
        let vis_old = old_row.get(..visible).unwrap_or(&old_row);
        let mut new_row = old_row.clone();
        for (col_idx, bexpr) in &bound_assigns {
            let raw_val = eval_expr(bexpr, vis_old, params)?;
            let col_def = table
                .columns
                .get(*col_idx)
                .ok_or_else(|| SqlError::Internal("column index out of bounds".into()))?;
            let val = raw_val.cast_to(col_def.data_type)?;
            if let Some(slot) = new_row.get_mut(*col_idx) {
                *slot = val;
            }
        }

        validate_not_null(&table, &new_row)?;

        let new_pk_vals = table.pk_values_from_row(&new_row)?;
        let new_pk_key = encode_row_key(table.id, &new_pk_vals);

        // Remove old indexes first so self-updates to the same unique value succeed.
        delete_indexes(tx, &table, &old_pk_vals, &old_row)?;
        if new_pk_key != old_pk_key {
            tx.delete(old_pk_key);
            if tx.get(&new_pk_key)?.is_some() {
                return Err(SqlError::UniqueViolation(format!(
                    "duplicate primary key on table \"{}\"",
                    table.name
                )));
            }
        }

        write_indexes(tx, &table, &new_pk_vals, &new_row)?;
        tx.put(new_pk_key, encode_row(&new_row));
        updated += 1;
    }

    Ok(QueryResult::Command {
        tag: format!("UPDATE {updated}"),
        rows_affected: updated,
    })
}

fn execute_delete(
    stmt: &DeleteStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<QueryResult> {
    let table = Catalog::get_table(tx, &stmt.table)?
        .ok_or_else(|| SqlError::UndefinedTable(stmt.table.clone()))?;
    let visible = table.visible_column_count();
    let alias = stmt.alias.as_deref().unwrap_or(&table.name);
    let schema = table.to_schema(Some(alias));

    let bound_where = match &stmt.selection {
        Some(expr) => Some(bind_expr(expr, &schema, params)?),
        None => None,
    };

    let start = table_row_prefix(table.id);
    let end = increment_prefix(&start);
    let all_rows = tx.scan(Some(&start), end.as_deref())?;
    let mut targets = Vec::new();
    for (pk_key, val_bytes) in all_rows {
        let row = decode_row(&val_bytes)?;
        let vis_row = row.get(..visible).unwrap_or(&row);
        if let Some(ref pred) = bound_where
            && eval_expr(pred, vis_row, params)?.as_bool_opt()? != Some(true)
        {
            continue;
        }
        let pk_vals = table.pk_values_from_row(&row)?;
        targets.push((pk_key, pk_vals, row));
    }

    let deleted = targets.len() as u64;
    for (pk_key, pk_vals, row) in targets {
        delete_indexes(tx, &table, &pk_vals, &row)?;
        tx.delete(pk_key);
    }

    Ok(QueryResult::Command {
        tag: format!("DELETE {deleted}"),
        rows_affected: deleted,
    })
}

fn validate_not_null(table: &TableSchema, row: &[Value]) -> Result<()> {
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

fn write_indexes(
    tx: &mut Transaction,
    table: &TableSchema,
    pk_vals: &[Value],
    row: &[Value],
) -> Result<()> {
    for idx in &table.indexes {
        let idx_vals = table.index_values_from_row(idx, row)?;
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

