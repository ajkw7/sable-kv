use std::collections::BTreeSet;
use std::fmt::Write;

use crate::catalog::{IndexSchema, TableSchema};
use crate::encoding::{
    encode_memcomparable_tuple, encode_memcomparable_value, end_of_values, index_prefix,
    table_row_prefix,
};
use crate::pg_catalog::SystemTable;
use crate::planner::logical::{BoundAgg, BoundExpr, BoundOrderBy, LogicalPlan, WorkingTable};
use crate::planner::optimizer::{combine_conjuncts, split_conjuncts};
use crate::sql::ast::{BinaryOp, JoinType};
use crate::types::{DataType, Schema, Value};

/// Physical execution plan selected by the optimizer.
#[derive(Debug, Clone)]
pub enum PhysicalPlan {
    SeqScan {
        table: TableSchema,
        alias: String,
        filter: Option<BoundExpr>,
        schema: Schema,
    },
    PkPointScan {
        table: TableSchema,
        alias: String,
        pk_values: Vec<Value>,
        residual_filter: Option<BoundExpr>,
        schema: Schema,
    },
    PkRangeScan {
        table: TableSchema,
        alias: String,
        start_key: Vec<u8>,
        end_key: Option<Vec<u8>>,
        residual_filter: Option<BoundExpr>,
        schema: Schema,
    },
    IndexScan {
        table: TableSchema,
        alias: String,
        index: IndexSchema,
        start_key: Vec<u8>,
        end_key: Option<Vec<u8>>,
        residual_filter: Option<BoundExpr>,
        schema: Schema,
    },
    /// A scan in a subquery that finds its rows by values of the surrounding row. One of the
    /// scans above takes its place each time these are known.
    LateScan {
        table: TableSchema,
        alias: String,
        filter: BoundExpr,
        schema: Schema,
    },
    SystemScan {
        table: &'static SystemTable,
        alias: String,
        schema: Schema,
    },
    Unnest {
        input: Box<PhysicalPlan>,
        sets: Vec<usize>,
        schema: Schema,
    },
    EmptyRelation {
        produce_one_row: bool,
        schema: Schema,
    },
    Filter {
        input: Box<PhysicalPlan>,
        predicate: BoundExpr,
        schema: Schema,
    },
    Project {
        input: Box<PhysicalPlan>,
        exprs: Vec<BoundExpr>,
        schema: Schema,
    },
    HashJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinType,
        left_keys: Vec<BoundExpr>,
        right_keys: Vec<BoundExpr>,
        residual_on: Option<BoundExpr>,
        schema: Schema,
    },
    NestedLoopJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinType,
        on: Option<BoundExpr>,
        schema: Schema,
    },
    HashAggregate {
        input: Box<PhysicalPlan>,
        group_by: Vec<BoundExpr>,
        aggs: Vec<BoundAgg>,
        schema: Schema,
    },
    Distinct {
        input: Box<PhysicalPlan>,
        schema: Schema,
    },
    Sort {
        input: Box<PhysicalPlan>,
        order_by: Vec<BoundOrderBy>,
        schema: Schema,
    },
    LimitOffset {
        input: Box<PhysicalPlan>,
        limit: Option<usize>,
        offset: usize,
        schema: Schema,
    },
    Union {
        inputs: Vec<PhysicalPlan>,
        schema: Schema,
    },
    Recursive {
        base: Box<PhysicalPlan>,
        step: Box<PhysicalPlan>,
        working: WorkingTable,
        all: bool,
        schema: Schema,
    },
    WorkingScan {
        working: WorkingTable,
        schema: Schema,
    },
}

impl PhysicalPlan {
    /// Returns the output [`Schema`] of this physical plan node.
    #[must_use]
    pub fn schema(&self) -> &Schema {
        match self {
            Self::SeqScan { schema, .. }
            | Self::PkPointScan { schema, .. }
            | Self::PkRangeScan { schema, .. }
            | Self::IndexScan { schema, .. }
            | Self::LateScan { schema, .. }
            | Self::SystemScan { schema, .. }
            | Self::Unnest { schema, .. }
            | Self::EmptyRelation { schema, .. }
            | Self::Filter { schema, .. }
            | Self::Project { schema, .. }
            | Self::HashJoin { schema, .. }
            | Self::NestedLoopJoin { schema, .. }
            | Self::HashAggregate { schema, .. }
            | Self::Distinct { schema, .. }
            | Self::Sort { schema, .. }
            | Self::LimitOffset { schema, .. }
            | Self::Union { schema, .. }
            | Self::Recursive { schema, .. }
            | Self::WorkingScan { schema, .. } => schema,
        }
    }

