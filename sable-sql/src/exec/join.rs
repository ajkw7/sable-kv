//! Joins. The right side is kept while the rows of the left one are read, so the result has the
//! order of the left side and then of the right one.

use std::collections::HashMap;

use crate::error::Result;
use crate::exec::expr::{Inputs, eval_with};
use crate::exec::operator::Operator;
use crate::exec::spill::{
    ENTRY_SIZE, Marks, Row, Rows, RowsReader, Sorted, Sorter, Workspace, compare_first, into_key,
};
use crate::mvcc::Transaction;
use crate::planner::logical::BoundExpr;
use crate::spool::row_size;
use crate::sql::ast::JoinType;
use crate::types::{KeyValue, Schema, Value};

/// What all joins need for their result.
struct Output {
    join_type: JoinType,
    /// What a pair of rows has to fulfil, besides equal keys.
    on: Option<BoundExpr>,
    params: Inputs,
    left_width: usize,
    right_width: usize,
    schema: Schema,
}

impl Output {
    /// Joins two rows, if they belong together.
    fn pair(&self, left: &[Value], right: &[Value], tx: &mut Transaction) -> Result<Option<Row>> {
        tx.check_cancelled()?;
        let mut combined = Vec::with_capacity(left.len() + right.len());
        combined.extend_from_slice(left);
        combined.extend_from_slice(right);
        let fits = match &self.on {
            Some(on) => eval_with(on, &combined, &self.params, tx)?.as_bool_opt()? == Some(true),
            None => true,
        };
        Ok(fits.then_some(combined))
    }

    /// Returns whether rows of the left side without a partner are part of the result.
    const fn keeps_left(&self) -> bool {
        matches!(self.join_type, JoinType::Left | JoinType::Full)
    }

    const fn keeps_right(&self) -> bool {
        matches!(self.join_type, JoinType::Right | JoinType::Full)
    }

    fn only_left(&self, mut row: Row) -> Row {
        row.resize(row.len() + self.right_width, Value::Null);
        row
    }

    fn only_right(&self, row: &[Value]) -> Row {
        let mut combined = vec![Value::Null; self.left_width];
        combined.extend_from_slice(row);
        combined
    }
}

/// A row of the left side while its partners are looked up.
struct Current {
    row: Row,
    has_partner: bool,
}

pub(super) struct HashJoinExec {
    left: Box<dyn Operator>,
    right: Box<dyn Operator>,
    left_keys: Vec<BoundExpr>,
    right_keys: Vec<BoundExpr>,
    output: Output,
    state: JoinState,
}

enum JoinState {
    Start,
    /// The right side is in memory.
    Hashed(Box<HashedJoin>),
    /// The result, with two numbers before each row that it was sorted by.
    Sorted(Box<Sorted>),
}

struct HashedJoin {
    table: Table,
    matched: Marks,
    left: Option<Current>,
    /// The list of the current partners in `table`, and the position there.
    list: Option<usize>,
    pos: usize,
    /// The next row to check once the left side has ended.
    unmatched: usize,
}

/// The right side of a join.
#[derive(Default)]
struct Table {
    rows: Vec<Row>,
    /// Where the rows with a key are in `lists`. Those with NULL in it have no partner.
    keys: HashMap<Vec<KeyValue>, usize>,
    lists: Vec<Vec<usize>>,
    size: u64,
}

impl Table {
    fn add(&mut self, key: Option<Vec<Value>>, row: Row) {
        self.size += row_size(&row);
        if let Some(key) = key {
            self.size += size_of::<usize>() as u64;
            let key_size = row_size(&key);
            let list = *self.keys.entry(into_key(key)).or_insert_with(|| {
                self.size += key_size + ENTRY_SIZE + size_of::<Vec<usize>>() as u64;
                self.lists.push(Vec::new());
                self.lists.len() - 1
            });
            if let Some(list) = self.lists.get_mut(list) {
                list.push(self.rows.len());
            }
        }
        self.rows.push(row);
    }
}

/// The value that stands for a row number in files.
const fn number(n: usize) -> Value {
    Value::Int64(n as i64)
}

