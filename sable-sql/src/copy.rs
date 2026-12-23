//! `COPY ... FROM STDIN` and `COPY ... TO STDOUT`.
//!
//! Rows are read and written one by one. Those that `COPY FROM` adds wait in memory for the
//! commit, like the rows of an `INSERT`, so their number is limited.

use std::ops::Range;

use crate::error::{Result, SqlError};
use crate::exec::operator::build_operator;
use crate::exec::{
    QueryResult, describe_statement, execute_statement, fill_defaults, foreign_keys::ForeignKeys,
    get_table_for_write, store_new_row, target_columns, validate_not_null,
};
use crate::mvcc::Transaction;
use crate::pgwire::{decode_binary_param, encode_binary};
use crate::planner::logical::bind_select;
use crate::planner::optimizer::optimize;
use crate::planner::physical::plan_physical;
use crate::sql::ast::{CopyFormat, CopyHeader, CopyOptions, CopyStmt, Statement};
use crate::types::{SchemaColumn, Value};

/// Largest amount of memory that the rows of one `COPY FROM` may take, by estimate.
const MAX_COPY_MEMORY: usize = 512 * 1024 * 1024;
/// What an entry of a transaction takes besides its data, in that estimate.
const ENTRY_OVERHEAD: usize = 150;
/// Largest row that `COPY FROM` reads.
const MAX_ROW_LEN: usize = 64 * 1024 * 1024;

const BINARY_SIGNATURE: &[u8] = b"PGCOPY\n\xff\r\n\0";
/// In the text and CSV formats, a line that ends the data.
const END_MARKER: &[u8] = b"\\.";

/// The client's side of a `COPY`.
pub(crate) trait CopyIo {
    /// Asks the client for data with this many columns.
    fn start_in(&mut self, binary: bool, columns: usize) -> Result<()>;
    /// Waits for data, and returns `None` at its end. Fails when `check` does while waiting.
    fn receive(&mut self, check: &dyn Fn() -> Result<()>) -> Result<Option<Vec<u8>>>;
    /// Tells the client that data with this many columns follows.
    fn start_out(&mut self, binary: bool, columns: usize) -> Result<()>;
    fn send(&mut self, data: &[u8]) -> Result<()>;
    fn end_out(&mut self) -> Result<()>;
}

/// For statements that do not come from a client.
pub(crate) struct NoCopy;

impl NoCopy {
    fn refuse<T>() -> Result<T> {
        Err(SqlError::Unsupported(
            "COPY needs a client that is connected to the server".into(),
        ))
    }
}

impl CopyIo for NoCopy {
    fn start_in(&mut self, _: bool, _: usize) -> Result<()> {
        Self::refuse()
    }
    fn receive(&mut self, _: &dyn Fn() -> Result<()>) -> Result<Option<Vec<u8>>> {
        Self::refuse()
    }
    fn start_out(&mut self, _: bool, _: usize) -> Result<()> {
        Self::refuse()
    }
    fn send(&mut self, _: &[u8]) -> Result<()> {
        Self::refuse()
    }
    fn end_out(&mut self) -> Result<()> {
        Self::refuse()
    }
}

pub(crate) fn execute_copy(
    stmt: &CopyStmt,
    tx: &mut Transaction,
    params: &[Value],
    io: &mut dyn CopyIo,
) -> Result<QueryResult> {
    tx.check_cancelled()?;
    let count = match stmt {
        CopyStmt::From {
            table,
            columns,
            options,
        } => copy_from(table, columns.as_deref(), options, tx, io, MAX_COPY_MEMORY)?,
        CopyStmt::To { query, options } => copy_to(query, options, tx, params, io)?,
    };
    Ok(QueryResult::Command {
        tag: format!("COPY {count}"),
        rows_affected: count,
    })
}

fn bad_format(msg: impl Into<String>) -> SqlError {
    SqlError::Other {
        sqlstate: "22P04",
        msg: msg.into(),
    }
}

