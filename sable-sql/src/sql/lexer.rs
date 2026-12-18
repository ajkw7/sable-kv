use crate::error::{Result, SqlError};

/// Source location for clear lexer and parser error reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub line: usize,
    pub col: usize,
}

/// Token emitted by [`tokenize`].
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

/// Recognized SQL token kinds.
#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    // Identifiers and literals
    Ident(String),
    IntLit(i64),
    FloatLit(f64),
    StringLit(String),
    Param(usize), // $1, $2, ...

    // Keywords
    Select,
    From,
    Where,
    As,
    And,
    Or,
    Not,
    Null,
    True,
    False,
    Is,
    In,
    Between,
    Like,
    Case,
    When,
    Then,
    Else,
    End,
    Cast,
    Distinct,
    Order,
    By,
    Asc,
    Desc,
    Nulls,
    First,
    Last,
    Limit,
    Offset,
    Group,
    Having,
    Join,
    Inner,
    Left,
    Right,
    Outer,
    Cross,
    On,
    Create,
    Drop,
    Table,
    Index,
    Unique,
    Primary,
    Key,
    Default,
    If,
    Exists,
    Insert,
    Into,
    Values,
    Update,
    Set,
    Delete,
    Begin,
    Commit,
    Rollback,
    Transaction,
    Work,
    Isolation,
    Level,
    Repeatable,
    Read,
    Snapshot,
    Serializable,
    Committed,
    Savepoint,
    To,
    Release,
    Explain,
    Analyze,
    Show,
    Tables,
    Int,
    BigInt,
    Float,
    Double,
    Precision,
    Text,
    Boolean,

    // Operators and punctuation
    Eq,       // =
    NotEq,    // != or <>
    Lt,       // <
    LtEq,     // <=
    Gt,       // >
    GtEq,     // >=
    Plus,     // +
    Minus,    // -
    Star,     // *
    Slash,    // /
    Percent,  // %
    Concat,   // ||
    ColonCol, // ::
    LParen,   // (
    RParen,   // )
    Comma,    // ,
    Semicolon,// ;
    Dot,      // .
    Eof,
}