/// Comes after all rows of the left side.
const AFTER_LEFT: usize = i64::MAX as usize;

fn numbered(key: impl IntoIterator<Item = Value>, n: usize, row: &[Value]) -> Row {
    let mut all: Row = key.into_iter().chain([number(n)]).collect();
    all.reserve_exact(row.len());
    all.extend_from_slice(row);
    all
}

impl HashJoinExec {
    pub(super) fn new(
        [left, right]: [Box<dyn Operator>; 2],
        join_type: JoinType,
        [left_keys, right_keys]: [Vec<BoundExpr>; 2],
        on: Option<BoundExpr>,
        params: Inputs,
        schema: Schema,
    ) -> Self {
        Self {
            output: Output {
                join_type,
                on,
                params,
                left_width: left.schema().len(),
                right_width: right.schema().len(),
                schema,
            },
            left,
            right,
            left_keys,
            right_keys,
            state: JoinState::Start,
        }
    }

    fn start(&mut self, tx: &mut Transaction) -> Result<JoinState> {
        let workspace = tx.workspace();
        let mut table = Table::default();
        while let Some(row) = self.right.next(tx)? {
            let key = eval_join_key(&self.right_keys, &row, &self.output.params, tx)?;
            if key.is_none() && !self.output.keeps_right() {
                continue;
            }
            table.add(key, row);
            if workspace.is_over(table.size) {
                return self
                    .sort_merge(table, &workspace, tx)
                    .map(|rows| JoinState::Sorted(Box::new(rows)));
            }
        }
        let matched = match self.output.keeps_right() {
            true => Marks::new(table.rows.len()),
            false => Marks::default(),
        };
        Ok(JoinState::Hashed(Box::new(HashedJoin {
            table,
            matched,
            left: None,
            list: None,
            pos: 0,
            unmatched: 0,
        })))
    }

    fn next_hashed(&mut self, join: &mut HashedJoin, tx: &mut Transaction) -> Result<Option<Row>> {
        loop {
            if let Some(mut left) = join.left.take() {
                let list = join.list.and_then(|list| join.table.lists.get(list));
                while let Some(&index) = list.and_then(|list| list.get(join.pos)) {
                    join.pos += 1;
                    let right = join.table.rows.get(index).map_or(&[][..], Vec::as_slice);
                    if let Some(row) = self.output.pair(&left.row, right, tx)? {
                        join.matched.add(index);
                        left.has_partner = true;
                        join.left = Some(left);
                        return Ok(Some(row));
                    }
                }
                if !left.has_partner && self.output.keeps_left() {
                    return Ok(Some(self.output.only_left(left.row)));
                }
            }
            tx.check_cancelled()?;
            let Some(row) = self.left.next(tx)? else {
                break;
            };
            let key = eval_join_key(&self.left_keys, &row, &self.output.params, tx)?;
            join.list = key.and_then(|key| join.table.keys.get(&into_key(key)).copied());
            join.pos = 0;
            join.left = Some(Current {
                row,
                has_partner: false,
            });
        }
        while self.output.keeps_right()
            && let Some(row) = join.table.rows.get(join.unmatched)
        {
            join.unmatched += 1;
            if !join.matched.has(join.unmatched - 1) {
                return Ok(Some(self.output.only_right(row)));
            }
        }
        Ok(None)
    }

