use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use crate::array::{self, Arg, ArrayValue, Signature};
use crate::catalog::TableSchema;
use crate::datetime::{self, CurrentTime};
use crate::error::{Result, SqlError};
use crate::exec::spill::Rows;
use crate::mvcc::Transaction;
use crate::pattern;
use crate::pg_catalog::{self, Relation, SystemTable};
use crate::planner::physical::PhysicalPlan;
use crate::sql::ast::{
    BinaryOp, Cte, Expr, JoinType, OrderByItem, SelectItem, SelectStmt, Statement, TableFactor,
    UnaryOp, With,
};
use crate::sql::parser::is_function_name;
use crate::types::{DataType, KeyValue, Schema, SchemaColumn, Value};

/// Supported SQL aggregate functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    ArrayAgg,
    BoolAnd,
    BoolOr,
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
            "ARRAY_AGG" => Some(Self::ArrayAgg),
            "BOOL_AND" | "EVERY" => Some(Self::BoolAnd),
            "BOOL_OR" => Some(Self::BoolOr),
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
            Self::ArrayAgg => "ARRAY_AGG",
            Self::BoolAnd => "BOOL_AND",
            Self::BoolOr => "BOOL_OR",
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
    /// A parameter whose value is not known yet and will be an array, as the only item of an
    /// `InList`. The type is that of its elements, or [`DataType::Null`] if left open.
    ArrayParam(usize, DataType),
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
    Subquery(Box<Subquery>),
    /// Inside the plan of a [`Subquery`]: the value of its argument number `slot`.
    Outer {
        slot: usize,
        name: String,
        data_type: DataType,
    },
}

/// A query used in an expression.
#[derive(Clone)]
pub struct Subquery {
    pub kind: SubqueryKind,
    pub plan: Arc<LogicalPlan>,
    /// What the query uses of the surrounding row, as expressions over that row.
    pub args: Vec<BoundExpr>,
    /// Result of a query without `args`, which stays the same for the whole statement.
    pub(crate) result: Arc<OnceLock<SubqueryResult>>,
    /// The plan to run, made at the first use.
    pub(crate) physical: Arc<OnceLock<PhysicalPlan>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubqueryKind {
    /// The value of its only row and column, or `NULL` without a row.
    Scalar,
    Exists,
    /// An array of the values of its only column.
    Array,
    In {
        expr: BoundExpr,
        negated: bool,
    },
}

/// What a query gave, as far as its [`SubqueryKind`] needs it.
#[derive(Clone)]
pub(crate) enum SubqueryResult {
    Scalar(Value),
    Exists(bool),
    In {
        values: HashSet<KeyValue>,
        has_null: bool,
    },
}

impl PartialEq for Subquery {
    fn eq(&self, other: &Self) -> bool {
        // The text also tells the literals `2` and `2.0` apart.
        self.kind == other.kind
            && self.args == other.args
            && (Arc::ptr_eq(&self.plan, &other.plan)
                || format!("{:?}", self.plan) == format!("{:?}", other.plan))
    }
}

impl fmt::Debug for Subquery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SubPlan({:?}, args={:?})", self.kind, self.args)
    }
}

impl BoundExpr {
    /// Infers the output [`DataType`] of this expression.
    #[must_use]
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Literal(v) => v.data_type(),
            Self::Column { data_type, .. } => *data_type,
            // Not known until a value is bound.
            Self::Param(_) => DataType::Null,
            Self::ArrayParam(_, element) => *element,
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
                    let (left, right) = (left.data_type(), right.data_type());
                    if let Some(ty) = datetime::result_type(*op, left, right) {
                        ty
                    } else if left == DataType::Float64 || right == DataType::Float64 {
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
            } => common_type(
                when_then
                    .iter()
                    .map(|(_, e)| e)
                    .chain(else_expr.as_deref())
                    .map(Self::data_type),
            ),
            Self::Cast { data_type, .. } => *data_type,
            Self::Function { name, args } => match name.to_ascii_uppercase().as_str() {
                "LOWER" | "UPPER" | "SUBSTR" | "SUBSTRING" | "VERSION" | "CURRENT_DATABASE" => {
                    DataType::Text
                }
                "JSON_BUILD_OBJECT" => DataType::Json,
                "LENGTH" | "CHAR_LENGTH" => DataType::Int64,
                "COALESCE" => common_type(args.iter().map(Self::data_type)),
                "ABS" | "NULLIF" => args.first().map_or(DataType::Null, Self::data_type),
                "ROUND" | "EXTRACT" | "DATE_PART" => DataType::Float64,
                array::CONSTRUCTOR => {
                    array::collected_type(common_type(args.iter().map(Self::data_type)))
                }
                name => {
                    let types: Vec<_> = args.iter().map(Self::data_type).collect();
                    array::function_type(name, &types)
                        .or_else(|| pattern::function_type(name))
                        .or_else(|| pg_catalog::function_type(name))
                        .unwrap_or(DataType::Text)
                }
            },
            Self::Subquery(sub) => match sub.kind {
                SubqueryKind::Scalar => sub
                    .plan
                    .schema()
                    .columns
                    .first()
                    .map_or(DataType::Null, |c| c.data_type),
                SubqueryKind::Array => (sub.plan.schema().columns.first())
                    .map_or(DataType::Array(&DataType::Text), |c| {
                        array::collected_type(c.data_type)
                    }),
                SubqueryKind::Exists | SubqueryKind::In { .. } => DataType::Boolean,
            },
            Self::Outer { data_type, .. } => *data_type,
        }
    }

    /// Returns the expressions directly inside this one, not those in the plan of a subquery.
    #[must_use]
    pub fn children(&self) -> Vec<&BoundExpr> {
        match self {
            Self::Literal(_)
            | Self::Column { .. }
            | Self::Param(_)
            | Self::ArrayParam(..)
            | Self::Outer { .. } => Vec::new(),
            Self::UnaryOp { expr, .. } | Self::IsNull { expr, .. } | Self::Cast { expr, .. } => {
                vec![expr]
            }
            Self::BinaryOp { left, right, .. } => vec![left, right],
            Self::InList { expr, list, .. } => std::iter::once(expr.as_ref()).chain(list).collect(),
            Self::Between {
                expr, low, high, ..
            } => vec![expr, low, high],
            Self::Like { expr, pattern, .. } => vec![expr, pattern],
            Self::Case {
                operand,
                when_then,
                else_expr,
            } => operand
                .as_deref()
                .into_iter()
                .chain(when_then.iter().flat_map(|(w, t)| [w, t]))
                .chain(else_expr.as_deref())
                .collect(),
            Self::Function { args, .. } => args.iter().collect(),
            Self::Subquery(sub) => match &sub.kind {
                SubqueryKind::In { expr, .. } => std::iter::once(expr).chain(&sub.args).collect(),
                SubqueryKind::Scalar | SubqueryKind::Exists | SubqueryKind::Array => {
                    sub.args.iter().collect()
                }
            },
        }
    }

    /// Collects all column indices referenced by this expression.
    pub fn collect_columns(&self, out: &mut BTreeSet<usize>) {
        if let Self::Column { index, .. } = self {
            out.insert(*index);
        }
        for child in self.children() {
            child.collect_columns(out);
        }
    }

    /// Returns whether this expression contains a [`BoundExpr::Outer`].
    pub(crate) fn uses_outer(&self) -> bool {
        matches!(self, Self::Outer { .. }) || self.children().into_iter().any(Self::uses_outer)
    }

    /// Returns a copy in which every node that `f` returns a replacement for is replaced.
    #[must_use]
    pub fn rewrite(&self, f: &dyn Fn(&BoundExpr) -> Option<BoundExpr>) -> Self {
        if let Some(replacement) = f(self) {
            return replacement;
        }
        let boxed = |e: &BoundExpr| Box::new(e.rewrite(f));
        match self {
            Self::Literal(_)
            | Self::Column { .. }
            | Self::Param(_)
            | Self::ArrayParam(..)
            | Self::Outer { .. } => self.clone(),
            Self::UnaryOp { op, expr } => Self::UnaryOp {
                op: *op,
                expr: boxed(expr),
            },
            Self::BinaryOp { left, op, right } => Self::BinaryOp {
                left: boxed(left),
                op: *op,
                right: boxed(right),
            },
            Self::IsNull { expr, negated } => Self::IsNull {
                expr: boxed(expr),
                negated: *negated,
            },
            Self::InList {
                expr,
                list,
                negated,
            } => Self::InList {
                expr: boxed(expr),
                list: list.iter().map(|e| e.rewrite(f)).collect(),
                negated: *negated,
            },
            Self::Between {
                expr,
                low,
                high,
                negated,
            } => Self::Between {
                expr: boxed(expr),
                low: boxed(low),
                high: boxed(high),
                negated: *negated,
            },
            Self::Like {
                expr,
                pattern,
                negated,
            } => Self::Like {
                expr: boxed(expr),
                pattern: boxed(pattern),
                negated: *negated,
            },
            Self::Case {
                operand,
                when_then,
                else_expr,
            } => Self::Case {
                operand: operand.as_deref().map(boxed),
                when_then: when_then
                    .iter()
                    .map(|(w, t)| (w.rewrite(f), t.rewrite(f)))
                    .collect(),
                else_expr: else_expr.as_deref().map(boxed),
            },
            Self::Cast { expr, data_type } => Self::Cast {
                expr: boxed(expr),
                data_type: *data_type,
            },
            Self::Function { name, args } => Self::Function {
                name: name.clone(),
                args: args.iter().map(|a| a.rewrite(f)).collect(),
            },
            Self::Subquery(sub) => Self::Subquery(Box::new(Subquery {
                kind: match &sub.kind {
                    SubqueryKind::In { expr, negated } => SubqueryKind::In {
                        expr: expr.rewrite(f),
                        negated: *negated,
                    },
                    other => other.clone(),
                },
                plan: Arc::clone(&sub.plan),
                args: sub.args.iter().map(|a| a.rewrite(f)).collect(),
                result: Arc::clone(&sub.result),
                physical: Arc::clone(&sub.physical),
            })),
        }
    }

    /// Remaps column indices using `map(old_idx) -> new_idx`.
    #[must_use]
    pub fn remap_columns(&self, map: &dyn Fn(usize) -> usize) -> Self {
        self.rewrite(&|e| match e {
            Self::Column {
                index,
                name,
                data_type,
            } => Some(Self::Column {
                index: map(*index),
                name: name.clone(),
                data_type: *data_type,
            }),
            _ => None,
        })
    }

    /// Substitutes column references with arbitrary expressions (used when pushing filters through `Project`).
    #[must_use]
    pub fn substitute(&self, exprs: &[BoundExpr]) -> Self {
        self.rewrite(&|e| match e {
            Self::Column { index, .. } => exprs.get(*index).cloned(),
            _ => None,
        })
    }
}

