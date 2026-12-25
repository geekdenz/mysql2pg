//! Per-connection MySQL session state, and the parts of a statement that refer to it.
//!
//! PostgreSQL knows nothing of `@@sql_mode`, `@counter`, `LAST_INSERT_ID()` or
//! `FOUND_ROWS()`. They are replaced by their current value before translation, which
//! makes them work anywhere in a statement rather than only on their own.

use crate::charset::Charset;
use regex::Regex;
use std::collections::HashMap;
use std::sync::OnceLock;

pub struct Session {
    pub connection_id: u32,
    pub database: Option<String>,
    pub last_insert_id: u64,
    pub row_count: i64,
    pub found_rows: u64,
    /// User variables, each as the SQL literal of its value.
    pub user_variables: HashMap<String, String>,
    /// System variables that differ from [`default_variable`].
    pub variables: HashMap<String, String>,
    /// Statements from SQL-level `PREPARE`.
    pub prepared: HashMap<String, String>,
    pub in_transaction: bool,
    /// `SET TRANSACTION READ ONLY` or `ISOLATION LEVEL …`, for the next one only.
    pub next_transaction: String,
    /// What SHOW WARNINGS reports.
    pub last_error: Option<(u16, String)>,
    pub version: String,
    pub version_comment: String,
}

static UTF8: std::sync::LazyLock<Charset> = std::sync::LazyLock::new(|| Charset::named("utf8mb4").expect("a supported character set"));

impl Session {
    pub fn new(connection_id: u32, version: String, version_comment: String) -> Self {
        Self {
            connection_id,
            database: None,
            last_insert_id: 0,
            row_count: 0,
            found_rows: 0,
            user_variables: HashMap::new(),
            variables: HashMap::new(),
            prepared: HashMap::new(),
            in_transaction: false,
            next_transaction: String::new(),
            last_error: None,
            version,
            version_comment,
        }
    }

    pub fn variable(&self, name: &str) -> Option<String> {
        let name = name.to_ascii_lowercase();
        let name = if name == "tx_isolation" { "transaction_isolation" } else { name.as_str() };
        if let Some(value) = self.variables.get(name) {
            return Some(value.clone());
        }
        match name {
            "version" => Some(self.version.clone()),
            "version_comment" => Some(self.version_comment.clone()),
            "pseudo_thread_id" => Some(self.connection_id.to_string()),
            "warning_count" | "error_count" => Some((self.last_error.is_some() as u8).to_string()),
            "last_insert_id" | "identity" => Some(self.last_insert_id.to_string()),
            _ => default_variable(name).map(str::to_string),
        }
    }

    pub fn set_variable(&mut self, name: &str, value: &str) {
        let name = name.to_ascii_lowercase();
        let name = if name == "tx_isolation" { "transaction_isolation".to_string() } else { name };
        let value = match (name.as_str(), value.to_ascii_uppercase().as_str()) {
            (_, "DEFAULT") => {
                self.variables.remove(&name);
                return;
            }
            ("sql_mode", mode) => mode.to_string(),
            (_, "ON" | "TRUE") => "1".to_string(),
            (_, "OFF" | "FALSE") => "0".to_string(),
            _ => value.to_string(),
        };
        self.variables.insert(name, value);
    }

    /// What the client writes its statements in.
    pub fn client_charset(&self) -> Charset {
        self.variable("character_set_client").and_then(|name| Charset::named(&name)).unwrap_or(*UTF8)
    }

    /// What it wants to read results in. NULL asks for no conversion.
    pub fn results_charset(&self) -> Charset {
        self.variable("character_set_results").and_then(|name| Charset::named(&name)).unwrap_or(*UTF8)
    }

