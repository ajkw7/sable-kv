use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::catalog::{IndexSchema, TableSchema};
use crate::encoding::{
    decode_pk_from_index_key, decode_row, encode_row_key, increment_prefix, table_row_prefix,
};
use crate::error::Result;
use crate::exec::expr::eval_expr;
use crate::mvcc::Transaction;
use crate::planner::logical::{AggFunc, BoundAgg, BoundExpr, BoundOrderBy};
use crate::planner::physical::PhysicalPlan;
use crate::sql::ast::JoinType;
use crate::types::{KeyValue, Schema, Value};

/// Pull-based Volcano execution operator.
pub trait Operator {
    fn schema(&self) -> &Schema;
    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>>;
}

/// Builds an executable Volcano operator tree from a [`PhysicalPlan`].
pub fn build_operator(plan: &PhysicalPlan, params: &[Value]) -> Box<dyn Operator> {
    let params = params.to_vec();
    match plan {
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
                rows: None,
                pos: 0,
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
            rows: None,
            pos: 0,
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
            rows: None,
            pos: 0,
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
            input: build_operator(input, &params),
            predicate: predicate.clone(),
            params,
            schema: schema.clone(),
        }),
        PhysicalPlan::Project {
            input,
            exprs,
            schema,
        } => Box::new(ProjectExec {
            input: build_operator(input, &params),
            exprs: exprs.clone(),
            params,
            schema: schema.clone(),
        }),
        PhysicalPlan::HashJoin {
            left,
            right,
            join_type,
            left_keys,
            right_keys,
            residual_on,
            schema,
        } => Box::new(HashJoinExec {
            left: build_operator(left, &params),
            right: build_operator(right, &params),
            join_type: *join_type,
            left_keys: left_keys.clone(),
            right_keys: right_keys.clone(),
            residual_on: residual_on.clone(),
            params,
            schema: schema.clone(),
            output: None,
            pos: 0,
        }),
        PhysicalPlan::NestedLoopJoin {
            left,
            right,
            join_type,
            on,
            schema,
        } => Box::new(NestedLoopJoinExec {
            left: build_operator(left, &params),
            right: build_operator(right, &params),
            join_type: *join_type,
            on: on.clone(),
            params,
            schema: schema.clone(),
            output: None,
            pos: 0,
        }),
        PhysicalPlan::HashAggregate {
            input,
            group_by,
            aggs,
            schema,
        } => Box::new(HashAggregateExec {
            input: build_operator(input, &params),
            group_by: group_by.clone(),
            aggs: aggs.clone(),
            params,
            schema: schema.clone(),
            output: None,
            pos: 0,
        }),
        PhysicalPlan::Distinct { input, schema } => Box::new(DistinctExec {
            input: build_operator(input, &params),
            seen: HashSet::new(),
            schema: schema.clone(),
        }),
        PhysicalPlan::Sort {
            input,
            order_by,
            schema,
        } => Box::new(SortExec {
            input: build_operator(input, &params),
            order_by: order_by.clone(),
            params,
            schema: schema.clone(),
            sorted: None,
            pos: 0,
        }),
        PhysicalPlan::LimitOffset {
            input,
            limit,
            offset,
            schema,
        } => Box::new(LimitOffsetExec {
            input: build_operator(input, &params),
            limit: *limit,
            offset: *offset,
            skipped: 0,
            emitted: 0,
            schema: schema.clone(),
        }),
    }
}

struct SeqScanExec {
    visible_cols: usize,
    start_key: Vec<u8>,
    end_key: Option<Vec<u8>>,
    filter: Option<BoundExpr>,
    params: Vec<Value>,
    schema: Schema,
    rows: Option<Vec<Vec<Value>>>,
    pos: usize,
}

