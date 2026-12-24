//! Keeps string values out of translation.
//!
//! Much of the translation works on text, and to it a value like `RAND()` or a pair of
//! backticks in someone's blog post looks like SQL. Values are therefore lifted out of
//! a statement first and put back at the very end, quoted for the place they are in.
//! This is what guarantees that data is stored as it was sent and never becomes SQL.

use crate::{error::MiddlewareError, session::skip_opaque};

/// Encloses the number standing in for a value. From Unicode's private use area.
const MARK: char = '\u{E000}';

#[derive(Default)]
pub struct Literals(Vec<String>);

/// Takes the string values out of a MySQL statement.
///
/// Numbers, dates, date formats and JSON paths stay, since what they say can matter to
/// the translation. So do the strings in DDL: they are parts of the schema, not data,
/// and are not rewritten as text.
pub fn lift(sql: &str, ansi_quotes: bool) -> Result<(String, Literals), MiddlewareError> {
    let mut literals = Literals::default();
    let word: String = sql.trim_start_matches(|c: char| c.is_whitespace() || c == '(').chars().take_while(char::is_ascii_alphabetic).collect();
    if !["SELECT", "INSERT", "REPLACE", "UPDATE", "DELETE", "WITH", "VALUES", "CALL", "EXPLAIN"].contains(&word.to_ascii_uppercase().as_str()) {
        return Ok((sql.to_string(), literals));
    }

    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < sql.len() {
        let is_string = bytes[i] == b'\'' || (bytes[i] == b'"' && !ansi_quotes);
        if !is_string {
            let end = skip_opaque(sql, i).unwrap_or_else(|| i + sql[i..].chars().next().map_or(1, char::len_utf8));
            if sql[i..end].contains(MARK) {
                return Err(MiddlewareError::Parse("unexpected character U+E000 outside a string".to_string()));
            }
            out.push_str(&sql[i..end]);
            i = end;
            continue;
        }
        let end = skip_opaque(sql, i).unwrap_or(sql.len());
        let Some(value) = unescape(&sql[i..end]) else {
            return Err(MiddlewareError::Parse("unterminated string literal".to_string()));
        };
        // _binary'...' is a byte string, and PostgreSQL's text cannot hold a NUL.
        let introduced = out.trim_end().len().checked_sub("_binary".len()).filter(|&at| out.is_char_boundary(at) && out[at..].trim_end().eq_ignore_ascii_case("_binary"));
        if introduced.is_some() || value.contains('\0') {
            if let Some(at) = introduced {
                out.truncate(at);
            }
            out.push_str("X'");
            value.bytes().for_each(|byte| out.push_str(&format!("{byte:02x}")));
            out.push('\'');
        } else if is_plain(&value) || has_number_prefix(&sql[..i]) {
            out.push_str(&sql[i..end]);
        } else {
            out.push_str(&format!("'{MARK}{}{MARK}'", literals.0.len()));
            literals.0.push(value);
        }
        i = end;
    }
    Ok((out, literals))
}

/// The value of a quoted MySQL string, or `None` if its end is missing.
fn unescape(literal: &str) -> Option<String> {
    let mut chars = literal.chars();
    let quote = chars.next()?;
    let mut value = String::with_capacity(literal.len());
    loop {
        match chars.next()? {
            '\\' => match chars.next()? {
                '0' => value.push('\0'),
                'b' => value.push('\u{8}'),
                'n' => value.push('\n'),
                'r' => value.push('\r'),
                't' => value.push('\t'),
                'Z' => value.push('\u{1a}'),
                // Kept for LIKE, which gives them their meaning.
                c @ ('%' | '_') => value.extend(['\\', c]),
                c => value.push(c),
            },
            c if c == quote => match chars.next() {
                Some(next) if next == quote => value.push(quote),
                None => return Some(value),
                Some(_) => return None,
            },
            c => value.push(c),
        }
    }
}

/// Whether the string that follows is X'0F' or B'01', digits rather than text.
fn has_number_prefix(before: &str) -> bool {
    let mut before = before.chars().rev();
    matches!(before.next(), Some('x' | 'X' | 'b' | 'B')) && !before.next().is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
}

fn is_plain(value: &str) -> bool {
    let number_or_date = |c: char| c.is_ascii_digit() || matches!(c, ' ' | '.' | ':' | '+' | '-' | '/' | 'T' | 'Z' | 'e' | 'E');
    if value.chars().all(number_or_date) {
        return true;
    }
    let is_path = value.strip_prefix('$').is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '[']));
    if is_path && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '$' | '.' | '[' | ']' | '*' | '"' | '_')) {
        return true;
    }
    // A date format: letters only after a percent sign.
    let mut previous = ' ';
    value.contains('%')
        && value.chars().all(|c| {
            let fits = matches!(c, '%' | ' ' | '.' | ':' | '-' | '/' | ',') || (c.is_ascii_alphabetic() && previous == '%');
            previous = c;
            fits
        })
}

impl Literals {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The value whose mark begins `text`, and the length of the mark.
    fn marked(&self, text: &str) -> Option<(&str, usize)> {
        let rest = text.strip_prefix(MARK)?;
        let digits = rest.find(MARK)?;
        let value = self.0.get(rest[..digits].parse::<usize>().ok()?)?;
        Some((value, digits + 2 * MARK.len_utf8()))
    }