/// Returns the type that can hold values of all `types`, ignoring unknown (`NULL`) ones.
pub(crate) fn common_type(types: impl IntoIterator<Item = DataType>) -> DataType {
    types
        .into_iter()
        .fold(DataType::Null, |common, ty| match (common, ty) {
            (DataType::Null, _) => ty,
            (from, to) if widens(from, to) => to,
            _ => common,
        })
}

/// Returns whether every value of type `from` can become one of the more general type `to`.
const fn widens(from: DataType, to: DataType) -> bool {
    matches!(
        (from, to),
        (DataType::Int64, DataType::Float64)
            | (DataType::Date, DataType::Timestamp | DataType::TimestampTz)
            | (DataType::Timestamp, DataType::TimestampTz)
            | (
                DataType::Name | DataType::Char | DataType::Int2Vector | DataType::Json,
                DataType::Text
            )
            | (DataType::Oid | DataType::Reg(_), DataType::Int64)
    )
}

/// Bound aggregate specification.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundAgg {
    pub func: AggFunc,
    pub arg: Option<BoundExpr>,
    pub distinct: bool,
    /// Order of the elements of `array_agg`, over the input.
    pub order_by: Vec<BoundOrderBy>,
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
                .map_or(DataType::Int64, |arg| arg.data_type().value_type()),
            AggFunc::ArrayAgg => (self.arg.as_ref())
                .and_then(|arg| arg.data_type().array_of())
                .unwrap_or(DataType::Array(&DataType::Text)),
            AggFunc::BoolAnd | AggFunc::BoolOr => DataType::Boolean,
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
    /// All rows of a system catalog.
    SystemScan {
        table: &'static SystemTable,
        alias: String,
        schema: Schema,
    },
    /// Turns the arrays in the columns `sets` of `input` into rows with one element each. The
    /// shorter ones are filled up with NULL, and the other columns repeated.
    Unnest {
        input: Box<LogicalPlan>,
        sets: Vec<usize>,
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
    /// All rows of each input in turn.
    Union {
        inputs: Vec<LogicalPlan>,
        schema: Schema,
    },
    /// The rows of `base`, then those that `step` makes from the previous ones in `working`,
    /// until there are no new ones.
    Recursive {
        base: Box<LogicalPlan>,
        step: Box<LogicalPlan>,
        working: WorkingTable,
        /// Whether to keep duplicates.
        all: bool,
        schema: Schema,
    },
    /// The previous rows, inside the `step` of a `Recursive` node.
    WorkingScan {
        working: WorkingTable,
        schema: Schema,
    },
}

/// Rows that a `Recursive` node hands to its `step`.
pub(crate) type SharedRows = Arc<Mutex<Option<Arc<Rows>>>>;

#[derive(Clone, Default)]
pub struct WorkingTable(pub(crate) SharedRows);

impl fmt::Debug for WorkingTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WorkingTable")
    }
}

impl LogicalPlan {
    /// Returns the output [`Schema`] of this plan node.
    #[must_use]
    pub fn schema(&self) -> &Schema {
        match self {
            Self::Scan { schema, .. }
            | Self::SystemScan { schema, .. }
            | Self::Unnest { schema, .. }
            | Self::EmptyRelation { schema, .. }
            | Self::Filter { schema, .. }
            | Self::Project { schema, .. }
            | Self::Join { schema, .. }
            | Self::Aggregate { schema, .. }
            | Self::Distinct { schema, .. }
            | Self::Sort { schema, .. }
            | Self::LimitOffset { schema, .. }
            | Self::Union { schema, .. }
            | Self::Recursive { schema, .. }
            | Self::WorkingScan { schema, .. } => schema,
        }
    }

    /// Returns the direct inputs of this node.
    #[must_use]
    pub fn inputs(&self) -> Vec<&LogicalPlan> {
        match self {
            Self::Scan { .. }
            | Self::SystemScan { .. }
            | Self::EmptyRelation { .. }
            | Self::WorkingScan { .. } => Vec::new(),
            Self::Filter { input, .. }
            | Self::Unnest { input, .. }
            | Self::Project { input, .. }
            | Self::Aggregate { input, .. }
            | Self::Distinct { input, .. }
            | Self::Sort { input, .. }
            | Self::LimitOffset { input, .. } => vec![input],
            Self::Join { left, right, .. } => vec![left, right],
            Self::Union { inputs, .. } => inputs.iter().collect(),
            Self::Recursive { base, step, .. } => vec![base, step],
        }
    }

    /// Replaces the direct inputs of this node by what `f` makes of them.
    #[must_use]
    pub fn map_inputs(mut self, f: &dyn Fn(LogicalPlan) -> LogicalPlan) -> Self {
        let apply = |plan: &mut LogicalPlan| {
            let taken = std::mem::replace(
                plan,
                Self::EmptyRelation {
                    produce_one_row: false,
                    schema: Schema::default(),
                },
            );
            *plan = f(taken);
        };
        match &mut self {
            Self::Scan { .. }
            | Self::SystemScan { .. }
            | Self::EmptyRelation { .. }
            | Self::WorkingScan { .. } => {}
            Self::Filter { input, .. }
            | Self::Unnest { input, .. }
            | Self::Project { input, .. }
            | Self::Aggregate { input, .. }
            | Self::Distinct { input, .. }
            | Self::Sort { input, .. }
            | Self::LimitOffset { input, .. } => apply(input),
            Self::Join { left, right, .. } => {
                apply(left);
                apply(right);
            }
            Self::Union { inputs, .. } => inputs.iter_mut().for_each(apply),
            Self::Recursive { base, step, .. } => {
                apply(base);
                apply(step);
            }
        }
        self
    }

    /// Returns the expressions of this node, without those of its inputs.
    #[must_use]
    pub fn exprs(&self) -> Vec<&BoundExpr> {
        match self {
            Self::Scan { filter, .. } => filter.iter().collect(),
            Self::Filter { predicate, .. } => vec![predicate],
            Self::Project { exprs, .. } => exprs.iter().collect(),
            Self::Join { on, .. } => on.iter().collect(),
            Self::Aggregate { group_by, aggs, .. } => group_by
                .iter()
                .chain(aggs.iter().filter_map(|a| a.arg.as_ref()))
                .chain(aggs.iter().flat_map(|a| &a.order_by).map(|o| &o.expr))
                .collect(),
            Self::Sort { order_by, .. } => order_by.iter().map(|o| &o.expr).collect(),
            Self::EmptyRelation { .. }
            | Self::SystemScan { .. }
            | Self::Unnest { .. }
            | Self::Distinct { .. }
            | Self::LimitOffset { .. }
            | Self::Union { .. }
            | Self::Recursive { .. }
            | Self::WorkingScan { .. } => Vec::new(),
        }
    }

    /// Returns whether an expression in this plan contains a [`BoundExpr::Outer`].
    fn uses_outer(&self) -> bool {
        self.exprs().into_iter().any(BoundExpr::uses_outer)
            || self.inputs().into_iter().any(Self::uses_outer)
    }

    /// Returns whether this plan reads the previous rows of a `Recursive` node outside it.
    fn uses_working_rows<'p>(&'p self, inside: &mut Vec<&'p WorkingTable>) -> bool {
        match self {
            Self::WorkingScan { working, .. } => {
                !inside.iter().any(|w| Arc::ptr_eq(&w.0, &working.0))
            }
            Self::Recursive {
                base,
                step,
                working,
                ..
            } => {
                inside.push(working);
                let uses = base.uses_working_rows(inside) || step.uses_working_rows(inside);
                inside.pop();
                uses
            }
            _ => (self.inputs().into_iter()).any(|input| input.uses_working_rows(inside)),
        }
    }

    /// Returns the height of this plan and its number of nodes, both including expressions and
    /// subqueries.
    fn measure(&self) -> (usize, usize) {
        fn measure_expr(expr: &BoundExpr) -> (usize, usize) {
            let plan = match expr {
                BoundExpr::Subquery(sub) => Some(sub.plan.measure()),
                _ => None,
            };
            node(
                plan.into_iter()
                    .chain(expr.children().into_iter().map(measure_expr)),
            )
        }
        fn node(parts: impl Iterator<Item = (usize, usize)>) -> (usize, usize) {
            parts.fold((1, 1), |total, part| {
                (total.0.max(part.0 + 1), total.1.saturating_add(part.1))
            })
        }
        let inputs = self.inputs().into_iter().map(Self::measure);
        node(inputs.chain(self.exprs().into_iter().map(measure_expr)))
    }
}

/// Largest height of the plan of a CTE. The parser limits how deep a statement nests, but CTEs
/// that use each other nest although each one is short.
const MAX_CTE_HEIGHT: usize = 100;

/// Number of nodes that a statement may copy by using CTEs. Without a limit, a short statement
/// in which each CTE uses the one before twice would fill the memory.
const MAX_CTE_COPIES: usize = 100_000;

/// Number of queries that a statement may contain. Some are bound more than once, which adds
/// up when they are nested.
const MAX_QUERIES: usize = 20_000;

/// Binds a parsed [`SelectStmt`] into a typed [`LogicalPlan`].
pub fn bind_select(
    stmt: &SelectStmt,
    tx: &mut Transaction,
    params: &[Value],
) -> Result<LogicalPlan> {
    let plan = Binder::new(Some(tx), params).select(stmt)?;
    names_as_text(plan)
}

/// Turns columns such as `oid::regclass` into the names that they stand for, before their values
/// leave the query.
pub(crate) fn names_as_text(plan: LogicalPlan) -> Result<LogicalPlan> {
    let is_name = |ty| matches!(ty, DataType::Reg(_));
    let mut schema = plan.schema().clone();
    if !schema.columns.iter().any(|c| is_name(c.data_type)) {
        return Ok(plan);
    }
    let exprs = (0..schema.len())
        .map(|idx| Ok(name_as_text(column_ref(&schema, idx)?)))
        .collect::<Result<_>>()?;
    for column in &mut schema.columns {
        if is_name(column.data_type) {
            column.data_type = DataType::Text;
        }
    }
    Ok(LogicalPlan::Project {
        input: Box::new(plan),
        exprs,
        schema,
    })
}

fn name_as_text(expr: BoundExpr) -> BoundExpr {
    match expr.data_type() {
        DataType::Reg(kind) => BoundExpr::Function {
            name: pg_catalog::output_function(kind).into(),
            args: vec![expr],
        },
        _ => expr,
    }
}

/// Binds `expr::data_type`.
fn cast(expr: BoundExpr, data_type: DataType) -> BoundExpr {
    if let (BoundExpr::Function { name, args }, DataType::Array(element)) = (&expr, data_type)
        && name == array::CONSTRUCTOR
        && args.is_empty()
        && let Ok(empty) = ArrayValue::new(*element, Vec::new())
    {
        return BoundExpr::Literal(Value::Array(empty));
    }
    let expr = match data_type.value_type() {
        DataType::Text => name_as_text(expr),
        _ => expr,
    };
    BoundExpr::Cast {
        expr: Box::new(expr),
        data_type,
    }
}

