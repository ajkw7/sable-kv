//! What operators keep while they run. Up to a limit it stays in memory, and the rest goes to
//! temporary files. The results are the same in both cases, including their order.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use crate::cancel::CancelHandle;
use crate::error::{Result, SqlError};
use crate::spool::{BLOCK_SIZE, RowFile, RunReader, Space, row_size};
use crate::types::{KeyValue, Value, compare};

pub(crate) type Row = Vec<Value>;

/// About how much memory a hash table needs for an entry besides the entry itself.
pub(super) const ENTRY_SIZE: u64 = 48;

const KB: u64 = 1024;

/// The setting `work_mem`, as in PostgreSQL.
pub(crate) const WORK_MEM: &str = "work_mem";

/// What `work_mem` is by default, in bytes.
pub(crate) const DEFAULT_WORK_MEM: u64 = 4 * KB * KB;

/// The values that `work_mem` can have, as in PostgreSQL.
const WORK_MEM_RANGE: std::ops::RangeInclusive<u64> = 64 * KB..=(i32::MAX as u64) * KB;

/// Returns the closest value that `work_mem` can have.
pub(crate) fn clamp_work_mem(bytes: u64) -> u64 {
    bytes.clamp(*WORK_MEM_RANGE.start(), *WORK_MEM_RANGE.end())
}

/// Reads a value of `work_mem` such as `64MB` or `4096`, which are kilobytes.
pub(crate) fn parse_work_mem(text: &str) -> Result<u64> {
    let text = text.trim();
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let unit = match text.get(digits.len()..).unwrap_or_default().trim_start() {
        "B" => Some(1),
        "" | "kB" => Some(KB),
        "MB" => Some(KB * KB),
        "GB" => Some(KB * KB * KB),
        "TB" => Some(KB * KB * KB * KB),
        _ => None,
    };
    let (Some(unit), Ok(number)) = (unit, digits.parse::<u64>()) else {
        return Err(SqlError::InvalidParameter(format!(
            "invalid value for parameter \"{WORK_MEM}\": \"{text}\" (units are B, kB, MB, GB and TB)"
        )));
    };
    let bytes = number.saturating_mul(unit);
    if WORK_MEM_RANGE.contains(&bytes) {
        return Ok(bytes);
    }
    Err(SqlError::InvalidParameter(format!(
        "\"{text}\" is outside the valid range for parameter \"{WORK_MEM}\" ({} kB .. {} kB)",
        WORK_MEM_RANGE.start() / KB,
        WORK_MEM_RANGE.end() / KB
    )))
}

/// Writes a value of `work_mem` as `SHOW` does, in the largest unit that fits.
pub(crate) fn show_work_mem(bytes: u64) -> String {
    let (mut number, mut unit) = (bytes / KB, "kB");
    for larger in ["MB", "GB", "TB"] {
        if number % KB == 0 {
            (number, unit) = (number / KB, larger);
        }
    }
    format!("{number}{unit}")
}

/// Where an operator can keep rows.
#[derive(Clone)]
pub(crate) struct Workspace {
    /// Without one, everything stays in memory.
    space: Option<Space>,
    /// How much memory one sort or table may take, by estimate.
    limit: u64,
    cancel: CancelHandle,
}

impl Workspace {
    pub(crate) fn new(space: Option<Space>, limit: u64, cancel: CancelHandle) -> Self {
        Self {
            space,
            limit,
            cancel,
        }
    }

    /// Returns the files that rows go to if they take `size` in memory, or `None` if they can
    /// stay there.
    fn space_for(&self, size: u64) -> Option<&Space> {
        self.space.as_ref().filter(|_| size > self.limit)
    }

    pub(super) fn is_over(&self, size: u64) -> bool {
        self.space_for(size).is_some()
    }

    pub(super) fn check_cancelled(&self) -> Result<()> {
        self.cancel.check()
    }

    /// The size of the blocks of files that are read together, and how many of them can be.
    fn merge_shape(&self) -> (usize, usize) {
        let limit = usize::try_from(self.limit).unwrap_or(usize::MAX);
        let block = (limit / 32).clamp(1024, BLOCK_SIZE);
        (block, (limit / block).clamp(2, 128))
    }
}

