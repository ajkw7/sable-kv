//! The system catalogs in the schemas `pg_catalog` and `information_schema`.
//!
//! Nothing of them is stored. Their rows are made from the tables that the transaction sees
//! when a query reads them, so they need no upkeep and cannot be changed. The columns are those
//! of PostgreSQL 16 that make sense here.

use crate::array::ArrayValue;
use crate::catalog::{
    Catalog, ForeignKey, IndexSchema, PRIMARY_KEY, RefAction, TableSchema, wrong_kind,
};
use crate::datetime::CurrentTime;
use crate::error::{Result, SqlError};
use crate::exec::sequences::no_sequence;
use crate::exec::spill::WORK_MEM;
use crate::exec::{REPORTED_SETTINGS, is_utc_setting, setting};
use crate::mvcc::Transaction;
use crate::sequence::{Sequence, SequenceKind};
use crate::sql::ast::{Expr, SelectItem, SelectStmt};
use crate::sql::lexer::{TokenKind, tokenize};
use crate::sql::parser::{default_mode, empty_select};
use crate::types::{ColumnDef, DataType, RegKind, Schema, SchemaColumn, Value};

const OID: DataType = DataType::Oid;
const NAME: DataType = DataType::Name;
const CHAR: DataType = DataType::Char;
const TEXT: DataType = DataType::Text;
const BOOL: DataType = DataType::Boolean;
const INT: DataType = DataType::Int64;
const FLOAT: DataType = DataType::Float64;
const INTS: DataType = DataType::Array(&DataType::Int64);
const OIDS: DataType = DataType::Array(&DataType::Oid);
const TEXTS: DataType = DataType::Array(&DataType::Text);
const NAMES: DataType = DataType::Array(&DataType::Name);
const CHARS: DataType = DataType::Array(&DataType::Char);

const PG_CATALOG: &str = "pg_catalog";
const PUBLIC: &str = "public";
const INFORMATION_SCHEMA: &str = "information_schema";
/// The schemas and their OIDs. The one of `information_schema` is not fixed in PostgreSQL.
const SCHEMAS: [(i64, &str); 3] = [
    (11, PG_CATALOG),
    (2200, PUBLIC),
    (13000, INFORMATION_SCHEMA),
];

/// The only database and the only role. The names that clients connect with are not checked
/// against a list, and are not shown here.
const DATABASE: &str = "sable";
const DATABASE_OID: i64 = 5;
const OWNER: &str = "sable";
const OWNER_OID: i64 = 10;
const HEAP_OID: i64 = 2;
const BTREE_OID: i64 = 403;
const TABLESPACE_OID: i64 = 1663;

type Rows = Vec<Vec<Value>>;

/// A table or view of the system catalogs, as it stands in a plan.
#[derive(Debug)]
pub struct SystemTable {
    schema: &'static str,
    pub(crate) name: &'static str,
    oid: i64,
    /// `r` for a table and `v` for a view, as in `pg_class`.
    kind: &'static str,
    columns: &'static [(&'static str, DataType)],
    pub(crate) rows: fn(&mut Transaction) -> Result<Rows>,
}

impl SystemTable {
    pub(crate) fn to_schema(&self, alias: &str) -> Schema {
        let column = |(name, data_type): &(&str, DataType)| SchemaColumn {
            table: Some(alias.into()),
            name: (*name).into(),
            data_type: *data_type,
            nullable: true,
        };
        Schema::new(self.columns.iter().map(column).collect())
    }
}

/// What a name in `FROM` refers to.
pub(crate) enum Relation {
    User(TableSchema),
    System(&'static SystemTable),
    Sequence(Sequence),
}

fn system_table(schema: &str, name: &str) -> Option<&'static SystemTable> {
    TABLES
        .iter()
        .find(|t| t.schema.eq_ignore_ascii_case(schema) && t.name.eq_ignore_ascii_case(name))
}

/// Finds a relation. Without a schema, a table of the user comes before one in `pg_catalog`, so
/// that a database that already has a table with such a name keeps working.
pub(crate) fn resolve(tx: &mut Transaction, schema: Option<&str>, name: &str) -> Result<Relation> {
    let in_public = schema.is_none_or(|s| s.eq_ignore_ascii_case(PUBLIC));
    if in_public {
        if let Some(sequence) = Catalog::get_sequence(tx, name)? {
            return Ok(Relation::Sequence(sequence));
        }
        if let Some(table) = Catalog::get_table(tx, name)? {
            return Ok(Relation::User(table));
        }
    }
    if let Some(table) = system_table(schema.unwrap_or(PG_CATALOG), name) {
        return Ok(Relation::System(table));
    }
    if in_public && let Some(sequence) = Catalog::find_sequence(tx, name)? {
        return Ok(Relation::Sequence(sequence));
    }
    Err(SqlError::UndefinedTable(match schema {
        Some(schema) => format!("{schema}.{name}"),
        None => name.into(),
    }))
}

/// Returns the error for a statement that would change the table `name`, which is no table of
/// the user.
pub(crate) fn undefined_table(name: &str) -> SqlError {
    match system_table(PG_CATALOG, name) {
        Some(table) => {
            SqlError::PermissionDenied(format!("\"{}\" is a system catalog", table.name))
        }
        None => SqlError::UndefinedTable(name.into()),
    }
}

/// Fails if a new table would hide one of the system catalogs.
pub(crate) fn check_new_table(name: &str) -> Result<()> {
    match system_table(PG_CATALOG, name) {
        Some(_) => Err(undefined_table(name)),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------------------------
// OIDs
// ---------------------------------------------------------------------------------------------

/// The first OID that PostgreSQL gives to objects of users.
const FIRST_USER_OID: i64 = 16384;

fn table_oid(table: &TableSchema) -> i64 {
    FIRST_USER_OID + 4 * i64::from(table.id)
}

/// An index of a table, or the primary key, which has no index of its own here.
struct Index<'a> {
    oid: i64,
    name: String,
    columns: &'a [usize],
    unique: bool,
    primary: bool,
    /// Whether it belongs to a constraint, which then has the same name and OID.
    constraint: bool,
}

fn indexes(table: &TableSchema) -> Vec<Index<'_>> {
    let primary = (!table.has_hidden_rowid).then(|| Index {
        oid: table_oid(table) + 2,
        name: format!("{}_pkey", table.name),
        columns: &table.primary_key,
        unique: true,
        primary: true,
        constraint: true,
    });
    let others = table.indexes.iter().map(|index: &IndexSchema| Index {
        oid: FIRST_USER_OID + 4 * i64::from(index.id) + 1,
        name: index.name.clone(),
        columns: &index.columns,
        unique: index.unique,
        primary: false,
        constraint: index.constraint,
    });
    primary.into_iter().chain(others).collect()
}

/// Whether a table has a constraint with this name.
pub(crate) fn has_constraint(table: &TableSchema, name: &str) -> bool {
    let is_named = |other: &str| other.eq_ignore_ascii_case(name);
    table.foreign_keys.iter().any(|fk| is_named(&fk.name))
        || (indexes(table).iter()).any(|i| i.constraint && is_named(&i.name))
}

/// Whether an index of the table, or a sequence that is part of it, has this name.
pub(crate) fn has_part(table: &TableSchema, name: &str) -> bool {
    let is_named = |other: &str| other.eq_ignore_ascii_case(name);
    indexes(table).iter().any(|i| is_named(&i.name))
        || sequences(table).any(|(_, s)| is_named(&s.name))
}

/// The OID of a foreign key or sequence, whose id no index has.
fn object_oid(id: u32) -> i64 {
    FIRST_USER_OID + 4 * i64::from(id) + 1
}

/// A sequence, with the table and column that it goes with.
struct Listed {
    sequence: Sequence,
    /// The OID of the table, and the position of the column.
    owner: Option<(i64, usize)>,
}

impl Listed {
    fn oid(&self) -> i64 {
        object_oid(self.sequence.id)
    }
}

/// All sequences, whether they are part of a column or not.
fn list_sequences(tx: &mut Transaction) -> Result<Vec<Listed>> {
    let (tables, standalone) = Catalog::list_relations(tx)?;
    let of_columns = tables.iter().flat_map(|table| {
        sequences(table).map(|(idx, sequence)| Listed {
            sequence: sequence.clone(),
            owner: Some((table_oid(table), idx)),
        })
    });
    let others = standalone.into_iter().map(|sequence| Listed {
        owner: sequence.owner.as_ref().and_then(|(id, column)| {
            let table = tables.iter().find(|t| t.id == *id)?;
            Some((table_oid(table), table.column_index(column)?))
        }),
        sequence,
    });
    Ok(of_columns.chain(others).collect())
}

/// The sequences that are part of a table, with the positions of their columns.
fn sequences(table: &TableSchema) -> impl Iterator<Item = (usize, &Sequence)> {
    let columns = table.columns.iter().enumerate();
    columns.filter_map(|(idx, c)| c.sequence.as_ref().map(|s| (idx, s)))
}

/// What a foreign key refers to: the table, and the index that has the key.
fn referenced<'a>(
    tables: &'a [TableSchema],
    fk: &ForeignKey,
) -> Option<(&'a TableSchema, Index<'a>)> {
    let parent = tables.iter().find(|t| t.id == fk.parent)?;
    let is_key = |index: &Index| match fk.parent_key {
        PRIMARY_KEY => index.primary,
        id => index.oid == object_oid(id),
    };
    let index = indexes(parent).into_iter().find(is_key)?;
    Some((parent, index))
}

fn foreign_key_definition(tables: &[TableSchema], child: &TableSchema, fk: &ForeignKey) -> String {
    let Some((parent, key)) = referenced(tables, fk) else {
        return String::new();
    };
    let mut text = format!(
        "FOREIGN KEY ({}) REFERENCES {}({})",
        names(child, &fk.columns),
        quote_ident(&parent.name),
        names(parent, key.columns)
    );
    for (event, action) in [("UPDATE", fk.on_update), ("DELETE", fk.on_delete)] {
        if action != RefAction::NoAction {
            text.push_str(&format!(" ON {event} {}", action.as_str()));
        }
    }
    if fk.deferrable {
        text.push_str(" DEFERRABLE");
    }
    if fk.deferred {
        text.push_str(" INITIALLY DEFERRED");
    }
    text
}

fn visible_columns(table: &TableSchema) -> &[ColumnDef] {
    let count = table.visible_column_count();
    table.columns.get(..count).unwrap_or(&table.columns)
}

fn column_name(table: &TableSchema, idx: usize) -> &str {
    table.columns.get(idx).map_or("", |c| c.name.as_str())
}

/// The number of a column in `pg_attribute`.
fn attnum(idx: usize) -> Value {
    count(idx.saturating_add(1))
}

// ---------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------

struct TypeInfo {
    oid: i64,
    name: &'static str,
    /// The name in SQL, which `format_type` returns.
    sql: &'static str,
    len: i64,
    by_value: bool,
    align: &'static str,
    storage: &'static str,
    category: &'static str,
    preferred: bool,
    /// The OID of the type of arrays, or 0.
    array: i64,
}

#[allow(clippy::too_many_arguments)]
const fn ty(
    oid: i64,
    name: &'static str,
    sql: &'static str,
    len: i64,
    layout: (&'static str, &'static str),
    category: &'static str,
    preferred: bool,
    array: i64,
) -> TypeInfo {
    TypeInfo {
        oid,
        name,
        sql,
        len,
        by_value: matches!(len, 1 | 2 | 4 | 8),
        align: layout.0,
        storage: layout.1,
        category,
        preferred,
        array,
    }
}

