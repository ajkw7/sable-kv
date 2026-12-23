//! `GROUP BY` and aggregate functions.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use crate::array;
use crate::error::Result;
use crate::exec::expr::{Inputs, eval_with};
use crate::exec::operator::{Operator, compare_order_keys};
use crate::exec::spill::{
    Distinct, ENTRY_SIZE, Row, Sorted, Sorter, Workspace, compare_first, compare_rows, into_key,
    into_row,
};
use crate::mvcc::Transaction;
use crate::planner::logical::{AggFunc, BoundAgg, BoundExpr, BoundOrderBy};
use crate::spool::row_size;
use crate::types::{DataType, KeyValue, Schema, Value, compare, float_in_range};

struct AggState {
    count: u64,
    sum_int: i64,
    sum_float: f64,
    is_float: bool,
    has_value: bool,
    min: Option<Value>,
    max: Option<Value>,
}

impl AggState {
    const fn new() -> Self {
        Self {
            count: 0,
            sum_int: 0,
            sum_float: 0.0,
            is_float: false,
            has_value: false,
            min: None,
            max: None,
        }
    }

    /// Adds a value, which with `DISTINCT` is a new one.
    fn accumulate(&mut self, func: AggFunc, val: Option<Value>) -> Result<()> {
        if func == AggFunc::Count {
            match val {
                None => self.count += 1, // COUNT(*)
                Some(Value::Null) => {}
                Some(_) => self.count += 1,
            }
            return Ok(());
        }

        let Some(v) = val else { return Ok(()) };
        if v.is_null() {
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
                    self.sum_float = float_in_range(self.sum_float + f, self.sum_float, f)?;
                }
                _ => {
                    let f = match v.cast_to(DataType::Float64)? {
                        Value::Float64(x) => x,
                        _ => 0.0,
                    };
                    if !self.is_float {
                        self.is_float = true;
                        self.sum_float = self.sum_int as f64;
                    }
                    self.sum_float = float_in_range(self.sum_float + f, self.sum_float, f)?;
                }
            },
            AggFunc::Min => {
                let replace = match &self.min {
                    None => true,
                    Some(cur) => compare(&v, cur).is_lt(),
                };
                if replace {
                    self.min = Some(v);
                }
            }
            AggFunc::Max => {
                let replace = match &self.max {
                    None => true,
                    Some(cur) => compare(&v, cur).is_gt(),
                };
                if replace {
                    self.max = Some(v);
                }
            }
            AggFunc::BoolAnd | AggFunc::BoolOr => {
                // Whether all or any are true is the smallest or greatest value.
                v.as_bool_opt()?;
                let kept = match func {
                    AggFunc::BoolAnd => &mut self.min,
                    _ => &mut self.max,
                };
                if kept.is_none() || v == Value::Boolean(func == AggFunc::BoolOr) {
                    *kept = Some(v);
                }
            }
            AggFunc::Count | AggFunc::ArrayAgg => {}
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
            AggFunc::Min | AggFunc::BoolAnd => self.min.unwrap_or(Value::Null),
            AggFunc::Max | AggFunc::BoolOr => self.max.unwrap_or(Value::Null),
            AggFunc::ArrayAgg => Value::Null,
        }
    }
}

/// Groups of rows with what their aggregate functions have so far.
struct Groups {
    workspace: Workspace,
    aggs: Rc<[BoundAgg]>,
    /// The number of each group.
    numbers: HashMap<Vec<KeyValue>, usize>,
    /// The states of the first group, then of the second one, and so on.
    states: Vec<AggState>,
    size: u64,
    /// The arguments of functions with `DISTINCT`, each after the numbers of its group and
    /// function.
    distinct: Option<Distinct>,
    /// The elements of `array_agg`, each after the numbers of its group and function and what it
    /// is ordered by.
    elements: Option<Sorter>,
}

impl Groups {
    fn new(workspace: Workspace, aggs: Rc<[BoundAgg]>) -> Self {
        Self {
            workspace,
            aggs,
            numbers: HashMap::new(),
            states: Vec::new(),
            size: 0,
            distinct: None,
            elements: None,
        }
    }

    /// Adds a row, of which `args` has what the functions need. Returns it if it belongs to a new
    /// group and there is no room for one.
    fn add(&mut self, key: Row, args: Row) -> Result<Option<(Row, Row)>> {
        let key = into_key(key);
        let group = if let Some(group) = self.numbers.get(&key) {
            *group
        } else {
            if self.workspace.is_over(self.size) {
                return Ok(Some((into_row(key), args)));
            }
            let states = self.aggs.len();
            let key = into_row(key);
            self.size += row_size(&key) + ENTRY_SIZE + (states * size_of::<AggState>()) as u64;
            self.states
                .resize_with(self.states.len() + states, AggState::new);
            let group = self.numbers.len();
            self.numbers.insert(into_key(key), group);
            group
        };

        let aggs = Rc::clone(&self.aggs);
        let mut args = args.into_iter();
        for (index, agg) in aggs.iter().enumerate() {
            let value = agg.arg.as_ref().and_then(|_| args.next());
            let keys = order_keys(agg).len();
            if !agg.distinct {
                self.accumulate(group, index, value, args.by_ref().take(keys))?;
                continue;
            }
            args.by_ref().take(keys).for_each(drop);
            let row = numbered(group, index, value);
            let workspace = &self.workspace;
            let distinct = (self.distinct).get_or_insert_with(|| Distinct::new(workspace.clone()));
            if let Some(mut row) = distinct.add(row)? {
                let value = if row.len() > 2 { row.pop() } else { None };
                self.accumulate(group, index, value, [])?;
            }
        }
        Ok(None)
    }