/// Compares two rows by all their values.
pub(super) fn compare_rows(a: &[Value], b: &[Value]) -> Ordering {
    let mut pairs = a.iter().zip(b);
    pairs
        .find_map(|(a, b)| Some(compare(a, b)).filter(|o| *o != Ordering::Equal))
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

/// Compares two rows by their first `count` values.
pub(super) fn compare_first(count: usize, a: &[Value], b: &[Value]) -> Ordering {
    let first = |row| <[Value]>::get(row, ..count).unwrap_or(row);
    compare_rows(first(a), first(b))
}

pub(super) type Order = Box<dyn Fn(&[Value], &[Value]) -> Ordering>;

/// Sorts rows. Those that compare as equal stay in the order in which they came.
pub(super) struct Sorter {
    workspace: Workspace,
    order: Order,
    /// How many of the sorted rows are needed.
    limit: Option<usize>,
    rows: Vec<Row>,
    size: u64,
    /// Sorted parts of the rows from before `rows`.
    file: Option<RowFile>,
    runs: Vec<Range<usize>>,
}

impl Sorter {
    pub(super) fn new(workspace: Workspace, order: Order) -> Self {
        Self {
            workspace,
            order,
            limit: None,
            rows: Vec::new(),
            size: 0,
            file: None,
            runs: Vec::new(),
        }
    }

    /// Only the first `limit` of the sorted rows are needed.
    pub(super) const fn with_limit(mut self, limit: Option<usize>) -> Self {
        self.limit = limit;
        self
    }

    pub(super) fn push(&mut self, row: Row) -> Result<()> {
        self.workspace.check_cancelled()?;
        self.size += row_size(&row);
        self.rows.push(row);
        if let Some(limit) = self.limit
            && self.rows.len() >= limit.saturating_mul(2).max(1000)
        {
            self.drop_unneeded(limit);
        }
        if self.workspace.is_over(self.size) {
            if let Some(limit) = self.limit
                && self.rows.len() > limit
            {
                self.drop_unneeded(limit);
                // Otherwise the next rows would soon lead here again.
                if self.size <= self.workspace.limit / 2 {
                    return Ok(());
                }
            }
            self.write_run()?;
        }
        Ok(())
    }

    fn drop_unneeded(&mut self, limit: usize) {
        self.rows.sort_by(|a, b| (self.order)(a, b));
        self.rows.truncate(limit);
        self.size = self.rows.iter().map(|row| row_size(row)).sum();
    }

    /// Moves the rows from memory to the file.
    fn write_run(&mut self) -> Result<()> {
        let file = match (&mut self.file, &self.workspace.space) {
            (Some(file), _) => file,
            (none, Some(space)) => {
                none.insert(RowFile::new(space, self.workspace.merge_shape().0)?)
            }
            (None, None) => return Ok(()),
        };
        self.rows.sort_by(|a, b| (self.order)(a, b));
        let first = file.block_count();
        for row in self.rows.drain(..) {
            self.workspace.cancel.check()?;
            file.push(&row)?;
        }
        self.runs.push(file.end_run(first)?);
        self.size = 0;
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<Sorted> {
        if self.file.is_none() {
            self.rows.sort_by(|a, b| (self.order)(a, b));
            return Ok(Sorted::Memory(self.rows.into_iter()));
        }
        if !self.rows.is_empty() {
            self.write_run()?;
        }
        self.rows = Vec::new();
        let Some(mut file) = self.file else {
            return Ok(Sorted::Memory(self.rows.into_iter()));
        };

        // Not too many can be read at the same time.
        let at_once = self.workspace.merge_shape().1;
        while self.runs.len() > at_once {
            let mut surplus = self.runs.len() - at_once;
            let mut runs = std::mem::take(&mut self.runs).into_iter();
            loop {
                let mut part: Vec<_> = runs.by_ref().take(at_once.min(surplus + 1)).collect();
                if part.len() < 2 {
                    let Some(run) = part.pop() else { break };
                    self.runs.push(run);
                    continue;
                }
                surplus -= part.len() - 1;
                let first = file.block_count();
                let mut merge = Merge::new(part, &file, &self.order)?;
                while let Some(row) = merge.next(&file, &self.order)? {
                    self.workspace.check_cancelled()?;
                    file.push(&row)?;
                }
                self.runs.push(file.end_run(first)?);
            }
        }
        file.finish()?;
        Ok(Sorted::File(Box::new(SortedFile {
            merge: Merge::new(self.runs, &file, &self.order)?,
            file,
            order: self.order,
            workspace: self.workspace,
        })))
    }
}

/// The rows of a [`Sorter`] in their order.
pub(super) enum Sorted {
    Memory(std::vec::IntoIter<Row>),
    File(Box<SortedFile>),
}

pub(super) struct SortedFile {
    file: RowFile,
    merge: Merge,
    order: Order,
    workspace: Workspace,
}

impl Sorted {
    pub(super) fn next(&mut self) -> Result<Option<Row>> {
        match self {
            Self::Memory(rows) => Ok(rows.next()),
            Self::File(sorted) => {
                sorted.workspace.check_cancelled()?;
                sorted.merge.next(&sorted.file, &sorted.order)
            }
        }
    }
}

/// Reads sorted runs of a file as one.
pub(super) struct Merge {
    readers: Vec<RunReader>,
    /// The next row of each run that has one, with the number of the run. The first one comes
    /// last.
    heads: Vec<(Row, usize)>,
}

impl Merge {
    fn new(runs: Vec<Range<usize>>, file: &RowFile, order: &Order) -> Result<Self> {
        let mut merge = Self {
            heads: Vec::with_capacity(runs.len()),
            readers: runs.into_iter().map(RunReader::new).collect(),
        };
        for run in 0..merge.readers.len() {
            merge.advance(run, file, order)?;
        }
        Ok(merge)
    }

    fn advance(&mut self, run: usize, file: &RowFile, order: &Order) -> Result<()> {
        if let Some(reader) = self.readers.get_mut(run)
            && let Some(row) = reader.next(file)?
        {
            let position = self.heads.partition_point(|(other, number)| {
                order(other, &row).then(number.cmp(&run)).is_gt()
            });
            self.heads.insert(position, (row, run));
        }
        Ok(())
    }

    fn next(&mut self, file: &RowFile, order: &Order) -> Result<Option<Row>> {
        let Some((row, run)) = self.heads.pop() else {
            return Ok(None);
        };
        self.advance(run, file, order)?;
        Ok(Some(row))
    }
}

/// Rows that are read any number of times in the order in which they were added.
pub(crate) struct Rows {
    workspace: Workspace,
    len: usize,
    /// All rows, unless there is a file.
    rows: Vec<Row>,
    size: u64,
    file: Option<RowFile>,
}

impl Rows {
    pub(super) const fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            len: 0,
            rows: Vec::new(),
            size: 0,
            file: None,
        }
    }

    pub(super) fn push(&mut self, row: Row) -> Result<()> {
        self.len += 1;
        if let Some(file) = &mut self.file {
            return file.push(&row);
        }
        self.size += row_size(&row);
        self.rows.push(row);
        if let Some(space) = self.workspace.space_for(self.size) {
            let file = self.file.insert(RowFile::new(space, BLOCK_SIZE)?);
            for row in std::mem::take(&mut self.rows) {
                file.push(&row)?;
            }
        }
        Ok(())
    }

    /// Ends the additions. Before this, not all rows can be read.
    pub(super) fn finish(&mut self) -> Result<()> {
        match &mut self.file {
            Some(file) => file.finish(),
            None => Ok(()),
        }
    }

    pub(super) const fn len(&self) -> usize {
        self.len
    }
}