    /// Joins both sides by sorting them, after `table` has become too large. A row of the sorted
    /// sides has its key and its number before it.
    fn sort_merge(
        &mut self,
        table: Table,
        workspace: &Workspace,
        tx: &mut Transaction,
    ) -> Result<Sorted> {
        let output = &self.output;
        let width = self.right_keys.len();
        let sorter = |columns| {
            let order = Box::new(move |a: &[Value], b: &[Value]| compare_first(columns, a, b));
            Sorter::new(workspace.clone(), order)
        };
        let mut found = sorter(2);

        let mut right = sorter(width + 1);
        let mut count = table.rows.len();
        let mut rows: Vec<Option<Row>> = table.rows.into_iter().map(Some).collect();
        for (key, list) in table.keys {
            for index in table.lists.get(list).into_iter().flatten() {
                if let Some(row) = rows.get_mut(*index).and_then(Option::take) {
                    let key = key.iter().map(|KeyValue(value)| value.clone());
                    right.push(numbered(key, *index, &row))?;
                }
            }
        }
        drop(table.lists);
        for (index, row) in rows.into_iter().enumerate() {
            if let Some(row) = row {
                let row = output.only_right(&row);
                found.push(numbered([number(AFTER_LEFT)], index, &row))?;
            }
        }
        while let Some(row) = self.right.next(tx)? {
            let key = eval_join_key(&self.right_keys, &row, &output.params, tx)?;
            if let Some(key) = key {
                right.push(numbered(key, count, &row))?;
            } else if output.keeps_right() {
                let row = output.only_right(&row);
                found.push(numbered([number(AFTER_LEFT)], count, &row))?;
            }
            count += 1;
        }
        let mut right = right.finish()?;

        let mut left = sorter(width + 1);
        let mut count = 0;
        while let Some(row) = self.left.next(tx)? {
            let key = eval_join_key(&self.left_keys, &row, &output.params, tx)?;
            if let Some(key) = key {
                left.push(numbered(key, count, &row))?;
            } else if output.keeps_left() {
                found.push(numbered([number(count)], 0, &output.only_left(row)))?;
            }
            count += 1;
        }
        let mut left = left.finish()?;

        // The rows of the right side with the same key as the current one of the left side.
        let mut group = Group::new(workspace);
        let mut next = right.next()?;
        while let Some(row) = left.next()? {
            if compare_first(width, &group.key, &row).is_ne() {
                group.finish(width, output, &mut found)?;
                while let Some(other) = next.take_if(|r| compare_first(width, r, &row).is_lt()) {
                    add_unmatched(&other, width, output, &mut found)?;
                    next = right.next()?;
                }
                group = Group::new(workspace);
                group.key = row.get(..width).unwrap_or_default().to_vec();
                while let Some(other) = next.take_if(|r| compare_first(width, r, &row).is_eq()) {
                    group.rows.push(other)?;
                    next = right.next()?;
                }
                group.rows.finish()?;
                group.matched = Marks::new(group.rows.len());
            }
            let (number, row) = split_numbered(&row, width);
            let mut has_partner = false;
            let mut partners = RowsReader::default();
            while let Some(other) = partners.next(&group.rows)? {
                let (other_number, other) = split_numbered(&other, width);
                if let Some(pair) = output.pair(row, other, tx)? {
                    has_partner = true;
                    group.matched.add(partners.position() - 1);
                    let mut all = vec![number.clone(), other_number];
                    all.extend(pair);
                    found.push(all)?;
                }
            }
            if !has_partner && output.keeps_left() {
                let row = output.only_left(row.to_vec());
                found.push(numbered([number], 0, &row))?;
            }
        }
        group.finish(width, output, &mut found)?;
        while let Some(other) = next {
            add_unmatched(&other, width, output, &mut found)?;
            next = right.next()?;
        }
        drop((left, right, group));
        found.finish()
    }
}

/// Splits a row of [`numbered`] with a key of `width` values into its number and the row itself.
fn split_numbered(row: &[Value], width: usize) -> (Value, &[Value]) {
    let (number, row) = match row.get(width..) {
        Some([number, row @ ..]) => (number, row),
        _ => (&Value::Null, &[][..]),
    };
    (number.clone(), row)
}

/// Adds a row of the right side that has no partner to the result.
fn add_unmatched(row: &[Value], width: usize, output: &Output, found: &mut Sorter) -> Result<()> {
    if !output.keeps_right() {
        return Ok(());
    }
    let (number_right, row) = split_numbered(row, width);
    let mut all = vec![number(AFTER_LEFT), number_right];
    all.extend(output.only_right(row));
    found.push(all)
}

/// Rows of the right side with the same key.
struct Group {
    key: Row,
    rows: Rows,
    matched: Marks,
}

impl Group {
    fn new(workspace: &Workspace) -> Self {
        Self {
            key: Vec::new(),
            rows: Rows::new(workspace.clone()),
            matched: Marks::default(),
        }
    }

