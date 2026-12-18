use std::collections::BTreeSet;

use crate::exec::expr::eval_expr;
use crate::planner::logical::{BoundExpr, LogicalPlan};
use crate::sql::ast::{BinaryOp, JoinType, UnaryOp};
use crate::types::Value;

/// Runs all rule-based logical optimization passes to fixed effect:
/// 1. Constant folding & 3-valued boolean simplification
/// 2. Filter merging
/// 3. Predicate pushdown (respecting outer-join null-extension semantics)
#[must_use]
pub fn optimize(plan: LogicalPlan) -> LogicalPlan {
    let p = fold_constants_plan(plan);
    let p = merge_filters(p);
    let p = push_down_predicates(p);
    merge_filters(p)
}

/// Splits a predicate connected by `AND` into flat conjuncts.
#[must_use]
pub fn split_conjuncts(expr: BoundExpr) -> Vec<BoundExpr> {
    match expr {
        BoundExpr::BinaryOp {
            left,
            op: BinaryOp::And,
            right,
        } => {
            let mut out = split_conjuncts(*left);
            out.extend(split_conjuncts(*right));
            out
        }
        other => vec![other],
    }
}

/// Joins conjuncts back together with `AND`.
#[must_use]
pub fn combine_conjuncts(conjuncts: Vec<BoundExpr>) -> Option<BoundExpr> {
    let mut iter = conjuncts.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |acc, e| BoundExpr::BinaryOp {
        left: Box::new(acc),
        op: BinaryOp::And,
        right: Box::new(e),
    }))
}

fn fold_constants_plan(plan: LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Scan {
            table,
            alias,
            filter,
            projection,
            schema,
        } => {
            let filter = filter.map(fold_expr);
            if matches!(
                filter,
                Some(BoundExpr::Literal(Value::Boolean(false) | Value::Null))
            ) {
                return LogicalPlan::EmptyRelation {
                    produce_one_row: false,
                    schema,
                };
            }
            let filter = if matches!(filter, Some(BoundExpr::Literal(Value::Boolean(true)))) {
                None
            } else {
                filter
            };
            LogicalPlan::Scan {
                table,
                alias,
                filter,
                projection,
                schema,
            }
        }
        LogicalPlan::Filter {
            input,
            predicate,
            schema,
        } => {
            let input = fold_constants_plan(*input);
            let predicate = fold_expr(predicate);
            match predicate {
                BoundExpr::Literal(Value::Boolean(true)) => input,
                BoundExpr::Literal(Value::Boolean(false) | Value::Null) => {
                    LogicalPlan::EmptyRelation {
                        produce_one_row: false,
                        schema,
                    }
                }
                pred => LogicalPlan::Filter {
                    input: Box::new(input),
                    predicate: pred,
                    schema,
                },
            }
        }
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => LogicalPlan::Project {
            input: Box::new(fold_constants_plan(*input)),
            exprs: exprs.into_iter().map(fold_expr).collect(),
            schema,
        },
        LogicalPlan::Join {
            left,
            right,
            join_type,
            on,
            schema,
        } => LogicalPlan::Join {
            left: Box::new(fold_constants_plan(*left)),
            right: Box::new(fold_constants_plan(*right)),
            join_type,
            on: on.map(fold_expr),
            schema,
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggs,
            schema,
        } => LogicalPlan::Aggregate {
            input: Box::new(fold_constants_plan(*input)),
            group_by: group_by.into_iter().map(fold_expr).collect(),
            aggs,
            schema,
        },
        LogicalPlan::Distinct { input, schema } => LogicalPlan::Distinct {
            input: Box::new(fold_constants_plan(*input)),
            schema,
        },
        LogicalPlan::Sort {
            input,
            order_by,
            schema,
        } => LogicalPlan::Sort {
            input: Box::new(fold_constants_plan(*input)),
            order_by,
            schema,
        },
        LogicalPlan::LimitOffset {
            input,
            limit,
            offset,
            schema,
        } => LogicalPlan::LimitOffset {
            input: Box::new(fold_constants_plan(*input)),
            limit,
            offset,
            schema,
        },
        other @ LogicalPlan::EmptyRelation { .. } => other,
    }
}