impl Operator for SeqScanExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if self.rows.is_none() {
            let pairs = tx.scan(Some(&self.start_key), self.end_key.as_deref())?;
            let mut decoded = Vec::with_capacity(pairs.len());
            for (_, v) in pairs {
                let mut row = decode_row(&v)?;
                row.truncate(self.visible_cols);
                decoded.push(row);
            }
            self.rows = Some(decoded);
        }
        while let Some(row) = self.rows.as_ref().and_then(|r| r.get(self.pos)).cloned() {
            self.pos += 1;
            if let Some(ref pred) = self.filter
                && eval_expr(pred, &row, &self.params)?.as_bool_opt()? != Some(true)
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
    params: Vec<Value>,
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
            && eval_expr(pred, &row, &self.params)?.as_bool_opt()? != Some(true)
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
    params: Vec<Value>,
    schema: Schema,
    rows: Option<Vec<Vec<Value>>>,
    pos: usize,
}

impl Operator for IndexScanExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if self.rows.is_none() {
            let pairs = tx.scan(Some(&self.start_key), self.end_key.as_deref())?;
            let visible = self.table.visible_column_count();
            let mut fetched = Vec::with_capacity(pairs.len());
            for (ikey, _) in pairs {
                let pk_vals = decode_pk_from_index_key(
                    &ikey,
                    self.index.columns.len(),
                    self.table.primary_key.len(),
                )?;
                let row_key = encode_row_key(self.table.id, &pk_vals);
                if let Some(bytes) = tx.get(&row_key)? {
                    let mut row = decode_row(&bytes)?;
                    row.truncate(visible);
                    fetched.push(row);
                }
            }
            self.rows = Some(fetched);
        }
        while let Some(row) = self.rows.as_ref().and_then(|r| r.get(self.pos)).cloned() {
            self.pos += 1;
            if let Some(ref pred) = self.filter
                && eval_expr(pred, &row, &self.params)?.as_bool_opt()? != Some(true)
            {
                continue;
            }
            return Ok(Some(row));
        }
        Ok(None)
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
    params: Vec<Value>,
    schema: Schema,
}

impl Operator for FilterExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        while let Some(row) = self.input.next(tx)? {
            if eval_expr(&self.predicate, &row, &self.params)?.as_bool_opt()? == Some(true) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

struct ProjectExec {
    input: Box<dyn Operator>,
    exprs: Vec<BoundExpr>,
    params: Vec<Value>,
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
            out.push(eval_expr(expr, &row, &self.params)?);
        }
        Ok(Some(out))
    }
}

struct HashJoinExec {
    left: Box<dyn Operator>,
    right: Box<dyn Operator>,
    join_type: JoinType,
    left_keys: Vec<BoundExpr>,
    right_keys: Vec<BoundExpr>,
    residual_on: Option<BoundExpr>,
    params: Vec<Value>,
    schema: Schema,
    output: Option<Vec<Vec<Value>>>,
    pos: usize,
}

impl Operator for HashJoinExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if self.output.is_none() {
            let mut left_rows = Vec::new();
            while let Some(r) = self.left.next(tx)? {
                left_rows.push(r);
            }
            let mut right_rows = Vec::new();
            while let Some(r) = self.right.next(tx)? {
                right_rows.push(r);
            }
            let left_width = self.left.schema().len();
            let right_width = self.right.schema().len();

            // Build hash table on the right side (storing index so RIGHT JOIN tracks matches).
            let mut table: HashMap<Vec<KeyValue>, Vec<usize>> = HashMap::new();
            for (ridx, rrow) in right_rows.iter().enumerate() {
                if let Some(key) = eval_join_key(&self.right_keys, rrow, &self.params)? {
                    table.entry(key).or_default().push(ridx);
                }
            }

            let mut right_matched = vec![false; right_rows.len()];
            let mut out = Vec::new();

