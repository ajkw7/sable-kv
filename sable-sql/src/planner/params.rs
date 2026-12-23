use crate::array::{self, Arg, Signature};
use crate::catalog::Catalog;
use crate::error::{Result, SqlError};
use crate::mvcc::Transaction;
use crate::pattern;
use crate::pg_catalog;
use crate::planner::logical::{
    Binder, BoundExpr, LogicalPlan, SubqueryKind, bind_expr_at, bind_returning, common_type,
    not_an_array, operand_type,
};
use crate::sql::ast::{BinaryOp, Expr, SelectItem, SelectStmt, Statement, UnaryOp, With};
use crate::types::{DataType, Schema};

/// Largest number of parameters in one statement, as in PostgreSQL.
const MAX_PARAMS: usize = 65_535;

/// Determines the type of every parameter (`$1..$N`) of `stmt`.
///
/// `declared` holds the types chosen by the client, with [`DataType::Null`] for those left
/// open. As in PostgreSQL, an open type comes from the first place that uses the parameter
/// (`int_column = $1`, `$1::TEXT`, an `INSERT` target, ...) and defaults to `TEXT`.
pub fn infer_param_types(
    stmt: &Statement,
    tx: &mut Transaction,
    declared: &[DataType],
) -> Result<Vec<DataType>> {
    let mut inference = Inference {
        types: declared.to_vec(),
    };
    inference.visit_statement(stmt, tx)?;
    for ty in &mut inference.types {
        if *ty == DataType::Null {
            *ty = DataType::Text;
        }
    }
    Ok(inference.types)
}

const TEXT_ARRAY: DataType = DataType::Array(&DataType::Text);

struct Inference {
    /// Types by parameter index, where [`DataType::Null`] means not known yet.
    types: Vec<DataType>,
}

impl Inference {
    fn visit_statement(&mut self, stmt: &Statement, tx: &mut Transaction) -> Result<()> {
        match stmt {
            Statement::Select(s) | Statement::DeclareCursor { query: s, .. } => {
                self.visit_select(s, tx)
            }
            Statement::Insert(i) => {
                let table = Catalog::get_table(tx, &i.table)?
                    .ok_or_else(|| pg_catalog::undefined_table(&i.table))?;
                let targets: Vec<DataType> = match &i.columns {
                    Some(names) => names
                        .iter()
                        .map(|n| column_type(&table.to_schema(None), n))
                        .collect::<Result<_>>()?,
                    None => table
                        .to_schema(None)
                        .columns
                        .iter()
                        .map(|c| c.data_type)
                        .collect(),
                };
                for row in &i.values {
                    let given = row.iter().enumerate().filter(|(_, e)| **e != Expr::Default);
                    let values = given.map(|(idx, expr)| {
                        (expr, targets.get(idx).copied().unwrap_or(DataType::Null))
                    });
                    self.visit_bound(&i.with, values, &Schema::default(), tx)?;
                }
                if let Some(query) = &i.query {
                    let mut binder = Binder::for_inference(tx);
                    binder.with(&i.with)?;
                    let plan = binder.select(query)?;
                    self.visit_outputs(&plan, &targets)?;
                    self.visit_plan(&plan)?;
                    self.visit_limits(&mut binder)?;
                }
                let alias = i.alias.as_deref().unwrap_or(&table.name);
                let schema = table.to_schema(Some(&alias.to_ascii_lowercase()));
                if let Some(update) = i.on_conflict.as_ref().and_then(|c| c.update.as_ref()) {
                    let both = schema.merge(&table.to_schema(Some("excluded")));
                    self.visit_assignments(&update.assignments, &schema, &both)?;
                    self.visit_predicate(update.selection.as_ref(), &both)?;
                }
                self.visit_items(&i.returning, &schema)
            }
            Statement::Update(u) => {
                let schema = table_schema(tx, &u.table, u.alias.as_deref())?;
                let mut exprs = Vec::with_capacity(u.assignments.len() + 1);
                for (name, expr) in u.assignments.iter().filter(|(_, e)| *e != Expr::Default) {
                    exprs.push((expr, column_type(&schema, name)?));
                }
                exprs.extend(u.selection.iter().map(|e| (e, DataType::Boolean)));
                self.visit_bound(&u.with, exprs, &schema, tx)?;
                self.visit_items(&u.returning, &schema)
            }
            Statement::Delete(d) => {
                let schema = table_schema(tx, &d.table, d.alias.as_deref())?;
                let predicate = d.selection.iter().map(|e| (e, DataType::Boolean));
                self.visit_bound(&d.with, predicate, &schema, tx)?;
                self.visit_items(&d.returning, &schema)
            }
            Statement::Explain { inner, .. } => self.visit_statement(inner, tx),
            _ => Ok(()),
        }
    }

