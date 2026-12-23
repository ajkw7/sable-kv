//! `CREATE`, `ALTER` and `DROP SEQUENCE`, and what ties sequences to columns.
//!
//! The sequence of a `SERIAL` or `IDENTITY` column is part of the column. Once something else than
//! the column needs the one of a `SERIAL` column, it becomes a sequence of its own, which the
//! column owns and has as its default, just as in PostgreSQL.
//!
//! A statement that makes something depend on a sequence or table also writes the record of that
//! one, so that it conflicts with a transaction that drops it.

use crate::catalog::{Catalog, TableSchema, wrong_kind};
use crate::error::{Result, SqlError};
use crate::exec::{QueryResult, command, get_table_for_write, visible_column};
use crate::mvcc::Transaction;
use crate::pg_catalog;
use crate::sequence::{Sequence, SequenceKind, SequenceOptions};
use crate::sql::ast::{AlterSequence, Expr, SequenceSpec};
use crate::types::{ColumnDef, DataType, RegKind, Value};

fn dependent(msg: String) -> SqlError {
    SqlError::Other {
        sqlstate: "2BP01",
        msg,
    }
}

/// Error for a name that no sequence has.
pub(crate) fn no_sequence(tx: &mut Transaction, name: &str) -> SqlError {
    match Catalog::has_relation(tx, name) {
        Ok(true) => wrong_kind(name, "sequence"),
        Ok(false) => SqlError::UndefinedTable(name.into()),
        Err(error) => error,
    }
}

/// A sequence and where its definition is.
enum Found {
    Standalone(Sequence),
    Column(Box<TableSchema>, usize, Sequence),
}

fn find(tx: &mut Transaction, name: &str) -> Result<Option<Found>> {
    if let Some(sequence) = Catalog::get_sequence(tx, name)? {
        return Ok(Some(Found::Standalone(sequence)));
    }
    let Some((table, idx)) = Catalog::find_column_sequence(tx, name)? else {
        return Ok(None);
    };
    let table = get_table_for_write(tx, &table.name)?;
    let sequence = table.columns.get(idx).and_then(|c| c.sequence.clone());
    Ok(sequence.map(|s| Found::Column(Box::new(table), idx, s)))
}

pub(crate) fn create_sequence(
    tx: &mut Transaction,
    if_not_exists: bool,
    name: &str,
    spec: &SequenceSpec,
) -> Result<QueryResult> {
    let done = command("CREATE SEQUENCE");
    if if_not_exists && Catalog::has_relation(tx, name)? {
        return Ok(done);
    }
    let options = SequenceOptions::changed(None, spec)?;
    let name = Catalog::new_name(tx, name)?;
    pg_catalog::check_new_table(&name)?;
    let id = Catalog::alloc_index_id(tx)?;
    let mut sequence = Sequence::new(id, name, SequenceKind::Standalone, options);
    if let Some(Some((table, column))) = &spec.owner {
        sequence.owner = Some(new_owner(tx, table, column)?);
    }
    Catalog::save_sequence(tx, &sequence);
    Ok(done)
}

fn new_owner(tx: &mut Transaction, table: &str, column: &str) -> Result<(u32, String)> {
    let table = get_table_for_write(tx, table)?;
    let idx = visible_column(&table, column)?;
    Catalog::save_table(tx, &table);
    let column = table.columns.get(idx).map(|c| c.name.clone());
    Ok((table.id, column.unwrap_or_default()))
}

pub(crate) fn alter_sequence(
    tx: &mut Transaction,
    if_exists: bool,
    name: &str,
    action: &AlterSequence,
) -> Result<QueryResult> {
    let done = command("ALTER SEQUENCE");
    let Some(found) = find(tx, name)? else {
        if if_exists && !Catalog::has_relation(tx, name)? {
            return Ok(done);
        }
        return Err(no_sequence(tx, name));
    };
    match action {
        AlterSequence::Rename(name) => {
            let name = Catalog::new_name(tx, name)?;
            pg_catalog::check_new_table(&name)?;
            rename(tx, found, name)?;
        }
        AlterSequence::Change(spec) => change(tx, found, spec)?,
    }
    Ok(done)
}

fn rename(tx: &mut Transaction, found: Found, name: String) -> Result<()> {
    let mut sequence = match found {
        Found::Standalone(sequence) => sequence,
        Found::Column(mut table, idx, mut sequence) => {
            sequence.name = name;
            put_in_column(tx, &mut table, idx, sequence);
            return Ok(());
        }
    };
    for table in Catalog::list_tables(tx)? {
        if table.columns.iter().any(|c| uses(c, &sequence.name)) {
            let mut table = get_table_for_write(tx, &table.name)?;
            for column in &mut table.columns {
                if uses(column, &sequence.name) {
                    column.default_sequence = Some(name.clone());
                }
            }
            Catalog::save_table(tx, &table);
        }
    }
    Catalog::remove_sequence_record(tx, &sequence);
    sequence.name = name;
    Catalog::save_sequence(tx, &sequence);
    Ok(())
}

