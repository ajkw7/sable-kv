//! Temporary files with rows, in the directory of the database, which nobody else can open. Rows
//! that a client fetches later are kept here, in memory if they are few. `exec::spill` uses the
//! files for what a running query cannot hold in memory.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::array::ArrayValue;
use crate::cancel::CancelHandle;
use crate::encoding::{decode_row_value, encode_row_value, read_u8, read_u32};
use crate::error::{Result, SqlError};
use crate::types::{DataType, Value};

const MB: u64 = 1024 * 1024;

/// How the names of the files begin and end. The storage engine ignores such files. The name is
/// from when only cursors had some. Older versions delete those that a power loss left too.
const FILE_PREFIX: &str = "cursor-";
const FILE_SUFFIX: &str = ".tmp";

/// About how much of a file is written and read at once.
pub(crate) const BLOCK_SIZE: usize = 64 * 1024;

/// Limits for one session, and for all of them together.
#[derive(Clone, Copy)]
struct Limit {
    session: u64,
    all: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    /// How much memory the rows of one result may take, by estimate, before they go to a file.
    rows: u64,
    /// The same for all results. What does not fit goes to a file too.
    memory: Limit,
    disk: Limit,
    /// The number of files, since the storage engine needs some too.
    files: Limit,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            rows: 4 * MB,
            memory: Limit {
                session: 64 * MB,
                all: 512 * MB,
            },
            disk: Limit {
                session: 4096 * MB,
                all: 16384 * MB,
            },
            files: Limit {
                session: 64,
                all: 256,
            },
        }
    }
}

/// Counts how much of something is in use.
struct Pool {
    used: AtomicU64,
    max: u64,
    /// What this is a part of.
    whole: Option<Arc<Pool>>,
}

impl Pool {
    fn new(max: u64, whole: Option<Arc<Self>>) -> Arc<Self> {
        Arc::new(Self {
            used: AtomicU64::new(0),
            max,
            whole,
        })
    }

    /// Fails with the limit that would be exceeded.
    fn take(&self, amount: u64) -> std::result::Result<(), u64> {
        let before = self.used.fetch_add(amount, Ordering::Relaxed);
        let result = if before.saturating_add(amount) > self.max {
            Err(self.max)
        } else {
            self.whole.as_ref().map_or(Ok(()), |w| w.take(amount))
        };
        if result.is_err() {
            self.used.fetch_sub(amount, Ordering::Relaxed);
        }
        result
    }

    fn give_back(&self, amount: u64) {
        self.used.fetch_sub(amount, Ordering::Relaxed);
        if let Some(whole) = &self.whole {
            whole.give_back(amount);
        }
    }
}

/// A part of a [`Pool`], which is given back when this is dropped.
struct Share {
    pool: Arc<Pool>,
    amount: u64,
}

impl Share {
    fn new(pool: &Arc<Pool>) -> Self {
        Self {
            pool: Arc::clone(pool),
            amount: 0,
        }
    }

    fn grow(&mut self, amount: u64) -> std::result::Result<(), u64> {
        self.pool.take(amount)?;
        self.amount += amount;
        Ok(())
    }

