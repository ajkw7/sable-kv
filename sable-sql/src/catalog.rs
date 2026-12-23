use crate::datetime::CurrentTime;
use crate::encoding::{
    catalog_meta_key, catalog_table_key, catalog_table_prefix, decode_row, encode_row,
    increment_prefix, table_seq_key,
};
use crate::error::{Result, SqlError};
use crate::mvcc::Transaction;
use crate::pg_catalog;
use crate::sequence::{Sequence, SequenceKind, SequenceOptions, SequenceType};
use crate::types::{ColumnDef, DataType, Schema, SchemaColumn, Value};

/// Metadata describing a secondary (or backing unique) index on a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSchema {
    pub id: u32,
    pub name: String,
    /// Column indices into [`TableSchema::columns`].
    pub columns: Vec<usize>,
    pub unique: bool,
    /// Whether it belongs to a `UNIQUE` constraint, which then has the same name.
    pub constraint: bool,
}

/// What stands for the primary key where the id of an index is expected.
pub const PRIMARY_KEY: u32 = 0;

/// What a foreign key does when the key that it refers to is removed or changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RefAction {
    /// Fails if there is still a reference in the end.
    #[default]
    NoAction,
    /// Fails if there is a reference.
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl RefAction {
    const ALL: [Self; 5] = [
        Self::NoAction,
        Self::Restrict,
        Self::Cascade,
        Self::SetNull,
        Self::SetDefault,
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::NoAction => "NO ACTION",
            Self::Restrict => "RESTRICT",
            Self::Cascade => "CASCADE",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
        }
    }

    /// The letter in `pg_constraint`, which the catalog also stores.
    pub(crate) const fn letter(self) -> char {
        match self {
            Self::NoAction => 'a',
            Self::Restrict => 'r',
            Self::Cascade => 'c',
            Self::SetNull => 'n',
            Self::SetDefault => 'd',
        }
    }

    fn from_letter(letter: u8) -> Result<Self> {
        (Self::ALL.into_iter())
            .find(|action| action.letter() == char::from(letter))
            .ok_or_else(|| SqlError::Internal("unknown foreign key action in catalog".into()))
    }
}

/// A foreign key of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    /// Unique among indexes and foreign keys.
    pub id: u32,
    pub name: String,
    /// Column indices into [`TableSchema::columns`], in the order of the key they refer to.
    pub columns: Vec<usize>,
    /// The id of the table that it refers to.
    pub parent: u32,
    /// The unique index of that table that it refers to, or [`PRIMARY_KEY`].
    pub parent_key: u32,
    pub on_delete: RefAction,
    pub on_update: RefAction,
    pub deferrable: bool,
    /// Whether it is checked at the end of the transaction unless told otherwise.
    pub deferred: bool,
}

/// Persistent schema metadata for a SQL table.
#[derive(Debug, Clone, PartialEq)]
pub struct TableSchema {
    pub id: u32,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    /// Column indices forming the primary key (references hidden `_rowid` col when `has_hidden_rowid` is true).
    pub primary_key: Vec<usize>,
    pub has_hidden_rowid: bool,
    pub indexes: Vec<IndexSchema>,
    pub foreign_keys: Vec<ForeignKey>,
    /// The ids of the tables with foreign keys that refer to this one.
    pub referenced_by: Vec<u32>,
    /// Whether keys of its rows or indexes may contain arrays with more than one dimension, which
    /// earlier versions would misread.
    pub nested_keys: bool,
}

