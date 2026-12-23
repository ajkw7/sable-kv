use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use crate::array;
use crate::datetime;
use crate::error::{Result, SqlError};
use crate::exec::operator::build_with;
use crate::mvcc::Transaction;
use crate::pattern;
use crate::pg_catalog;
use crate::planner::logical::{BoundExpr, LogicalPlan, Subquery, SubqueryKind, SubqueryResult};
use crate::planner::optimizer::optimize;
use crate::planner::physical::plan_physical;
use crate::sql::ast::{BinaryOp, UnaryOp};
use crate::types::{DataType, KeyValue, Value, bigint};

/// The values that stay the same while a plan runs.
#[derive(Clone)]
pub(crate) struct Inputs {
    pub params: Arc<[Value]>,
    /// The values of [`BoundExpr::Outer`], by slot.
    pub outer: Arc<[Value]>,
}

/// What an expression needs besides its row.
struct Env<'a> {
    params: &'a [Value],
    outer: &'a [Value],
    /// Where subqueries read. Constant expressions have none.
    tx: Option<&'a mut Transaction>,
}

/// Evaluates a [`BoundExpr`] without subqueries against a single input row and optional
/// query parameters.
pub fn eval_expr(expr: &BoundExpr, row: &[Value], params: &[Value]) -> Result<Value> {
    eval(
        expr,
        row,
        &mut Env {
            params,
            outer: &[],
            tx: None,
        },
    )
}

/// Like [`eval_expr`], for an expression that may contain subqueries.
pub fn eval_expr_in(
    expr: &BoundExpr,
    row: &[Value],
    params: &[Value],
    tx: &mut Transaction,
) -> Result<Value> {
    eval(
        expr,
        row,
        &mut Env {
            params,
            outer: &[],
            tx: Some(tx),
        },
    )
}

/// Like [`eval_expr_in`], within a plan that may belong to a subquery.
pub(crate) fn eval_with(
    expr: &BoundExpr,
    row: &[Value],
    inputs: &Inputs,
    tx: &mut Transaction,
) -> Result<Value> {
    eval(
        expr,
        row,
        &mut Env {
            params: &inputs.params,
            outer: &inputs.outer,
            tx: Some(tx),
        },
    )
}

fn eval_subquery(sub: &Subquery, row: &[Value], env: &mut Env) -> Result<Value> {
    let operand = match &sub.kind {
        SubqueryKind::In { expr, .. } => eval(expr, row, env)?,
        SubqueryKind::Scalar | SubqueryKind::Exists | SubqueryKind::Array => Value::Null,
    };
    let result = match sub.result.get() {
        Some(result) => result,
        None => {
            let mut args = Vec::with_capacity(sub.args.len());
            for arg in &sub.args {
                args.push(eval(arg, row, env)?);
            }
            let result = run_subquery(sub, args, env)?;
            if !sub.args.is_empty() {
                return subquery_value(&sub.kind, &operand, &result);
            }
            sub.result.get_or_init(|| result)
        }
    };
    subquery_value(&sub.kind, &operand, result)
}

fn run_subquery(sub: &Subquery, args: Vec<Value>, env: &mut Env) -> Result<SubqueryResult> {
    let tx = env
        .tx
        .as_deref_mut()
        .ok_or_else(|| SqlError::Internal("subquery in a constant expression".into()))?;
    let plan = sub
        .physical
        .get_or_init(|| plan_physical(optimize(LogicalPlan::clone(&sub.plan))));
    let inputs = Inputs {
        params: env.params.into(),
        outer: args.into(),
    };
    let mut op = build_with(plan, &inputs);
    match sub.kind {
        SubqueryKind::Exists => Ok(SubqueryResult::Exists(op.next(tx)?.is_some())),
        SubqueryKind::Scalar => {
            let value = op.next(tx)?.and_then(|row| row.into_iter().next());
            if value.is_some() && op.next(tx)?.is_some() {
                return Err(SqlError::CardinalityViolation(
                    "more than one row returned by a subquery used as an expression".into(),
                ));
            }
            Ok(SubqueryResult::Scalar(value.unwrap_or(Value::Null)))
        }
        SubqueryKind::Array => {
            let column = sub.plan.schema().columns.first();
            let element = match column.map(|c| c.data_type) {
                None | Some(DataType::Null) => DataType::Text,
                Some(known) => known,
            };
            let mut items = Vec::new();
            while let Some(row) = op.next(tx)? {
                items.push(row.into_iter().next().unwrap_or(Value::Null));
            }
            let array = array::collect(element, items)?;
            Ok(SubqueryResult::Scalar(Value::Array(array)))
        }
        SubqueryKind::In { .. } => {
            let mut values = HashSet::new();
            let mut has_null = false;
            while let Some(row) = op.next(tx)? {
                match row.into_iter().next() {
                    None | Some(Value::Null) => has_null = true,
                    Some(value) => {
                        values.insert(KeyValue(value));
                    }
                }
            }
            Ok(SubqueryResult::In { values, has_null })
        }
    }
}

