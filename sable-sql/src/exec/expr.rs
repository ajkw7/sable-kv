use std::cmp::Ordering;

use crate::error::{Result, SqlError};
use crate::planner::logical::BoundExpr;
use crate::sql::ast::{BinaryOp, UnaryOp};
use crate::types::Value;

/// Evaluates a [`BoundExpr`] against a single input row and optional query parameters.
pub fn eval_expr(expr: &BoundExpr, row: &[Value], params: &[Value]) -> Result<Value> {
    match expr {
        BoundExpr::Literal(v) => Ok(v.clone()),
        BoundExpr::Column { index, name, .. } => row.get(*index).cloned().ok_or_else(|| {
            SqlError::Internal(format!(
                "column '{name}' index {index} out of bounds (row len {})",
                row.len()
            ))
        }),
        BoundExpr::Param(n) => params
            .get(n.saturating_sub(1))
            .cloned()
            .ok_or_else(|| SqlError::InvalidValue(format!("missing parameter ${n}"))),
        BoundExpr::UnaryOp { op, expr } => {
            let v = eval_expr(expr, row, params)?;
            match op {
                UnaryOp::Neg => v.neg(),
                UnaryOp::Pos => match v {
                    Value::Null | Value::Int64(_) | Value::Float64(_) => Ok(v),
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
        BoundExpr::BinaryOp { left, op, right } => match op {
            BinaryOp::And => {
                let l = eval_expr(left, row, params)?.as_bool_opt()?;
                if l == Some(false) {
                    return Ok(Value::Boolean(false));
                }
                let r = eval_expr(right, row, params)?.as_bool_opt()?;
                Ok(match (l, r) {
                    (Some(false), _) | (_, Some(false)) => Value::Boolean(false),
                    (Some(true), Some(true)) => Value::Boolean(true),
                    _ => Value::Null,
                })
            }
            BinaryOp::Or => {
                let l = eval_expr(left, row, params)?.as_bool_opt()?;
                if l == Some(true) {
                    return Ok(Value::Boolean(true));
                }
                let r = eval_expr(right, row, params)?.as_bool_opt()?;
                Ok(match (l, r) {
                    (Some(true), _) | (_, Some(true)) => Value::Boolean(true),
                    (Some(false), Some(false)) => Value::Boolean(false),
                    _ => Value::Null,
                })
            }
            _ => {
                let l = eval_expr(left, row, params)?;
                let r = eval_expr(right, row, params)?;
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
                    BinaryOp::NotEq => {
                        Ok(l.sql_eq(&r)?.map(|b| Value::Boolean(!b)).unwrap_or(Value::Null))
                    }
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
        },
        BoundExpr::IsNull { expr, negated } => {
            let v = eval_expr(expr, row, params)?;
            let is_null = v.is_null();
            Ok(Value::Boolean(if *negated { !is_null } else { is_null }))
        }
        BoundExpr::InList {
            expr,
            list,
            negated,
        } => {
            let target = eval_expr(expr, row, params)?;
            if target.is_null() {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            for item in list {
                let candidate = eval_expr(item, row, params)?;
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
            let v = eval_expr(expr, row, params)?;
            let lo = eval_expr(low, row, params)?;
            let hi = eval_expr(high, row, params)?;
            let ge = v.sql_cmp(&lo)?.map(|o| o != Ordering::Less);
            let le = v.sql_cmp(&hi)?.map(|o| o != Ordering::Greater);
            let result = match (ge, le) {
                (Some(true), Some(true)) => Some(true),
                (Some(false), _) | (_, Some(false)) => Some(false),
                _ => None,
            };
            Ok(match result {
                Some(b) => Value::Boolean(if *negated { !b } else { b }),
                None => Value::Null,
            })
        }
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let v = eval_expr(expr, row, params)?;
            let p = eval_expr(pattern, row, params)?;
            match (v, p) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(text), Value::Text(pat)) => {
                    let matched = sql_like_match(&text, &pat);
                    Ok(Value::Boolean(if *negated { !matched } else { matched }))
                }
                (a, b) => Err(SqlError::TypeMismatch(format!(
                    "LIKE requires TEXT operands, got {} and {}",
                    a.data_type(),
                    b.data_type()
                ))),
            }
        }
        BoundExpr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let op_val = match operand {
                Some(op) => Some(eval_expr(op, row, params)?),
                None => None,
            };
            for (w, t) in when_then {
                let matched = match &op_val {
                    Some(ov) => {
                        let wv = eval_expr(w, row, params)?;
                        ov.sql_eq(&wv)?.unwrap_or(false)
                    }
                    None => eval_expr(w, row, params)?.as_bool_opt()?.unwrap_or(false),
                };
                if matched {
                    return eval_expr(t, row, params);
                }
            }
            match else_expr {
                Some(el) => eval_expr(el, row, params),
                None => Ok(Value::Null),
            }
        }
        BoundExpr::Cast { expr, data_type } => {
            let v = eval_expr(expr, row, params)?;
            v.cast_to(*data_type)
        }
        BoundExpr::Function { name, args } => eval_scalar_fn(name, args, row, params),
    }
}

fn eval_scalar_fn(
    name: &str,
    args: &[BoundExpr],
    row: &[Value],
    params: &[Value],
) -> Result<Value> {
    match name {
        "LOWER" => {
            let v = eval_arg(args, 0, name, row, params)?;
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
            let v = eval_arg(args, 0, name, row, params)?;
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
            let v = eval_arg(args, 0, name, row, params)?;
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
            let v = eval_arg(args, 0, name, row, params)?;
            match v {
                Value::Null => Ok(Value::Null),
                Value::Int64(n) => n
                    .checked_abs()
                    .map(Value::Int64)
                    .ok_or_else(|| SqlError::InvalidValue("ABS overflow".into())),
                Value::Float64(f) => Ok(Value::Float64(f.abs())),
                other => Err(SqlError::TypeMismatch(format!(
                    "ABS expects numeric, got {}",
                    other.data_type()
                ))),
            }
        }
        "COALESCE" => {
            for a in args {
                let v = eval_expr(a, row, params)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        "NULLIF" => {
            let a = eval_arg(args, 0, name, row, params)?;
            let b = eval_arg(args, 1, name, row, params)?;
            if a.sql_eq(&b)? == Some(true) {
                Ok(Value::Null)
            } else {
                Ok(a)
            }
        }
        "SUBSTR" | "SUBSTRING" => {
            let s = eval_arg(args, 0, name, row, params)?;
            let start = eval_arg(args, 1, name, row, params)?;
            let len_opt = if args.len() >= 3 {
                Some(eval_arg(args, 2, name, row, params)?)
            } else {
                None
            };
            match (s, start) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(text), Value::Int64(st)) => {
                    // SQL SUBSTR is 1-indexed.
                    let chars: Vec<char> = text.chars().collect();
                    let start_idx = if st <= 1 { 0 } else { (st - 1) as usize };
                    if start_idx >= chars.len() {
                        return Ok(Value::Text(String::new()));
                    }
                    let slice = match len_opt {
                        None => chars.get(start_idx..).unwrap_or(&[]),
                        Some(Value::Null) => return Ok(Value::Null),
                        Some(Value::Int64(l)) => {
                            if l <= 0 {
                                &[]
                            } else {
                                let end = start_idx.saturating_add(l as usize).min(chars.len());
                                chars.get(start_idx..end).unwrap_or(&[])
                            }
                        }
                        _ => {
                            return Err(SqlError::TypeMismatch(
                                "SUBSTR length must be integer".into(),
                            ));
                        }
                    };
                    Ok(Value::Text(slice.iter().collect()))
                }
                _ => Err(SqlError::TypeMismatch(
                    "SUBSTR expects (TEXT, BIGINT[, BIGINT])".into(),
                )),
            }
        }
        "ROUND" => {
            let v = eval_arg(args, 0, name, row, params)?;
            let places = if args.len() >= 2 {
                match eval_arg(args, 1, name, row, params)? {
                    Value::Int64(p) => p,
                    Value::Null => return Ok(Value::Null),
                    _ => return Err(SqlError::TypeMismatch("ROUND scale must be integer".into())),
                }
            } else {
                0
            };
            match v {
                Value::Null => Ok(Value::Null),
                Value::Int64(n) => Ok(Value::Float64(n as f64)),
                Value::Float64(f) => {
                    let factor = 10f64.powi(places as i32);
                    Ok(Value::Float64((f * factor).round() / factor))
                }
                other => Err(SqlError::TypeMismatch(format!(
                    "ROUND expects numeric, got {}",
                    other.data_type()
                ))),
            }
        }
        "VERSION" => Ok(Value::Text("PostgreSQL 16.0 (sable-sql 0.1.0)".into())),
        "CURRENT_DATABASE" => Ok(Value::Text("sable".into())),
        other => Err(SqlError::Parse(format!("unknown function: {other}"))),
    }
}

fn eval_arg(
    args: &[BoundExpr],
    idx: usize,
    name: &str,
    row: &[Value],
    params: &[Value],
) -> Result<Value> {
    let expr = args
        .get(idx)
        .ok_or_else(|| SqlError::Parse(format!("{name} missing argument {}", idx + 1)))?;
    eval_expr(expr, row, params)
}

/// Iterative two-pointer SQL `LIKE` matcher (`%` = any sequence, `_` = any single char).
/// Guaranteed O(N*M) worst-case, zero recursion, zero exponential backtracking.
#[must_use]
pub fn sql_like_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut match_ti = 0usize;

    while ti < t.len() {
        let tc = t.get(ti).copied();
        let pc = p.get(pi).copied();
        if pc == Some('%') {
            star_pi = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if pc == Some('_') || (pc.is_some() && pc == tc) {
            ti += 1;
            pi += 1;
        } else if let Some(sp) = star_pi {
            match_ti += 1;
            ti = match_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while p.get(pi) == Some(&'%') {
        pi += 1;
    }
    pi == p.len()
}