/// Tokenizes a SQL string into a vector of [`Token`]s ending with [`TokenKind::Eof`].
pub fn tokenize(input: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = input.chars().collect();
    let mut pos = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut tokens = Vec::new();

    while let Some(&ch) = chars.get(pos) {
        let span = Span { line, col };

        // Whitespace
        if ch.is_whitespace() {
            if ch == '\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
            pos += 1;
            continue;
        }

        // Single-line comment: --
        if ch == '-' && chars.get(pos + 1) == Some(&'-') {
            pos += 2;
            col += 2;
            while let Some(&c) = chars.get(pos) {
                pos += 1;
                if c == '\n' {
                    line += 1;
                    col = 1;
                    break;
                }
                col += 1;
            }
            continue;
        }

        // Block comment: /* ... */
        if ch == '/' && chars.get(pos + 1) == Some(&'*') {
            pos += 2;
            col += 2;
            let mut closed = false;
            while let Some(&c) = chars.get(pos) {
                if c == '*' && chars.get(pos + 1) == Some(&'/') {
                    pos += 2;
                    col += 2;
                    closed = true;
                    break;
                }
                if c == '\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                pos += 1;
            }
            if !closed {
                return Err(SqlError::Lex(format!(
                    "unterminated block comment at line {}, col {}",
                    span.line, span.col
                )));
            }
            continue;
        }

        // String literal: '...' with '' escaping
        if ch == '\'' {
            pos += 1;
            col += 1;
            let mut s = String::new();
            let mut closed = false;
            while let Some(&c) = chars.get(pos) {
                if c == '\'' {
                    if chars.get(pos + 1) == Some(&'\'') {
                        s.push('\'');
                        pos += 2;
                        col += 2;
                    } else {
                        pos += 1;
                        col += 1;
                        closed = true;
                        break;
                    }
                } else {
                    if c == '\n' {
                        line += 1;
                        col = 1;
                    } else {
                        col += 1;
                    }
                    s.push(c);
                    pos += 1;
                }
            }
            if !closed {
                return Err(SqlError::Lex(format!(
                    "unterminated string literal at line {}, col {}",
                    span.line, span.col
                )));
            }
            tokens.push(Token {
                kind: TokenKind::StringLit(s),
                span,
            });
            continue;
        }

        // Double-quoted identifier: "..." with "" escaping
        if ch == '"' {
            pos += 1;
            col += 1;
            let mut ident = String::new();
            let mut closed = false;
            while let Some(&c) = chars.get(pos) {
                if c == '"' {
                    if chars.get(pos + 1) == Some(&'"') {
                        ident.push('"');
                        pos += 2;
                        col += 2;
                    } else {
                        pos += 1;
                        col += 1;
                        closed = true;
                        break;
                    }
                } else {
                    ident.push(c);
                    pos += 1;
                    col += 1;
                }
            }
            if !closed {
                return Err(SqlError::Lex(format!(
                    "unterminated quoted identifier at line {}, col {}",
                    span.line, span.col
                )));
            }
            tokens.push(Token {
                kind: TokenKind::Ident(ident),
                span,
            });
            continue;
        }

        // Positional parameter: $1, $2, ...
        if ch == '$' {
            pos += 1;
            col += 1;
            let mut digits = String::new();
            while let Some(&d) = chars.get(pos) {
                if d.is_ascii_digit() {
                    digits.push(d);
                    pos += 1;
                    col += 1;
                } else {
                    break;
                }
            }
            let idx = digits.parse::<usize>().ok().filter(|&n| n >= 1).ok_or_else(|| {
                SqlError::Lex(format!(
                    "invalid parameter marker at line {}, col {}",
                    span.line, span.col
                ))
            })?;
            tokens.push(Token {
                kind: TokenKind::Param(idx),
                span,
            });
            continue;
        }

        // Numbers (integer or float with optional scientific notation)
        if ch.is_ascii_digit() {
            let mut num = String::new();
            let mut is_float = false;
            while let Some(&c) = chars.get(pos) {
                if c.is_ascii_digit() {
                    num.push(c);
                    pos += 1;
                    col += 1;
                } else if c == '.' && !is_float && chars.get(pos + 1).is_some_and(char::is_ascii_digit)
                {
                    is_float = true;
                    num.push(c);
                    pos += 1;
                    col += 1;
                } else {
                    break;
                }
            }
            if matches!(chars.get(pos), Some('e' | 'E')) {
                is_float = true;
                num.push('e');
                pos += 1;
                col += 1;
                if let Some(&sign) = chars.get(pos)
                    && (sign == '+' || sign == '-')
                {
                    num.push(sign);
                    pos += 1;
                    col += 1;
                }
                while let Some(&c) = chars.get(pos) {
                    if c.is_ascii_digit() {
                        num.push(c);
                        pos += 1;
                        col += 1;
                    } else {
                        break;
                    }
                }
            }
            let kind = if is_float {
                let f = num.parse::<f64>().map_err(|_| {
                    SqlError::Lex(format!(
                        "invalid float literal '{num}' at line {}, col {}",
                        span.line, span.col
                    ))
                })?;
                TokenKind::FloatLit(f)
            } else if let Ok(n) = num.parse::<i64>() {
                TokenKind::IntLit(n)
            } else {
                let f = num.parse::<f64>().map_err(|_| {
                    SqlError::Lex(format!(
                        "invalid numeric literal '{num}' at line {}, col {}",
                        span.line, span.col
                    ))
                })?;
                TokenKind::FloatLit(f)
            };
            tokens.push(Token { kind, span });
            continue;
        }

        // Identifiers and keywords
        if ch.is_ascii_alphabetic() || ch == '_' {
            let mut word = String::new();
            while let Some(&c) = chars.get(pos) {
                if c.is_ascii_alphanumeric() || c == '_' {
                    word.push(c);
                    pos += 1;
                    col += 1;
                } else {
                    break;
                }
            }
            let kind = keyword_or_ident(&word);
            tokens.push(Token { kind, span });
            continue;
        }

        // Two-character and single-character operators/punctuation
        let next = chars.get(pos + 1).copied();
        let (kind, advance) = match (ch, next) {
            ('!', Some('=')) | ('<', Some('>')) => (TokenKind::NotEq, 2),
            ('<', Some('=')) => (TokenKind::LtEq, 2),
            ('>', Some('=')) => (TokenKind::GtEq, 2),
            ('|', Some('|')) => (TokenKind::Concat, 2),
            (':', Some(':')) => (TokenKind::ColonCol, 2),
            ('=', _) => (TokenKind::Eq, 1),
            ('<', _) => (TokenKind::Lt, 1),
            ('>', _) => (TokenKind::Gt, 1),
            ('+', _) => (TokenKind::Plus, 1),
            ('-', _) => (TokenKind::Minus, 1),
            ('*', _) => (TokenKind::Star, 1),
            ('/', _) => (TokenKind::Slash, 1),
            ('%', _) => (TokenKind::Percent, 1),
            ('(', _) => (TokenKind::LParen, 1),
            (')', _) => (TokenKind::RParen, 1),
            (',', _) => (TokenKind::Comma, 1),
            (';', _) => (TokenKind::Semicolon, 1),
            ('.', _) => (TokenKind::Dot, 1),
            _ => {
                return Err(SqlError::Lex(format!(
                    "unexpected character '{ch}' at line {}, col {}",
                    span.line, span.col
                )));
            }
        };
        pos += advance;
        col += advance;
        tokens.push(Token { kind, span });
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span { line, col },
    });
    Ok(tokens)
}