    /// Formats the physical plan as an indented tree for `EXPLAIN`.
    #[must_use]
    pub fn format_plan(&self) -> String {
        let mut out = String::new();
        self.write_indent(&mut out, 0);
        out
    }

    fn write_indent(&self, out: &mut String, depth: usize) {
        let pad = "  ".repeat(depth);
        match self {
            Self::SeqScan {
                table,
                alias,
                filter,
                ..
            } => {
                let _ = write!(out, "{pad}SeqScan {} ({alias})", table.name);
                if let Some(f) = filter {
                    let _ = write!(out, " filter={f:?}");
                }
                let _ = writeln!(out);
            }
            Self::PkPointScan {
                table,
                alias,
                pk_values,
                residual_filter,
                ..
            } => {
                let _ = write!(
                    out,
                    "{pad}PkPointScan {} ({alias}) pk={pk_values:?}",
                    table.name
                );
                if let Some(f) = residual_filter {
                    let _ = write!(out, " filter={f:?}");
                }
                let _ = writeln!(out);
            }
            Self::PkRangeScan {
                table,
                alias,
                residual_filter,
                ..
            } => {
                let _ = write!(out, "{pad}PkRangeScan {} ({alias})", table.name);
                if let Some(f) = residual_filter {
                    let _ = write!(out, " filter={f:?}");
                }
                let _ = writeln!(out);
            }
            Self::IndexScan {
                table,
                alias,
                index,
                residual_filter,
                ..
            } => {
                let _ = write!(
                    out,
                    "{pad}IndexScan [{}] on {} ({alias})",
                    index.name, table.name
                );
                if let Some(f) = residual_filter {
                    let _ = write!(out, " filter={f:?}");
                }
                let _ = writeln!(out);
            }
            Self::LateScan { table, alias, .. } => {
                let _ = writeln!(out, "{pad}LateScan {} ({alias})", table.name);
            }
            Self::SystemScan { table, alias, .. } => {
                let _ = writeln!(out, "{pad}SystemScan {} ({alias})", table.name);
            }
            Self::Unnest { input, .. } => {
                let _ = writeln!(out, "{pad}Unnest");
                input.write_indent(out, depth + 1);
            }
            Self::EmptyRelation {
                produce_one_row, ..
            } => {
                let _ = writeln!(out, "{pad}EmptyRelation (one_row={produce_one_row})");
            }
            Self::Filter { input, .. } => {
                let _ = writeln!(out, "{pad}Filter");
                input.write_indent(out, depth + 1);
            }
            Self::Project { input, exprs, .. } => {
                let _ = writeln!(out, "{pad}Project ({} exprs)", exprs.len());
                input.write_indent(out, depth + 1);
            }
            Self::HashJoin {
                left,
                right,
                join_type,
                left_keys,
                ..
            } => {
                let _ = writeln!(
                    out,
                    "{pad}HashJoin ({join_type:?}, {} key(s))",
                    left_keys.len()
                );
                left.write_indent(out, depth + 1);
                right.write_indent(out, depth + 1);
            }
            Self::NestedLoopJoin {
                left,
                right,
                join_type,
                ..
            } => {
                let _ = writeln!(out, "{pad}NestedLoopJoin ({join_type:?})");
                left.write_indent(out, depth + 1);
                right.write_indent(out, depth + 1);
            }
            Self::HashAggregate {
                input,
                group_by,
                aggs,
                ..
            } => {
                let _ = writeln!(
                    out,
                    "{pad}HashAggregate (groups={}, aggs={})",
                    group_by.len(),
                    aggs.len()
                );
                input.write_indent(out, depth + 1);
            }
            Self::Distinct { input, .. } => {
                let _ = writeln!(out, "{pad}Distinct");
                input.write_indent(out, depth + 1);
            }
            Self::Sort {
                input, order_by, ..
            } => {
                let _ = writeln!(out, "{pad}Sort ({} key(s))", order_by.len());
                input.write_indent(out, depth + 1);
            }
            Self::LimitOffset {
                input,
                limit,
                offset,
                ..
            } => {
                let _ = writeln!(out, "{pad}LimitOffset (limit={limit:?}, offset={offset})");
                input.write_indent(out, depth + 1);
            }
            Self::Union { inputs, .. } => {
                let _ = writeln!(out, "{pad}Union");
                for input in inputs {
                    input.write_indent(out, depth + 1);
                }
            }
            Self::Recursive { base, step, .. } => {
                let _ = writeln!(out, "{pad}Recursive");
                base.write_indent(out, depth + 1);
                step.write_indent(out, depth + 1);
            }
            Self::WorkingScan { .. } => {
                let _ = writeln!(out, "{pad}WorkingScan");
            }
        }
    }
}