    /// Puts this session's values into the rows of `SHOW VARIABLES`.
    pub fn fill_in_variables(&self, sql: &str) -> String {
        static ROW: OnceLock<Regex> = OnceLock::new();
        let row = ROW.get_or_init(|| Regex::new(r"\('(\w+)', '[^']*'\)").expect("valid row regex"));
        row.replace_all(sql, |caps: &regex::Captures<'_>| match (&caps[1], self.variable(&caps[1])) {
            ("autocommit", Some(value)) => format!("('autocommit', '{}')", if value == "0" { "OFF" } else { "ON" }),
            (name, Some(value)) => format!("('{name}', '{}')", value.replace('\'', "''")),
            _ => caps[0].to_string(),
        })
        .into_owned()
    }

    /// Everything `SET NAMES` sets.
    pub fn set_names(&mut self, charset: Charset, collation: &str) {
        for name in ["character_set_client", "character_set_connection", "character_set_results"] {
            self.set_variable(name, charset.name);
        }
        self.set_variable("collation_connection", collation);
    }

    pub fn is_on(&self, name: &str) -> bool {
        self.variable(name).is_some_and(|v| v != "0")
    }

    fn sql_mode_has(&self, flags: &[&str]) -> bool {
        self.variable("sql_mode").is_some_and(|mode| mode.split(',').any(|f| flags.iter().any(|want| f.trim().eq_ignore_ascii_case(want))))
    }

    /// Whether double quotes delimit identifiers.
    pub fn ansi_quotes(&self) -> bool {
        self.sql_mode_has(&["ANSI", "ANSI_QUOTES"])
    }

    /// The client's text as if backslashes escaped, as everything after this expects,
    /// if it has them turned off.
    pub fn with_escapes<'a>(&self, sql: &'a str) -> std::borrow::Cow<'a, str> {
        if !self.no_backslash_escapes() || !sql.contains('\\') {
            return sql.into();
        }
        let mut out = String::with_capacity(sql.len() + 8);
        let mut quote = None;
        let mut i = 0;
        while let Some(c) = sql[i..].chars().next() {
            match quote {
                None if !matches!(c, '\'' | '"') => {
                    // Comments and identifiers in backticks stay as they are.
                    let end = skip_opaque(sql, i).unwrap_or(i + c.len_utf8());
                    out.push_str(&sql[i..end]);
                    i = end;
                    continue;
                }
                None => quote = Some(c),
                Some(q) if c == q => quote = None,
                Some('"') if self.ansi_quotes() => {}
                Some(_) if c == '\\' => out.push('\\'),
                Some(_) => {}
            }
            out.push(c);
            i += c.len_utf8();
        }
        out.into()
    }

    pub fn no_backslash_escapes(&self) -> bool {
        self.sql_mode_has(&["NO_BACKSLASH_ESCAPES"])
    }

    /// The BEGIN for a transaction the client opens with `sql`, or by any statement
    /// while autocommit is off.
    pub fn begin(&mut self, sql: &str) -> String {
        let next = std::mem::take(&mut self.next_transaction);
        let words = format!("{next} {sql}").to_ascii_uppercase();
        let mut modes = Vec::new();
        let isolation = self.variable("transaction_isolation").unwrap_or_default();
        if words.contains("SERIALIZABLE") || (isolation == "SERIALIZABLE" && !words.contains("ISOLATION LEVEL")) {
            modes.push("ISOLATION LEVEL SERIALIZABLE");
        } else if words.contains("CONSISTENT SNAPSHOT") {
            modes.push("ISOLATION LEVEL REPEATABLE READ");
        }
        // The nearest word wins: that of the statement itself.
        let read_only = match (words.rfind("READ ONLY"), words.rfind("READ WRITE")) {
            (None, None) => self.is_on("transaction_read_only"),
            (only, write) => only > write,
        };
        if read_only {
            modes.push("READ ONLY");
        }
        format!("BEGIN {}", modes.join(", ")).trim_end().to_string()
    }

    /// Whether a value that does not fit its column is an error, not adjusted.
    pub fn strict(&self) -> bool {
        self.sql_mode_has(&["STRICT_TRANS_TABLES", "STRICT_ALL_TABLES", "TRADITIONAL"])
    }

    pub fn zero_generates_key(&self) -> bool {
        !self.sql_mode_has(&["NO_AUTO_VALUE_ON_ZERO"])
    }

    fn function(&self, name: &str) -> Option<String> {
        Some(match name.to_ascii_uppercase().as_str() {
            "LAST_INSERT_ID" => self.last_insert_id.to_string(),
            "FOUND_ROWS" => self.found_rows.to_string(),
            "ROW_COUNT" => self.row_count.to_string(),
            "CONNECTION_ID" => self.connection_id.to_string(),
            "VERSION" => quote_literal(&self.version),
            "USER" | "CURRENT_USER" | "SESSION_USER" | "SYSTEM_USER" => "'root@localhost'".to_string(),
            // Without a database, the translator's current_schema() is the honest answer.
            "DATABASE" | "SCHEMA" => quote_literal(self.database.as_deref()?),
            _ => return None,
        })
    }

    /// Replaces references to session state with their values. `None` when the
    /// statement has none, which is the usual case.
    ///
    /// An unknown system variable is an error, as it is in MySQL.
    pub fn expand(&self, sql: &str) -> Result<Option<String>, String> {
        let bytes = sql.as_bytes();
        // A statement that assigns to variables as it runs depends on evaluation
        // order; the translator recognises the shapes it can preserve.
        let assigns = sql.contains(":=");
        // In a query on the catalog, DATABASE() has to be the schema names resolve to,
        // which the translator's current_schema() is.
        let has_from = sql.to_ascii_lowercase().contains("from");
        let mut out = String::new();
        let mut copied = 0;
        let mut i = 0;
        while i < bytes.len() {
            if let Some(end) = skip_opaque(sql, i) {
                i = end;
                continue;
            }
            let previous = i.checked_sub(1).map(|p| bytes[p]);
            let mut replace = |from: usize, to: usize, with: &str| {
                out.push_str(&sql[copied..from]);
                out.push_str(with);
                copied = to;
            };
            if bytes[i] == b'@' && !previous.is_some_and(|b| is_word(b) || matches!(b, b'\'' | b'"' | b'`')) {
                if bytes.get(i + 1) == Some(&b'@') {
                    let mut end = word_end(bytes, i + 2);
                    let mut name = &sql[i + 2..end];
                    if bytes.get(end) == Some(&b'.') && ["session", "global", "local"].iter().any(|s| name.eq_ignore_ascii_case(s)) {
                        let start = end + 1;
                        end = word_end(bytes, start);
                        name = &sql[start..end];
                    }
                    let value = self.variable(name).ok_or_else(|| format!("Unknown system variable '{name}'"))?;
                    let literal = if value.parse::<i64>().is_ok() { value } else { quote_literal(&value) };
                    replace(i, end, &literal);
                    i = end;
                    continue;
                }
                if !assigns {
                    let (name, end) = variable_name(sql, i + 1);
                    if !name.is_empty() {
                        let value = self.user_variables.get(&name.to_ascii_lowercase()).map(String::as_str).unwrap_or("NULL");
                        replace(i, end, value);
                        i = end;
                        continue;
                    }
                }
                i += 1;
                continue;
            }
            if is_word(bytes[i]) {
                let end = word_end(bytes, i);
                if previous != Some(b'.') {
                    let open = end + sql[end..].len() - sql[end..].trim_start().len();
                    if bytes.get(open) == Some(&b'(') {
                        let close = open + 1 + sql[open + 1..].len() - sql[open + 1..].trim_start().len();
                        if bytes.get(close) == Some(&b')') {
                            let is_database = ["database", "schema"].iter().any(|n| sql[i..end].eq_ignore_ascii_case(n));
                            if let Some(value) = self.function(&sql[i..end]).filter(|_| !(is_database && has_from)) {
                                replace(i, close + 1, &value);
                                i = close + 1;
                                continue;
                            }
                        }
                    } else if sql[i..end].eq_ignore_ascii_case("CURRENT_USER") {
                        replace(i, end, "'root@localhost'");
                    }
                }
                i = end;
                continue;
            }
            i += 1;
        }
        if copied == 0 {
            return Ok(None);
        }
        out.push_str(&sql[copied..]);
        Ok(Some(out))
    }
}