fn subquery_value(kind: &SubqueryKind, operand: &Value, result: &SubqueryResult) -> Result<Value> {
    Ok(match (kind, result) {
        (SubqueryKind::In { negated, .. }, SubqueryResult::In { values, has_null }) => {
            if let Some(KeyValue(sample)) = values.iter().next() {
                // Refuses types that cannot be compared, which would just never be equal.
                operand.sql_eq(sample)?;
            }
            if values.is_empty() && !has_null {
                Value::Boolean(*negated)
            } else if operand.is_null() {
                Value::Null
            } else if values.contains(&KeyValue(operand.clone())) {
                Value::Boolean(!negated)
            } else if *has_null {
                Value::Null
            } else {
                Value::Boolean(*negated)
            }
        }
        (_, SubqueryResult::Scalar(value)) => value.clone(),
        (_, SubqueryResult::Exists(found)) => Value::Boolean(*found),
        (_, SubqueryResult::In { .. }) => {
            return Err(SqlError::Internal("mismatched subquery result".into()));
        }
    })
}

fn eval(expr: &BoundExpr, row: &[Value], env: &mut Env) -> Result<Value> {
    match expr {
        BoundExpr::Literal(v) => Ok(v.clone()),
        BoundExpr::Column { index, name, .. } => row.get(*index).cloned().ok_or_else(|| {
            SqlError::Internal(format!(
                "column '{name}' index {index} out of bounds (row len {})",
                row.len()
            ))
        }),
        BoundExpr::ArrayParam(n, _) => {
            Err(SqlError::InvalidValue(format!("missing parameter ${n}")))
        }
        BoundExpr::Param(n) => env
            .params
            .get(n.saturating_sub(1))
            .cloned()
            .ok_or_else(|| SqlError::InvalidValue(format!("missing parameter ${n}"))),
        BoundExpr::UnaryOp { op, expr } => unary(*op, eval(expr, row, env)?),
        BoundExpr::BinaryOp { left, op, right } => match op {
            BinaryOp::And => {
                let l = eval(left, row, env)?.as_bool_opt()?;
                if l == Some(false) {
                    return Ok(Value::Boolean(false));
                }
                let r = eval(right, row, env)?.as_bool_opt()?;
                Ok(match (l, r) {
                    (Some(false), _) | (_, Some(false)) => Value::Boolean(false),
                    (Some(true), Some(true)) => Value::Boolean(true),
                    _ => Value::Null,
                })
            }
            BinaryOp::Or => {
                let l = eval(left, row, env)?.as_bool_opt()?;
                if l == Some(true) {
                    return Ok(Value::Boolean(true));
                }
                let r = eval(right, row, env)?.as_bool_opt()?;
                Ok(match (l, r) {
                    (Some(true), _) | (_, Some(true)) => Value::Boolean(true),
                    (Some(false), Some(false)) => Value::Boolean(false),
                    _ => Value::Null,
                })
            }
            _ => {
                let l = eval(left, row, env)?;
                let r = eval(right, row, env)?;
                binary(*op, l, r)
            }
        },
        BoundExpr::IsNull { expr, negated } => {
            let v = eval(expr, row, env)?;
            let is_null = v.is_null();
            Ok(Value::Boolean(if *negated { !is_null } else { is_null }))
        }
        BoundExpr::InList {
            expr,
            list,
            negated,
        } => {
            let target = eval(expr, row, env)?;
            if target.is_null() && !list.is_empty() {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            for item in list {
                let candidate = eval(item, row, env)?;
                match target.sql_eq(&candidate)? {
                    Some(true) => return Ok(Value::Boolean(!negated)),
                    Some(false) => {}
                    None => saw_null = true,
                }
            }
            if saw_null {
                Ok(Value::Null)
            } else {
                Ok(Value::Boolean(*negated))
            }
        }
        BoundExpr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval(expr, row, env)?;
            let lo = eval(low, row, env)?;
            let hi = eval(high, row, env)?;
            between(&v, &lo, &hi, *negated)
        }
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let v = eval(expr, row, env)?;
            let p = eval(pattern, row, env)?;
            like(v, p, *negated)
        }
        BoundExpr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let op_val = match operand {
                Some(op) => Some(eval(op, row, env)?),
                None => None,
            };
            for (w, t) in when_then {
                let matched = match &op_val {
                    Some(ov) => {
                        let wv = eval(w, row, env)?;
                        ov.sql_eq(&wv)?.unwrap_or(false)
                    }
                    None => eval(w, row, env)?.as_bool_opt()?.unwrap_or(false),
                };
                if matched {
                    return eval(t, row, env);
                }
            }
            match else_expr {
                Some(el) => eval(el, row, env),
                None => Ok(Value::Null),
            }
        }
        BoundExpr::Cast { expr, data_type } => {
            let v = eval(expr, row, env)?;
            match (*data_type, &v) {
                (DataType::Reg(kind), Value::Text(name)) => {
                    pg_catalog::find_object(kind, name, env.tx.as_deref_mut())
                }
                _ => v.cast_to(*data_type),
            }
        }
        BoundExpr::Subquery(sub) => eval_subquery(sub, row, env),
        BoundExpr::Outer { slot, name, .. } => {
            env.outer.get(*slot).cloned().ok_or_else(|| {
                SqlError::Internal(format!("no value for the outer column '{name}'"))
            })
        }
        BoundExpr::Function { name, args } => eval_scalar_fn(name, args, row, env),
    }
}

