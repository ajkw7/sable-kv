use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::{Arc, PoisonError};

use crate::catalog::{IndexSchema, TableSchema};
use crate::encoding::{
    decode_pk_from_index_key, decode_row, encode_row_key, increment_prefix, table_row_prefix,
};
use crate::error::Result;
use crate::exec::aggregate::HashAggregateExec;
use crate::exec::expr::{Inputs, eval_with};
use crate::exec::join::{HashJoinExec, NestedLoopJoinExec};
use crate::exec::spill::{Distinct, Rows, RowsReader, SeenRows, Sorted, Sorter};
use crate::mvcc::{RangeScan, Transaction};
use crate::pg_catalog::SystemTable;
use crate::planner::logical::{BoundExpr, BoundOrderBy, SharedRows};
use crate::planner::optimizer::fold_expr;
use crate::planner::physical::{PhysicalPlan, choose_scan_plan};
use crate::types::{Schema, Value, compare};

/// Pull-based Volcano execution operator.
pub trait Operator {
    fn schema(&self) -> &Schema;
    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>>;
}

/// Builds an executable Volcano operator tree from a [`PhysicalPlan`].
pub fn build_operator(plan: &PhysicalPlan, params: &[Value]) -> Box<dyn Operator> {
    let inputs = Inputs {
        params: params.into(),
        outer: Arc::new([]),
    };
    build_with(plan, &inputs)
}

