use std::collections::BTreeSet;

use crate::catalog::{Catalog, TableSchema};
use crate::error::{Result, SqlError};
use crate::mvcc::Transaction;
use crate::sql::ast::{
    BinaryOp, Expr, JoinType, OrderByItem, SelectItem, SelectStmt, Statement, UnaryOp,
};
use crate::types::{DataType, Schema, SchemaColumn, Value};

/// Supported SQL aggregate functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggFunc {
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "COUNT" => Some(Self::Count),
            "SUM" => Some(Self::Sum),
            "AVG" => Some(Self::Avg),
            "MIN" => Some(Self::Min),
            "MAX" => Some(Self::Max),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Count => "COUNT",
            Self::Sum => "SUM",
            Self::Avg => "AVG",
            Self::Min => "MIN",
            Self::Max => "MAX",
        }
    }
}

/// Bound, column-indexed SQL expression.
#[derive(Debug, Clone, PartialEq)]
pub enum BoundExpr {
    Literal(Value),
    Column {
        index: usize,
        name: String,
        data_type: DataType,
    },
    Param(usize),
    UnaryOp {
        op: UnaryOp,
        expr: Box<BoundExpr>,
    },
    BinaryOp {
        left: Box<BoundExpr>,
        op: BinaryOp,
        right: Box<BoundExpr>,
    },
    IsNull {
        expr: Box<BoundExpr>,
        negated: bool,
    },
    InList {
        expr: Box<BoundExpr>,
        list: Vec<BoundExpr>,
        negated: bool,
    },
    Between {
        expr: Box<BoundExpr>,
        low: Box<BoundExpr>,
        high: Box<BoundExpr>,
        negated: bool,
    },
    Like {
        expr: Box<BoundExpr>,
        pattern: Box<BoundExpr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<BoundExpr>>,
        when_then: Vec<(BoundExpr, BoundExpr)>,
        else_expr: Option<Box<BoundExpr>>,
    },
    Cast {
        expr: Box<BoundExpr>,
        data_type: DataType,
    },
    Function {
        name: String,
        args: Vec<BoundExpr>,
    },
}