fn eval_scalar_fn(name: &str, args: &[BoundExpr], row: &[Value], env: &mut Env) -> Result<Value> {
    if name == "COALESCE" {
        // Only evaluates what it needs.
        for arg in args {
            let v = eval(arg, row, env)?;
            if !v.is_null() {
                return Ok(v);
            }
        }
        return Ok(Value::Null);
    }
    let mut values = Vec::with_capacity(args.len());
    for arg in args {
        values.push(eval(arg, row, env)?);
    }
    call(name, &values, env.tx.as_deref_mut())
}

// These functions are separate from `eval` to keep the stack use of its recursion low.

fn unary(op: UnaryOp, v: Value) -> Result<Value> {
    match op {
        UnaryOp::Neg => v.neg(),
        UnaryOp::Pos => match v {
            Value::Null | Value::Int64(_) | Value::Float64(_) | Value::Interval(_) => Ok(v),
            other => Err(SqlError::TypeMismatch(format!(
                "operator + does not exist for {}",
                other.data_type()
            ))),
        },
        UnaryOp::Not => Ok(match v.as_bool_opt()? {
            Some(b) => Value::Boolean(!b),
            None => Value::Null,
        }),
    }
}

fn binary(op: BinaryOp, l: Value, r: Value) -> Result<Value> {
    match op {
        BinaryOp::Add => l.add(&r),
        BinaryOp::Sub => l.sub(&r),
        BinaryOp::Mul => l.mul(&r),
        BinaryOp::Div => l.div(&r),
        BinaryOp::Rem => l.rem(&r),
        BinaryOp::Concat => match (l, r) {
            (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
            (a, b) => Ok(Value::Text(format!("{a}{b}"))),
        },
        BinaryOp::Eq => Ok(l.sql_eq(&r)?.map(Value::Boolean).unwrap_or(Value::Null)),
        BinaryOp::NotEq => Ok(l
            .sql_eq(&r)?
            .map(|b| Value::Boolean(!b))
            .unwrap_or(Value::Null)),
        BinaryOp::Lt => Ok(l
            .sql_cmp(&r)?
            .map(|o| Value::Boolean(o == Ordering::Less))
            .unwrap_or(Value::Null)),
        BinaryOp::LtEq => Ok(l
            .sql_cmp(&r)?
            .map(|o| Value::Boolean(o != Ordering::Greater))
            .unwrap_or(Value::Null)),
        BinaryOp::Gt => Ok(l
            .sql_cmp(&r)?
            .map(|o| Value::Boolean(o == Ordering::Greater))
            .unwrap_or(Value::Null)),
        BinaryOp::GtEq => Ok(l
            .sql_cmp(&r)?
            .map(|o| Value::Boolean(o != Ordering::Less))
            .unwrap_or(Value::Null)),
        BinaryOp::And | BinaryOp::Or => Ok(Value::Null),
    }
}

fn between(v: &Value, lo: &Value, hi: &Value, negated: bool) -> Result<Value> {
    let ge = v.sql_cmp(lo)?.map(|o| o != Ordering::Less);
    let le = v.sql_cmp(hi)?.map(|o| o != Ordering::Greater);
    let result = match (ge, le) {
        (Some(true), Some(true)) => Some(true),
        (Some(false), _) | (_, Some(false)) => Some(false),
        _ => None,
    };
    Ok(match result {
        Some(b) => Value::Boolean(if negated { !b } else { b }),
        None => Value::Null,
    })
}

fn like(v: Value, p: Value, negated: bool) -> Result<Value> {
    match (v, p) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::Text(text), Value::Text(pat)) => {
            let matched = pattern::like(&text, &pat)?;
            Ok(Value::Boolean(if negated { !matched } else { matched }))
        }
        (a, b) => Err(SqlError::TypeMismatch(format!(
            "LIKE requires TEXT operands, got {} and {}",
            a.data_type(),
            b.data_type()
        ))),
    }
}