    fn visit_select(&mut self, stmt: &SelectStmt, tx: &mut Transaction) -> Result<()> {
        let mut binder = Binder::for_inference(tx);
        let plan = binder.select(stmt)?;
        self.visit_plan(&plan)?;
        self.visit_limits(&mut binder)
    }

    /// Gives parameters in `LIMIT` and `OFFSET` their type.
    fn visit_limits(&mut self, binder: &mut Binder<'_>) -> Result<()> {
        for n in binder.take_limit_params() {
            self.visit(&BoundExpr::Param(n), DataType::Int64)?;
        }
        Ok(())
    }

    /// Binds expressions over `schema` that may contain subqueries, and visits them with the
    /// type expected of each.
    fn visit_bound<'e>(
        &mut self,
        with: &With,
        exprs: impl IntoIterator<Item = (&'e Expr, DataType)>,
        schema: &Schema,
        tx: &mut Transaction,
    ) -> Result<()> {
        let mut binder = Binder::for_inference(tx);
        binder.with(with)?;
        for (expr, expected) in exprs {
            let bound = binder.expr(expr, schema)?;
            self.visit(&bound, expected)?;
        }
        self.visit_limits(&mut binder)
    }

    /// Visits `column = expr` pairs, with columns of `target` and expressions over `input`.
    fn visit_assignments(
        &mut self,
        assignments: &[(String, Expr)],
        target: &Schema,
        input: &Schema,
    ) -> Result<()> {
        for (name, expr) in assignments.iter().filter(|(_, e)| *e != Expr::Default) {
            let bound = bind_expr_at(expr, input, &[], 0)?;
            self.visit(&bound, column_type(target, name)?)?;
        }
        Ok(())
    }

    fn visit_items(&mut self, items: &[SelectItem], schema: &Schema) -> Result<()> {
        self.visit_all(&bind_returning(items, schema, &[], 0)?.0, DataType::Null)
    }

    fn visit_predicate(&mut self, expr: Option<&Expr>, schema: &Schema) -> Result<()> {
        match expr {
            Some(e) => self.visit(&bind_expr_at(e, schema, &[], 0)?, DataType::Boolean),
            None => Ok(()),
        }
    }

    /// Gives bare parameters in the select list of `plan` the type expected of their column.
    fn visit_outputs(&mut self, plan: &LogicalPlan, expected: &[DataType]) -> Result<()> {
        match plan {
            LogicalPlan::Project { exprs, .. } => {
                for (expr, ty) in exprs.iter().zip(expected) {
                    if matches!(expr, BoundExpr::Param(_)) {
                        self.visit(expr, *ty)?;
                    }
                }
                Ok(())
            }
            LogicalPlan::Union { inputs, schema } => {
                // The other parts of a union come before the target.
                let known: Vec<DataType> = (schema.columns.iter().zip(expected))
                    .map(|(column, ty)| match column.data_type {
                        DataType::Null => *ty,
                        known => known,
                    })
                    .collect();
                (inputs.iter()).try_for_each(|input| self.visit_outputs(input, &known))
            }
            LogicalPlan::Distinct { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::LimitOffset { input, .. } => self.visit_outputs(input, expected),
            _ => Ok(()),
        }
    }

    fn visit_plan(&mut self, plan: &LogicalPlan) -> Result<()> {
        if let LogicalPlan::Union { inputs, schema } = plan {
            // A bare parameter has the type of the column in the other parts.
            for input in inputs {
                if let LogicalPlan::Project { exprs, .. } = input {
                    for (expr, column) in exprs.iter().zip(&schema.columns) {
                        self.visit(expr, column.data_type)?;
                    }
                }
            }
        }
        for input in plan.inputs() {
            self.visit_plan(input)?;
        }
        let expected = match plan {
            LogicalPlan::Filter { .. } | LogicalPlan::Join { .. } => DataType::Boolean,
            _ => DataType::Null,
        };
        self.visit_all(plan.exprs(), expected)
    }

    fn visit_all<'a>(
        &mut self,
        exprs: impl IntoIterator<Item = &'a BoundExpr>,
        expected: DataType,
    ) -> Result<()> {
        exprs.into_iter().try_for_each(|e| self.visit(e, expected))
    }

    fn type_of(&self, expr: &BoundExpr) -> DataType {
        match expr {
            BoundExpr::Param(n) => self
                .types
                .get(n.saturating_sub(1))
                .copied()
                .unwrap_or(DataType::Null),
            other => other.data_type(),
        }
    }