/// Lowers an optimized [`LogicalPlan`] into a [`PhysicalPlan`].
#[must_use]
pub fn plan_physical(plan: LogicalPlan) -> PhysicalPlan {
    match plan {
        LogicalPlan::Scan {
            table,
            alias,
            filter,
            schema,
            ..
        } => match filter {
            Some(filter) if finds_by_outer(&table, &filter) => PhysicalPlan::LateScan {
                table,
                alias,
                filter,
                schema,
            },
            filter => choose_scan_plan(table, alias, filter, schema),
        },
        LogicalPlan::SystemScan {
            table,
            alias,
            schema,
        } => PhysicalPlan::SystemScan {
            table,
            alias,
            schema,
        },
        LogicalPlan::Unnest {
            input,
            sets,
            schema,
        } => PhysicalPlan::Unnest {
            input: Box::new(plan_physical(*input)),
            sets,
            schema,
        },
        LogicalPlan::EmptyRelation {
            produce_one_row,
            schema,
        } => PhysicalPlan::EmptyRelation {
            produce_one_row,
            schema,
        },
        LogicalPlan::Filter {
            input,
            predicate,
            schema,
        } => PhysicalPlan::Filter {
            input: Box::new(plan_physical(*input)),
            predicate,
            schema,
        },
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => PhysicalPlan::Project {
            input: Box::new(plan_physical(*input)),
            exprs,
            schema,
        },
        LogicalPlan::Join {
            left,
            right,
            join_type,
            on,
            schema,
        } => {
            let left_len = left.schema().len();
            let p_left = plan_physical(*left);
            let p_right = plan_physical(*right);

            if matches!(
                join_type,
                JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Full
            ) && let Some(on_expr) = on.clone()
            {
                let (lkeys, rkeys, residual) = extract_equi_join_keys(on_expr, left_len);
                if !lkeys.is_empty() {
                    return PhysicalPlan::HashJoin {
                        left: Box::new(p_left),
                        right: Box::new(p_right),
                        join_type,
                        left_keys: lkeys,
                        right_keys: rkeys,
                        residual_on: residual,
                        schema,
                    };
                }
            }
            PhysicalPlan::NestedLoopJoin {
                left: Box::new(p_left),
                right: Box::new(p_right),
                join_type,
                on,
                schema,
            }
        }
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggs,
            schema,
        } => PhysicalPlan::HashAggregate {
            input: Box::new(plan_physical(*input)),
            group_by,
            aggs,
            schema,
        },
        LogicalPlan::Distinct { input, schema } => PhysicalPlan::Distinct {
            input: Box::new(plan_physical(*input)),
            schema,
        },
        LogicalPlan::Sort {
            input,
            order_by,
            schema,
        } => PhysicalPlan::Sort {
            input: Box::new(plan_physical(*input)),
            order_by,
            schema,
        },
        LogicalPlan::LimitOffset {
            input,
            limit,
            offset,
            schema,
        } => PhysicalPlan::LimitOffset {
            input: Box::new(plan_physical(*input)),
            limit,
            offset,
            schema,
        },
        LogicalPlan::Union { inputs, schema } => PhysicalPlan::Union {
            inputs: inputs.into_iter().map(plan_physical).collect(),
            schema,
        },
        LogicalPlan::Recursive {
            base,
            step,
            working,
            all,
            schema,
        } => PhysicalPlan::Recursive {
            base: Box::new(plan_physical(*base)),
            step: Box::new(plan_physical(*step)),
            working,
            all,
            schema,
        },
        LogicalPlan::WorkingScan { working, schema } => {
            PhysicalPlan::WorkingScan { working, schema }
        }
    }
}