fn call(name: &str, args: &[Value], tx: Option<&mut Transaction>) -> Result<Value> {
    match name {
        "LOWER" => {
            let v = argument(args, 0, name)?;
            match v {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => Ok(Value::Text(s.to_lowercase())),
                other => Err(SqlError::TypeMismatch(format!(
                    "LOWER expects TEXT, got {}",
                    other.data_type()
                ))),
            }
        }
        "UPPER" => {
            let v = argument(args, 0, name)?;
            match v {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => Ok(Value::Text(s.to_uppercase())),
                other => Err(SqlError::TypeMismatch(format!(
                    "UPPER expects TEXT, got {}",
                    other.data_type()
                ))),
            }
        }
        "LENGTH" | "CHAR_LENGTH" => {
            let v = argument(args, 0, name)?;
            match v {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => Ok(Value::Int64(s.chars().count() as i64)),
                other => Err(SqlError::TypeMismatch(format!(
                    "{name} expects TEXT, got {}",
                    other.data_type()
                ))),
            }
        }
        "ABS" => {
            let v = argument(args, 0, name)?;
            match v {
                Value::Null => Ok(Value::Null),
                Value::Int64(n) => bigint(n.checked_abs()),
                Value::Float64(f) => Ok(Value::Float64(f.abs())),
                other => Err(SqlError::TypeMismatch(format!(
                    "ABS expects numeric, got {}",
                    other.data_type()
                ))),
            }
        }
        "NULLIF" => {
            let a = argument(args, 0, name)?;
            let b = argument(args, 1, name)?;
            if a.sql_eq(&b)? == Some(true) {
                Ok(Value::Null)
            } else {
                Ok(a)
            }
        }
        "SUBSTR" | "SUBSTRING" => {
            let s = argument(args, 0, name)?;
            let start = argument(args, 1, name)?;
            let len_opt = if args.len() >= 3 {
                Some(argument(args, 2, name)?)
            } else {
                None
            };
            match (s, start) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(text), Value::Int64(st)) => {
                    let len = match len_opt {
                        None => None,
                        Some(Value::Null) => return Ok(Value::Null),
                        Some(Value::Int64(l)) if l < 0 => {
                            return Err(SqlError::Other {
                                sqlstate: "22011",
                                msg: "negative substring length not allowed".into(),
                            });
                        }
                        Some(Value::Int64(l)) => Some(l),
                        _ => {
                            return Err(SqlError::TypeMismatch(
                                "SUBSTR length must be integer".into(),
                            ));
                        }
                    };
                    // SQL SUBSTR is 1-indexed. The length also counts what lies before the text.
                    let first = st.max(1);
                    let count =
                        len.map_or(i64::MAX, |l| st.saturating_add(l).saturating_sub(first));
                    let chars = text.chars();
                    let found = chars
                        .skip(usize::try_from(first - 1).unwrap_or(usize::MAX))
                        .take(usize::try_from(count.max(0)).unwrap_or(usize::MAX));
                    Ok(Value::Text(found.collect()))
                }
                _ => Err(SqlError::TypeMismatch(
                    "SUBSTR expects (TEXT, BIGINT[, BIGINT])".into(),
                )),
            }
        }
        "ROUND" => {
            let v = argument(args, 0, name)?;
            let places = if args.len() >= 2 {
                match argument(args, 1, name)? {
                    Value::Int64(p) => p,
                    Value::Null => return Ok(Value::Null),
                    _ => return Err(SqlError::TypeMismatch("ROUND scale must be integer".into())),
                }
            } else {
                0
            };
            match v {
                Value::Null => Ok(Value::Null),
                Value::Int64(n) => Ok(Value::Float64(round_integer(n, places) as f64)),
                Value::Float64(f) => round_float(f, places).map(Value::Float64),
                other => Err(SqlError::TypeMismatch(format!(
                    "ROUND expects numeric, got {}",
                    other.data_type()
                ))),
            }
        }
        "EXTRACT" | "DATE_PART" => {
            let field = argument(args, 0, name)?;
            let value = argument(args, 1, name)?;
            match field {
                Value::Text(field) => datetime::extract(&field, &value),
                Value::Null => Ok(Value::Null),
                _ => Err(SqlError::TypeMismatch(format!(
                    "{name} expects a field name"
                ))),
            }
        }
        "JSON_BUILD_OBJECT" => json_object(args),
        "VERSION" => Ok(Value::Text("PostgreSQL 16.0 (sable-sql 0.1.0)".into())),
        "CURRENT_DATABASE" => Ok(Value::Text("sable".into())),
        "CURRENT_SCHEMA" => Ok(Value::Text("public".into())),
        // There are no such locks. Connection pools call this.
        "PG_ADVISORY_UNLOCK_ALL" => Ok(Value::Null),
        _ => pattern::call(name, args)
            .or_else(|| array::call(name, args))
            .or_else(|| pg_catalog::call(name, args, tx))
            .unwrap_or_else(|| Err(SqlError::Parse(format!("unknown function: {name}")))),
    }
}

