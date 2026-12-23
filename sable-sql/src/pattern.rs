//! Matching text against patterns: `LIKE`, `ILIKE` and regular expressions.

mod regex;

use crate::error::{Result, SqlError};
use crate::types::{DataType, Value};

/// Names of the functions that stand for operators on text. They cannot be called by them.
pub(crate) const ILIKE: &str = "~~*";
const REGEX: &str = "~";
const IREGEX: &str = "~*";
/// `pattern ESCAPE 'x'`, which gives the same pattern with a backslash as the escape character.
pub(crate) const ESCAPE: &str = "LIKE ESCAPE";

/// Returns the type of the result of a pattern function, or `None` if there is none by this name.
pub(crate) fn function_type(name: &str) -> Option<DataType> {
    Some(match name {
        ILIKE | REGEX | IREGEX => DataType::Boolean,
        ESCAPE => DataType::Text,
        _ => return None,
    })
}

/// Calls a pattern function. Returns `None` if there is none by this name.
pub(crate) fn call(name: &str, args: &[Value]) -> Option<Result<Value>> {
    function_type(name)?;
    Some(match args {
        [Value::Null, _] | [_, Value::Null] => Ok(Value::Null),
        [Value::Text(a), Value::Text(b)] => match name {
            ESCAPE => with_backslash(a, b).map(Value::Text),
            REGEX | IREGEX => regex::is_match(a, b, name == IREGEX).map(Value::Boolean),
            _ => like(&a.to_lowercase(), &b.to_lowercase()).map(Value::Boolean),
        },
        [a, b] => Err(SqlError::TypeMismatch(format!(
            "the operator {name} requires TEXT operands, got {} and {}",
            a.data_type(),
            b.data_type()
        ))),
        _ => Err(SqlError::Internal("wrong number of arguments".into())),
    })
}

/// Applies the operator `op`, where `~~` is `LIKE` and a `!` in front negates.
pub(crate) fn matches(op: &str, text: &Value, pattern: &Value) -> Result<Option<bool>> {
    let positive = op.trim_start_matches('!');
    let found = match (positive, text, pattern) {
        ("~~", Value::Text(text), Value::Text(pattern)) => Value::Boolean(like(text, pattern)?),
        // The other operators check the types, and so does this one with a wrong type.
        ("~~", _, _) => call(ILIKE, &[text.clone(), pattern.clone()]).unwrap_or(Ok(Value::Null))?,
        _ => call(positive, &[text.clone(), pattern.clone()]).unwrap_or(Ok(Value::Null))?,
    };
    Ok(found.as_bool_opt()?.map(|b| b != op.starts_with('!')))
}

fn invalid_escape(msg: &str) -> SqlError {
    SqlError::Other {
        sqlstate: "22025",
        msg: msg.into(),
    }
}

/// Writes `pattern`, whose escape character is `escape`, with a backslash instead. Without an
/// escape character, all but `%` and `_` stands for itself.
fn with_backslash(pattern: &str, escape: &str) -> Result<String> {
    let mut chars = escape.chars();
    let escape = chars.next();
    if chars.next().is_some() {
        return Err(invalid_escape(
            "invalid escape string: it must be empty or one character",
        ));
    }
    if escape == Some('\\') {
        return Ok(pattern.into());
    }
    let mut out = String::with_capacity(pattern.len());
    let mut escaped = false;
    for c in pattern.chars() {
        if Some(c) == escape && !escaped {
            out.push('\\');
            escaped = true;
            continue;
        }
        if c == '\\' && !escaped {
            out.push('\\');
        }
        out.push(c);
        escaped = false;
    }
    Ok(out)
}

/// Returns whether `text` matches the `LIKE` pattern, in which `%` stands for any sequence, `_`
/// for any character, and a backslash takes the meaning from the character after it.
///
/// Iterative with two pointers, so that it takes at most O(N*M) steps.
pub(crate) fn like(text: &str, pattern: &str) -> Result<bool> {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    // The last `%`, and where the text after what it stands for begins.
    let mut star: Option<(usize, usize)> = None;

    while let Some(tc) = t.get(ti) {
        let step = match p.get(pi) {
            Some('%') => {
                star = Some((pi, ti));
                pi += 1;
                continue;
            }
            Some('_') => Some(1),
            Some('\\') => {
                let literal = p.get(pi + 1).ok_or_else(|| {
                    invalid_escape("LIKE pattern must not end with escape character")
                })?;
                (literal == tc).then_some(2)
            }
            Some(c) => (c == tc).then_some(1),
            None => None,
        };
        if let Some(step) = step {
            ti += 1;
            pi += step;
        } else if let Some((star_pi, star_ti)) = star {
            star = Some((star_pi, star_ti + 1));
            ti = star_ti + 1;
            pi = star_pi + 1;
        } else {
            return Ok(false);
        }
    }
    Ok(p.iter().skip(pi).all(|c| *c == '%'))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn like_matches_as_in_postgresql() {
        for (text, pattern, expected) in [
            ("abc", "a%", true),
            ("abc", "%c", true),
            ("abc", "a_c", true),
            ("abc", "a_", false),
            ("", "%%", true),
            ("", "_", false),
            ("aXbXc", "%X%c", true),
            ("a%c", "a\\%c", true),
            ("abc", "a\\%c", false),
            ("a\\c", "a\\\\c", true),
            ("a\\c", "a\\c", false),
            ("ac", "a\\c", true),
            ("xx_y", "%\\_y", true),
            ("h\u{e9}", "h_", true),
        ] {
            assert_eq!(like(text, pattern).unwrap(), expected, "{text} {pattern}");
        }
        assert_eq!(like("ab", "a\\").unwrap_err().sqlstate(), "22025");
        // Not reached, so there is no error in PostgreSQL either.
        assert!(!like("b", "a\\").unwrap());
        // Would take ages with a recursion for each `%`.
        let text = "a".repeat(5_000);
        assert!(!like(&text, &format!("{}b", "%a".repeat(500))).unwrap());
    }

    #[test]
    fn escape_characters_become_backslashes() {
        for (pattern, escape, expected) in [
            ("pg/_%", "/", "pg\\_%"),
            ("a//b", "/", "a\\/b"),
            ("a\\b", "/", "a\\\\b"),
            ("a/\\b", "/", "a\\\\b"),
            ("a\\_b", "\\", "a\\_b"),
            ("a\\_b", "", "a\\\\_b"),
            ("a%%b", "%", "a\\%b"),
            ("ab/", "/", "ab\\"),
        ] {
            assert_eq!(with_backslash(pattern, escape).unwrap(), expected);
        }
        assert_eq!(with_backslash("a", "//").unwrap_err().sqlstate(), "22025");
    }
}