/// A position in [`Rows`].
#[derive(Default)]
pub(super) struct RowsReader {
    /// How many rows were read.
    pos: usize,
    run: RunReader,
}

impl RowsReader {
    pub(super) fn next<'a>(&mut self, rows: &'a Rows) -> Result<Option<Cow<'a, [Value]>>> {
        rows.workspace.check_cancelled()?;
        let row = match &rows.file {
            Some(file) => {
                if self.pos == 0 {
                    self.run.restart(0..file.block_count());
                }
                self.run.next(file)?.map(Cow::Owned)
            }
            None => rows.rows.get(self.pos).map(|row| Cow::Borrowed(&**row)),
        };
        self.pos += usize::from(row.is_some());
        Ok(row)
    }

    pub(super) const fn position(&self) -> usize {
        self.pos
    }

    pub(super) const fn rewind(&mut self) {
        self.pos = 0;
    }
}

/// A set of row numbers.
#[derive(Default)]
pub(super) struct Marks(Vec<u64>);

impl Marks {
    pub(super) fn new(count: usize) -> Self {
        Self(vec![0; count.div_ceil(64)])
    }

    pub(super) fn add(&mut self, number: usize) {
        if let Some(word) = self.0.get_mut(number / 64) {
            *word |= 1 << (number % 64);
        }
    }