/// The types that columns, results and parameters can have. Arrays are derived from them.
const TYPES: &[TypeInfo] = &[
    ty(16, "bool", "boolean", 1, ("c", "p"), "B", true, 1000),
    ty(18, "char", "\"char\"", 1, ("c", "p"), "Z", false, 1002),
    ty(19, "name", "name", 64, ("c", "p"), "S", false, 1003),
    ty(20, "int8", "bigint", 8, ("d", "p"), "N", false, 1016),
    ty(21, "int2", "smallint", 2, ("s", "p"), "N", false, 1005),
    ty(
        22,
        "int2vector",
        "int2vector",
        -1,
        ("i", "p"),
        "A",
        false,
        0,
    ),
    ty(23, "int4", "integer", 4, ("i", "p"), "N", false, 1007),
    ty(25, "text", "text", -1, ("i", "x"), "S", true, 1009),
    ty(26, "oid", "oid", 4, ("i", "p"), "N", true, 1028),
    ty(700, "float4", "real", 4, ("i", "p"), "N", false, 1021),
    ty(
        701,
        "float8",
        "double precision",
        8,
        ("d", "p"),
        "N",
        true,
        1022,
    ),
    ty(705, "unknown", "unknown", -2, ("c", "p"), "X", false, 0),
    ty(
        1042,
        "bpchar",
        "character",
        -1,
        ("i", "x"),
        "S",
        false,
        1014,
    ),
    ty(
        1043,
        "varchar",
        "character varying",
        -1,
        ("i", "x"),
        "S",
        false,
        1015,
    ),
    ty(1082, "date", "date", 4, ("i", "p"), "D", false, 1182),
    ty(
        1083,
        "time",
        "time without time zone",
        8,
        ("d", "p"),
        "D",
        false,
        1183,
    ),
    ty(
        1114,
        "timestamp",
        "timestamp without time zone",
        8,
        ("d", "p"),
        "D",
        false,
        1115,
    ),
    ty(
        1184,
        "timestamptz",
        "timestamp with time zone",
        8,
        ("d", "p"),
        "D",
        true,
        1185,
    ),
    ty(
        1186,
        "interval",
        "interval",
        16,
        ("d", "p"),
        "T",
        true,
        1187,
    ),
    ty(1700, "numeric", "numeric", -1, ("i", "m"), "N", false, 1231),
    ty(2205, "regclass", "regclass", 4, ("i", "p"), "N", false, 0),
    ty(2206, "regtype", "regtype", 4, ("i", "p"), "N", false, 0),
    ty(
        4089,
        "regnamespace",
        "regnamespace",
        4,
        ("i", "p"),
        "N",
        false,
        0,
    ),
];

/// Returns the type with this OID, or that of the elements and `true` if it is an array type.
fn find_type(oid: i64) -> Option<(&'static TypeInfo, bool)> {
    let is_match = |t: &&TypeInfo| t.oid == oid || (t.array == oid && oid != 0);
    TYPES.iter().find(is_match).map(|t| (t, t.oid != oid))
}

fn type_name(oid: i64) -> String {
    match find_type(oid) {
        Some((t, is_array)) => format!("{}{}", if is_array { "_" } else { "" }, t.name),
        None => oid.to_string(),
    }
}

fn format_type(oid: i64) -> String {
    match find_type(oid) {
        Some((t, is_array)) => format!("{}{}", t.sql, if is_array { "[]" } else { "" }),
        None if oid == 0 => "-".into(),
        None => "???".into(),
    }
}

/// Finds a type by its name in the catalog or in SQL.
fn type_oid(name: &str) -> Option<i64> {
    // `char` is another type than `"char"`.
    match name.trim() {
        "\"char\"" => return Some(18),
        "\"char\"[]" => return Some(1002),
        _ => {}
    }
    let name = name.trim().replace('"', "").to_ascii_lowercase();
    let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
    let (name, is_array) = match name.strip_suffix("[]") {
        Some(element) => (element.trim_end(), true),
        None => (name, false),
    };
    let (name, is_array) = match name.strip_prefix('_') {
        Some(element) if !is_array => (element, true),
        _ => (name, is_array),
    };
    // Lengths such as in `varchar(20)` have no effect.
    let name = match name.split_once('(') {
        Some((name, rest)) if rest.ends_with(')') => name.trim_end(),
        _ => name,
    };
    let name = match name {
        "int" => "int4",
        "float" => "float8",
        "decimal" | "dec" => "numeric",
        "char" => "bpchar",
        name => name,
    };
    let found = TYPES.iter().find(|t| t.name == name || t.sql == name)?;
    match is_array {
        true => (found.array != 0).then_some(found.array),
        false => Some(found.oid),
    }
}

fn collation(data_type: DataType) -> i64 {
    match data_type.element().unwrap_or(data_type) {
        DataType::Text => 100,
        DataType::Name => 950,
        _ => 0,
    }
}

/// Returns the default of a column as an expression in SQL.
fn default_text(column: &ColumnDef) -> Option<String> {
    if let Some(sequence) = &column.sequence {
        // An identity column has no default, but says elsewhere what it is.
        return (sequence.kind == SequenceKind::Serial).then(|| nextval_text(&sequence.name));
    }
    if let Some(name) = &column.default_sequence {
        return Some(nextval_text(name));
    }
    if let Some(function) = column.default_now {
        return Some(
            match function {
                CurrentTime::TimestampTz => "now()",
                CurrentTime::Timestamp => "LOCALTIMESTAMP",
                CurrentTime::Date => "CURRENT_DATE",
                CurrentTime::Time => "LOCALTIME",
            }
            .into(),
        );
    }
    let value = column.default.as_ref()?;
    Some(match value {
        Value::Null => return None,
        Value::Boolean(on) => on.to_string(),
        Value::Int64(n) if *n >= 0 => n.to_string(),
        Value::Float64(f) if *f >= 0.0 && f.is_finite() => value.to_string(),
        _ => format!(
            "'{}'::{}",
            value.to_pg_text().unwrap_or_default().replace('\'', "''"),
            format_type(oid_of(column.data_type))
        ),
    })
}

fn nextval_text(sequence: &str) -> String {
    let name = quote_ident(sequence).replace('\'', "''");
    format!("nextval('{name}'::regclass)")
}

fn oid_of(data_type: DataType) -> i64 {
    i64::from(data_type.pg_oid())
}

// ---------------------------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------------------------

const NULL: Value = Value::Null;

fn int(n: i64) -> Value {
    Value::Int64(n)
}

fn count(n: usize) -> Value {
    Value::Int64(i64::try_from(n).unwrap_or(i64::MAX))
}

fn text(s: impl Into<String>) -> Value {
    Value::Text(s.into())
}

fn bool(b: bool) -> Value {
    Value::Boolean(b)
}

fn yes_no(b: bool) -> Value {
    text(if b { "YES" } else { "NO" })
}

fn optional(s: Option<String>) -> Value {
    s.map_or(NULL, Value::Text)
}

fn array(element: DataType, items: Vec<Value>) -> Result<Value> {
    ArrayValue::new(element, items).map(Value::Array)
}

fn no_rows(_: &mut Transaction) -> Result<Rows> {
    Ok(Vec::new())
}

// ---------------------------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------------------------

const TABLE: &str = "r";
const VIEW: &str = "v";

const fn catalog(
    oid: i64,
    name: &'static str,
    kind: &'static str,
    columns: &'static [(&'static str, DataType)],
    rows: fn(&mut Transaction) -> Result<Rows>,
) -> SystemTable {
    SystemTable {
        schema: PG_CATALOG,
        name,
        oid,
        kind,
        columns,
        rows,
    }
}

const fn information(
    oid: i64,
    name: &'static str,
    columns: &'static [(&'static str, DataType)],
    rows: fn(&mut Transaction) -> Result<Rows>,
) -> SystemTable {
    SystemTable {
        schema: INFORMATION_SCHEMA,
        name,
        oid,
        kind: VIEW,
        columns,
        rows,
    }
}