            for lrow in &left_rows {
                let mut matched = false;
                if let Some(lkey) = eval_join_key(&self.left_keys, lrow, &self.params)?
                    && let Some(matches) = table.get(&lkey)
                {
                    for &ridx in matches {
                        if let Some(rrow) = right_rows.get(ridx) {
                            let mut combined = Vec::with_capacity(left_width + right_width);
                            combined.extend(lrow.iter().cloned());
                            combined.extend(rrow.iter().cloned());
                            let ok = match &self.residual_on {
                                Some(on) => {
                                    eval_expr(on, &combined, &self.params)?.as_bool_opt()?
                                        == Some(true)
                                }
                                None => true,
                            };
                            if ok {
                                matched = true;
                                if let Some(flag) = right_matched.get_mut(ridx) {
                                    *flag = true;
                                }
                                out.push(combined);
                            }
                        }
                    }
                }
                if !matched && self.join_type == JoinType::Left {
                    let mut combined = Vec::with_capacity(left_width + right_width);
                    combined.extend(lrow.iter().cloned());
                    combined.extend(std::iter::repeat_n(Value::Null, right_width));
                    out.push(combined);
                }
            }

            if self.join_type == JoinType::Right {
                for (ridx, rrow) in right_rows.into_iter().enumerate() {
                    if !right_matched.get(ridx).copied().unwrap_or(false) {
                        let mut combined = Vec::with_capacity(left_width + right_width);
                        combined.extend(std::iter::repeat_n(Value::Null, left_width));
                        combined.extend(rrow);
                        out.push(combined);
                    }
                }
            }

            self.output = Some(out);
        }

        let row = self.output.as_ref().and_then(|o| o.get(self.pos)).cloned();
        if row.is_some() {
            self.pos += 1;
        }
        Ok(row)
    }
}

fn eval_join_key(
    keys: &[BoundExpr],
    row: &[Value],
    params: &[Value],
) -> Result<Option<Vec<KeyValue>>> {
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        let v = eval_expr(k, row, params)?;
        if v.is_null() {
            return Ok(None);
        }
        out.push(KeyValue(v));
    }
    Ok(Some(out))
}

struct NestedLoopJoinExec {
    left: Box<dyn Operator>,
    right: Box<dyn Operator>,
    join_type: JoinType,
    on: Option<BoundExpr>,
    params: Vec<Value>,
    schema: Schema,
    output: Option<Vec<Vec<Value>>>,
    pos: usize,
}

impl Operator for NestedLoopJoinExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if self.output.is_none() {
            let mut left_rows = Vec::new();
            while let Some(r) = self.left.next(tx)? {
                left_rows.push(r);
            }
            let mut right_rows = Vec::new();
            while let Some(r) = self.right.next(tx)? {
                right_rows.push(r);
            }
            let left_width = self.left.schema().len();
            let right_width = self.right.schema().len();
            let mut right_matched = vec![false; right_rows.len()];
            let mut out = Vec::new();

            for lrow in &left_rows {
                let mut matched = false;
                for (ridx, rrow) in right_rows.iter().enumerate() {
                    let mut combined = Vec::with_capacity(left_width + right_width);
                    combined.extend(lrow.iter().cloned());
                    combined.extend(rrow.iter().cloned());
                    let ok = match &self.on {
                        Some(on) => {
                            eval_expr(on, &combined, &self.params)?.as_bool_opt()? == Some(true)
                        }
                        None => true,
                    };
                    if ok {
                        matched = true;
                        if let Some(flag) = right_matched.get_mut(ridx) {
                            *flag = true;
                        }
                        out.push(combined);
                    }
                }
                if !matched && self.join_type == JoinType::Left {
                    let mut combined = Vec::with_capacity(left_width + right_width);
                    combined.extend(lrow.iter().cloned());
                    combined.extend(std::iter::repeat_n(Value::Null, right_width));
                    out.push(combined);
                }
            }

            if self.join_type == JoinType::Right {
                for (ridx, rrow) in right_rows.into_iter().enumerate() {
                    if !right_matched.get(ridx).copied().unwrap_or(false) {
                        let mut combined = Vec::with_capacity(left_width + right_width);
                        combined.extend(std::iter::repeat_n(Value::Null, left_width));
                        combined.extend(rrow);
                        out.push(combined);
                    }
                }
            }