impl TableSchema {
    /// Looks up a column index by case-insensitive name.
    #[must_use]
    pub fn column_index(&self, name: &str) -> Option<usize> {
        let target = name.to_ascii_lowercase();
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(&target))
    }

    /// Returns the user-visible column indices (excluding hidden `_rowid`).
    #[must_use]
    pub fn visible_column_count(&self) -> usize {
        if self.has_hidden_rowid {
            self.columns.len().saturating_sub(1)
        } else {
            self.columns.len()
        }
    }

    /// Returns a [`Schema`] for user-visible columns using optional table alias.
    #[must_use]
    pub fn to_schema(&self, alias: Option<&str>) -> Schema {
        let tbl = alias.unwrap_or(&self.name).to_string();
        let count = self.visible_column_count();
        let columns = self
            .columns
            .iter()
            .take(count)
            .map(|c| SchemaColumn {
                table: Some(tbl.clone()),
                name: c.name.clone(),
                data_type: c.data_type,
                nullable: c.nullable,
            })
            .collect();
        Schema::new(columns)
    }

    /// Extracts primary key values from a full stored row.
    pub fn pk_values_from_row(&self, row: &[Value]) -> Result<Vec<Value>> {
        let mut pk = Vec::with_capacity(self.primary_key.len());
        for &idx in &self.primary_key {
            let v = row.get(idx).cloned().ok_or_else(|| {
                SqlError::Internal(format!("row missing primary key column index {idx}"))
            })?;
            pk.push(v);
        }
        Ok(pk)
    }

    /// Extracts indexed column values from a full stored row.
    pub fn index_values_from_row(&self, index: &IndexSchema, row: &[Value]) -> Result<Vec<Value>> {
        let mut vals = Vec::with_capacity(index.columns.len());
        for &idx in &index.columns {
            let v = row.get(idx).cloned().ok_or_else(|| {
                SqlError::Internal(format!("row missing indexed column index {idx}"))
            })?;
            vals.push(v);
        }
        Ok(vals)
    }
}

/// Whether one of the values of a key is an array with more than one dimension.
pub(crate) fn is_nested_key(values: &[Value]) -> bool {
    (values.iter()).any(|v| matches!(v, Value::Array(array) if array.is_nested()))
}

/// Global catalog sequence counters.
#[derive(Debug, Clone, Copy)]
struct CatalogMeta {
    next_table_id: u32,
    next_index_id: u32,
}

impl Default for CatalogMeta {
    fn default() -> Self {
        Self {
            next_table_id: 1,
            next_index_id: 1,
        }
    }
}

/// Transactional schema catalog backed by `sable-kv` via [`Transaction`].
pub struct Catalog;

impl Catalog {
    fn load_meta(tx: &mut Transaction) -> Result<CatalogMeta> {
        let key = catalog_meta_key();
        match tx.get(&key)? {
            Some(bytes) if bytes.len() >= 8 => {
                let (t, rest) = bytes
                    .split_at_checked(4)
                    .ok_or_else(|| SqlError::Internal("corrupt catalog meta".into()))?;
                let (i, _) = rest
                    .split_at_checked(4)
                    .ok_or_else(|| SqlError::Internal("corrupt catalog meta".into()))?;
                let t_arr: [u8; 4] = t
                    .try_into()
                    .map_err(|_| SqlError::Internal("corrupt catalog meta".into()))?;
                let i_arr: [u8; 4] = i
                    .try_into()
                    .map_err(|_| SqlError::Internal("corrupt catalog meta".into()))?;
                Ok(CatalogMeta {
                    next_table_id: u32::from_le_bytes(t_arr),
                    next_index_id: u32::from_le_bytes(i_arr),
                })
            }
            _ => Ok(CatalogMeta::default()),
        }
    }

    fn save_meta(tx: &mut Transaction, meta: CatalogMeta) {
        let mut buf = Vec::with_capacity(8);
        buf.extend_from_slice(&meta.next_table_id.to_le_bytes());
        buf.extend_from_slice(&meta.next_index_id.to_le_bytes());
        tx.put(catalog_meta_key(), buf);
    }