/// The tables have the same OIDs as in PostgreSQL. Those of the views are not fixed there.
static TABLES: &[SystemTable] = &[
    catalog(
        2615,
        "pg_namespace",
        TABLE,
        &[
            ("oid", OID),
            ("nspname", NAME),
            ("nspowner", OID),
            ("nspacl", TEXTS),
        ],
        |_| {
            let row =
                |(oid, name): &(i64, &str)| vec![int(*oid), text(*name), int(OWNER_OID), NULL];
            Ok(SCHEMAS.iter().map(row).collect())
        },
    ),
    catalog(
        1247,
        "pg_type",
        TABLE,
        &[
            ("oid", OID),
            ("typname", NAME),
            ("typnamespace", OID),
            ("typowner", OID),
            ("typlen", INT),
            ("typbyval", BOOL),
            ("typtype", CHAR),
            ("typcategory", CHAR),
            ("typispreferred", BOOL),
            ("typisdefined", BOOL),
            ("typdelim", CHAR),
            ("typrelid", OID),
            ("typsubscript", OID),
            ("typelem", OID),
            ("typarray", OID),
            ("typinput", OID),
            ("typoutput", OID),
            ("typreceive", OID),
            ("typsend", OID),
            ("typmodin", OID),
            ("typmodout", OID),
            ("typanalyze", OID),
            ("typalign", CHAR),
            ("typstorage", CHAR),
            ("typnotnull", BOOL),
            ("typbasetype", OID),
            ("typtypmod", INT),
            ("typndims", INT),
            ("typcollation", OID),
            ("typdefaultbin", TEXT),
            ("typdefault", TEXT),
            ("typacl", TEXTS),
        ],
        |_| Ok(type_rows()),
    ),
    catalog(
        1259,
        "pg_class",
        TABLE,
        &[
            ("oid", OID),
            ("relname", NAME),
            ("relnamespace", OID),
            ("reltype", OID),
            ("reloftype", OID),
            ("relowner", OID),
            ("relam", OID),
            ("relfilenode", OID),
            ("reltablespace", OID),
            ("relpages", INT),
            ("reltuples", FLOAT),
            ("relallvisible", INT),
            ("reltoastrelid", OID),
            ("relhasindex", BOOL),
            ("relisshared", BOOL),
            ("relpersistence", CHAR),
            ("relkind", CHAR),
            ("relnatts", INT),
            ("relchecks", INT),
            ("relhasrules", BOOL),
            ("relhastriggers", BOOL),
            ("relhassubclass", BOOL),
            ("relrowsecurity", BOOL),
            ("relforcerowsecurity", BOOL),
            ("relispopulated", BOOL),
            ("relreplident", CHAR),
            ("relispartition", BOOL),
            ("relacl", TEXTS),
            ("reloptions", TEXTS),
            ("relpartbound", TEXT),
        ],
        class_rows,
    ),
    catalog(
        1249,
        "pg_attribute",
        TABLE,
        &[
            ("attrelid", OID),
            ("attname", NAME),
            ("atttypid", OID),
            ("attlen", INT),
            ("attnum", INT),
            ("atttypmod", INT),
            ("attndims", INT),
            ("attbyval", BOOL),
            ("attalign", CHAR),
            ("attstorage", CHAR),
            ("attcompression", CHAR),
            ("attnotnull", BOOL),
            ("atthasdef", BOOL),
            ("atthasmissing", BOOL),
            ("attidentity", CHAR),
            ("attgenerated", CHAR),
            ("attisdropped", BOOL),
            ("attislocal", BOOL),
            ("attinhcount", INT),
            ("attstattarget", INT),
            ("attcollation", OID),
            ("attacl", TEXTS),
            ("attoptions", TEXTS),
            ("attfdwoptions", TEXTS),
        ],
        attribute_rows,
    ),
    catalog(
        2604,
        "pg_attrdef",
        TABLE,
        &[
            ("oid", OID),
            ("adrelid", OID),
            ("adnum", INT),
            ("adbin", TEXT),
        ],
        |tx| {
            let mut rows = Vec::new();
            for table in Catalog::list_tables(tx)? {
                for (idx, column) in visible_columns(&table).iter().enumerate() {
                    if let Some(default) = default_text(column) {
                        let relid = table_oid(&table);
                        let oid = int(default_oid(relid, idx));
                        rows.push(vec![oid, int(relid), attnum(idx), text(default)]);
                    }
                }
            }
            Ok(rows)
        },
    ),
    catalog(
        2610,
        "pg_index",
        TABLE,
        &[
            ("indexrelid", OID),
            ("indrelid", OID),
            ("indnatts", INT),
            ("indnkeyatts", INT),
            ("indisunique", BOOL),
            ("indnullsnotdistinct", BOOL),
            ("indisprimary", BOOL),
            ("indisexclusion", BOOL),
            ("indimmediate", BOOL),
            ("indisclustered", BOOL),
            ("indisvalid", BOOL),
            ("indcheckxmin", BOOL),
            ("indisready", BOOL),
            ("indislive", BOOL),
            ("indisreplident", BOOL),
            ("indkey", INTS),
            ("indcollation", OIDS),
            ("indclass", OIDS),
            ("indoption", DataType::Int2Vector),
            ("indexprs", TEXT),
            ("indpred", TEXT),
        ],
        index_rows,
    ),
    catalog(
        2606,
        "pg_constraint",
        TABLE,
        &[
            ("oid", OID),
            ("conname", NAME),
            ("connamespace", OID),
            ("contype", CHAR),
            ("condeferrable", BOOL),
            ("condeferred", BOOL),
            ("convalidated", BOOL),
            ("conrelid", OID),
            ("contypid", OID),
            ("conindid", OID),
            ("conparentid", OID),
            ("confrelid", OID),
            ("confupdtype", CHAR),
            ("confdeltype", CHAR),
            ("confmatchtype", CHAR),
            ("conislocal", BOOL),
            ("coninhcount", INT),
            ("connoinherit", BOOL),
            ("conkey", INTS),
            ("confkey", INTS),
            ("conbin", TEXT),
        ],
        constraint_rows,
    ),
    catalog(
        3541,
        "pg_range",
        TABLE,
        &[
            ("rngtypid", OID),
            ("rngsubtype", OID),
            ("rngmultitypid", OID),
            ("rngcollation", OID),
            ("rngsubopc", OID),
            ("rngcanonical", OID),
            ("rngsubdiff", OID),
        ],
        no_rows,
    ),
    catalog(
        3501,
        "pg_enum",
        TABLE,
        &[
            ("oid", OID),
            ("enumtypid", OID),
            ("enumsortorder", FLOAT),
            ("enumlabel", NAME),
        ],
        no_rows,
    ),
    catalog(
        1255,
        "pg_proc",
        TABLE,
        &[
            ("oid", OID),
            ("proname", NAME),
            ("pronamespace", OID),
            ("proowner", OID),
        ],
        |_| {
            // Only those that `pg_type` refers to.
            let row =
                |(oid, name): &(i64, &str)| vec![int(*oid), text(*name), int(11), int(OWNER_OID)];
            Ok(ARRAY_FUNCTIONS.iter().map(row).collect())
        },
    ),
    catalog(
        1262,
        "pg_database",
        TABLE,
        &[
            ("oid", OID),
            ("datname", NAME),
            ("datdba", OID),
            ("encoding", INT),
            ("datlocprovider", CHAR),
            ("datistemplate", BOOL),
            ("datallowconn", BOOL),
            ("datconnlimit", INT),
            ("dattablespace", OID),
            ("datcollate", TEXT),
            ("datctype", TEXT),
            ("daticulocale", TEXT),
            ("daticurules", TEXT),
            ("datcollversion", TEXT),
            ("datacl", TEXTS),
        ],
        |_| {
            Ok(vec![vec![
                int(DATABASE_OID),
                text(DATABASE),
                int(OWNER_OID),
                int(UTF8),
                text("c"),
                bool(false),
                bool(true),
                int(-1),
                int(TABLESPACE_OID),
                text("C"),
                text("C"),
                NULL,
                NULL,
                NULL,
                NULL,
            ]])
        },
    ),
    catalog(
        12001,
        "pg_roles",
        VIEW,
        &[
            ("rolname", NAME),
            ("rolsuper", BOOL),
            ("rolinherit", BOOL),
            ("rolcreaterole", BOOL),
            ("rolcreatedb", BOOL),
            ("rolcanlogin", BOOL),
            ("rolreplication", BOOL),
            ("rolconnlimit", INT),
            ("rolvaliduntil", DataType::TimestampTz),
            ("rolbypassrls", BOOL),
            ("rolconfig", TEXTS),
            ("oid", OID),
        ],
        |_| {
            Ok(vec![vec![
                text(OWNER),
                bool(false),
                bool(true),
                bool(false),
                bool(false),
                bool(true),
                bool(false),
                int(-1),
                NULL,
                bool(false),
                NULL,
                int(OWNER_OID),
            ]])
        },
    ),
    catalog(
        2601,
        "pg_am",
        TABLE,
        &[
            ("oid", OID),
            ("amname", NAME),
            ("amhandler", OID),
            ("amtype", CHAR),
        ],
        |_| {
            Ok(vec![
                vec![int(HEAP_OID), text("heap"), int(0), text("t")],
                vec![int(BTREE_OID), text("btree"), int(0), text("i")],
            ])
        },
    ),
    catalog(
        2616,
        "pg_opclass",
        TABLE,
        &[
            ("oid", OID),
            ("opcmethod", OID),
            ("opcname", NAME),
            ("opcnamespace", OID),
            ("opcowner", OID),
            ("opcfamily", OID),
            ("opcintype", OID),
            ("opcdefault", BOOL),
            ("opckeytype", OID),
        ],
        |_| {
            let row = |&(oid, name, data_type): &(i64, &str, DataType)| {
                vec![
                    int(oid),
                    int(BTREE_OID),
                    text(name),
                    int(11),
                    int(OWNER_OID),
                    int(0),
                    int(oid_of(data_type)),
                    bool(true),
                    int(0),
                ]
            };
            let mut rows: Rows = OPERATOR_CLASSES.iter().map(row).collect();
            // For arrays of any type.
            let mut arrays = row(&(ARRAY_OPS_OID, "array_ops", INTS));
            if let Some(data_type) = arrays.get_mut(6) {
                *data_type = int(ANYARRAY_OID);
            }
            rows.push(arrays);
            Ok(rows)
        },
    ),
    catalog(
        3456,
        "pg_collation",
        TABLE,
        &[
            ("oid", OID),
            ("collname", NAME),
            ("collnamespace", OID),
            ("collowner", OID),
            ("collprovider", CHAR),
            ("collisdeterministic", BOOL),
            ("collencoding", INT),
            ("collcollate", TEXT),
            ("collctype", TEXT),
        ],
        |_| {
            let row = |oid, name: &str, provider: &str, locale: Value| {
                vec![
                    int(oid),
                    text(name),
                    int(11),
                    int(OWNER_OID),
                    text(provider),
                    bool(true),
                    int(-1),
                    locale.clone(),
                    locale,
                ]
            };
            Ok(vec![
                row(100, "default", "d", NULL),
                row(950, "C", "c", text("C")),
            ])
        },
    ),
    catalog(
        2609,
        "pg_description",
        TABLE,
        &[
            ("objoid", OID),
            ("classoid", OID),
            ("objsubid", INT),
            ("description", TEXT),
        ],
        no_rows,
    ),
    // There is only one role, and it is in no other.
    catalog(
        1261,
        "pg_auth_members",
        TABLE,
        &[
            ("oid", OID),
            ("roleid", OID),
            ("member", OID),
            ("grantor", OID),
            ("admin_option", BOOL),
            ("inherit_option", BOOL),
            ("set_option", BOOL),
        ],
        no_rows,
    ),
    // What the next tables list does not exist here. `psql` reads them to describe a table.
    catalog(
        3256,
        "pg_policy",
        TABLE,
        &[
            ("oid", OID),
            ("polname", NAME),
            ("polrelid", OID),
            ("polcmd", CHAR),
            ("polpermissive", BOOL),
            ("polroles", OIDS),
            ("polqual", TEXT),
            ("polwithcheck", TEXT),
        ],
        no_rows,
    ),
    catalog(
        3381,
        "pg_statistic_ext",
        TABLE,
        &[
            ("oid", OID),
            ("stxrelid", OID),
            ("stxname", NAME),
            ("stxnamespace", OID),
            ("stxowner", OID),
            ("stxstattarget", INT),
            ("stxkeys", INTS),
            ("stxkind", CHARS),
            ("stxexprs", TEXT),
        ],
        no_rows,
    ),
    catalog(
        6104,
        "pg_publication",
        TABLE,
        &[
            ("oid", OID),
            ("pubname", NAME),
            ("pubowner", OID),
            ("puballtables", BOOL),
            ("pubinsert", BOOL),
            ("pubupdate", BOOL),
            ("pubdelete", BOOL),
            ("pubtruncate", BOOL),
            ("pubviaroot", BOOL),
        ],
        no_rows,
    ),
    catalog(
        6106,
        "pg_publication_rel",
        TABLE,
        &[
            ("oid", OID),
            ("prpubid", OID),
            ("prrelid", OID),
            ("prqual", TEXT),
            ("prattrs", INTS),
        ],
        no_rows,
    ),
    catalog(
        6237,
        "pg_publication_namespace",
        TABLE,
        &[("oid", OID), ("pnpubid", OID), ("pnnspid", OID)],
        no_rows,
    ),
    catalog(
        2611,
        "pg_inherits",
        TABLE,
        &[
            ("inhrelid", OID),
            ("inhparent", OID),
            ("inhseqno", INT),
            ("inhdetachpending", BOOL),
        ],
        no_rows,
    ),
    catalog(
        2224,
        "pg_sequence",
        TABLE,
        &[
            ("seqrelid", OID),
            ("seqtypid", OID),
            ("seqstart", INT),
            ("seqincrement", INT),
            ("seqmax", INT),
            ("seqmin", INT),
            ("seqcache", INT),
            ("seqcycle", BOOL),
        ],
        sequence_rows,
    ),
    catalog(
        2608,
        "pg_depend",
        TABLE,
        &[
            ("classid", OID),
            ("objid", OID),
            ("objsubid", INT),
            ("refclassid", OID),
            ("refobjid", OID),
            ("refobjsubid", INT),
            ("deptype", CHAR),
        ],
        depend_rows,
    ),
    catalog(
        12010,
        "pg_sequences",
        VIEW,
        &[
            ("schemaname", NAME),
            ("sequencename", NAME),
            ("sequenceowner", NAME),
            ("data_type", REGTYPE),
            ("start_value", INT),
            ("min_value", INT),
            ("max_value", INT),
            ("increment_by", INT),
            ("cycle", BOOL),
            ("cache_size", INT),
            ("last_value", INT),
        ],
        |tx| {
            let mut rows = Vec::new();
            for Listed { sequence, .. } in list_sequences(tx)? {
                let options = &sequence.options;
                let position = tx.sequence_position(&sequence)?;
                rows.push(vec![
                    text(PUBLIC),
                    text(&sequence.name),
                    text(OWNER),
                    int(sequence_type(&sequence)),
                    int(options.start),
                    int(options.min),
                    int(options.max),
                    int(options.increment),
                    bool(options.cycle),
                    int(options.cache),
                    if position.is_called {
                        int(position.last)
                    } else {
                        NULL
                    },
                ]);
            }
            Ok(rows)
        },
    ),
    catalog(
        1213,
        "pg_tablespace",
        TABLE,
        &[
            ("oid", OID),
            ("spcname", NAME),
            ("spcowner", OID),
            ("spcacl", TEXTS),
            ("spcoptions", TEXTS),
        ],
        |_| {
            let oid = int(TABLESPACE_OID);
            Ok(vec![vec![
                oid,
                text("pg_default"),
                int(OWNER_OID),
                NULL,
                NULL,
            ]])
        },
    ),
    catalog(
        12002,
        "pg_tables",
        VIEW,
        &[
            ("schemaname", NAME),
            ("tablename", NAME),
            ("tableowner", NAME),
            ("tablespace", NAME),
            ("hasindexes", BOOL),
            ("hasrules", BOOL),
            ("hastriggers", BOOL),
            ("rowsecurity", BOOL),
        ],
        |tx| {
            let row = |schema: &str, name: &str, indexed| {
                vec![
                    text(schema),
                    text(name),
                    text(OWNER),
                    NULL,
                    bool(indexed),
                    bool(false),
                    bool(false),
                    bool(false),
                ]
            };
            let tables = Catalog::list_tables(tx)?;
            let users = tables
                .iter()
                .map(|t| row(PUBLIC, &t.name, !indexes(t).is_empty()));
            let system = TABLES.iter().filter(|t| t.kind == TABLE);
            Ok(users
                .chain(system.map(|t| row(t.schema, t.name, false)))
                .collect())
        },
    ),
    catalog(
        12003,
        "pg_views",
        VIEW,
        &[
            ("schemaname", NAME),
            ("viewname", NAME),
            ("viewowner", NAME),
            ("definition", TEXT),
        ],
        |_| {
            let views = TABLES.iter().filter(|t| t.kind == VIEW);
            Ok(views
                .map(|t| vec![text(t.schema), text(t.name), text(OWNER), NULL])
                .collect())
        },
    ),
    catalog(
        12004,
        "pg_indexes",
        VIEW,
        &[
            ("schemaname", NAME),
            ("tablename", NAME),
            ("indexname", NAME),
            ("tablespace", NAME),
            ("indexdef", TEXT),
        ],
        |tx| {
            each_index(tx, |table, index| {
                vec![
                    text(PUBLIC),
                    text(&table.name),
                    text(&index.name),
                    NULL,
                    text(index_definition(table, index)),
                ]
            })
        },
    ),
    catalog(
        12005,
        "pg_settings",
        VIEW,
        &[("name", TEXT), ("setting", TEXT)],
        |tx| {
            let reported = REPORTED_SETTINGS.iter().map(|(name, _)| *name);
            (reported.chain(OTHER_SETTINGS))
                .map(|name| Ok(vec![text(name), text(current_setting(name, tx)?)]))
                .collect()
        },
    ),
    information(
        13001,
        "schemata",
        &[
            ("catalog_name", NAME),
            ("schema_name", NAME),
            ("schema_owner", NAME),
            ("default_character_set_catalog", NAME),
            ("default_character_set_schema", NAME),
            ("default_character_set_name", NAME),
            ("sql_path", TEXT),
        ],
        |_| {
            let row = |(_, name): &(i64, &str)| {
                vec![
                    text(DATABASE),
                    text(*name),
                    text(OWNER),
                    NULL,
                    NULL,
                    NULL,
                    NULL,
                ]
            };
            Ok(SCHEMAS.iter().map(row).collect())
        },
    ),
    information(
        13002,
        "tables",
        &[
            ("table_catalog", NAME),
            ("table_schema", NAME),
            ("table_name", NAME),
            ("table_type", TEXT),
            ("self_referencing_column_name", NAME),
            ("reference_generation", TEXT),
            ("user_defined_type_catalog", NAME),
            ("user_defined_type_schema", NAME),
            ("user_defined_type_name", NAME),
            ("is_insertable_into", TEXT),
            ("is_typed", TEXT),
            ("commit_action", TEXT),
        ],
        |tx| {
            let row = |schema: &str, name: &str, kind: &str, writable| {
                vec![
                    text(DATABASE),
                    text(schema),
                    text(name),
                    text(kind),
                    NULL,
                    NULL,
                    NULL,
                    NULL,
                    NULL,
                    yes_no(writable),
                    yes_no(false),
                    NULL,
                ]
            };
            let tables = Catalog::list_tables(tx)?;
            let users = tables
                .iter()
                .map(|t| row(PUBLIC, &t.name, "BASE TABLE", true));
            let system = TABLES.iter().map(|t| {
                let kind = if t.kind == VIEW { "VIEW" } else { "BASE TABLE" };
                row(t.schema, t.name, kind, false)
            });
            Ok(users.chain(system).collect())
        },
    ),
    information(
        13003,
        "columns",
        &[
            ("table_catalog", NAME),
            ("table_schema", NAME),
            ("table_name", NAME),
            ("column_name", NAME),
            ("ordinal_position", INT),
            ("column_default", TEXT),
            ("is_nullable", TEXT),
            ("data_type", TEXT),
            ("character_maximum_length", INT),
            ("character_octet_length", INT),
            ("numeric_precision", INT),
            ("numeric_precision_radix", INT),
            ("numeric_scale", INT),
            ("datetime_precision", INT),
            ("interval_type", TEXT),
            ("interval_precision", INT),
            ("character_set_name", NAME),
            ("collation_catalog", NAME),
            ("collation_schema", NAME),
            ("collation_name", NAME),
            ("domain_catalog", NAME),
            ("domain_schema", NAME),
            ("domain_name", NAME),
            ("udt_catalog", NAME),
            ("udt_schema", NAME),
            ("udt_name", NAME),
            ("dtd_identifier", TEXT),
            ("is_identity", TEXT),
            ("identity_generation", TEXT),
            ("is_generated", TEXT),
            ("generation_expression", TEXT),
            ("is_updatable", TEXT),
        ],
        column_rows,
    ),
    information(
        13004,
        "table_constraints",
        &[
            ("constraint_catalog", NAME),
            ("constraint_schema", NAME),
            ("constraint_name", NAME),
            ("table_catalog", NAME),
            ("table_schema", NAME),
            ("table_name", NAME),
            ("constraint_type", TEXT),
            ("is_deferrable", TEXT),
            ("initially_deferred", TEXT),
            ("enforced", TEXT),
            ("nulls_distinct", TEXT),
        ],
        |tx| {
            each_constraint(tx, |table, constraint| {
                let (deferrable, deferred) = match constraint.foreign_key {
                    Some((fk, _)) => (fk.deferrable, fk.deferred),
                    None => (false, false),
                };
                vec![vec![
                    text(DATABASE),
                    text(PUBLIC),
                    text(constraint.name),
                    text(DATABASE),
                    text(PUBLIC),
                    text(&table.name),
                    text(constraint.kind),
                    yes_no(deferrable),
                    yes_no(deferred),
                    yes_no(true),
                    match constraint.kind {
                        "UNIQUE" => yes_no(true),
                        _ => NULL,
                    },
                ]]
            })
        },
    ),
    information(
        13005,
        "key_column_usage",
        &[
            ("constraint_catalog", NAME),
            ("constraint_schema", NAME),
            ("constraint_name", NAME),
            ("table_catalog", NAME),
            ("table_schema", NAME),
            ("table_name", NAME),
            ("column_name", NAME),
            ("ordinal_position", INT),
            ("position_in_unique_constraint", INT),
        ],
        |tx| {
            each_constraint(tx, |table, constraint| {
                (constraint.columns.iter().enumerate())
                    .map(|(position, idx)| {
                        vec![
                            text(DATABASE),
                            text(PUBLIC),
                            text(constraint.name),
                            text(DATABASE),
                            text(PUBLIC),
                            text(&table.name),
                            text(column_name(table, *idx)),
                            attnum(position),
                            match constraint.foreign_key {
                                Some(_) => attnum(position),
                                None => NULL,
                            },
                        ]
                    })
                    .collect()
            })
        },
    ),
    information(
        13006,
        "constraint_column_usage",
        &[
            ("table_catalog", NAME),
            ("table_schema", NAME),
            ("table_name", NAME),
            ("column_name", NAME),
            ("constraint_catalog", NAME),
            ("constraint_schema", NAME),
            ("constraint_name", NAME),
        ],
        |tx| {
            each_constraint(tx, |table, constraint| {
                // For a foreign key, the columns that it refers to.
                let (table, columns) = match &constraint.foreign_key {
                    Some((_, Some((parent, key)))) => (*parent, key.columns),
                    _ => (table, constraint.columns),
                };
                (columns.iter())
                    .map(|idx| {
                        vec![
                            text(DATABASE),
                            text(PUBLIC),
                            text(&table.name),
                            text(column_name(table, *idx)),
                            text(DATABASE),
                            text(PUBLIC),
                            text(constraint.name),
                        ]
                    })
                    .collect()
            })
        },
    ),
    information(
        13007,
        "referential_constraints",
        &[
            ("constraint_catalog", NAME),
            ("constraint_schema", NAME),
            ("constraint_name", NAME),
            ("unique_constraint_catalog", NAME),
            ("unique_constraint_schema", NAME),
            ("unique_constraint_name", NAME),
            ("match_option", TEXT),
            ("update_rule", TEXT),
            ("delete_rule", TEXT),
        ],
        |tx| {
            each_constraint(tx, |_, constraint| {
                let Some((fk, Some((_, key)))) = &constraint.foreign_key else {
                    return Vec::new();
                };
                vec![vec![
                    text(DATABASE),
                    text(PUBLIC),
                    text(constraint.name),
                    text(DATABASE),
                    text(PUBLIC),
                    text(&key.name),
                    text("NONE"),
                    text(fk.on_update.as_str()),
                    text(fk.on_delete.as_str()),
                ]]
            })
        },
    ),
    information(
        13009,
        "sequences",
        &[
            ("sequence_catalog", NAME),
            ("sequence_schema", NAME),
            ("sequence_name", NAME),
            ("data_type", TEXT),
            ("numeric_precision", INT),
            ("numeric_precision_radix", INT),
            ("numeric_scale", INT),
            ("start_value", TEXT),
            ("minimum_value", TEXT),
            ("maximum_value", TEXT),
            ("increment", TEXT),
            ("cycle_option", TEXT),
        ],
        |tx| {
            // As in PostgreSQL, those of identity columns are left out.
            let mut all = list_sequences(tx)?;
            all.retain(|s| !s.sequence.kind.is_identity());
            let rows = all.iter().map(|Listed { sequence, .. }| {
                let options = &sequence.options;
                vec![
                    text(DATABASE),
                    text(PUBLIC),
                    text(&sequence.name),
                    text(options.data_type.as_str()),
                    int(options.data_type.bits()),
                    int(2),
                    int(0),
                    text(options.start.to_string()),
                    text(options.min.to_string()),
                    text(options.max.to_string()),
                    text(options.increment.to_string()),
                    yes_no(options.cycle),
                ]
            });
            Ok(rows.collect())
        },
    ),
    information(
        13008,
        "views",
        &[
            ("table_catalog", NAME),
            ("table_schema", NAME),
            ("table_name", NAME),
            ("view_definition", TEXT),
            ("check_option", TEXT),
            ("is_updatable", TEXT),
            ("is_insertable_into", TEXT),
        ],
        |_| {
            let views = TABLES.iter().filter(|t| t.kind == VIEW);
            Ok(views
                .map(|t| {
                    vec![
                        text(DATABASE),
                        text(t.schema),
                        text(t.name),
                        NULL,
                        text("NONE"),
                        yes_no(false),
                        yes_no(false),
                    ]
                })
                .collect())
        },
    ),
];