/// Binds `expr::data_type` with `bind`.
#[inline(never)]
fn bind_cast(
    expr: &Expr,
    data_type: DataType,
    bind: impl FnOnce(&Expr) -> Result<BoundExpr>,
) -> Result<BoundExpr> {
    let rounded = round_literals(expr, data_type);
    Ok(cast(bind(rounded.as_ref().unwrap_or(expr))?, data_type))
}

/// Rounds the literals in `expr` that become integers as a value of `data_type`, or returns
/// `None` if there are none.
///
/// They are NUMERIC in PostgreSQL, where ties go away from zero, unlike those of the
/// [`Value::Float64`] that they are here.
fn round_literals(expr: &Expr, data_type: DataType) -> Option<Expr> {
    match (expr, data_type) {
        (Expr::Literal(Value::Float64(f)), DataType::Int64) => {
            Some(Expr::Literal(Value::Float64(f.round())))
        }
        (Expr::UnaryOp { op, expr }, DataType::Int64) if *op != UnaryOp::Not => {
            Some(Expr::UnaryOp {
                op: *op,
                expr: Box::new(round_literals(expr, data_type)?),
            })
        }
        (Expr::Array(items), DataType::Array(element)) => {
            let rounded: Vec<_> = (items.iter())
                .map(|item| match item {
                    Expr::Array(_) => round_literals(item, data_type),
                    _ => round_literals(item, *element),
                })
                .collect();
            rounded.iter().any(Option::is_some).then(|| {
                let items = rounded.into_iter().zip(items);
                Expr::Array(items.map(|(r, e)| r.unwrap_or_else(|| e.clone())).collect())
            })
        }
        // `SET a[1] = 2.5`, which can be within another one.
        (Expr::Function { name, args, .. }, DataType::Array(element))
            if name == array::ASSIGN || name == array::ASSIGN_SLICE =>
        {
            let is_slice = name == array::ASSIGN_SLICE;
            let array = round_literals(args.first()?, data_type);
            let value = round_literals(args.get(1)?, if is_slice { data_type } else { *element });
            if array.is_none() && value.is_none() {
                return None;
            }
            let mut changed = expr.clone();
            if let Expr::Function { args, .. } = &mut changed {
                for (arg, rounded) in args.iter_mut().zip([array, value]) {
                    if let Some(rounded) = rounded {
                        *arg = rounded;
                    }
                }
            }
            Some(changed)
        }
        _ => None,
    }
}

/// Binds `ARRAY[...]`.
fn array_of(items: Vec<BoundExpr>) -> Result<BoundExpr> {
    let mut items: Vec<_> = items.into_iter().map(name_as_text).collect();
    let known = items.iter().filter(|e| !is_text_literal(e));
    let mut element = common_type(known.map(BoundExpr::data_type));
    if element == DataType::Null {
        element = common_type(items.iter().map(BoundExpr::data_type));
    }
    if element.element().is_some() {
        // The elements of the inner arrays get a common type, as those of one array do.
        let inner = items.iter().filter_map(|e| e.data_type().element());
        element = common_type(inner).array_of().unwrap_or(element);
    }
    for item in &mut items {
        adapt_literal(item, element)?;
        match (element.element(), item.data_type().element()) {
            (Some(expected), Some(actual)) => check_comparable(expected, actual)?,
            _ => check_comparable(element, item.data_type())?,
        }
        // Elements can have different number or date types. The array gets a common one.
        if item.data_type() != element {
            let other = std::mem::replace(item, BoundExpr::Literal(Value::Null));
            *item = cast(other, element);
        }
    }
    let array = BoundExpr::Function {
        name: array::CONSTRUCTOR.into(),
        args: items,
    };
    // The cast names the type for an array of NULL and for types of the system catalogs.
    Ok(
        match element.array_of().or(element.element().map(|_| element)) {
            Some(data_type) => cast(array, data_type),
            None => array,
        },
    )
}

/// Binds `array[1][2]`, of which the last subscript is on the outside.
fn bind_subscripts(
    mut array: &Expr,
    last: &Expr,
    mut bind: impl FnMut(&Expr) -> Result<BoundExpr>,
) -> Result<BoundExpr> {
    let mut indexes = vec![last];
    while let Expr::Subscript {
        array: inner,
        index,
    } = array
    {
        indexes.push(index);
        array = inner;
    }
    let array = bind(array)?;
    let indexes = indexes.into_iter().rev().map(bind);
    subscript(array, indexes.collect::<Result<_>>()?)
}

/// Binds `array[index]`, with one index for each dimension.
fn subscript(array: BoundExpr, mut indexes: Vec<BoundExpr>) -> Result<BoundExpr> {
    let data_type = array.data_type();
    if data_type != DataType::Null && data_type.element().is_none() {
        return Err(SqlError::TypeMismatch(format!(
            "cannot subscript type {data_type} because it is not an array"
        )));
    }
    for index in &mut indexes {
        adapt_literal(index, DataType::Int64)?;
        if !matches!(
            index.data_type().value_type(),
            DataType::Int64 | DataType::Null
        ) {
            return Err(SqlError::TypeMismatch(
                "an array subscript must be an integer".into(),
            ));
        }
    }
    indexes.insert(0, array);
    Ok(BoundExpr::Function {
        name: array::SUBSCRIPT.into(),
        args: indexes,
    })
}

/// Binds `expr = ANY (array)`, or `expr <> ALL (array)` if negated, which is its opposite even
/// with NULLs.
fn in_array(mut expr: BoundExpr, array: BoundExpr, negated: bool) -> Result<BoundExpr> {
    match array.data_type() {
        DataType::Null => {}
        DataType::Array(element) => {
            adapt_literal(&mut expr, *element)?;
            check_comparable(expr.data_type(), *element)?;
        }
        other => return Err(not_an_array(other)),
    }
    let found = BoundExpr::Function {
        name: array::ANY.into(),
        args: vec![expr, array],
    };
    Ok(if negated {
        BoundExpr::UnaryOp {
            op: UnaryOp::Not,
            expr: Box::new(found),
        }
    } else {
        found
    })
}

/// Binds a standalone expression against `schema`. It cannot contain subqueries.
pub fn bind_expr(expr: &Expr, schema: &Schema, params: &[Value]) -> Result<BoundExpr> {
    Binder::new(None, params).expr(expr, schema)
}

/// Like [`bind_expr`], for a statement whose transaction began at `now`.
pub(crate) fn bind_expr_at(
    expr: &Expr,
    schema: &Schema,
    params: &[Value],
    now: i64,
) -> Result<BoundExpr> {
    Binder::without_tables(params, now).expr(expr, schema)
}

/// Binds the items of a `RETURNING` clause.
pub(crate) fn bind_returning(
    items: &[SelectItem],
    input_schema: &Schema,
    params: &[Value],
    now: i64,
) -> Result<Projection> {
    Binder::without_tables(params, now).projection(items, input_schema)
}

/// Bound select items: expressions, their schema, and the position of each alias.
pub(crate) type Projection = (Vec<BoundExpr>, Schema, Vec<(String, usize)>);

/// A query around the one being bound.
struct OuterScope {
    schema: Schema,
    /// What the inner query uses of it, by slot number.
    captured: Vec<BoundExpr>,
}

struct BoundCte {
    name: String,
    plan: LogicalPlan,
    size: usize,
    /// Number of queries around the `WITH` clause.
    level: usize,
    used: bool,
}

/// Resolves the names in a statement.
pub(crate) struct Binder<'a> {
    /// Where to look up tables. Without it, subqueries are refused.
    tx: Option<&'a mut Transaction>,
    params: &'a [Value],
    /// Value of `now()`.
    now: Option<i64>,
    /// The queries around the current one, outermost first.
    outer: Vec<OuterScope>,
    /// The CTEs in scope. Later ones hide earlier ones.
    ctes: Vec<BoundCte>,
    /// If set, parameters without a value are allowed in `LIMIT` and `OFFSET` and listed here.
    limit_params: Option<Vec<usize>>,
    queries: usize,
    cte_copies: usize,
}

impl<'a> Binder<'a> {
    pub(crate) fn new(tx: Option<&'a mut Transaction>, params: &'a [Value]) -> Self {
        Self {
            now: tx.as_deref().map(Transaction::started),
            tx,
            params,
            outer: Vec::new(),
            ctes: Vec::new(),
            limit_params: None,
            queries: 0,
            cte_copies: 0,
        }
    }

    /// A binder that refuses subqueries, for a transaction that began at `now`.
    pub(crate) fn without_tables(params: &'a [Value], now: i64) -> Self {
        Self {
            now: Some(now),
            ..Self::new(None, params)
        }
    }

    /// A binder to find out the types of parameters, whose values are not known yet.
    pub(crate) fn for_inference(tx: &'a mut Transaction) -> Self {
        Self {
            limit_params: Some(Vec::new()),
            ..Self::new(Some(tx), &[])
        }
    }

    /// The time that `now()` has here.
    pub(crate) fn now(&self) -> i64 {
        self.now.unwrap_or_default()
    }

    /// Parameters used in `LIMIT` and `OFFSET`, after [`Binder::for_inference`].
    pub(crate) fn take_limit_params(&mut self) -> Vec<usize> {
        self.limit_params
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub(crate) fn select(&mut self, stmt: &SelectStmt) -> Result<LogicalPlan> {
        self.queries += 1;
        if self.queries > MAX_QUERIES {
            return Err(SqlError::TooComplex("too many nested queries".into()));
        }
        let visible = self.ctes.len();
        let plan = self.with(&stmt.with).and_then(|()| {
            if stmt.unions.is_empty() {
                self.select_body(stmt, &stmt.order_by)
            } else {
                self.union(stmt)
            }
        });
        self.ctes.truncate(visible);
        self.limit(plan?, stmt)
    }

    /// Adds the queries of a `WITH` clause to the scope.
    pub(crate) fn with(&mut self, with: &With) -> Result<()> {
        for (idx, cte) in with.ctes.iter().enumerate() {
            let earlier = with.ctes.get(..idx).unwrap_or_default();
            if earlier
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(&cte.name))
            {
                return Err(SqlError::DuplicateTable(cte.name.clone()));
            }
            let plan = if with.recursive && !cte.query.unions.is_empty() {
                self.recursive_cte(cte)?
            } else {
                let plan = self.select(&cte.query)?;
                rename_columns(plan, &cte.name, &cte.columns)?
            };
            self.add_cte(&cte.name, plan)?;
        }
        Ok(())
    }

    fn add_cte(&mut self, name: &str, plan: LogicalPlan) -> Result<()> {
        let (height, size) = plan.measure();
        if height > MAX_CTE_HEIGHT {
            return Err(SqlError::TooComplex(format!(
                "the WITH query \"{name}\" nests too deep"
            )));
        }
        self.ctes.push(BoundCte {
            name: name.to_ascii_lowercase(),
            plan,
            size,
            level: self.outer.len(),
            used: false,
        });
        Ok(())
    }