    /// Loads a table schema by case-insensitive name. Fails if a sequence has this name.
    pub fn get_table(tx: &mut Transaction, name: &str) -> Result<Option<TableSchema>> {
        let key = catalog_table_key(&name.to_ascii_lowercase());
        match tx.get(&key)? {
            Some(bytes) if is_sequence(&bytes) => Err(wrong_kind(name, "table")),
            Some(bytes) => Ok(Some(decode_table_schema(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Loads a sequence that is not part of a column.
    pub(crate) fn get_sequence(tx: &mut Transaction, name: &str) -> Result<Option<Sequence>> {
        let key = catalog_table_key(&name.to_ascii_lowercase());
        match tx.get(&key)? {
            Some(bytes) if is_sequence(&bytes) => Ok(Some(decode_sequence(&bytes)?)),
            _ => Ok(None),
        }
    }

    /// Lists all tables in the catalog sorted by table name.
    pub fn list_tables(tx: &mut Transaction) -> Result<Vec<TableSchema>> {
        Ok(Self::list_relations(tx)?.0)
    }

    /// Lists all tables, and the sequences that are not part of their columns, by name.
    pub(crate) fn list_relations(
        tx: &mut Transaction,
    ) -> Result<(Vec<TableSchema>, Vec<Sequence>)> {
        let prefix = catalog_table_prefix();
        let end = increment_prefix(&prefix);
        let pairs = tx.scan(Some(&prefix), end.as_deref())?;
        let (mut tables, mut sequences) = (Vec::with_capacity(pairs.len()), Vec::new());
        for (_, val) in pairs {
            if is_sequence(&val) {
                sequences.push(decode_sequence(&val)?);
            } else {
                tables.push(decode_table_schema(&val)?);
            }
        }
        Ok((tables, sequences))
    }

    /// Whether a table, index or sequence has this name.
    pub(crate) fn has_relation(tx: &mut Transaction, name: &str) -> Result<bool> {
        let key = catalog_table_key(&name.to_ascii_lowercase());
        if tx.get(&key)?.is_some() {
            return Ok(true);
        }
        let tables = Self::list_tables(tx)?;
        Ok(tables.iter().any(|t| pg_catalog::has_part(t, name)))
    }

    /// Returns the name of a new relation in lower case, unless it is taken.
    pub(crate) fn new_name(tx: &mut Transaction, name: &str) -> Result<String> {
        let name = name.to_ascii_lowercase();
        if Self::has_relation(tx, &name)? {
            return Err(SqlError::DuplicateTable(name));
        }
        // Conflicts with other transactions that take a name, which may be in another record.
        let meta = Self::load_meta(tx)?;
        Self::save_meta(tx, meta);
        Ok(name)
    }

    /// Finds an index by case-insensitive name across all tables.
    pub fn find_index(
        tx: &mut Transaction,
        index_name: &str,
    ) -> Result<Option<(TableSchema, IndexSchema)>> {
        for table in Self::list_tables(tx)? {
            if let Some(idx) = table
                .indexes
                .iter()
                .find(|i| i.name.eq_ignore_ascii_case(index_name))
                .cloned()
            {
                return Ok(Some((table, idx)));
            }
        }
        Ok(None)
    }

    /// Creates a new table in the catalog, adding a hidden `_rowid` column if no
    /// primary key was specified, and creating backing unique indexes for `UNIQUE` columns.
    pub fn create_table(
        tx: &mut Transaction,
        name: String,
        mut columns: Vec<ColumnDef>,
        mut primary_key: Vec<usize>,
        unique_constraints: Vec<(Option<String>, Vec<usize>)>,
    ) -> Result<TableSchema> {
        let lower_name = Self::new_name(tx, &name)?;
        pg_catalog::check_new_table(&lower_name)?;

        for (i, col) in columns.iter().enumerate() {
            let mut others = columns.iter().skip(i + 1);
            if others.any(|c| c.name.eq_ignore_ascii_case(&col.name)) {
                return Err(SqlError::DuplicateColumn(format!(
                    "column \"{}\" specified more than once",
                    col.name
                )));
            }
        }
        reject_repeats(&columns, &primary_key, "primary key")?;
        for (_, unique) in &unique_constraints {
            reject_repeats(&columns, unique, "unique")?;
        }

        let mut meta = Self::load_meta(tx)?;
        let table_id = meta.next_table_id;
        meta.next_table_id += 1;

        let has_hidden_rowid = primary_key.is_empty();
        if has_hidden_rowid {
            let rowid_idx = columns.len();
            columns.push(ColumnDef {
                name: "_rowid".into(),
                data_type: DataType::Int64,
                nullable: false,
                unique: false,
                default: None,
                default_now: None,
                sequence: None,
                default_sequence: None,
            });
            primary_key.push(rowid_idx);
        } else {
            // Primary key columns are implicitly NOT NULL.
            for &pk_idx in &primary_key {
                if let Some(col) = columns.get_mut(pk_idx) {
                    col.nullable = false;
                }
            }
        }

        let mut indexes = Vec::new();
        for (i, col) in columns.iter().enumerate() {
            if col.unique && primary_key != [i] {
                let idx_id = meta.next_index_id;
                meta.next_index_id += 1;
                indexes.push(IndexSchema {
                    id: idx_id,
                    name: Self::unique_index_name(tx, &lower_name, &col.name, idx_id)?,
                    columns: vec![i],
                    unique: true,
                    constraint: true,
                });
            }
        }
        for (name, ucols) in unique_constraints {
            if ucols != primary_key && !ucols.is_empty() {
                let idx_id = meta.next_index_id;
                meta.next_index_id += 1;
                indexes.push(IndexSchema {
                    id: idx_id,
                    name: match name {
                        Some(name) => {
                            let name = Self::new_name(tx, &name)?;
                            if indexes.iter().any(|i: &IndexSchema| i.name == name) {
                                return Err(SqlError::DuplicateIndex(name));
                            }
                            name
                        }
                        None => format!("__uniq_{lower_name}_{idx_id}"),
                    },
                    columns: ucols,
                    unique: true,
                    constraint: true,
                });
            }
        }

        Self::save_meta(tx, meta);

        let schema = TableSchema {
            id: table_id,
            name: lower_name,
            columns,
            primary_key,
            has_hidden_rowid,
            indexes,
            foreign_keys: Vec::new(),
            referenced_by: Vec::new(),
            nested_keys: false,
        };
        Self::save_table(tx, &schema);
        Ok(schema)
    }

    /// Returns a name for the index behind a `UNIQUE` column. The usual one may be taken after
    /// `ALTER TABLE ... RENAME`.
    pub(crate) fn unique_index_name(
        tx: &mut Transaction,
        table: &str,
        column: &str,
        index_id: u32,
    ) -> Result<String> {
        let name = format!("__uniq_{table}_{}", column.to_ascii_lowercase());
        if Self::has_relation(tx, &name)? {
            return Ok(format!("{name}_{index_id}"));
        }
        Ok(name)
    }

    /// Makes the sequence of a column, with the name that PostgreSQL gives it if that is free.
    pub(crate) fn new_sequence(
        tx: &mut Transaction,
        table: &str,
        column: &str,
        kind: SequenceKind,
        options: SequenceOptions,
    ) -> Result<Sequence> {
        let id = Self::alloc_index_id(tx)?;
        let mut name = format!("{table}_{}_seq", column.to_ascii_lowercase());
        if Self::has_relation(tx, &name)? {
            name = format!("{name}_{id}");
        }
        Ok(Sequence::new(id, name, kind, options))
    }

    /// Finds a sequence of either kind by its case-insensitive name.
    pub(crate) fn find_sequence(tx: &mut Transaction, name: &str) -> Result<Option<Sequence>> {
        if let Some(sequence) = Self::get_sequence(tx, name)? {
            return Ok(Some(sequence));
        }
        Ok(Self::find_column_sequence(tx, name)?
            .and_then(|(table, idx)| table.columns.into_iter().nth(idx)?.sequence))
    }

    /// Finds the column that a sequence is part of.
    pub(crate) fn find_column_sequence(
        tx: &mut Transaction,
        name: &str,
    ) -> Result<Option<(TableSchema, usize)>> {
        let is_named = |c: &ColumnDef| {
            (c.sequence.as_ref()).is_some_and(|s| s.name.eq_ignore_ascii_case(name))
        };
        let mut tables = Self::list_tables(tx)?.into_iter();
        Ok(tables.find_map(|t| t.columns.iter().position(is_named).map(|idx| (t, idx))))
    }

    /// Persists a sequence that is not part of a column.
    pub(crate) fn save_sequence(tx: &mut Transaction, sequence: &Sequence) {
        tx.put(catalog_table_key(&sequence.name), encode_sequence(sequence));
    }

    /// Removes a sequence that is not part of a column.
    pub(crate) fn drop_sequence(tx: &mut Transaction, sequence: &Sequence) {
        Self::remove_sequence_record(tx, sequence);
        tx.delete(sequence.key());
    }

    /// Frees the name of a sequence, which keeps its counter.
    pub(crate) fn remove_sequence_record(tx: &mut Transaction, sequence: &Sequence) {
        tx.delete(catalog_table_key(&sequence.name));
    }

    /// Moves a table to a new name.
    pub(crate) fn rename_table(
        tx: &mut Transaction,
        table: &mut TableSchema,
        name: &str,
    ) -> Result<()> {
        let lower = Self::new_name(tx, name)?;
        pg_catalog::check_new_table(&lower)?;
        tx.delete(catalog_table_key(&table.name.to_ascii_lowercase()));
        table.name = lower;
        Self::save_table(tx, table);
        Ok(())
    }

    /// Persists an updated [`TableSchema`].
    pub fn save_table(tx: &mut Transaction, table: &TableSchema) {
        let key = catalog_table_key(&table.name.to_ascii_lowercase());
        tx.put(key, encode_table_schema(table));
    }

    /// Sets [`TableSchema::nested_keys`] of a stored table. Other transactions that change its
    /// rows at the same time fail with a conflict, but only this once.
    pub(crate) fn mark_nested_keys(tx: &mut Transaction, name: &str) -> Result<()> {
        if let Some(mut table) = Self::get_table(tx, name)?
            && !table.nested_keys
        {
            table.nested_keys = true;
            Self::save_table(tx, &table);
        }
        Ok(())
    }

    /// Removes a table from the catalog and returns its schema.
    pub fn drop_table(tx: &mut Transaction, name: &str) -> Result<TableSchema> {
        let lower = name.to_ascii_lowercase();
        let schema =
            Self::get_table(tx, &lower)?.ok_or_else(|| pg_catalog::undefined_table(&lower))?;
        tx.delete(catalog_table_key(&lower));
        tx.delete(table_seq_key(schema.id));
        for sequence in schema.columns.iter().filter_map(|c| c.sequence.as_ref()) {
            tx.delete(sequence.key());
        }
        Ok(schema)
    }

    /// Allocates an ID that no index, foreign key or sequence has.
    pub fn alloc_index_id(tx: &mut Transaction) -> Result<u32> {
        let mut meta = Self::load_meta(tx)?;
        let id = meta.next_index_id;
        meta.next_index_id += 1;
        Self::save_meta(tx, meta);
        Ok(id)
    }

    /// Allocates the next monotonic hidden rowid for `table_id`.
    pub fn next_rowid(tx: &mut Transaction, table_id: u32) -> Result<i64> {
        let key = table_seq_key(table_id);
        let next = match tx.get(&key)? {
            Some(bytes) if bytes.len() >= 8 => {
                let arr: [u8; 8] = bytes
                    .get(..8)
                    .and_then(|s| s.try_into().ok())
                    .ok_or_else(|| SqlError::Internal("corrupt table rowid sequence".into()))?;
                i64::from_le_bytes(arr) + 1
            }
            _ => 1,
        };
        tx.put(key, next.to_le_bytes().to_vec());
        Ok(next)
    }
}

/// Error for a statement that names a relation of another kind.
pub(crate) fn wrong_kind(name: &str, expected: &str) -> SqlError {
    let article = if expected == "index" { "an" } else { "a" };
    SqlError::Other {
        sqlstate: "42809",
        msg: format!("\"{name}\" is not {article} {expected}"),
    }
}

/// Fails if a constraint names one of `columns` twice.
fn reject_repeats(columns: &[ColumnDef], key: &[usize], constraint: &str) -> Result<()> {
    for (i, idx) in key.iter().enumerate() {
        if key.iter().skip(i + 1).any(|other| other == idx) {
            let name = columns.get(*idx).map_or("", |c| c.name.as_str());
            return Err(SqlError::DuplicateColumn(format!(
                "column \"{name}\" appears twice in {constraint} constraint"
            )));
        }
    }
    Ok(())
}

fn read_i64(cur: &mut &[u8]) -> Result<i64> {
    let (number, rest) = cur
        .split_first_chunk::<8>()
        .ok_or_else(|| SqlError::Internal("unexpected EOF decoding catalog i64".into()))?;
    *cur = rest;
    Ok(i64::from_le_bytes(*number))
}

fn push_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn read_str(cur: &mut &[u8]) -> Result<String> {
    let len = read_u32(cur)? as usize;
    let (h, t) = cur
        .split_at_checked(len)
        .ok_or_else(|| SqlError::Internal("unexpected EOF decoding catalog string".into()))?;
    *cur = t;
    String::from_utf8(h.to_vec())
        .map_err(|e| SqlError::Internal(format!("invalid UTF-8 in catalog: {e}")))
}

fn read_u8(cur: &mut &[u8]) -> Result<u8> {
    let (h, t) = cur
        .split_at_checked(1)
        .ok_or_else(|| SqlError::Internal("unexpected EOF decoding catalog u8".into()))?;
    *cur = t;
    h.first()
        .copied()
        .ok_or_else(|| SqlError::Internal("unexpected EOF decoding catalog u8".into()))
}

fn read_u32(cur: &mut &[u8]) -> Result<u32> {
    let (h, t) = cur
        .split_at_checked(4)
        .ok_or_else(|| SqlError::Internal("unexpected EOF decoding catalog u32".into()))?;
    *cur = t;
    let arr: [u8; 4] = h
        .try_into()
        .map_err(|_| SqlError::Internal("corrupt catalog u32".into()))?;
    Ok(u32::from_le_bytes(arr))
}

/// Stands where a table has the length of its name. Sequences are stored among the tables, whose
/// names they share, and earlier versions fail to read a name of this length.
const SEQUENCE_MARK: [u8; 4] = u32::MAX.to_le_bytes();

fn is_sequence(bytes: &[u8]) -> bool {
    bytes.get(4..8) == Some(&SEQUENCE_MARK)
}

fn encode_sequence(sequence: &Sequence) -> Vec<u8> {
    let mut buf = sequence.id.to_le_bytes().to_vec();
    buf.extend_from_slice(&SEQUENCE_MARK);
    push_sequence(&mut buf, sequence);
    match &sequence.owner {
        Some((table, column)) => {
            buf.push(1);
            buf.extend_from_slice(&table.to_le_bytes());
            push_str(&mut buf, column);
        }
        None => buf.push(0),
    }
    buf
}

fn decode_sequence(bytes: &[u8]) -> Result<Sequence> {
    let mut cur = bytes.get(8..).unwrap_or_default();
    let mut sequence = read_sequence(&mut cur, SequenceKind::Standalone)?;
    if read_u8(&mut cur)? != 0 {
        sequence.owner = Some((read_u32(&mut cur)?, read_str(&mut cur)?));
    }
    Ok(sequence)
}

fn push_sequence(buf: &mut Vec<u8>, sequence: &Sequence) {
    let options = &sequence.options;
    buf.extend_from_slice(&sequence.id.to_le_bytes());
    push_str(buf, &sequence.name);
    buf.extend_from_slice(&[options.data_type.tag(), u8::from(options.cycle)]);
    for number in [
        sequence.created,
        sequence.restarted,
        sequence.first,
        options.start,
        options.increment,
        options.min,
        options.max,
        options.cache,
    ] {
        buf.extend_from_slice(&number.to_le_bytes());
    }
}

fn read_sequence(cur: &mut &[u8], kind: SequenceKind) -> Result<Sequence> {
    let id = read_u32(cur)?;
    let name = read_str(cur)?;
    let data_type = SequenceType::from_tag(read_u8(cur)?)?;
    let cycle = read_u8(cur)? != 0;
    Ok(Sequence {
        id,
        name,
        kind,
        created: read_i64(cur)?,
        restarted: read_i64(cur)?,
        first: read_i64(cur)?,
        options: SequenceOptions {
            data_type,
            cycle,
            start: read_i64(cur)?,
            increment: read_i64(cur)?,
            min: read_i64(cur)?,
            max: read_i64(cur)?,
            cache: read_i64(cur)?,
        },
        owner: None,
    })
}

/// Follows the tag of a default that earlier versions do not know. They fail at the tag, or read
/// these bytes as part of a length that is too large.
const NEW_DEFAULT: [u8; 3] = [0xff, 0xff, 0];

/// Added to the kind of a sequence whose definition is stored in full.
const FULL_DEFINITION: u8 = 4;

fn encode_table_schema(table: &TableSchema) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&table.id.to_le_bytes());
    push_str(&mut buf, &table.name);
    buf.push(u8::from(table.has_hidden_rowid));

    buf.extend_from_slice(&(table.columns.len() as u32).to_le_bytes());
    for col in &table.columns {
        push_str(&mut buf, &col.name);
        let is_marked = table.nested_keys && col.data_type.element().is_some();
        buf.push(col.data_type.tag() | if is_marked { NESTED_KEYS_TAG } else { 0 });
        buf.push(u8::from(col.nullable));
        buf.push(u8::from(col.unique));
        match (&col.sequence, col.default_now, &col.default) {
            (None, ..) if let Some(name) = &col.default_sequence => {
                buf.extend_from_slice(&[3, SequenceKind::Standalone.tag()]);
                buf.extend_from_slice(&NEW_DEFAULT);
                push_str(&mut buf, name);
            }
            (Some(sequence), ..) if !sequence.is_plain() => {
                buf.extend_from_slice(&[3, sequence.kind.tag() + FULL_DEFINITION]);
                buf.extend_from_slice(&NEW_DEFAULT);
                push_sequence(&mut buf, sequence);
            }
            (Some(sequence), ..) => {
                buf.extend_from_slice(&[3, sequence.kind.tag()]);
                buf.extend_from_slice(&sequence.id.to_le_bytes());
                buf.extend_from_slice(&sequence.created.to_le_bytes());
                push_str(&mut buf, &sequence.name);
            }
            (None, Some(function), _) => buf.extend_from_slice(&[2, function.tag()]),
            (None, None, Some(v)) => {
                buf.push(1);
                let enc = encode_row(std::slice::from_ref(v));
                buf.extend_from_slice(&(enc.len() as u32).to_le_bytes());
                buf.extend_from_slice(&enc);
            }
            (None, None, None) => buf.push(0),
        }
    }

    buf.extend_from_slice(&(table.primary_key.len() as u32).to_le_bytes());
    for &pk in &table.primary_key {
        buf.extend_from_slice(&(pk as u32).to_le_bytes());
    }

    buf.extend_from_slice(&(table.indexes.len() as u32).to_le_bytes());
    for idx in &table.indexes {
        buf.extend_from_slice(&idx.id.to_le_bytes());
        push_str(&mut buf, &idx.name);
        // Earlier versions take any number but 0 for unique, and go by the name for the rest.
        buf.push(match (idx.unique, idx.constraint) {
            (false, _) => 0,
            (true, true) if !idx.name.starts_with(CONSTRAINT_PREFIX) => 2,
            (true, _) => 1,
        });
        buf.extend_from_slice(&(idx.columns.len() as u32).to_le_bytes());
        for &c in &idx.columns {
            buf.extend_from_slice(&(c as u32).to_le_bytes());
        }
    }

    // Only there if need be, so that earlier versions can still read other tables.
    if table.foreign_keys.is_empty() && table.referenced_by.is_empty() {
        return buf;
    }
    buf.extend_from_slice(&(table.foreign_keys.len() as u32).to_le_bytes());
    for fk in &table.foreign_keys {
        buf.extend_from_slice(&fk.id.to_le_bytes());
        push_str(&mut buf, &fk.name);
        buf.extend_from_slice(&fk.parent.to_le_bytes());
        buf.extend_from_slice(&fk.parent_key.to_le_bytes());
        for action in [fk.on_delete, fk.on_update] {
            buf.push(action.letter() as u8);
        }
        buf.push(u8::from(fk.deferrable) | u8::from(fk.deferred) << 1);
        buf.extend_from_slice(&(fk.columns.len() as u32).to_le_bytes());
        for &c in &fk.columns {
            buf.extend_from_slice(&(c as u32).to_le_bytes());
        }
    }
    buf.extend_from_slice(&(table.referenced_by.len() as u32).to_le_bytes());
    for child in &table.referenced_by {
        buf.extend_from_slice(&child.to_le_bytes());
    }
    buf
}

/// Set in the type tags of array columns if the table has [`TableSchema::nested_keys`]. Earlier
/// versions know no such types, so they refuse the table.
const NESTED_KEYS_TAG: u8 = 0x80;

/// How the indexes of `UNIQUE` constraints without a name begin.
const CONSTRAINT_PREFIX: &str = "__uniq_";

fn decode_foreign_key(cur: &mut &[u8]) -> Result<ForeignKey> {
    let id = read_u32(cur)?;
    let name = read_str(cur)?;
    let (parent, parent_key) = (read_u32(cur)?, read_u32(cur)?);
    let on_delete = RefAction::from_letter(read_u8(cur)?)?;
    let on_update = RefAction::from_letter(read_u8(cur)?)?;
    let flags = read_u8(cur)?;
    let count = read_u32(cur)?;
    let columns = (0..count)
        .map(|_| read_u32(cur).map(|c| c as usize))
        .collect::<Result<_>>()?;
    Ok(ForeignKey {
        id,
        name,
        columns,
        parent,
        parent_key,
        on_delete,
        on_update,
        deferrable: flags & 1 != 0,
        deferred: flags & 2 != 0,
    })
}

fn decode_table_schema(bytes: &[u8]) -> Result<TableSchema> {
    let mut cur = bytes;
    let id = read_u32(&mut cur)?;
    let name = read_str(&mut cur)?;
    let has_hidden_rowid = read_u8(&mut cur)? != 0;

    let mut nested_keys = false;
    let col_count = read_u32(&mut cur)? as usize;
    let mut columns = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        let cname = read_str(&mut cur)?;
        let column_tag = read_u8(&mut cur)?;
        let tag = column_tag & !NESTED_KEYS_TAG;
        let data_type = DataType::from_tag(tag)?;
        if tag != column_tag {
            if data_type.element().is_none() {
                return Err(SqlError::Internal(
                    "only arrays can be nested in keys".into(),
                ));
            }
            nested_keys = true;
        }
        let nullable = read_u8(&mut cur)? != 0;
        let unique = read_u8(&mut cur)? != 0;
        let default_kind = read_u8(&mut cur)?;
        let default_now = match default_kind {
            2 => Some(CurrentTime::from_tag(read_u8(&mut cur)?)?),
            _ => None,
        };
        let (mut sequence, mut default_sequence) = (None, None);
        if default_kind == 3 {
            let tag = read_u8(&mut cur)?;
            let is_full = tag >= FULL_DEFINITION;
            let kind = SequenceKind::from_tag(if is_full { tag - FULL_DEFINITION } else { tag })?;
            if is_full || kind == SequenceKind::Standalone {
                for _ in NEW_DEFAULT {
                    read_u8(&mut cur)?;
                }
            }
            if is_full {
                sequence = Some(read_sequence(&mut cur, kind)?);
            } else if kind == SequenceKind::Standalone {
                default_sequence = Some(read_str(&mut cur)?);
            } else {
                let id = read_u32(&mut cur)?;
                let created = read_i64(&mut cur)?;
                sequence = Some(Sequence {
                    id,
                    created,
                    name: read_str(&mut cur)?,
                    kind,
                    options: SequenceOptions::default(),
                    restarted: created,
                    first: 1,
                    owner: None,
                });
            }
        }
        let default = if default_kind == 1 {
            let len = read_u32(&mut cur)? as usize;
            let (h, t) = cur.split_at_checked(len).ok_or_else(|| {
                SqlError::Internal("unexpected EOF decoding default value".into())
            })?;
            cur = t;
            decode_row(h)?.into_iter().next()
        } else {
            None
        };
        columns.push(ColumnDef {
            name: cname,
            data_type,
            nullable,
            unique,
            default,
            default_now,
            sequence,
            default_sequence,
        });
    }

    let pk_count = read_u32(&mut cur)? as usize;
    let mut primary_key = Vec::with_capacity(pk_count);
    for _ in 0..pk_count {
        primary_key.push(read_u32(&mut cur)? as usize);
    }

    let idx_count = read_u32(&mut cur)? as usize;
    let mut indexes = Vec::with_capacity(idx_count);
    for _ in 0..idx_count {
        let idx_id = read_u32(&mut cur)?;
        let idx_name = read_str(&mut cur)?;
        let unique = read_u8(&mut cur)?;
        let ccount = read_u32(&mut cur)? as usize;
        let mut idx_cols = Vec::with_capacity(ccount);
        for _ in 0..ccount {
            idx_cols.push(read_u32(&mut cur)? as usize);
        }
        indexes.push(IndexSchema {
            id: idx_id,
            constraint: unique == 2 || unique == 1 && idx_name.starts_with(CONSTRAINT_PREFIX),
            name: idx_name,
            columns: idx_cols,
            unique: unique != 0,
        });
    }

    let (mut foreign_keys, mut referenced_by) = (Vec::new(), Vec::new());
    if !cur.is_empty() {
        for _ in 0..read_u32(&mut cur)? {
            foreign_keys.push(decode_foreign_key(&mut cur)?);
        }
        for _ in 0..read_u32(&mut cur)? {
            referenced_by.push(read_u32(&mut cur)?);
        }
    }

    Ok(TableSchema {
        id,
        name,
        columns,
        primary_key,
        has_hidden_rowid,
        indexes,
        foreign_keys,
        referenced_by,
        nested_keys,
    })
}