    /// Adds the rows without a partner to the result.
    fn finish(&self, width: usize, output: &Output, found: &mut Sorter) -> Result<()> {
        if !output.keeps_right() {
            return Ok(());
        }
        let mut rows = RowsReader::default();
        while let Some(row) = rows.next(&self.rows)? {
            if !self.matched.has(rows.position() - 1) {
                add_unmatched(&row, width, output, found)?;
            }
        }
        Ok(())
    }
}

impl Operator for HashJoinExec {
    fn schema(&self) -> &Schema {
        &self.output.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        let mut state = std::mem::replace(&mut self.state, JoinState::Start);
        if matches!(state, JoinState::Start) {
            state = self.start(tx)?;
        }
        let row = match &mut state {
            JoinState::Hashed(join) => self.next_hashed(join, tx)?,
            JoinState::Sorted(rows) => rows.next()?.map(|mut row| {
                row.drain(..2);
                row
            }),
            JoinState::Start => None,
        };
        self.state = state;
        Ok(row)
    }
}

/// Returns `None` if a value is NULL, which equals nothing.
fn eval_join_key(
    keys: &[BoundExpr],
    row: &[Value],
    params: &Inputs,
    tx: &mut Transaction,
) -> Result<Option<Row>> {
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        let v = eval_with(k, row, params, tx)?;
        if v.is_null() {
            return Ok(None);
        }
        out.push(v);
    }
    Ok(Some(out))
}

pub(super) struct NestedLoopJoinExec {
    left: Box<dyn Operator>,
    right: Box<dyn Operator>,
    output: Output,
    state: Option<NestedLoop>,
}

struct NestedLoop {
    /// The right side.
    rows: Rows,
    matched: Marks,
    left: Option<Current>,
    /// The position in `rows`, first for each row of the left side, then for those without a
    /// partner.
    reader: RowsReader,
    left_done: bool,
}

impl NestedLoopJoinExec {
    pub(super) fn new(
        [left, right]: [Box<dyn Operator>; 2],
        join_type: JoinType,
        on: Option<BoundExpr>,
        params: Inputs,
        schema: Schema,
    ) -> Self {
        Self {
            output: Output {
                join_type,
                on,
                params,
                left_width: left.schema().len(),
                right_width: right.schema().len(),
                schema,
            },
            left,
            right,
            state: None,
        }
    }
}

impl Operator for NestedLoopJoinExec {
    fn schema(&self) -> &Schema {
        &self.output.schema
    }

    fn next(&mut self, tx: &mut Transaction) -> Result<Option<Vec<Value>>> {
        let state = if let Some(state) = &mut self.state {
            state
        } else {
            let mut rows = Rows::new(tx.workspace());
            while let Some(row) = self.right.next(tx)? {
                rows.push(row)?;
            }
            rows.finish()?;
            self.state.insert(NestedLoop {
                matched: match self.output.keeps_right() {
                    true => Marks::new(rows.len()),
                    false => Marks::default(),
                },
                rows,
                left: None,
                reader: RowsReader::default(),
                left_done: false,
            })
        };
        while !state.left_done {
            if let Some(left) = &mut state.left {
                while let Some(right) = state.reader.next(&state.rows)? {
                    if let Some(row) = self.output.pair(&left.row, &right, tx)? {
                        left.has_partner = true;
                        state.matched.add(state.reader.position() - 1);
                        return Ok(Some(row));
                    }
                }
            }
            state.reader.rewind();
            if let Some(left) = state.left.take()
                && !left.has_partner
                && self.output.keeps_left()
            {
                return Ok(Some(self.output.only_left(left.row)));
            }
            tx.check_cancelled()?;
            match self.left.next(tx)? {
                Some(row) => {
                    state.left = Some(Current {
                        row,
                        has_partner: false,
                    });
                }
                None => state.left_done = true,
            }
        }
        while self.output.keeps_right()
            && let Some(row) = state.reader.next(&state.rows)?
        {
            if !state.matched.has(state.reader.position() - 1) {
                return Ok(Some(self.output.only_right(&row)));
            }
        }
        Ok(None)
    }
}