pub(crate) fn build_with(plan: &PhysicalPlan, inputs: &Inputs) -> Box<dyn Operator> {
    let params = inputs.clone();
    match plan {
        PhysicalPlan::LateScan {
            table,
            alias,
            filter,
            schema,
        } => {
            let filter = fold_expr(filter.rewrite(&|e| match e {
                BoundExpr::Outer { slot, .. } => {
                    inputs.outer.get(*slot).cloned().map(BoundExpr::Literal)
                }
                _ => None,
            }));
            let scan = choose_scan_plan(table.clone(), alias.clone(), Some(filter), schema.clone());
            build_with(&scan, inputs)
        }
        PhysicalPlan::SeqScan {
            table,
            filter,
            schema,
            ..
        } => {
            let start = table_row_prefix(table.id);
            let end = increment_prefix(&start);
            Box::new(SeqScanExec {
                visible_cols: table.visible_column_count(),
                start_key: start,
                end_key: end,
                filter: filter.clone(),
                params,
                schema: schema.clone(),
                scan: None,
            })
        }
        PhysicalPlan::PkPointScan {
            table,
            pk_values,
            residual_filter,
            schema,
            ..
        } => Box::new(PkPointScanExec {
            key: encode_row_key(table.id, pk_values),
            visible_cols: table.visible_column_count(),
            filter: residual_filter.clone(),
            params,
            schema: schema.clone(),
            done: false,
        }),
        PhysicalPlan::PkRangeScan {
            table,
            start_key,
            end_key,
            residual_filter,
            schema,
            ..
        } => Box::new(SeqScanExec {
            visible_cols: table.visible_column_count(),
            start_key: start_key.clone(),
            end_key: end_key.clone(),
            filter: residual_filter.clone(),
            params,
            schema: schema.clone(),
            scan: None,
        }),
        PhysicalPlan::IndexScan {
            table,
            index,
            start_key,
            end_key,
            residual_filter,
            schema,
            ..
        } => Box::new(IndexScanExec {
            table: table.clone(),
            index: index.clone(),
            start_key: start_key.clone(),
            end_key: end_key.clone(),
            filter: residual_filter.clone(),
            params,
            schema: schema.clone(),
            scan: None,
        }),
        PhysicalPlan::SystemScan { table, schema, .. } => Box::new(SystemScanExec {
            table,
            rows: None,
            schema: schema.clone(),
        }),
        PhysicalPlan::Unnest {
            input,
            sets,
            schema,
        } => Box::new(UnnestExec {
            input: build_with(input, &params),
            sets: sets.clone(),
            rows: Vec::new().into_iter(),
            schema: schema.clone(),
        }),
        PhysicalPlan::EmptyRelation {
            produce_one_row,
            schema,
        } => Box::new(EmptyRelationExec {
            remaining: *produce_one_row,
            schema: schema.clone(),
        }),
        PhysicalPlan::Filter {
            input,
            predicate,
            schema,
        } => Box::new(FilterExec {
            input: build_with(input, &params),
            predicate: predicate.clone(),
            params,
            schema: schema.clone(),
        }),
        PhysicalPlan::Sort { .. } | PhysicalPlan::Project { .. } => build_first(plan, inputs, None),
        PhysicalPlan::HashJoin {
            left,
            right,
            join_type,
            left_keys,
            right_keys,
            residual_on,
            schema,
        } => Box::new(HashJoinExec::new(
            [build_with(left, &params), build_with(right, &params)],
            *join_type,
            [left_keys.clone(), right_keys.clone()],
            residual_on.clone(),
            params,
            schema.clone(),
        )),
        PhysicalPlan::NestedLoopJoin {
            left,
            right,
            join_type,
            on,
            schema,
        } => Box::new(NestedLoopJoinExec::new(
            [build_with(left, &params), build_with(right, &params)],
            *join_type,
            on.clone(),
            params,
            schema.clone(),
        )),
        PhysicalPlan::HashAggregate {
            input,
            group_by,
            aggs,
            schema,
        } => Box::new(HashAggregateExec::new(
            build_with(input, &params),
            group_by.clone(),
            aggs.clone(),
            params,
            schema.clone(),
        )),
        PhysicalPlan::Distinct { input, schema } => Box::new(DistinctExec {
            input: build_with(input, &params),
            distinct: None,
            rest: None,
            schema: schema.clone(),
        }),
        PhysicalPlan::LimitOffset {
            input,
            limit,
            offset,
            schema,
        } => Box::new(LimitOffsetExec {
            input: build_first(input, &params, limit.and_then(|n| n.checked_add(*offset))),
            limit: *limit,
            offset: *offset,
            skipped: 0,
            emitted: 0,
            schema: schema.clone(),
        }),
        PhysicalPlan::Union { inputs, schema } => Box::new(UnionExec {
            inputs: inputs.iter().map(|i| build_with(i, &params)).collect(),
            pos: 0,
            schema: schema.clone(),
        }),
        PhysicalPlan::Recursive {
            base,
            step,
            working,
            all,
            schema,
        } => Box::new(RecursiveExec {
            base: build_with(base, &params),
            first_round: None,
            step: (**step).clone(),
            working: Arc::clone(&working.0),
            params,
            is_distinct: !all,
            seen: None,
            round: None,
            reader: None,
            schema: schema.clone(),
        }),
        PhysicalPlan::WorkingScan { working, schema } => Box::new(WorkingScanExec {
            working: Arc::clone(&working.0),
            rows: None,
            reader: RowsReader::default(),
            schema: schema.clone(),
        }),
    }
}

/// Like [`build_with`], if only the first `limit` rows are needed. Then a sort does not have to
/// keep the others.
fn build_first(plan: &PhysicalPlan, inputs: &Inputs, limit: Option<usize>) -> Box<dyn Operator> {
    match plan {
        PhysicalPlan::Sort {
            input,
            order_by,
            schema,
        } => Box::new(SortExec {
            input: build_with(input, inputs),
            order_by: order_by.clone(),
            limit,
            params: inputs.clone(),
            schema: schema.clone(),
            sorted: None,
        }),
        PhysicalPlan::Project {
            input,
            exprs,
            schema,
        } => Box::new(ProjectExec {
            input: build_first(input, inputs, limit),
            exprs: exprs.clone(),
            params: inputs.clone(),
            schema: schema.clone(),
        }),
        _ => build_with(plan, inputs),
    }
}

struct SeqScanExec {
    visible_cols: usize,
    start_key: Vec<u8>,
    end_key: Option<Vec<u8>>,
    filter: Option<BoundExpr>,
    params: Inputs,
    schema: Schema,
    scan: Option<RangeScan>,
}