fn put_in_column(tx: &mut Transaction, table: &mut TableSchema, idx: usize, sequence: Sequence) {
    if let Some(column) = table.columns.get_mut(idx) {
        column.sequence = Some(sequence);
    }
    Catalog::save_table(tx, table);
}

fn change(tx: &mut Transaction, mut found: Found, spec: &SequenceSpec) -> Result<()> {
    let (Found::Standalone(sequence) | Found::Column(_, _, sequence)) = &mut found;
    if spec.owner.is_some() && sequence.kind.is_identity() {
        return Err(SqlError::Unsupported(
            "cannot change ownership of identity sequence".into(),
        ));
    }
    let options = SequenceOptions::changed(Some(sequence.options), spec)?;
    let position = tx.settle_sequence(sequence)?;
    let first = match spec.restart {
        Some(number) => number.unwrap_or(options.start),
        None => position.last,
    };
    options.check("RESTART", first)?;
    sequence.options = options;
    if spec.restart.is_some() {
        tx.delete(sequence.key());
        sequence.restart(first);
    }

    let mut sequence = match found {
        Found::Standalone(sequence) => sequence,
        Found::Column(mut table, idx, sequence) => {
            put_in_column(tx, &mut table, idx, sequence);
            if spec.owner.is_none() {
                return Ok(());
            }
            let sequence = detach(tx, &mut table, idx)?;
            Catalog::save_table(tx, &table);
            sequence
        }
    };
    if let Some(owner) = &spec.owner {
        sequence.owner = match owner {
            Some((table, column)) => Some(new_owner(tx, table, column)?),
            None => None,
        };
    }
    Catalog::save_sequence(tx, &sequence);
    Ok(())
}

/// Makes the sequence of a `SERIAL` column one of its own, which the column owns and has as its
/// default. The caller saves `table`.
pub(crate) fn detach(
    tx: &mut Transaction,
    table: &mut TableSchema,
    idx: usize,
) -> Result<Sequence> {
    let table_id = table.id;
    let column = table.columns.get_mut(idx);
    let Some((column, mut sequence)) = column.and_then(|c| {
        let sequence = c.sequence.take()?;
        Some((c, sequence))
    }) else {
        return Err(SqlError::Internal("the column has no sequence".into()));
    };
    sequence.kind = SequenceKind::Standalone;
    sequence.owner = Some((table_id, column.name.clone()));
    // Earlier versions let a table take the same name.
    if Catalog::get_table(tx, &sequence.name)?.is_some() {
        sequence.name = Catalog::new_name(tx, &format!("{}_{}", sequence.name, sequence.id))?;
    }
    column.default_sequence = Some(sequence.name.clone());
    Catalog::save_sequence(tx, &sequence);
    Ok(sequence)
}

pub(crate) fn drop_sequences(
    tx: &mut Transaction,
    if_exists: bool,
    names: &[String],
    cascade: bool,
) -> Result<QueryResult> {
    let mut found = Vec::with_capacity(names.len());
    for name in names {
        let name = name.to_ascii_lowercase();
        if found.contains(&name) {
            continue;
        }
        if Catalog::find_sequence(tx, &name)?.is_some() {
            found.push(name);
        } else if !if_exists || Catalog::has_relation(tx, &name)? {
            return Err(no_sequence(tx, &name));
        }
    }
    for name in found {
        let object = format!("sequence {name}");
        match find(tx, &name)? {
            Some(Found::Standalone(sequence)) => {
                release_defaults(tx, &name, None, |_| cascade, &object)?;
                Catalog::drop_sequence(tx, &sequence);
            }
            Some(Found::Column(mut table, idx, sequence)) => {
                let is_identity = sequence.kind.is_identity();
                if let Some(column) = table.columns.get_mut(idx) {
                    if is_identity || !cascade {
                        return Err(in_use(&object, &column.name, &table.name));
                    }
                    column.sequence = None;
                }
                tx.delete(sequence.key());
                Catalog::save_table(tx, &table);
            }
            None => {}
        }
    }
    Ok(command("DROP SEQUENCE"))
}

fn in_use(object: &str, column: &str, table: &str) -> SqlError {
    dependent(format!(
        "cannot drop {object} because column {column} of table {table} depends on it"
    ))
}

fn uses(column: &ColumnDef, sequence: &str) -> bool {
    column.default_sequence.as_deref() == Some(sequence)
}