    pub(super) fn has(&self, number: usize) -> bool {
        (self.0.get(number / 64)).is_some_and(|word| word >> (number % 64) & 1 == 1)
    }
}

pub(super) fn into_key(row: Row) -> Vec<KeyValue> {
    row.into_iter().map(KeyValue).collect()
}

pub(super) fn into_row(key: Vec<KeyValue>) -> Row {
    key.into_iter().map(|KeyValue(value)| value).collect()
}

/// Leaves out rows that came before.
pub(super) struct Distinct {
    workspace: Workspace,
    seen: HashSet<Vec<KeyValue>>,
    size: u64,
    /// Once `seen` is full, the rows that are not in it, each with its number at the end.
    later: Option<Sorter>,
    count: i64,
}

impl Distinct {
    pub(super) fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            seen: HashSet::new(),
            size: 0,
            later: None,
            count: 0,
        }
    }

    /// Returns the row if it is new. If that is not known yet, [`Distinct::finish`] returns it.
    pub(super) fn add(&mut self, row: Row) -> Result<Option<Row>> {
        self.workspace.check_cancelled()?;
        let key = into_key(row);
        if self.seen.contains(&key) {
            return Ok(None);
        }
        if let Some(later) = &mut self.later {
            let mut row = into_row(key);
            self.count += 1;
            row.push(Value::Int64(self.count));
            later.push(row)?;
            return Ok(None);
        }
        let row = into_row(key.clone());
        self.size += row_size(&row) + ENTRY_SIZE;
        self.seen.insert(key);
        if self.workspace.is_over(self.size) {
            let order = Box::new(compare_rows);
            self.later = Some(Sorter::new(self.workspace.clone(), order));
        }
        Ok(Some(row))
    }

    /// Returns the other rows that are new, in the order in which they came first. Each has a
    /// number after it.
    pub(super) fn finish(self) -> Result<Sorted> {
        let by_number = Box::new(|a: &[Value], b: &[Value]| compare_rows(last(a), last(b)));
        let mut found = Sorter::new(self.workspace, by_number);
        let Some(later) = self.later else {
            return found.finish();
        };
        drop(self.seen);
        let mut rows = later.finish()?;
        let mut previous: Option<Row> = None;
        while let Some(row) = rows.next()? {
            let width = row.len().saturating_sub(1);
            if (previous.as_ref()).is_none_or(|p| compare_first(width, p, &row).is_ne()) {
                found.push(row.clone())?;
                previous = Some(row);
            }
        }
        drop(rows);
        found.finish()
    }
}

fn last(row: &[Value]) -> &[Value] {
    row.last().map_or(&[], std::slice::from_ref)
}

/// Like [`Distinct`], but always knows at once whether a row is new. That takes a look into files
/// for rows that seem to be in them.
pub(super) struct SeenRows {
    workspace: Workspace,
    recent: HashSet<Vec<KeyValue>>,
    size: u64,
    /// The earlier rows. Each part is less than half as large as the one before it.
    parts: Vec<SeenPart>,
}

impl SeenRows {
    pub(super) fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            recent: HashSet::new(),
            size: 0,
            parts: Vec::new(),
        }
    }

    /// Returns whether the row is new.
    pub(super) fn add(&mut self, row: &[Value]) -> Result<bool> {
        let key = into_key(row.to_vec());
        if self.recent.contains(&key) {
            return Ok(false);
        }
        let hash = hash_of(&key);
        for part in &self.parts {
            if part.filter.may_have(hash) && part.has(hash, row)? {
                return Ok(false);
            }
        }
        self.size += row_size(row) + ENTRY_SIZE;
        self.recent.insert(key);
        if let Some(space) = self.workspace.space_for(self.size) {
            let mut rows: Vec<_> = (self.recent.drain())
                .map(|key| (hash_of(&key), into_row(key)))
                .collect();
            rows.sort_unstable_by_key(|(hash, _)| *hash);
            let mut part = SeenPart::new(space, rows.len())?;
            for (hash, mut row) in rows {
                row.push(Value::Int64(hash));
                part.push(hash, &row)?;
            }
            part.file.finish()?;
            while let Some(other) = self.parts.pop_if(|p| p.len < part.len * 2) {
                part = SeenPart::merged(space, &other, &part, &self.workspace)?;
            }
            self.parts.push(part);
            self.size = 0;
        }
        Ok(true)
    }
}