    fn clear(&mut self) {
        self.pool.give_back(std::mem::take(&mut self.amount));
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Where results can be kept, and how much of that is in use.
#[derive(Clone)]
pub(crate) struct Space {
    dir: Arc<Path>,
    limits: Limits,
    memory: Arc<Pool>,
    disk: Arc<Pool>,
    files: Arc<Pool>,
    /// How many bytes were written to files, also to those that are gone.
    written: Arc<AtomicU64>,
}

impl Space {
    /// The space of a whole database, whose directory is `dir`.
    pub(crate) fn new(dir: &Path, limits: Limits) -> Self {
        remove_leftovers(dir);
        Self {
            dir: dir.into(),
            limits,
            memory: Pool::new(limits.memory.all, None),
            disk: Pool::new(limits.disk.all, None),
            files: Pool::new(limits.files.all, None),
            written: Arc::default(),
        }
    }

    /// The part of this that one session can use.
    pub(crate) fn for_session(&self) -> Self {
        let part = |limit: Limit, whole: &Arc<Pool>| {
            let whole = Arc::clone(whole);
            Pool::new(limit.session, Some(whole))
        };
        Self {
            dir: Arc::clone(&self.dir),
            limits: self.limits,
            memory: part(self.limits.memory, &self.memory),
            disk: part(self.limits.disk, &self.disk),
            files: part(self.limits.files, &self.files),
            written: Arc::default(),
        }
    }

    pub(crate) fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn used(&self) -> [u64; 3] {
        [&self.memory, &self.disk, &self.files].map(|pool| pool.used.load(Ordering::Relaxed))
    }
}

/// Deletes files that are still there after a power loss. One that is in use by another handle to
/// the database has no name any more, or cannot be deleted.
fn remove_leftovers(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let number = (name.to_str())
            .and_then(|n| n.strip_prefix(FILE_PREFIX))
            .and_then(|n| n.strip_suffix(FILE_SUFFIX));
        if number.is_some_and(|n| n.parse::<u64>().is_ok()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Makes a file that only this handle can reach, and that is gone once it is closed, also if the
/// process crashes.
fn private_file(dir: &Path) -> io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        options
            .share_mode(0)
            .custom_flags(FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE);
    }
    loop {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{FILE_PREFIX}{number}{FILE_SUFFIX}"));
        match options.open(&path) {
            Ok(file) => {
                #[cfg(not(windows))]
                std::fs::remove_file(&path)?;
                return Ok(file);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

fn file_error(e: &io::Error) -> SqlError {
    SqlError::Other {
        sqlstate: match e.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => "53100",
            _ => "58030",
        },
        msg: format!("a temporary file for rows failed: {e}"),
    }
}

/// The rows of a result, which can be read in any order once all are there.
pub(crate) struct Spool {
    len: usize,
    /// All rows, unless there is a file.
    rows: Vec<Vec<Value>>,
    file: Option<RowFile>,
    /// For what is in memory.
    _memory: Option<Share>,
}

impl Spool {
    /// Keeps rows in memory that are about to be sent, without counting them.
    pub(crate) const fn in_memory(rows: Vec<Vec<Value>>) -> Self {
        Self {
            len: rows.len(),
            rows,
            file: None,
            _memory: None,
        }
    }

    /// Takes all rows that `next` returns.
    pub(crate) fn fill(
        space: &Space,
        mut next: impl FnMut() -> Result<Option<Vec<Value>>>,
    ) -> Result<Self> {
        let mut memory = Share::new(&space.memory);
        let mut len = 0;
        let mut rows = Vec::new();
        let mut file: Option<RowFile> = None;
        while let Some(row) = next()? {
            len += 1;
            if let Some(file) = &mut file {
                file.push(&row)?;
                continue;
            }
            let size = row_size(&row);
            let fits = memory.amount.saturating_add(size) <= space.limits.rows;
            if fits && memory.grow(size).is_ok() {
                rows.push(row);
                continue;
            }
            let mut new = RowFile::new(space, BLOCK_SIZE)?;
            for row in std::mem::take(&mut rows).iter().chain([&row]) {
                new.push(row)?;
            }
            memory.clear();
            file = Some(new);
        }
        rows.shrink_to_fit();
        if let Some(file) = &mut file {
            file.finish()?;
            // Counted even if it is over the limit, but it is less than a thousandth of the file.
            let size = size_of_val(file.blocks.as_slice()) as u64;
            let _ = memory.grow(size);
        }
        Ok(Self {
            len,
            rows,
            file,
            _memory: Some(memory),
        })
    }

    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    /// Returns the rows with these numbers from 0. If `forget` is set they are not needed again.
    pub(crate) fn read(
        &mut self,
        numbers: Range<usize>,
        forget: bool,
        cancel: &CancelHandle,
    ) -> Result<Vec<Vec<Value>>> {
        if let Some(file) = &self.file {
            return file.read(numbers, cancel);
        }
        let selected = self.rows.get_mut(numbers).unwrap_or_default();
        Ok(if forget {
            selected.iter_mut().map(std::mem::take).collect()
        } else {
            selected.to_vec()
        })
    }
}

/// About how much memory a row takes.
pub(crate) fn row_size(row: &[Value]) -> u64 {
    fn size(row: &[Value]) -> usize {
        let heap = row.iter().map(|value| match value {
            Value::Text(text) => text.len(),
            Value::Array(array) => size(array.items()) + size_of_val(array.dims()),
            _ => 0,
        });
        size_of::<Vec<Value>>() + size_of_val(row) + heap.sum::<usize>()
    }
    size(row) as u64
}

/// Rows that are read from a file in one piece.
struct Block {
    /// The number of its first row.
    first: usize,
    offset: u64,
}

/// Rows in a file. Each has its length before it.
pub(crate) struct RowFile {
    file: File,
    total_written: Arc<AtomicU64>,
    /// About how large a block is.
    block_size: usize,
    blocks: Vec<Block>,
    size: u64,
    /// The rows that are not in the file yet, and how many are.
    buffer: Vec<u8>,
    written: usize,
    len: usize,
    disk: Share,
    /// For the number of files.
    _slot: Share,
}

impl RowFile {
    pub(crate) fn new(space: &Space, block_size: usize) -> Result<Self> {
        let mut slot = Share::new(&space.files);
        slot.grow(1).map_err(|max| SqlError::Other {
            sqlstate: "54000",
            msg: format!("cursors and queries need more than {max} temporary files"),
        })?;
        Ok(Self {
            file: private_file(&space.dir).map_err(|e| file_error(&e))?,
            total_written: Arc::clone(&space.written),
            block_size,
            blocks: Vec::new(),
            size: 0,
            buffer: Vec::new(),
            written: 0,
            len: 0,
            disk: Share::new(&space.disk),
            _slot: slot,
        })
    }

    pub(crate) fn push(&mut self, row: &[Value]) -> Result<()> {
        let start = self.buffer.len();
        self.buffer.extend_from_slice(&[0; 8]);
        encode_row(&mut self.buffer, row);
        let length = (self.buffer.len() - start - 8) as u64;
        if let Some(field) = self.buffer.get_mut(start..start + 8) {
            field.copy_from_slice(&length.to_le_bytes());
        }
        self.len += 1;
        if self.buffer.len() >= self.block_size {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let size = self.buffer.len() as u64;
        self.disk.grow(size).map_err(|max| SqlError::Other {
            sqlstate: "54000",
            msg: format!(
                "cursors and queries would need more than {} MB of temporary files",
                max / MB
            ),
        })?;
        (self.file.seek(SeekFrom::Start(self.size)))
            .and_then(|_| self.file.write_all(&self.buffer))
            .map_err(|e| file_error(&e))?;
        self.total_written.fetch_add(size, Ordering::Relaxed);
        self.blocks.push(Block {
            first: self.written,
            offset: self.size,
        });
        self.size += size;
        self.written = self.len;
        self.buffer.clear();
        // A single large row should not keep its memory.
        self.buffer.shrink_to(2 * self.block_size);
        Ok(())
    }

    /// Ends a run of rows that belong together. Returns its blocks, which begin with number
    /// `first`.
    pub(crate) fn end_run(&mut self, first: usize) -> Result<Range<usize>> {
        self.flush()?;
        Ok(first..self.blocks.len())
    }

    pub(crate) const fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Writes what is not in the file yet, and gives back the memory for more.
    pub(crate) fn finish(&mut self) -> Result<()> {
        self.flush()?;
        self.buffer = Vec::new();
        self.blocks.shrink_to_fit();
        Ok(())
    }

    /// Replaces `bytes` by those of a block.
    fn read_block(&self, number: usize, bytes: &mut Vec<u8>) -> Result<()> {
        let start = self.blocks.get(number).ok_or_else(broken)?.offset;
        let end = self.blocks.get(number + 1).map_or(self.size, |b| b.offset);
        bytes.resize((end - start) as usize, 0);
        let mut file = &self.file;
        (file.seek(SeekFrom::Start(start)))
            .and_then(|_| file.read_exact(bytes))
            .map_err(|e| file_error(&e))
    }

    fn read(&self, numbers: Range<usize>, cancel: &CancelHandle) -> Result<Vec<Vec<Value>>> {
        let mut rows = Vec::new();
        if numbers.is_empty() {
            return Ok(rows);
        }
        let start = (self.blocks).partition_point(|b| b.first <= numbers.start);
        let blocks = self.blocks.iter().enumerate();
        let mut bytes = Vec::new();
        for (index, block) in blocks.skip(start.saturating_sub(1)) {
            if block.first >= numbers.end {
                break;
            }
            self.read_block(index, &mut bytes)?;
            let mut rest = bytes.as_slice();
            let mut number = block.first;
            while number < numbers.end && !rest.is_empty() {
                cancel.check()?;
                let row;
                (row, rest) = split_row(rest)?;
                if number >= numbers.start {
                    rows.push(decode_row(row)?);
                }
                number += 1;
            }
        }
        Ok(rows)
    }
}

/// Reads some blocks of a [`RowFile`] from the first row to the last.
#[derive(Default)]
pub(crate) struct RunReader {
    blocks: Range<usize>,
    /// The current block, of which the rows up to `pos` were returned.
    bytes: Vec<u8>,
    pos: usize,
}

impl RunReader {
    pub(crate) fn new(blocks: Range<usize>) -> Self {
        Self {
            blocks,
            ..Self::default()
        }
    }

    /// Goes on with other blocks.
    pub(crate) fn restart(&mut self, blocks: Range<usize>) {
        self.blocks = blocks;
        self.bytes.clear();
        self.pos = 0;
    }

    pub(crate) fn next(&mut self, file: &RowFile) -> Result<Option<Vec<Value>>> {
        if self.pos >= self.bytes.len() {
            let Some(number) = self.blocks.next() else {
                self.bytes = Vec::new();
                self.pos = 0;
                return Ok(None);
            };
            file.read_block(number, &mut self.bytes)?;
            self.pos = 0;
        }
        let (row, rest) = split_row(self.bytes.get(self.pos..).unwrap_or_default())?;
        self.pos = self.bytes.len() - rest.len();
        decode_row(row).map(Some)
    }
}

fn split_row(bytes: &[u8]) -> Result<(&[u8], &[u8])> {
    let row = bytes.split_first_chunk::<8>().and_then(|(length, rest)| {
        let length = usize::try_from(u64::from_le_bytes(*length)).ok()?;
        rest.split_at_checked(length)
    });
    row.ok_or_else(broken)
}

fn broken() -> SqlError {
    SqlError::Internal("a temporary file for rows is broken".into())
}

/// The types that elements of arrays can have, as opposed to those in tables also the ones of
/// the system catalogs. A file has their positions here.
const ELEMENTS: [DataType; 12] = [
    DataType::Boolean,
    DataType::Int64,
    DataType::Float64,
    DataType::Text,
    DataType::Date,
    DataType::Time,
    DataType::Timestamp,
    DataType::TimestampTz,
    DataType::Interval,
    DataType::Oid,
    DataType::Name,
    DataType::Char,
];

/// What stands before an array, which no type has as its tag.
const ARRAY: u8 = 0xff;

fn encode_row(out: &mut Vec<u8>, row: &[Value]) {
    for value in row {
        let Value::Array(array) = value else {
            encode_row_value(out, value);
            continue;
        };
        let element = ELEMENTS.iter().position(|ty| *ty == array.element());
        // No type is missing above. If one were, reading would fail.
        let element = element.unwrap_or(ELEMENTS.len());
        out.extend_from_slice(&[ARRAY, element as u8, array.dims().len() as u8]);
        for len in array.dims() {
            out.extend_from_slice(&(*len as u32).to_le_bytes());
        }
        for item in array.items() {
            encode_row_value(out, item);
        }
    }
}

fn decode_row(mut bytes: &[u8]) -> Result<Vec<Value>> {
    let mut row = Vec::new();
    while let Some((tag, rest)) = bytes.split_first() {
        if *tag != ARRAY {
            row.push(decode_row_value(&mut bytes)?);
            continue;
        }
        bytes = rest;
        let element = ELEMENTS.get(usize::from(read_u8(&mut bytes)?));
        let dims = (0..read_u8(&mut bytes)?)
            .map(|_| read_u32(&mut bytes).map(|len| len as usize))
            .collect::<Result<Vec<_>>>()?;
        let count = match dims.as_slice() {
            [] => 0,
            dims => dims.iter().product(),
        };
        let items = (0..count)
            .map(|_| decode_row_value(&mut bytes))
            .collect::<Result<_>>()?;
        let element = element.ok_or_else(broken)?;
        row.push(Value::Array(ArrayValue::with_dims(*element, items, dims)?));
    }
    row.shrink_to_fit();
    Ok(row)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::datetime::Interval;

    const LIMITS: Limits = Limits {
        rows: 10_000,
        memory: Limit {
            session: 15_000,
            all: 20_000,
        },
        disk: Limit {
            session: 1_000_000,
            all: 1_500_000,
        },
        files: Limit { session: 3, all: 4 },
    };

    fn with_space(name: &str, test: impl FnOnce(&Space, &Path)) {
        let id = std::process::id();
        let dir: PathBuf = std::env::temp_dir().join(format!("sable_spool_{name}_{id}"));
        std::fs::create_dir_all(&dir).unwrap();
        let space = Space::new(&dir, LIMITS);
        test(&space, &dir);
        assert_eq!(space.used(), [0; 3]);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Makes rows whose text has this many bytes.
    fn fill(space: &Space, count: usize, bytes: usize) -> Result<Spool> {
        let mut numbers = 0..count;
        Spool::fill(space, || Ok(numbers.next().map(|n| row(n, bytes))))
    }

    fn row(n: usize, bytes: usize) -> Vec<Value> {
        vec![Value::Int64(n as i64), Value::Text("x".repeat(bytes))]
    }

    fn state(result: Result<Spool>) -> &'static str {
        result.err().unwrap().sqlstate()
    }

    #[test]
    fn rows_come_back_from_memory_and_from_a_file() {
        with_space("read", |space, _| {
            let session = space.for_session();
            let cancel = CancelHandle::default();
            // Few rows, blocks of many rows, and blocks of a single one.
            for (count, bytes, is_file) in [(20, 10, false), (3000, 100, true), (7, 90_000, true)] {
                let mut spool = fill(&session, count, bytes).unwrap();
                assert_eq!(spool.len(), count);
                assert_eq!(spool.file.is_some(), is_file);
                let blocks = spool.file.iter().flat_map(|f| &f.blocks);
                let mut edges: Vec<_> = blocks.map(|b| b.first).collect();
                assert!(!is_file || edges.len() > 3);
                edges.extend([0, 1, count / 2, count - 1, count]);
                for &from in &edges {
                    for to in edges.iter().flat_map(|e| [*e, e + 1]) {
                        let numbers = from..to.min(count);
                        if from > to || numbers.len() > 1000 && from > 0 {
                            continue;
                        }
                        let rows = spool.read(numbers.clone(), false, &cancel).unwrap();
                        let expected: Vec<_> = numbers.map(|n| row(n, bytes)).collect();
                        assert!(rows == expected, "{from}..{to} of {count}");
                    }
                }
            }
        });
    }

    #[test]
    fn every_value_comes_back() {
        with_space("values", |space, _| {
            let mut row = vec![
                Value::Null,
                Value::Boolean(true),
                Value::Int64(-5),
                Value::Float64(-0.0),
                Value::Text("a\0b".into()),
                Value::Date(-1),
                Value::Time(1),
                Value::Timestamp(-2),
                Value::TimestampTz(3),
                Value::Interval(Interval {
                    months: 1,
                    days: -2,
                    micros: 3,
                }),
            ];
            let scalars = row.clone();
            for element in ELEMENTS {
                assert!(element.array_of().is_some());
                let value = scalars
                    .iter()
                    .find(|v| v.data_type() == element.value_type());
                let mut items = vec![value.unwrap().clone(), Value::Null];
                if element == DataType::Oid {
                    items[0] = Value::Int64(7);
                }
                for dims in [vec![2], vec![1, 2], vec![2, 1, 1]] {
                    let array = ArrayValue::with_dims(element, items.clone(), dims);
                    row.push(Value::Array(array.unwrap()));
                }
                row.push(Value::Array(ArrayValue::new(element, Vec::new()).unwrap()));
            }
            // Large enough for a file.
            row.push(Value::Text("x".repeat(20_000)));
            let mut rows = [row.clone(), Vec::new(), row.clone()].into_iter();
            let mut spool = Spool::fill(space, || Ok(rows.next())).unwrap();
            assert!(spool.file.is_some());
            let found = spool.read(0..3, false, &CancelHandle::default()).unwrap();
            assert_eq!(
                format!("{found:?}"),
                format!("{:?}", [row.clone(), Vec::new(), row])
            );
        });
    }

    #[test]
    fn memory_disk_and_files_are_limited() {
        with_space("limits", |space, _| {
            let (a, b) = (space.for_session(), space.for_session());
            let in_memory = |spool: &Spool| spool.file.is_none();
            // A session has room for one of these, and all of them for two.
            let first = fill(&a, 1, 9000).unwrap();
            let second = fill(&a, 1, 9000).unwrap();
            let third = fill(&b, 1, 9000).unwrap();
            assert!(in_memory(&first) && !in_memory(&second) && in_memory(&third));
            let other = fill(&space.for_session(), 1, 9000).unwrap();
            assert!(!in_memory(&other));
            assert_eq!(space.used()[2], 2);
            // The index of a file is all that it needs.
            drop((first, third));
            assert!(space.used()[0] < 100);
            drop((second, other));

            // An error gives everything back.
            assert_eq!(state(fill(&a, 20, 60_000)), "54000");
            assert_eq!(space.used(), [0; 3]);
            let large = fill(&a, 15, 60_000).unwrap();
            assert_eq!(state(fill(&a, 3, 60_000)), "54000");
            assert_eq!(state(fill(&b, 11, 60_000)), "54000");
            assert!(space.used()[1] < 1_000_000);
            drop(large);

            let mut spools: Vec<_> = (0..3).map(|_| fill(&a, 1, 20_000).unwrap()).collect();
            assert_eq!(state(fill(&a, 1, 20_000)), "54000");
            spools.push(fill(&b, 1, 20_000).unwrap());
            assert_eq!(state(fill(&b, 1, 20_000)), "54000");
        });
    }

    #[test]
    fn files_are_private_and_do_not_stay() {
        with_space("files", |space, dir| {
            let names = || -> Vec<_> {
                let entries = std::fs::read_dir(dir).unwrap();
                entries.map(|e| e.unwrap().path()).collect()
            };
            let mut spool = fill(space, 100, 1000).unwrap();
            // Windows shows a name, but does not let anybody open it.
            for path in names() {
                assert!(File::open(path).is_err());
            }
            // What a power loss leaves behind goes away. Similar files and the one in use stay.
            let leftover = dir.join("cursor-0.tmp");
            let mine = dir.join("cursor-notes.tmp");
            std::fs::write(&leftover, "x").unwrap();
            std::fs::write(&mine, "x").unwrap();
            let _ = Space::new(dir, LIMITS);
            assert!(!leftover.exists() && mine.exists());
            let rows = spool.read(99..100, false, &CancelHandle::default());
            assert!(rows.unwrap() == [row(99, 1000)]);
            std::fs::remove_file(mine).unwrap();
            drop(spool);
            assert!(names().is_empty());

            // Without the directory there is an error, not a panic.
            let missing = Space::new(&dir.join("missing"), LIMITS);
            assert_eq!(state(fill(&missing, 100, 1000)), "58030");
        });
    }

    #[test]
    fn reading_can_be_cancelled() {
        with_space("cancel", |space, _| {
            let mut spool = fill(space, 100, 1000).unwrap();
            let cancel = CancelHandle::default();
            let _running = cancel.start();
            cancel.cancel();
            let error = spool.read(0..100, false, &cancel).unwrap_err();
            assert_eq!(error.sqlstate(), "57014");
        });
    }
}