impl Operator for SeqScanExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        let scan = match &mut self.scan {
            Some(scan) => scan,
            None => (self.scan).insert(tx.start_scan(&self.start_key, self.end_key.as_deref())?),
        };
        while let Some((_, bytes)) = tx.scan_next(scan)? {
            tx.check_cancelled()?;
            let mut row = decode_row(&bytes)?;
            row.truncate(self.visible_cols);
            if let Some(ref pred) = self.filter
                && eval_with(pred, &row, &self.params, tx)?.as_bool_opt()? != Some(true)
            {
                continue;
            }
            return Ok(Some(row));
        }
        Ok(None)
    }
}

struct PkPointScanExec {
    key: Vec<u8>,
    visible_cols: usize,
    filter: Option<BoundExpr>,
    params: Inputs,
    schema: Schema,
    done: bool,
}

impl Operator for PkPointScanExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let Some(bytes) = tx.get(&self.key)? else {
            return Ok(None);
        };
        let mut row = decode_row(&bytes)?;
        row.truncate(self.visible_cols);
        if let Some(ref pred) = self.filter
            && eval_with(pred, &row, &self.params, tx)?.as_bool_opt()? != Some(true)
        {
            return Ok(None);
        }
        Ok(Some(row))
    }
}

struct IndexScanExec {
    table: TableSchema,
    index: IndexSchema,
    start_key: Vec<u8>,
    end_key: Option<Vec<u8>>,
    filter: Option<BoundExpr>,
    params: Inputs,
    schema: Schema,
    scan: Option<RangeScan>,
}

impl Operator for IndexScanExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        let scan = match &mut self.scan {
            Some(scan) => scan,
            None => (self.scan).insert(tx.start_scan(&self.start_key, self.end_key.as_deref())?),
        };
        while let Some((ikey, _)) = tx.scan_next(scan)? {
            tx.check_cancelled()?;
            let pk_vals = decode_pk_from_index_key(
                &ikey,
                self.index.columns.len(),
                self.table.primary_key.len(),
            )?;
            let Some(bytes) = tx.get(&encode_row_key(self.table.id, &pk_vals))? else {
                continue;
            };
            let mut row = decode_row(&bytes)?;
            row.truncate(self.table.visible_column_count());
            if let Some(ref pred) = self.filter
                && eval_with(pred, &row, &self.params, tx)?.as_bool_opt()? != Some(true)
            {
                continue;
            }
            return Ok(Some(row));
        }
        Ok(None)
    }
}

struct SystemScanExec {
    table: &'static SystemTable,
    rows: Option<std::vec::IntoIter<Vec<Value>>>,
    schema: Schema,
}

impl Operator for SystemScanExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        tx.check_cancelled()?;
        let rows = match &mut self.rows {
            Some(rows) => rows,
            None => self.rows.insert((self.table.rows)(tx)?.into_iter()),
        };
        Ok(rows.next())
    }
}

struct UnnestExec {
    input: Box<dyn Operator>,
    sets: Vec<usize>,
    /// What is left of the rows made from the current one of `input`.
    rows: std::vec::IntoIter<Vec<Value>>,
    schema: Schema,
}

impl Operator for UnnestExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        loop {
            tx.check_cancelled()?;
            if let Some(row) = self.rows.next() {
                return Ok(Some(row));
            }
            let Some(row) = self.input.next(tx)? else {
                return Ok(None);
            };
            let mut rows: Vec<Vec<Value>> = Vec::new();
            let mut blank = row.clone();
            for &idx in &self.sets {
                if let Some(value) = blank.get_mut(idx) {
                    *value = Value::Null;
                }
            }
            for &idx in &self.sets {
                let Some(Value::Array(array)) = row.get(idx).cloned() else {
                    continue;
                };
                for (number, item) in array.into_items().into_iter().enumerate() {
                    if number == rows.len() {
                        rows.push(blank.clone());
                    }
                    if let Some(slot) = rows.get_mut(number).and_then(|r| r.get_mut(idx)) {
                        *slot = item;
                    }
                }
            }
            self.rows = rows.into_iter();
        }
    }
}