fn hash_of(key: &[KeyValue]) -> i64 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish().cast_signed()
}

/// Rows in a file, each with its hash at the end, by which they are sorted.
struct SeenPart {
    file: RowFile,
    /// The first hash of each block.
    index: Vec<i64>,
    filter: Filter,
    len: usize,
}

impl SeenPart {
    /// Small, since a search reads a whole block.
    const BLOCK_SIZE: usize = 4096;

    fn new(space: &Space, max_len: usize) -> Result<Self> {
        Ok(Self {
            file: RowFile::new(space, Self::BLOCK_SIZE)?,
            index: Vec::new(),
            filter: Filter::new(max_len),
            len: 0,
        })
    }

    fn push(&mut self, hash: i64, row: &[Value]) -> Result<()> {
        // If all blocks so far are complete, this row begins one.
        if self.index.len() == self.file.block_count() {
            self.index.push(hash);
        }
        self.filter.add(hash);
        self.len += 1;
        self.file.push(row)
    }

    fn merged(space: &Space, a: &Self, b: &Self, workspace: &Workspace) -> Result<Self> {
        let mut all = Self::new(space, a.len + b.len)?;
        let mut left = RunReader::new(0..a.file.block_count());
        let mut right = RunReader::new(0..b.file.block_count());
        let mut heads = (left.next(&a.file)?, right.next(&b.file)?);
        loop {
            workspace.check_cancelled()?;
            let is_left = match &heads {
                (Some(x), Some(y)) => last_number(x) <= last_number(y),
                (x, _) => x.is_some(),
            };
            let row = if is_left {
                std::mem::replace(&mut heads.0, left.next(&a.file)?)
            } else {
                std::mem::replace(&mut heads.1, right.next(&b.file)?)
            };
            let Some(row) = row else { break };
            all.push(last_number(&row), &row)?;
        }
        all.file.finish()?;
        Ok(all)
    }

    fn has(&self, hash: i64, row: &[Value]) -> Result<bool> {
        // Rows with this hash can already be at the end of the block before.
        let after = self.index.partition_point(|first| *first < hash);
        let mut rows = RunReader::new(after.saturating_sub(1)..self.file.block_count());
        while let Some(mut other) = rows.next(&self.file)? {
            match last_number(&other).cmp(&hash) {
                Ordering::Less => {}
                Ordering::Equal => {
                    other.pop();
                    if compare_rows(&other, row).is_eq() {
                        return Ok(true);
                    }
                }
                Ordering::Greater => break,
            }
        }
        Ok(false)
    }
}

fn last_number(row: &[Value]) -> i64 {
    match row.last() {
        Some(Value::Int64(number)) => *number,
        _ => 0,
    }
}

/// A Bloom filter with 10 bits for each row, which is wrong about 1 % of the rows that are not
/// there.
struct Filter(Marks);

impl Filter {
    fn new(len: usize) -> Self {
        Self(Marks::new(len.saturating_mul(10).max(64)))
    }

    fn bits(&self, hash: i64) -> impl Iterator<Item = usize> + use<> {
        let hash = hash.cast_unsigned();
        let count = (self.0.0.len() * 64) as u64;
        let step = hash.rotate_left(32) | 1;
        (0..7).map(move |i| (hash.wrapping_add(step.wrapping_mul(i)) % count) as usize)
    }

    fn add(&mut self, hash: i64) {
        for bit in self.bits(hash) {
            self.0.add(bit);
        }
    }