fn default_variable(name: &str) -> Option<&'static str> {
    Some(match name {
        "sql_mode" => "STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION",
        "autocommit" | "foreign_key_checks" | "unique_checks" | "sql_notes" | "sql_quote_show_create" | "auto_increment_increment" | "auto_increment_offset" | "sql_safe_updates_off" => "1",
        "character_set_client" | "character_set_connection" | "character_set_results" | "character_set_server" | "character_set_database" => "utf8mb4",
        "max_prepared_stmt_count" => "16382",
        "character_set_system" => "utf8mb3",
        "collation_connection" | "collation_server" | "collation_database" => "utf8mb4_general_ci",
        "transaction_isolation" => "REPEATABLE-READ",
        "transaction_read_only" | "tx_read_only" | "read_only" | "innodb_read_only" | "super_read_only" | "lower_case_table_names" | "lower_case_file_system"
        | "sql_safe_updates" | "sql_auto_is_null" | "big_tables" | "warning_count" | "error_count" | "sql_warnings" | "timestamp_override"
        | "innodb_strict_mode" | "log_bin" | "gtid_mode" | "performance_schema" | "query_cache_type" | "query_cache_size" | "sql_generate_invisible_primary_key" | "sql_require_primary_key" => "0",
        "time_zone" => "SYSTEM",
        "system_time_zone" => "UTC",
        "storage_engine" | "default_storage_engine" => "InnoDB",
        "wait_timeout" | "interactive_timeout" => "28800",
        "net_write_timeout" => "60",
        "net_read_timeout" => "30",
        "net_buffer_length" => "16384",
        "innodb_lock_wait_timeout" => "50",
        "lock_wait_timeout" => "86400",
        "max_allowed_packet" => "67108864",
        "max_connections" => "151",
        "max_execution_time" | "max_statement_time" => "0",
        "max_heap_table_size" | "tmp_table_size" => "16777216",
        "group_concat_max_len" => "1048576",
        "sql_select_limit" | "max_join_size" => "18446744073709551615",
        "div_precision_increment" => "4",
        "default_week_format" => "0",
        "connect_timeout" => "10",
        "long_query_time" => "10.000000",
        "slow_query_log" | "general_log" | "log_bin_trust_function_creators" | "userstat" => "0",
        "sort_buffer_size" => "2097152",
        "join_buffer_size" => "262144",
        "max_sort_length" => "1024",
        "log_output" => "FILE",
        "innodb_version" => "10.11",
        "innodb_file_per_table" => "1",
        "innodb_page_size" => "16384",
        "innodb_default_row_format" => "dynamic",
        "innodb_buffer_pool_size" => "134217728",
        "have_ssl" => "DISABLED",
        "have_innodb" => "YES",
        "hostname" => "localhost",
        "port" => "3306",
        "socket" => "",
        "datadir" => "/var/lib/mysql/",
        "tmpdir" => "/tmp",
        "init_connect" => "",
        "license" => "GPL",
        "protocol_version" => "10",
        "version_compile_os" => "Linux",
        "version_compile_machine" => "x86_64",
        "server_id" => "1",
        "optimizer_switch" => "",
        _ => return None,
    })
}

