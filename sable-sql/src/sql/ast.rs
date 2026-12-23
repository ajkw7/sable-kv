use crate::catalog::RefAction;
use crate::mvcc::IsolationLevel;
use crate::sequence::{SequenceKind, SequenceType};
use crate::types::{DataType, Value};

/// Top-level SQL statement AST.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable(CreateTableStmt),
    DropTable {
        if_exists: bool,
        names: Vec<String>,
        /// Whether foreign keys that refer to them are dropped too.
        cascade: bool,
    },
    AlterTable(AlterTableStmt),
    CreateIndex(CreateIndexStmt),
    DropIndex {
        if_exists: bool,
        name: String,
    },
    CreateSequence {
        if_not_exists: bool,
        name: String,
        options: SequenceSpec,
    },
    AlterSequence {
        if_exists: bool,
        name: String,
        action: AlterSequence,
    },
    DropSequence {
        if_exists: bool,
        names: Vec<String>,
        /// Whether defaults that use them are dropped too.
        cascade: bool,
    },
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
    Select(Box<SelectStmt>),
    Begin {
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
    },
    /// `SET TRANSACTION`, which changes the running transaction.
    SetTransaction {
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
    },
    Commit,
    Rollback,
    Savepoint(String),
    RollbackTo(String),
    ReleaseSavepoint(String),
    Explain {
        analyze: bool,
        inner: Box<Statement>,
    },
    ShowTables,
    /// `SHOW name`.
    ShowParam(String),
    /// `SET CONSTRAINTS ALL DEFERRED`, or `IMMEDIATE`.
    SetConstraints {
        deferred: bool,
    },
    SetParam {
        name: String,
        value: String,
    },
    /// `SET SESSION CHARACTERISTICS` or `SET default_transaction_...`, for later transactions, or
    /// `SET work_mem`.
    SetDefaults {
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
        /// In bytes.
        work_mem: Option<u64>,
    },
    /// `SET LOCAL work_mem`, in bytes. `None` stands for `DEFAULT`.
    SetLocalWorkMem(Option<u64>),
    /// Goes back to the values that the session started with.
    ResetDefaults {
        isolation: bool,
        read_only: bool,
        work_mem: bool,
        tag: &'static str,
    },
    /// `DISCARD ALL`. The prepared statements belong to the connection, as for `Deallocate`.
    DiscardAll,
    /// `DEALLOCATE`, of all prepared statements if there is no name. These belong to the
    /// connection, so this does nothing in a [`Session`](crate::Session).
    Deallocate(Option<String>),
    Copy(CopyStmt),
    DeclareCursor {
        name: String,
        /// `false` for `NO SCROLL`, and `None` if neither is given.
        scroll: Option<bool>,
        /// Whether it stays after its transaction.
        hold: bool,
        query: Box<SelectStmt>,
    },
    /// `FETCH`, or `MOVE` to skip the rows.
    FetchCursor {
        name: String,
        to: CursorMove,
        is_move: bool,
    },
    /// `CLOSE`, of all cursors if there is no name.
    CloseCursor(Option<String>),
    /// A command with this tag that clears what cannot exist here, such as `UNLISTEN *`.
    /// Connection pools send them.
    Nothing(&'static str),
}

/// Where `FETCH` and `MOVE` go. A count of zero stands for the current row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorMove {
    Forward(u64),
    ForwardAll,
    Backward(u64),
    BackwardAll,
    /// To the row with this number, counted from the end if it is negative.
    Absolute(i64),
    /// Over that many rows, of which only the last is returned.
    Relative(i64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
    pub if_not_exists: bool,
    pub name: String,
    pub columns: Vec<ColumnSpec>,
    pub primary_key: Vec<String>,
    /// Each with its name, if it was given one.
    pub unique_constraints: Vec<(Option<String>, Vec<String>)>,
    pub foreign_keys: Vec<ForeignKeySpec>,
}

