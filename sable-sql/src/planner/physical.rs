use std::collections::BTreeSet;
use std::fmt::Write;

use crate::catalog::{IndexSchema, TableSchema};
use crate::encoding::{
    encode_memcomparable_tuple, encode_memcomparable_value, increment_prefix, index_prefix,
    table_row_prefix,
};
use crate::planner::logical::{BoundAgg, BoundExpr, BoundOrderBy, LogicalPlan};
use crate::planner::optimizer::{combine_conjuncts, split_conjuncts};
use crate::sql::ast::{BinaryOp, JoinType};
use crate::types::{Schema, Value};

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
            | Self::EmptyRelation { schema, .. }
            | Self::Filter { schema, .. }
            | Self::Project { schema, .. }
            | Self::HashJoin { schema, .. }
            | Self::NestedLoopJoin { schema, .. }
            | Self::HashAggregate { schema, .. }
            | Self::Distinct { schema, .. }
            | Self::Sort { schema, .. }
            | Self::LimitOffset { schema, .. } => schema,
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
        } => choose_scan_plan(table, alias, filter, schema),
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

            if matches!(join_type, JoinType::Inner | JoinType::Left | JoinType::Right)
                && let Some(on_expr) = on.clone()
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

struct CandidateAccess {
    score: u32,
    plan: PhysicalPlan,
}

fn choose_scan_plan(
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
            let (start_key, end_key) =
                build_range_bounds(table_row_prefix(table.id), &pk_match);
            let score = 500 + (pk_match.eq_vals.len() as u32) * 20 + u32::from(pk_match.has_range()) * 5;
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
                && let Ok(casted) = val.cast_to(ct)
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
                    if let Ok(c) = v.cast_to(ct) {
                        lower = Some((c, false));
                    }
                }
                RangeOp::GtEq(v) => {
                    if let Ok(c) = v.cast_to(ct) {
                        lower = Some((c, true));
                    }
                }
                RangeOp::Lt(v) => {
                    if let Ok(c) = v.cast_to(ct) {
                        upper = Some((c, false));
                    }
                }
                RangeOp::LtEq(v) => {
                    if let Ok(c) = v.cast_to(ct) {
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
            if *inclusive {
                increment_prefix(&e)
            } else {
                Some(e)
            }
        }
        None => increment_prefix(&eq_prefix),
    };

    (start_key, end_key)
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