            self.output = Some(out);
        }

        let row = self.output.as_ref().and_then(|o| o.get(self.pos)).cloned();
        if row.is_some() {
            self.pos += 1;
        }
        Ok(row)
    }
}

struct AggState {
    count: u64,
    sum_int: i64,
    sum_float: f64,
    is_float: bool,
    has_value: bool,
    min: Option<Value>,
    max: Option<Value>,
    seen: Option<HashSet<KeyValue>>,
}

impl AggState {
    fn new(distinct: bool) -> Self {
        Self {
            count: 0,
            sum_int: 0,
            sum_float: 0.0,
            is_float: false,
            has_value: false,
            min: None,
            max: None,
            seen: if distinct {
                Some(HashSet::new())
            } else {
                None
            },
        }
    }

    fn accumulate(&mut self, func: AggFunc, val: Option<Value>) -> Result<()> {
        if func == AggFunc::Count {
            match val {
                None => self.count += 1, // COUNT(*)
                Some(Value::Null) => {}
                Some(v) => {
                    if let Some(ref mut seen) = self.seen
                        && !seen.insert(KeyValue(v))
                    {
                        return Ok(());
                    }
                    self.count += 1;
                }
            }
            return Ok(());
        }

        let Some(v) = val else { return Ok(()) };
        if v.is_null() {
            return Ok(());
        }
        if let Some(ref mut seen) = self.seen
            && !seen.insert(KeyValue(v.clone()))
        {
            return Ok(());
        }

        self.has_value = true;
        self.count += 1;
        match func {
            AggFunc::Sum | AggFunc::Avg => match v {
                Value::Int64(n) => {
                    if self.is_float {
                        self.sum_float += n as f64;
                    } else if let Some(s) = self.sum_int.checked_add(n) {
                        self.sum_int = s;
                    } else {
                        self.is_float = true;
                        self.sum_float = self.sum_int as f64 + n as f64;
                    }
                }
                Value::Float64(f) => {
                    if !self.is_float {
                        self.is_float = true;
                        self.sum_float = self.sum_int as f64;
                    }
                    self.sum_float += f;
                }
                _ => {
                    let f = match v.cast_to(crate::types::DataType::Float64)? {
                        Value::Float64(x) => x,
                        _ => 0.0,
                    };
                    if !self.is_float {
                        self.is_float = true;
                        self.sum_float = self.sum_int as f64;
                    }
                    self.sum_float += f;
                }
            },
            AggFunc::Min => {
                let replace = match &self.min {
                    None => true,
                    Some(cur) => KeyValue(v.clone()) < KeyValue(cur.clone()),
                };
                if replace {
                    self.min = Some(v);
                }
            }
            AggFunc::Max => {
                let replace = match &self.max {
                    None => true,
                    Some(cur) => KeyValue(v.clone()) > KeyValue(cur.clone()),
                };
                if replace {
                    self.max = Some(v);
                }
            }
            AggFunc::Count => {}
        }
        Ok(())
    }

    fn finalize(self, func: AggFunc) -> Value {
        match func {
            AggFunc::Count => Value::Int64(self.count as i64),
            AggFunc::Sum => {
                if !self.has_value {
                    Value::Null
                } else if self.is_float {
                    Value::Float64(self.sum_float)
                } else {
                    Value::Int64(self.sum_int)
                }
            }
            AggFunc::Avg => {
                if !self.has_value || self.count == 0 {
                    Value::Null
                } else {
                    let total = if self.is_float {
                        self.sum_float
                    } else {
                        self.sum_int as f64
                    };
                    Value::Float64(total / self.count as f64)
                }
            }
            AggFunc::Min => self.min.unwrap_or(Value::Null),
            AggFunc::Max => self.max.unwrap_or(Value::Null),
        }
    }
}

struct HashAggregateExec {
    input: Box<dyn Operator>,
    group_by: Vec<BoundExpr>,
    aggs: Vec<BoundAgg>,
    params: Vec<Value>,
    schema: Schema,
    output: Option<Vec<Vec<Value>>>,
    pos: usize,
}