pub fn quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

fn word_end(bytes: &[u8], start: usize) -> usize {
    start + bytes[start..].iter().take_while(|b| is_word(**b)).count()
}

/// The user variable name starting at `start` (after the `@`), and where it ends.
fn variable_name(sql: &str, start: usize) -> (&str, usize) {
    let bytes = sql.as_bytes();
    match bytes.get(start) {
        Some(b'`' | b'\'' | b'"') => {
            let end = skip_opaque(sql, start).unwrap_or(sql.len());
            (&sql[start + 1..end.saturating_sub(1).max(start + 1)], end)
        }
        _ => {
            let end = start + bytes[start..].iter().take_while(|b| is_word(**b) || **b == b'.').count();
            (&sql[start..end], end)
        }
    }
}

/// If a string, quoted identifier or comment starts at `start`, where it ends.
pub fn skip_opaque(sql: &str, start: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    let find = |needle: &str, from: usize| sql.as_bytes()[from..].windows(needle.len()).position(|w| w == needle.as_bytes()).map_or(bytes.len(), |p| from + p + needle.len());
    match bytes[start] {
        quote @ (b'\'' | b'"' | b'`') => {
            let mut i = start + 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && quote != b'`' {
                    i += 2;
                } else if bytes[i] == quote {
                    if bytes.get(i + 1) != Some(&quote) {
                        return Some(i + 1);
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            Some(bytes.len())
        }
        b'#' => Some(find("\n", start)),
        b'-' if bytes.get(start + 1) == Some(&b'-') && bytes.get(start + 2).is_none_or(u8::is_ascii_whitespace) => Some(find("\n", start)),
        b'/' if bytes.get(start + 1) == Some(&b'*') => Some(find("*/", start + 2)),
        _ => None,
    }
}

/// Splits at commas that are not inside parentheses, strings or comments.
pub fn split_top_level(sql: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut from, mut i) = (0i32, 0, 0);
    while i < sql.len() {
        if let Some(end) = skip_opaque(sql, i) {
            i = end;
            continue;
        }
        match sql.as_bytes()[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b',' if depth == 0 => {
                parts.push(sql[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(sql[from..].trim());
    parts
}

/// The source text of each item in a query's SELECT list.
///
/// MySQL labels an expression without an alias with exactly the text it was written
/// as, so `SELECT COUNT( * )` has a column called `COUNT( * )`.
pub fn select_item_sources(sql: &str) -> Vec<&str> {
    const MODIFIERS: &[&str] = &["DISTINCT", "DISTINCTROW", "ALL", "HIGH_PRIORITY", "STRAIGHT_JOIN", "SQL_CACHE", "SQL_NO_CACHE",
        "SQL_CALC_FOUND_ROWS", "SQL_SMALL_RESULT", "SQL_BIG_RESULT", "SQL_BUFFER_RESULT"];
    const ENDS: &[&str] = &["FROM", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "UNION", "EXCEPT", "INTERSECT", "INTO", "FOR", "LOCK", "PROCEDURE", "WINDOW"];
    let bytes = sql.as_bytes();
    let mut start = None;
    let mut depth = 0i32;
    let mut i = 0;
    let mut end = sql.len();
    while i < bytes.len() {
        if let Some(next) = skip_opaque(sql, i) {
            if start == Some(i) && matches!(bytes[i], b'/' | b'#' | b'-') {
                start = Some(next + sql[next..].len() - sql[next..].trim_start().len());
            }
            i = next;
            continue;
        }
        if is_word(bytes[i]) {
            let word_end = word_end(bytes, i);
            let word = &sql[i..word_end];
            match start {
                // Leading parentheses belong to `(SELECT ...) UNION ...`.
                None if word.eq_ignore_ascii_case("SELECT") => {
                    start = Some(word_end + sql[word_end..].len() - sql[word_end..].trim_start().len());
                    depth = 0;
                }
                Some(s) if s == i && MODIFIERS.iter().any(|m| word.eq_ignore_ascii_case(m)) => {
                    start = Some(word_end + sql[word_end..].len() - sql[word_end..].trim_start().len());
                }
                Some(s) if depth == 0 && i > s && bytes[i - 1] != b'.' && ENDS.iter().any(|e| word.eq_ignore_ascii_case(e)) => {
                    end = i;
                    break;
                }
                _ => {}
            }
            i = word_end;
            continue;
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if start.is_some() && depth < 0 {
                    end = i;
                    break;
                }
            }
            b';' if start.is_some() => {
                end = i;
                break;
            }
            _ => {}
        }
        i += 1;
    }
    match start {
        Some(start) if start <= end => split_top_level(&sql[start..end]),
        _ => Vec::new(),
    }
}

/// The label MySQL gives an expression written as `source`.
pub fn expression_label(source: &str) -> String {
    let quoted = source.len() >= 2 && matches!(source.as_bytes()[0], b'\'' | b'"') && skip_opaque(source, 0) == Some(source.len());
    if quoted {
        let quote = &source[..1];
        source[1..source.len() - 1].replace(&quote.repeat(2), quote)
    } else {
        source.to_string()
    }
}

/// One assignment of a `SET` statement.
#[derive(Debug, PartialEq)]
pub enum Assignment<'a> {
    User { name: String, value: &'a str },
    System { name: &'a str, global: bool, value: &'a str },
    Names { charset: &'a str, collation: Option<&'a str> },
    /// The characteristics in `SET [SESSION] TRANSACTION …`; without a scope they are
    /// for the next transaction only.
    Transaction { scope: Option<&'static str>, modes: &'a str },
    /// Accepted and ignored: `SET PASSWORD`, `SET ROLE`.
    Ignored,
}

/// Parses the text after `SET`.
pub fn parse_set(body: &str) -> Vec<Assignment<'_>> {
    split_top_level(body.trim().trim_end_matches(';')).into_iter().map(parse_assignment).collect()
}

fn strip_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let head = text.get(..word.len())?;
    let rest = &text[word.len()..];
    (head.eq_ignore_ascii_case(word) && rest.starts_with(|c: char| c.is_whitespace())).then(|| rest.trim_start())
}

fn parse_assignment(text: &str) -> Assignment<'_> {
    let mut rest = text.trim();
    if rest.starts_with('@') && !rest.starts_with("@@") {
        let (name, end) = variable_name(rest, 1);
        let value = rest[end..].trim_start();
        let value = value.strip_prefix(":=").or_else(|| value.strip_prefix('=')).unwrap_or(value);
        return Assignment::User { name: name.to_ascii_lowercase(), value: value.trim() };
    }
    let mut global = false;
    let mut scoped = None;
    for scope in ["GLOBAL", "SESSION", "LOCAL", "PERSIST"] {
        if let Some(after) = strip_word(rest, scope) {
            scoped = Some(scope);
            global = matches!(scope, "GLOBAL" | "PERSIST");
            rest = after;
        }
    }
    if let Some(charset) = strip_word(rest, "NAMES").or_else(|| strip_word(rest, "CHARSET")).or_else(|| strip_word(rest, "CHARACTER SET")) {
        let mut words = charset.split_whitespace();
        let charset = words.next().unwrap_or_default();
        let collation = words.next().filter(|w| w.eq_ignore_ascii_case("COLLATE")).and_then(|_| words.next());
        return Assignment::Names { charset: unquote(charset), collation: collation.map(unquote) };
    }
    if let Some(transaction) = strip_word(rest, "TRANSACTION") {
        return Assignment::Transaction { scope: scoped, modes: transaction };
    }
    if let Some(name) = rest.strip_prefix("@@") {
        rest = name;
        for scope in ["global.", "session.", "local."] {
            if rest.get(..scope.len()).is_some_and(|s| s.eq_ignore_ascii_case(scope)) {
                global = scope == "global.";
                rest = &rest[scope.len()..];
            }
        }
    }
    let Some((name, value)) = rest.split_once('=') else { return Assignment::Ignored };
    let name = name.trim().trim_end_matches(':').trim().trim_matches('`');
    if name.is_empty() || name.contains(char::is_whitespace) {
        return Assignment::Ignored;
    }
    Assignment::System { name, global, value: value.trim() }
}

pub fn unquote(text: &str) -> &str {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'\'' | b'"' | b'`') && bytes[0] == bytes[bytes.len() - 1] {
        &text[1..text.len() - 1]
    } else {
        text
    }
}

/// A SET value that needs no evaluation: a literal, or a bare word such as `ON`.
pub fn plain_value(value: &str) -> Option<&str> {
    let bytes = value.as_bytes();
    let quoted = !bytes.is_empty() && matches!(bytes[0], b'\'' | b'"') && skip_opaque(value, 0) == Some(value.len()) && !value.contains('\\');
    if quoted {
        return Some(unquote(value));
    }
    (!value.is_empty() && bytes.iter().all(|b| is_word(*b) || matches!(b, b'-' | b'.'))).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        let mut session = Session::new(9, "11.8-MariaDB".into(), "test".into());
        session.last_insert_id = 42;
        session.user_variables.insert("a".into(), "'x'".into());
        session
    }

    #[test]
    fn show_variables_reports_the_session() {
        let mut session = Session::new(1, "11.8".into(), String::new());
        session.set_names(Charset::named("latin1").unwrap(), "latin1_bin");
        assert_eq!(session.fill_in_variables("('collation_connection', 'x'), ('unheard_of', 'y')"), "('collation_connection', 'latin1_bin'), ('unheard_of', 'y')");
    }

    #[test]
    fn expands_session_state_anywhere_in_a_statement() {
        let expand = |sql: &str| session().expand(sql).unwrap();
        assert_eq!(expand("SELECT last_insert_id( ) + 1 AS id").as_deref(), Some("SELECT 42 + 1 AS id"));
        assert_eq!(expand("SELECT @@SESSION.autocommit, @@version").as_deref(), Some("SELECT 1, '11.8-MariaDB'"));
        assert_eq!(expand("INSERT INTO t VALUES (@A, @missing)").as_deref(), Some("INSERT INTO t VALUES ('x', NULL)"));
    }

    #[test]
    fn leaves_literals_addresses_and_assignments_alone() {
        for sql in [
            "SELECT '@a', \"last_insert_id()\", `@@x` -- @a\n FROM t",
            "SELECT LAST_INSERT_ID(id) FROM t",
            "CREATE DEFINER=`root`@`localhost` VIEW v AS SELECT 1",
            "SELECT @a := 1, @a",
            "SELECT t.version FROM t",
        ] {
            assert_eq!(session().expand(sql).unwrap(), None, "{sql}");
        }
        assert!(session().expand("SELECT @@nonsense").is_err());
    }

    #[test]
    fn finds_the_text_of_each_select_item() {
        assert_eq!(select_item_sources("SELECT DISTINCT a, COUNT( * ), 'x,y' FROM t"), vec!["a", "COUNT( * )", "'x,y'"]);
        assert_eq!(select_item_sources("(select EXTRACT(year FROM d) y limit 1) union select 2"), vec!["EXTRACT(year FROM d) y"]);
        assert_eq!(select_item_sources("SELECT 7/2"), vec!["7/2"]);
        assert_eq!(expression_label("'it''s'"), "it's");
    }

    #[test]
    fn parses_every_form_of_set() {
        assert_eq!(
            parse_set("@x = 1, SESSION sql_mode='A,B', @@global.port=2, NAMES 'utf8' COLLATE utf8_bin"),
            vec![
                Assignment::User { name: "x".into(), value: "1" },
                Assignment::System { name: "sql_mode", global: false, value: "'A,B'" },
                Assignment::System { name: "port", global: true, value: "2" },
                Assignment::Names { charset: "utf8", collation: Some("utf8_bin") },
            ]
        );
        assert_eq!(parse_set("SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"), vec![Assignment::Transaction { scope: Some("SESSION"), modes: "ISOLATION LEVEL READ COMMITTED" }]);
    }

    #[test]
    fn backslashes_escape_nothing_when_turned_off() {
        let mut session = session();
        assert_eq!(session.with_escapes(r"SELECT 'a\'b'"), r"SELECT 'a\'b'");
        session.set_variable("sql_mode", "NO_BACKSLASH_ESCAPES");
        assert_eq!(session.with_escapes(r"SELECT '\'' OR 1 -- ', `a\b`"), r"SELECT '\\'' OR 1 -- ', `a\b`");
        assert_eq!(session.with_escapes(r#"SELECT '\', "c:\d" /* \ */"#), r#"SELECT '\\', "c:\\d" /* \ */"#);
    }

    #[test]
    fn transactions_start_as_the_client_asked() {
        let mut session = session();
        assert_eq!(session.begin("BEGIN"), "BEGIN");
        session.next_transaction = "READ ONLY".into();
        assert_eq!(session.begin("START TRANSACTION"), "BEGIN READ ONLY");
        assert_eq!(session.begin("START TRANSACTION"), "BEGIN");
        assert_eq!(session.begin("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY"), "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY");
    }

    #[test]
    fn knows_which_modes_change_translation() {
        let mut session = session();
        assert!(!session.ansi_quotes() && session.zero_generates_key());
        session.set_variable("SQL_MODE", "ansi,no_auto_value_on_zero");
        assert!(session.ansi_quotes() && !session.zero_generates_key());
    }
}