/// Clients recognize array types by these.
const ARRAY_FUNCTIONS: [(i64, &str); 4] = [
    (750, "array_in"),
    (751, "array_out"),
    (2400, "array_recv"),
    (2401, "array_send"),
];

/// How indexes order the types that they can have. PostgreSQL has no fixed OIDs for the last two.
const OPERATOR_CLASSES: [(i64, &str, DataType); 8] = [
    (3124, "int8_ops", INT),
    (3123, "float8_ops", FLOAT),
    (3126, "text_ops", TEXT),
    (3122, "date_ops", DataType::Date),
    (3128, "timestamp_ops", DataType::Timestamp),
    (3127, "timestamptz_ops", DataType::TimestampTz),
    (10001, "bool_ops", BOOL),
    (10002, "time_ops", DataType::Time),
];

const ARRAY_OPS_OID: i64 = 10003;
const ANYARRAY_OID: i64 = 2277;

fn type_rows() -> Rows {
    let mut rows = Vec::new();
    for t in TYPES {
        for is_array in [false, true] {
            if is_array && t.array == 0 {
                continue;
            }
            let functions = match is_array {
                true => ARRAY_FUNCTIONS.map(|(oid, _)| int(oid)),
                false => [0; 4].map(int),
            };
            let [input, output, receive, send] = functions;
            let oid = if is_array { t.array } else { t.oid };
            let kind = if t.name == "unknown" { "p" } else { "b" };
            let align = match (is_array, t.align) {
                (false, align) => align,
                (true, "d") => "d",
                (true, _) => "i",
            };
            let collation = match t.oid {
                19 => 950,
                25 | 1042 | 1043 => 100,
                _ => 0,
            };
            rows.push(vec![
                int(oid),
                text(type_name(oid)),
                int(11),
                int(OWNER_OID),
                int(if is_array { -1 } else { t.len }),
                bool(!is_array && t.by_value),
                text(kind),
                text(if is_array { "A" } else { t.category }),
                bool(!is_array && t.preferred),
                bool(true),
                text(","),
                int(0),
                int(0),
                int(match (is_array, t.oid) {
                    (true, element) => element,
                    // A name can be subscripted in PostgreSQL.
                    (false, 19) => 18,
                    (false, 22) => 21,
                    (false, _) => 0,
                }),
                int(if is_array { 0 } else { t.array }),
                input,
                output,
                receive,
                send,
                int(0),
                int(0),
                int(0),
                text(align),
                text(if is_array { "x" } else { t.storage }),
                bool(false),
                int(0),
                int(-1),
                int(0),
                int(collation),
                NULL,
                NULL,
                NULL,
            ]);
        }
    }
    rows
}