fn too_large(msg: String) -> SqlError {
    SqlError::Other {
        sqlstate: "54000",
        msg,
    }
}

fn copy_from(
    table: &str,
    columns: Option<&[String]>,
    options: &CopyOptions,
    tx: &mut Transaction,
    io: &mut dyn CopyIo,
    max_memory: usize,
) -> Result<u64> {
    let table = get_table_for_write(tx, table)?;
    let targets = target_columns(&table, columns)?;
    let target_defs = targets
        .iter()
        .filter_map(|&idx| table.columns.get(idx))
        .collect::<Vec<_>>();
    let defaults: Vec<Value> = table
        .columns
        .iter()
        .map(|c| c.default_at(tx.started()))
        .collect::<Result<_>>()?;
    let visible = table.visible_column_count();
    // Each index has an entry for the row, and another one if it is unique.
    let entries = 1 + table
        .indexes
        .iter()
        .map(|i| 1 + usize::from(i.unique))
        .sum::<usize>();

    let mut foreign_keys = ForeignKeys::default();
    let mut input = Input::new(options);
    let mut header = options.header;
    let (mut count, mut memory) = (0u64, 0usize);
    io.start_in(options.format == CopyFormat::Binary, targets.len())?;
    loop {
        let chunk = io.receive(&|| tx.check_cancelled())?;
        let done = chunk.is_none();
        input.add(&chunk.unwrap_or_default())?;
        while let Some(mut fields) = input.next_row(done)? {
            tx.check_cancelled()?;
            if header != CopyHeader::No {
                if header == CopyHeader::Match {
                    let names = target_defs.iter().map(|c| c.name.as_str());
                    check_header(&fields.values, names.collect())?;
                }
                header = CopyHeader::No;
                continue;
            }
            let position = |column: Option<&str>| {
                let column = column.map_or_else(String::new, |c| format!(", column {c}"));
                format!("COPY {}, line {}{column}", table.name, fields.line)
            };
            if let Some(missing) = target_defs.get(fields.values.len()) {
                return Err(bad_format(format!(
                    "missing data for column \"{}\" ({})",
                    missing.name,
                    position(None)
                )));
            }
            if fields.values.len() > targets.len() {
                return Err(bad_format(format!(
                    "extra data after last expected column ({})",
                    position(None)
                )));
            }
            let mut row = defaults.clone();
            for ((&idx, def), field) in targets.iter().zip(&target_defs).zip(&mut fields.values) {
                let value = match field.take() {
                    None => Ok(Value::Null),
                    Some(bytes) if options.format == CopyFormat::Binary => {
                        decode_binary_param(&bytes, def.data_type.pg_oid(), idx + 1)
                            .map_err(SqlError::from)
                    }
                    Some(bytes) => {
                        text(bytes).and_then(|s| Value::parse_pg_text(&s, def.data_type))
                    }
                };
                let value = value.and_then(|v| v.cast_to(def.data_type)).map_err(|e| {
                    let place = position(Some(&def.name));
                    SqlError::Other {
                        sqlstate: e.sqlstate(),
                        msg: format!("{e} ({place})"),
                    }
                })?;
                if let Some(slot) = row.get_mut(idx) {
                    *slot = value;
                }
            }
            memory = memory.saturating_add((fields.len + ENTRY_OVERHEAD).saturating_mul(entries));
            if memory > max_memory {
                return Err(too_large(format!(
                    "the rows of one COPY may take at most {} MiB of memory, split the data ({})",
                    max_memory / (1024 * 1024),
                    position(None)
                )));
            }
            fill_defaults(tx, &table, &mut row, |idx| targets.contains(&idx))?;
            validate_not_null(&table, row.get(..visible).unwrap_or(&row))?;
            let (_, row) = store_new_row(tx, &table, row)?;
            foreign_keys.inserted(&table, &row)?;
            count += 1;
        }
        if done {
            foreign_keys.finish(tx)?;
            return Ok(count);
        }
    }
}