/// Folds constant subexpressions and applies safe 3-valued boolean identities.
#[must_use]
pub fn fold_expr(expr: BoundExpr) -> BoundExpr {
    let simplified = match expr {
        BoundExpr::UnaryOp { op, expr } => {
            let e = fold_expr(*expr);
            match (op, &e) {
                (UnaryOp::Not, BoundExpr::Literal(Value::Boolean(b))) => {
                    return BoundExpr::Literal(Value::Boolean(!b));
                }
                (UnaryOp::Not, BoundExpr::Literal(Value::Null)) => {
                    return BoundExpr::Literal(Value::Null);
                }
                _ => BoundExpr::UnaryOp {
                    op,
                    expr: Box::new(e),
                },
            }
        }
        BoundExpr::BinaryOp { left, op, right } => {
            let l = fold_expr(*left);
            let r = fold_expr(*right);
            match op {
                BinaryOp::And => match (&l, &r) {
                    (BoundExpr::Literal(Value::Boolean(false)), _)
                    | (_, BoundExpr::Literal(Value::Boolean(false))) => {
                        return BoundExpr::Literal(Value::Boolean(false));
                    }
                    (BoundExpr::Literal(Value::Boolean(true)), _) => return r,
                    (_, BoundExpr::Literal(Value::Boolean(true))) => return l,
                    _ => BoundExpr::BinaryOp {
                        left: Box::new(l),
                        op,
                        right: Box::new(r),
                    },
                },
                BinaryOp::Or => match (&l, &r) {
                    (BoundExpr::Literal(Value::Boolean(true)), _)
                    | (_, BoundExpr::Literal(Value::Boolean(true))) => {
                        return BoundExpr::Literal(Value::Boolean(true));
                    }
                    (BoundExpr::Literal(Value::Boolean(false)), _) => return r,
                    (_, BoundExpr::Literal(Value::Boolean(false))) => return l,
                    _ => BoundExpr::BinaryOp {
                        left: Box::new(l),
                        op,
                        right: Box::new(r),
                    },
                },
                _ => BoundExpr::BinaryOp {
                    left: Box::new(l),
                    op,
                    right: Box::new(r),
                },
            }
        }
        BoundExpr::Cast { expr, data_type } => BoundExpr::Cast {
            expr: Box::new(fold_expr(*expr)),
            data_type,
        },
        BoundExpr::IsNull { expr, negated } => BoundExpr::IsNull {
            expr: Box::new(fold_expr(*expr)),
            negated,
        },
        BoundExpr::Between {
            expr,
            low,
            high,
            negated,
        } => BoundExpr::Between {
            expr: Box::new(fold_expr(*expr)),
            low: Box::new(fold_expr(*low)),
            high: Box::new(fold_expr(*high)),
            negated,
        },
        BoundExpr::InList {
            expr,
            list,
            negated,
        } => BoundExpr::InList {
            expr: Box::new(fold_expr(*expr)),
            list: list.into_iter().map(fold_expr).collect(),
            negated,
        },
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => BoundExpr::Like {
            expr: Box::new(fold_expr(*expr)),
            pattern: Box::new(fold_expr(*pattern)),
            negated,
        },
        BoundExpr::Case {
            operand,
            when_then,
            else_expr,
        } => BoundExpr::Case {
            operand: operand.map(|e| Box::new(fold_expr(*e))),
            when_then: when_then
                .into_iter()
                .map(|(w, t)| (fold_expr(w), fold_expr(t)))
                .collect(),
            else_expr: else_expr.map(|e| Box::new(fold_expr(*e))),
        },
        BoundExpr::Function { name, args } => BoundExpr::Function {
            name,
            args: args.into_iter().map(fold_expr).collect(),
        },
        other => other,
    };

    if is_foldable_const(&simplified)
        && let Ok(val) = eval_expr(&simplified, &[], &[])
    {
        return BoundExpr::Literal(val);
    }
    simplified
}