    /// Binds `base UNION [ALL] step`, where `step` may use the name of the query itself.
    fn recursive_cte(&mut self, cte: &Cte) -> Result<LogicalPlan> {
        let mut base = cte.query.clone();
        let Some(step) = base.unions.pop() else {
            return self.select(&base);
        };
        let has_tail = !base.order_by.is_empty() || base.limit.is_some() || base.offset.is_some();
        base.order_by.clear();
        (base.limit, base.offset) = (None, None);
        let visible = self.ctes.len();
        // The clause may be used by both parts.
        self.with(&base.with)?;
        base.with = With::default();

        let base = rename_columns(self.select(&base)?, &cte.name, &cte.columns)?;
        let working = WorkingTable::default();
        self.add_cte(
            &cte.name,
            LogicalPlan::WorkingScan {
                working: working.clone(),
                schema: base.schema().clone(),
            },
        )?;
        let step_plan = self.select(&step.query)?;
        let is_recursive = self.ctes.pop().is_some_and(|c| c.used);
        self.ctes.truncate(visible);
        if !is_recursive {
            let plan = self.select(&cte.query)?;
            return rename_columns(plan, &cte.name, &cte.columns);
        }
        if has_tail {
            return Err(SqlError::Unsupported(
                "ORDER BY, LIMIT and OFFSET are not supported in a recursive query".into(),
            ));
        }

        let names = base.schema().clone();
        let (mut plans, schema) = match_union_types(vec![base, step_plan])?;
        let (Some(step_plan), Some(base)) = (plans.pop(), plans.pop()) else {
            return Err(SqlError::Internal(
                "missing part of a recursive query".into(),
            ));
        };
        for (before, after) in names.columns.iter().zip(&schema.columns) {
            // The step was bound with the types of the base.
            if before.data_type != after.data_type {
                return Err(SqlError::TypeMismatch(format!(
                    "recursive query \"{}\" column \"{}\" has type {} in the first part but {} overall",
                    cte.name, before.name, before.data_type, after.data_type
                )));
            }
        }
        Ok(LogicalPlan::Recursive {
            base: Box::new(base),
            step: Box::new(step_plan),
            working,
            all: step.all,
            schema: names,
        })
    }

    /// Binds a `SELECT` with `UNION`, up to and including its `ORDER BY`.
    fn union(&mut self, stmt: &SelectStmt) -> Result<LogicalPlan> {
        let mut inputs = vec![self.select_body(stmt, &[])?];
        for arm in &stmt.unions {
            inputs.push(self.select(&arm.query)?);
        }
        let (mut inputs, schema) = match_union_types(inputs)?;
        // A `UNION` without `ALL` removes the duplicates of everything before it, so only the
        // last one counts.
        if let Some(last) = stmt.unions.iter().rposition(|arm| !arm.all) {
            let rest = inputs.split_off(last + 2);
            let distinct = LogicalPlan::Distinct {
                input: Box::new(LogicalPlan::Union {
                    inputs,
                    schema: schema.clone(),
                }),
                schema: schema.clone(),
            };
            inputs = std::iter::once(distinct).chain(rest).collect();
        }
        let mut plan = LogicalPlan::Union { inputs, schema };
        if let LogicalPlan::Union { inputs, .. } = &mut plan
            && inputs.len() == 1
            && let Some(only) = inputs.pop()
        {
            plan = only;
        }
        if stmt.order_by.is_empty() {
            return Ok(plan);
        }

        let schema = plan.schema().clone();
        let mut order_by = Vec::with_capacity(stmt.order_by.len());
        for o in &stmt.order_by {
            let expr = match select_position(&o.expr, "ORDER BY", schema.len())? {
                Some(index) => column_ref(&schema, index)?,
                None if is_constant(&o.expr) => {
                    return Err(SqlError::Parse("non-integer constant in ORDER BY".into()));
                }
                None => self.expr(&o.expr, &schema)?,
            };
            order_by.push(BoundOrderBy {
                expr,
                asc: o.asc,
                nulls_first: o.nulls_first.unwrap_or(!o.asc),
            });
        }
        Ok(LogicalPlan::Sort {
            input: Box::new(plan),
            order_by,
            schema,
        })
    }

    fn limit(&mut self, plan: LogicalPlan, stmt: &SelectStmt) -> Result<LogicalPlan> {
        if stmt.limit.is_none() && stmt.offset.is_none() {
            return Ok(plan);
        }
        let limit = self.limit_value(stmt.limit.as_ref(), "LIMIT")?;
        let offset = self
            .limit_value(stmt.offset.as_ref(), "OFFSET")?
            .unwrap_or(0);
        let schema = plan.schema().clone();
        Ok(LogicalPlan::LimitOffset {
            input: Box::new(plan),
            limit,
            offset,
            schema,
        })
    }

    fn limit_value(&mut self, expr: Option<&Expr>, clause: &str) -> Result<Option<usize>> {
        let Some(expr) = expr else {
            return Ok(None);
        };
        if let (Expr::Param(n), Some(open)) = (expr, &mut self.limit_params) {
            open.push(*n);
            return Ok(None);
        }
        usize::try_from(eval_const_int(expr, self.params)?)
            .map(Some)
            .map_err(|_| SqlError::InvalidValue(format!("{clause} must not be negative")))
    }

    /// Binds a table, CTE or subquery in `FROM`.
    fn table_factor(&mut self, factor: &TableFactor) -> Result<LogicalPlan> {
        let alias = factor.alias.as_deref().unwrap_or(&factor.name);
        if let Some(query) = &factor.subquery {
            let plan = self.select(query)?;
            return rename_columns(plan, alias, &factor.columns);
        }
        let level = self.outer.len();
        let name = &factor.name;
        let ctes = self.ctes.iter_mut().rev();
        if factor.schema.is_none()
            && let Some(cte) = ctes.into_iter().find(|c| c.name.eq_ignore_ascii_case(name))
        {
            if cte.level != level && cte.plan.uses_outer() {
                return Err(SqlError::Unsupported(format!(
                    "the WITH query \"{name}\" uses columns of an outer query, so a subquery cannot use it"
                )));
            }
            if cte.level != level && cte.plan.uses_working_rows(&mut Vec::new()) {
                return Err(SqlError::Unsupported(format!(
                    "recursive reference to query \"{name}\" must not appear within a subquery"
                )));
            }
            cte.used = true;
            self.cte_copies = self.cte_copies.saturating_add(cte.size);
            if self.cte_copies > MAX_CTE_COPIES {
                return Err(SqlError::TooComplex(
                    "the WITH queries expand to too many steps".into(),
                ));
            }
            return rename_columns(cte.plan.clone(), alias, &factor.columns);
        }
        let tx = self
            .tx
            .as_deref_mut()
            .ok_or_else(|| SqlError::Internal("no catalog to look up a table".into()))?;
        let alias = alias.to_ascii_lowercase();
        let scan = match pg_catalog::resolve(tx, factor.schema.as_deref(), name)? {
            Relation::User(table) => LogicalPlan::Scan {
                schema: table.to_schema(Some(&alias)),
                table,
                alias: alias.clone(),
                filter: None,
                projection: None,
            },
            Relation::System(table) => LogicalPlan::SystemScan {
                table,
                alias: alias.clone(),
                schema: table.to_schema(&alias),
            },
            Relation::Sequence(sequence) => {
                let plan = self.select(&pg_catalog::sequence_query(&sequence))?;
                return rename_columns(plan, &alias, &factor.columns);
            }
        };
        if factor.columns.is_empty() {
            Ok(scan)
        } else {
            rename_columns(scan, &alias, &factor.columns)
        }
    }

    /// Binds a query inside an expression over `schema`. Also returns what it uses of the
    /// surrounding row.
    fn subquery(
        &mut self,
        query: &SelectStmt,
        schema: &Schema,
    ) -> Result<(Arc<LogicalPlan>, Vec<BoundExpr>)> {
        if self.tx.is_none() {
            return Err(SqlError::Unsupported(
                "subqueries are not supported in DEFAULT, RETURNING and ON CONFLICT".into(),
            ));
        }
        self.outer.push(OuterScope {
            schema: schema.clone(),
            captured: Vec::new(),
        });
        let plan = self.select(query);
        let captured = self.outer.pop().map(|s| s.captured).unwrap_or_default();
        Ok((Arc::new(plan?), captured))
    }

    /// Resolves a column of `schema`, or else of the closest query around that has it.
    fn column(&mut self, schema: &Schema, table: Option<&str>, name: &str) -> Result<BoundExpr> {
        match resolve_column(schema, table, name) {
            Err(SqlError::UndefinedColumn(column)) => self
                .capture(self.outer.len(), table, name)?
                .ok_or(SqlError::UndefinedColumn(column)),
            resolved => resolved,
        }
    }

    /// Resolves a name without parentheses: a column, or else a function such as `CURRENT_DATE`.
    fn column_or_time(
        &mut self,
        schema: &Schema,
        table: Option<&str>,
        name: &str,
    ) -> Result<BoundExpr> {
        match (self.column(schema, table, name), table) {
            (Err(SqlError::UndefinedColumn(column)), None) => match CurrentTime::from_word(name) {
                Some(function) => self.time(function),
                None => Err(SqlError::UndefinedColumn(column)),
            },
            (resolved, _) => resolved,
        }
    }

    fn time(&self, function: CurrentTime) -> Result<BoundExpr> {
        let now = self.now.ok_or_else(|| {
            SqlError::Unsupported("the current time cannot be used within this expression".into())
        })?;
        Ok(BoundExpr::Literal(function.value(now)))
    }

    /// Returns the value of a call such as `now()`, or `None` for other functions.
    fn time_call(&self, name: &str, args: &[Expr]) -> Option<Result<BoundExpr>> {
        let function = CurrentTime::from_name(name)?;
        Some(if args.is_empty() {
            self.time(function)
        } else {
            Err(SqlError::Unsupported(format!("{name} takes no arguments")))
        })
    }

    /// Resolves a column of the innermost of the first `level` outer queries that has it.
    fn capture(
        &mut self,
        level: usize,
        table: Option<&str>,
        name: &str,
    ) -> Result<Option<BoundExpr>> {
        let Some(idx) = level.checked_sub(1) else {
            return Ok(None);
        };
        let resolved = match self.outer.get(idx) {
            Some(scope) => resolve_column(&scope.schema, table, name),
            None => return Ok(None),
        };
        let found = match resolved {
            Ok(column) => column,
            Err(SqlError::UndefinedColumn(_)) => match self.capture(idx, table, name)? {
                Some(outer) => outer,
                None => return Ok(None),
            },
            Err(e) => return Err(e),
        };
        let Some(scope) = self.outer.get_mut(idx) else {
            return Ok(None);
        };
        let data_type = found.data_type();
        let slot = match scope.captured.iter().position(|e| *e == found) {
            Some(slot) => slot,
            None => {
                scope.captured.push(found);
                scope.captured.len() - 1
            }
        };
        Ok(Some(BoundExpr::Outer {
            slot,
            name: name.to_ascii_lowercase(),
            data_type,
        }))
    }