/// Converts a field to text, as any other text that the server receives.
fn text(bytes: Vec<u8>) -> Result<String> {
    (String::from_utf8(bytes).ok())
        .filter(|s| !s.contains('\0'))
        .ok_or_else(|| SqlError::Other {
            sqlstate: "22021",
            msg: "invalid byte sequence for encoding \"UTF8\"".into(),
        })
}

fn check_header(fields: &[Field], expected: Vec<&str>) -> Result<()> {
    if fields.len() != expected.len() {
        return Err(bad_format(format!(
            "wrong number of fields in header line: got {}, expected {}",
            fields.len(),
            expected.len()
        )));
    }
    for (idx, (field, name)) in fields.iter().zip(expected).enumerate() {
        let found = field.as_deref().map(String::from_utf8_lossy);
        if !(found.as_ref()).is_some_and(|f| f.eq_ignore_ascii_case(name)) {
            return Err(bad_format(format!(
                "column name mismatch in header line field {}: got \"{}\", expected \"{name}\"",
                idx + 1,
                found.unwrap_or_default()
            )));
        }
    }
    Ok(())
}

type Field = Option<Vec<u8>>;

/// A row of input, with `None` for NULL.
struct Fields {
    values: Vec<Field>,
    /// Number of the line that it starts on, or of the row in the binary format.
    line: u64,
    /// Length of the input that it was read from.
    len: usize,
}

/// Splits data that arrives in pieces of any size into rows.
struct Input<'a> {
    options: &'a CopyOptions,
    buf: Vec<u8>,
    /// Start of the next row in `buf`.
    start: usize,
    /// How far `buf` has been searched for the end of the row.
    pos: usize,
    in_quotes: bool,
    /// Whether an escape character within quotes covers the next character.
    escaped: bool,
    /// How lines end, once that is known.
    line_end: Option<&'static [u8]>,
    line: u64,
    /// Line breaks within the row at `start`.
    breaks: u64,
    /// Whether the header of the binary format has been read.
    started: bool,
    /// Whether the data has ended before the client's last message.
    ended: bool,
}

impl<'a> Input<'a> {
    fn new(options: &'a CopyOptions) -> Self {
        Self {
            options,
            buf: Vec::new(),
            start: 0,
            pos: 0,
            in_quotes: false,
            escaped: false,
            line_end: None,
            line: 1,
            breaks: 0,
            started: false,
            ended: false,
        }
    }