fn keyword_or_ident(word: &str) -> TokenKind {
    match word.to_ascii_uppercase().as_str() {
        "SELECT" => TokenKind::Select,
        "FROM" => TokenKind::From,
        "WHERE" => TokenKind::Where,
        "AS" => TokenKind::As,
        "AND" => TokenKind::And,
        "OR" => TokenKind::Or,
        "NOT" => TokenKind::Not,
        "NULL" => TokenKind::Null,
        "TRUE" => TokenKind::True,
        "FALSE" => TokenKind::False,
        "IS" => TokenKind::Is,
        "IN" => TokenKind::In,
        "BETWEEN" => TokenKind::Between,
        "LIKE" => TokenKind::Like,
        "CASE" => TokenKind::Case,
        "WHEN" => TokenKind::When,
        "THEN" => TokenKind::Then,
        "ELSE" => TokenKind::Else,
        "END" => TokenKind::End,
        "CAST" => TokenKind::Cast,
        "DISTINCT" => TokenKind::Distinct,
        "ORDER" => TokenKind::Order,
        "BY" => TokenKind::By,
        "ASC" => TokenKind::Asc,
        "DESC" => TokenKind::Desc,
        "NULLS" => TokenKind::Nulls,
        "FIRST" => TokenKind::First,
        "LAST" => TokenKind::Last,
        "LIMIT" => TokenKind::Limit,
        "OFFSET" => TokenKind::Offset,
        "GROUP" => TokenKind::Group,
        "HAVING" => TokenKind::Having,
        "JOIN" => TokenKind::Join,
        "INNER" => TokenKind::Inner,
        "LEFT" => TokenKind::Left,
        "RIGHT" => TokenKind::Right,
        "OUTER" => TokenKind::Outer,
        "CROSS" => TokenKind::Cross,
        "ON" => TokenKind::On,
        "CREATE" => TokenKind::Create,
        "DROP" => TokenKind::Drop,
        "TABLE" => TokenKind::Table,
        "INDEX" => TokenKind::Index,
        "UNIQUE" => TokenKind::Unique,
        "PRIMARY" => TokenKind::Primary,
        "KEY" => TokenKind::Key,
        "DEFAULT" => TokenKind::Default,
        "IF" => TokenKind::If,
        "EXISTS" => TokenKind::Exists,
        "INSERT" => TokenKind::Insert,
        "INTO" => TokenKind::Into,
        "VALUES" => TokenKind::Values,
        "UPDATE" => TokenKind::Update,
        "SET" => TokenKind::Set,
        "DELETE" => TokenKind::Delete,
        "BEGIN" => TokenKind::Begin,
        "COMMIT" => TokenKind::Commit,
        "ROLLBACK" => TokenKind::Rollback,
        "TRANSACTION" => TokenKind::Transaction,
        "WORK" => TokenKind::Work,
        "ISOLATION" => TokenKind::Isolation,
        "LEVEL" => TokenKind::Level,
        "REPEATABLE" => TokenKind::Repeatable,
        "READ" => TokenKind::Read,
        "SNAPSHOT" => TokenKind::Snapshot,
        "SERIALIZABLE" => TokenKind::Serializable,
        "COMMITTED" => TokenKind::Committed,
        "SAVEPOINT" => TokenKind::Savepoint,
        "TO" => TokenKind::To,
        "RELEASE" => TokenKind::Release,
        "EXPLAIN" => TokenKind::Explain,
        "ANALYZE" => TokenKind::Analyze,
        "SHOW" => TokenKind::Show,
        "TABLES" => TokenKind::Tables,
        "INT" | "INTEGER" | "SMALLINT" => TokenKind::Int,
        "BIGINT" | "INT8" | "INT4" => TokenKind::BigInt,
        "FLOAT" | "REAL" | "NUMERIC" | "DECIMAL" => TokenKind::Float,
        "DOUBLE" | "FLOAT8" => TokenKind::Double,
        "PRECISION" => TokenKind::Precision,
        "TEXT" | "VARCHAR" | "CHAR" | "CHARACTER" => TokenKind::Text,
        "BOOL" | "BOOLEAN" => TokenKind::Boolean,
        _ => TokenKind::Ident(word.to_string()),
    }
}