impl BoundExpr {
    /// Infers the output [`DataType`] of this expression.
    #[must_use]
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Literal(v) => v.data_type(),
            Self::Column { data_type, .. } => *data_type,
            Self::Param(_) => DataType::Text,
            Self::UnaryOp { op, expr } => match op {
                UnaryOp::Not => DataType::Boolean,
                UnaryOp::Neg | UnaryOp::Pos => expr.data_type(),
            },
            Self::BinaryOp { left, op, right } => match op {
                BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
                | BinaryOp::And
                | BinaryOp::Or => DataType::Boolean,
                BinaryOp::Concat => DataType::Text,
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
                    if left.data_type() == DataType::Float64
                        || right.data_type() == DataType::Float64
                    {
                        DataType::Float64
                    } else {
                        DataType::Int64
                    }
                }
            },
            Self::IsNull { .. }
            | Self::InList { .. }
            | Self::Between { .. }
            | Self::Like { .. } => DataType::Boolean,
            Self::Case {
                when_then,
                else_expr,
                ..
            } => when_then
                .first()
                .map(|(_, e)| e.data_type())
                .or_else(|| else_expr.as_ref().map(|e| e.data_type()))
                .unwrap_or(DataType::Null),
            Self::Cast { data_type, .. } => *data_type,
            Self::Function { name, args } => match name.to_ascii_uppercase().as_str() {
                "LOWER" | "UPPER" | "SUBSTR" | "SUBSTRING" | "VERSION" | "CURRENT_DATABASE" => {
                    DataType::Text
                }
                "LENGTH" | "CHAR_LENGTH" => DataType::Int64,
                "ABS" | "COALESCE" | "NULLIF" => {
                    args.first().map_or(DataType::Null, Self::data_type)
                }
                "ROUND" => DataType::Float64,
                _ => DataType::Text,
            },
        }
    }

    /// Collects all column indices referenced by this expression.
    pub fn collect_columns(&self, out: &mut BTreeSet<usize>) {
        match self {
            Self::Column { index, .. } => {
                out.insert(*index);
            }
            Self::Literal(_) | Self::Param(_) => {}
            Self::UnaryOp { expr, .. } | Self::IsNull { expr, .. } | Self::Cast { expr, .. } => {
                expr.collect_columns(out)
            }
            Self::BinaryOp { left, right, .. } => {
                left.collect_columns(out);
                right.collect_columns(out);
            }
            Self::InList { expr, list, .. } => {
                expr.collect_columns(out);
                for item in list {
                    item.collect_columns(out);
                }
            }
            Self::Between {
                expr, low, high, ..
            } => {
                expr.collect_columns(out);
                low.collect_columns(out);
                high.collect_columns(out);
            }
            Self::Like { expr, pattern, .. } => {
                expr.collect_columns(out);
                pattern.collect_columns(out);
            }
            Self::Case {
                operand,
                when_then,
                else_expr,
            } => {
                if let Some(op) = operand {
                    op.collect_columns(out);
                }
                for (w, t) in when_then {
                    w.collect_columns(out);
                    t.collect_columns(out);
                }
                if let Some(el) = else_expr {
                    el.collect_columns(out);
                }
            }
            Self::Function { args, .. } => {
                for a in args {
                    a.collect_columns(out);
                }
            }
        }
    }

    /// Remaps column indices using `map(old_idx) -> new_idx`.
    #[must_use]
    pub fn remap_columns(&self, map: &dyn Fn(usize) -> usize) -> Self {
        match self {
            Self::Column {
                index,
                name,
                data_type,
            } => Self::Column {
                index: map(*index),
                name: name.clone(),
                data_type: *data_type,
            },
            Self::Literal(v) => Self::Literal(v.clone()),
            Self::Param(n) => Self::Param(*n),
            Self::UnaryOp { op, expr } => Self::UnaryOp {
                op: *op,
                expr: Box::new(expr.remap_columns(map)),
            },
            Self::BinaryOp { left, op, right } => Self::BinaryOp {
                left: Box::new(left.remap_columns(map)),
                op: *op,
                right: Box::new(right.remap_columns(map)),
            },
            Self::IsNull { expr, negated } => Self::IsNull {
                expr: Box::new(expr.remap_columns(map)),
                negated: *negated,
            },
            Self::InList {
                expr,
                list,
                negated,
            } => Self::InList {
                expr: Box::new(expr.remap_columns(map)),
                list: list.iter().map(|e| e.remap_columns(map)).collect(),
                negated: *negated,
            },
            Self::Between {
                expr,
                low,
                high,
                negated,
            } => Self::Between {
                expr: Box::new(expr.remap_columns(map)),
                low: Box::new(low.remap_columns(map)),
                high: Box::new(high.remap_columns(map)),
                negated: *negated,
            },
            Self::Like {
                expr,
                pattern,
                negated,
            } => Self::Like {
                expr: Box::new(expr.remap_columns(map)),
                pattern: Box::new(pattern.remap_columns(map)),
                negated: *negated,
            },
            Self::Case {
                operand,
                when_then,
                else_expr,
            } => Self::Case {
                operand: operand.as_ref().map(|e| Box::new(e.remap_columns(map))),
                when_then: when_then
                    .iter()
                    .map(|(w, t)| (w.remap_columns(map), t.remap_columns(map)))
                    .collect(),
                else_expr: else_expr.as_ref().map(|e| Box::new(e.remap_columns(map))),
            },
            Self::Cast { expr, data_type } => Self::Cast {
                expr: Box::new(expr.remap_columns(map)),
                data_type: *data_type,
            },
            Self::Function { name, args } => Self::Function {
                name: name.clone(),
                args: args.iter().map(|a| a.remap_columns(map)).collect(),
            },
        }
    }

    /// Substitutes column references with arbitrary expressions (used when pushing filters through `Project`).
    #[must_use]
    pub fn substitute(&self, exprs: &[BoundExpr]) -> Self {
        match self {
            Self::Column { index, .. } => {
                exprs.get(*index).cloned().unwrap_or_else(|| self.clone())
            }
            Self::Literal(_) | Self::Param(_) => self.clone(),
            Self::UnaryOp { op, expr } => Self::UnaryOp {
                op: *op,
                expr: Box::new(expr.substitute(exprs)),
            },
            Self::BinaryOp { left, op, right } => Self::BinaryOp {
                left: Box::new(left.substitute(exprs)),
                op: *op,
                right: Box::new(right.substitute(exprs)),
            },
            Self::IsNull { expr, negated } => Self::IsNull {
                expr: Box::new(expr.substitute(exprs)),
                negated: *negated,
            },
            Self::InList {
                expr,
                list,
                negated,
            } => Self::InList {
                expr: Box::new(expr.substitute(exprs)),
                list: list.iter().map(|e| e.substitute(exprs)).collect(),
                negated: *negated,
            },
            Self::Between {
                expr,
                low,
                high,
                negated,
            } => Self::Between {
                expr: Box::new(expr.substitute(exprs)),
                low: Box::new(low.substitute(exprs)),
                high: Box::new(high.substitute(exprs)),
                negated: *negated,
            },
            Self::Like {
                expr,
                pattern,
                negated,
            } => Self::Like {
                expr: Box::new(expr.substitute(exprs)),
                pattern: Box::new(pattern.substitute(exprs)),
                negated: *negated,
            },
            Self::Case {
                operand,
                when_then,
                else_expr,
            } => Self::Case {
                operand: operand.as_ref().map(|e| Box::new(e.substitute(exprs))),
                when_then: when_then
                    .iter()
                    .map(|(w, t)| (w.substitute(exprs), t.substitute(exprs)))
                    .collect(),
                else_expr: else_expr.as_ref().map(|e| Box::new(e.substitute(exprs))),
            },
            Self::Cast { expr, data_type } => Self::Cast {
                expr: Box::new(expr.substitute(exprs)),
                data_type: *data_type,
            },
            Self::Function { name, args } => Self::Function {
                name: name.clone(),
                args: args.iter().map(|a| a.substitute(exprs)).collect(),
            },
        }
    }
}