impl Operator for HashAggregateExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if self.output.is_none() {
            let mut groups: HashMap<Vec<KeyValue>, Vec<AggState>> = HashMap::new();
            let mut order: Vec<Vec<KeyValue>> = Vec::new();

            while let Some(row) = self.input.next(tx)? {
                let mut key = Vec::with_capacity(self.group_by.len());
                for gb in &self.group_by {
                    key.push(KeyValue(eval_expr(gb, &row, &self.params)?));
                }
                let entry = groups.entry(key.clone()).or_insert_with(|| {
                    order.push(key);
                    self.aggs
                        .iter()
                        .map(|a| AggState::new(a.distinct))
                        .collect()
                });
                for (agg, state) in self.aggs.iter().zip(entry.iter_mut()) {
                    let val = match &agg.arg {
                        Some(expr) => Some(eval_expr(expr, &row, &self.params)?),
                        None => None,
                    };
                    state.accumulate(agg.func, val)?;
                }
            }

            // Global aggregate (no GROUP BY) emits one row even on empty input.
            let mut out = Vec::new();
            if order.is_empty() && self.group_by.is_empty() {
                let mut row = Vec::with_capacity(self.aggs.len());
                for agg in &self.aggs {
                    row.push(AggState::new(agg.distinct).finalize(agg.func));
                }
                out.push(row);
            } else {
                for key in order {
                    if let Some(states) = groups.remove(&key) {
                        let mut row = Vec::with_capacity(key.len() + states.len());
                        for kv in key {
                            row.push(kv.0);
                        }
                        for (agg, state) in self.aggs.iter().zip(states) {
                            row.push(state.finalize(agg.func));
                        }
                        out.push(row);
                    }
                }
            }
            self.output = Some(out);
        }

        let row = self.output.as_ref().and_then(|o| o.get(self.pos)).cloned();
        if row.is_some() {
            self.pos += 1;
        }
        Ok(row)
    }
}

struct DistinctExec {
    input: Box<dyn Operator>,
    seen: HashSet<Vec<KeyValue>>,
    schema: Schema,
}

impl Operator for DistinctExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        while let Some(row) = self.input.next(tx)? {
            let key: Vec<KeyValue> = row.iter().cloned().map(KeyValue).collect();
            if self.seen.insert(key) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

struct SortExec {
    input: Box<dyn Operator>,
    order_by: Vec<BoundOrderBy>,
    params: Vec<Value>,
    schema: Schema,
    sorted: Option<Vec<Vec<Value>>>,
    pos: usize,
}

impl Operator for SortExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        if self.sorted.is_none() {
            let mut items = Vec::new();
            while let Some(row) = self.input.next(tx)? {
                let mut keys = Vec::with_capacity(self.order_by.len());
                for ob in &self.order_by {
                    keys.push(eval_expr(&ob.expr, &row, &self.params)?);
                }
                items.push((keys, row));
            }
            let specs = &self.order_by;
            items.sort_by(|(ka, _), (kb, _)| {
                for (i, ob) in specs.iter().enumerate() {
                    let va = ka.get(i).unwrap_or(&Value::Null);
                    let vb = kb.get(i).unwrap_or(&Value::Null);
                    let ord = match (va.is_null(), vb.is_null()) {
                        (true, true) => Ordering::Equal,
                        (true, false) => {
                            if ob.nulls_first {
                                Ordering::Less
                            } else {
                                Ordering::Greater
                            }
                        }
                        (false, true) => {
                            if ob.nulls_first {
                                Ordering::Greater
                            } else {
                                Ordering::Less
                            }
                        }
                        (false, false) => {
                            let c = KeyValue(va.clone()).cmp(&KeyValue(vb.clone()));
                            if ob.asc { c } else { c.reverse() }
                        }
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            self.sorted = Some(items.into_iter().map(|(_, r)| r).collect());
        }

        let row = self.sorted.as_ref().and_then(|s| s.get(self.pos)).cloned();
        if row.is_some() {
            self.pos += 1;
        }
        Ok(row)
    }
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