/// What differs between the rows of `pg_class`.
struct Class<'a> {
    oid: i64,
    name: &'a str,
    schema: i64,
    access_method: i64,
    kind: &'a str,
    columns: usize,
    indexed: bool,
    /// The number of rows, with -1 if it is not known.
    rows: f64,
}

impl Class<'_> {
    fn into_row(self) -> Vec<Value> {
        vec![
            int(self.oid),
            text(self.name),
            int(self.schema),
            int(0),
            int(0),
            int(OWNER_OID),
            int(self.access_method),
            int(self.oid),
            int(0),
            int(0),
            Value::Float64(self.rows),
            int(0),
            int(0),
            bool(self.indexed),
            bool(false),
            text("p"),
            text(self.kind),
            count(self.columns),
            int(0),
            bool(false),
            bool(false),
            bool(false),
            bool(false),
            bool(false),
            bool(true),
            text(if self.kind == TABLE { "d" } else { "n" }),
            bool(false),
            NULL,
            NULL,
            NULL,
        ]
    }
}

fn schema_oid(name: &str) -> i64 {
    let found = SCHEMAS.iter().find(|(_, n)| *n == name);
    found.map_or(0, |(oid, _)| *oid)
}

fn class_rows(tx: &mut Transaction) -> Result<Rows> {
    let mut rows = Vec::new();
    for table in Catalog::list_tables(tx)? {
        let indexes = indexes(&table);
        rows.push(
            Class {
                oid: table_oid(&table),
                name: &table.name,
                schema: schema_oid(PUBLIC),
                access_method: HEAP_OID,
                kind: TABLE,
                columns: table.visible_column_count(),
                indexed: !indexes.is_empty(),
                rows: -1.0,
            }
            .into_row(),
        );
        for index in &indexes {
            rows.push(
                Class {
                    oid: index.oid,
                    name: &index.name,
                    schema: schema_oid(PUBLIC),
                    access_method: BTREE_OID,
                    kind: "i",
                    columns: index.columns.len(),
                    indexed: false,
                    rows: -1.0,
                }
                .into_row(),
            );
        }
    }
    for listed in list_sequences(tx)? {
        rows.push(
            Class {
                oid: listed.oid(),
                name: &listed.sequence.name,
                schema: schema_oid(PUBLIC),
                access_method: 0,
                kind: "S",
                columns: SEQUENCE_COLUMNS.len(),
                indexed: false,
                rows: 1.0,
            }
            .into_row(),
        );
    }
    rows.extend(TABLES.iter().map(|table| {
        Class {
            oid: table.oid,
            name: table.name,
            schema: schema_oid(table.schema),
            access_method: if table.kind == TABLE { HEAP_OID } else { 0 },
            kind: table.kind,
            columns: table.columns.len(),
            indexed: false,
            rows: -1.0,
        }
        .into_row()
    }));
    Ok(rows)
}

/// What `SELECT * FROM sequence` returns, with the functions that compute it.
pub(crate) const SEQUENCE_COLUMNS: [(&str, &str, DataType); 3] = [
    ("last_value", "SEQUENCE_LAST_VALUE", INT),
    ("log_cnt", "SEQUENCE_LOG_CNT", INT),
    ("is_called", "SEQUENCE_IS_CALLED", BOOL),
];

/// The position of `attidentity` in the rows of `pg_attribute`.
const ATTIDENTITY: usize = 14;

fn attribute_row(
    relation: i64,
    idx: usize,
    name: &str,
    data_type: DataType,
    (not_null, has_default): (bool, bool),
) -> Vec<Value> {
    let element = data_type.element();
    let info = find_type(oid_of(data_type)).map(|(t, _)| t);
    let (align, storage) = match (info, element) {
        (Some(t), None) => (t.align, t.storage),
        (Some(t), Some(_)) if t.align == "d" => ("d", "x"),
        _ => ("i", "x"),
    };
    vec![
        int(relation),
        text(name),
        int(oid_of(data_type)),
        int(i64::from(data_type.pg_type_len())),
        attnum(idx),
        int(-1),
        int(i64::from(element.is_some())),
        bool(element.is_none() && info.is_some_and(|t| t.by_value)),
        text(align),
        text(storage),
        text(""),
        bool(not_null),
        bool(has_default),
        bool(false),
        text(""),
        text(""),
        bool(false),
        bool(true),
        int(0),
        int(-1),
        int(collation(data_type)),
        NULL,
        NULL,
        NULL,
    ]
}

fn attribute_rows(tx: &mut Transaction) -> Result<Rows> {
    let mut rows = Vec::new();
    for table in Catalog::list_tables(tx)? {
        tx.check_cancelled()?;
        let oid = table_oid(&table);
        for (idx, column) in visible_columns(&table).iter().enumerate() {
            let flags = (!column.nullable, default_text(column).is_some());
            let mut row = attribute_row(oid, idx, &column.name, column.data_type, flags);
            let kind = column.sequence.as_ref().map(|s| s.kind);
            if let Some(slot) = row.get_mut(ATTIDENTITY) {
                *slot = text(match kind {
                    Some(SequenceKind::Always) => "a",
                    Some(SequenceKind::ByDefault) => "d",
                    _ => "",
                });
            }
            rows.push(row);
        }
        for index in indexes(&table) {
            for (position, idx) in index.columns.iter().enumerate() {
                if let Some(column) = table.columns.get(*idx) {
                    let (name, data_type) = (&column.name, column.data_type);
                    rows.push(attribute_row(
                        index.oid,
                        position,
                        name,
                        data_type,
                        (false, false),
                    ));
                }
            }
        }
    }
    for listed in list_sequences(tx)? {
        for (idx, (name, _, data_type)) in SEQUENCE_COLUMNS.iter().enumerate() {
            let flags = (true, false);
            rows.push(attribute_row(listed.oid(), idx, name, *data_type, flags));
        }
    }
    for table in TABLES {
        for (idx, (name, data_type)) in table.columns.iter().enumerate() {
            rows.push(attribute_row(
                table.oid,
                idx,
                name,
                *data_type,
                (false, false),
            ));
        }
    }
    Ok(rows)
}

/// Makes a row for each index of the user's tables.
fn each_index(
    tx: &mut Transaction,
    row: impl Fn(&TableSchema, &Index) -> Vec<Value>,
) -> Result<Rows> {
    let tables = Catalog::list_tables(tx)?;
    let rows = tables.iter().flat_map(|table| {
        let rows = indexes(table).iter().map(|i| row(table, i)).collect();
        <Rows as IntoIterator>::into_iter(rows)
    });
    Ok(rows.collect())
}

/// A constraint in the information schema.
struct Constraint<'a> {
    name: &'a str,
    kind: &'static str,
    columns: &'a [usize],
    /// Set for a foreign key, with the table and key that it refers to.
    foreign_key: Option<(&'a ForeignKey, Option<(&'a TableSchema, Index<'a>)>)>,
}

/// Makes rows for each constraint of the user's tables.
fn each_constraint(
    tx: &mut Transaction,
    rows: impl Fn(&TableSchema, &Constraint) -> Rows,
) -> Result<Rows> {
    let tables = Catalog::list_tables(tx)?;
    let mut all = Vec::new();
    for table in &tables {
        for index in indexes(table).iter().filter(|i| i.constraint) {
            let constraint = Constraint {
                name: &index.name,
                kind: if index.primary {
                    "PRIMARY KEY"
                } else {
                    "UNIQUE"
                },
                columns: index.columns,
                foreign_key: None,
            };
            all.extend(rows(table, &constraint));
        }
        for fk in &table.foreign_keys {
            let constraint = Constraint {
                name: &fk.name,
                kind: "FOREIGN KEY",
                columns: &fk.columns,
                foreign_key: Some((fk, referenced(&tables, fk))),
            };
            all.extend(rows(table, &constraint));
        }
    }
    Ok(all)
}