    fn common<'a>(&self, exprs: impl IntoIterator<Item = &'a BoundExpr>) -> DataType {
        common_type(exprs.into_iter().map(|e| self.type_of(e)))
    }

    /// Gives parameter `n` the type `expected` if it has none yet, and returns its type.
    fn set_type(&mut self, n: usize, expected: DataType) -> Result<DataType> {
        if n > MAX_PARAMS {
            return Err(SqlError::Parse(format!("there is no parameter ${n}")));
        }
        if self.types.len() < n {
            self.types.resize(n, DataType::Null);
        }
        let Some(ty) = self.types.get_mut(n.saturating_sub(1)) else {
            return Ok(expected);
        };
        if *ty == DataType::Null {
            *ty = match expected {
                // Clients send the name of the object.
                DataType::Reg(_) => DataType::Text,
                expected => expected,
            };
        }
        Ok(*ty)
    }

    /// Gives a parameter the type `expected` by its surroundings, or looks for parameters
    /// inside `expr`.
    fn visit(&mut self, expr: &BoundExpr, expected: DataType) -> Result<()> {
        match expr {
            BoundExpr::Param(n) => self.set_type(*n, expected).map(drop),
            BoundExpr::ArrayParam(n, element) => {
                let element = match (*element, expected) {
                    (DataType::Null, expected) => expected,
                    (known, _) => known,
                };
                let array = element.array_of();
                let found = self.set_type(*n, array.unwrap_or(TEXT_ARRAY))?;
                // A text is read as the text form of an array.
                if found.element().is_none() && found != DataType::Text {
                    return Err(not_an_array(found));
                }
                Ok(())
            }
            BoundExpr::Literal(_) | BoundExpr::Column { .. } | BoundExpr::Outer { .. } => Ok(()),
            BoundExpr::Subquery(sub) => {
                if let SubqueryKind::In { expr, .. } = &sub.kind {
                    let column = sub.plan.schema().columns.first();
                    self.visit(expr, column.map_or(DataType::Null, |c| c.data_type))?;
                }
                self.visit_all(&sub.args, DataType::Null)?;
                self.visit_plan(&sub.plan)
            }
            BoundExpr::UnaryOp { op, expr } => match op {
                UnaryOp::Not => self.visit(expr, DataType::Boolean),
                UnaryOp::Neg | UnaryOp::Pos => {
                    self.visit(expr, numeric_or(expected, DataType::Float64))
                }
            },
            BoundExpr::BinaryOp { left, op, right } => match op {
                BinaryOp::And | BinaryOp::Or => {
                    self.visit_all([&**left, &**right], DataType::Boolean)
                }
                BinaryOp::Concat => self.visit_all([&**left, &**right], DataType::Text),
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
                    let (l, r) = (self.type_of(left), self.type_of(right));
                    if l.is_datetime() || r.is_datetime() {
                        self.visit(left, time_operand(*op, r))?;
                        return self.visit(right, time_operand(*op, l));
                    }
                    let operands = numeric_or(self.common([&**left, &**right]), DataType::Null);
                    let fallback = numeric_or(expected, DataType::Int64);
                    self.visit_all([&**left, &**right], numeric_or(operands, fallback))
                }
                BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq => {
                    let operands = self.common([&**left, &**right]);
                    self.visit_all([&**left, &**right], operands)
                }
            },
            BoundExpr::IsNull { expr, .. } => self.visit(expr, DataType::Null),
            BoundExpr::InList { expr, list, .. } => {
                let operands = self.common(std::iter::once(&**expr).chain(list));
                self.visit(expr, operands)?;
                self.visit_all(list, operands)
            }
            BoundExpr::Between {
                expr, low, high, ..
            } => {
                let operands = [&**expr, &**low, &**high];
                let common = self.common(operands);
                self.visit_all(operands, common)
            }
            BoundExpr::Like { expr, pattern, .. } => {
                self.visit_all([&**expr, &**pattern], DataType::Text)
            }
            BoundExpr::Case {
                operand,
                when_then,
                else_expr,
            } => {
                let whens = when_then.iter().map(|(w, _)| w);
                match operand {
                    Some(op) => {
                        let common = self.common(whens.clone().chain([&**op]));
                        self.visit_all(whens.chain([&**op]), common)?;
                    }
                    None => self.visit_all(whens, DataType::Boolean)?,
                }
                let results = when_then.iter().map(|(_, t)| t).chain(else_expr.as_deref());
                let common = common_type([self.common(results.clone()), expected]);
                self.visit_all(results, common)
            }
            BoundExpr::Cast { expr, data_type } => match expr.as_ref() {
                param @ BoundExpr::Param(_) => self.visit(param, *data_type),
                array @ BoundExpr::Function { name, .. } if name == array::CONSTRUCTOR => {
                    self.visit(array, *data_type)
                }
                other => self.visit(other, DataType::Null),
            },
            BoundExpr::Function { name, args } => match name.as_str() {
                "COALESCE" | "NULLIF" => {
                    let common = common_type([self.common(args), expected]);
                    self.visit_all(args, common)
                }
                "ABS" => self.visit_all(args, numeric_or(expected, DataType::Float64)),
                "ROUND" => {
                    self.visit_all(args.first(), DataType::Float64)?;
                    self.visit_all(args.iter().skip(1), DataType::Int64)
                }
                "EXTRACT" | "DATE_PART" => {
                    self.visit_all(args.first(), DataType::Text)?;
                    self.visit_all(args.iter().skip(1), DataType::TimestampTz)
                }
                array::CONSTRUCTOR => {
                    let expected = expected.element().unwrap_or(DataType::Null);
                    let common = common_type([self.common(args), expected]);
                    self.visit_all(args, common)
                }
                array::ANY => {
                    let Some((expr, array)) = args.split_first() else {
                        return Ok(());
                    };
                    let element = self.common(array).element();
                    self.visit(expr, element.unwrap_or(DataType::Null))?;
                    let array_type = self.type_of(expr).array_of().unwrap_or(TEXT_ARRAY);
                    self.visit_all(array, array_type)
                }
                array::SUBSCRIPT => {
                    self.visit_all(args.first(), TEXT_ARRAY)?;
                    self.visit_all(args.iter().skip(1), DataType::Int64)
                }
                name if let Some(signature) = array::signature(name) => {
                    self.visit_array_call(&signature, args, expected)
                }
                name if pattern::function_type(name).is_some() => {
                    self.visit_all(args, DataType::Text)
                }
                name if pg_catalog::function_type(name).is_some() => (args.iter().enumerate())
                    .try_for_each(|(idx, arg)| {
                        self.visit(arg, pg_catalog::argument_type(name, idx))
                    }),
                _ => {
                    // The other functions take a text, and `SUBSTR` two more numbers.
                    self.visit_all(args.first(), DataType::Text)?;
                    self.visit_all(args.iter().skip(1), DataType::Int64)
                }
            },
        }
    }
}