    fn add(&mut self, data: &[u8]) -> Result<()> {
        if self.ended {
            if self.options.format == CopyFormat::Binary && !data.is_empty() {
                return Err(bad_format("received copy data after EOF marker"));
            }
            return Ok(());
        }
        self.buf.drain(..self.start);
        self.pos -= self.start;
        self.start = 0;
        if self.buf.len() > MAX_ROW_LEN {
            return Err(too_large(format!(
                "a row of COPY data exceeds the limit of {MAX_ROW_LEN} bytes (line {})",
                self.line
            )));
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// Returns the next row, or `None` if the data ends before its end. `done` tells that there
    /// is no more.
    fn next_row(&mut self, done: bool) -> Result<Option<Fields>> {
        if self.ended {
            return Ok(None);
        }
        if self.options.format == CopyFormat::Binary {
            return self.next_tuple(done);
        }
        let Some(range) = self.next_line(done)? else {
            return Ok(None);
        };
        let raw = self.buf.get(range).unwrap_or_default();
        if raw == END_MARKER {
            self.ended = true;
            self.buf = Vec::new();
            return Ok(None);
        }
        let values = if self.options.format == CopyFormat::Csv {
            split_csv(raw, self.options)
        } else {
            split_text(raw, self.options)
        };
        let fields = Fields {
            values: values
                .map_err(|msg| bad_format(format!("{msg} (COPY data, line {})", self.line)))?,
            line: self.line,
            len: raw.len(),
        };
        self.line += 1 + self.breaks;
        self.breaks = 0;
        Ok(Some(fields))
    }

    /// Finds the next line in `buf`, without its end.
    fn next_line(&mut self, done: bool) -> Result<Option<Range<usize>>> {
        let CopyOptions { quote, escape, .. } = *self.options;
        let is_csv = self.options.format == CopyFormat::Csv;
        let broken = |line: u64, msg: &str| Err(bad_format(format!("{msg} (line {line})")));
        loop {
            let Some(&c) = self.buf.get(self.pos) else {
                if !done || self.start == self.buf.len() {
                    return Ok(None);
                }
                if self.in_quotes {
                    return broken(self.line, "unterminated CSV quoted field");
                }
                let line = self.start..self.pos;
                self.start = self.pos;
                return Ok(Some(line));
            };
            let next = self.buf.get(self.pos + 1).copied();
            if next.is_none() && !done && matches!(c, b'\r' | b'\\') {
                return Ok(None);
            }

            if is_csv {
                if self.in_quotes && c == escape && escape != quote {
                    self.escaped = !self.escaped;
                } else {
                    if c == quote && !self.escaped {
                        self.in_quotes = !self.in_quotes;
                    }
                    self.escaped = false;
                }
                if self.in_quotes {
                    self.breaks += u64::from(c == b'\n');
                    self.pos += 1;
                    continue;
                }
            } else if c == b'\\' {
                // Whatever comes next belongs to the field, even the end of a line.
                self.breaks += u64::from(next == Some(b'\n'));
                self.pos += 1 + usize::from(next.is_some());
                continue;
            }

            let end: &[u8] = match (c, next) {
                (b'\r', Some(b'\n')) => b"\r\n",
                (b'\r', _) => b"\r",
                (b'\n', _) => b"\n",
                _ => {
                    self.pos += 1;
                    continue;
                }
            };
            if *self.line_end.get_or_insert(end) != end {
                let found = if c == b'\r' {
                    "carriage return"
                } else {
                    "newline"
                };
                return broken(
                    self.line,
                    &format!("{found} found in data, but earlier lines end differently"),
                );
            }
            let line = self.start..self.pos;
            self.pos += end.len();
            self.start = self.pos;
            return Ok(Some(line));
        }
    }

    /// Reads a row of the binary format.
    fn next_tuple(&mut self, done: bool) -> Result<Option<Fields>> {
        let truncated = || Err(bad_format("unexpected EOF in COPY data"));
        if !self.started {
            let Some(len) = binary_header_len(&self.buf)? else {
                return if done { truncated() } else { Ok(None) };
            };
            self.started = true;
            self.start = len;
        }
        self.pos = self.start;
        let rest = self.buf.get(self.start..).unwrap_or_default();
        let (values, len) = match read_tuple(rest)? {
            Tuple::Row(values, len) => (values, len),
            // Leaving out the trailer is allowed.
            Tuple::Incomplete if done && !rest.is_empty() => return truncated(),
            Tuple::Incomplete => return Ok(None),
            Tuple::Trailer if rest.len() == 2 => {
                self.ended = true;
                return Ok(None);
            }
            Tuple::Trailer => return Err(bad_format("received copy data after EOF marker")),
        };
        self.start += len;
        self.pos = self.start;
        let line = self.line;
        self.line += 1;
        Ok(Some(Fields { values, line, len }))
    }
}

/// Splits a line of the text format at the delimiters and resolves its escapes.
fn split_text(line: &[u8], options: &CopyOptions) -> std::result::Result<Vec<Field>, &'static str> {
    let mut fields = Vec::new();
    let mut field = Vec::new();
    let mut start = 0;
    let mut pos = 0;
    loop {
        let c = line.get(pos).copied();
        if c.is_none() || c == Some(options.delimiter) {
            // NULL is told from other values before escapes are resolved.
            let is_null = line.get(start..pos) == Some(options.null.as_bytes());
            let value = std::mem::take(&mut field);
            fields.push((!is_null).then_some(value));
            pos += 1;
            start = pos;
            if c.is_none() {
                return Ok(fields);
            }
            continue;
        }
        pos += 1;
        if c != Some(b'\\') {
            field.extend(c);
            continue;
        }
        let Some(&escaped) = line.get(pos) else {
            continue;
        };
        pos += 1;
        let next_is_hex = line.get(pos).is_some_and(u8::is_ascii_hexdigit);
        // Reads up to `max` digits that follow.
        let mut digits = |mut value: u32, radix: u32, max: usize| {
            for _ in 0..max {
                let digit = line.get(pos).and_then(|&d| char::from(d).to_digit(radix));
                let Some(digit) = digit else { break };
                value = value * radix + digit;
                pos += 1;
            }
            (value & 0xff) as u8
        };
        field.push(match escaped {
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 11,
            b'0'..=b'7' => digits(u32::from(escaped - b'0'), 8, 2),
            b'x' if next_is_hex => digits(0, 16, 2),
            b'.' => return Err("end-of-copy marker is not alone on its line"),
            other => other,
        });
    }
}

/// Splits a line of the CSV format at the delimiters and removes the quotes.
fn split_csv(line: &[u8], options: &CopyOptions) -> std::result::Result<Vec<Field>, &'static str> {
    let mut fields = Vec::new();
    let mut field = Vec::new();
    let mut start = 0;
    let mut pos = 0;
    let mut had_quotes = false;
    loop {
        let c = line.get(pos).copied();
        if c.is_none() || c == Some(options.delimiter) {
            let is_null = !had_quotes && line.get(start..pos) == Some(options.null.as_bytes());
            let value = std::mem::take(&mut field);
            fields.push((!is_null).then_some(value));
            pos += 1;
            start = pos;
            had_quotes = false;
            if c.is_none() {
                return Ok(fields);
            }
            continue;
        }
        pos += 1;
        if c != Some(options.quote) {
            field.extend(c);
            continue;
        }
        had_quotes = true;
        loop {
            let &c = line.get(pos).ok_or("unterminated CSV quoted field")?;
            pos += 1;
            let next = line.get(pos).copied();
            if c == options.escape && (next == Some(options.escape) || next == Some(options.quote))
            {
                field.extend(next);
                pos += 1;
            } else if c == options.quote {
                break;
            } else {
                field.push(c);
            }
        }
    }
}