fn sequence_rows(tx: &mut Transaction) -> Result<Rows> {
    let all = list_sequences(tx)?;
    let rows = all.iter().map(|listed| {
        let options = &listed.sequence.options;
        vec![
            int(listed.oid()),
            int(sequence_type(&listed.sequence)),
            int(options.start),
            int(options.increment),
            int(options.max),
            int(options.min),
            int(options.cache),
            bool(options.cycle),
        ]
    });
    Ok(rows.collect())
}

/// The OID of the type of a sequence.
fn sequence_type(sequence: &Sequence) -> i64 {
    type_oid(sequence.options.data_type.as_str()).unwrap_or(0)
}

/// Defaults have no identity of their own, so their OID is made up.
fn default_oid(table: i64, idx: usize) -> i64 {
    let number = i64::try_from(idx).unwrap_or(0);
    (1 << 31) + ((table * 1024 + number) & 0x7fff_ffff)
}

/// Only what is about sequences: the columns that they go with, and the defaults that use them.
fn depend_rows(tx: &mut Transaction) -> Result<Rows> {
    const PG_CLASS: i64 = 1259;
    const PG_ATTRDEF: i64 = 2604;
    let row = |(class, object): (i64, i64), (table, column): (i64, Value), kind: &str| {
        vec![
            int(class),
            int(object),
            int(0),
            int(PG_CLASS),
            int(table),
            column,
            text(kind),
        ]
    };
    let mut rows = Vec::new();
    let sequences = list_sequences(tx)?;
    for listed in &sequences {
        if let Some((table, idx)) = listed.owner {
            let is_identity = listed.sequence.kind.is_identity();
            let kind = if is_identity { "i" } else { "a" };
            rows.push(row((PG_CLASS, listed.oid()), (table, attnum(idx)), kind));
        }
    }
    for table in Catalog::list_tables(tx)? {
        for (idx, column) in visible_columns(&table).iter().enumerate() {
            let own = (column.sequence.as_ref()).filter(|s| !s.kind.is_identity());
            let name = own.map(|s| &s.name).or(column.default_sequence.as_ref());
            let used = sequences.iter().find(|s| Some(&s.sequence.name) == name);
            if let Some(used) = used {
                let default = (PG_ATTRDEF, default_oid(table_oid(&table), idx));
                rows.push(row(default, (used.oid(), int(0)), "n"));
            }
        }
    }
    Ok(rows)
}

/// The numbers of the columns that an index has.
fn key_columns(index: &Index) -> Result<Value> {
    array(INT, index.columns.iter().map(|idx| attnum(*idx)).collect())
}

fn index_rows(tx: &mut Transaction) -> Result<Rows> {
    let mut rows = Vec::new();
    for table in Catalog::list_tables(tx)? {
        for index in indexes(&table) {
            let types = || {
                let columns = index.columns.iter();
                columns.filter_map(|idx| table.columns.get(*idx).map(|c| c.data_type))
            };
            let class = |data_type| {
                let found = OPERATOR_CLASSES.iter().find(|(_, _, ty)| *ty == data_type);
                int(match (found, data_type.element()) {
                    (Some((oid, ..)), _) => *oid,
                    (None, Some(_)) => ARRAY_OPS_OID,
                    (None, None) => 0,
                })
            };
            rows.push(vec![
                int(index.oid),
                int(table_oid(&table)),
                count(index.columns.len()),
                count(index.columns.len()),
                bool(index.unique),
                bool(false),
                bool(index.primary),
                bool(false),
                bool(true),
                bool(false),
                bool(true),
                bool(false),
                bool(true),
                bool(true),
                bool(false),
                key_columns(&index)?,
                array(OID, types().map(|ty| int(collation(ty))).collect())?,
                array(OID, types().map(class).collect())?,
                text(vec!["0"; index.columns.len()].join(" ")),
                NULL,
                NULL,
            ]);
        }
    }
    Ok(rows)
}

fn constraint_rows(tx: &mut Transaction) -> Result<Rows> {
    let mut rows = Vec::new();
    let tables = Catalog::list_tables(tx)?;
    let numbers = |columns: &[usize]| array(INT, columns.iter().map(|idx| attnum(*idx)).collect());
    for table in &tables {
        for fk in &table.foreign_keys {
            let Some((parent, key)) = referenced(&tables, fk) else {
                continue;
            };
            rows.push(vec![
                int(object_oid(fk.id)),
                text(&fk.name),
                int(schema_oid(PUBLIC)),
                text("f"),
                bool(fk.deferrable),
                bool(fk.deferred),
                bool(true),
                int(table_oid(table)),
                int(0),
                int(key.oid),
                int(0),
                int(table_oid(parent)),
                text(fk.on_update.letter()),
                text(fk.on_delete.letter()),
                text("s"),
                bool(true),
                int(0),
                bool(true),
                numbers(&fk.columns)?,
                numbers(key.columns)?,
                NULL,
            ]);
        }
    }
    for table in tables {
        for index in indexes(&table).iter().filter(|i| i.constraint) {
            rows.push(vec![
                int(index.oid),
                text(&index.name),
                int(schema_oid(PUBLIC)),
                text(if index.primary { "p" } else { "u" }),
                bool(false),
                bool(false),
                bool(true),
                int(table_oid(&table)),
                int(0),
                int(index.oid),
                int(0),
                int(0),
                text(" "),
                text(" "),
                text(" "),
                bool(true),
                int(0),
                bool(true),
                key_columns(index)?,
                NULL,
                NULL,
            ]);
        }
    }
    Ok(rows)
}

fn column_rows(tx: &mut Transaction) -> Result<Rows> {
    struct Column<'a> {
        schema: &'a str,
        table: &'a str,
        name: &'a str,
        data_type: DataType,
        idx: usize,
        default: Option<String>,
        nullable: bool,
        writable: bool,
        identity: Option<SequenceKind>,
    }
    let row = |c: Column| {
        let oid = oid_of(c.data_type);
        let is_array = c.data_type.element().is_some();
        let (precision, scale) = match c.data_type {
            INT => (int(64), int(0)),
            FLOAT => (int(53), NULL),
            _ => (NULL, NULL),
        };
        let radix = if precision.is_null() { NULL } else { int(2) };
        vec![
            text(DATABASE),
            text(c.schema),
            text(c.table),
            text(c.name),
            attnum(c.idx),
            optional(c.default),
            yes_no(c.nullable),
            text(if is_array {
                "ARRAY".into()
            } else {
                format_type(oid)
            }),
            NULL,
            if c.data_type == TEXT {
                int(1 << 30)
            } else {
                NULL
            },
            precision,
            radix,
            scale,
            match c.data_type {
                DataType::Date => int(0),
                ty if ty.is_datetime() => int(6),
                _ => NULL,
            },
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            text(DATABASE),
            text(PG_CATALOG),
            text(type_name(oid)),
            text((c.idx.saturating_add(1)).to_string()),
            yes_no(c.identity.is_some()),
            match c.identity {
                Some(SequenceKind::Always) => text("ALWAYS"),
                Some(_) => text("BY DEFAULT"),
                None => NULL,
            },
            text("NEVER"),
            NULL,
            yes_no(c.writable),
        ]
    };
    let mut rows = Vec::new();
    for table in Catalog::list_tables(tx)? {
        for (idx, column) in visible_columns(&table).iter().enumerate() {
            rows.push(row(Column {
                schema: PUBLIC,
                table: &table.name,
                name: &column.name,
                data_type: column.data_type,
                idx,
                default: default_text(column),
                nullable: column.nullable,
                writable: true,
                identity: (column.sequence.as_ref())
                    .map(|s| s.kind)
                    .filter(|kind| kind.is_identity()),
            }));
        }
    }
    for table in TABLES {
        for (idx, (name, data_type)) in table.columns.iter().enumerate() {
            rows.push(row(Column {
                schema: table.schema,
                table: table.name,
                name,
                data_type: *data_type,
                idx,
                default: None,
                nullable: true,
                writable: false,
                identity: None,
            }));
        }
    }
    Ok(rows)
}

fn index_definition(table: &TableSchema, index: &Index) -> String {
    format!(
        "CREATE {}INDEX {} ON public.{} USING btree ({})",
        if index.unique { "UNIQUE " } else { "" },
        quote_ident(&index.name),
        quote_ident(&table.name),
        column_list(table, index)
    )
}

fn column_list(table: &TableSchema, index: &Index) -> String {
    names(table, index.columns)
}

fn names(table: &TableSchema, columns: &[usize]) -> String {
    let names = columns.iter().map(|i| quote_ident(column_name(table, *i)));
    names.collect::<Vec<_>>().join(", ")
}

// ---------------------------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------------------------

/// PostgreSQL's number for the encoding.
const UTF8: i64 = 6;

struct Function {
    name: &'static str,
    /// How many of `args` are required.
    required: usize,
    args: &'static [DataType],
    returns: DataType,
}

const fn function(
    name: &'static str,
    required: usize,
    args: &'static [DataType],
    returns: DataType,
) -> Function {
    Function {
        name,
        required,
        args,
        returns,
    }
}

const REGCLASS: DataType = DataType::Reg(RegKind::Class);
const REGTYPE: DataType = DataType::Reg(RegKind::Type);
const REGNAMESPACE: DataType = DataType::Reg(RegKind::Namespace);

const FUNCTIONS: &[Function] = &[
    function("CURRENT_SCHEMAS", 1, &[BOOL], NAMES),
    function("FORMAT_TYPE", 2, &[OID, INT], TEXT),
    function("PG_TABLE_IS_VISIBLE", 1, &[OID], BOOL),
    function("PG_TYPE_IS_VISIBLE", 1, &[OID], BOOL),
    function("PG_COLLATION_IS_VISIBLE", 1, &[OID], BOOL),
    function("TO_REGCLASS", 1, &[TEXT], REGCLASS),
    function("TO_REGTYPE", 1, &[TEXT], REGTYPE),
    function("TO_REGNAMESPACE", 1, &[TEXT], REGNAMESPACE),
    function("PG_GET_EXPR", 2, &[TEXT, OID, BOOL], TEXT),
    function("PG_GET_INDEXDEF", 1, &[OID, INT, BOOL], TEXT),
    function("PG_GET_CONSTRAINTDEF", 1, &[OID, BOOL], TEXT),
    function("PG_GET_USERBYID", 1, &[OID], NAME),
    function("PG_GET_SERIAL_SEQUENCE", 2, &[TEXT, TEXT], TEXT),
    function("NEXTVAL", 1, &[TEXT], INT),
    function("CURRVAL", 1, &[TEXT], INT),
    function("LASTVAL", 0, &[], INT),
    function("SETVAL", 2, &[TEXT, INT, BOOL], INT),
    function("SEQUENCE_LAST_VALUE", 1, &[OID], INT),
    function("SEQUENCE_LOG_CNT", 1, &[OID], INT),
    function("SEQUENCE_IS_CALLED", 1, &[OID], BOOL),
    function("PG_ENCODING_TO_CHAR", 1, &[INT], NAME),
    function("OBJ_DESCRIPTION", 1, &[OID, NAME], TEXT),
    function("COL_DESCRIPTION", 2, &[OID, INT], TEXT),
    function("SHOBJ_DESCRIPTION", 2, &[OID, NAME], TEXT),
    function("QUOTE_IDENT", 1, &[TEXT], TEXT),
    function("PG_RELATION_IS_PUBLISHABLE", 1, &[OID], BOOL),
    function("PG_GET_STATISTICSOBJDEF_COLUMNS", 1, &[OID], TEXT),
    function("PG_GET_VIEWDEF", 1, &[OID, BOOL], TEXT),
    function("PG_TABLE_SIZE", 1, &[OID], INT),
    function("PG_DATABASE_SIZE", 1, &[NAME], INT),
    function("PG_SIZE_PRETTY", 1, &[INT], TEXT),
    function("HAS_DATABASE_PRIVILEGE", 2, &[NAME, TEXT], BOOL),
    function("CURRENT_SETTING", 1, &[TEXT, BOOL], TEXT),
    function("SET_CONFIG", 3, &[TEXT, TEXT, BOOL], TEXT),
    function("REGCLASSOUT", 1, &[OID], TEXT),
    function("REGTYPEOUT", 1, &[OID], TEXT),
    function("REGNAMESPACEOUT", 1, &[OID], TEXT),
];