    fn accumulate(
        &mut self,
        group: usize,
        index: usize,
        value: Option<Value>,
        keys: impl IntoIterator<Item = Value>,
    ) -> Result<()> {
        let Some(agg) = self.aggs.get(index) else {
            return Ok(());
        };
        if agg.func == AggFunc::ArrayAgg {
            let mut row = numbered(group, index, keys);
            row.push(value.unwrap_or(Value::Null));
            let elements = self.elements.get_or_insert_with(|| {
                let aggs = Rc::clone(&self.aggs);
                let order = Box::new(move |a: &[Value], b: &[Value]| compare_elements(&aggs, a, b));
                Sorter::new(self.workspace.clone(), order)
            });
            return elements.push(row);
        }
        if let Some(state) = self.states.get_mut(group * self.aggs.len() + index) {
            // A least or greatest value stays. Later ones are taken to be about as large.
            if !state.has_value
                && let Some(value) = &value
                && matches!(agg.func, AggFunc::Min | AggFunc::Max)
            {
                self.size += row_size(std::slice::from_ref(value));
            }
            state.accumulate(agg.func, value)?;
        }
        Ok(())
    }

    /// Ends the additions. The groups come in the order of their first rows.
    fn finish(mut self) -> Result<FinishedGroups> {
        if let Some(distinct) = self.distinct.take() {
            let mut rest = distinct.finish()?;
            while let Some(row) = rest.next()? {
                // After the value is the number that these rows are sorted by.
                if let [Value::Int64(group), Value::Int64(index), value, _] = row.as_slice() {
                    self.accumulate(*group as usize, *index as usize, Some(value.clone()), [])?;
                }
            }
        }
        let mut keys: Vec<_> = self.numbers.into_iter().collect();
        keys.sort_unstable_by_key(|(_, number)| *number);
        let mut elements = match self.elements {
            Some(elements) => Some(elements.finish()?),
            None => None,
        };
        Ok(FinishedGroups {
            aggs: self.aggs,
            keys: keys.into_iter(),
            states: self.states.into_iter(),
            next_element: match &mut elements {
                Some(elements) => elements.next()?,
                None => None,
            },
            elements,
        })
    }
}

fn numbered(group: usize, index: usize, rest: impl IntoIterator<Item = Value>) -> Row {
    let mut row = vec![Value::Int64(group as i64), Value::Int64(index as i64)];
    row.extend(rest);
    row
}

/// What the argument of a function is ordered by. With `DISTINCT` that is the argument.
fn order_keys(agg: &BoundAgg) -> &[BoundOrderBy] {
    match agg.func {
        AggFunc::ArrayAgg => &agg.order_by,
        _ => &[],
    }
}

/// The order of [`Groups::elements`].
fn compare_elements(aggs: &[BoundAgg], a: &[Value], b: &[Value]) -> Ordering {
    let by_function = compare_first(2, a, b);
    let (Some([_, Value::Int64(index)]), Some(a), Some(b)) = (a.get(..2), a.get(2..), b.get(2..))
    else {
        return by_function;
    };
    by_function.then_with(|| match aggs.get(*index as usize) {
        // As in PostgreSQL, which sorts them to find duplicates.
        Some(agg) if agg.distinct => {
            let has_null = |row: &[Value]| row.iter().any(Value::is_null);
            (has_null(a).cmp(&has_null(b))).then_with(|| compare_rows(a, b))
        }
        Some(agg) => compare_order_keys(&agg.order_by, a, b),
        None => Ordering::Equal,
    })
}

/// The rows of the result for some groups.
struct FinishedGroups {
    aggs: Rc<[BoundAgg]>,
    keys: std::vec::IntoIter<(Vec<KeyValue>, usize)>,
    states: std::vec::IntoIter<AggState>,
    elements: Option<Sorted>,
    next_element: Option<Row>,
}

impl FinishedGroups {
    fn next(&mut self) -> Result<Option<Row>> {
        let Some((key, group)) = self.keys.next() else {
            return Ok(None);
        };
        let mut row = into_row(key);
        row.reserve_exact(self.aggs.len());
        let aggs = Rc::clone(&self.aggs);
        let states: Vec<_> = self.states.by_ref().take(aggs.len()).collect();
        for ((index, agg), state) in aggs.iter().enumerate().zip(states) {
            row.push(match agg.func {
                AggFunc::ArrayAgg => self.array(group, index, agg)?,
                func => state.finalize(func),
            });
        }
        Ok(Some(row))
    }