/// Drops the defaults that use a sequence in the tables that `may_change` is true for, and fails
/// if there are any in others. `own` stands for the stored version of the same table.
fn release_defaults(
    tx: &mut Transaction,
    sequence: &str,
    own: Option<&mut TableSchema>,
    may_change: impl Fn(u32) -> bool,
    object: &str,
) -> Result<()> {
    let own_id = own.as_ref().map(|t| t.id);
    let release = |table: &mut TableSchema| {
        for column in table.columns.iter_mut().filter(|c| uses(c, sequence)) {
            if !may_change(table.id) {
                return Err(in_use(object, &column.name, &table.name));
            }
            column.default_sequence = None;
        }
        Ok(())
    };
    if let Some(table) = own {
        release(table)?;
    }
    for table in Catalog::list_tables(tx)? {
        if own_id != Some(table.id) && table.columns.iter().any(|c| uses(c, sequence)) {
            let mut table = get_table_for_write(tx, &table.name)?;
            release(&mut table)?;
            Catalog::save_table(tx, &table);
        }
    }
    Ok(())
}

/// The sequences that belong to a table, or only to one of its columns.
fn owned(tx: &mut Transaction, table: &TableSchema, column: Option<&str>) -> Result<Vec<Sequence>> {
    let mut sequences = Catalog::list_relations(tx)?.1;
    sequences.retain(|s| {
        (s.owner.as_ref()).is_some_and(|(id, name)| {
            *id == table.id && column.is_none_or(|column| name.eq_ignore_ascii_case(column))
        })
    });
    Ok(sequences)
}

/// Drops the sequences that go with `table`, or with the column at `idx`. Defaults elsewhere that
/// use them go too in the tables that `may_change` is true for.
pub(crate) fn drop_owned(
    tx: &mut Transaction,
    table: &mut TableSchema,
    idx: Option<usize>,
    may_change: impl Fn(u32) -> bool,
) -> Result<()> {
    let mut column = None;
    for (position, def) in table.columns.iter_mut().enumerate() {
        if idx.is_none_or(|idx| idx == position) {
            def.default_sequence = None;
            column = idx.map(|_| def.name.clone());
        }
    }
    let object = match &column {
        Some(column) => format!("column {column} of table {}", table.name),
        None => format!("table {}", table.name),
    };
    for sequence in owned(tx, table, column.as_deref())? {
        release_defaults(tx, &sequence.name, Some(table), &may_change, &object)?;
        Catalog::drop_sequence(tx, &sequence);
    }
    Ok(())
}

/// Lets the sequences of a column follow its new name.
pub(crate) fn rename_owner(
    tx: &mut Transaction,
    table: &TableSchema,
    from: &str,
    to: &str,
) -> Result<()> {
    for mut sequence in owned(tx, table, Some(from))? {
        sequence.owner = Some((table.id, to.into()));
        Catalog::save_sequence(tx, &sequence);
    }
    Ok(())
}

/// Returns the name in a default such as `nextval('name'::regclass)`.
pub(crate) fn default_argument(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Cast {
            expr,
            data_type: DataType::Int64,
        } => default_argument(expr),
        Expr::Function { name, args, .. } if name.eq_ignore_ascii_case("nextval") => {
            let [argument] = args.as_slice() else {
                return None;
            };
            let mut argument = argument;
            while let Expr::Cast {
                expr,
                data_type: DataType::Text | DataType::Reg(RegKind::Class),
            } = argument
            {
                argument = expr;
            }
            match argument {
                Expr::Literal(Value::Text(name)) => Some(name),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Finds the sequence for the default of a column of type `data_type`, and returns its name.
/// `own` is the table that changes, whose stored version may be older.
pub(crate) fn default_sequence(
    tx: &mut Transaction,
    own: Option<&mut TableSchema>,
    argument: &str,
    data_type: DataType,
) -> Result<String> {
    if !matches!(
        data_type,
        DataType::Int64 | DataType::Float64 | DataType::Text
    ) {
        return Err(SqlError::TypeMismatch(format!(
            "a column of type {data_type} cannot have the numbers of a sequence as default"
        )));
    }
    let sequence = pg_catalog::named_sequence(tx, argument)?;
    if sequence.kind.is_identity() {
        return Err(SqlError::Unsupported(
            "a default cannot use the sequence of an IDENTITY column".into(),
        ));
    }
    if sequence.kind == SequenceKind::Standalone {
        Catalog::save_sequence(tx, &sequence);
        return Ok(sequence.name);
    }
    let Some(Found::Column(mut table, idx, _)) = find(tx, &sequence.name)? else {
        return Err(no_sequence(tx, argument));
    };
    match own {
        Some(own) if own.id == table.id => Ok(detach(tx, own, idx)?.name),
        _ => {
            let sequence = detach(tx, &mut table, idx)?;
            Catalog::save_table(tx, &table);
            Ok(sequence.name)
        }
    }
}