    /// Binds a single `SELECT` up to and including `order_by`.
    fn select_body(
        &mut self,
        stmt: &SelectStmt,
        order_items: &[OrderByItem],
    ) -> Result<LogicalPlan> {
        // 1. FROM + JOINs
        let mut plan = if let Some(ref from) = stmt.from {
            let mut node = self.table_factor(from)?;
            for j in &stmt.joins {
                let right_node = self.table_factor(&j.table)?;
                let merged_schema = node.schema().merge(right_node.schema());
                let on = match &j.on {
                    Some(expr) => Some(self.expr(expr, &merged_schema)?),
                    None => None,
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
            let pred = self.expr(sel, plan.schema())?;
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
            || order_items.iter().any(|o| expr_contains_agg(&o.expr));

        let mut alias_map: Vec<(String, usize)> = Vec::new();
        let pre_proj_schema = plan.schema().clone();
        // `ORDER BY` items over aggregates or grouped columns, by position in the clause.
        let mut agg_order_exprs: Vec<Option<BoundExpr>> = Vec::new();
        let projected_exprs;

        if has_agg {
            let input_schema = plan.schema().clone();
            let mut group_by = Vec::with_capacity(stmt.group_by.len());
            let mut agg_schema_cols = Vec::new();
            for gb in &stmt.group_by {
                let gb = match select_position(gb, "GROUP BY", stmt.projection.len())? {
                    Some(idx) => match stmt.projection.get(idx) {
                        Some(SelectItem::Expr { expr, .. }) => expr,
                        _ => {
                            return Err(SqlError::Parse(
                                "wildcard projection not allowed with GROUP BY/aggregates".into(),
                            ));
                        }
                    },
                    None => gb,
                };
                let bound = self.expr(gb, &input_schema)?;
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
                        let bound = self.agg_expr(expr, &input_schema, &group_by, &mut aggs)?;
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
                Some(h) => Some(self.agg_expr(h, &input_schema, &group_by, &mut aggs)?),
                None => None,
            };

            // Aggregates used only in ORDER BY must be collected here too.
            let proj_schema = Schema::new(proj_cols);
            for o in order_items {
                let on_output = select_position(&o.expr, "ORDER BY", proj_schema.len())?.is_some()
                    || is_constant(&o.expr)
                    || self.order_expr(o, &proj_schema, &alias_map).is_ok();
                agg_order_exprs.push(if on_output {
                    None
                } else {
                    Some(self.agg_expr(&o.expr, &input_schema, &group_by, &mut aggs)?)
                });
            }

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

            projected_exprs = proj_exprs.clone();
            plan = LogicalPlan::Project {
                input: Box::new(plan),
                exprs: proj_exprs,
                schema: proj_schema,
            };
        } else {
            // Non-aggregate projection
            let (proj_exprs, proj_schema);
            (proj_exprs, proj_schema, alias_map) =
                self.projection(&stmt.projection, plan.schema())?;
            projected_exprs = proj_exprs.clone();
            plan = project_sets(plan, proj_exprs, proj_schema);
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
        if !order_items.is_empty() {
            let out_schema = plan.schema().clone();
            let orig_col_count = out_schema.len();
            let mut order_by = Vec::with_capacity(order_items.len());
            let mut extra_exprs: Vec<BoundExpr> = Vec::new();

            for (item_idx, o) in order_items.iter().enumerate() {
                let nulls_first = o.nulls_first.unwrap_or(!o.asc);
                if let Some(index) = select_position(&o.expr, "ORDER BY", orig_col_count)?
                    && let Some(col) = out_schema.columns.get(index)
                {
                    order_by.push(BoundOrderBy {
                        expr: BoundExpr::Column {
                            index,
                            name: col.name.clone(),
                            data_type: col.data_type,
                        },
                        asc: o.asc,
                        nulls_first,
                    });
                    continue;
                }
                if is_constant(&o.expr) {
                    return Err(SqlError::Parse("non-integer constant in ORDER BY".into()));
                }
                let bound = match self.order_expr(o, &out_schema, &alias_map) {
                    Ok(b) => b,
                    Err(_) => {
                        let extra = match agg_order_exprs.get_mut(item_idx).and_then(Option::take) {
                            Some(bound) => bound,
                            None => self.expr(&o.expr, &pre_proj_schema)?,
                        };
                        let data_type = extra.data_type();
                        let projected = projected_exprs.iter().position(|e| is_same(e, &extra));
                        let index = match projected {
                            Some(idx) => idx,
                            None if stmt.distinct => {
                                return Err(SqlError::InvalidColumnReference(
                                    "for SELECT DISTINCT, ORDER BY expressions must appear in select list"
                                        .into(),
                                ));
                            }
                            None if matches!(plan, LogicalPlan::Unnest { .. }) => {
                                return Err(SqlError::Unsupported(
                                    "with unnest, generate_subscripts or generate_series, ORDER BY expressions must appear in the select list"
                                        .into(),
                                ));
                            }
                            None => {
                                extra_exprs.push(extra);
                                orig_col_count + extra_exprs.len() - 1
                            }
                        };
                        BoundExpr::Column {
                            index,
                            name: expr_default_name(&o.expr),
                            data_type,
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

        Ok(plan)
    }

    /// Binds the items of a `SELECT` without aggregates, or of a `RETURNING` clause.
    fn projection(&mut self, items: &[SelectItem], input_schema: &Schema) -> Result<Projection> {
        let mut alias_map = Vec::new();
        let mut proj_exprs = Vec::new();
        let mut proj_cols = Vec::new();
        for item in items {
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
                    let bound = self.expr(expr, input_schema)?;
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
        Ok((proj_exprs, Schema::new(proj_cols), alias_map))
    }

    /// Returns the elements of an array literal or parameter. Those without a type of their own
    /// are text literals, which take the type of what they are compared with.
    fn array_items(&self, array: &Expr, element: Option<DataType>) -> Result<Vec<BoundExpr>> {
        let value = match array {
            Expr::Literal(value) => value,
            Expr::Param(n) => match self.params.get(n.saturating_sub(1)) {
                Some(value) => value,
                None => {
                    let element = element.unwrap_or(DataType::Null);
                    return Ok(vec![BoundExpr::ArrayParam(*n, element)]);
                }
            },
            _ => return Err(SqlError::Internal("unexpected array expression".into())),
        };
        match value {
            // Comparing with a NULL array gives NULL, like comparing with a NULL element.
            Value::Null => Ok(vec![BoundExpr::Literal(Value::Null)]),
            Value::Array(array) => (array.items().iter())
                .map(|item| match element {
                    Some(ty) => Ok(BoundExpr::Literal(item.cast_to(ty)?)),
                    None => Ok(BoundExpr::Literal(item.clone())),
                })
                .collect(),
            Value::Text(text) => (array::parse(text)?.0)
                .into_iter()
                .map(|item| {
                    let item = BoundExpr::Literal(item.map_or(Value::Null, Value::Text));
                    match (item, element) {
                        // Not a literal of an open type any more.
                        (item, Some(DataType::Text)) => Ok(BoundExpr::Cast {
                            expr: Box::new(item),
                            data_type: DataType::Text,
                        }),
                        (BoundExpr::Literal(value), Some(ty)) => {
                            Ok(BoundExpr::Literal(value.cast_to(ty)?))
                        }
                        (item, _) => Ok(item),
                    }
                })
                .collect(),
            other => Err(not_an_array(other.data_type())),
        }
    }

    /// Like [`Binder::expr`], for a value that is stored in a column of type `data_type`.
    pub(crate) fn assigned(
        &mut self,
        expr: &Expr,
        data_type: DataType,
        schema: &Schema,
    ) -> Result<BoundExpr> {
        let rounded = round_literals(expr, data_type);
        self.expr(rounded.as_ref().unwrap_or(expr), schema)
    }

    /// Binds an expression over `schema`, without aggregates.
    pub(crate) fn expr(&mut self, expr: &Expr, schema: &Schema) -> Result<BoundExpr> {
        match expr {
            Expr::Literal(v) => Ok(BoundExpr::Literal(v.clone())),
            Expr::Param(n) => {
                if let Some(v) = self.params.get(n.saturating_sub(1)) {
                    Ok(BoundExpr::Literal(v.clone()))
                } else {
                    Ok(BoundExpr::Param(*n))
                }
            }
            Expr::Column { table, name } => self.column_or_time(schema, table.as_deref(), name),
            Expr::Default => Err(default_not_allowed()),
            Expr::UnaryOp { op, expr } => Ok(BoundExpr::UnaryOp {
                op: *op,
                expr: Box::new(self.expr(expr, schema)?),
            }),
            Expr::BinaryOp { left, op, right } => adapt(BoundExpr::BinaryOp {
                left: operand(*op, left, self.expr(left, schema)?),
                op: *op,
                right: operand(*op, right, self.expr(right, schema)?),
            }),
            Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
                expr: Box::new(self.expr(expr, schema)?),
                negated: *negated,
            }),
            Expr::InList {
                expr,
                list,
                negated,
            } => adapt(BoundExpr::InList {
                expr: Box::new(self.expr(expr, schema)?),
                list: list
                    .iter()
                    .map(|e| self.expr(e, schema))
                    .collect::<Result<_>>()?,
                negated: *negated,
            }),
            Expr::InArray {
                expr,
                array,
                negated,
                ..
            } if !is_array_value(array) => in_array(
                self.expr(expr, schema)?,
                self.expr(array, schema)?,
                *negated,
            ),
            Expr::InArray {
                expr,
                array,
                element,
                negated,
            } => adapt(BoundExpr::InList {
                expr: Box::new(self.expr(expr, schema)?),
                list: self.array_items(array, *element)?,
                negated: *negated,
            }),
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => adapt(BoundExpr::Between {
                expr: Box::new(self.expr(expr, schema)?),
                low: Box::new(self.expr(low, schema)?),
                high: Box::new(self.expr(high, schema)?),
                negated: *negated,
            }),
            Expr::Like {
                expr,
                pattern,
                negated,
            } => Ok(BoundExpr::Like {
                expr: Box::new(self.expr(expr, schema)?),
                pattern: Box::new(self.expr(pattern, schema)?),
                negated: *negated,
            }),
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => adapt(BoundExpr::Case {
                operand: operand
                    .as_ref()
                    .map(|e| self.expr(e, schema).map(Box::new))
                    .transpose()?,
                when_then: when_then
                    .iter()
                    .map(|(w, t)| Ok((self.expr(w, schema)?, self.expr(t, schema)?)))
                    .collect::<Result<_>>()?,
                else_expr: else_expr
                    .as_ref()
                    .map(|e| self.expr(e, schema).map(Box::new))
                    .transpose()?,
            }),
            Expr::Cast { expr, data_type } => bind_cast(expr, *data_type, |e| self.expr(e, schema)),
            Expr::Array(items) => array_of(
                (items.iter())
                    .map(|e| self.expr(e, schema))
                    .collect::<Result<_>>()?,
            ),
            Expr::Subscript { array, index } => {
                bind_subscripts(array, index, |e| self.expr(e, schema))
            }
            Expr::Subquery(_)
            | Expr::ArraySubquery(_)
            | Expr::Exists(_)
            | Expr::InSubquery { .. } => self.subquery_expr(expr, schema),
            Expr::Function {
                name,
                args,
                order_by,
                ..
            } => {
                if let Some(time) = self.time_call(name, args) {
                    return time;
                }
                if AggFunc::from_name(name).is_some() {
                    return Err(SqlError::Parse(format!(
                        "aggregate function {name} is not allowed in this context"
                    )));
                }
                reject_order_by(name, order_by)?;
                adapt(BoundExpr::Function {
                    name: name.to_ascii_uppercase(),
                    args: args
                        .iter()
                        .map(|a| self.expr(a, schema))
                        .collect::<Result<_>>()?,
                })
            }
        }
    }

    // The functions for subqueries are separate from the others to keep the stack use of the
    // recursion over ordinary expressions low.

    fn subquery_expr(&mut self, expr: &Expr, schema: &Schema) -> Result<BoundExpr> {
        let (kind, query) = match expr {
            Expr::Subquery(query) => (SubqueryKind::Scalar, query),
            Expr::Exists(query) => (SubqueryKind::Exists, query),
            Expr::ArraySubquery(query) => (SubqueryKind::Array, query),
            Expr::InSubquery {
                expr,
                query,
                negated,
            } => {
                let kind = SubqueryKind::In {
                    expr: self.expr(expr, schema)?,
                    negated: *negated,
                };
                (kind, query)
            }
            _ => return Err(SqlError::Internal("not a subquery".into())),
        };
        let (plan, args) = self.subquery(query, schema)?;
        new_subquery(kind, plan, args)
    }

    fn grouped_subquery_expr(
        &mut self,
        expr: &Expr,
        input_schema: &Schema,
        group_by: &[BoundExpr],
        aggs: &mut Vec<BoundAgg>,
    ) -> Result<BoundExpr> {
        let (kind, query) = match expr {
            Expr::Subquery(query) => (SubqueryKind::Scalar, query),
            Expr::Exists(query) => (SubqueryKind::Exists, query),
            Expr::ArraySubquery(query) => (SubqueryKind::Array, query),
            Expr::InSubquery {
                expr,
                query,
                negated,
            } => {
                let kind = SubqueryKind::In {
                    expr: self.agg_expr(expr, input_schema, group_by, aggs)?,
                    negated: *negated,
                };
                (kind, query)
            }
            _ => return Err(SqlError::Internal("not a subquery".into())),
        };
        let (plan, args) = self.subquery(query, input_schema)?;
        new_subquery(kind, plan, grouped_args(args, group_by)?)
    }

    fn agg_expr(
        &mut self,
        expr: &Expr,
        input_schema: &Schema,
        group_by: &[BoundExpr],
        aggs: &mut Vec<BoundAgg>,
    ) -> Result<BoundExpr> {
        // Direct aggregate function call.
        if let Expr::Function {
            name,
            args,
            distinct,
            wildcard,
            ..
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
                Some(self.expr(first, input_schema)?)
            };
            let agg = BoundAgg {
                func,
                order_by: self.aggregate_order(func, bound_arg.as_ref(), expr, input_schema)?,
                arg: bound_arg,
                distinct: *distinct,
                output_name: name.to_ascii_lowercase(),
            };
            let data_type = agg.data_type();
            let output_name = agg.output_name.clone();
            let position = aggs.iter().position(|a| is_same(a, &agg));
            let agg_idx = group_by.len() + position.unwrap_or(aggs.len());
            if position.is_none() {
                aggs.push(agg);
            }
            return Ok(BoundExpr::Column {
                index: agg_idx,
                name: output_name,
                data_type,
            });
        }

        // Check if the expression matches one of the GROUP BY expressions.
        if let Ok(candidate) = self.expr(expr, input_schema)
            && let Some(gb_idx) = group_by.iter().position(|g| g == &candidate)
        {
            return Ok(BoundExpr::Column {
                index: gb_idx,
                name: expr_default_name(expr),
                data_type: candidate.data_type(),
            });
        }

        match expr {
            Expr::Default => Err(default_not_allowed()),
            Expr::Literal(v) => Ok(BoundExpr::Literal(v.clone())),
            Expr::Param(n) => {
                if let Some(v) = self.params.get(n.saturating_sub(1)) {
                    Ok(BoundExpr::Literal(v.clone()))
                } else {
                    Ok(BoundExpr::Param(*n))
                }
            }
            Expr::UnaryOp { op, expr } => Ok(BoundExpr::UnaryOp {
                op: *op,
                expr: Box::new(self.agg_expr(expr, input_schema, group_by, aggs)?),
            }),
            Expr::BinaryOp { left, op, right } => adapt(BoundExpr::BinaryOp {
                left: operand(
                    *op,
                    left,
                    self.agg_expr(left, input_schema, group_by, aggs)?,
                ),
                op: *op,
                right: operand(
                    *op,
                    right,
                    self.agg_expr(right, input_schema, group_by, aggs)?,
                ),
            }),
            Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
                expr: Box::new(self.agg_expr(expr, input_schema, group_by, aggs)?),
                negated: *negated,
            }),
            Expr::InList {
                expr,
                list,
                negated,
            } => adapt(BoundExpr::InList {
                expr: Box::new(self.agg_expr(expr, input_schema, group_by, aggs)?),
                list: list
                    .iter()
                    .map(|e| self.agg_expr(e, input_schema, group_by, aggs))
                    .collect::<Result<_>>()?,
                negated: *negated,
            }),
            Expr::InArray {
                expr,
                array,
                negated,
                ..
            } if !is_array_value(array) => in_array(
                self.agg_expr(expr, input_schema, group_by, aggs)?,
                self.agg_expr(array, input_schema, group_by, aggs)?,
                *negated,
            ),
            Expr::InArray {
                expr,
                array,
                element,
                negated,
            } => adapt(BoundExpr::InList {
                expr: Box::new(self.agg_expr(expr, input_schema, group_by, aggs)?),
                list: self.array_items(array, *element)?,
                negated: *negated,
            }),
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => adapt(BoundExpr::Between {
                expr: Box::new(self.agg_expr(expr, input_schema, group_by, aggs)?),
                low: Box::new(self.agg_expr(low, input_schema, group_by, aggs)?),
                high: Box::new(self.agg_expr(high, input_schema, group_by, aggs)?),
                negated: *negated,
            }),
            Expr::Like {
                expr,
                pattern,
                negated,
            } => Ok(BoundExpr::Like {
                expr: Box::new(self.agg_expr(expr, input_schema, group_by, aggs)?),
                pattern: Box::new(self.agg_expr(pattern, input_schema, group_by, aggs)?),
                negated: *negated,
            }),
            Expr::Cast { expr, data_type } => bind_cast(expr, *data_type, |e| {
                self.agg_expr(e, input_schema, group_by, aggs)
            }),
            Expr::Array(items) => array_of(
                (items.iter())
                    .map(|e| self.agg_expr(e, input_schema, group_by, aggs))
                    .collect::<Result<_>>()?,
            ),
            Expr::Subscript { array, index } => bind_subscripts(array, index, |e| {
                self.agg_expr(e, input_schema, group_by, aggs)
            }),
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => adapt(BoundExpr::Case {
                operand: operand
                    .as_ref()
                    .map(|e| self.agg_expr(e, input_schema, group_by, aggs).map(Box::new))
                    .transpose()?,
                when_then: when_then
                    .iter()
                    .map(|(w, t)| {
                        Ok((
                            self.agg_expr(w, input_schema, group_by, aggs)?,
                            self.agg_expr(t, input_schema, group_by, aggs)?,
                        ))
                    })
                    .collect::<Result<_>>()?,
                else_expr: else_expr
                    .as_ref()
                    .map(|e| self.agg_expr(e, input_schema, group_by, aggs).map(Box::new))
                    .transpose()?,
            }),
            Expr::Function {
                name,
                args,
                order_by,
                ..
            } => {
                reject_order_by(name, order_by)?;
                adapt(BoundExpr::Function {
                    name: name.to_ascii_uppercase(),
                    args: args
                        .iter()
                        .map(|a| self.agg_expr(a, input_schema, group_by, aggs))
                        .collect::<Result<_>>()?,
                })
            }
            Expr::Subquery(_)
            | Expr::ArraySubquery(_)
            | Expr::Exists(_)
            | Expr::InSubquery { .. } => {
                self.grouped_subquery_expr(expr, input_schema, group_by, aggs)
            }
            Expr::Column { table, name } => {
                let column = self.column_or_time(input_schema, table.as_deref(), name)?;
                if column.uses_outer() || matches!(column, BoundExpr::Literal(_)) {
                    return Ok(column);
                }
                Err(SqlError::Parse(format!(
                    "column \"{name}\" must appear in the GROUP BY clause or be used in an aggregate function"
                )))
            }
        }
    }

    /// Binds the `ORDER BY` inside a call of the aggregate function `func`, and checks that its
    /// argument has a type that it takes.
    #[inline(never)]
    fn aggregate_order(
        &mut self,
        func: AggFunc,
        arg: Option<&BoundExpr>,
        call: &Expr,
        schema: &Schema,
    ) -> Result<Vec<BoundOrderBy>> {
        let Expr::Function {
            name,
            distinct,
            order_by,
            ..
        } = call
        else {
            return Err(SqlError::Internal("not a function call".into()));
        };
        let arg_type = arg.map_or(DataType::Null, BoundExpr::data_type);
        match func {
            AggFunc::ArrayAgg => {
                if let DataType::Reg(_) = arg_type {
                    return Err(SqlError::Unsupported(format!(
                        "arrays of {arg_type} are not supported"
                    )));
                }
                if *distinct && !order_by.is_empty() {
                    return Err(SqlError::Unsupported(
                        "array_agg with both DISTINCT and ORDER BY is not supported".into(),
                    ));
                }
            }
            AggFunc::BoolAnd | AggFunc::BoolOr
                if !matches!(arg_type, DataType::Boolean | DataType::Null) =>
            {
                return Err(SqlError::TypeMismatch(format!(
                    "{name} needs a BOOLEAN, not {arg_type}"
                )));
            }
            _ => {}
        }
        if func != AggFunc::ArrayAgg {
            reject_order_by(name, order_by)?;
        }
        (order_by.iter())
            .map(|o| {
                Ok(BoundOrderBy {
                    expr: self.expr(&o.expr, schema)?,
                    asc: o.asc,
                    nulls_first: o.nulls_first.unwrap_or(!o.asc),
                })
            })
            .collect()
    }

    /// Binds an `ORDER BY` item over the output columns, leaving outer queries aside: columns
    /// that are not selected come before theirs.
    fn order_expr(
        &mut self,
        item: &OrderByItem,
        schema: &Schema,
        alias_map: &[(String, usize)],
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
        let hidden: Vec<Schema> = (self.outer.iter_mut())
            .map(|scope| std::mem::take(&mut scope.schema))
            .collect();
        let bound = self.expr(&item.expr, schema);
        for (scope, schema) in self.outer.iter_mut().zip(hidden) {
            scope.schema = schema;
        }
        bound
    }
}

/// Gives text literals the type of what they are compared or combined with, so that
/// `day = '2024-01-31'` works, and refuses to compare types that do not fit together. Doing so
/// here gives the same result whether or not an index is used later. Results that mix date and
/// time types get their common type.
///
/// Separate from the recursion over expressions to keep its stack use low.
fn adapt(mut node: BoundExpr) -> Result<BoundExpr> {
    if let BoundExpr::BinaryOp {
        left,
        op: BinaryOp::Concat,
        right,
    } = &mut node
        && let Some(name) = array_concat(left, right)
    {
        let args = [left, right].map(|e| std::mem::replace(e.as_mut(), BoundExpr::Param(0)));
        node = BoundExpr::Function {
            name: name.into(),
            args: args.into(),
        };
    }
    match &mut node {
        BoundExpr::BinaryOp { left, op, right } => match op {
            BinaryOp::And | BinaryOp::Or => {}
            BinaryOp::Concat => {
                for operand in [left, right] {
                    let taken = std::mem::replace(operand.as_mut(), BoundExpr::Param(0));
                    **operand = name_as_text(taken);
                }
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
                let (l, r) = (left.data_type(), right.data_type());
                adapt_literal(left, operand_type(*op, r))?;
                adapt_literal(right, operand_type(*op, l))?;
            }
            _ => adapt_operands(left, &mut [right.as_mut()])?,
        },
        BoundExpr::InList { expr, list, .. } => {
            // Dates compare as the most precise type in the list.
            let types = list.iter().map(BoundExpr::data_type);
            let common = common_type(types.chain([expr.data_type()]));
            if common.is_datetime() {
                list.iter_mut().try_for_each(|e| adapt_literal(e, common))?;
            }
            adapt_operands(expr, &mut list.iter_mut().collect::<Vec<_>>())?;
        }
        BoundExpr::Between {
            expr, low, high, ..
        } => adapt_operands(expr, &mut [low.as_mut(), high.as_mut()])?,
        BoundExpr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let mut results = Vec::with_capacity(when_then.len() + 1);
            let mut whens = Vec::with_capacity(when_then.len());
            for (when, then) in when_then {
                whens.push(when);
                results.push(then);
            }
            if let Some(operand) = operand {
                adapt_operands(operand, &mut whens)?;
            }
            results.extend(else_expr.as_deref_mut());
            adapt_results(&mut results)?;
        }
        BoundExpr::Function { name, args } => match name.as_str() {
            "COALESCE" => adapt_results(&mut args.iter_mut().collect::<Vec<_>>())?,
            "NULLIF" => {
                if let [first, rest @ ..] = args.as_mut_slice() {
                    adapt_operands(first, &mut rest.iter_mut().collect::<Vec<_>>())?;
                }
            }
            name => {
                if let Some(signature) = array::signature(name) {
                    adapt_array_call(name, &signature, args)?;
                }
            }
        },
        _ => {}
    }
    Ok(node)
}

/// Boxes the bound form of an operand. A text that was given for a parameter next to `||` is
/// marked as such, since it is one there even if the other operand is an array.
fn operand(op: BinaryOp, source: &Expr, bound: BoundExpr) -> Box<BoundExpr> {
    let is_text = op == BinaryOp::Concat
        && matches!(source, Expr::Param(_))
        && matches!(bound, BoundExpr::Literal(Value::Text(_)));
    Box::new(if is_text {
        cast(bound, DataType::Text)
    } else {
        bound
    })
}

/// Returns the function for `left || right`, if one of them is an array. As in PostgreSQL, a
/// literal without a type is an array too.
fn array_concat(left: &BoundExpr, right: &BoundExpr) -> Option<&'static str> {
    let is_array = |e: &BoundExpr| e.data_type().element().is_some();
    let is_open = |e: &BoundExpr| is_text_literal(e) || e.data_type() == DataType::Null;
    match (is_array(left), is_array(right)) {
        (false, false) => None,
        (true, true) => Some(array::CAT),
        (true, false) if is_open(right) => Some(array::CAT),
        (false, true) if is_open(left) => Some(array::CAT),
        (true, false) => Some(array::APPEND),
        (false, true) => Some(array::PREPEND),
    }
}

/// Gives the arguments of an array function the types that they need.
#[inline(never)]
fn adapt_array_call(name: &str, signature: &Signature, args: &mut [BoundExpr]) -> Result<()> {
    if args.len() < signature.required || args.len() > signature.args.len() {
        return Err(SqlError::Parse(format!(
            "wrong number of arguments for {}",
            name.to_ascii_lowercase()
        )));
    }
    // An assignment never changes the type of the array, which could lose digits of other elements.
    if name == array::ASSIGN
        && let [array, value, ..] = &mut *args
        && let DataType::Array(element) = array.data_type()
        && !is_text_literal(value)
        && !matches!(value.data_type(), DataType::Null | DataType::Array(_))
        && value.data_type() != *element
    {
        let other = std::mem::replace(value, BoundExpr::Param(0));
        *value = cast(other, *element);
    }
    if name == array::ASSIGN_SLICE
        && let [array, value, ..] = &mut *args
        && let (wanted @ DataType::Array(_), given @ DataType::Array(_)) =
            (array.data_type(), value.data_type())
        && wanted != given
    {
        let other = std::mem::replace(value, BoundExpr::Param(0));
        *value = cast(other, wanted);
    }
    let mut element = DataType::Null;
    // Whether all arrays and elements are literals without a type.
    let mut is_open = signature.args.contains(&Arg::Array);
    for (arg, kind) in args.iter().zip(signature.args) {
        if is_text_literal(arg) || matches!(arg, BoundExpr::Literal(Value::Null)) {
            continue;
        }
        let data_type = arg.data_type();
        let found = match (kind, data_type) {
            (Arg::Int | Arg::Text, _) => continue,
            (_, DataType::Null) => DataType::Null,
            (Arg::Array, DataType::Array(element)) => *element,
            (Arg::Array, other) => return Err(not_an_array(other)),
            (Arg::Element, DataType::Array(_)) => return Err(array::nested()),
            (Arg::Element, other) => other,
        };
        is_open = false;
        check_comparable(element, found)?;
        element = common_type([element, found]);
    }
    let is_comparison = array::quantified_name(name);
    if is_open && !is_comparison {
        return Err(SqlError::TypeMismatch(format!(
            "cannot determine the type of the arrays for {}, write for example '{{1}}'::bigint[]",
            name.to_ascii_lowercase()
        )));
    }
    if element == DataType::Null {
        element = DataType::Text;
    }
    if array::is_quantified_pattern(name) && element.value_type() != DataType::Text {
        return Err(SqlError::TypeMismatch(format!(
            "the operator {} requires TEXT operands, got {element}",
            name.split(' ').next().unwrap_or(name)
        )));
    }
    if name == array::STRING_AGG && element.value_type() != DataType::Text {
        return Err(SqlError::TypeMismatch(format!(
            "string_agg needs a TEXT, not {element}"
        )));
    }
    let array = element.array_of();
    for (arg, kind) in args.iter_mut().zip(signature.args) {
        let wanted = match kind {
            Arg::Int => DataType::Int64,
            Arg::Text => DataType::Text,
            Arg::Element => element,
            Arg::Array => array.ok_or_else(|| {
                SqlError::Unsupported(format!("arrays of {element} are not supported"))
            })?,
        };
        adapt_literal(arg, wanted)?;
        let found = arg.data_type();
        if signature.same_type
            && matches!(kind, Arg::Array | Arg::Element)
            && found != wanted
            && found != DataType::Null
        {
            let other = std::mem::replace(arg, BoundExpr::Param(0));
            *arg = cast(other, wanted);
        }
    }
    Ok(())
}

/// Returns the type that a text literal or parameter has in arithmetic with a date or time
/// type `other`, or `other` itself for other types.
pub(crate) const fn operand_type(op: BinaryOp, other: DataType) -> DataType {
    match (op, other) {
        (BinaryOp::Add, other) if other.is_datetime() => DataType::Interval,
        (BinaryOp::Mul, DataType::Interval) => DataType::Int64,
        _ => other,
    }
}

/// Reads `expr` as a value of `ty`, if it is a text literal and `ty` is known.
fn adapt_literal(expr: &mut BoundExpr, ty: DataType) -> Result<()> {
    if !matches!(ty.value_type(), DataType::Null | DataType::Text)
        && let BoundExpr::Literal(value @ Value::Text(_)) = expr
    {
        if let DataType::Reg(_) = ty {
            // The name of an object, which is looked up when the statement runs.
            *expr = cast(expr.clone(), ty);
        } else {
            *value = value.cast_to(ty)?;
        }
    }
    Ok(())
}

/// Adapts `expr` and the `others` that it is compared with. Each literal among these has the
/// type of `expr`, or `expr` has theirs if it is a literal itself.
fn adapt_operands(expr: &mut BoundExpr, others: &mut [&mut BoundExpr]) -> Result<()> {
    if is_text_literal(expr) {
        let known = others.iter().filter(|e| !is_text_literal(e));
        let common = common_type(known.map(|e| e.data_type()));
        adapt_literal(expr, common)?;
    }
    let ty = expr.data_type();
    for other in others {
        adapt_literal(other, ty)?;
        check_comparable(ty, other.data_type())?;
    }
    Ok(())
}

pub(crate) fn default_not_allowed() -> SqlError {
    SqlError::Parse("DEFAULT is not allowed in this context".into())
}

pub(crate) fn not_an_array(found: DataType) -> SqlError {
    SqlError::TypeMismatch(format!("ANY and ALL need an array, not {found}"))
}

fn is_text_literal(expr: &BoundExpr) -> bool {
    matches!(expr, BoundExpr::Literal(Value::Text(_)))
}

fn check_comparable(left: DataType, right: DataType) -> Result<()> {
    let is_unknown = left == DataType::Null || right == DataType::Null;
    let is_same = left.value_type() == right.value_type();
    if is_unknown || is_same || widens(left, right) || widens(right, left) {
        return Ok(());
    }
    Err(SqlError::TypeMismatch(format!(
        "cannot compare {left} and {right}"
    )))
}

/// Adapts expressions of which one becomes the result.
fn adapt_results(exprs: &mut [&mut BoundExpr]) -> Result<()> {
    let mut all_types = exprs.iter().map(|e| e.data_type());
    if let Some(array) = all_types.find(|ty| ty.element().is_some()) {
        for expr in exprs {
            adapt_literal(expr, array)?;
            check_comparable(array, expr.data_type())?;
        }
        return Ok(());
    }
    let types = exprs.iter().map(|e| e.data_type());
    let common = common_type(types.filter(|ty| ty.is_datetime()));
    if !common.is_datetime() {
        return Ok(());
    }
    for expr in exprs {
        adapt_literal(expr, common)?;
        let ty = expr.data_type();
        if ty != common && ty.is_datetime() {
            let inner = std::mem::replace(*expr, BoundExpr::Literal(Value::Null));
            **expr = BoundExpr::Cast {
                expr: Box::new(inner),
                data_type: common,
            };
        }
    }
    Ok(())
}

fn new_subquery(
    mut kind: SubqueryKind,
    plan: Arc<LogicalPlan>,
    args: Vec<BoundExpr>,
) -> Result<BoundExpr> {
    if kind != SubqueryKind::Exists && plan.schema().len() != 1 {
        return Err(SqlError::Parse(
            "subquery must return only one column".into(),
        ));
    }
    if let (SubqueryKind::In { expr, .. }, Some(column)) =
        (&mut kind, plan.schema().columns.first())
    {
        adapt_literal(expr, column.data_type)?;
        check_comparable(expr.data_type(), column.data_type)?;
    }
    if let (SubqueryKind::Array, Some(column)) = (&kind, plan.schema().columns.first())
        && let DataType::Reg(_) = column.data_type
    {
        return Err(SqlError::Unsupported(format!(
            "arrays of {} are not supported",
            column.data_type
        )));
    }
    Ok(BoundExpr::Subquery(Box::new(Subquery {
        kind,
        plan,
        args,
        result: Arc::default(),
        physical: Arc::default(),
    })))
}

/// Turns what a subquery uses of the rows before grouping into columns of the groups.
fn grouped_args(args: Vec<BoundExpr>, group_by: &[BoundExpr]) -> Result<Vec<BoundExpr>> {
    args.into_iter()
        .map(|arg| {
            let BoundExpr::Column {
                name, data_type, ..
            } = &arg
            else {
                return Ok(arg);
            };
            let index = group_by.iter().position(|g| *g == arg).ok_or_else(|| {
                SqlError::Parse(format!(
                    "subquery uses ungrouped column \"{name}\" from outer query"
                ))
            })?;
            Ok(BoundExpr::Column {
                index,
                name: name.clone(),
                data_type: *data_type,
            })
        })
        .collect()
}

fn column_ref(schema: &Schema, index: usize) -> Result<BoundExpr> {
    let column = schema
        .columns
        .get(index)
        .ok_or_else(|| SqlError::Internal("column index out of bounds".into()))?;
    Ok(BoundExpr::Column {
        index,
        name: column.name.clone(),
        data_type: column.data_type,
    })
}

/// Projects `plan` onto its own columns, converted to the types in `schema`.
fn project_as(plan: LogicalPlan, schema: Schema) -> Result<LogicalPlan> {
    let exprs = (schema.columns.iter().enumerate())
        .map(|(idx, target)| {
            let column = column_ref(plan.schema(), idx)?;
            Ok(if column.data_type() == target.data_type {
                column
            } else {
                BoundExpr::Cast {
                    expr: Box::new(column),
                    data_type: target.data_type,
                }
            })
        })
        .collect::<Result<_>>()?;
    Ok(LogicalPlan::Project {
        input: Box::new(plan),
        exprs,
        schema,
    })
}

/// Makes the `SELECT` list `exprs` over `plan`, in which calls of `unnest` and
/// `generate_subscripts` return several rows.
fn project_sets(plan: LogicalPlan, mut exprs: Vec<BoundExpr>, schema: Schema) -> LogicalPlan {
    let mut sets = Vec::new();
    let mut arrays = schema.clone();
    for (idx, expr) in exprs.iter_mut().enumerate() {
        let BoundExpr::Function { name, args } = expr else {
            continue;
        };
        let array = match (name.as_str(), args.as_mut_slice()) {
            ("UNNEST", [array]) if array.data_type().element().is_some() => {
                std::mem::replace(array, BoundExpr::Param(0))
            }
            ("GENERATE_SUBSCRIPTS", args @ [_, _]) => BoundExpr::Function {
                name: array::SUBSCRIPTS.into(),
                args: args.to_vec(),
            },
            ("GENERATE_SERIES", args) => BoundExpr::Function {
                name: array::SERIES.into(),
                args: args.to_vec(),
            },
            // An error when it is called.
            _ => continue,
        };
        if let Some(column) = arrays.columns.get_mut(idx) {
            column.data_type = array.data_type();
        }
        *expr = array;
        sets.push(idx);
    }
    let plan = LogicalPlan::Project {
        input: Box::new(plan),
        exprs,
        schema: arrays,
    };
    if sets.is_empty() {
        return plan;
    }
    LogicalPlan::Unnest {
        input: Box::new(plan),
        sets,
        schema,
    }
}

/// Makes `plan` a table named `table`, with new names for its first columns.
fn rename_columns(plan: LogicalPlan, table: &str, names: &[String]) -> Result<LogicalPlan> {
    let mut schema = plan.schema().clone();
    if names.len() > schema.len() {
        return Err(SqlError::InvalidColumnReference(format!(
            "table \"{table}\" has {} columns available but {} columns specified",
            schema.len(),
            names.len()
        )));
    }
    for (idx, column) in schema.columns.iter_mut().enumerate() {
        column.table = Some(table.to_ascii_lowercase());
        if let Some(name) = names.get(idx) {
            column.name = name.to_ascii_lowercase();
        }
    }
    Ok(match plan {
        LogicalPlan::Project { input, exprs, .. } => LogicalPlan::Project {
            input,
            exprs,
            schema,
        },
        plan => project_as(plan, schema)?,
    })
}

/// Converts the parts of a `UNION` to common column types, and returns its schema.
fn match_union_types(plans: Vec<LogicalPlan>) -> Result<(Vec<LogicalPlan>, Schema)> {
    let mut columns: Vec<SchemaColumn> = (plans.first().iter())
        .flat_map(|plan| &plan.schema().columns)
        .map(|column| SchemaColumn {
            table: None,
            nullable: true,
            ..column.clone()
        })
        .collect();
    for plan in plans.iter().skip(1) {
        let schema = plan.schema();
        if schema.len() != columns.len() {
            return Err(SqlError::Parse(
                "each UNION query must have the same number of columns".into(),
            ));
        }
        for (left, right) in columns.iter_mut().zip(&schema.columns) {
            let data_type = common_type([left.data_type, right.data_type]);
            let fits = |ty| ty == data_type || ty == DataType::Null || widens(ty, data_type);
            if !fits(left.data_type) || !fits(right.data_type) {
                return Err(SqlError::TypeMismatch(format!(
                    "UNION types {} and {} cannot be matched",
                    left.data_type, right.data_type
                )));
            }
            left.data_type = data_type;
        }
    }
    let schema = Schema::new(columns);
    let convert = |plan: LogicalPlan| {
        let differs = |(have, want): (&SchemaColumn, &SchemaColumn)| {
            have.data_type != want.data_type && have.data_type != DataType::Null
        };
        if (plan.schema().columns.iter().zip(&schema.columns)).any(differs) {
            project_as(plan, schema.clone())
        } else {
            Ok(plan)
        }
    };
    let plans = plans.into_iter().map(convert).collect::<Result<_>>()?;
    Ok((plans, schema))
}

/// Returns `true` if two bound nodes are identical. `==` alone treats the literals `2` and
/// `2.0` as equal, although they can lead to different results.
fn is_same<T: PartialEq + std::fmt::Debug>(a: &T, b: &T) -> bool {
    a == b && format!("{a:?}") == format!("{b:?}")
}

/// Returns whether the elements of the right side of `= ANY` are known when it is bound.
fn is_array_value(array: &Expr) -> bool {
    matches!(array, Expr::Literal(_) | Expr::Param(_))
}

fn reject_order_by(function: &str, order_by: &[OrderByItem]) -> Result<()> {
    if order_by.is_empty() {
        return Ok(());
    }
    Err(SqlError::Unsupported(format!(
        "ORDER BY is not supported in a call of {function}"
    )))
}

/// Returns `true` for a literal, including a negated number.
fn is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) => true,
        Expr::UnaryOp {
            op: UnaryOp::Neg,
            expr,
        } => matches!(
            expr.as_ref(),
            Expr::Literal(Value::Int64(_) | Value::Float64(_))
        ),
        _ => false,
    }
}