impl Inference {
    /// Visits the arguments of an array function, which go by the common type of the elements.
    fn visit_array_call(
        &mut self,
        signature: &Signature,
        args: &[BoundExpr],
        expected: DataType,
    ) -> Result<()> {
        let known = args.iter().zip(signature.args).map(|(arg, kind)| {
            let data_type = self.type_of(arg);
            match kind {
                Arg::Array => data_type.element().unwrap_or(DataType::Null),
                Arg::Element => data_type,
                Arg::Int | Arg::Text => DataType::Null,
            }
        });
        let element = match common_type(known) {
            DataType::Null => expected.element().unwrap_or(DataType::Null),
            known => known,
        };
        for (arg, kind) in args.iter().zip(signature.args) {
            let wanted = match kind {
                Arg::Array => element.array_of().unwrap_or(TEXT_ARRAY),
                Arg::Element => element,
                Arg::Int => DataType::Int64,
                Arg::Text => DataType::Text,
            };
            self.visit(arg, wanted)?;
        }
        Ok(())
    }
}

/// Returns the type of a parameter in arithmetic with a value of type `other`.
fn time_operand(op: BinaryOp, other: DataType) -> DataType {
    match (op, other) {
        // `date + $1` counts days, as with a number.
        (BinaryOp::Add, DataType::Date) => DataType::Int64,
        _ => operand_type(op, other),
    }
}

fn numeric_or(ty: DataType, fallback: DataType) -> DataType {
    match ty {
        DataType::Int64 | DataType::Float64 => ty,
        _ => fallback,
    }
}

fn table_schema(tx: &mut Transaction, name: &str, alias: Option<&str>) -> Result<Schema> {
    let table = Catalog::get_table(tx, name)?.ok_or_else(|| pg_catalog::undefined_table(name))?;
    let alias = alias.unwrap_or(&table.name).to_ascii_lowercase();
    Ok(table.to_schema(Some(&alias)))
}

fn column_type(schema: &Schema, name: &str) -> Result<DataType> {
    schema
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(name))
        .map(|c| c.data_type)
        .ok_or_else(|| SqlError::UndefinedColumn(name.into()))
}