enum Tuple {
    /// The fields of a row, and the length of its data.
    Row(Vec<Field>, usize),
    /// The end of the data.
    Trailer,
    /// The rest is still to come.
    Incomplete,
}

fn read_i32(data: &[u8], pos: usize) -> Option<i32> {
    let bytes = data.get(pos..pos.checked_add(4)?)?;
    Some(i32::from_be_bytes(bytes.try_into().ok()?))
}

/// Returns the length of the header at the start of `data`, or `None` if it is incomplete.
fn binary_header_len(data: &[u8]) -> Result<Option<usize>> {
    let signature = data.get(..BINARY_SIGNATURE.len()).unwrap_or(data);
    if !BINARY_SIGNATURE.starts_with(signature) {
        return Err(bad_format("COPY file signature not recognized"));
    }
    let start = BINARY_SIGNATURE.len();
    let (Some(flags), Some(extension)) = (read_i32(data, start), read_i32(data, start + 4)) else {
        return Ok(None);
    };
    // The upper half are features that a reader must know.
    if flags & !0xffff != 0 {
        return Err(bad_format(
            "unrecognized critical flags in COPY file header",
        ));
    }
    let Ok(extension) = usize::try_from(extension) else {
        return Err(bad_format("invalid COPY file header (wrong length)"));
    };
    let len = start + 8 + extension;
    Ok((data.len() >= len).then_some(len))
}