fn is_foldable_const(expr: &BoundExpr) -> bool {
    match expr {
        BoundExpr::Literal(_) => true,
        BoundExpr::Column { .. } | BoundExpr::Param(_) => false,
        BoundExpr::UnaryOp { expr, .. }
        | BoundExpr::IsNull { expr, .. }
        | BoundExpr::Cast { expr, .. } => is_foldable_const(expr),
        BoundExpr::BinaryOp { left, right, .. } => {
            is_foldable_const(left) && is_foldable_const(right)
        }
        BoundExpr::InList { expr, list, .. } => {
            is_foldable_const(expr) && list.iter().all(is_foldable_const)
        }
        BoundExpr::Between {
            expr, low, high, ..
        } => is_foldable_const(expr) && is_foldable_const(low) && is_foldable_const(high),
        BoundExpr::Like { expr, pattern, .. } => {
            is_foldable_const(expr) && is_foldable_const(pattern)
        }
        BoundExpr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.as_deref().is_none_or(is_foldable_const)
                && when_then
                    .iter()
                    .all(|(w, t)| is_foldable_const(w) && is_foldable_const(t))
                && else_expr.as_deref().is_none_or(is_foldable_const)
        }
        BoundExpr::Function { args, .. } => args.iter().all(is_foldable_const),
    }
}

fn merge_filters(plan: LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Filter {
            input,
            predicate,
            schema,
        } => {
            let input = merge_filters(*input);
            match input {
                LogicalPlan::Filter {
                    input: inner,
                    predicate: inner_pred,
                    schema: inner_schema,
                } => LogicalPlan::Filter {
                    input: inner,
                    predicate: BoundExpr::BinaryOp {
                        left: Box::new(inner_pred),
                        op: BinaryOp::And,
                        right: Box::new(predicate),
                    },
                    schema: inner_schema,
                },
                other => LogicalPlan::Filter {
                    input: Box::new(other),
                    predicate,
                    schema,
                },
            }
        }
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => LogicalPlan::Project {
            input: Box::new(merge_filters(*input)),
            exprs,
            schema,
        },
        LogicalPlan::Join {
            left,
            right,
            join_type,
            on,
            schema,
        } => LogicalPlan::Join {
            left: Box::new(merge_filters(*left)),
            right: Box::new(merge_filters(*right)),
            join_type,
            on,
            schema,
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggs,
            schema,
        } => LogicalPlan::Aggregate {
            input: Box::new(merge_filters(*input)),
            group_by,
            aggs,
            schema,
        },
        LogicalPlan::Distinct { input, schema } => LogicalPlan::Distinct {
            input: Box::new(merge_filters(*input)),
            schema,
        },
        LogicalPlan::Sort {
            input,
            order_by,
            schema,
        } => LogicalPlan::Sort {
            input: Box::new(merge_filters(*input)),
            order_by,
            schema,
        },
        LogicalPlan::LimitOffset {
            input,
            limit,
            offset,
            schema,
        } => LogicalPlan::LimitOffset {
            input: Box::new(merge_filters(*input)),
            limit,
            offset,
            schema,
        },
        other => other,
    }
}