/// Bound aggregate specification.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundAgg {
    pub func: AggFunc,
    pub arg: Option<BoundExpr>,
    pub distinct: bool,
    pub output_name: String,
}

impl BoundAgg {
    #[must_use]
    pub fn data_type(&self) -> DataType {
        match self.func {
            AggFunc::Count => DataType::Int64,
            AggFunc::Avg => DataType::Float64,
            AggFunc::Sum => self
                .arg
                .as_ref()
                .map_or(DataType::Int64, BoundExpr::data_type),
            AggFunc::Min | AggFunc::Max => self
                .arg
                .as_ref()
                .map_or(DataType::Null, BoundExpr::data_type),
        }
    }
}

/// Bound `ORDER BY` item.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundOrderBy {
    pub expr: BoundExpr,
    pub asc: bool,
    pub nulls_first: bool,
}

/// Logical relational algebra tree.
#[derive(Debug, Clone)]
pub enum LogicalPlan {
    Scan {
        table: TableSchema,
        alias: String,
        filter: Option<BoundExpr>,
        projection: Option<Vec<usize>>,
        schema: Schema,
    },
    EmptyRelation {
        produce_one_row: bool,
        schema: Schema,
    },
    Filter {
        input: Box<LogicalPlan>,
        predicate: BoundExpr,
        schema: Schema,
    },
    Project {
        input: Box<LogicalPlan>,
        exprs: Vec<BoundExpr>,
        schema: Schema,
    },
    Join {
        left: Box<LogicalPlan>,
        right: Box<LogicalPlan>,
        join_type: JoinType,
        on: Option<BoundExpr>,
        schema: Schema,
    },
    Aggregate {
        input: Box<LogicalPlan>,
        group_by: Vec<BoundExpr>,
        aggs: Vec<BoundAgg>,
        schema: Schema,
    },
    Distinct {
        input: Box<LogicalPlan>,
        schema: Schema,
    },
    Sort {
        input: Box<LogicalPlan>,
        order_by: Vec<BoundOrderBy>,
        schema: Schema,
    },
    LimitOffset {
        input: Box<LogicalPlan>,
        limit: Option<usize>,
        offset: usize,
        schema: Schema,
    },
}

impl LogicalPlan {
    /// Returns the output [`Schema`] of this plan node.
    #[must_use]
    pub fn schema(&self) -> &Schema {
        match self {
            Self::Scan { schema, .. }
            | Self::EmptyRelation { schema, .. }
            | Self::Filter { schema, .. }
            | Self::Project { schema, .. }
            | Self::Join { schema, .. }
            | Self::Aggregate { schema, .. }
            | Self::Distinct { schema, .. }
            | Self::Sort { schema, .. }
            | Self::LimitOffset { schema, .. } => schema,
        }
    }
}