/// Rounds to a multiple of a power of ten if `places` is negative. Ties go away from zero.
fn round_integer(n: i64, places: i64) -> i128 {
    let n = i128::from(n);
    if places >= 0 {
        return n;
    }
    // A power that does not fit is more than twice as large as any `n`.
    let power = u32::try_from(places.unsigned_abs()).ok();
    match power.and_then(|p| 10i128.checked_pow(p)) {
        Some(unit) => (n + n.signum() * (unit / 2)) / unit * unit,
        None => 0,
    }
}

fn round_float(f: f64, places: i64) -> Result<f64> {
    /// The most decimal places that a float can have.
    const MAX_PLACES: i64 = 1074;
    if !f.is_finite() {
        return Ok(f);
    }
    let factor = 10f64.powi(places.clamp(-MAX_PLACES, MAX_PLACES) as i32);
    let rounded = (f * factor).round() / factor;
    if rounded.is_finite() {
        return Ok(rounded);
    }
    // Something on the way was too large or too small for a float.
    if places > 0 {
        let text = format!("{f:.*}", places.min(MAX_PLACES) as usize);
        return (text.parse()).map_err(|_| SqlError::Internal(format!("cannot round {f}")));
    }
    if factor == 0.0 {
        return Ok(0.0);
    }
    Err(SqlError::out_of_range("value out of range: overflow"))
}

/// Makes a JSON object of names and values in turn, which tools read the catalog with.
fn json_object(args: &[Value]) -> Result<Value> {
    let mut text = String::from("{");
    for pair in args.chunks(2) {
        let [name, value] = pair else {
            return Err(SqlError::InvalidParameter(
                "argument list must have even number of elements".into(),
            ));
        };
        let name = name.to_pg_text().ok_or_else(|| {
            SqlError::InvalidParameter("null value not allowed for object key".into())
        })?;
        if text.len() > 1 {
            text.push_str(", ");
        }
        push_json_text(&mut text, &name);
        text.push_str(" : ");
        match value {
            Value::Null => text.push_str("null"),
            Value::Boolean(b) => text.push_str(if *b { "true" } else { "false" }),
            Value::Array(_) => {
                return Err(SqlError::Unsupported(
                    "arrays in JSON are not supported".into(),
                ));
            }
            other => {
                let is_number = match other {
                    Value::Int64(_) => true,
                    Value::Float64(f) => f.is_finite(),
                    _ => false,
                };
                let value = other.to_pg_text().unwrap_or_default();
                match is_number {
                    true => text.push_str(&value),
                    false => push_json_text(&mut text, &value),
                }
            }
        }
    }
    text.push('}');
    Ok(Value::Text(text))
}

fn push_json_text(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn argument(args: &[Value], idx: usize, name: &str) -> Result<Value> {
    (args.get(idx).cloned())
        .ok_or_else(|| SqlError::Parse(format!("{name} missing argument {}", idx + 1)))
}