/// Resolves an integer constant in `GROUP BY` / `ORDER BY` to a zero-based select-list
/// index. Returns `None` for any other expression.
fn select_position(expr: &Expr, clause: &str, count: usize) -> Result<Option<usize>> {
    let position = match expr {
        Expr::Literal(Value::Int64(n)) => *n,
        Expr::UnaryOp {
            op: UnaryOp::Neg,
            expr,
        } => match expr.as_ref() {
            Expr::Literal(Value::Int64(n)) => -*n,
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    usize::try_from(position)
        .ok()
        .and_then(|p| p.checked_sub(1))
        .filter(|&idx| idx < count)
        .map(Some)
        .ok_or_else(|| {
            SqlError::InvalidColumnReference(format!(
                "{clause} position {position} is not in select list"
            ))
        })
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
        Expr::InSubquery { expr, .. } => expr_contains_agg(expr),
        Expr::InArray { expr, array, .. } => expr_contains_agg(expr) || expr_contains_agg(array),
        Expr::Array(items) => items.iter().any(expr_contains_agg),
        Expr::Subscript { array, index } => expr_contains_agg(array) || expr_contains_agg(index),
        // Aggregates inside a subquery belong to it.
        Expr::Subquery(_)
        | Expr::ArraySubquery(_)
        | Expr::Exists(_)
        | Expr::Literal(_)
        | Expr::Column { .. }
        | Expr::Default
        | Expr::Param(_) => false,
    }
}

fn expr_default_name(expr: &Expr) -> String {
    match expr {
        Expr::Column { name, .. } => name.to_ascii_lowercase(),
        Expr::Function { name, .. } if is_function_name(name) => name.to_ascii_lowercase(),
        Expr::Array(_) | Expr::ArraySubquery(_) => "array".into(),
        Expr::Subscript { array, .. } => expr_default_name(array),
        Expr::Function { name, args, .. } if name == array::SLICE => {
            args.first().map_or_else(String::new, expr_default_name)
        }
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