/// Binds a parsed [`SelectStmt`] into a typed [`LogicalPlan`].
pub fn bind_select(
    stmt: &SelectStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<LogicalPlan> {
    // 1. FROM + JOINs
    let mut plan = if let Some(ref from) = stmt.from {
        let tbl = Catalog::get_table(tx, &from.name)?
            .ok_or_else(|| SqlError::UndefinedTable(from.name.clone()))?;
        let alias = from
            .alias
            .clone()
            .unwrap_or_else(|| tbl.name.clone())
            .to_ascii_lowercase();
        let schema = tbl.to_schema(Some(&alias));
        let mut node = LogicalPlan::Scan {
            table: tbl,
            alias,
            filter: None,
            projection: None,
            schema,
        };
        for j in &stmt.joins {
            let rtbl = Catalog::get_table(tx, &j.table.name)?
                .ok_or_else(|| SqlError::UndefinedTable(j.table.name.clone()))?;
            let ralias = j
                .table
                .alias
                .clone()
                .unwrap_or_else(|| rtbl.name.clone())
                .to_ascii_lowercase();
            let rschema = rtbl.to_schema(Some(&ralias));
            let merged_schema = node.schema().merge(&rschema);
            let on = match &j.on {
                Some(expr) => Some(bind_expr(expr, &merged_schema, params)?),
                None => None,
            };
            let right_node = LogicalPlan::Scan {
                table: rtbl,
                alias: ralias,
                filter: None,
                projection: None,
                schema: rschema,
            };
            node = LogicalPlan::Join {
                left: Box::new(node),
                right: Box::new(right_node),
                join_type: j.join_type,
                on,
                schema: merged_schema,
            };
        }
        node
    } else {
        LogicalPlan::EmptyRelation {
            produce_one_row: true,
            schema: Schema::default(),
        }
    };

    // 2. WHERE
    if let Some(ref sel) = stmt.selection {
        let pred = bind_expr(sel, plan.schema(), params)?;
        let schema = plan.schema().clone();
        plan = LogicalPlan::Filter {
            input: Box::new(plan),
            predicate: pred,
            schema,
        };
    }

    // 3. Detect aggregation (GROUP BY, HAVING, or aggregate call in SELECT/ORDER BY).
    let has_agg = !stmt.group_by.is_empty()
        || stmt.having.is_some()
        || stmt.projection.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
            _ => false,
        })
        || stmt.order_by.iter().any(|o| expr_contains_agg(&o.expr));

    let mut alias_map: Vec<(String, usize)> = Vec::new();
    let mut pre_proj_schema = plan.schema().clone();

    if has_agg {
        let input_schema = plan.schema().clone();
        pre_proj_schema = input_schema.clone();
        let mut group_by = Vec::with_capacity(stmt.group_by.len());
        let mut agg_schema_cols = Vec::new();
        for gb in &stmt.group_by {
            let bound = bind_expr(gb, &input_schema, params)?;
            let name = match gb {
                Expr::Column { name, .. } => name.to_ascii_lowercase(),
                _ => "?group?".into(),
            };
            agg_schema_cols.push(SchemaColumn {
                table: None,
                name,
                data_type: bound.data_type(),
                nullable: true,
            });
            group_by.push(bound);
        }

        let mut aggs: Vec<BoundAgg> = Vec::new();
        let mut proj_exprs = Vec::new();
        let mut proj_cols = Vec::new();

        for item in &stmt.projection {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let bound = bind_agg_expr(expr, &input_schema, &group_by, &mut aggs, params)?;
                    let col_name = alias
                        .as_deref()
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_else(|| expr_default_name(expr));
                    alias_map.push((col_name.clone(), proj_exprs.len()));
                    proj_cols.push(SchemaColumn {
                        table: None,
                        name: col_name,
                        data_type: bound.data_type(),
                        nullable: true,
                    });
                    proj_exprs.push(bound);
                }
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                    return Err(SqlError::Parse(
                        "wildcard projection not allowed with GROUP BY/aggregates".into(),
                    ));
                }
            }
        }

        let having_bound = match &stmt.having {
            Some(h) => Some(bind_agg_expr(
                h,
                &input_schema,
                &group_by,
                &mut aggs,
                params,
            )?),
            None => None,
        };

        // Append aggregate output columns to agg schema after all aggs are collected.
        for agg in &aggs {
            agg_schema_cols.push(SchemaColumn {
                table: None,
                name: agg.output_name.clone(),
                data_type: agg.data_type(),
                nullable: agg.func != AggFunc::Count,
            });
        }
        let agg_schema = Schema::new(agg_schema_cols);

        plan = LogicalPlan::Aggregate {
            input: Box::new(plan),
            group_by: group_by.clone(),
            aggs,
            schema: agg_schema.clone(),
        };

        if let Some(hpred) = having_bound {
            plan = LogicalPlan::Filter {
                input: Box::new(plan),
                predicate: hpred,
                schema: agg_schema,
            };
        }

        let proj_schema = Schema::new(proj_cols);
        plan = LogicalPlan::Project {
            input: Box::new(plan),
            exprs: proj_exprs,
            schema: proj_schema,
        };
    } else {
        // Non-aggregate projection
        let input_schema = plan.schema().clone();
        let mut proj_exprs = Vec::new();
        let mut proj_cols = Vec::new();
        for item in &stmt.projection {
            match item {
                SelectItem::Wildcard => {
                    for (idx, col) in input_schema.columns.iter().enumerate() {
                        proj_exprs.push(BoundExpr::Column {
                            index: idx,
                            name: col.name.clone(),
                            data_type: col.data_type,
                        });
                        proj_cols.push(col.clone());
                    }
                }
                SelectItem::QualifiedWildcard(tbl) => {
                    let t_low = tbl.to_ascii_lowercase();
                    let mut matched = false;
                    for (idx, col) in input_schema.columns.iter().enumerate() {
                        if col.table.as_deref() == Some(t_low.as_str()) {
                            matched = true;
                            proj_exprs.push(BoundExpr::Column {
                                index: idx,
                                name: col.name.clone(),
                                data_type: col.data_type,
                            });
                            proj_cols.push(col.clone());
                        }
                    }
                    if !matched {
                        return Err(SqlError::UndefinedTable(tbl.clone()));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let bound = bind_expr(expr, &input_schema, params)?;
                    let col_name = alias
                        .as_deref()
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_else(|| expr_default_name(expr));
                    let table_ref = match expr {
                        Expr::Column { table, .. } => table.as_deref().map(str::to_ascii_lowercase),
                        _ => None,
                    };
                    if let Some(a) = alias {
                        alias_map.push((a.to_ascii_lowercase(), proj_exprs.len()));
                    }
                    proj_cols.push(SchemaColumn {
                        table: table_ref,
                        name: col_name,
                        data_type: bound.data_type(),
                        nullable: true,
                    });
                    proj_exprs.push(bound);
                }
            }
        }
        let proj_schema = Schema::new(proj_cols);
        plan = LogicalPlan::Project {
            input: Box::new(plan),
            exprs: proj_exprs,
            schema: proj_schema,
        };
    }

    // 4. DISTINCT
    if stmt.distinct {
        let schema = plan.schema().clone();
        plan = LogicalPlan::Distinct {
            input: Box::new(plan),
            schema,
        };
    }

    // 5. ORDER BY (also supports non-projected input columns via hidden projection + trim)
    if !stmt.order_by.is_empty() {
        let out_schema = plan.schema().clone();
        let orig_col_count = out_schema.len();
        let mut order_by = Vec::with_capacity(stmt.order_by.len());
        let mut extra_exprs: Vec<BoundExpr> = Vec::new();

        for o in &stmt.order_by {
            let nulls_first = o.nulls_first.unwrap_or(!o.asc);
            let bound = match bind_order_expr(o, &out_schema, &alias_map, params) {
                Ok(b) => b,
                Err(orig_err) => {
                    if !stmt.distinct && !has_agg {
                        let extra = bind_expr(&o.expr, &pre_proj_schema, params)?;
                        let idx = orig_col_count + extra_exprs.len();
                        let dt = extra.data_type();
                        extra_exprs.push(extra);
                        BoundExpr::Column {
                            index: idx,
                            name: expr_default_name(&o.expr),
                            data_type: dt,
                        }
                    } else {
                        return Err(orig_err);
                    }
                }
            };
            order_by.push(BoundOrderBy {
                expr: bound,
                asc: o.asc,
                nulls_first,
            });
        }

        if extra_exprs.is_empty() {
            plan = LogicalPlan::Sort {
                input: Box::new(plan),
                order_by,
                schema: out_schema,
            };
        } else {
            // Append hidden ORDER BY expressions to the underlying Project, sort, then trim.
            let mut extended_schema = out_schema.clone();
            for ex in &extra_exprs {
                extended_schema.columns.push(SchemaColumn {
                    table: None,
                    name: "?order?".into(),
                    data_type: ex.data_type(),
                    nullable: true,
                });
            }
            if let LogicalPlan::Project {
                ref mut exprs,
                ref mut schema,
                ..
            } = plan
            {
                exprs.extend(extra_exprs);
                *schema = extended_schema.clone();
            }
            plan = LogicalPlan::Sort {
                input: Box::new(plan),
                order_by,
                schema: extended_schema,
            };
            let trim_exprs: Vec<BoundExpr> = out_schema
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| BoundExpr::Column {
                    index: i,
                    name: c.name.clone(),
                    data_type: c.data_type,
                })
                .collect();
            plan = LogicalPlan::Project {
                input: Box::new(plan),
                exprs: trim_exprs,
                schema: out_schema,
            };
        }
    }

    // 6. LIMIT / OFFSET
    if stmt.limit.is_some() || stmt.offset.is_some() {
        let limit = match &stmt.limit {
            Some(e) => {
                let v = eval_const_int(e, params)?;
                if v < 0 {
                    return Err(SqlError::InvalidValue("LIMIT must not be negative".into()));
                }
                Some(v as usize)
            }
            None => None,
        };
        let offset = match &stmt.offset {
            Some(e) => {
                let v = eval_const_int(e, params)?;
                if v < 0 {
                    return Err(SqlError::InvalidValue("OFFSET must not be negative".into()));
                }
                v as usize
            }
            None => 0,
        };
        let schema = plan.schema().clone();
        plan = LogicalPlan::LimitOffset {
            input: Box::new(plan),
            limit,
            offset,
            schema,
        };
    }

    Ok(plan)
}