fn find_function(name: &str) -> Option<&'static Function> {
    FUNCTIONS.iter().find(|f| f.name == name)
}

/// Returns the type of the result of a function, or `None` if there is none by this name.
pub(crate) fn function_type(name: &str) -> Option<DataType> {
    find_function(name).map(|f| f.returns)
}

/// Returns the type that a parameter gets as an argument of a function.
pub(crate) fn argument_type(name: &str, idx: usize) -> DataType {
    let args = find_function(name).map_or(&[][..], |f| f.args);
    args.get(idx).copied().unwrap_or(TEXT)
}

/// The function that turns OIDs of this kind into names.
pub(crate) const fn output_function(kind: RegKind) -> &'static str {
    match kind {
        RegKind::Class => "REGCLASSOUT",
        RegKind::Type => "REGTYPEOUT",
        RegKind::Namespace => "REGNAMESPACEOUT",
    }
}

/// Calls a function. Returns `None` if there is none by this name.
pub(crate) fn call(
    name: &str,
    args: &[Value],
    tx: Option<&mut Transaction>,
) -> Option<Result<Value>> {
    let function = find_function(name)?;
    if args.len() < function.required || args.len() > function.args.len() {
        return Some(Err(SqlError::Parse(format!(
            "wrong number of arguments for {}",
            name.to_ascii_lowercase()
        ))));
    }
    Some(call_checked(function, args, tx))
}

/// The catalog of tables cannot be read where there is no transaction, such as in `DEFAULT`.
fn need_tx(tx: Option<&mut Transaction>) -> Result<&mut Transaction> {
    tx.ok_or_else(|| {
        SqlError::Unsupported(
            "looking up tables is not supported in DEFAULT, RETURNING and ON CONFLICT".into(),
        )
    })
}

fn call_checked(
    function: &Function,
    args: &[Value],
    tx: Option<&mut Transaction>,
) -> Result<Value> {
    // A missing or unknown type modifier does not matter.
    let strict = match function.name {
        "FORMAT_TYPE" => 1,
        "SET_CONFIG" => 2,
        _ => args.len(),
    };
    if args.iter().take(strict).any(Value::is_null) {
        return Ok(NULL);
    }
    let mut values = Vec::with_capacity(args.len());
    for (arg, data_type) in args.iter().zip(function.args) {
        values.push(arg.cast_to(*data_type)?);
    }
    let text_at = |idx: usize| match values.get(idx) {
        Some(Value::Text(s)) => s.as_str(),
        _ => "",
    };
    let int_at = |idx: usize| match values.get(idx) {
        Some(Value::Int64(n)) => *n,
        _ => 0,
    };
    let is_true = |idx: usize| matches!(values.get(idx), Some(Value::Boolean(true)));
    let oid = int_at(0);
    Ok(match function.name {
        "CURRENT_SCHEMAS" => {
            let implicit = is_true(0).then(|| text(PG_CATALOG));
            array(NAME, implicit.into_iter().chain([text(PUBLIC)]).collect())?
        }
        "FORMAT_TYPE" => text(format_type(oid)),
        "PG_TABLE_IS_VISIBLE" => {
            let tx = need_tx(tx)?;
            match TABLES.iter().find(|t| t.oid == oid) {
                Some(table) => {
                    let hidden = Catalog::get_table(tx, table.name)?.is_some();
                    bool(table.schema == PG_CATALOG && !hidden)
                }
                None => user_relation(tx, oid)?.map_or(NULL, |_| bool(true)),
            }
        }
        "PG_TYPE_IS_VISIBLE" => find_type(oid).map_or(NULL, |_| bool(true)),
        "PG_COLLATION_IS_VISIBLE" => match oid {
            100 | 950 => bool(true),
            _ => NULL,
        },
        "TO_REGCLASS" => found_or_null(find_object(RegKind::Class, text_at(0), tx))?,
        "TO_REGTYPE" => found_or_null(find_object(RegKind::Type, text_at(0), tx))?,
        "TO_REGNAMESPACE" => found_or_null(find_object(RegKind::Namespace, text_at(0), tx))?,
        "PG_GET_EXPR" => text(text_at(0)),
        "PG_GET_INDEXDEF" => find_index(need_tx(tx)?, oid, |table, index| {
            match usize::try_from(int_at(1)) {
                Ok(0) => text(index_definition(table, index)),
                Ok(number) => (index.columns.get(number - 1))
                    .map_or_else(|| text(""), |i| text(quote_ident(column_name(table, *i)))),
                Err(_) => text(""),
            }
        })?,
        "PG_GET_CONSTRAINTDEF" => constraint_definition(need_tx(tx)?, oid)?,
        "PG_GET_SERIAL_SEQUENCE" => {
            let tx = need_tx(tx)?;
            let (schema, name) = split_name(text_at(0))?;
            let Relation::User(table) = resolve(tx, schema.as_deref(), &name)? else {
                return Ok(NULL);
            };
            let idx = (table.column_index(text_at(1)))
                .ok_or_else(|| SqlError::UndefinedColumn(text_at(1).into()))?;
            let owner = Some((table_oid(&table), idx));
            let mut all = list_sequences(tx)?.into_iter();
            all.find(|s| s.owner == owner).map_or(NULL, |found| {
                text(format!("{PUBLIC}.{}", quote_ident(&found.sequence.name)))
            })
        }
        "NEXTVAL" => {
            let tx = need_tx(tx)?;
            let sequence = named_sequence(tx, text_at(0))?;
            int(tx.next_number(&sequence)?)
        }
        "CURRVAL" => {
            let tx = need_tx(tx)?;
            let sequence = named_sequence(tx, text_at(0))?;
            int(tx.session_numbers().current(&sequence)?)
        }
        "LASTVAL" => int(need_tx(tx)?.session_numbers().last()?),
        "SETVAL" => {
            let tx = need_tx(tx)?;
            let sequence = named_sequence(tx, text_at(0))?;
            let number = int_at(1);
            let (min, max) = (sequence.options.min, sequence.options.max);
            if number < min || number > max {
                return Err(SqlError::out_of_range(format!(
                    "setval: value {number} is out of bounds for sequence \"{}\" ({min}..{max})",
                    sequence.name
                )));
            }
            tx.set_number(&sequence, number, values.len() < 3 || is_true(2))?;
            int(number)
        }
        "SEQUENCE_LAST_VALUE" | "SEQUENCE_LOG_CNT" | "SEQUENCE_IS_CALLED" => {
            let tx = need_tx(tx)?;
            let sequence = named_sequence(tx, &oid.to_string())?;
            let position = tx.sequence_position(&sequence)?;
            match function.name {
                "SEQUENCE_LAST_VALUE" => int(position.last),
                "SEQUENCE_LOG_CNT" => int(position.reserved),
                _ => bool(position.is_called),
            }
        }
        "PG_GET_USERBYID" => text(match oid {
            OWNER_OID => OWNER.into(),
            _ => format!("unknown (OID={oid})"),
        }),
        "PG_ENCODING_TO_CHAR" => text(if oid == UTF8 { "UTF8" } else { "" }),
        "QUOTE_IDENT" => text(quote_ident(text_at(0))),
        // There are no publications that a table could be part of.
        "PG_RELATION_IS_PUBLISHABLE" => bool(false),
        "PG_SIZE_PRETTY" => text(pretty_size(oid)),
        // Users have no privileges of their own: whoever is let in may do everything.
        "HAS_DATABASE_PRIVILEGE" if text_at(0) == DATABASE => bool(true),
        "HAS_DATABASE_PRIVILEGE" => {
            return Err(SqlError::Other {
                sqlstate: "3D000",
                msg: format!("database \"{}\" does not exist", text_at(0)),
            });
        }
        "CURRENT_SETTING" => match current_setting(text_at(0), need_tx(tx)?) {
            Err(SqlError::UndefinedParameter(_)) if is_true(1) => NULL,
            value => text(value?),
        },
        "SET_CONFIG" => set_config(text_at(0), values.get(1).unwrap_or(&NULL))?,
        "REGCLASSOUT" => text(relation_name(need_tx(tx)?, oid)?),
        "REGTYPEOUT" => text(match find_type(oid) {
            None if oid != 0 => oid.to_string(),
            _ => format_type(oid),
        }),
        "REGNAMESPACEOUT" => text(match SCHEMAS.iter().find(|(known, _)| *known == oid) {
            Some((_, name)) => (*name).into(),
            None if oid == 0 => "-".into(),
            None => oid.to_string(),
        }),
        // There are no comments and statistics objects, and it is not known how much
        // space a table takes or how a view is defined.
        _ => NULL,
    })
}

/// Finds a sequence by its name, or by its OID as text, which a cast to `regclass` makes of it.
pub(crate) fn named_sequence(tx: &mut Transaction, name: &str) -> Result<Sequence> {
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
        let mut all = list_sequences(tx)?.into_iter();
        let found = all.find(|s| s.oid().to_string() == name);
        return match (found, name.parse()) {
            (Some(found), _) => Ok(found.sequence),
            (None, Ok(oid)) if user_relation(tx, oid)?.is_some() => {
                Err(wrong_kind(&relation_name(tx, oid)?, "sequence"))
            }
            _ => Err(SqlError::UndefinedTable(name.into())),
        };
    }
    let (schema, relation) = split_name(name)?;
    if schema.is_some_and(|s| s != PUBLIC) {
        return Err(SqlError::UndefinedTable(name.into()));
    }
    match Catalog::find_sequence(tx, &relation)? {
        Some(sequence) => Ok(sequence),
        None => Err(no_sequence(tx, &relation)),
    }
}

/// The query that stands for a sequence in `FROM`.
pub(crate) fn sequence_query(sequence: &Sequence) -> SelectStmt {
    let columns = SEQUENCE_COLUMNS.map(|(name, function, _)| SelectItem::Expr {
        expr: Expr::Function {
            name: function.into(),
            args: vec![Expr::Literal(int(object_oid(sequence.id)))],
            distinct: false,
            wildcard: false,
            order_by: Vec::new(),
        },
        alias: Some(name.into()),
    });
    SelectStmt {
        projection: columns.into(),
        ..empty_select()
    }
}