    fn array(&mut self, group: usize, index: usize, agg: &BoundAgg) -> Result<Value> {
        let numbers = numbered(group, index, []);
        let mut items = Vec::new();
        while let Some(mut row) =
            (self.next_element).take_if(|row| compare_first(2, row, &numbers).is_eq())
        {
            items.extend(row.pop());
            if let Some(elements) = &mut self.elements {
                self.next_element = elements.next()?;
            }
        }
        if items.is_empty() {
            return Ok(Value::Null);
        }
        let item = match agg.arg.as_ref().map(BoundExpr::data_type) {
            None | Some(DataType::Null) => DataType::Text,
            Some(known) => known,
        };
        array::collect(item, items).map(Value::Array)
    }
}

pub(super) struct HashAggregateExec {
    input: Box<dyn Operator>,
    group_by: Vec<BoundExpr>,
    aggs: Rc<[BoundAgg]>,
    params: Inputs,
    schema: Schema,
    /// The groups that fit in memory. They are the first ones.
    groups: Option<FinishedGroups>,
    /// The rows of all other groups: the key, the number of the row, and the arguments.
    others: Option<Sorter>,
    /// The result for these, with the number of the first row before each.
    rest: Option<Sorted>,
}

impl HashAggregateExec {
    pub(super) fn new(
        input: Box<dyn Operator>,
        group_by: Vec<BoundExpr>,
        aggs: Vec<BoundAgg>,
        params: Inputs,
        schema: Schema,
    ) -> Self {
        Self {
            input,
            group_by,
            aggs: aggs.into(),
            params,
            schema,
            groups: None,
            others: None,
            rest: None,
        }
    }

    fn read(&mut self, tx: &mut Transaction) -> Result<FinishedGroups> {
        let mut groups = Groups::new(tx.workspace(), Rc::clone(&self.aggs));
        let width = self.group_by.len();
        let mut count = 0;
        while let Some(row) = self.input.next(tx)? {
            let mut key = Vec::with_capacity(width);
            for gb in &self.group_by {
                key.push(eval_with(gb, &row, &self.params, tx)?);
            }
            let mut args = Vec::new();
            for agg in &*self.aggs {
                let order = order_keys(agg).iter().map(|o| &o.expr);
                for expr in agg.arg.iter().chain(order) {
                    args.push(eval_with(expr, &row, &self.params, tx)?);
                }
            }
            count += 1;
            if let Some((mut row, args)) = groups.add(key, args)? {
                let others = self.others.get_or_insert_with(|| {
                    let order =
                        Box::new(move |a: &[Value], b: &[Value]| compare_first(width, a, b));
                    Sorter::new(tx.workspace(), order)
                });
                row.push(Value::Int64(count));
                row.extend(args);
                others.push(row)?;
            }
        }
        // Without GROUP BY there is a result even if there are no rows.
        if width == 0 && count == 0 {
            groups.numbers.insert(Vec::new(), 0);
            groups.states.resize_with(self.aggs.len(), AggState::new);
        }
        groups.finish()
    }

    /// Computes the result for the groups that did not fit in memory, one after the other.
    fn aggregate_others(&mut self, others: Sorter, workspace: &Workspace) -> Result<Sorted> {
        let width = self.group_by.len();
        let by_number = Box::new(|a: &[Value], b: &[Value]| compare_first(1, a, b));
        let mut found = Sorter::new(workspace.clone(), by_number);
        let mut finish = |number: Value, groups: Groups| -> Result<()> {
            let mut groups = groups.finish()?;
            while let Some(row) = groups.next()? {
                found.push([number.clone()].into_iter().chain(row).collect())?;
            }
            Ok(())
        };

        let mut current: Option<(Row, Value, Groups)> = None;
        let mut rows = others.finish()?;
        while let Some(mut key) = rows.next()? {
            let mut args = key.split_off(width.min(key.len())).into_iter();
            let number = args.next().unwrap_or(Value::Null);
            if let Some((_, number, groups)) =
                current.take_if(|(other, ..)| compare_rows(other, &key).is_ne())
            {
                finish(number, groups)?;
            }
            let (_, _, groups) = current.get_or_insert_with(|| {
                let groups = Groups::new(workspace.clone(), Rc::clone(&self.aggs));
                (key.clone(), number, groups)
            });
            // There is always room for the first group.
            groups.add(key, args.collect())?;
        }
        if let Some((_, number, groups)) = current {
            finish(number, groups)?;
        }
        found.finish()
    }
}

impl Operator for HashAggregateExec {
    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        tx.check_cancelled()?;
        if self.rest.is_none() {
            if self.groups.is_none() {
                self.groups = Some(self.read(tx)?);
            }
            if let Some(groups) = &mut self.groups
                && let Some(row) = groups.next()?
            {
                return Ok(Some(row));
            }
            let Some(others) = self.others.take() else {
                return Ok(None);
            };
            self.groups = None;
            self.rest = Some(self.aggregate_others(others, &tx.workspace())?);
        }
        let mut row = match &mut self.rest {
            Some(rest) => rest.next()?,
            None => None,
        };
        if let Some(row) = &mut row {
            row.drain(..1);
        }
        Ok(row)
    }
}