    /// Puts the values back into PostgreSQL text, escaped for the quotes around them.
    pub fn restore(&self, sql: &str) -> Result<String, MiddlewareError> {
        if self.0.is_empty() {
            return Ok(sql.to_string());
        }
        let mut out = String::with_capacity(sql.len() * 2);
        let mut quote = None;
        let mut backslashes = false;
        // PostgreSQL reads a bare string as whatever type it is assigned to, and for
        // BYTEA that gives backslashes a meaning. Declared as text it is only text.
        let mut declare_text = false;
        let mut i = 0;
        while let Some(c) = sql[i..].chars().next() {
            if c == MARK {
                let (Some(quote), Some((value, len))) = (quote, self.marked(&sql[i..])) else {
                    return Err(MiddlewareError::Translation("a string value was moved out of its quotes".to_string()));
                };
                declare_text |= quote == '\'' && !backslashes && value.contains('\\');
                for c in value.chars() {
                    if c == quote || (backslashes && c == '\\') {
                        out.push(c);
                    }
                    out.push(c);
                }
                i += len;
                continue;
            }
            match quote {
                // A doubled quote closes and reopens, which comes to the same.
                Some(q) if c == q => {
                    quote = None;
                    if std::mem::take(&mut declare_text) {
                        if sql[i + 1..].starts_with(q) {
                            declare_text = true;
                        } else {
                            out.push_str("'::text");
                            i += 1;
                            continue;
                        }
                    }
                }
                Some(_) => {}
                None if c == '\'' || c == '"' => {
                    let mut before = sql[..i].chars().rev();
                    backslashes = c == '\'' && matches!(before.next(), Some('E' | 'e')) && !before.next().is_some_and(|c| c.is_alphanumeric() || c == '_');
                    quote = Some(c);
                }
                None => {}
            }
            out.push(c);
            i += c.len_utf8();
        }
        Ok(out)
    }

    /// Puts the values back as they are, for text that is not SQL.
    pub fn restore_plain(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while let Some(c) = text[i..].chars().next() {
            match self.marked(&text[i..]) {
                Some((value, len)) => {
                    out.push_str(value);
                    i += len;
                }
                None => {
                    out.push(c);
                    i += c.len_utf8();
                }
            }
        }
        out
    }
}

/// Where a PostgreSQL string, quoted identifier or comment starting at `start` ends.
/// Unlike MySQL's, its strings give a backslash no meaning, unless marked with an E.
pub fn skip_opaque_postgres(sql: &str, start: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    let quote = bytes[start];
    match quote {
        b'\'' | b'"' => {
            let backslashes = quote == b'\'' && start > 0 && matches!(bytes[start - 1], b'E' | b'e') && !(start > 1 && (bytes[start - 2].is_ascii_alphanumeric() || bytes[start - 2] == b'_'));
            let mut i = start + 1;
            while i < bytes.len() {
                if backslashes && bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] != quote {
                    i += 1;
                } else if bytes.get(i + 1) == Some(&quote) {
                    i += 2;
                } else {
                    return Some(i + 1);
                }
            }
            Some(bytes.len())
        }
        b'-' if bytes.get(start + 1) == Some(&b'-') => Some(sql[start..].find('\n').map_or(sql.len(), |at| start + at)),
        b'/' if bytes.get(start + 1) == Some(&b'*') => Some(sql[start..].find("*/").map_or(sql.len(), |at| start + at + 2)),
        _ => None,
    }
}

/// A PostgreSQL statement with the content of its strings overwritten, every position
/// staying what it was: for finding things that must not be found inside a value.
pub fn blank_strings(sql: &str) -> String {
    let mut out = sql.as_bytes().to_vec();
    let mut i = 0;
    while i < out.len() {
        match skip_opaque_postgres(sql, i) {
            Some(end) => {
                if out[i] == b'\'' {
                    out[i + 1..end - 1].fill(b'x');
                }
                i = end;
            }
            None => i += 1,
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| sql.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_back_quoted_for_where_they_are() {
        let (sql, literals) = lift(r#"SELECT 'it\'s \\', "a""b", '2020-01-01', '%Y-%m', _binary'a\0', `x'y`"#, false).unwrap();
        assert_eq!(sql, "SELECT '\u{E000}0\u{E000}', '\u{E000}1\u{E000}', '2020-01-01', '%Y-%m', X'6100', `x'y`");
        assert_eq!(literals.restore("E'\u{E000}0\u{E000}' '\u{E000}0\u{E000}' \"\u{E000}1\u{E000}\"").unwrap(), r#"E'it''s \\' 'it''s \'::text "a""b""#);
        assert!(literals.restore("SELECT \u{E000}0\u{E000}").is_err());
        assert_eq!(literals.restore_plain("near \u{E000}0\u{E000}"), r"near it's \");
    }

    #[test]
    fn the_mark_itself_is_only_data() {
        assert!(lift("SELECT \u{E000}0\u{E000}, 'abc'", false).is_err());
        let (sql, literals) = lift("SELECT '\u{E000}0\u{E000}'", false).unwrap();
        assert_eq!(literals.restore(&sql).unwrap(), "SELECT '\u{E000}0\u{E000}'");
    }

    #[test]
    fn postgres_strings_end_after_a_backslash() {
        assert_eq!(blank_strings(r"SELECT 'a\', b = 'c''d'"), "SELECT 'xx', b = 'xxxx'");
    }
}