struct EmptyRelationExec {
    remaining: bool,
    schema: Schema,
}

impl Operator for EmptyRelationExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, _tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if self.remaining {
            self.remaining = false;
            Ok(Some(Vec::new()))
        } else {
            Ok(None)
        }
    }
}

struct FilterExec {
    input: Box<dyn Operator>,
    predicate: BoundExpr,
    params: Inputs,
    schema: Schema,
}

impl Operator for FilterExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        while let Some(row) = self.input.next(tx)? {
            if eval_with(&self.predicate, &row, &self.params, tx)?.as_bool_opt()? == Some(true) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

struct ProjectExec {
    input: Box<dyn Operator>,
    exprs: Vec<BoundExpr>,
    params: Inputs,
    schema: Schema,
}

impl Operator for ProjectExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        let Some(row) = self.input.next(tx)? else {
            return Ok(None);
        };
        let mut out = Vec::with_capacity(self.exprs.len());
        for expr in &self.exprs {
            out.push(eval_with(expr, &row, &self.params, tx)?);
        }
        Ok(Some(out))
    }
}

struct DistinctExec {
    input: Box<dyn Operator>,
    distinct: Option<Distinct>,
    /// The rows that are only known to be new once all were read.
    rest: Option<Sorted>,
    schema: Schema,
}

impl Operator for DistinctExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        let rest = if let Some(rest) = &mut self.rest {
            rest
        } else {
            let mut distinct =
                (self.distinct.take()).unwrap_or_else(|| Distinct::new(tx.workspace()));
            while let Some(row) = self.input.next(tx)? {
                if let Some(row) = distinct.add(row)? {
                    self.distinct = Some(distinct);
                    return Ok(Some(row));
                }
            }
            self.rest.insert(distinct.finish()?)
        };
        let mut row = rest.next()?;
        // Its number.
        row.as_mut().map(Vec::pop);
        Ok(row)
    }
}

struct SortExec {
    input: Box<dyn Operator>,
    order_by: Vec<BoundOrderBy>,
    /// How many rows are needed.
    limit: Option<usize>,
    params: Inputs,
    schema: Schema,
    /// Each row stands after the values that it is ordered by.
    sorted: Option<Sorted>,
}

impl Operator for SortExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        let sorted = if let Some(sorted) = &mut self.sorted {
            sorted
        } else {
            let specs = self.order_by.clone();
            let order = Box::new(move |a: &[Value], b: &[Value]| compare_order_keys(&specs, a, b));
            let mut sorter = Sorter::new(tx.workspace(), order).with_limit(self.limit);
            while let Some(row) = self.input.next(tx)? {
                let mut keyed = Vec::with_capacity(self.order_by.len() + row.len());
                for ob in &self.order_by {
                    keyed.push(eval_with(&ob.expr, &row, &self.params, tx)?);
                }
                keyed.extend(row);
                sorter.push(keyed)?;
            }
            self.sorted.insert(sorter.finish()?)
        };
        let mut row = sorted.next()?;
        if let Some(row) = &mut row {
            row.drain(..self.order_by.len());
        }
        Ok(row)
    }
}