/// `FOREIGN KEY (columns) REFERENCES parent (parent_columns)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeySpec {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub parent: String,
    /// Empty for the primary key.
    pub parent_columns: Vec<String>,
    pub on_delete: RefAction,
    pub on_update: RefAction,
    pub deferrable: bool,
    /// `INITIALLY DEFERRED`.
    pub deferred: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
    pub primary_key: bool,
    pub unique: bool,
    pub default: Option<Expr>,
    /// Set for `SERIAL` and `IDENTITY` columns.
    pub sequence: Option<(SequenceKind, SequenceSpec)>,
    /// Foreign keys of this column alone.
    pub references: Vec<ForeignKeySpec>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexStmt {
    pub if_not_exists: bool,
    pub unique: bool,
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertStmt {
    pub with: With,
    pub table: String,
    pub alias: Option<String>,
    pub columns: Option<Vec<String>>,
    pub overriding: Option<Overriding>,
    /// Rows of `VALUES`, empty if there is a `query`.
    pub values: Vec<Vec<Expr>>,
    pub query: Option<Box<SelectStmt>>,
    pub on_conflict: Option<OnConflict>,
    /// Empty without a `RETURNING` clause.
    pub returning: Vec<SelectItem>,
}

/// What happens to the values that an `INSERT` has for `IDENTITY` columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overriding {
    /// `OVERRIDING SYSTEM VALUE`: they are used, for `GENERATED ALWAYS` columns too.
    System,
    /// `OVERRIDING USER VALUE`: they are ignored, and the columns are numbered.
    User,
}

/// What an `INSERT` does with a row whose key is taken.
#[derive(Debug, Clone, PartialEq)]
pub struct OnConflict {
    pub target: ConflictTarget,
    /// `None` means `DO NOTHING`.
    pub update: Option<ConflictUpdate>,
}

/// The unique keys that `ON CONFLICT` applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictTarget {
    Any,
    Columns(Vec<String>),
    Constraint(String),
}