    fn may_have(&self, hash: i64) -> bool {
        self.bits(hash).all(|bit| self.0.has(bit))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::spool::Limits;

    /// Runs `test` with room for `limit` bytes, and then with room for everything. Both have to
    /// return the same.
    fn compare_limits<T: PartialEq>(name: &str, limit: u64, test: impl Fn(&Workspace) -> T) {
        let id = std::process::id();
        let dir = std::env::temp_dir().join(format!("sable_spill_{name}_{id}"));
        std::fs::create_dir_all(&dir).unwrap();
        let space = Space::new(&dir, Limits::default());
        let workspace = |limit| Workspace::new(Some(space.clone()), limit, CancelHandle::default());
        let in_memory = test(&workspace(u64::MAX));
        assert_eq!(space.written(), 0);
        assert!(test(&workspace(limit)) == in_memory, "{name}");
        assert!(space.written() > 0);
        assert_eq!(space.used(), [0; 3]);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Numbers that look random, but are always the same.
    fn numbers(count: usize, below: i64) -> impl Iterator<Item = i64> {
        let mut state = 1_u64;
        (0..count).map(move |_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as i64 % below
        })
    }

    fn text(value: &Value) -> String {
        format!("{value:?}")
    }

    fn sort(workspace: &Workspace, limit: Option<usize>) -> Vec<String> {
        let order = Box::new(|a: &[Value], b: &[Value]| compare_first(1, a, b));
        let mut sorter = Sorter::new(workspace.clone(), order).with_limit(limit);
        for (index, n) in numbers(20_000, 500).enumerate() {
            let key = if n == 7 { Value::Null } else { Value::Int64(n) };
            sorter.push(vec![key, Value::Int64(index as i64)]).unwrap();
        }
        let mut sorted = sorter.finish().unwrap();
        let mut all = Vec::new();
        while let Some(row) = sorted.next().unwrap() {
            all.push(row.iter().map(text).collect::<Vec<_>>().join(" "));
        }
        all
    }

    #[test]
    fn sorting_is_stable_in_any_number_of_passes() {
        // With 10,000 bytes there are far more runs than can be merged at once.
        for limit in [10_000, 300_000] {
            compare_limits("sort", limit, |workspace| sort(workspace, None));
        }
        compare_limits("first", 10_000, |workspace| {
            let mut first = sort(workspace, Some(700));
            // Files can have more than what was asked for.
            first.truncate(700);
            assert!(first == sort(workspace, None).get(..700).unwrap());
            first
        });
    }

    #[test]
    fn rows_are_new_only_once() {
        compare_limits("seen", 10_000, |workspace| {
            let mut seen = SeenRows::new(workspace.clone());
            let mut distinct = Distinct::new(workspace.clone());
            let (mut a, mut b) = (Vec::new(), Vec::new());
            for n in numbers(20_000, 9_000) {
                // Equal numbers of both types are the same.
                let value = match n % 3 {
                    0 => Value::Float64((n / 2) as f64),
                    1 if n < 50 => Value::Null,
                    _ => Value::Int64(n / 2),
                };
                let row = vec![Value::Text("x".into()), value];
                if seen.add(&row).unwrap() {
                    a.push(text(row.last().unwrap()));
                }
                if let Some(row) = distinct.add(row).unwrap() {
                    b.push(text(row.last().unwrap()));
                }
            }
            let mut rest = distinct.finish().unwrap();
            while let Some(row) = rest.next().unwrap() {
                b.push(text(row.get(1).unwrap()));
            }
            assert!(a.len() > 3000);
            assert!(a == b);
            a
        });
    }

    #[test]
    fn rows_can_be_read_again() {
        compare_limits("rows", 10_000, |workspace| {
            let mut rows = Rows::new(workspace.clone());
            for n in numbers(5000, 100) {
                rows.push(vec![Value::Int64(n), Value::Text("y".repeat(n as usize))])
                    .unwrap();
            }
            rows.finish().unwrap();
            let mut reader = RowsReader::default();
            let mut all = Vec::new();
            for count in [10, 5000, 0, 5000] {
                reader.rewind();
                for _ in 0..count {
                    all.push(reader.next(&rows).unwrap().unwrap().into_owned());
                }
                assert_eq!(reader.position(), count);
                if count == rows.len() {
                    assert!(reader.next(&rows).unwrap().is_none());
                }
            }
            all
        });
    }

    #[test]
    fn work_mem_is_read_and_shown() {
        for (text, shown) in [
            ("64", "64kB"),
            ("64kB", "64kB"),
            ("65536 B", "64kB"),
            (" 4MB ", "4MB"),
            ("4097", "4097kB"),
            ("1024MB", "1GB"),
            ("1TB", "1TB"),
            ("2147483647", "2147483647kB"),
        ] {
            assert_eq!(show_work_mem(parse_work_mem(text).unwrap()), shown);
        }
        for text in [
            "",
            "MB",
            "63",
            "-1",
            "4mb",
            "1.5GB",
            "2TB",
            "99999999999999999TB",
        ] {
            assert_eq!(
                parse_work_mem(text).unwrap_err().sqlstate(),
                "22023",
                "{text}"
            );
        }
    }
}