fn extract_equi_join_keys(
    on: BoundExpr,
    left_len: usize,
) -> (Vec<BoundExpr>, Vec<BoundExpr>, Option<BoundExpr>) {
    let mut left_keys = Vec::new();
    let mut right_keys = Vec::new();
    let mut residual = Vec::new();

    for conj in split_conjuncts(on) {
        if let BoundExpr::BinaryOp {
            ref left,
            op: BinaryOp::Eq,
            ref right,
        } = conj
        {
            let mut lcols = BTreeSet::new();
            let mut rcols = BTreeSet::new();
            left.collect_columns(&mut lcols);
            right.collect_columns(&mut rcols);
            if !lcols.is_empty()
                && !rcols.is_empty()
                && lcols.iter().all(|&i| i < left_len)
                && rcols.iter().all(|&i| i >= left_len)
            {
                left_keys.push((**left).clone());
                right_keys.push(right.remap_columns(&|i| i - left_len));
                continue;
            }
            if !lcols.is_empty()
                && !rcols.is_empty()
                && rcols.iter().all(|&i| i < left_len)
                && lcols.iter().all(|&i| i >= left_len)
            {
                left_keys.push((**right).clone());
                right_keys.push(left.remap_columns(&|i| i - left_len));
                continue;
            }
        }
        residual.push(conj);
    }

    (left_keys, right_keys, combine_conjuncts(residual))
}

#[derive(Debug, Clone)]
enum RangeOp {
    Eq(Value),
    Gt(Value),
    GtEq(Value),
    Lt(Value),
    LtEq(Value),
}

struct ExtractedPred {
    conj_idx: usize,
    col_idx: usize,
    op: RangeOp,
}