/// Compares the values of the `ORDER BY` items `specs` for two rows.
pub(super) fn compare_order_keys(specs: &[BoundOrderBy], ka: &[Value], kb: &[Value]) -> Ordering {
    for (i, ob) in specs.iter().enumerate() {
        let va = ka.get(i).unwrap_or(&Value::Null);
        let vb = kb.get(i).unwrap_or(&Value::Null);
        let ord = match (va.is_null(), vb.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) if ob.nulls_first => Ordering::Less,
            (true, false) => Ordering::Greater,
            (false, true) if ob.nulls_first => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                let c = compare(va, vb);
                if ob.asc { c } else { c.reverse() }
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

struct LimitOffsetExec {
    input: Box<dyn Operator>,
    limit: Option<usize>,
    offset: usize,
    skipped: usize,
    emitted: usize,
    schema: Schema,
}

impl Operator for LimitOffsetExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if let Some(lim) = self.limit
            && self.emitted >= lim
        {
            return Ok(None);
        }
        while self.skipped < self.offset {
            if self.input.next(tx)?.is_none() {
                return Ok(None);
            }
            self.skipped += 1;
        }
        let next = self.input.next(tx)?;
        if next.is_some() {
            self.emitted += 1;
        }
        Ok(next)
    }
}

struct UnionExec {
    inputs: Vec<Box<dyn Operator>>,
    pos: usize,
    schema: Schema,
}

impl Operator for UnionExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        while let Some(input) = self.inputs.get_mut(self.pos) {
            if let Some(row) = input.next(tx)? {
                return Ok(Some(row));
            }
            self.pos += 1;
        }
        Ok(None)
    }
}

/// Runs each round only when its rows are asked for, so that a `LIMIT` also ends a recursion
/// that never would by itself.
struct RecursiveExec {
    base: Box<dyn Operator>,
    /// The rows of `base` so far, until there are no more.
    first_round: Option<Rows>,
    step: PhysicalPlan,
    working: SharedRows,
    params: Inputs,
    is_distinct: bool,
    /// Rows returned so far, if duplicates are to be left out.
    seen: Option<SeenRows>,
    round: Option<Arc<Rows>>,
    /// The rows of the current round that were returned, unless that is all of them.
    reader: Option<RowsReader>,
    schema: Schema,
}

impl RecursiveExec {
    fn is_new(&mut self, row: &[Value]) -> Result<bool> {
        match &mut self.seen {
            Some(seen) => seen.add(row),
            None => Ok(true),
        }
    }

    fn set_working(&self, rows: Option<Arc<Rows>>) {
        *self.working.lock().unwrap_or_else(PoisonError::into_inner) = rows;
    }
}

impl Operator for RecursiveExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if self.round.is_none() {
            let mut first = match self.first_round.take() {
                Some(rows) => rows,
                None => {
                    self.seen = self.is_distinct.then(|| SeenRows::new(tx.workspace()));
                    Rows::new(tx.workspace())
                }
            };
            while let Some(row) = self.base.next(tx)? {
                if self.is_new(&row)? {
                    first.push(row.clone())?;
                    self.first_round = Some(first);
                    return Ok(Some(row));
                }
            }
            first.finish()?;
            self.round = Some(Arc::new(first));
        }
        while let Some(round) = &self.round {
            if let Some(reader) = &mut self.reader {
                if let Some(row) = reader.next(round)? {
                    return Ok(Some(row.into_owned()));
                }
                self.reader = None;
            }
            if round.len() == 0 {
                break;
            }
            // Runs to its end at once: another use of the same query may overwrite the rows.
            self.set_working(Some(Arc::clone(round)));
            let mut step = build_with(&self.step, &self.params);
            let mut next = Rows::new(tx.workspace());
            while let Some(row) = step.next(tx)? {
                tx.check_cancelled()?;
                if self.is_new(&row)? {
                    next.push(row)?;
                }
            }
            next.finish()?;
            self.set_working(None);
            self.round = Some(Arc::new(next));
            self.reader = Some(RowsReader::default());
        }
        Ok(None)
    }
}

struct WorkingScanExec {
    working: SharedRows,
    rows: Option<Arc<Rows>>,
    reader: RowsReader,
    schema: Schema,
}

impl Operator for WorkingScanExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        tx.check_cancelled()?;
        if self.rows.is_none() {
            (self.rows).clone_from(&self.working.lock().unwrap_or_else(PoisonError::into_inner));
        }
        let Some(rows) = &self.rows else {
            return Ok(None);
        };
        Ok(self.reader.next(rows)?.map(Cow::into_owned))
    }
}