/// Binds a standalone expression against `schema` (also used for `UPDATE`/`DELETE` predicates).
pub fn bind_expr(expr: &Expr, schema: &Schema, params: &[Value]) -> Result<BoundExpr> {
    match expr {
        Expr::Literal(v) => Ok(BoundExpr::Literal(v.clone())),
        Expr::Param(n) => {
            if let Some(v) = params.get(n.saturating_sub(1)) {
                Ok(BoundExpr::Literal(v.clone()))
            } else {
                Ok(BoundExpr::Param(*n))
            }
        }
        Expr::Column { table, name } => resolve_column(schema, table.as_deref(), name),
        Expr::UnaryOp { op, expr } => Ok(BoundExpr::UnaryOp {
            op: *op,
            expr: Box::new(bind_expr(expr, schema, params)?),
        }),
        Expr::BinaryOp { left, op, right } => Ok(BoundExpr::BinaryOp {
            left: Box::new(bind_expr(left, schema, params)?),
            op: *op,
            right: Box::new(bind_expr(right, schema, params)?),
        }),
        Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
            expr: Box::new(bind_expr(expr, schema, params)?),
            negated: *negated,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => Ok(BoundExpr::InList {
            expr: Box::new(bind_expr(expr, schema, params)?),
            list: list
                .iter()
                .map(|e| bind_expr(e, schema, params))
                .collect::<Result<_>>()?,
            negated: *negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Ok(BoundExpr::Between {
            expr: Box::new(bind_expr(expr, schema, params)?),
            low: Box::new(bind_expr(low, schema, params)?),
            high: Box::new(bind_expr(high, schema, params)?),
            negated: *negated,
        }),
        Expr::Like {
            expr,
            pattern,
            negated,
        } => Ok(BoundExpr::Like {
            expr: Box::new(bind_expr(expr, schema, params)?),
            pattern: Box::new(bind_expr(pattern, schema, params)?),
            negated: *negated,
        }),
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => Ok(BoundExpr::Case {
            operand: operand
                .as_ref()
                .map(|e| bind_expr(e, schema, params).map(Box::new))
                .transpose()?,
            when_then: when_then
                .iter()
                .map(|(w, t)| Ok((bind_expr(w, schema, params)?, bind_expr(t, schema, params)?)))
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|e| bind_expr(e, schema, params).map(Box::new))
                .transpose()?,
        }),
        Expr::Cast { expr, data_type } => Ok(BoundExpr::Cast {
            expr: Box::new(bind_expr(expr, schema, params)?),
            data_type: *data_type,
        }),
        Expr::Function { name, args, .. } => {
            if AggFunc::from_name(name).is_some() {
                return Err(SqlError::Parse(format!(
                    "aggregate function {name} is not allowed in this context"
                )));
            }
            Ok(BoundExpr::Function {
                name: name.to_ascii_uppercase(),
                args: args
                    .iter()
                    .map(|a| bind_expr(a, schema, params))
                    .collect::<Result<_>>()?,
            })
        }
    }
}

fn bind_agg_expr(
    expr: &Expr,
    input_schema: &Schema,
    group_by: &[BoundExpr],
    aggs: &mut Vec<BoundAgg>,
    params: &[Value],
) -> Result<BoundExpr> {
    // Direct aggregate function call.
    if let Expr::Function {
        name,
        args,
        distinct,
        wildcard,
    } = expr
        && let Some(func) = AggFunc::from_name(name)
    {
        let bound_arg = if *wildcard {
            if func != AggFunc::Count {
                return Err(SqlError::Parse(format!(
                    "{name}(*) is only valid for COUNT"
                )));
            }
            None
        } else {
            let first = args
                .first()
                .ok_or_else(|| SqlError::Parse(format!("{name} requires an argument")))?;
            Some(bind_expr(first, input_schema, params)?)
        };
        let agg = BoundAgg {
            func,
            arg: bound_arg,
            distinct: *distinct,
            output_name: name.to_ascii_lowercase(),
        };
        let agg_idx = group_by.len() + aggs.len();
        let data_type = agg.data_type();
        let output_name = agg.output_name.clone();
        aggs.push(agg);
        return Ok(BoundExpr::Column {
            index: agg_idx,
            name: output_name,
            data_type,
        });
    }

    // Check if the expression matches one of the GROUP BY expressions.
    if let Ok(candidate) = bind_expr(expr, input_schema, params)
        && let Some(gb_idx) = group_by.iter().position(|g| g == &candidate)
    {
        return Ok(BoundExpr::Column {
            index: gb_idx,
            name: expr_default_name(expr),
            data_type: candidate.data_type(),
        });
    }

    match expr {
        Expr::Literal(v) => Ok(BoundExpr::Literal(v.clone())),
        Expr::Param(n) => {
            if let Some(v) = params.get(n.saturating_sub(1)) {
                Ok(BoundExpr::Literal(v.clone()))
            } else {
                Ok(BoundExpr::Param(*n))
            }
        }
        Expr::UnaryOp { op, expr } => Ok(BoundExpr::UnaryOp {
            op: *op,
            expr: Box::new(bind_agg_expr(expr, input_schema, group_by, aggs, params)?),
        }),
        Expr::BinaryOp { left, op, right } => Ok(BoundExpr::BinaryOp {
            left: Box::new(bind_agg_expr(left, input_schema, group_by, aggs, params)?),
            op: *op,
            right: Box::new(bind_agg_expr(right, input_schema, group_by, aggs, params)?),
        }),
        Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
            expr: Box::new(bind_agg_expr(expr, input_schema, group_by, aggs, params)?),
            negated: *negated,
        }),
        Expr::Cast { expr, data_type } => Ok(BoundExpr::Cast {
            expr: Box::new(bind_agg_expr(expr, input_schema, group_by, aggs, params)?),
            data_type: *data_type,
        }),
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => Ok(BoundExpr::Case {
            operand: operand
                .as_ref()
                .map(|e| bind_agg_expr(e, input_schema, group_by, aggs, params).map(Box::new))
                .transpose()?,
            when_then: when_then
                .iter()
                .map(|(w, t)| {
                    Ok((
                        bind_agg_expr(w, input_schema, group_by, aggs, params)?,
                        bind_agg_expr(t, input_schema, group_by, aggs, params)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|e| bind_agg_expr(e, input_schema, group_by, aggs, params).map(Box::new))
                .transpose()?,
        }),
        Expr::Function { name, args, .. } => Ok(BoundExpr::Function {
            name: name.to_ascii_uppercase(),
            args: args
                .iter()
                .map(|a| bind_agg_expr(a, input_schema, group_by, aggs, params))
                .collect::<Result<_>>()?,
        }),
        Expr::Column { name, .. } => Err(SqlError::Parse(format!(
            "column \"{name}\" must appear in the GROUP BY clause or be used in an aggregate function"
        ))),
        _ => bind_expr(expr, input_schema, params),
    }
}

fn bind_order_expr(
    item: &OrderByItem,
    schema: &Schema,
    alias_map: &[(String, usize)],
    params: &[Value],
) -> Result<BoundExpr> {
    if let Expr::Column { table: None, name } = &item.expr {
        let low = name.to_ascii_lowercase();
        if let Some((_, idx)) = alias_map.iter().find(|(a, _)| a == &low)
            && let Some(col) = schema.columns.get(*idx)
        {
            return Ok(BoundExpr::Column {
                index: *idx,
                name: col.name.clone(),
                data_type: col.data_type,
            });
        }
    }
    bind_expr(&item.expr, schema, params)
}

fn resolve_column(schema: &Schema, table: Option<&str>, name: &str) -> Result<BoundExpr> {
    let target_name = name.to_ascii_lowercase();
    let target_table = table.map(str::to_ascii_lowercase);
    let mut matches = Vec::new();
    for (idx, col) in schema.columns.iter().enumerate() {
        let name_ok = col.name.eq_ignore_ascii_case(&target_name);
        let table_ok = match &target_table {
            Some(t) => col.table.as_deref() == Some(t.as_str()),
            None => true,
        };
        if name_ok && table_ok {
            matches.push((idx, col));
        }
    }
    match matches.len() {
        0 => Err(SqlError::UndefinedColumn(match table {
            Some(t) => format!("{t}.{name}"),
            None => name.to_string(),
        })),
        1 => {
            if let Some(&(idx, col)) = matches.first() {
                Ok(BoundExpr::Column {
                    index: idx,
                    name: col.name.clone(),
                    data_type: col.data_type,
                })
            } else {
                Err(SqlError::UndefinedColumn(name.to_string()))
            }
        }
        _ => Err(SqlError::AmbiguousColumn(name.to_string())),
    }
}

fn expr_contains_agg(expr: &Expr) -> bool {
    match expr {
        Expr::Function { name, args, .. } => {
            AggFunc::from_name(name).is_some() || args.iter().any(expr_contains_agg)
        }
        Expr::UnaryOp { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            expr_contains_agg(expr)
        }
        Expr::BinaryOp { left, right, .. } => expr_contains_agg(left) || expr_contains_agg(right),
        Expr::InList { expr, list, .. } => {
            expr_contains_agg(expr) || list.iter().any(expr_contains_agg)
        }
        Expr::Between {
            expr, low, high, ..
        } => expr_contains_agg(expr) || expr_contains_agg(low) || expr_contains_agg(high),
        Expr::Like { expr, pattern, .. } => expr_contains_agg(expr) || expr_contains_agg(pattern),
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_contains_agg)
                || when_then
                    .iter()
                    .any(|(w, t)| expr_contains_agg(w) || expr_contains_agg(t))
                || else_expr.as_deref().is_some_and(expr_contains_agg)
        }
        Expr::Literal(_) | Expr::Column { .. } | Expr::Param(_) => false,
    }
}

fn expr_default_name(expr: &Expr) -> String {
    match expr {
        Expr::Column { name, .. } => name.to_ascii_lowercase(),
        Expr::Function { name, .. } => name.to_ascii_lowercase(),
        _ => "?column?".into(),
    }
}

fn eval_const_int(expr: &Expr, params: &[Value]) -> Result<i64> {
    match expr {
        Expr::Literal(Value::Int64(n)) => Ok(*n),
        Expr::Param(n) => {
            let v = params
                .get(n.saturating_sub(1))
                .ok_or_else(|| SqlError::InvalidValue(format!("missing parameter ${n}")))?;
            match v.cast_to(DataType::Int64)? {
                Value::Int64(i) => Ok(i),
                _ => Err(SqlError::InvalidValue("expected integer".into())),
            }
        }
        _ => Err(SqlError::InvalidValue(
            "LIMIT/OFFSET must be an integer constant".into(),
        )),
    }
}

/// Checks if a statement is a `SELECT` statement (used by `DESCRIBE`).
#[must_use]
pub fn is_select(stmt: &Statement) -> bool {
    matches!(stmt, Statement::Select(_))
}