fn push_down_predicates(plan: LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Filter {
            input,
            predicate,
            schema,
        } => {
            let conjuncts = split_conjuncts(predicate);
            match *input {
                LogicalPlan::Scan {
                    table,
                    alias,
                    filter: existing,
                    projection,
                    schema: s_schema,
                } => {
                    let mut all = Vec::new();
                    if let Some(ex) = existing {
                        all.extend(split_conjuncts(ex));
                    }
                    all.extend(conjuncts);
                    LogicalPlan::Scan {
                        table,
                        alias,
                        filter: combine_conjuncts(all),
                        projection,
                        schema: s_schema,
                    }
                }
                LogicalPlan::Project {
                    input: proj_input,
                    exprs,
                    schema: proj_schema,
                } => {
                    let rewritten: Vec<BoundExpr> =
                        conjuncts.into_iter().map(|c| c.substitute(&exprs)).collect();
                    let new_in_schema = proj_input.schema().clone();
                    let filtered = LogicalPlan::Filter {
                        input: proj_input,
                        predicate: combine_conjuncts(rewritten)
                            .unwrap_or(BoundExpr::Literal(Value::Boolean(true))),
                        schema: new_in_schema,
                    };
                    LogicalPlan::Project {
                        input: Box::new(push_down_predicates(filtered)),
                        exprs,
                        schema: proj_schema,
                    }
                }
                LogicalPlan::Join {
                    left,
                    right,
                    mut join_type,
                    mut on,
                    schema: j_schema,
                } => {
                    let left_len = left.schema().len();
                    let mut push_left = Vec::new();
                    let mut push_right = Vec::new();
                    let mut push_on = Vec::new();
                    let mut keep_above = Vec::new();

                    for c in conjuncts {
                        let mut cols = BTreeSet::new();
                        c.collect_columns(&mut cols);
                        let refs_left = cols.iter().any(|&i| i < left_len);
                        let refs_right = cols.iter().any(|&i| i >= left_len);

                        match join_type {
                            JoinType::Inner | JoinType::Cross => {
                                if refs_left && !refs_right {
                                    push_left.push(c);
                                } else if refs_right && !refs_left {
                                    push_right.push(c.remap_columns(&|i| i - left_len));
                                } else if refs_left && refs_right {
                                    push_on.push(c);
                                } else {
                                    keep_above.push(c);
                                }
                            }
                            JoinType::Left => {
                                // Only left-only predicates are safe to push below LEFT JOIN.
                                if refs_left && !refs_right {
                                    push_left.push(c);
                                } else {
                                    keep_above.push(c);
                                }
                            }
                            JoinType::Right => {
                                // Only right-only predicates are safe to push below RIGHT JOIN.
                                if refs_right && !refs_left {
                                    push_right.push(c.remap_columns(&|i| i - left_len));
                                } else {
                                    keep_above.push(c);
                                }
                            }
                        }
                    }

                    if !push_on.is_empty() {
                        if join_type == JoinType::Cross {
                            join_type = JoinType::Inner;
                        }
                        let mut on_all = on.map(split_conjuncts).unwrap_or_default();
                        on_all.extend(push_on);
                        on = combine_conjuncts(on_all);
                    }

                    let new_left = if let Some(lp) = combine_conjuncts(push_left) {
                        let ls = left.schema().clone();
                        push_down_predicates(LogicalPlan::Filter {
                            input: left,
                            predicate: lp,
                            schema: ls,
                        })
                    } else {
                        push_down_predicates(*left)
                    };

                    let new_right = if let Some(rp) = combine_conjuncts(push_right) {
                        let rs = right.schema().clone();
                        push_down_predicates(LogicalPlan::Filter {
                            input: right,
                            predicate: rp,
                            schema: rs,
                        })
                    } else {
                        push_down_predicates(*right)
                    };

                    let join_node = LogicalPlan::Join {
                        left: Box::new(new_left),
                        right: Box::new(new_right),
                        join_type,
                        on,
                        schema: j_schema,
                    };

                    if let Some(above) = combine_conjuncts(keep_above) {
                        LogicalPlan::Filter {
                            input: Box::new(join_node),
                            predicate: above,
                            schema,
                        }
                    } else {
                        join_node
                    }
                }
                other => LogicalPlan::Filter {
                    input: Box::new(push_down_predicates(other)),
                    predicate: combine_conjuncts(conjuncts)
                        .unwrap_or(BoundExpr::Literal(Value::Boolean(true))),
                    schema,
                },
            }
        }
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => LogicalPlan::Project {
            input: Box::new(push_down_predicates(*input)),
            exprs,
            schema,
        },
        LogicalPlan::Join {
            left,
            right,
            join_type,
            on,
            schema,
        } => LogicalPlan::Join {
            left: Box::new(push_down_predicates(*left)),
            right: Box::new(push_down_predicates(*right)),
            join_type,
            on,
            schema,
        },
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggs,
            schema,
        } => LogicalPlan::Aggregate {
            input: Box::new(push_down_predicates(*input)),
            group_by,
            aggs,
            schema,
        },
        LogicalPlan::Distinct { input, schema } => LogicalPlan::Distinct {
            input: Box::new(push_down_predicates(*input)),
            schema,
        },
        LogicalPlan::Sort {
            input,
            order_by,
            schema,
        } => LogicalPlan::Sort {
            input: Box::new(push_down_predicates(*input)),
            order_by,
            schema,
        },
        LogicalPlan::LimitOffset {
            input,
            limit,
            offset,
            schema,
        } => LogicalPlan::LimitOffset {
            input: Box::new(push_down_predicates(*input)),
            limit,
            offset,
            schema,
        },
        other => other,
    }
}