fn read_tuple(data: &[u8]) -> Result<Tuple> {
    let Some((&count, _)) = data.split_first_chunk::<2>() else {
        return Ok(Tuple::Incomplete);
    };
    let count = i16::from_be_bytes(count);
    if count == -1 {
        return Ok(Tuple::Trailer);
    }
    let count = usize::try_from(count).map_err(|_| bad_format("invalid row field count"))?;
    let mut ranges = Vec::new();
    let mut pos = 2;
    for _ in 0..count {
        let Some(len) = read_i32(data, pos) else {
            return Ok(Tuple::Incomplete);
        };
        pos += 4;
        if len == -1 {
            ranges.push(None);
            continue;
        }
        let len = usize::try_from(len).map_err(|_| bad_format("invalid field size"))?;
        let Some(bytes) = data.get(pos..pos.saturating_add(len)) else {
            return Ok(Tuple::Incomplete);
        };
        ranges.push(Some(bytes));
        pos += len;
    }
    let values = ranges.into_iter().map(|f| f.map(<[u8]>::to_vec));
    Ok(Tuple::Row(values.collect(), pos))
}

fn copy_to(
    query: &Statement,
    options: &CopyOptions,
    tx: &mut Transaction,
    params: &[Value],
    io: &mut dyn CopyIo,
) -> Result<u64> {
    let mut out = Output {
        options,
        io,
        buf: Vec::new(),
        count: 0,
    };
    if let Statement::Select(select) = query {
        let plan = plan_physical(optimize(bind_select(select, tx, params)?));
        let mut op = build_operator(&plan, params);
        let columns = op.schema().columns.clone();
        out.start(&columns)?;
        while let Some(row) = op.next(tx)? {
            tx.check_cancelled()?;
            out.row(&row, &columns)?;
        }
    } else {
        if describe_statement(query, tx, params)?.is_none() {
            return Err(SqlError::Unsupported(
                "COPY query must have a RETURNING clause".into(),
            ));
        }
        let (QueryResult::Returning { columns, rows, .. } | QueryResult::Rows { columns, rows }) =
            execute_statement(query, tx, params)?
        else {
            return Err(SqlError::Internal("COPY query returned no rows".into()));
        };
        out.start(&columns)?;
        for row in rows {
            tx.check_cancelled()?;
            out.row(&row, &columns)?;
        }
    }
    out.finish()
}

/// Writes the rows of `COPY TO`.
struct Output<'a> {
    options: &'a CopyOptions,
    io: &'a mut dyn CopyIo,
    /// The next message.
    buf: Vec<u8>,
    count: u64,
}

