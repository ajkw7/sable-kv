use crate::encoding::{
    catalog_meta_key, catalog_table_key, catalog_table_prefix, decode_row, encode_row,
    increment_prefix, table_seq_key,
};
use crate::error::{Result, SqlError};
use crate::mvcc::Transaction;
use crate::types::{ColumnDef, DataType, Schema, SchemaColumn, Value};

/// Metadata describing a secondary (or backing unique) index on a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSchema {
    pub id: u32,
    pub name: String,
    /// Column indices into [`TableSchema::columns`].
    pub columns: Vec<usize>,
    pub unique: bool,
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

    /// Loads a table schema by case-insensitive name.
    pub fn get_table(tx: &mut Transaction, name: &str) -> Result<Option<TableSchema>> {
        let key = catalog_table_key(&name.to_ascii_lowercase());
        match tx.get(&key)? {
            Some(bytes) => Ok(Some(decode_table_schema(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Lists all tables in the catalog sorted by table name.
    pub fn list_tables(tx: &mut Transaction) -> Result<Vec<TableSchema>> {
        let prefix = catalog_table_prefix();
        let end = increment_prefix(&prefix);
        let pairs = tx.scan(Some(&prefix), end.as_deref())?;
        let mut out = Vec::with_capacity(pairs.len());
        for (_, val) in pairs {
            out.push(decode_table_schema(&val)?);
        }
        Ok(out)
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
        unique_constraints: Vec<Vec<usize>>,
    ) -> Result<TableSchema> {
        let lower_name = name.to_ascii_lowercase();
        if Self::get_table(tx, &lower_name)?.is_some() {
            return Err(SqlError::DuplicateTable(lower_name));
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
                    name: format!("__uniq_{lower_name}_{}", col.name.to_ascii_lowercase()),
                    columns: vec![i],
                    unique: true,
                });
            }
        }
        for ucols in unique_constraints {
            if ucols != primary_key && !ucols.is_empty() {
                let idx_id = meta.next_index_id;
                meta.next_index_id += 1;
                indexes.push(IndexSchema {
                    id: idx_id,
                    name: format!("__uniq_{lower_name}_{idx_id}"),
                    columns: ucols,
                    unique: true,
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
        };
        Self::save_table(tx, &schema);
        Ok(schema)
    }

    /// Persists an updated [`TableSchema`].
    pub fn save_table(tx: &mut Transaction, table: &TableSchema) {
        let key = catalog_table_key(&table.name.to_ascii_lowercase());
        tx.put(key, encode_table_schema(table));
    }

    /// Removes a table from the catalog and returns its schema.
    pub fn drop_table(tx: &mut Transaction, name: &str) -> Result<TableSchema> {
        let lower = name.to_ascii_lowercase();
        let schema = Self::get_table(tx, &lower)?
            .ok_or_else(|| SqlError::UndefinedTable(lower.clone()))?;
        tx.delete(catalog_table_key(&lower));
        tx.delete(table_seq_key(schema.id));
        Ok(schema)
    }

    /// Allocates a new globally unique index ID.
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

fn encode_table_schema(table: &TableSchema) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&table.id.to_le_bytes());
    push_str(&mut buf, &table.name);
    buf.push(u8::from(table.has_hidden_rowid));

    buf.extend_from_slice(&(table.columns.len() as u32).to_le_bytes());
    for col in &table.columns {
        push_str(&mut buf, &col.name);
        buf.push(col.data_type.tag());
        buf.push(u8::from(col.nullable));
        buf.push(u8::from(col.unique));
        match &col.default {
            Some(v) => {
                buf.push(1);
                let enc = encode_row(std::slice::from_ref(v));
                buf.extend_from_slice(&(enc.len() as u32).to_le_bytes());
                buf.extend_from_slice(&enc);
            }
            None => buf.push(0),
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
        buf.push(u8::from(idx.unique));
        buf.extend_from_slice(&(idx.columns.len() as u32).to_le_bytes());
        for &c in &idx.columns {
            buf.extend_from_slice(&(c as u32).to_le_bytes());
        }
    }

    buf
}

fn decode_table_schema(bytes: &[u8]) -> Result<TableSchema> {
    let mut cur = bytes;
    let id = read_u32(&mut cur)?;
    let name = read_str(&mut cur)?;
    let has_hidden_rowid = read_u8(&mut cur)? != 0;

    let col_count = read_u32(&mut cur)? as usize;
    let mut columns = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        let cname = read_str(&mut cur)?;
        let data_type = DataType::from_tag(read_u8(&mut cur)?)?;
        let nullable = read_u8(&mut cur)? != 0;
        let unique = read_u8(&mut cur)? != 0;
        let has_default = read_u8(&mut cur)? != 0;
        let default = if has_default {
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
        let unique = read_u8(&mut cur)? != 0;
        let ccount = read_u32(&mut cur)? as usize;
        let mut idx_cols = Vec::with_capacity(ccount);
        for _ in 0..ccount {
            idx_cols.push(read_u32(&mut cur)? as usize);
        }
        indexes.push(IndexSchema {
            id: idx_id,
            name: idx_name,
            columns: idx_cols,
            unique,
        });
    }

    Ok(TableSchema {
        id,
        name,
        columns,
        primary_key,
        has_hidden_rowid,
        indexes,
    })
}