/// `DO UPDATE SET ... [WHERE ...]`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConflictUpdate {
    pub assignments: Vec<(String, Expr)>,
    pub selection: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
    pub with: With,
    pub table: String,
    pub alias: Option<String>,
    pub assignments: Vec<(String, Expr)>,
    pub selection: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStmt {
    pub with: With,
    pub table: String,
    pub alias: Option<String>,
    pub selection: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlterTableStmt {
    pub if_exists: bool,
    pub name: String,
    /// Applied in this order.
    pub actions: Vec<AlterAction>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterAction {
    AddColumn {
        if_not_exists: bool,
        column: Box<ColumnSpec>,
    },
    DropColumn {
        if_exists: bool,
        name: String,
        /// Whether defaults that use a sequence of the column are dropped too.
        cascade: bool,
    },
    RenameColumn {
        from: String,
        to: String,
    },
    RenameTable(String),
    /// `None` drops the default.
    SetDefault {
        column: String,
        default: Option<Expr>,
    },
    SetNullable {
        column: String,
        nullable: bool,
    },
    AddUnique {
        name: Option<String>,
        columns: Vec<String>,
    },
    AddForeignKey(ForeignKeySpec),
    DropConstraint {
        if_exists: bool,
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlterSequence {
    Rename(String),
    Change(SequenceSpec),
}

/// The options that a statement gives for a sequence.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SequenceSpec {
    pub data_type: Option<SequenceType>,
    pub increment: Option<i64>,
    /// `Some(None)` for `NO MINVALUE`.
    pub min: Option<Option<i64>>,
    pub max: Option<Option<i64>>,
    pub start: Option<i64>,
    /// `Some(None)` for `RESTART` without a number.
    pub restart: Option<Option<i64>>,
    pub cache: Option<i64>,
    pub cycle: Option<bool>,
    /// The table and column of `OWNED BY`, or `Some(None)` for `OWNED BY NONE`.
    pub owner: Option<Option<(String, String)>>,
}

/// A `WITH` clause, empty if there is none.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct With {
    pub recursive: bool,
    pub ctes: Vec<Cte>,
}

/// `name [(columns)] AS (query)` in a `WITH` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: String,
    /// New names for the first columns of `query`.
    pub columns: Vec<String>,
    pub query: SelectStmt,
}

/// A further `SELECT` whose rows `UNION` adds.
#[derive(Debug, Clone, PartialEq)]
pub struct UnionArm {
    /// `false` removes duplicates from the result so far.
    pub all: bool,
    pub query: SelectStmt,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectStmt {
    pub with: With,
    pub distinct: bool,
    pub projection: Vec<SelectItem>,
    pub from: Option<TableFactor>,
    pub joins: Vec<JoinClause>,
    pub selection: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    /// If there are any, the fields below apply to the whole union.
    pub unions: Vec<UnionArm>,
    pub order_by: Vec<OrderByItem>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableFactor {
    /// The schema in front of the name, if there is one.
    pub schema: Option<String>,
    /// Name of a table or CTE. Not used if there is a `subquery`.
    pub name: String,
    pub alias: Option<String>,
    /// New names for the first columns, as in `AS t (a, b)`.
    pub columns: Vec<String>,
    pub subquery: Option<Box<SelectStmt>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinClause {
    pub join_type: JoinType,
    pub table: TableFactor,
    pub on: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    QualifiedWildcard(String),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
    pub expr: Expr,
    pub asc: bool,
    pub nulls_first: Option<bool>,
}

/// `COPY` between a table or query and the client.
#[derive(Debug, Clone, PartialEq)]
pub enum CopyStmt {
    From {
        table: String,
        columns: Option<Vec<String>>,
        options: CopyOptions,
    },
    /// `COPY (query) TO`. A table stands here as the `SELECT` of its columns.
    To {
        query: Box<Statement>,
        options: CopyOptions,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyOptions {
    pub format: CopyFormat,
    pub delimiter: u8,
    pub null: String,
    pub header: CopyHeader,
    pub quote: u8,
    pub escape: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyFormat {
    Text,
    Csv,
    Binary,
}

/// Whether the first line has the names of the columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyHeader {
    No,
    Yes,
    /// They must also be right.
    Match,
}

/// SQL expression AST.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// `DEFAULT` in place of a value in `INSERT` and `UPDATE`.
    Default,
    Literal(Value),
    Column {
        table: Option<String>,
        name: String,
    },
    Param(usize),
    UnaryOp {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    BinaryOp {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    /// `expr = ANY (array)`, or `expr <> ALL (array)` if negated.
    InArray {
        expr: Box<Expr>,
        array: Box<Expr>,
        /// Type from a cast such as `$1::BIGINT[]` of a literal or parameter.
        element: Option<DataType>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        when_then: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        data_type: DataType,
    },
    Function {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
        wildcard: bool,
        /// As in `array_agg(a ORDER BY b)`.
        order_by: Vec<OrderByItem>,
    },
    /// `ARRAY[...]`.
    Array(Vec<Expr>),
    /// `array[index]`.
    Subscript {
        array: Box<Expr>,
        index: Box<Expr>,
    },
    /// `(SELECT ...)` as a value.
    Subquery(Box<SelectStmt>),
    /// `ARRAY(SELECT ...)`.
    ArraySubquery(Box<SelectStmt>),
    Exists(Box<SelectStmt>),
    InSubquery {
        expr: Box<Expr>,
        query: Box<SelectStmt>,
        negated: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Pos,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Concat,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

impl BinaryOp {
    /// Returns the flipped comparison operator when swapping LHS and RHS.
    #[must_use]
    pub const fn flip(self) -> Option<Self> {
        match self {
            Self::Eq => Some(Self::Eq),
            Self::NotEq => Some(Self::NotEq),
            Self::Lt => Some(Self::Gt),
            Self::LtEq => Some(Self::GtEq),
            Self::Gt => Some(Self::Lt),
            Self::GtEq => Some(Self::LtEq),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Rem => "%",
            Self::Concat => "||",
            Self::Eq => "=",
            Self::NotEq => "!=",
            Self::Lt => "<",
            Self::LtEq => "<=",
            Self::Gt => ">",
            Self::GtEq => ">=",
            Self::And => "AND",
            Self::Or => "OR",
        }
    }
}