fn extract_simple_preds(conjuncts: &[BoundExpr]) -> Vec<ExtractedPred> {
    let mut out = Vec::new();
    for (idx, c) in conjuncts.iter().enumerate() {
        match c {
            BoundExpr::BinaryOp { left, op, right } => {
                if let (BoundExpr::Column { index, .. }, BoundExpr::Literal(val)) =
                    (left.as_ref(), right.as_ref())
                {
                    if val.is_null() {
                        continue;
                    }
                    let rop = match op {
                        BinaryOp::Eq => RangeOp::Eq(val.clone()),
                        BinaryOp::Gt => RangeOp::Gt(val.clone()),
                        BinaryOp::GtEq => RangeOp::GtEq(val.clone()),
                        BinaryOp::Lt => RangeOp::Lt(val.clone()),
                        BinaryOp::LtEq => RangeOp::LtEq(val.clone()),
                        _ => continue,
                    };
                    out.push(ExtractedPred {
                        conj_idx: idx,
                        col_idx: *index,
                        op: rop,
                    });
                } else if let (BoundExpr::Literal(val), BoundExpr::Column { index, .. }) =
                    (left.as_ref(), right.as_ref())
                {
                    if val.is_null() {
                        continue;
                    }
                    let Some(flipped) = op.flip() else {
                        continue;
                    };
                    let rop = match flipped {
                        BinaryOp::Eq => RangeOp::Eq(val.clone()),
                        BinaryOp::Gt => RangeOp::Gt(val.clone()),
                        BinaryOp::GtEq => RangeOp::GtEq(val.clone()),
                        BinaryOp::Lt => RangeOp::Lt(val.clone()),
                        BinaryOp::LtEq => RangeOp::LtEq(val.clone()),
                        _ => continue,
                    };
                    out.push(ExtractedPred {
                        conj_idx: idx,
                        col_idx: *index,
                        op: rop,
                    });
                }
            }
            BoundExpr::Between {
                expr,
                low,
                high,
                negated: false,
            } => {
                if let (
                    BoundExpr::Column { index, .. },
                    BoundExpr::Literal(lo),
                    BoundExpr::Literal(hi),
                ) = (expr.as_ref(), low.as_ref(), high.as_ref())
                    && !lo.is_null()
                    && !hi.is_null()
                {
                    out.push(ExtractedPred {
                        conj_idx: idx,
                        col_idx: *index,
                        op: RangeOp::GtEq(lo.clone()),
                    });
                    out.push(ExtractedPred {
                        conj_idx: idx,
                        col_idx: *index,
                        op: RangeOp::LtEq(hi.clone()),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// Returns whether `filter` compares the first column of a key with a value that depends on the
/// row around a subquery, so that an index may help once that value is known.
fn finds_by_outer(table: &TableSchema, filter: &BoundExpr) -> bool {
    fn is_late(expr: &BoundExpr) -> bool {
        fn is_constant(expr: &BoundExpr) -> bool {
            !matches!(expr, BoundExpr::Column { .. } | BoundExpr::Subquery(_))
                && expr.children().into_iter().all(is_constant)
        }
        expr.uses_outer() && is_constant(expr)
    }
    let leads_key = |expr: &BoundExpr| {
        let BoundExpr::Column { index, .. } = expr else {
            return false;
        };
        (!table.has_hidden_rowid && table.primary_key.first() == Some(index))
            || table
                .indexes
                .iter()
                .any(|i| i.columns.first() == Some(index))
    };
    split_conjuncts(filter.clone()).iter().any(|c| match c {
        BoundExpr::BinaryOp { left, op, right } if op.flip().is_some() => {
            (leads_key(left) && is_late(right)) || (leads_key(right) && is_late(left))
        }
        BoundExpr::Between {
            expr, low, high, ..
        } => leads_key(expr) && (is_late(low) || is_late(high)),
        _ => false,
    })
}

struct CandidateAccess {
    score: u32,
    plan: PhysicalPlan,
}

pub(crate) fn choose_scan_plan(
    table: TableSchema,
    alias: String,
    filter: Option<BoundExpr>,
    schema: Schema,
) -> PhysicalPlan {
    let Some(filter_expr) = filter else {
        return PhysicalPlan::SeqScan {
            table,
            alias,
            filter: None,
            schema,
        };
    };

    let conjuncts = split_conjuncts(filter_expr);
    let preds = extract_simple_preds(&conjuncts);

    let mut best: Option<CandidateAccess> = None;

    // 1. Primary key access (only when explicit PK is defined).
    if !table.has_hidden_rowid {
        let pk_match = match_key_columns(&table, &table.primary_key, &preds);
        if pk_match.eq_vals.len() == table.primary_key.len() && !table.primary_key.is_empty() {
            let residual = residual_from(&conjuncts, &pk_match.satisfied_exact);
            best = Some(CandidateAccess {
                score: 1000,
                plan: PhysicalPlan::PkPointScan {
                    table: table.clone(),
                    alias: alias.clone(),
                    pk_values: pk_match.eq_vals,
                    residual_filter: residual,
                    schema: schema.clone(),
                },
            });
        } else if !pk_match.eq_vals.is_empty() || pk_match.has_range() {
            let (start_key, end_key) = build_range_bounds(table_row_prefix(table.id), &pk_match);
            let score =
                500 + (pk_match.eq_vals.len() as u32) * 20 + u32::from(pk_match.has_range()) * 5;
            // Always keep range predicates as residual for strict boundary accuracy (e.g., strict > or <).
            let residual = residual_from(&conjuncts, &pk_match.satisfied_exact);
            if best.as_ref().is_none_or(|b| score > b.score) {
                best = Some(CandidateAccess {
                    score,
                    plan: PhysicalPlan::PkRangeScan {
                        table: table.clone(),
                        alias: alias.clone(),
                        start_key,
                        end_key,
                        residual_filter: residual,
                        schema: schema.clone(),
                    },
                });
            }
        }
    }

    // 2. Secondary indexes.
    for index in &table.indexes {
        let idx_match = match_key_columns(&table, &index.columns, &preds);
        if idx_match.eq_vals.is_empty() && !idx_match.has_range() {
            continue;
        }
        let is_full_eq = idx_match.eq_vals.len() == index.columns.len();
        let score = if index.unique && is_full_eq {
            900
        } else {
            100 + (idx_match.eq_vals.len() as u32) * 20 + u32::from(idx_match.has_range()) * 5
        };
        if best.as_ref().is_none_or(|b| score > b.score) {
            let (start_key, end_key) =
                build_range_bounds(index_prefix(table.id, index.id), &idx_match);
            let residual = residual_from(&conjuncts, &idx_match.satisfied_exact);
            best = Some(CandidateAccess {
                score,
                plan: PhysicalPlan::IndexScan {
                    table: table.clone(),
                    alias: alias.clone(),
                    index: index.clone(),
                    start_key,
                    end_key,
                    residual_filter: residual,
                    schema: schema.clone(),
                },
            });
        }
    }

    match best {
        Some(c) => c.plan,
        None => PhysicalPlan::SeqScan {
            table,
            alias,
            filter: combine_conjuncts(conjuncts),
            schema,
        },
    }
}

struct KeyMatch {
    eq_vals: Vec<Value>,
    lower: Option<(Value, bool)>, // (val, inclusive)
    upper: Option<(Value, bool)>, // (val, inclusive)
    satisfied_exact: BTreeSet<usize>,
}

impl KeyMatch {
    fn has_range(&self) -> bool {
        self.lower.is_some() || self.upper.is_some()
    }
}

/// Casts a literal to a key column's type, also returning whether the cast kept its value.
///
/// An inexact value can only serve as an inclusive range bound, never as an equality key.
fn cast_key_bound(val: &Value, target: DataType) -> Option<(Value, bool)> {
    // Such a comparison is an error, which must not depend on whether an index is used.
    let mismatches = |ty| matches!(ty, DataType::Text | DataType::Boolean | DataType::Array(_));
    if val.data_type() != target && (mismatches(val.data_type()) || mismatches(target)) {
        return None;
    }
    let casted = match (val, target) {
        // Saturates where a cast fails, since a bound beyond all integers still limits the range.
        (Value::Float64(f), DataType::Int64) if f.is_finite() => Value::Int64(*f as i64),
        _ => val.cast_to(target).ok()?,
    };
    let exact = match (val, target) {
        (Value::Int64(_) | Value::Float64(_), DataType::Int64 | DataType::Float64) => {
            matches!(casted.sql_eq(val), Ok(Some(true)))
        }
        (value, target) if value.data_type().is_datetime() && target.is_datetime() => {
            matches!(casted.sql_eq(val), Ok(Some(true)))
        }
        _ => true,
    };
    Some((casted, exact))
}

fn match_key_columns(table: &TableSchema, key_cols: &[usize], preds: &[ExtractedPred]) -> KeyMatch {
    let mut eq_vals = Vec::new();
    let mut lower: Option<(Value, bool)> = None;
    let mut upper: Option<(Value, bool)> = None;
    let mut satisfied_exact = BTreeSet::new();

    for &col_idx in key_cols {
        let col_type = table.columns.get(col_idx).map(|c| c.data_type);
        let mut found_eq = None;
        for p in preds {
            if p.col_idx == col_idx
                && let RangeOp::Eq(val) = &p.op
                && let Some(ct) = col_type
                && let Some((casted, true)) = cast_key_bound(val, ct)
            {
                found_eq = Some((p.conj_idx, casted));
                break;
            }
        }
        if let Some((cidx, v)) = found_eq {
            eq_vals.push(v);
            satisfied_exact.insert(cidx);
            continue;
        }
        // No equality on this column -> collect range bounds on this column and stop.
        for p in preds {
            if p.col_idx != col_idx {
                continue;
            }
            let Some(ct) = col_type else { continue };
            match &p.op {
                RangeOp::Gt(v) => {
                    // An inexact bound may itself match (`id > -5.5` includes -5).
                    if let Some((c, exact)) = cast_key_bound(v, ct) {
                        lower = Some((c, !exact));
                    }
                }
                RangeOp::GtEq(v) => {
                    if let Some((c, _)) = cast_key_bound(v, ct) {
                        lower = Some((c, true));
                    }
                }
                RangeOp::Lt(v) => {
                    // An inexact bound may itself match (`id < 5.5` includes 5).
                    if let Some((c, exact)) = cast_key_bound(v, ct) {
                        upper = Some((c, !exact));
                    }
                }
                RangeOp::LtEq(v) => {
                    if let Some((c, _)) = cast_key_bound(v, ct) {
                        upper = Some((c, true));
                    }
                }
                RangeOp::Eq(_) => {}
            }
        }
        break;
    }

    KeyMatch {
        eq_vals,
        lower,
        upper,
        satisfied_exact,
    }
}

fn build_range_bounds(base_prefix: Vec<u8>, km: &KeyMatch) -> (Vec<u8>, Option<Vec<u8>>) {
    let mut eq_prefix = base_prefix;
    encode_memcomparable_tuple(&mut eq_prefix, &km.eq_vals);

    let start_key = match &km.lower {
        Some((lo, _inclusive)) => {
            let mut s = eq_prefix.clone();
            encode_memcomparable_value(&mut s, lo);
            s
        }
        None => eq_prefix.clone(),
    };

    let end_key = match &km.upper {
        Some((hi, inclusive)) => {
            let mut e = eq_prefix;
            encode_memcomparable_value(&mut e, hi);
            if *inclusive { end_of_values(&e) } else { e }
        }
        None => end_of_values(&eq_prefix),
    };

    (start_key, Some(end_key))
}

fn residual_from(conjuncts: &[BoundExpr], satisfied: &BTreeSet<usize>) -> Option<BoundExpr> {
    let remaining: Vec<BoundExpr> = conjuncts
        .iter()
        .enumerate()
        .filter(|(i, _)| !satisfied.contains(i))
        .map(|(_, c)| c.clone())
        .collect();
    combine_conjuncts(remaining)
}