fn constraint_definition(tx: &mut Transaction, oid: i64) -> Result<Value> {
    let tables = Catalog::list_tables(tx)?;
    for table in &tables {
        if let Some(fk) = (table.foreign_keys.iter()).find(|fk| object_oid(fk.id) == oid) {
            return Ok(text(foreign_key_definition(&tables, table, fk)));
        }
    }
    find_index(tx, oid, |table, index| {
        let kind = if index.primary {
            "PRIMARY KEY"
        } else {
            "UNIQUE"
        };
        match index.constraint {
            true => text(format!("{kind} ({})", column_list(table, index))),
            false => NULL,
        }
    })
}

/// Writes a number of bytes like `pg_size_pretty`: with the largest unit that gives at least
/// 10 of them, rounded.
fn pretty_size(bytes: i64) -> String {
    let mut size = i128::from(bytes);
    let mut units = ["bytes", "kB", "MB", "GB", "TB", "PB"].iter().peekable();
    // In halves of the unit after the first step, to round only once.
    let mut half = 1;
    while let Some(unit) = units.next() {
        if units.peek().is_none() || size.abs() < 10 * 1024 * half - (half - 1) {
            let rounded = if half == 2 {
                (size + size.signum()) / 2
            } else {
                size
            };
            return format!("{rounded} {unit}");
        }
        size /= if half == 1 { 512 } else { 1024 };
        half = 2;
    }
    String::new()
}

/// Settings that clients ask for besides those they are told when they connect.
const OTHER_SETTINGS: [&str; 9] = [
    "transaction_isolation",
    "transaction_read_only",
    "default_transaction_isolation",
    "default_transaction_read_only",
    "search_path",
    "jit",
    "default_table_access_method",
    "max_identifier_length",
    WORK_MEM,
];

fn current_setting(name: &str, tx: &Transaction) -> Result<String> {
    let fixed = match name.to_ascii_lowercase().as_str() {
        "search_path" => "\"$user\", public",
        "jit" => "off",
        "default_table_access_method" => "heap",
        "max_identifier_length" => "63",
        _ => return Ok(setting(name, tx)?.1),
    };
    Ok(fixed.to_owned())
}

/// Like `SET`, which accepts most settings without effect. Those that have one are refused.
fn set_config(name: &str, value: &Value) -> Result<Value> {
    let Value::Text(text) = value else {
        return Ok(Value::Text(String::new()));
    };
    if name.eq_ignore_ascii_case("timezone") && !is_utc_setting(text) {
        return Err(SqlError::InvalidParameter(format!(
            "time zone \"{text}\" is not supported, sessions always use UTC"
        )));
    }
    let is_transaction_mode = ["transaction_isolation", "transaction_read_only"]
        .iter()
        .any(|mode| name.eq_ignore_ascii_case(mode));
    if is_transaction_mode || default_mode(name, text)?.is_some() {
        return Err(SqlError::Unsupported(format!(
            "set_config cannot change \"{name}\", use SET"
        )));
    }
    Ok(value.clone())
}

fn found_or_null(found: Result<Value>) -> Result<Value> {
    match found {
        Err(
            SqlError::UndefinedTable(_)
            | SqlError::UndefinedParameter(_)
            | SqlError::InvalidParameter(_),
        ) => Ok(NULL),
        found => found,
    }
}

/// Quotes a name if SQL would not read it as it is.
pub(crate) fn quote_ident(name: &str) -> String {
    let is_plain = (name.chars()).all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && matches!(
            tokenize(name).as_deref(),
            Ok([first, ..]) if matches!(&first.kind, TokenKind::Ident(ident) if ident == name)
        );
    match is_plain {
        true => name.into(),
        false => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// Splits `schema.name`, where each part can have quotes.
fn split_name(text: &str) -> Result<(Option<String>, String)> {
    let invalid = || SqlError::InvalidParameter(format!("invalid name syntax: \"{text}\""));
    let mut parts = Vec::new();
    let mut chars = text.trim().chars().peekable();
    loop {
        let mut part = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next().ok_or_else(invalid)? {
                    '"' if chars.next_if_eq(&'"').is_none() => break,
                    c => part.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !matches!(c, '.' | '"')) {
                part.push(c.to_ascii_lowercase());
            }
        }
        if part.is_empty() {
            return Err(invalid());
        }
        parts.push(part);
        match chars.next() {
            Some('.') => {}
            None => break,
            Some(_) => return Err(invalid()),
        }
    }
    match (parts.pop(), parts.pop(), parts.pop()) {
        (Some(name), schema, None) => Ok((schema, name)),
        _ => Err(invalid()),
    }
}

/// Finds the OID for a cast such as `'name'::regclass`. The text can also be the OID itself.
pub(crate) fn find_object(
    kind: RegKind,
    name: &str,
    tx: Option<&mut Transaction>,
) -> Result<Value> {
    if name == "-" {
        return Ok(int(0));
    }
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
        return text(name).cast_to(OID);
    }
    let undefined =
        |kind| SqlError::UndefinedParameter(format!("{kind} \"{name}\" does not exist"));
    match kind {
        RegKind::Type => type_oid(name).map(int).ok_or_else(|| undefined("type")),
        RegKind::Namespace => {
            let (None, schema) = split_name(name)? else {
                return Err(undefined("schema"));
            };
            let found = SCHEMAS.iter().find(|(_, n)| *n == schema);
            let found = found.map(|(oid, _)| int(*oid));
            found.ok_or_else(|| undefined("schema"))
        }
        RegKind::Class => {
            let tx = need_tx(tx)?;
            let (schema, relation) = split_name(name)?;
            let error = match resolve(tx, schema.as_deref(), &relation) {
                Ok(Relation::User(table)) => return Ok(int(table_oid(&table))),
                Ok(Relation::System(table)) => return Ok(int(table.oid)),
                Ok(Relation::Sequence(sequence)) => return Ok(int(object_oid(sequence.id))),
                Err(error) => error,
            };
            if matches!(error, SqlError::UndefinedTable(_)) && schema.is_none_or(|s| s == PUBLIC) {
                for table in Catalog::list_tables(tx)? {
                    let mut indexes = indexes(&table).into_iter();
                    if let Some(index) = indexes.find(|i| i.name.eq_ignore_ascii_case(&relation)) {
                        return Ok(int(index.oid));
                    }
                }
            }
            Err(error)
        }
    }
}

/// Returns the name of a table, index or sequence of the user.
fn user_relation(tx: &mut Transaction, oid: i64) -> Result<Option<String>> {
    if oid < FIRST_USER_OID {
        return Ok(None);
    }
    for table in Catalog::list_tables(tx)? {
        if table_oid(&table) == oid {
            return Ok(Some(table.name));
        }
        if let Some(index) = indexes(&table).into_iter().find(|i| i.oid == oid) {
            return Ok(Some(index.name));
        }
    }
    let mut sequences = list_sequences(tx)?.into_iter();
    Ok(sequences.find(|s| s.oid() == oid).map(|s| s.sequence.name))
}

/// Returns the name of a relation, with its schema if it cannot be found without.
fn relation_name(tx: &mut Transaction, oid: i64) -> Result<String> {
    if let Some(table) = TABLES.iter().find(|t| t.oid == oid) {
        let is_visible =
            table.schema == PG_CATALOG && Catalog::get_table(tx, table.name)?.is_none();
        return Ok(match is_visible {
            true => table.name.into(),
            false => format!("{}.{}", table.schema, table.name),
        });
    }
    Ok(match user_relation(tx, oid)? {
        Some(name) => quote_ident(&name),
        None if oid == 0 => "-".into(),
        None => oid.to_string(),
    })
}

/// Applies `describe` to the index with this OID, or returns NULL if there is none.
fn find_index(
    tx: &mut Transaction,
    oid: i64,
    describe: impl Fn(&TableSchema, &Index) -> Value,
) -> Result<Value> {
    for table in Catalog::list_tables(tx)? {
        if let Some(index) = indexes(&table).iter().find(|i| i.oid == oid) {
            return Ok(describe(&table, index));
        }
    }
    Ok(NULL)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::db::Database;
    use sable_kv::EngineOptions;

    #[test]
    fn rows_fit_their_columns() {
        let dir = std::env::temp_dir().join(format!("sable_pg_catalog_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Database::open(&dir, EngineOptions::default()).unwrap();
        db.execute(
            "CREATE TABLE t (a BIGINT PRIMARY KEY, b TEXT UNIQUE DEFAULT 'x', c DATE[]);
             CREATE INDEX i ON t (b, a)",
        )
        .unwrap();
        for table in TABLES {
            let sql = format!("SELECT * FROM {}.{}", table.schema, table.name);
            let result = db.execute(&sql).unwrap().pop().unwrap();
            let crate::exec::QueryResult::Rows { columns, rows } = result else {
                unreachable!("{sql}");
            };
            assert_eq!(columns.len(), table.columns.len(), "{sql}");
            for row in &rows {
                assert_eq!(row.len(), columns.len(), "{sql}");
                for (value, (name, data_type)) in row.iter().zip(table.columns) {
                    let found = value.data_type();
                    assert!(
                        value.is_null() || found.value_type() == data_type.value_type(),
                        "{name} in {sql} is {found}"
                    );
                }
            }
        }
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oids_are_unique_and_match_the_types() {
        let mut oids: Vec<_> = TABLES.iter().map(|t| t.oid).collect();
        oids.sort_unstable();
        oids.dedup();
        assert_eq!(oids.len(), TABLES.len());

        let mut oids: Vec<_> = type_rows().iter().map(|r| r[0].to_string()).collect();
        let count = oids.len();
        oids.sort_unstable();
        oids.dedup();
        assert_eq!(oids.len(), count);

        for ty in [
            BOOL,
            INT,
            FLOAT,
            TEXT,
            DataType::Date,
            DataType::Time,
            OID,
            NAME,
            CHAR,
        ] {
            for ty in [ty, ty.array_of().unwrap()] {
                let (info, is_array) = find_type(oid_of(ty)).unwrap();
                assert_eq!(is_array, ty.element().is_some());
                assert_eq!(type_oid(&format_type(oid_of(ty))), Some(oid_of(ty)));
                assert!(is_array || info.len == i64::from(ty.pg_type_len()));
            }
        }
    }

    #[test]
    fn names_are_split_and_quoted() {
        let split = |s| split_name(s).unwrap();
        assert_eq!(split("Users"), (None, "users".into()));
        assert_eq!(
            split("public.\"A.\"\"b\""),
            (Some("public".into()), "A.\"b".into())
        );
        for bad in ["", "a.", ".a", "\"a", "a.b.c", "a\"b\""] {
            assert!(split_name(bad).is_err(), "{bad}");
        }
        for (bytes, expected) in [
            (0, "0 bytes"),
            (10_239, "10239 bytes"),
            (10_240, "10 kB"),
            (-10_240, "-10 kB"),
            (10_752, "11 kB"),
            (10_485_247, "10239 kB"),
            (10_485_248, "10 MB"),
            (10 << 30, "10 GB"),
            (i64::MAX, "8192 PB"),
        ] {
            assert_eq!(pretty_size(bytes), expected);
        }
        assert_eq!(quote_ident("users_1"), "users_1");
        assert_eq!(quote_ident("order"), "\"order\"");
        assert_eq!(quote_ident("1a"), "\"1a\"");
        assert_eq!(quote_ident("a b"), "\"a b\"");
        assert_eq!(quote_ident(""), "\"\"");
    }
}