impl Output<'_> {
    fn start(&mut self, columns: &[SchemaColumn]) -> Result<()> {
        let is_binary = self.options.format == CopyFormat::Binary;
        self.io.start_out(is_binary, columns.len())?;
        if is_binary {
            // Sent with the first row, as clients expect.
            self.buf.extend_from_slice(BINARY_SIGNATURE);
            self.buf.extend_from_slice(&[0; 8]);
        } else if self.options.header != CopyHeader::No {
            let names = columns.iter().map(|c| Some(c.name.clone()));
            self.line(names, columns.len() == 1)?;
        }
        Ok(())
    }

    fn row(&mut self, row: &[Value], columns: &[SchemaColumn]) -> Result<()> {
        self.count += 1;
        if self.options.format != CopyFormat::Binary {
            return self.line(row.iter().map(Value::to_pg_text), row.len() == 1);
        }
        (self.buf).extend_from_slice(&(row.len() as i16).to_be_bytes());
        for (value, column) in row.iter().zip(columns) {
            match encode_binary(value, column.data_type)? {
                Some(bytes) => {
                    (self.buf).extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    self.buf.extend_from_slice(&bytes);
                }
                None => self.buf.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        self.send()
    }

    /// Sends a line of the text or CSV format.
    fn line(
        &mut self,
        fields: impl Iterator<Item = Option<String>>,
        is_single: bool,
    ) -> Result<()> {
        for (idx, field) in fields.enumerate() {
            if idx > 0 {
                self.buf.push(self.options.delimiter);
            }
            match field {
                None => self.buf.extend_from_slice(self.options.null.as_bytes()),
                Some(text) if self.options.format == CopyFormat::Csv => {
                    push_csv(&mut self.buf, text.as_bytes(), self.options, is_single);
                }
                Some(text) => push_text(&mut self.buf, text.as_bytes(), self.options.delimiter),
            }
        }
        self.buf.push(b'\n');
        self.send()
    }

    fn send(&mut self) -> Result<()> {
        self.io.send(&self.buf)?;
        self.buf.clear();
        Ok(())
    }

    fn finish(mut self) -> Result<u64> {
        if self.options.format == CopyFormat::Binary {
            self.buf.extend_from_slice(&(-1i16).to_be_bytes());
            self.send()?;
        }
        self.io.end_out()?;
        Ok(self.count)
    }
}

fn push_text(buf: &mut Vec<u8>, text: &[u8], delimiter: u8) {
    for &b in text {
        let escape = match b {
            8 => b'b',
            12 => b'f',
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            11 => b'v',
            b'\\' => b'\\',
            _ if b == delimiter => b,
            _ => {
                buf.push(b);
                continue;
            }
        };
        buf.extend_from_slice(&[b'\\', escape]);
    }
}

fn push_csv(buf: &mut Vec<u8>, text: &[u8], options: &CopyOptions, is_single: bool) {
    let CopyOptions {
        delimiter,
        quote,
        escape,
        ..
    } = *options;
    let needs_quotes = text == options.null.as_bytes()
        || (is_single && text == END_MARKER)
        || (text.iter()).any(|b| [delimiter, quote, b'\n', b'\r'].contains(b));
    if !needs_quotes {
        buf.extend_from_slice(text);
        return;
    }
    buf.push(quote);
    for &b in text {
        if b == quote || b == escape {
            buf.push(escape);
        }
        buf.push(b);
    }
    buf.push(quote);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::mvcc::IsolationLevel;
    use crate::sql::parse_sql;

    fn options(sql: &str) -> CopyOptions {
        match parse_sql(sql).unwrap().remove(0) {
            Statement::Copy(CopyStmt::From { options, .. } | CopyStmt::To { options, .. }) => {
                options
            }
            other => unreachable!("{other:?}"),
        }
    }

    /// Reads `data` in the given pieces, with fields joined by `|` and NULL as `-`.
    fn read(options: &CopyOptions, pieces: &[&[u8]]) -> std::result::Result<Vec<String>, String> {
        let mut input = Input::new(options);
        let mut rows = Vec::new();
        for (idx, piece) in pieces.iter().chain([&&b""[..]]).enumerate() {
            input.add(piece).map_err(|e| e.to_string())?;
            let done = idx == pieces.len();
            while let Some(row) = input.next_row(done).map_err(|e| e.to_string())? {
                let show = |f: &Field| {
                    f.as_ref()
                        .map_or("-".into(), |f| f.escape_ascii().to_string())
                };
                let fields: Vec<String> = row.values.iter().map(show).collect();
                rows.push(format!("{}:{}", row.line, fields.join("|")));
            }
        }
        Ok(rows)
    }

    #[test]
    fn data_can_be_cut_anywhere() {
        let mut binary = BINARY_SIGNATURE.to_vec();
        binary.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 2, 9, 9]);
        binary.extend_from_slice(b"\0\x02\0\0\0\x01x\xff\xff\xff\xff");
        binary.extend_from_slice(b"\0\x02\0\0\0\0\0\0\0\x02yz\xff\xff");
        for (sql, data, expected) in [
            (
                "COPY t FROM STDIN",
                &b"1\t\\N\r\n\\\\N\ta\\\nb\\tc\\x41\\102\r\n\t\r\nend\\\tx\r\n\\.\r\nignored\t\\."
                    [..],
                &["1:1|-", "2:\\\\N|a\\nb\\tcAB", "4:|", "5:end\\tx"][..],
            ),
            (
                "COPY t FROM STDIN (FORMAT csv, ESCAPE '\\', NULL 'nil')",
                b"nil,\"nil\"\n\"a\nb\\\"\",\"\\\\\"\nx\"y,z\"w,",
                &["1:-|nil", "2:a\\nb\\\"|\\\\", "4:xy,zw|"],
            ),
            (
                "COPY t FROM STDIN CSV",
                b"\"a\"\"b\",\r,\"\"\r\"\r\n\",x",
                &["1:a\\\"b|-", "2:-|", "3:\\r\\n|x"],
            ),
            ("COPY t FROM STDIN BINARY", &binary, &["1:x|-", "2:|yz"]),
        ] {
            let options = options(sql);
            let whole = read(&options, &[data]).unwrap();
            assert_eq!(whole, expected, "{sql}");
            for cut in 0..data.len() {
                let (a, b) = data.split_at(cut);
                assert_eq!(read(&options, &[a, b]).unwrap(), whole, "{sql} at {cut}");
            }
            let bytes: Vec<&[u8]> = data.chunks(1).collect();
            assert_eq!(read(&options, &bytes).unwrap(), whole, "{sql}");
        }
    }

    #[test]
    fn malformed_data_is_refused() {
        for (sql, data) in [
            ("COPY t FROM STDIN", &b"a\nb\r\n"[..]),
            ("COPY t FROM STDIN", b"a\r\nb\n"),
            ("COPY t FROM STDIN", b"a\rb\n"),
            ("COPY t FROM STDIN", b"a\\.\n"),
            ("COPY t FROM STDIN CSV", b"\"a\n"),
            ("COPY t FROM STDIN BINARY", b"PGCOPX"),
            (
                "COPY t FROM STDIN BINARY",
                b"PGCOPY\n\xff\r\n\0\0\x01\0\0\0\0\0\0",
            ),
            ("COPY t FROM STDIN BINARY", b""),
            (
                "COPY t FROM STDIN BINARY",
                b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0\0",
            ),
            (
                "COPY t FROM STDIN BINARY",
                b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0\xff\xfe",
            ),
            (
                "COPY t FROM STDIN BINARY",
                b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0\xff\xff1",
            ),
        ] {
            assert!(read(&options(sql), &[data]).is_err(), "{sql} {data:?}");
        }
    }

    struct Endless;

    impl CopyIo for Endless {
        fn start_in(&mut self, _: bool, _: usize) -> Result<()> {
            Ok(())
        }
        fn receive(&mut self, _: &dyn Fn() -> Result<()>) -> Result<Option<Vec<u8>>> {
            Ok(Some(b"some text\n".repeat(100)))
        }
        fn start_out(&mut self, _: bool, _: usize) -> Result<()> {
            NoCopy::refuse()
        }
        fn send(&mut self, _: &[u8]) -> Result<()> {
            NoCopy::refuse()
        }
        fn end_out(&mut self) -> Result<()> {
            NoCopy::refuse()
        }
    }

    #[test]
    fn the_memory_for_new_rows_is_limited() {
        let dir = std::env::temp_dir().join(format!("sable_sql_copy_limit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::open(&dir, sable_kv::EngineOptions::default()).unwrap();
        db.execute("CREATE TABLE t (a TEXT)").unwrap();
        let mut tx = db.begin(IsolationLevel::SnapshotIsolation).unwrap();
        let options = options("COPY t FROM STDIN");
        let error = copy_from("t", None, &options, &mut tx, &mut Endless, 1024 * 1024).unwrap_err();
        assert_eq!(error.sqlstate(), "54000", "{error}");
        drop(tx);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
